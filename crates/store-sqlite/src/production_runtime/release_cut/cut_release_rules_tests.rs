//! ORK-902: which holds a release cut pass keeps or releases: candidates,
//! explicit Stops, the in-order rule, participants, the dispatcher race and a
//! refused restore.
use super::*;

#[tokio::test]
async fn an_owner_or_operator_stop_is_never_a_candidate_and_keeps_its_hold() {
    for key in [Uuid::new_v4().to_string(), "lead-cleanup-1".to_owned()] {
        let (case, c, run) = busy().await;
        let input = owner_input(&case, &c, "kept").await;
        let cut = if key.starts_with("lead-") {
            Cut::Guarded
        } else {
            Cut::Owner { hold: true }
        };
        case.stop_turn(&c, &key, cut).await;
        assert!(held(&case, input).await);
        let candidates = case
            .store()
            .cut_release_candidates(None, now_ms() + 60_000, 50)
            .await
            .unwrap();
        assert!(candidates.is_empty(), "{key}");
        let _ = boundary(&case, run).await;
        case.finish().await;
    }
}

#[tokio::test]
async fn deadline_and_release_train_route_cuts_are_never_candidates() {
    for cut in [Cut::Platform, Cut::ReleaseTrain] {
        let (case, c, run) = busy().await;
        let _ = owner_input(&case, &c, "queued").await;
        let key = match cut {
            Cut::Platform => "execution-window-work-deadline".to_owned(),
            _ => release_key(run),
        };
        case.stop_turn(&c, &key, cut).await;
        let candidates = case
            .store()
            .cut_release_candidates(None, now_ms() + 60_000, 50)
            .await
            .unwrap();
        assert!(candidates.is_empty(), "{key}");
        case.finish().await;
    }
}

#[tokio::test]
async fn candidates_name_the_cut_and_its_time_and_honour_the_window() {
    let (case, c, run) = busy().await;
    let _ = owner_input(&case, &c, "queued").await;
    let before = now_ms();
    case.stop_turn(&c, "forced-release-synthetic-1", Cut::Guarded)
        .await;
    let after = now_ms() + 1;
    let all = case
        .store()
        .cut_release_candidates(None, after, 50)
        .await
        .unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].boundary_event_id, boundary(&case, run).await);
    assert_eq!(all[0].run_id, run.to_string());
    assert_eq!(all[0].conversation_id, c.to_string());
    assert!(all[0].forced);
    assert!((before - 1000..after + 1000).contains(&all[0].cut_ms));
    // Before the window, or at its end: not listed.
    let store = case.store();
    assert!(store
        .cut_release_candidates(Some(after), after + 60_000, 50)
        .await
        .unwrap()
        .is_empty());
    assert!(store
        .cut_release_candidates(None, before - 60_000, 50)
        .await
        .unwrap()
        .is_empty());
    case.finish().await;
}

#[tokio::test]
async fn an_owner_stop_after_the_release_cut_keeps_the_hold() {
    let (case, c, run) = busy().await;
    let input = owner_input(&case, &c, "kept").await;
    case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
    let cut = boundary(&case, run).await;
    let later = case
        .message(&c, "later", "Says later", Some(InputAuthor::Owner), true)
        .await;
    case.start_turn(&c, "turn-2").await;
    assert_eq!(case.running_run(&c).await.1, later);
    case.stop_turn(&c, &Uuid::new_v4().to_string(), Cut::Owner { hold: true })
        .await;
    let kept = pass(&case, &cut, false).await;
    assert!(kept.released.is_empty());
    assert_eq!(kept.blocked.unwrap().message_id, input.to_string());
    assert!(held(&case, input).await);
    case.finish().await;
}

async fn withdraw(case: &LedgerCase, c: &ConversationId, message: Uuid) {
    let (key, _) = intent(case, message).await;
    case.store()
        .withdraw_queued_execution_window_authenticated(
            case.browser(),
            c,
            &key,
            QueuedWindowWithdrawal::InputUnavailable,
        )
        .await
        .unwrap();
}

/// N19, 2026-12-25: ten notes between chats waited behind a busy turn. Their
/// sender opens the window itself, so none had a place in Core's queue, and
/// the release retired them. Every input that never started runs after the
/// cut, once and in its order, whoever sent it and wherever its intent was.
#[tokio::test]
async fn every_input_that_never_started_runs_once_and_in_order_after_the_cut() {
    let (mut case, c, run) = busy().await;
    let note = |key: &'static str| {
        let (case, c) = (&case, &c);
        async move {
            case.message(
                c,
                key,
                &format!("Says {key}"),
                Some(InputAuthor::V1Agent),
                true,
            )
            .await
        }
    };
    let first = note("peer-note-first").await;
    let withdrawn = owner_input(&case, &c, "withdrawn").await;
    let retired = owner_input(&case, &c, "retired").await;
    let timer = case.timer_input(&c, "late").await;
    sql(
        &case,
        "UPDATE dormant_timer_claims SET due_ms=unixepoch()*1000-18000000 WHERE claim_id=(SELECT claim_id FROM dormant_timer_inputs WHERE message_id=?)",
        timer,
    )
    .await;
    let web = case
        .message(&c, "web", "Says web", Some(InputAuthor::Owner), true)
        .await;
    let last = note("peer-note-last").await;
    case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
    let cut = boundary(&case, run).await;
    // The dispatcher withdraws what it finds held; the owner retires one.
    for message in [withdrawn, retired] {
        withdraw(&case, &c, message).await;
    }
    case.store()
        .retire_owner_input_for_browser(
            case.browser(),
            &c,
            &MessageId(retired),
            &OwnerInputRetirementRequest {
                request_key: "adapter-carry:retired".into(),
                reason: "Carried into the continuation".into(),
            },
        )
        .await
        .unwrap();

    let waiting = [first, withdrawn, timer, web, last];
    let released = pass(&case, &cut, false).await;
    assert_eq!(messages(&released), ids(&waiting));
    assert!(released.skipped.is_empty() && released.blocked.is_none());
    assert_eq!(released.remaining, 0);
    let line: Vec<String> = sqlx::query_scalar(
        "SELECT message_id FROM execution_window_queue WHERE state='queued' ORDER BY position",
    )
    .fetch_all(&case.store().pool)
    .await
    .unwrap();
    assert_eq!(line, ids(&waiting));
    // Nothing is released or queued a second time.
    case.restart().await;
    assert!(messages(&pass(&case, &cut, true).await).is_empty());
    assert!(messages(&pass(&case, &cut, false).await).is_empty());
    let places: i64 = sqlx::query_scalar("SELECT count(*) FROM execution_window_queue")
        .fetch_one(&case.store().pool)
        .await
        .unwrap();
    assert_eq!(places, 6, "one place each, and the retired one's");
    // Each runs exactly once.
    for turn in ["turn-2", "turn-3", "turn-4", "turn-5", "turn-6"] {
        let mut open = false;
        for message in waiting {
            open |= run_of(&case, message).await.is_none();
        }
        if !open {
            break;
        }
        case.start_turn(&c, turn).await;
        case.finish_turn(&c, turn).await;
    }
    for message in waiting {
        assert!(run_of(&case, message).await.is_some());
        let runs: i64 =
            sqlx::query_scalar("SELECT count(*) FROM production_runs WHERE message_id=?")
                .bind(message.to_string())
                .fetch_one(&case.store().pool)
                .await
                .unwrap();
        assert!(runs <= 1);
    }
    assert_eq!(run_of(&case, retired).await, None);
    case.finish().await;
}

#[tokio::test]
async fn participant_and_local_agent_inputs_are_released_external_content_stays() {
    let (case, c, run) = busy().await;
    let member = input_by(&case, &c, "member", InputAuthor::Member).await;
    let external = input_by(&case, &c, "external", InputAuthor::V1External).await;
    let agent = input_by(&case, &c, "agent", InputAuthor::V1Agent).await;
    case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
    let cut = boundary(&case, run).await;
    let released = pass(&case, &cut, false).await;
    assert_eq!(messages(&released), ids(&[member, agent]));
    assert!(held(&case, external).await);
    case.finish().await;
}

#[tokio::test]
async fn a_release_between_the_dispatchers_check_and_its_withdrawal_keeps_the_intent() {
    let (case, c, run) = busy().await;
    let input = owner_input(&case, &c, "raced").await;
    let other = owner_input(&case, &c, "still-held").await;
    case.stop_turn(&c, "forced-release-race-1", Cut::Guarded)
        .await;
    let cut = boundary(&case, run).await;
    let request = ExecutionWindowRequest {
        request_key: "window:raced".into(),
        input_message_id: MessageId(input),
        input_event_id: EventId(event_of(&case, input).await.parse().unwrap()),
        input_request_key: "raced".into(),
        expected_generation: 0,
        window_id: None,
        predecessor_window_id: None,
    };
    // The dispatcher finds the input held ...
    assert!(case
        .store()
        .inspect_execution_window_request_authenticated(case.browser(), &c, &request)
        .await
        .is_err());
    // ... the release pass runs ...
    let released = case
        .store()
        .release_cut_holds(&cut, rule(false, false), &HashSet::new(), 1)
        .await
        .unwrap();
    assert_eq!(messages(&released), ids(&[input]));
    // ... and the dispatcher's withdrawal finds it available again.
    let kept = case
        .store()
        .withdraw_queued_execution_window_authenticated(
            case.browser(),
            &c,
            "window:raced",
            QueuedWindowWithdrawal::InputUnavailable,
        )
        .await
        .unwrap();
    assert_eq!(kept.state, QueuedWindowState::Queued);
    assert_eq!(intent(&case, input).await.1, "queued");
    // A still-held input is withdrawn as before.
    let withdrawn = case
        .store()
        .withdraw_queued_execution_window_authenticated(
            case.browser(),
            &c,
            "window:still-held",
            QueuedWindowWithdrawal::InputUnavailable,
        )
        .await
        .unwrap();
    assert_eq!(withdrawn.state, QueuedWindowState::Withdrawn);
    assert!(held(&case, other).await);
    case.start_turn(&c, "turn-2").await;
    assert_eq!(case.running_run(&c).await.1, input);
    case.finish().await;
}

#[tokio::test]
async fn a_refused_restore_keeps_the_hold_and_is_reported_then_skipped() {
    let (case, c, run) = busy().await;
    let timer = case.timer_input(&c, "refused").await;
    let later = owner_input(&case, &c, "later").await;
    case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
    let cut = boundary(&case, run).await;
    let (key, _) = intent(&case, timer).await;
    case.store()
        .withdraw_queued_execution_window_authenticated(
            case.browser(),
            &c,
            &key,
            QueuedWindowWithdrawal::InputUnavailable,
        )
        .await
        .unwrap();
    // Its body no longer matches what Core queued: the restore is refused.
    sqlx::query("UPDATE execution_window_queue SET semantic_digest='changed' WHERE message_id=?")
        .bind(timer.to_string())
        .execute(&case.store().pool)
        .await
        .unwrap();
    let event = event_of(&case, timer).await;
    let refused = pass(&case, &cut, false).await;
    // It holds nobody else back.
    assert_eq!(messages(&refused), ids(&[later]));
    assert_eq!(refused.refused, vec![event.clone()]);
    assert!(refused.parked.is_empty() && refused.blocked.is_none());
    assert_eq!(refused.remaining, 1);
    assert!(held(&case, timer).await && !held(&case, later).await);
    // While it backs off it is not tried.
    let skip = HashSet::from([event]);
    let skipped = case
        .store()
        .release_cut_holds(&cut, rule(false, false), &skip, 50)
        .await
        .unwrap();
    assert!(skipped.refused.is_empty() && skipped.released.is_empty());
    assert_eq!(skipped.remaining, 1);
    // The last pass tries it once more and passes over it; it stays held.
    let over = case
        .store()
        .release_cut_holds(&cut, rule(false, true), &skip, 50)
        .await
        .unwrap();
    assert!(over.released.is_empty());
    assert_eq!(over.skipped[0].message_id, timer.to_string());
    assert_eq!(over.remaining, 0);
    assert!(held(&case, timer).await);
    case.finish().await;
}

#[tokio::test]
async fn an_older_owner_stop_does_not_cover_a_later_cuts_input() {
    let (case, c, first) = busy().await;
    let kept = owner_input(&case, &c, "kept").await;
    case.stop_turn(&c, &Uuid::new_v4().to_string(), Cut::Owner { hold: true })
        .await;
    let newer = case
        .message(&c, "newer", "Says newer", Some(InputAuthor::Owner), true)
        .await;
    case.start_turn(&c, "turn-2").await;
    assert_eq!(case.running_run(&c).await.1, newer);
    let (second, _) = case.running_run(&c).await;
    let queued = owner_input(&case, &c, "queued").await;
    case.stop_turn(&c, &release_key(second), Cut::Guarded).await;
    let cut = boundary(&case, second).await;
    // Hand the owner-held input to the release cut as well: the owner's
    // older boundary covers its sequence, yet is not after this cut.
    sqlx::query("UPDATE production_held_inputs SET boundary_event_id=? WHERE message_id=?")
        .bind(&cut)
        .bind(kept.to_string())
        .execute(&case.store().pool)
        .await
        .unwrap();
    let released = pass(&case, &cut, false).await;
    assert_eq!(messages(&released), ids(&[kept, queued]));
    let _ = boundary(&case, first).await;
    case.finish().await;
}

/// A WhatsApp message of Core's intake with the intent Core queues for it.
async fn whatsapp_input(case: &LedgerCase, c: &ConversationId, name: &str) -> Uuid {
    let key = format!("whatsapp-ingress:{}", name.repeat(64));
    let message = case
        .message(
            c,
            &key,
            &format!("Says {name}"),
            Some(InputAuthor::Owner),
            true,
        )
        .await;
    let request = ExecutionWindowRequest {
        request_key: format!("{key}:window"),
        input_message_id: MessageId(message),
        input_event_id: EventId(event_of(case, message).await.parse().unwrap()),
        input_request_key: key,
        expected_generation: 0,
        window_id: None,
        predecessor_window_id: None,
    };
    case.store()
        .enqueue_execution_window_authenticated(case.browser(), c, &request)
        .await
        .unwrap();
    message
}

async fn sql(case: &LedgerCase, statement: &str, message: Uuid) {
    sqlx::query(statement)
        .bind(message.to_string())
        .execute(&case.store().pool)
        .await
        .unwrap();
}

/// The window that took `message` closed without a run of it. `opened`: the
/// message had opened that window, else it had joined it.
async fn archive(case: &LedgerCase, message: Uuid, opened: bool) {
    let window = Uuid::new_v4().to_string();
    let mut db = case.store().pool.acquire().await.unwrap();
    sqlx::query("PRAGMA foreign_keys=OFF")
        .execute(&mut *db)
        .await
        .unwrap();
    let opener = if opened {
        "event_id"
    } else {
        "'another-event'"
    };
    for statement in [
        format!("INSERT INTO execution_windows(id,owner_id,conversation_id,generation,state,input_message_id,input_event_id,opened_at_ms,work_deadline_ms,expires_at_ms)
         SELECT ?2,owner_id,conversation_id,900+position,'closed',message_id,{opener},0,870000,900000 FROM execution_window_queue WHERE message_id=?1"),
        "INSERT INTO execution_window_released_inputs(event_id,reconciliation_id,window_id,owner_id,conversation_id,request_key,semantic_digest,message_id,input_request_key,receipt_json)
         SELECT event_id,'synthetic',?2,owner_id,conversation_id,request_key,semantic_digest,message_id,input_request_key,'{}' FROM execution_window_queue WHERE message_id=?1".into(),
        "UPDATE execution_window_queue SET state='dispatched',withdrawal=NULL,window_id=?2 WHERE message_id=?1".into(),
    ] {
        sqlx::query(&statement)
            .bind(message.to_string())
            .bind(&window)
            .execute(&mut *db)
            .await
            .unwrap();
    }
    sqlx::query("PRAGMA foreign_keys=ON")
        .execute(&mut *db)
        .await
        .unwrap();
}

/// A message, a note and a timer had joined the window the cut closed, and no
/// turn of them began: each gets a second window, in order.
#[tokio::test]
async fn inputs_that_had_only_joined_the_closed_window_run_after_the_cut() {
    let (case, c, run) = busy().await;
    let whatsapp = whatsapp_input(&case, &c, "a").await;
    let note = input_by(&case, &c, "note", InputAuthor::V1Agent).await;
    let timer = case.timer_input(&c, "joined").await;
    let last = owner_input(&case, &c, "last").await;
    case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
    let cut = boundary(&case, run).await;
    for message in [whatsapp, note, timer] {
        archive(&case, message, false).await;
    }
    let released = pass(&case, &cut, false).await;
    assert_eq!(messages(&released), ids(&[whatsapp, note, timer, last]));
    for message in [whatsapp, note, timer] {
        let (key, state) = intent(&case, message).await;
        assert!(
            key.ends_with(":retry1") && state == "queued",
            "{key} {state}"
        );
    }
    case.finish().await;
}

/// The same age limit as the scan for waiting inputs: one that is a day old
/// does not start any more, whoever sent it, and the later ones follow.
#[tokio::test]
async fn an_input_accepted_more_than_a_day_ago_does_not_start() {
    let (case, c, run) = busy().await;
    let old = owner_input(&case, &c, "old").await;
    let recent = owner_input(&case, &c, "recent").await;
    let whatsapp = whatsapp_input(&case, &c, "a").await;
    for (message, hours) in [(old, 25), (recent, 23), (whatsapp, 25)] {
        sql(&case, &format!("UPDATE events SET occurred_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','-{hours} hours') WHERE message_id=?"), message).await;
    }
    case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
    let cut = boundary(&case, run).await;
    let released = pass(&case, &cut, false).await;
    assert_eq!(messages(&released), ids(&[recent]));
    let skipped: Vec<_> = released
        .skipped
        .iter()
        .map(|hold| (hold.message_id.clone(), hold.disposition))
        .collect();
    let too_old = Some(crate::production_runtime::cut_release::TOO_OLD);
    assert_eq!(
        skipped,
        [(old.to_string(), too_old), (whatsapp.to_string(), too_old)]
    );
    for (message, state) in [(old, "retired"), (whatsapp, "queued")] {
        assert_eq!(intent(&case, message).await.1, "withdrawn");
        let now: String =
            sqlx::query_scalar("SELECT state FROM reasoning_inbox WHERE message_id=?")
                .bind(message.to_string())
                .fetch_one(&case.store().pool)
                .await
                .unwrap();
        assert_eq!(now, state);
    }
    // The recovery closes the WhatsApp message together with its notice.
    assert!(case
        .store()
        .cut_input_closable(case.browser(), &c, &MessageId(whatsapp))
        .await
        .unwrap());
    case.finish().await;
}

/// Every window of the first message failed to open, so its intent is
/// dispatched to a closed one when the release cut holds it. The second one's
/// intent is withdrawn under the hold. Both run, in order.
#[tokio::test]
async fn whatsapp_messages_no_window_ever_ran_for_run_after_the_release() {
    let (case, c, run) = busy().await;
    let failed = whatsapp_input(&case, &c, "a").await;
    let withdrawn = whatsapp_input(&case, &c, "b").await;
    let window = Uuid::new_v4();
    let pool = &case.store().pool;
    let mut db = pool.acquire().await.unwrap();
    // The archived failure of a window nothing else of this test needs.
    sqlx::query("PRAGMA foreign_keys=OFF")
        .execute(&mut *db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO execution_window_open_failure_inputs(event_id,failure_id,window_id,owner_id,conversation_id,request_key,semantic_digest,message_id,input_request_key,receipt_json)
         SELECT event_id,?2,?3,owner_id,conversation_id,request_key,semantic_digest,message_id,input_request_key,'{}' FROM execution_window_queue WHERE message_id=?1")
        .bind(failed.to_string()).bind(Uuid::new_v4().to_string()).bind(window.to_string())
        .execute(&mut *db).await.unwrap();
    sqlx::query(
        "UPDATE execution_window_queue SET state='dispatched',window_id=?2 WHERE message_id=?1",
    )
    .bind(failed.to_string())
    .bind(window.to_string())
    .execute(&mut *db)
    .await
    .unwrap();
    sqlx::query("PRAGMA foreign_keys=ON")
        .execute(&mut *db)
        .await
        .unwrap();
    drop(db);
    case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
    let cut = boundary(&case, run).await;
    let (key, _) = intent(&case, withdrawn).await;
    case.store()
        .withdraw_queued_execution_window_authenticated(
            case.browser(),
            &c,
            &key,
            QueuedWindowWithdrawal::InputUnavailable,
        )
        .await
        .unwrap();

    let released = pass(&case, &cut, false).await;
    assert_eq!(messages(&released), ids(&[failed, withdrawn]));
    let (retry, state) = intent(&case, failed).await;
    assert!(
        retry.ends_with(":window:retry1") && state == "queued",
        "{retry} {state}"
    );
    assert_eq!(intent(&case, withdrawn).await, (key, "queued".into()));
    assert!(!held(&case, failed).await && !held(&case, withdrawn).await);
    case.finish().await;
}

/// A message that opened the closed window cannot get a second one: a turn ran
/// in it, so the message is not proven unstarted. The cut pass lets the later ones go ahead and leaves it to the WhatsApp recovery,
/// which retires it together with its notice.
#[tokio::test]
async fn a_whatsapp_message_whose_window_ran_is_left_to_the_recovery() {
    let (case, c, run) = busy().await;
    let joined = whatsapp_input(&case, &c, "a").await;
    let later = whatsapp_input(&case, &c, "b").await;
    case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
    let cut = boundary(&case, run).await;
    archive(&case, joined, true).await;
    assert_eq!(messages(&pass(&case, &cut, false).await), ids(&[later]));
    let over = case
        .store()
        .release_cut_holds(&cut, rule(false, true), &HashSet::new(), 50)
        .await
        .unwrap();
    assert!(over.released.is_empty());
    assert_eq!(over.skipped[0].message_id, joined.to_string());
    assert_eq!(over.remaining, 0);
    assert!(held(&case, joined).await);
    let state = |message: Uuid| {
        let pool = case.store().pool.clone();
        async move {
            sqlx::query_scalar::<_, String>("SELECT state FROM reasoning_inbox WHERE message_id=?")
                .bind(message.to_string())
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(
        state(joined).await,
        "queued",
        "not retired without a notice"
    );
    let closable = |message: Uuid| {
        let (store, c) = (case.store().clone(), c.clone());
        let browser = case.browser().to_owned();
        async move {
            store
                .cut_input_closable(&browser, &c, &MessageId(message))
                .await
                .unwrap()
        }
    };
    assert!(closable(joined).await);
    assert_eq!(state(joined).await, "queued", "asking writes nothing");
    assert!(!closable(later).await, "released: it runs");
    case.finish().await;
}

/// A process died between the claim and the turn. Nobody may start a held input, so once its
/// claim has run out it is released, also while the chat has an open window.
#[tokio::test]
async fn a_held_input_whose_claim_ran_out_runs_after_the_cut() {
    let (case, c, run) = busy().await;
    let claimed = owner_input(&case, &c, "claimed").await;
    let later = owner_input(&case, &c, "later").await;
    let claim = |ms: i64| {
        let case = &case;
        async move {
            sql(case, &format!("UPDATE reasoning_inbox SET state='claimed',claimant_session_id=(SELECT session_id FROM production_runs LIMIT 1),claim_generation=1,claim_deadline_ms=CAST(unixepoch('subsec')*1000 AS INTEGER)+{ms} WHERE message_id=?"), claimed).await;
        }
    };
    claim(60_000).await;
    case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
    let cut = boundary(&case, run).await;
    let waits = pass(&case, &cut, false).await;
    assert!(waits.released.is_empty());
    assert_eq!(waits.parked.len(), 2, "both keep their places");
    claim(-1).await;
    let released = pass(&case, &cut, false).await;
    assert_eq!(messages(&released), ids(&[claimed, later]));
    case.start_turn(&c, "turn-2").await;
    assert!(run_of(&case, claimed).await.is_some());
    case.finish().await;
}

/// The continuation that waits for its turn is enough: the server knows about the cut turn only
/// until it is admitted.
#[tokio::test]
async fn held_inputs_wait_for_a_continuation_that_has_not_started() {
    let (case, c, run) = busy().await;
    let input = owner_input(&case, &c, "held").await;
    case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
    let cut = boundary(&case, run).await;
    let grant = ReleasedContinuation {
        source_run_id: RunId(run),
        provider_generation: 0,
    };
    let crate::CutTurn::Continued(message) = case.store().continue_cut_turn(&grant).await.unwrap()
    else {
        panic!("not continued");
    };
    assert_eq!(pass(&case, &cut, false).await.parked.len(), 1);
    // Taken out of line, for example because its timer was turned off: nothing to wait for.
    sql(&case, "UPDATE execution_window_queue SET state='withdrawn',withdrawal='input_unavailable' WHERE message_id=?", message.0).await;
    assert_eq!(messages(&pass(&case, &cut, false).await), ids(&[input]));
    case.finish().await;
}

/// 200 held inputs go before 256 newer ones, twenty in one transaction.
#[tokio::test]
async fn many_held_inputs_go_ahead_of_a_full_queue_in_small_steps() {
    let (case, c, run) = busy().await;
    for n in 0..200 {
        owner_input(&case, &c, &format!("held-{n}")).await;
    }
    case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
    let cut = boundary(&case, run).await;
    sqlx::query("UPDATE execution_window_queue SET state='withdrawn',withdrawal='input_unavailable',position=position+100000")
        .execute(&case.store().pool)
        .await
        .unwrap();
    for n in 0..256 {
        owner_input(&case, &c, &format!("newer-{n}")).await;
    }
    let mut released = 0;
    let mut longest = std::time::Duration::ZERO;
    while released < 200 {
        let at = std::time::Instant::now();
        let pass = case
            .store()
            .release_cut_holds(&cut, rule(false, false), &HashSet::new(), 20)
            .await
            .unwrap();
        assert!(!pass.released.is_empty());
        released += pass.released.len();
        longest = longest.max(at.elapsed());
    }
    // About 50 ms on a busy machine in an unoptimized build; all 200 at once took over 3 s.
    assert!(longest < std::time::Duration::from_secs(1), "{longest:?}");
    let order: Vec<String> = sqlx::query_scalar("SELECT input_request_key FROM execution_window_queue WHERE state='queued' ORDER BY position")
        .fetch_all(&case.store().pool)
        .await
        .unwrap();
    assert_eq!(order.len(), 456);
    assert_eq!(
        (order[0].as_str(), order[200].as_str()),
        ("held-0", "newer-0")
    );
    case.finish().await;
}
