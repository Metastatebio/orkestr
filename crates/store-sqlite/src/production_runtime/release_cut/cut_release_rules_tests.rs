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

#[tokio::test]
async fn an_earlier_input_that_stays_held_keeps_the_later_ones_and_retired_never_run() {
    let (case, c, run) = busy().await;
    let withdrawn = owner_input(&case, &c, "withdrawn").await;
    let retired = owner_input(&case, &c, "retired").await;
    let later = owner_input(&case, &c, "later").await;
    case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
    let cut = boundary(&case, run).await;
    for key in ["window:withdrawn", "window:retired"] {
        case.store()
            .withdraw_queued_execution_window_authenticated(
                case.browser(),
                &c,
                key,
                QueuedWindowWithdrawal::InputUnavailable,
            )
            .await
            .unwrap();
    }
    let retire = |message: Uuid, key: &'static str| {
        let case = &case;
        let c = &c;
        async move {
            case.store()
                .retire_owner_input_for_browser(
                    case.browser(),
                    c,
                    &MessageId(message),
                    &OwnerInputRetirementRequest {
                        request_key: key.into(),
                        reason: "Carried into the continuation".into(),
                    },
                )
                .await
                .unwrap();
        }
    };
    retire(retired, "adapter-carry:retired").await;
    // The adapter's withdrawn intent is not Core's to restore: that input
    // stays held, and the later one does not overtake it.
    let kept = pass(&case, &cut, false).await;
    assert!(kept.released.is_empty());
    assert_eq!(kept.blocked.unwrap().message_id, withdrawn.to_string());
    assert!(held(&case, later).await);
    // The later input stays parked meanwhile: the dispatcher leaves its
    // queued intent alone (review P2-A).
    assert!(kept.parked.contains(&event_of(&case, later).await));
    assert_eq!(intent(&case, later).await.1, "queued");
    // Once that input is carried (retired), the later one follows; the
    // retired ones are never released.
    retire(withdrawn, "adapter-carry:withdrawn").await;
    let released = pass(&case, &cut, false).await;
    assert_eq!(messages(&released), ids(&[later]));
    assert_eq!(released.remaining, 0);
    assert!(held(&case, withdrawn).await && held(&case, retired).await);
    assert!(messages(&pass(&case, &cut, false).await).is_empty());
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
    assert!(refused.released.is_empty());
    assert_eq!(refused.refused, vec![event.clone()]);
    assert_eq!(refused.blocked.unwrap().message_id, timer.to_string());
    assert!(held(&case, timer).await && held(&case, later).await);
    // Both stay parked, so the later intent is never withdrawn meanwhile.
    assert!(refused.parked.contains(&event_of(&case, later).await));
    // While it backs off, the pass names it as the block without retrying.
    let skip = HashSet::from([event]);
    let skipped = case
        .store()
        .release_cut_holds(&cut, rule(false, false), &skip, 50)
        .await
        .unwrap();
    assert!(skipped.refused.is_empty() && skipped.released.is_empty());
    assert_eq!(skipped.blocked.unwrap().message_id, timer.to_string());
    assert!(skipped.parked.contains(&event_of(&case, later).await));
    // Once the wait for a blocker is over, it is passed over and stays held;
    // the later input follows (review P2-B).
    let over = case
        .store()
        .release_cut_holds(&cut, rule(false, true), &skip, 50)
        .await
        .unwrap();
    assert_eq!(messages(&over), ids(&[later]));
    assert_eq!(over.skipped[0].message_id, timer.to_string());
    assert_eq!(
        over.skipped[0].disposition,
        Some("intent restore was still backing off at the cut deadline")
    );
    assert!(over.parked.is_empty() && over.blocked.is_none());
    assert_eq!(over.remaining, 0);
    assert!(held(&case, timer).await && !held(&case, later).await);
    case.finish().await;
}

#[tokio::test]
async fn a_joined_input_blocks_until_the_deadline_then_is_passed_over() {
    let (case, c, run) = busy().await;
    let joined = owner_input(&case, &c, "joined").await;
    let later = owner_input(&case, &c, "later").await;
    case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
    let cut = boundary(&case, run).await;
    // The joined message has no intent of its own (its window took it).
    sqlx::query("DELETE FROM execution_window_queue WHERE message_id=?")
        .bind(joined.to_string())
        .execute(&case.store().pool)
        .await
        .unwrap();
    let kept = pass(&case, &cut, false).await;
    assert_eq!(kept.blocked.unwrap().message_id, joined.to_string());
    assert!(kept.parked.contains(&event_of(&case, later).await));
    let over = case
        .store()
        .release_cut_holds(&cut, rule(false, true), &HashSet::new(), 50)
        .await
        .unwrap();
    assert_eq!(messages(&over), ids(&[later]));
    assert_eq!(over.skipped[0].message_id, joined.to_string());
    assert!(held(&case, joined).await);
    // It is retired: visible, and never run, even when a restart accepts the
    // cut again and a fresh pass would otherwise release it.
    let state: String = sqlx::query_scalar("SELECT state FROM reasoning_inbox WHERE message_id=?")
        .bind(joined.to_string())
        .fetch_one(&case.store().pool)
        .await
        .unwrap();
    assert_eq!(state, "retired");
    case.start_turn(&c, "turn-2").await;
    assert_eq!(case.running_run(&c).await.1, later);
    let mut case = case;
    case.restart().await;
    let again = pass(&case, &cut, false).await;
    assert!(again.released.is_empty() && again.blocked.is_none());
    assert_eq!(again.remaining, 0);
    assert_eq!(run_of(&case, joined).await, None);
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

/// A message the closed window had taken cannot get a second window. The cut
/// pass lets the later ones go ahead and leaves it to the WhatsApp recovery,
/// which retires it together with its notice.
#[tokio::test]
async fn a_joined_whatsapp_message_is_left_to_the_recovery() {
    let (case, c, run) = busy().await;
    let joined = whatsapp_input(&case, &c, "a").await;
    let later = whatsapp_input(&case, &c, "b").await;
    case.stop_turn(&c, &release_key(run), Cut::Guarded).await;
    let cut = boundary(&case, run).await;
    sql(
        &case,
        "DELETE FROM execution_window_queue WHERE message_id=?",
        joined,
    )
    .await;
    assert!(pass(&case, &cut, false).await.released.is_empty());
    let over = case
        .store()
        .release_cut_holds(&cut, rule(false, true), &HashSet::new(), 50)
        .await
        .unwrap();
    assert_eq!(messages(&over), ids(&[later]));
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
