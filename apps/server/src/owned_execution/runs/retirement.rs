//! Native-tree cleanup is separate from durable terminal truth and setup authority.
use super::*;
use orkestr_runtime::containment::{ReapedBroker, RetiringBroker};
use orkestr_v2_contracts::RunId;
use std::time::Instant;

impl ConfiguredExecution {
    /// Best effort; a refusal leaves the current deadline in force.
    pub(super) async fn extend_window_while_working(&self) {
        if let Some(window) = &self.window {
            window.extend_while_working(&self.store, &self.token).await;
        }
    }

    pub(super) async fn reaped(
        &self,
        mut retiring: RetiringBroker,
        run: &RunId,
        heartbeat: &mut Instant,
    ) -> Result<ReapedBroker, &'static str> {
        let deadline = Instant::now() + Duration::from_secs(3);
        let proof = loop {
            self.maintain(heartbeat).await?;
            if let Some(proof) = retiring
                .poll_reaped()
                .map_err(|_| "execution native-tree retirement is unconfirmed")?
            {
                break proof;
            }
            if Instant::now() >= deadline {
                return Err("execution native-tree retirement timed out");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        if proof.scope().owner() != self.owner.to_string()
            || proof.scope().run() != run.to_string()
            || proof.scope().namespace() != self.config.namespace
        {
            return Err("execution retirement scope mismatch");
        }
        drop(retiring);
        if self.companion.is_none()
            && self.deep_slots.is_none()
            && !self.children.wait_empty(Duration::from_secs(2)).await
        {
            return Err("execution retained child resources remain active");
        }
        Ok(proof)
    }

    pub(super) async fn retire_terminal(
        &self,
        run: &RunId,
        proof: ReapedBroker,
    ) -> Result<(), &'static str> {
        if proof.scope().owner() != self.owner.to_string()
            || proof.scope().run() != run.to_string()
            || proof.scope().namespace() != self.config.namespace
        {
            return Err("execution retirement scope mismatch");
        }
        if self.config.role == config::ExecutionRole::Fast {
            if let Some(companion) = &self.companion {
                companion.retire();
                return companion.retain(proof);
            }
        }
        // Every parallel Deep slot stops and finishes its own exact close
        // while the window is still active (a slot's Stop needs its fences);
        // their witnesses stay held through Core and manager close.
        let slot_proofs = self.drain_deep_slots().await?;
        self.begin_role_retirement().await?;
        let fast_proof = self.companion_reap().await?;
        // Descendant drain has completed before final-context freeze. ChildSet
        // is only a resource barrier; the parent and slot witnesses supply native proof.
        if !self.children.wait_empty(Duration::from_secs(2)).await {
            return Err("execution retained child resources remain active");
        }
        self.current().await?;
        self.store
            .retire_terminal_supervisor(&self.token, run)
            .await
            .map_err(|_| "execution graceful supervisor retirement refused")?;
        if let Some(window) = &self.window {
            window.close(&self.store, &self.token, run).await?;
        }
        // Retain the original native-tree witness through Core AND manager close.
        drop(proof);
        drop(fast_proof);
        drop(slot_proofs);
        Ok(())
    }
}
