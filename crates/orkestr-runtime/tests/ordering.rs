//! Spy ordering only, not durable acceptance.
mod support;
use orkestr_runtime::{
    ports::*,
    supervisor::{self, Error},
};
use orkestr_v2_application::runtime::RuntimeStoreError;
use orkestr_v2_contracts::runtime::Role;
use support::*;
struct SpyProvider {
    hung: bool,
}
impl Provider for SpyProvider {
    fn start(&mut self, _: &RunAdmission) -> Result<(), Blocker> {
        unreachable!()
    }
    fn poll(&mut self, _: &RunAdmission) -> Result<Option<ProviderEvent>, Blocker> {
        Ok(if self.hung {
            None
        } else {
            Some(ProviderEvent::Started)
        })
    }
    fn interrupt(&mut self, _: &InterruptControl) -> Result<(), Blocker> {
        unreachable!()
    }
}
#[test]
fn running_needs_provider_event() {
    let store = Spy::new(admission(Role::Deep, 10));
    let mut p = SpyProvider { hung: true };
    let mut pending = supervisor::PendingObservation::default();
    assert!(!ready(supervisor::step(
        &store,
        &mut p,
        &provider_admission(&store.a),
        &mut pending
    ))
    .unwrap());
    assert!(store.state.lock().unwrap().calls.is_empty());
    p.hung = false;
    assert!(ready(supervisor::step(
        &store,
        &mut p,
        &provider_admission(&store.a),
        &mut pending
    ))
    .unwrap());
    assert_eq!(store.state.lock().unwrap().calls, vec!["record"]);
}
#[test]
fn late_provider_event_cannot_bypass_store_fence() {
    let store = Spy::new(admission(Role::Deep, 10));
    store.state.lock().unwrap().refusal = Some(RuntimeStoreError::StaleLease);
    let mut p = SpyProvider { hung: false };
    let mut pending = supervisor::PendingObservation::default();
    assert_eq!(
        ready(supervisor::step(
            &store,
            &mut p,
            &provider_admission(&store.a),
            &mut pending
        )),
        Err(Error::Store(RuntimeStoreError::StaleLease))
    );
    assert!(pending.pending().is_none());
}
