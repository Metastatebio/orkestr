use super::*;

const NOW: i64 = 1_800_000_000_000;
const HOUR: i64 = 60 * 60 * 1000;

fn cut(forced: bool, cut_ms: i64) -> CutCandidate {
    CutCandidate {
        boundary_event_id: "boundary".into(),
        conversation_id: "conversation".into(),
        run_id: "run".into(),
        forced,
        cut_ms,
    }
}

fn record(expires_at_ms: i64) -> RecordedCut {
    RecordedCut { expires_at_ms }
}

fn drain() -> DrainEpisode {
    DrainEpisode {
        since_ms: NOW - 10 * 60_000,
        until_ms: NOW - 60_000,
    }
}

#[test]
fn every_recorded_cut_is_accepted_whichever_release_made_it() {
    // Three hours ago; the record has expired, so nothing waits for a resume.
    let slow = cut(false, NOW - 3 * HOUR);
    for (expires_at_ms, resume_until_ms) in [
        (NOW - 2 * HOUR, NOW - 2 * HOUR),
        (NOW + HOUR, NOW + RESUME_WAIT_MS),
    ] {
        assert_eq!(
            accept(&slow, Some(&record(expires_at_ms)), &[], NOW),
            Some(Accepted {
                resume_until_ms,
                block_until_ms: NOW + RESUME_WAIT_MS,
                until_ms: expires_at_ms + SLACK_MS,
                cut_ms: NOW - 3 * HOUR,
            })
        );
    }
    // Long past its record: nothing.
    let stale = record(NOW - SLACK_MS - 1);
    assert_eq!(accept(&slow, Some(&stale), &[], NOW), None);
    // No record (an operator's key that looks like a release's): never.
    assert_eq!(
        accept(&cut(false, NOW - 5 * 60_000), None, &[drain()], NOW),
        None
    );
}

#[test]
fn a_forced_release_counts_only_under_its_drain_and_awaits_no_resume() {
    let forced = cut(true, NOW - 5 * 60_000);
    assert_eq!(
        accept(&forced, None, &[drain()], NOW),
        Some(Accepted {
            resume_until_ms: 0,
            block_until_ms: NOW + RESUME_WAIT_MS,
            until_ms: NOW + SLACK_MS,
            cut_ms: NOW - 5 * 60_000,
        })
    );
    // Outside any drain, or before and after this one: nothing.
    assert_eq!(accept(&forced, None, &[], NOW), None);
    for at in [NOW - 11 * 60_000, NOW - 30_000] {
        assert_eq!(accept(&cut(true, at), None, &[drain()], NOW), None);
    }
}

#[test]
fn a_refused_restore_backs_off_up_to_ten_minutes() {
    assert_eq!(retry_after_ms(1), 5_000);
    assert_eq!(retry_after_ms(2), 10_000);
    assert_eq!(retry_after_ms(3), 20_000);
    assert_eq!(retry_after_ms(8), 600_000);
    assert_eq!(retry_after_ms(40), 600_000);
}

#[tokio::test]
async fn the_ledger_pass_sees_the_accepted_cuts_until_they_are_dropped() {
    let releases = CutReleases::default();
    assert!(releases.accepted_cuts().is_empty());
    let live = Accepted {
        resume_until_ms: NOW + 60_000,
        block_until_ms: NOW + RESUME_WAIT_MS,
        until_ms: NOW + HOUR,
        cut_ms: NOW,
    };
    releases.accept_for_tests("live", live);
    releases.accept_for_tests(
        "late",
        Accepted {
            until_ms: NOW - 1,
            ..live
        },
    );
    let mut cuts = releases.accepted_cuts();
    cuts.sort();
    assert_eq!(cuts, ["late", "live"]);
    let root = std::env::temp_dir().join(format!("cut-release-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let store = Store::open(&root.join("core.sqlite3")).await.unwrap();
    // A cut past its deadline is dropped, and so is one that holds nothing
    // any more: neither defers a system continuation after this pass.
    assert_eq!(releases.pass(&store, NOW).await, 0);
    assert!(releases.accepted_cuts().is_empty());
    store.close().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn the_timer_controller_hands_the_accepted_cuts_to_the_ledger_pass() {
    const MACHINE: &str = "abababababababababababababababababababababababababababababababab";
    let root = std::env::temp_dir().join(format!("cut-release-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let store = Store::open(&root.join("core.sqlite3")).await.unwrap();
    store
        .setup("synthetic-owner", "synthetic-hash")
        .await
        .unwrap();
    let owner = store
        .credentials("synthetic-owner")
        .await
        .unwrap()
        .unwrap()
        .0;
    store.save_session(MACHINE, &owner).await.unwrap();
    let state = crate::AppState::new(
        store.clone(),
        "b".repeat(64),
        "http://127.0.0.1:19881".into(),
    )
    .unwrap();
    state.cut_releases.accept_for_tests(
        "accepted",
        Accepted {
            resume_until_ms: NOW,
            block_until_ms: NOW,
            until_ms: NOW + HOUR,
            cut_ms: NOW,
        },
    );
    // The controller start_timers builds for a supervisor lifecycle: each
    // tick's ledger pass gets the cuts this process accepted.
    let supervisor = store.authorize_timer_supervisor(MACHINE).await.unwrap();
    let mut controller = state.durable_controller()(supervisor);
    let seen = Arc::default();
    controller.test_ledger_cuts = Some(Arc::clone(&seen));
    controller.tick().await.unwrap();
    assert_eq!(*seen.lock().unwrap(), vec![vec!["accepted".to_owned()]]);
    store.close().await;
    let _ = std::fs::remove_dir_all(&root);
}

/// Core takes on a turn that nobody sends again, with the grant of its Root
/// record, tries until its deadline, and then stops trying.
#[tokio::test]
async fn a_recorded_cut_turn_is_taken_on_until_its_deadline() {
    use sqlx::Connection;
    use std::os::unix::fs::PermissionsExt;
    let root = std::env::temp_dir().join(format!("cut-release-{}", uuid::Uuid::new_v4()));
    let dir = root.join("records");
    std::fs::create_dir_all(&dir).unwrap();
    for path in [&root, &dir] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o750)).unwrap();
    }
    let dir = std::fs::canonicalize(&dir).unwrap();
    let store = Store::open(&root.join("core.sqlite3")).await.unwrap();
    let (owner, conversation, run) = (
        uuid::Uuid::new_v4(),
        uuid::Uuid::new_v4(),
        uuid::Uuid::new_v4(),
    );
    let mut db = sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .filename(root.join("core.sqlite3"))
            .foreign_keys(false)
            .pragma("ignore_check_constraints", "ON"),
    )
    .await
    .unwrap();
    for statement in [
        "INSERT INTO messages(id,owner_id,conversation_id,request_key,payload_digest,text,actor_kind,sequence)
         VALUES('message',?1,?2,'automatic-host-result-synthetic','','','system',1)",
        "INSERT INTO events(id,owner_id,conversation_id,sequence,kind) VALUES('cut',?1,?2,2,'synthetic')",
        "INSERT INTO production_runs(id,context_id,incarnation_id,owner_id,conversation_id,session_id,
           native_session_id,provider_kind,binding_generation,message_id,event_id,scope_sequence,claim_generation,
           request_key,input_digest,lease_generation,dispatch_fence,lease_deadline_ms,attempt,state,dispatch_state)
         VALUES(?3,'','',?1,?2,'','','codex',1,'message','input',1,1,'','',1,1,0,1,'cancel_requested','')",
        "INSERT INTO production_cancellations(run_id,event_id,request_key,lease_generation,dispatch_fence,
           lease_deadline_ms,receipt_state,inflight_status,request_revision)
         VALUES(?3,'cut','release-synthetic',1,1,0,'','',1)",
    ] {
        sqlx::query(statement)
            .bind(owner.to_string())
            .bind(conversation.to_string())
            .bind(run.to_string())
            .execute(&mut db)
            .await
            .unwrap();
    }
    db.close().await.unwrap();
    let now = crate::deploy_drain::now_ms() + 1000;
    let source = "a".repeat(40);
    let path = dir.join(format!("{run}.json"));
    let mut record = serde_json::json!({
        "format": "orkestr-release-interruption-v1", "conversation_id": conversation, "run_id": run,
        "release_source": source, "interrupted_at_ms": now - 2000, "provider_generation": 3,
        "expires_at_ms": now + HOUR,
    });
    std::fs::write(&path, record.to_string()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o440)).unwrap();
    let records = ReleaseInterruptions::bind_for_tests(&dir);
    let releases = CutReleases::default();
    let turns = || releases.state.lock().unwrap().turns.len();
    let held_back = |chat: &ConversationId| releases.holds_back(chat, "newer", "newer");
    let chat = ConversationId(conversation);
    // No Root record, no grant.
    for (records, taken) in [(None, 0), (Some(&records), 1)] {
        releases
            .accept_turns(&store, records, &[], (None, now), now)
            .await;
        assert_eq!(turns(), taken);
        assert_eq!(held_back(&chat), taken == 1);
    }
    assert!(!held_back(&ConversationId(uuid::Uuid::new_v4())));
    assert_eq!(
        releases.state.lock().unwrap().turns[0]
            .grant
            .provider_generation,
        3
    );
    // Its run has not ended yet: tried again until the deadline, then its
    // chat waits no longer.
    assert_eq!(releases.pass(&store, now).await, 0);
    assert_eq!(turns(), 1);
    assert_eq!(releases.turns_open(), (1, 0));
    assert_eq!(releases.pass(&store, now + RESUME_WAIT_MS).await, 1);
    assert!(!held_back(&chat));
    assert_eq!(releases.turns_open(), (0, 1), "given up, not just settled");

    // A later start finds the record expired. That is a lost turn only as long
    // as nothing went on in its session (alert e4adf634, 2026-12-25).
    record["expires_at_ms"] = serde_json::json!(now - 1);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    std::fs::write(&path, record.to_string()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o440)).unwrap();
    for (continued, given_up) in [(false, 2), (true, 2)] {
        if continued {
            let mut db = sqlx::SqliteConnection::connect_with(
                &sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(root.join("core.sqlite3"))
                    .foreign_keys(false)
                    .pragma("ignore_check_constraints", "ON"),
            )
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO production_runs(id,context_id,incarnation_id,owner_id,conversation_id,session_id,
                   native_session_id,provider_kind,binding_generation,message_id,event_id,scope_sequence,claim_generation,
                   request_key,input_digest,lease_generation,dispatch_fence,lease_deadline_ms,attempt,state,dispatch_state)
                 VALUES('later','','',?1,?2,'','','codex',1,'later','later',9,1,'later','',1,2,0,1,'succeeded','')",
            )
            .bind(owner.to_string())
            .bind(conversation.to_string())
            .execute(&mut db)
            .await
            .unwrap();
            db.close().await.unwrap();
        }
        releases
            .accept_turns(&store, Some(&records), &[], (None, now), now)
            .await;
        assert_eq!(releases.turns_open(), (0, given_up), "{continued}");
    }
    store.close().await;
    let _ = std::fs::remove_dir_all(&root);
}

/// An older train would post its own continuation of a run Core continues.
#[test]
fn only_the_trains_own_continuation_is_recognised() {
    let run = uuid::Uuid::new_v4();
    assert!(posted_by_the_train(&format!(
        "release-0123456789ab-continue-{run}"
    )));
    for other in [
        format!("release-0123456789ab-{run}"),
        format!("release-0123456789ab-continue-{run}x"),
        format!("release-0123456789-continue-{run}"),
        format!("my-release-0123456789ab-continue-{run}"),
        "release-notes-continue-reading".into(),
    ] {
        assert!(!posted_by_the_train(&other), "{other}");
    }
}
