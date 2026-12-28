//! Only Runtime's consuming same-child transition may refresh the retained issuer.
//! Unsupported periods retain ordinary queued input; no authority is inferred.
use super::liveness::{Renewal, RunningLease};
use crate::{control_registry::RunControl, steering_registry::RunSteering};
use orkestr_runtime::{
    containment::Authority,
    execution::{CodexPump, SteeringProgress},
};
use orkestr_v2_store_sqlite::{CodexSteeringAuthority, Store};
use std::time::{Duration, Instant};

/// How long the native may take to answer a steer. The lease renewal waits
/// for it, so it stays well under the lease margin.
const ANSWER_WAIT: Duration = Duration::from_secs(5);

/// How often a running turn looks for a message that waits behind it.
const LOOK_EVERY: Duration = Duration::from_secs(1);

pub(super) struct RunningSteering {
    handle: RunSteering,
    bound: bool,
    disabled: bool,
    pending_until: Option<Instant>,
    looked: Option<Instant>,
}
impl RunningSteering {
    pub(super) fn register(
        control: &RunControl,
        authority: CodexSteeringAuthority,
    ) -> Result<Self, &'static str> {
        Ok(Self {
            handle: control.register_steering(authority)?,
            bound: false,
            disabled: false,
            pending_until: None,
            looked: None,
        })
    }
    pub(super) fn retire(&mut self) {
        self.disabled = true;
        self.handle.retire();
    }
    /// Caller holds the run scheduling lock. Taking the issuer does not clone
    /// authority or require queued HTTP selections to relinquish their handles.
    /// `Renewal::Kept` returns the same pump with its current lease; the
    /// unchanged issuer goes back into its slot.
    pub(super) async fn renew(
        &mut self,
        store: Store,
        pump: CodexPump,
        liveness: &mut RunningLease,
    ) -> Result<Renewal<(Authority, CodexPump), CodexPump>, &'static str> {
        if self.disabled || !self.bound || self.pending_until.is_some() {
            return Err("steering renewal unavailable");
        }
        self.handle.ready(false);
        let previous = self
            .handle
            .authority()
            .await
            .take()
            .ok_or("steering issuer unavailable")?;
        let (renewed, pump, issuer) = match liveness.refresh(store, pump, previous).await? {
            Renewal::Renewed((authority, pump, issuer)) => (Some(authority), pump, issuer),
            Renewal::Kept((pump, issuer)) => (None, pump, issuer),
        };
        let mut slot = self.handle.authority().await;
        if slot.is_some() {
            return Err("steering issuer transfer conflicted");
        }
        *slot = Some(issuer);
        self.handle.ready(pump.steering_readiness().ready);
        Ok(match renewed {
            Some(authority) => Renewal::Renewed((authority, pump)),
            None => Renewal::Kept(pump),
        })
    }
    /// The turn ended. A steer still on its way was taken in or was not, and
    /// only its answer tells: read it before the pipe serves another turn.
    pub(super) async fn settle(&mut self, store: &Store, pump: &mut CodexPump) {
        if let Ok(Some(delivery)) = self.handle.take() {
            // Never handed to the native.
            if store
                .acknowledge_codex_steering(*delivery, 0, false)
                .await
                .is_err()
            {
                eprintln!("owned execution steer not returned to its queue");
            }
        }
        let Some(deadline) = self.pending_until.take() else {
            return;
        };
        loop {
            match pump.settle_steering(store).await {
                Ok(SteeringProgress::Pending) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Ok(SteeringProgress::Pending) => {
                    let _ = pump.abandon_steering();
                    eprintln!("owned execution steer unconfirmed at the end of its turn");
                    return;
                }
                Ok(_) => return,
                Err(_) => {
                    eprintln!("owned execution steer uncertain at the end of its turn");
                    return;
                }
            }
        }
    }
    pub(super) async fn tick(
        &mut self,
        store: &Store,
        pump: &mut CodexPump,
        running: bool,
    ) -> Result<(), &'static str> {
        if self.disabled {
            return Ok(());
        }
        if !running {
            self.handle.ready(false);
            return Ok(());
        }
        if pump.pending().is_some() {
            self.handle.ready(false);
            return Ok(());
        }
        if !self.bound {
            let issuer = self.handle.authority().await;
            pump.bind_steering_turn(store, issuer.as_ref().ok_or("steering issuer unavailable")?)
                .await
                .map_err(|_| "native steering turn binding refused")?;
            self.bound = true;
        }
        let mut delivery = self.handle.take()?;
        if delivery.is_none()
            && self.pending_until.is_none()
            && self.looked.is_none_or(|at| at.elapsed() >= LOOK_EVERY)
            && pump.steering_readiness().ready
        {
            self.looked = Some(Instant::now());
            if let Some(issuer) = self.handle.authority().await.as_ref() {
                // Not now is no failure of the turn: the message keeps waiting.
                delivery = store
                    .steer_waiting_owner_input(issuer)
                    .await
                    .unwrap_or(None);
            }
        }
        if let Some(delivery) = delivery {
            pump.begin_steering(delivery)
                .map_err(|_| "native steering handoff uncertain")?;
            self.pending_until = Some(Instant::now() + ANSWER_WAIT);
        }
        if let Some(deadline) = self.pending_until {
            let progress = pump
                .poll_steering(store)
                .await
                .map_err(|_| "native steering delivery uncertain")?;
            if progress != SteeringProgress::Pending {
                self.pending_until = None;
            } else if Instant::now() >= deadline {
                // Core keeps the delivery as unknown and never writes it again;
                // its one-pending rule lets no other steer into this run.
                pump.abandon_steering()
                    .map_err(|_| "native steering frame left unfinished")?;
                self.pending_until = None;
                eprintln!("owned execution steer unconfirmed: the turn goes on without its answer");
            }
        }
        self.handle
            .ready(self.pending_until.is_none() && pump.steering_readiness().ready);
        Ok(())
    }
}
