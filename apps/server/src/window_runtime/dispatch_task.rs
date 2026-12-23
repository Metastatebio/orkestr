//! Background queue dispatch and independent acceptance wake handling.
use super::*;

impl Controller {
    /// Start the background dispatcher. It holds only a weak controller link.
    pub(crate) fn start_dispatcher(self: &Arc<Self>) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let weak = Arc::downgrade(self);
        let mut stop = self.queue.stop.subscribe();
        let auto_accept = super::super::auto_accept::run(
            weak.clone(),
            self.queue.changes.subscribe_acceptance(),
            stop.clone(),
        );
        let wake = self.queue.wake.clone();
        let mut intents = self.queue.changes.subscribe_window_intents();
        let dispatch = async move {
            let mut sleep: Option<PolicySleep> = None;
            loop {
                let deferred = sleep.is_some();
                let mut queued = false;
                let maintenance_only = tokio::select! {
                    _ = wake.notified() => false,
                    Ok(()) = intents.changed() => {
                        queued = true;
                        false
                    }
                    _ = async {
                        if let Some(policy) = sleep.as_mut() {
                            policy.until_change_or_deadline().await;
                        } else {
                            tokio::time::sleep(POLL).await;
                        }
                    } => false,
                    _ = tokio::time::sleep(POLL), if deferred => true,
                    _ = stop.changed() => return,
                };
                let Some(controller) = weak.upgrade() else {
                    return;
                };
                if controller.queue.is_closed() {
                    return;
                }
                if queued {
                    controller.queue.pending.store(true, Ordering::Release);
                }
                if controller.drain.is_draining() {
                    sleep = None;
                    controller.drain_step().await;
                } else if maintenance_only && !controller.queue.idle_pass_due() {
                    controller.reconcile_while_dispatch_deferred().await;
                } else {
                    sleep = controller.dispatch_once().await;
                }
            }
        };
        let task = runtime.spawn(async move {
            tokio::join!(dispatch, auto_accept);
        });
        if let Ok(mut slot) = self.queue.task.lock() {
            *slot = Some(task);
        }
    }
}
