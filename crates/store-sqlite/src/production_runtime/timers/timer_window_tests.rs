use super::*;
use crate::history_import::timers::{authority::DurableTimerEnable, *};
use crate::production_runtime::tests::{config, ready, setup, Case};
use orkestr_v2_application::IntakeStore;
use orkestr_v2_contracts::{ConversationId, ExecutionWindowRequest};

#[tokio::test]
async fn timer_context_validation_preserves_store_outage_and_auth_fence() {
    let f = setup().await;
    let scheduler = f.store.authorize_timer_supervisor(&f.token).await.unwrap();
    let namespace = Uuid::new_v4();
    let issuer = scheduler
        .authorize_timer_scheduler(namespace)
        .await
        .unwrap();
    // Break the context query after the transactions themselves can open.
    sqlx::query("ALTER TABLE auth_sessions RENAME TO unavailable_sessions")
        .execute(&f.store.pool)
        .await
        .unwrap();
    for (path, error) in [
        (
            "due timer",
            scheduler
                .due_timer_scheduler_candidates(None, 1)
                .await
                .err(),
        ),
        (
            "timer discovery",
            scheduler.timer_scheduler_candidates(None, 1).await.err(),
        ),
        (
            "trigger discovery",
            scheduler.pending_timer_trigger_namespaces(1).await.err(),
        ),
        ("digest", scheduler.generate_timer_digests().await.err()),
        (
            "timer admission",
            scheduler
                .admit_authorized_timer_turn(&issuer, namespace, false)
                .await
                .err(),
        ),
        (
            "trigger admission",
            scheduler
                .admit_authorized_trigger_turn(&issuer, namespace, false)
                .await
                .err(),
        ),
    ] {
        assert!(
            matches!(error, Some(HistoryError::Unavailable)),
            "{path}: {error:?}"
        );
    }
    assert!(matches!(
        scheduler.authorize_timer_scheduler(namespace).await,
        Err(RuntimeStoreError::Unavailable)
    ));
    sqlx::query("ALTER TABLE unavailable_sessions RENAME TO auth_sessions")
        .execute(&f.store.pool)
        .await
        .unwrap();
    assert!(scheduler
        .due_timer_scheduler_candidates(None, 1)
        .await
        .is_ok());
    f.store.revoke_session(&f.token).await.unwrap();
    assert!(matches!(
        scheduler.due_timer_scheduler_candidates(None, 1).await,
        Err(HistoryError::Unauthorized)
    ));
    assert!(matches!(
        scheduler
            .admit_authorized_timer_turn(&issuer, namespace, false)
            .await,
        Err(HistoryError::Unauthorized)
    ));
    f.store.close().await;
    std::fs::remove_dir_all(f.root).unwrap();
}

async fn enabled(f: &Case, schedule: TimerSchedule, key: &str) -> Uuid {
    let namespace = Uuid::new_v4();
    f.store
        .import_dormant_timer_for(
            &f.token,
            &f.owner,
            &TimerImportRequest {
                namespace,
                source_namespace: "synthetic-v1".into(),
                source_timer_id: format!("timer-{key}"),
                source_enabled: true,
                schedule,
            },
            &TimerTarget {
                conversation_id: f.conversation.clone(),
                label: format!("Synthetic {key}"),
                source_thread_id: "synthetic-thread".into(),
            },
        )
        .await
        .unwrap();
    f.store
        .enable_durable_timer(
            &f.token,
            &f.owner,
            &DurableTimerEnable {
                timer: TimerEnableRequest {
                    namespace,
                    expected_revision: 1,
                    request_key: format!("enable-{key}"),
                    conversation_id: f.conversation.clone(),
                },
                instruction: format!("Synthetic scheduled task {key}"),
            },
        )
        .await
        .unwrap();
    namespace
}
/// Moves the stored next occurrence into the past, as after downtime.
async fn overdue(f: &Case, namespace: Uuid, missed_ms: i64) {
    sqlx::query("UPDATE dormant_timers SET next_due_ms=CAST((julianday('now')-2440587.5)*86400000 AS INTEGER)-? WHERE namespace=?")
        .bind(missed_ms)
        .bind(namespace.to_string())
        .execute(&f.store.pool)
        .await
        .unwrap();
}
async fn count(f: &Case, sql: &str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(&f.store.pool)
        .await
        .unwrap()
}

mod occurrences {
    use super::*;

    #[tokio::test]
    async fn periodic_reads_timer_pages_follow_namespace_order() {
        let f = setup().await;
        let schedule = TimerSchedule::Interval { every_ms: 60_000 };
        let mut ids = [
            enabled(&f, schedule.clone(), "page-a").await,
            enabled(&f, schedule, "page-b").await,
        ];
        ids.sort_unstable();
        let [first, second] = ids;
        // The later namespace is due earlier. Pagination still uses namespaces.
        overdue(&f, first, 1_000).await;
        overdue(&f, second, 2_000).await;
        assert_eq!(
            f.handle
                .due_timer_scheduler_candidates(None, 1)
                .await
                .unwrap(),
            vec![first]
        );
        assert_eq!(
            f.handle
                .due_timer_scheduler_candidates(Some(first), 1)
                .await
                .unwrap(),
            vec![second]
        );
    }

    #[tokio::test]
    async fn many_missed_runs_coalesce_into_one_queued_deep_turn() {
        let f = setup().await;
        let every = 60_000;
        let namespace = enabled(&f, TimerSchedule::Interval { every_ms: every }, "missed").await;
        assert!(f
            .handle
            .due_timer_scheduler_candidates(None, 32)
            .await
            .unwrap()
            .is_empty());
        // A thousand missed minutes.
        overdue(&f, namespace, 1000 * every).await;
        assert_eq!(
            f.handle
                .due_timer_scheduler_candidates(None, 32)
                .await
                .unwrap(),
            vec![namespace]
        );
        let issuer = f.handle.authorize_timer_scheduler(namespace).await.unwrap();
        let receipt = f
            .handle
            .admit_authorized_timer_turn(&issuer, namespace, true)
            .await
            .unwrap();
        assert!(!receipt.duplicate);
        // Exactly one occurrence; the next one is computed from now, not replayed.
        assert!(f
            .handle
            .due_timer_scheduler_candidates(None, 32)
            .await
            .unwrap()
            .is_empty());
        assert!(f
            .handle
            .admit_authorized_timer_turn(&issuer, namespace, true)
            .await
            .is_err());
        assert_eq!(
            count(&f, "SELECT count(*) FROM dormant_timer_inputs").await,
            1
        );
        let queued: (String, String, String) = sqlx::query_as(
            "SELECT request_key,input_request_key,state FROM execution_window_queue",
        )
        .fetch_one(&f.store.pool)
        .await
        .unwrap();
        assert_eq!(
            queued.0,
            format!("timer-window:{}", receipt.input.event_id.0)
        );
        assert_eq!(queued.1, format!("timer:{}", receipt.claim.claim_id));
        assert_eq!(queued.2, "queued");
        let inputs = f
            .store
            .conversation_timer_inputs(&f.token, &f.owner, &f.conversation, 0, 10)
            .await
            .unwrap();
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0].namespace, namespace);
        assert_eq!(inputs[0].request_key, queued.1);
        assert_eq!(inputs[0].window.as_deref(), Some("queued"));
        assert_eq!(inputs[0].label.as_deref(), Some("Synthetic missed"));
        assert!(!inputs[0].held);
        assert!(f
            .store
            .conversation_timer_inputs(&f.token, &f.owner, &f.conversation, inputs[0].sequence, 10)
            .await
            .unwrap()
            .is_empty());
        // Disabling holds the outstanding occurrence; it will never execute.
        f.store
            .revoke_durable_timer(&f.token, &f.owner, namespace, 2, "disable".into())
            .await
            .unwrap();
        let inputs = f
            .store
            .conversation_timer_inputs(&f.token, &f.owner, &f.conversation, 0, 10)
            .await
            .unwrap();
        assert!(inputs[0].held);
        f.store.close().await;
        std::fs::remove_dir_all(f.root).unwrap();
    }

    #[tokio::test]
    async fn overlapping_ticks_admit_one_occurrence() {
        let f = setup().await;
        let namespace = enabled(
            &f,
            TimerSchedule::Interval {
                every_ms: 3_600_000,
            },
            "overlap",
        )
        .await;
        overdue(&f, namespace, 5_000).await;
        let first = f.handle.authorize_timer_scheduler(namespace).await.unwrap();
        let second = f.handle.authorize_timer_scheduler(namespace).await.unwrap();
        let (a, b) = tokio::join!(
            f.handle
                .admit_authorized_timer_turn(&first, namespace, true),
            f.handle
                .admit_authorized_timer_turn(&second, namespace, true),
        );
        assert_eq!(
            [a.is_ok(), b.is_ok()].iter().filter(|ok| **ok).count(),
            1,
            "exactly one tick wins"
        );
        assert_eq!(
            count(&f, "SELECT count(*) FROM dormant_timer_inputs").await,
            1
        );
        assert_eq!(count(&f, "SELECT count(*) FROM messages").await, 1);
        assert_eq!(
            count(&f, "SELECT count(*) FROM execution_window_queue").await,
            1
        );
        f.store.close().await;
        std::fs::remove_dir_all(f.root).unwrap();
    }

    #[tokio::test]
    async fn paused_disabled_and_unqueued_modes_create_no_window_intent() {
        let f = setup().await;
        // Imported but never enabled: dormant, never a candidate.
        let paused = Uuid::new_v4();
        f.store
            .import_dormant_timer_for(
                &f.token,
                &f.owner,
                &TimerImportRequest {
                    namespace: paused,
                    source_namespace: "synthetic-v1".into(),
                    source_timer_id: "paused".into(),
                    source_enabled: true,
                    schedule: TimerSchedule::Interval { every_ms: 60_000 },
                },
                &TimerTarget {
                    conversation_id: f.conversation.clone(),
                    label: "Paused".into(),
                    source_thread_id: "synthetic-thread".into(),
                },
            )
            .await
            .unwrap();
        let disabled = enabled(&f, TimerSchedule::Interval { every_ms: 60_000 }, "disabled").await;
        f.store
            .revoke_durable_timer(&f.token, &f.owner, disabled, 2, "off".into())
            .await
            .unwrap();
        overdue(&f, disabled, 600_000).await;
        assert!(f
            .handle
            .due_timer_scheduler_candidates(None, 32)
            .await
            .unwrap()
            .is_empty());
        let ordinary = enabled(&f, TimerSchedule::Interval { every_ms: 60_000 }, "ordinary").await;
        overdue(&f, ordinary, 1).await;
        let issuer = f.handle.authorize_timer_scheduler(ordinary).await.unwrap();
        f.handle
            .admit_authorized_timer_turn(&issuer, ordinary, false)
            .await
            .unwrap();
        assert_eq!(
            count(&f, "SELECT count(*) FROM dormant_timer_inputs").await,
            1
        );
        assert_eq!(
            count(&f, "SELECT count(*) FROM execution_window_queue").await,
            0
        );
        let listing = f
            .store
            .conversation_timers(&f.token, &f.owner, &f.conversation)
            .await
            .unwrap();
        let states: Vec<_> = listing
            .iter()
            .map(|t| {
                (
                    t.label.clone().unwrap(),
                    t.detail.receipt.state,
                    t.source_enabled,
                )
            })
            .collect();
        assert_eq!(
            states,
            vec![
                ("Paused".into(), TimerState::Paused, true),
                ("Synthetic disabled".into(), TimerState::Disabled, true),
                ("Synthetic ordinary".into(), TimerState::Enabled, true),
            ]
        );
        f.store.close().await;
        std::fs::remove_dir_all(f.root).unwrap();
    }

    #[tokio::test]
    async fn mapping_is_immutable_and_enable_must_target_it() {
        let f = setup().await;
        let namespace = Uuid::new_v4();
        let request = TimerImportRequest {
            namespace,
            source_namespace: "synthetic-v1".into(),
            source_timer_id: "mapped".into(),
            source_enabled: false,
            schedule: TimerSchedule::ZonedClock {
                timezone: "Europe/Berlin".into(),
                weekday: Some(5),
                minute_of_day: 1205,
            },
        };
        let target = TimerTarget {
            conversation_id: f.conversation.clone(),
            label: "Weekly review".into(),
            source_thread_id: "synthetic-thread".into(),
        };
        let first = f
            .store
            .import_dormant_timer_for(&f.token, &f.owner, &request, &target)
            .await
            .unwrap();
        let replay = f
            .store
            .import_dormant_timer_for(&f.token, &f.owner, &request, &target)
            .await
            .unwrap();
        assert_eq!(first, replay);
        assert_eq!(first.state, TimerState::Paused);
        let other = ConversationId(Uuid::new_v4());
        sqlx::query("INSERT INTO conversations(id,owner_id,standalone) VALUES(?,?,1)")
            .bind(other.to_string())
            .bind(f.owner.to_string())
            .execute(&f.store.pool)
            .await
            .unwrap();
        for changed in [
            TimerTarget {
                label: "Renamed".into(),
                ..target.clone()
            },
            TimerTarget {
                conversation_id: other.clone(),
                ..target.clone()
            },
        ] {
            assert!(matches!(
                f.store
                    .import_dormant_timer_for(&f.token, &f.owner, &request, &changed)
                    .await,
                Err(HistoryError::Conflict)
            ));
        }
        let enable = |conversation: ConversationId| DurableTimerEnable {
            timer: TimerEnableRequest {
                namespace,
                expected_revision: 1,
                request_key: format!("enable-{}", conversation.0),
                conversation_id: conversation,
            },
            instruction: "Synthetic weekly review".into(),
        };
        assert!(matches!(
            f.store
                .enable_durable_timer(&f.token, &f.owner, &enable(other))
                .await,
            Err(HistoryError::Conflict)
        ));
        let granted = f
            .store
            .enable_durable_timer(&f.token, &f.owner, &enable(f.conversation.clone()))
            .await
            .unwrap();
        assert_eq!(granted.conversation_id, f.conversation);
        let detail = f
            .store
            .dormant_timer_detail(&f.token, &f.owner, namespace)
            .await
            .unwrap();
        // Friday 20:05 Berlin, strictly in the future.
        let due = detail.receipt.next_due_ms.unwrap();
        let local = jiff::Timestamp::from_millisecond(due)
            .unwrap()
            .to_zoned(jiff::tz::TimeZone::get("Europe/Berlin").unwrap());
        assert_eq!(
            (
                local.weekday().to_monday_one_offset(),
                local.hour(),
                local.minute()
            ),
            (5, 20, 5)
        );
        f.store.close().await;
        std::fs::remove_dir_all(f.root).unwrap();
    }

    #[tokio::test]
    async fn fast_presentation_of_a_timer_never_carries_its_instructions() {
        fast_reads_no_instructions_of("timer:synthetic-claim").await;
    }

    /// It is a message of its own that repeats the timer's request.
    #[tokio::test]
    async fn fast_presentation_of_a_cut_timers_continuation_never_carries_them_either() {
        let (first, run) = (Uuid::new_v4(), Uuid::new_v4());
        fast_reads_no_instructions_of(&format!("timer:release-continue:{first}:{run}")).await;
    }

    async fn fast_reads_no_instructions_of(key: &str) {
        let f = setup().await;
        let roles = f
            .handle
            .ensure_role_bindings(&f.owner, &f.conversation)
            .await
            .unwrap();
        let fast = f
            .handle
            .confirm_native_session(NativeSessionConfirmation {
                session_id: roles.fast.session_id,
                expected_generation: roles.fast.generation,
                native_session_id: "synthetic-native-fast".into(),
                protocol_version: "codex-rpc-1".into(),
                source_event_key: "fast-ready:1".into(),
            })
            .await
            .unwrap();
        use orkestr_v2_application::IntakeStore;
        f.store
            .admit(
                &f.owner,
                &f.conversation,
                &orkestr_v2_contracts::MessageInput {
                    client_message_id: key.into(),
                    text: "Synthetic scheduled task with side effects".into(),
                },
            )
            .await
            .unwrap();
        let row = sqlx::query(
            "SELECT id,message_id,sequence FROM events WHERE conversation_id=? AND kind='message_accepted'",
        )
        .bind(f.conversation.to_string())
        .fetch_one(&f.store.pool)
        .await
        .unwrap();
        let (event, message): (String, String) = (row.get("id"), row.get("message_id"));
        if key == "timer:synthetic-claim" {
            // Mark it as a timer occurrence (provenance rows elided for this unit).
            let mut connection = f.store.pool.acquire().await.unwrap();
            sqlx::query("PRAGMA foreign_keys=OFF")
                .execute(&mut *connection)
                .await
                .unwrap();
            sqlx::query("INSERT INTO dormant_timer_inputs(claim_id,owner_id,namespace,generation,input_digest,message_id,event_id,scope_sequence) VALUES(?,?,?,1,?,?,?,?)")
            .bind(Uuid::new_v4().to_string()).bind(f.owner.to_string()).bind(Uuid::new_v4().to_string())
            .bind("0".repeat(64)).bind(&message).bind(&event).bind(row.get::<i64, _>("sequence"))
            .execute(&mut *connection).await.unwrap();
            sqlx::query("PRAGMA foreign_keys=ON")
                .execute(&mut *connection)
                .await
                .unwrap();
            drop(connection);
        }
        let admitted = f
            .handle
            .admit_fast(
                &f.token,
                &FastAdmissionInput {
                    source_message_id: orkestr_v2_contracts::MessageId(message.parse().unwrap()),
                    source_event_id: orkestr_v2_contracts::EventId(event.parse().unwrap()),
                    fast_binding_id: fast.session_id,
                    expected_binding_generation: fast.generation,
                    request_key: "fast-timer-text".into(),
                },
            )
            .await
            .unwrap();
        let DispatchClaimResult::Reserved(reserved) = f
            .handle
            .claim_provider_dispatch(&admitted, "fast-timer-text")
            .await
            .unwrap()
        else {
            panic!("fast dispatch not reserved")
        };
        let ExecutionConsumption::Dispatch(capability) =
            f.handle.consume_execution(&reserved).await.unwrap()
        else {
            panic!("fast dispatch not consumed")
        };
        assert_eq!(capability.text(), dispatch::FAST_TIMER_TEXT);
        assert!(!capability.text().contains("side effects"));
        f.store.close().await;
        std::fs::remove_dir_all(f.root).unwrap();
    }
}

mod retry {
    use super::*;

    /// The opener lost the window before any run: a fresh process marks it
    /// uncertain past its deadline and closes it as a failed open.
    async fn fail_open(
        f: &Case,
        browser: &str,
        window: Uuid,
        generation: u64,
    ) -> orkestr_v2_contracts::ExecutionWindowReconciliation {
        use orkestr_v2_contracts::{
            ExecutionWindowReconciliationActor as Actor,
            ExecutionWindowReconciliationDecision as Decision,
        };
        sqlx::query("UPDATE execution_windows SET opened_at_ms=opened_at_ms-900001,work_deadline_ms=work_deadline_ms-900001,expires_at_ms=expires_at_ms-900001 WHERE id=?")
            .bind(window.to_string())
            .execute(&f.store.pool)
            .await
            .unwrap();
        let fresh = Store::open(&f.root.join("core.sqlite3")).await.unwrap();
        fresh
            .reconcile_execution_window_authenticated(browser, &f.conversation, window, generation)
            .await
            .unwrap();
        let StrandedExecutionWindow::Pending(plan) = fresh
            .plan_stranded_execution_window_authenticated(
                browser,
                &f.conversation,
                window,
                generation,
                Decision::AbandonUnaccepted,
                Actor::Startup,
            )
            .await
            .unwrap()
        else {
            panic!("a failed open must plan")
        };
        fresh
            .reconcile_stranded_execution_window_authenticated(
                browser,
                &plan,
                Decision::AbandonUnaccepted,
                Actor::Startup,
            )
            .await
            .unwrap()
    }

    async fn queue_row(f: &Case) -> (String, Option<String>) {
        sqlx::query_as("SELECT state,window_id FROM execution_window_queue")
            .fetch_one(&f.store.pool)
            .await
            .unwrap()
    }

    /// A window for message A fails to open while message B waits. A keeps its
    /// place and goes first in the next window, however often that happens.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_message_whose_window_failed_to_open_stays_ahead_of_the_next_one() {
        let f = setup().await;
        let browser = "synthetic-browser-message-order";
        f.store.save_session(browser, &f.owner).await.unwrap();
        ready(&f).await;
        let mut requests = Vec::new();
        for name in ["a", "b"] {
            let key = format!("whatsapp-ingress:{}", name.repeat(64));
            let receipt = f
                .store
                .admit(
                    &f.owner,
                    &f.conversation,
                    &orkestr_v2_contracts::MessageInput {
                        client_message_id: key.clone(),
                        text: format!("Message {name}"),
                    },
                )
                .await
                .unwrap()
                .receipt;
            let request = ExecutionWindowRequest {
                request_key: format!("{key}:window"),
                input_message_id: receipt.message_id,
                input_event_id: receipt.event_id,
                input_request_key: key,
                expected_generation: 0,
                window_id: None,
                predecessor_window_id: None,
            };
            f.store
                .enqueue_execution_window_authenticated(browser, &f.conversation, &request)
                .await
                .unwrap();
            requests.push(request);
        }
        let [a, b] = [&requests[0], &requests[1]];
        let mut request = a.clone();
        let mut store = f.store.clone();
        for attempt in 1..=6u64 {
            let window = store
                .admit_execution_window_authenticated(browser, &f.conversation, &request)
                .await
                .unwrap()
                .status;
            let failed = fail_open(&f, browser, window.window_id, attempt).await;
            assert!(failed.open_failure_cause.is_some());
            assert_eq!(
                failed.released_input_event_ids,
                vec![a.input_event_id.clone()]
            );
            let waiting = f
                .store
                .execution_window_queue_authenticated(browser, Some(&f.conversation))
                .await
                .unwrap();
            let keys: Vec<_> = waiting.iter().map(|row| row.request_key.clone()).collect();
            let retry = format!("{}:retry{attempt}", a.request_key);
            assert_eq!(keys, [retry.clone(), b.request_key.clone()]);
            request = ExecutionWindowRequest {
                request_key: retry,
                expected_generation: attempt,
                predecessor_window_id: Some(window.window_id),
                ..a.clone()
            };
            // The failed window's lease ran out together with its deadlines.
            sqlx::query("UPDATE production_supervisors SET lease_deadline_ms=0")
                .execute(&f.store.pool)
                .await
                .unwrap();
            store = Store::open(&f.root.join("core.sqlite3")).await.unwrap();
            store
                .rebootstrap_execution_window_authenticated(
                    browser,
                    &f.conversation,
                    config(ProductionTakeover::First),
                )
                .await
                .unwrap();
        }
        f.store.close().await;
        std::fs::remove_dir_all(f.root).unwrap();
    }

    /// Production 04:43Z/05:43Z: a timer window failed to open (its Fast
    /// companion never became ready) and the occurrence was written off. Nothing
    /// of it ran, so its Deep intent is queued again, after every failure.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_timer_whose_window_failed_to_open_is_retried() {
        use orkestr_v2_contracts::ExecutionWindowOpenFailureCause as Cause;
        let f = setup().await;
        let browser = "synthetic-browser-timer-retry";
        f.store.save_session(browser, &f.owner).await.unwrap();
        ready(&f).await;
        let namespace = enabled(&f, TimerSchedule::Interval { every_ms: 60_000 }, "retry").await;
        overdue(&f, namespace, 1).await;
        let issuer = f.handle.authorize_timer_scheduler(namespace).await.unwrap();
        let timer = f
            .handle
            .admit_authorized_timer_turn(&issuer, namespace, true)
            .await
            .unwrap();
        let event = timer.input.event_id.clone();
        // Exactly what the server's queue dispatcher admits for the intent.
        let request = |generation: u64, predecessor: Option<Uuid>| ExecutionWindowRequest {
            request_key: match generation {
                0 => format!("timer-window:{}", event.0),
                _ => format!("timer-window:{}:retry1", event.0),
            },
            input_message_id: timer.input.message_id.clone(),
            input_event_id: event.clone(),
            input_request_key: format!("timer:{}", timer.claim.claim_id),
            expected_generation: generation,
            window_id: None,
            predecessor_window_id: predecessor,
        };
        let first = f
            .store
            .admit_execution_window_authenticated(browser, &f.conversation, &request(0, None))
            .await
            .unwrap()
            .status;
        assert_eq!(
            queue_row(&f).await,
            ("dispatched".into(), Some(first.window_id.to_string()))
        );
        let credential = f
            .handle
            .issue_execution_window_credential(
                &f.token,
                first.window_id,
                1,
                "timer-retry-boot",
                first.expires_at_ms,
                &"a".repeat(64),
            )
            .await
            .unwrap();
        f.handle
            .bind_execution_window(&f.token, &credential)
            .await
            .unwrap();
        // Setup fails before any run; the window is closed as a failed open.
        let failed = fail_open(&f, browser, first.window_id, 1).await;
        assert_eq!(failed.open_failure_cause, Some(Cause::SetupIncomplete));
        assert_eq!(failed.released_input_event_ids, vec![event.clone()]);
        assert_eq!(queue_row(&f).await, ("queued".into(), None));
        // The retry is a fresh admission under its own key: the manager keeps the
        // failed window's request as evidence and never sees it replayed changed.
        let queued = f
            .store
            .execution_window_queue_authenticated(browser, Some(&f.conversation))
            .await
            .unwrap();
        assert_eq!(
            queued[0].request_key,
            format!("timer-window:{}:retry1", event.0)
        );
        assert!(f
            .store
            .queued_execution_window_authenticated(
                browser,
                &f.conversation,
                &ExecutionWindowRequest {
                    request_key: queued[0].request_key.clone(),
                    ..request(0, None)
                },
            )
            .await
            .unwrap()
            .is_some());
        let listed = f
            .store
            .conversation_timer_inputs(browser, &f.owner, &f.conversation, 0, 10)
            .await
            .unwrap();
        assert_eq!(listed[0].window.as_deref(), Some("queued"));
        // The dispatcher opens the next window for the same occurrence.
        let fresh = Store::open(&f.root.join("core.sqlite3")).await.unwrap();
        let bootstrap = fresh
            .rebootstrap_execution_window_authenticated(
                browser,
                &f.conversation,
                config(ProductionTakeover::First),
            )
            .await
            .unwrap();
        let second = fresh
            .admit_execution_window_authenticated(
                browser,
                &f.conversation,
                &request(1, Some(first.window_id)),
            )
            .await
            .unwrap()
            .status;
        assert_eq!(second.generation, 2);
        assert_eq!(
            queue_row(&f).await,
            ("dispatched".into(), Some(second.window_id.to_string()))
        );
        let grant = bootstrap
            .store()
            .issue_execution_window_credential(
                bootstrap.credential(),
                second.window_id,
                2,
                "timer-retry-boot-2",
                second.expires_at_ms,
                &"d".repeat(64),
            )
            .await
            .unwrap();
        bootstrap
            .store()
            .bind_execution_window(bootstrap.credential(), &grant)
            .await
            .unwrap();
        // The retry fails to open too: one archive row per failure, and the
        // occurrence waits for its next window.
        let again = fail_open(&f, browser, second.window_id, 2).await;
        assert_eq!(again.open_failure_cause, Some(Cause::SetupIncomplete));
        assert_eq!(again.released_input_event_ids, vec![event.clone()]);
        assert_eq!(queue_row(&f).await, ("queued".into(), None));
        let queued = f
            .store
            .execution_window_queue_authenticated(browser, Some(&f.conversation))
            .await
            .unwrap();
        assert_eq!(
            queued[0].request_key,
            format!("timer-window:{}:retry2", event.0)
        );
        // The dispatcher spaces the attempts from durable evidence.
        let retries = fresh
            .window_open_retries_authenticated(browser)
            .await
            .unwrap();
        assert_eq!(retries[&event].0, 2);
        assert_eq!(
            count(
                &f,
                "SELECT count(*) FROM execution_window_open_failure_inputs"
            )
            .await,
            2
        );
        // Nothing ever ran for it: no run of any role exists.
        assert_eq!(count(&f, "SELECT count(*) FROM production_runs").await, 0);
    }

    /// 2026-10-26: the retry window was refused by the manager before admission,
    /// so it never got a credential and stayed `reconciliation_required`. The
    /// server commits Core's failed open locally (the manager has nothing to
    /// retire) and the input goes back in line.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_retry_window_the_manager_never_admitted_closes_and_is_retried() {
        use orkestr_v2_contracts::{
            ExecutionWindowOpenFailureCause as Cause, ExecutionWindowReconciliationActor as Actor,
            ExecutionWindowReconciliationDecision as Decision, ExecutionWindowState,
        };
        let f = setup().await;
        let browser = "synthetic-browser-timer-unadmitted";
        f.store.save_session(browser, &f.owner).await.unwrap();
        ready(&f).await;
        let namespace = enabled(
            &f,
            TimerSchedule::Interval { every_ms: 60_000 },
            "unadmitted",
        )
        .await;
        overdue(&f, namespace, 1).await;
        let issuer = f.handle.authorize_timer_scheduler(namespace).await.unwrap();
        let timer = f
            .handle
            .admit_authorized_timer_turn(&issuer, namespace, true)
            .await
            .unwrap();
        let event = timer.input.event_id.clone();
        let request =
            |key: String, generation: u64, predecessor: Option<Uuid>| ExecutionWindowRequest {
                request_key: key,
                input_message_id: timer.input.message_id.clone(),
                input_event_id: event.clone(),
                input_request_key: format!("timer:{}", timer.claim.claim_id),
                expected_generation: generation,
                window_id: None,
                predecessor_window_id: predecessor,
            };
        let first = f
            .store
            .admit_execution_window_authenticated(
                browser,
                &f.conversation,
                &request(format!("timer-window:{}", event.0), 0, None),
            )
            .await
            .unwrap()
            .status;
        // As in production: the first window was admitted, bound, then its Fast
        // setup failed.
        let credential = f
            .handle
            .issue_execution_window_credential(
                &f.token,
                first.window_id,
                1,
                "timer-unadmitted-boot",
                first.expires_at_ms,
                &"a".repeat(64),
            )
            .await
            .unwrap();
        f.handle
            .bind_execution_window(&f.token, &credential)
            .await
            .unwrap();
        fail_open(&f, browser, first.window_id, 1).await;
        let key = f
            .store
            .execution_window_queue_authenticated(browser, Some(&f.conversation))
            .await
            .unwrap()[0]
            .request_key
            .clone();
        assert_eq!(key, format!("timer-window:{}:retry1", event.0));
        let queued = f
            .store
            .execution_status(&f.owner, &f.conversation)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(queued.phase, orkestr_v2_contracts::ExecutionPhase::Queued);
        let fresh = Store::open(&f.root.join("core.sqlite3")).await.unwrap();
        fresh
            .rebootstrap_execution_window_authenticated(
                browser,
                &f.conversation,
                config(ProductionTakeover::First),
            )
            .await
            .unwrap();
        let second = fresh
            .admit_execution_window_authenticated(
                browser,
                &f.conversation,
                &request(key, 1, Some(first.window_id)),
            )
            .await
            .unwrap()
            .status;
        // Manager admission refused: no credential is ever issued for it.
        let restarted = Store::open(&f.root.join("core.sqlite3")).await.unwrap();
        restarted
            .reconcile_execution_window_authenticated(browser, &f.conversation, second.window_id, 2)
            .await
            .unwrap();
        let StrandedExecutionWindow::Pending(plan) = restarted
            .plan_stranded_execution_window_authenticated(
                browser,
                &f.conversation,
                second.window_id,
                2,
                Decision::AbandonUnaccepted,
                Actor::Owner,
            )
            .await
            .unwrap()
        else {
            panic!("a never-admitted window must plan as a failed open")
        };
        assert_eq!(plan.open_failure_cause, Some(Cause::CredentialUnissued));
        assert_eq!(
            (plan.prior_run_id.as_ref(), plan.terminal_event_id.as_ref()),
            (None, None)
        );
        let closed = restarted
            .reconcile_stranded_execution_window_authenticated(
                browser,
                &plan,
                Decision::AbandonUnaccepted,
                Actor::Owner,
            )
            .await
            .unwrap();
        assert_eq!(closed.released_input_event_ids, vec![event.clone()]);
        let status = restarted
            .execution_window_status_authenticated(browser, &f.conversation)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (status.generation, status.state),
            (2, ExecutionWindowState::Closed)
        );
        // Back in line, not replayed: one queue entry, no window input, no run.
        assert_eq!(queue_row(&f).await, ("queued".into(), None));
        assert_eq!(
            count(
                &f,
                "SELECT count(*) FROM execution_window_open_failure_inputs"
            )
            .await,
            2
        );
        assert_eq!(
            count(&f, "SELECT count(*) FROM execution_window_inputs").await,
            0
        );
        assert_eq!(count(&f, "SELECT count(*) FROM production_runs").await, 0);
        let waiting = restarted
            .execution_status(&f.owner, &f.conversation)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(waiting.phase, orkestr_v2_contracts::ExecutionPhase::Queued);
        f.store.close().await;
        std::fs::remove_dir_all(f.root).unwrap();
    }

    /// 2026-12-25 08:30Z: the notes for four chats asked for their window
    /// directly, it failed to open, and nothing opened the next one. A web
    /// message and a note have no queue entry then; Core makes one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_input_that_opened_its_window_directly_is_queued_after_a_failed_open() {
        let f = setup().await;
        let browser = "synthetic-browser-user-open";
        f.store.save_session(browser, &f.owner).await.unwrap();
        ready(&f).await;
        let request = user_input(&f, "user-open").await;
        let first = f
            .store
            .admit_execution_window_authenticated(browser, &f.conversation, &request)
            .await
            .unwrap()
            .status;
        let credential = f
            .handle
            .issue_execution_window_credential(
                &f.token,
                first.window_id,
                1,
                "user-open-boot",
                first.expires_at_ms,
                &"a".repeat(64),
            )
            .await
            .unwrap();
        f.handle
            .bind_execution_window(&f.token, &credential)
            .await
            .unwrap();
        fail_open(&f, browser, first.window_id, 1).await;
        assert_eq!(queue_row(&f).await, ("queued".into(), None));
        let waiting = f
            .store
            .execution_window_queue_authenticated(browser, Some(&f.conversation))
            .await
            .unwrap();
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0].input_event_id, request.input_event_id);
        assert_eq!(
            waiting[0].request_key,
            format!("window-retry:{}:retry1", request.input_event_id.0)
        );
        // The sender asks again under its own key: the same place in line.
        let again = f
            .store
            .enqueue_execution_window_authenticated(browser, &f.conversation, &request)
            .await
            .unwrap();
        assert_eq!(again.request_key, waiting[0].request_key);
        assert_eq!(
            count(&f, "SELECT count(*) FROM execution_window_queue").await,
            1
        );
        let asked = f
            .store
            .queued_execution_window_authenticated(browser, &f.conversation, &request)
            .await
            .unwrap()
            .expect("the sender sees Core's own retry");
        assert_eq!(asked.request_key, waiting[0].request_key);
        let state = f
            .store
            .input_state_for_browser(browser, &f.conversation, &request.input_message_id)
            .await
            .unwrap();
        assert_eq!((state.state, state.reason), ("waiting", None));
        // A scan leaves an input alone that already waits.
        let scan = f
            .store
            .requeue_waiting_inputs_authenticated(browser)
            .await
            .unwrap();
        assert_eq!(scan, WaitingInputs::default());
        assert_eq!(count(&f, "SELECT count(*) FROM production_runs").await, 0);
        f.store.close().await;
        std::fs::remove_dir_all(f.root).unwrap();
    }

    async fn user_input(f: &Case, key: &str) -> ExecutionWindowRequest {
        use orkestr_v2_application::IntakeStore;
        let receipt = f
            .store
            .admit(
                &f.owner,
                &f.conversation,
                &orkestr_v2_contracts::MessageInput {
                    client_message_id: key.into(),
                    text: "synthetic user input".into(),
                },
            )
            .await
            .unwrap()
            .receipt;
        ExecutionWindowRequest {
            request_key: format!("window:{key}"),
            input_message_id: receipt.message_id,
            input_event_id: receipt.event_id,
            input_request_key: key.into(),
            expected_generation: 0,
            window_id: None,
            predecessor_window_id: None,
        }
    }

    async fn accepted_ago(f: &Case, request: &ExecutionWindowRequest, seconds: i64) {
        sqlx::query(
            "UPDATE events SET occurred_at=strftime('%Y-%m-%dT%H:%M:%fZ','now',?) WHERE id=?",
        )
        .bind(format!("-{seconds} seconds"))
        .bind(request.input_event_id.to_string())
        .execute(&f.store.pool)
        .await
        .unwrap();
    }

    /// The turn's process claimed the input and died before it began the run.
    async fn claim(f: &Case, request: &ExecutionWindowRequest, lapses_in_ms: i64) {
        let changed = sqlx::query(
            "UPDATE reasoning_inbox SET state='claimed',claim_generation=claim_generation+1,
                 claim_deadline_ms=CAST((julianday('now')-2440587.5)*86400000 AS INTEGER)+?,
                 claimant_session_id=(SELECT b.id FROM session_bindings b
                     WHERE b.conversation_id=reasoning_inbox.conversation_id AND b.role='deep' LIMIT 1)
             WHERE event_id=? AND state='queued'",
        )
        .bind(lapses_in_ms)
        .bind(request.input_event_id.to_string())
        .execute(&f.store.pool)
        .await
        .unwrap()
        .rows_affected();
        assert_eq!(changed, 1);
    }

    async fn inbox(f: &Case, request: &ExecutionWindowRequest) -> (String, Option<i64>, i64) {
        sqlx::query_as(
            "SELECT state,claim_deadline_ms,claim_generation FROM reasoning_inbox WHERE event_id=?",
        )
        .bind(request.input_event_id.to_string())
        .fetch_one(&f.store.pool)
        .await
        .unwrap()
    }

    /// A crash between the claim and the run: the claim ends with the window,
    /// or, if it has not lapsed by then, with the scan after it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_input_claimed_by_a_turn_that_never_began_is_queued_again() {
        for lapses_in_ms in [-1, 600_000] {
            let f = setup().await;
            let browser = "synthetic-browser-claimed";
            f.store.save_session(browser, &f.owner).await.unwrap();
            ready(&f).await;
            let request = user_input(&f, "claimed").await;
            accepted_ago(&f, &request, 3_600).await;
            let state = async || {
                let found = f
                    .store
                    .input_state_for_browser(browser, &f.conversation, &request.input_message_id)
                    .await
                    .unwrap();
                found.state
            };
            let scan = async || {
                let found = f.store.requeue_waiting_inputs_authenticated(browser).await;
                found.unwrap().requeued.len()
            };
            let window = f
                .store
                .admit_execution_window_authenticated(browser, &f.conversation, &request)
                .await
                .unwrap()
                .status;
            let credential = f
                .handle
                .issue_execution_window_credential(
                    &f.token,
                    window.window_id,
                    1,
                    "claimed-boot",
                    window.expires_at_ms,
                    &"a".repeat(64),
                )
                .await
                .unwrap();
            f.handle
                .bind_execution_window(&f.token, &credential)
                .await
                .unwrap();
            claim(&f, &request, lapses_in_ms).await;
            // The window may still begin the turn: nobody takes the claim back.
            assert_eq!(scan().await, 0);
            assert_eq!(inbox(&f, &request).await.0, "claimed");
            assert_eq!(state().await, "running");
            fail_open(&f, browser, window.window_id, 1).await;
            if lapses_in_ms > 0 {
                assert_eq!(scan().await, 0, "not before the claim has lapsed");
                assert_eq!(state().await, "running");
                sqlx::query("UPDATE reasoning_inbox SET claim_deadline_ms=1 WHERE event_id=?")
                    .bind(request.input_event_id.to_string())
                    .execute(&f.store.pool)
                    .await
                    .unwrap();
                assert_eq!(state().await, "waiting");
                assert_eq!(scan().await, 1);
            }
            assert_eq!(inbox(&f, &request).await, ("queued".into(), None, 1));
            assert_eq!(queue_row(&f).await, ("queued".into(), None));
            assert_eq!(state().await, "waiting");
            assert_eq!(count(&f, "SELECT count(*) FROM production_runs").await, 0);
            f.store.close().await;
            std::fs::remove_dir_all(f.root).unwrap();
        }
    }

    /// Inputs an earlier process of Core left without a window: started when
    /// younger than a day, only reported when older, untouched while their
    /// sender may still be asking for the window.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_scan_starts_waiting_inputs_of_the_last_day_and_reports_older_ones() {
        let f = setup().await;
        let browser = "synthetic-browser-scan";
        f.store.save_session(browser, &f.owner).await.unwrap();
        ready(&f).await;
        let old = user_input(&f, "old").await;
        accepted_ago(&f, &old, 86_400 + 60).await;
        claim(&f, &old, -1).await;
        let recent = user_input(&f, "recent").await;
        accepted_ago(&f, &recent, 3_600).await;
        let new = user_input(&f, "new").await;
        accepted_ago(&f, &new, 30).await;
        let scan = f
            .store
            .requeue_waiting_inputs_authenticated(browser)
            .await
            .unwrap();
        let chat = f.conversation.to_string();
        assert_eq!(
            scan.requeued,
            [(chat.clone(), recent.input_event_id.to_string())]
        );
        assert_eq!(
            scan.left,
            [LeftInput {
                conversation: chat,
                event: old.input_event_id.to_string(),
                cause: "too_old",
            }]
        );
        let again = f
            .store
            .requeue_waiting_inputs_authenticated(browser)
            .await
            .unwrap();
        assert!(again.requeued.is_empty());
        assert_eq!(
            count(&f, "SELECT count(*) FROM execution_window_queue").await,
            1
        );
        for (request, state, reason) in [
            (&old, "not_run", Some("too_old")),
            (&recent, "waiting", None),
            (&new, "waiting", None),
        ] {
            let found = f
                .store
                .input_state_for_browser(browser, &f.conversation, &request.input_message_id)
                .await
                .unwrap();
            assert_eq!((found.state, found.reason.as_deref()), (state, reason));
        }
        f.store
            .retire_owner_input_for_browser(
                browser,
                &f.conversation,
                &old.input_message_id,
                &orkestr_v2_contracts::OwnerInputRetirementRequest {
                    request_key: "settle-old".into(),
                    reason: "synthetic retirement".into(),
                },
            )
            .await
            .unwrap();
        let retired = f
            .store
            .input_state_for_browser(browser, &f.conversation, &old.input_message_id)
            .await
            .unwrap();
        assert_eq!(
            (retired.state, retired.reason.as_deref()),
            ("not_run", Some("synthetic retirement"))
        );
        // Its window opened meanwhile by another way: the scan keeps off.
        let window = f
            .store
            .admit_execution_window_authenticated(browser, &f.conversation, &new)
            .await
            .unwrap()
            .status;
        assert_eq!(window.generation, 1);
        accepted_ago(&f, &new, 3_600).await;
        let busy = f
            .store
            .requeue_waiting_inputs_authenticated(browser)
            .await
            .unwrap();
        assert!(busy.requeued.is_empty());
        f.store.close().await;
        std::fs::remove_dir_all(f.root).unwrap();
    }
}
