use super::*;
use orkestr_v2_contracts::{
    AcceptanceStatus, ConversationId, InputAuthor, OwnerInputRetirementState,
};
use std::cell::{Cell, RefCell};

const INPUT: &str = "11111111-0000-4000-8000-000000000001";
const RUN: &str = "11111111-0000-4000-8000-000000000002";
const COMPLETION: &str = "11111111-0000-4000-8000-000000000003";

#[derive(Default)]
struct Fake {
    checks: Cell<usize>,
    owned_checks: usize,
    moved_on: bool,
    applied: RefCell<Vec<&'static str>>,
}

impl Effects for Fake {
    async fn check_route(&self) -> Result<()> {
        self.checks.set(self.checks.get() + 1);
        if self.checks.get() <= self.owned_checks {
            Ok(())
        } else {
            Err(RuntimeStoreError::Fenced)
        }
    }

    async fn accept(&self, request: &ExecutionAcceptanceRequest) -> Result<()> {
        assert_eq!(request.run_id.to_string(), RUN);
        assert_eq!(request.completion_event_id.to_string(), COMPLETION);
        assert_eq!(request.expected_revision, 9);
        assert!(request.is_valid());
        self.applied.borrow_mut().push("accept");
        Ok(())
    }

    async fn readmit(
        &self,
        admission: &notices::Admission,
        now_ms: i64,
    ) -> Result<Option<Readmitted>> {
        assert_eq!(admission.text, "Continue this work.");
        assert_eq!(admission.retry_of.as_deref(), Some(INPUT));
        assert_eq!(admission.continuation_source_run_id.as_deref(), Some(RUN));
        assert_eq!(admission.expected_provider_generation, Some(4));
        assert_eq!(admission.author, Some(InputAuthor::Member));
        assert_eq!(now_ms, 1_000);
        self.applied.borrow_mut().push("readmit");
        if self.moved_on {
            return Ok(None);
        }
        Ok(Some(Readmitted {
            receipt: Receipt {
                message_id: MessageId(Uuid::from_u128(10)),
                event_id: EventId(Uuid::from_u128(11)),
                sequence: 14,
                status: AcceptanceStatus::Accepted,
                disposition: None,
            },
            window: Some(Uuid::from_u128(12)),
        }))
    }

    async fn retire(
        &self,
        message: &MessageId,
        request: &OwnerInputRetirementRequest,
    ) -> Result<OwnerInputRetirementReceipt> {
        self.applied.borrow_mut().push("retire");
        Ok(OwnerInputRetirementReceipt {
            retirement_id: Uuid::from_u128(21),
            conversation_id: ConversationId(Uuid::from_u128(22)),
            message_id: message.clone(),
            event_id: EventId(Uuid::from_u128(23)),
            scope_sequence: 13,
            reason: request.reason.clone(),
            state: OwnerInputRetirementState::Retired,
            retired_at_ms: 999,
            duplicate: false,
        })
    }
}

fn scenario() -> (ObserverState, DriveReport) {
    let mut state = ObserverState::default();
    state
        .notices
        .rows
        .push(crate::whatsapp::egress::recovery::InputState {
            remote_id: INPUT.into(),
            phase: "queued".into(),
            ..Default::default()
        });
    state.notices.admissions.push(notices::Admission {
        input: INPUT.into(),
        text: "Continue this work.".into(),
        author: Some(InputAuthor::Member),
        retry_of: Some(INPUT.into()),
        continuation_source_run_id: Some(RUN.into()),
        expected_provider_generation: Some(4),
    });
    let core = vec![
        CoreAction::Retire {
            message_id: INPUT.into(),
            reason: "retry".into(),
        },
        CoreAction::Readmit {
            message_id: INPUT.into(),
            text: "Continue this work.".into(),
        },
        CoreAction::Accept {
            run_id: RUN.into(),
            completion_event_id: COMPLETION.into(),
            expected_revision: 9,
        },
    ];
    (
        state,
        DriveReport {
            core,
            ..Default::default()
        },
    )
}

#[tokio::test]
async fn owned_actions_apply_once_and_admission_reaches_the_watches() {
    let effects = Fake {
        owned_checks: 3,
        ..Default::default()
    };
    let (mut state, mut report) = scenario();
    report.core.extend(report.core.clone());
    apply_actions(&effects, &mut state, &mut report, 1_000).await;
    assert!(!report.fenced && report.errors.is_empty());
    assert_eq!(*effects.applied.borrow(), ["retire", "readmit", "accept"]);
    assert_eq!(effects.checks.get(), 3);
    assert!(state.notices.admissions.is_empty());
    let row = &state.notices.rows[0];
    assert_eq!(
        row.intake_message(),
        Some(Uuid::from_u128(10).to_string().as_str())
    );
    assert_eq!(
        row.intake_event(),
        Some(Uuid::from_u128(11).to_string().as_str())
    );
    assert_eq!(
        row.own_window(),
        Some(Uuid::from_u128(12).to_string().as_str())
    );
    assert_eq!(row.cursor, Some(13));
    assert_eq!(
        state.answers.inputs[0].original_input.as_deref(),
        Some(INPUT)
    );
}

#[tokio::test]
async fn unowned_actions_never_run_and_a_handoff_stops_the_pass() {
    for owned_checks in [0, 1] {
        let effects = Fake {
            owned_checks,
            ..Default::default()
        };
        let (mut state, mut report) = scenario();
        apply_actions(&effects, &mut state, &mut report, 1_000).await;
        assert!(report.fenced);
        assert_eq!(effects.checks.get(), owned_checks + 1);
        assert_eq!(*effects.applied.borrow(), ["retire"][..owned_checks]);
        assert_eq!(state.notices.admissions.len(), 1);
        assert!(state.answers.inputs.is_empty());
    }
}

/// Another turn took the session of a cut turn first: Core refuses the
/// continuation for good. It is not asked again; the next pass tells the chat.
#[tokio::test]
async fn a_refused_continuation_is_not_asked_again() {
    let effects = Fake {
        owned_checks: 9,
        moved_on: true,
        ..Default::default()
    };
    let (mut state, mut report) = scenario();
    let again = report.core.clone();
    apply_actions(&effects, &mut state, &mut report, 1_000).await;
    assert!(report.errors.is_empty() && state.notices.admissions.is_empty());
    assert!(state.notices.refused_continuations.contains(INPUT));
    assert!(state.answers.inputs.is_empty());
    let mut report = DriveReport {
        core: again,
        ..Default::default()
    };
    apply_actions(&effects, &mut state, &mut report, 1_000).await;
    let applied = effects.applied.borrow();
    assert_eq!(applied.iter().filter(|a| **a == "readmit").count(), 1);
}
