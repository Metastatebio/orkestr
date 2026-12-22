//! What a managed result release that did not go through means for its run.

// A definite refusal ([`ResultRefused`]) means the manager never authorized the result, so
// nothing can be replayed or applied twice. Only that delivery fails and the run continues: the
// Deep loop keeps polling `managed_pending`, and the agent's tool call is answered by the
// manager (outcome `unknown` at the caller's deadline, or `cancelled` if the run's managed
// scope closes first), never by a replay. A release Root did not answer in time pauses nothing
// either (`settle_unanswered_release`): Core keeps no release state, and Root's own record
// shows whether it authorized the result. Any other unknown release (malformed answer, a Core
// commit that failed after the frame was written) still pauses the window.
use crate::window_runtime::manager_client::{ManagerError, ResultRefused};
use crate::window_runtime::manager_stall::{across_stall, STALL_GRACE};

impl super::ManagedTools {
    /// A result release that Root did not answer in time. Core keeps no release
    /// state (its fence only re-checks the completed operation and writes the
    /// frame), and the release is never replayed, so the run continues whatever
    /// Root did: an authorized result reaches its caller, otherwise Root answers
    /// the caller itself at the call's deadline. Root's own record (read-only,
    /// asked again across a stall) only tells the operator which it was. This
    /// used to pause the window and cancel the run (2026-12-01).
    pub(super) async fn settle_unanswered_release(
        &self,
        error: ManagerError,
        result: &orkestr_v2_store_sqlite::CompletedManagedOperation,
    ) {
        let Ok(until) = super::super::managed_observation::within(
            self.context.work_deadline(),
            self.parent.lease_deadline_ms(),
            STALL_GRACE,
        ) else {
            eprintln!(
                "owned execution managed result release unanswered ({error:?}); run continues"
            );
            return;
        };
        let (manager, window) = (&self.context.manager, &self.context.window);
        let proof = across_stall(
            until,
            super::super::managed_observation::control_allowance(),
            |deadline| manager.prove_result_release(window, result, deadline),
        )
        .await;
        match proof {
            Ok(true) => eprintln!(
                "owned execution managed result release unanswered ({error:?}) but authorized; run continues"
            ),
            Ok(false) => eprintln!(
                "owned execution managed result release unanswered ({error:?}), not authorized yet; Root answers its caller; run continues"
            ),
            Err(proof) => eprintln!(
                "owned execution managed result release unanswered ({error:?}), proof unavailable ({proof:?}); run continues"
            ),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Released {
    /// The manager authorized the result for its caller.
    Authorized,
    /// Definitely not authorized: only this delivery fails.
    Undeliverable(ResultRefused),
}

pub(super) fn released(
    release: Result<Result<(), ResultRefused>, ManagerError>,
) -> Result<Released, &'static str> {
    match release {
        Ok(Ok(())) => Ok(Released::Authorized),
        Ok(Err(refused)) => Ok(Released::Undeliverable(refused)),
        Err(_) => Err("managed result release unknown; replay refused"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_definite_refusal_fails_only_that_delivery() {
        assert_eq!(released(Ok(Ok(()))), Ok(Released::Authorized));
        // 2026-11-27: Core's result fence refused before the frame was sent.
        for refused in [
            ResultRefused::Core,
            ResultRefused::Manager { reason: None },
            ResultRefused::Manager {
                reason: Some("managed_result_run_closed".into()),
            },
        ] {
            assert_eq!(
                released(Ok(Err(refused.clone()))),
                Ok(Released::Undeliverable(refused))
            );
        }
    }

    #[test]
    fn an_unknown_release_still_pauses_the_window() {
        for error in [
            ManagerError::InvalidRequest,
            ManagerError::Peer,
            ManagerError::Deadline,
            ManagerError::Unavailable,
            ManagerError::Protocol,
            // Never produced by a release any more (a refusal is
            // `ResultRefused`), and still not proof of non-delivery.
            ManagerError::Refused,
        ] {
            assert_eq!(
                released(Err(error)),
                Err("managed result release unknown; replay refused")
            );
        }
    }
}
