//! Started connect flows and their callback states, held by this process only.
//!
//! A state is `ork2g1.<flow id>`: the prefix names the issuer (Core, flow version 1), so the
//! proxy can send each callback to the flow that issued it and Core can refuse a state it
//! never issued without looking it up. A flow is claimed once, before any exchange; a
//! replayed, expired or unknown state never reaches Google. Flows live in memory: a restart
//! ends the pending ones (their callbacks answer "start again") and leaves no partial grant.
use orkestr_v2_contracts::OwnerId;
use std::collections::HashMap;
use std::sync::Mutex;
use tokio::time::{Duration, Instant};

pub(crate) const STATE_PREFIX: &str = "ork2g1.";
/// Flows (pending and settled) one process keeps; settled ones go first.
const MAX_FLOWS: usize = 256;
const MAX_TICKETS: usize = 64;
const TICKET_TTL: Duration = Duration::from_secs(10 * 60);
/// A settled flow is remembered this long after its expiry, so a late
/// replay is reported as a replay and the owner can still read the outcome.
const TOMBSTONE: Duration = Duration::from_secs(15 * 60);

fn random_id() -> String {
    use argon2::password_hash::rand_core::{OsRng, RngCore};
    let mut bytes = [0_u8; 32];
    OsRng.fill_bytes(&mut bytes);
    crate::push_vapid::b64url(&bytes)
}
fn well_formed(id: &str) -> bool {
    id.len() == 43
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// What became of the tokens Google issued for an attempt Core refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TokenFate {
    /// Google issued none (denied on its screen, or the exchange failed).
    NotIssued,
    /// Dropped unstored; the grant at Google stays as it was.
    Discarded,
    Revoked,
    RevokeFailed,
}
impl TokenFate {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            TokenFate::NotIssued => "not_issued",
            TokenFate::Discarded => "discarded",
            TokenFate::Revoked => "revoked",
            TokenFate::RevokeFailed => "revoke_failed",
        }
    }
}

/// What a settled flow ended with. Never a value: an account, capabilities
/// and a vault reference at most.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Granted {
        account: String,
        capabilities: Vec<&'static str>,
        vault_ref: String,
    },
    Denied {
        code: &'static str,
        capabilities: Vec<&'static str>,
        tokens: TokenFate,
    },
    Failed {
        code: &'static str,
        tokens: TokenFate,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Phase {
    Pending,
    /// The callback arrived and the exchange is running.
    Claimed,
    Settled {
        at: Instant,
        outcome: Outcome,
    },
}

struct Flow {
    owner: OwnerId,
    capabilities: Vec<&'static str>,
    scopes: Vec<&'static str>,
    verifier: String,
    login_hint: Option<String>,
    expires: Instant,
    expires_at_ms: i64,
    phase: Phase,
}

/// The parts of a claimed flow the callback needs.
pub(crate) struct Claimed {
    pub(crate) id: String,
    pub(crate) owner: OwnerId,
    pub(crate) capabilities: Vec<&'static str>,
    pub(crate) scopes: Vec<&'static str>,
    pub(crate) verifier: String,
    pub(crate) login_hint: Option<String>,
}

/// A new flow: what the authorize address needs.
pub(crate) struct Started {
    pub(crate) id: String,
    pub(crate) state: String,
    pub(crate) challenge: String,
    pub(crate) expires_at_ms: i64,
}

/// One owner-readable view of a flow.
pub(crate) struct View {
    pub(crate) status: &'static str,
    pub(crate) capabilities: Vec<&'static str>,
    pub(crate) expires_at_ms: i64,
    pub(crate) outcome: Option<Outcome>,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Rejection {
    /// Not issued by this flow version: another issuer's custody.
    IssuerUnknown,
    /// Issued here but not pending: unknown, replaced or lost with a restart.
    Mismatch,
    Replayed,
    Expired,
}
impl Rejection {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Rejection::IssuerUnknown => "google_connect_state_issuer_unknown",
            Rejection::Mismatch => "google_connect_state_mismatch",
            Rejection::Replayed => "google_connect_state_replayed",
            Rejection::Expired => "google_connect_state_expired",
        }
    }
}

struct Ticket {
    session: [u8; 32],
    expires: Instant,
}

#[derive(Default)]
pub(crate) struct Flows {
    flows: Mutex<HashMap<String, Flow>>,
    tickets: Mutex<HashMap<String, Ticket>>,
}

impl Flows {
    fn make_room(flows: &mut HashMap<String, Flow>, now: Instant) {
        flows.retain(|_, flow| flow.expires + TOMBSTONE > now);
        if flows.len() >= MAX_FLOWS {
            let oldest = flows
                .iter()
                .filter_map(|(id, flow)| match &flow.phase {
                    Phase::Settled { at, .. } => Some((*at, id)),
                    _ => None,
                })
                .min()
                .map(|(_, id)| id.clone());
            if let Some(id) = oldest {
                flows.remove(&id);
            }
        }
    }

    /// Starts a flow for `owner`; `None` when this process holds too many.
    pub(crate) fn start(
        &self,
        owner: OwnerId,
        capabilities: Vec<&'static str>,
        scopes: Vec<&'static str>,
        login_hint: Option<String>,
        ttl: Duration,
    ) -> Option<Started> {
        use sha2::{Digest, Sha256};
        let now = Instant::now();
        let id = random_id();
        let verifier = random_id();
        let challenge = crate::push_vapid::b64url(&Sha256::digest(verifier.as_bytes()));
        let expires_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64)
            + ttl.as_millis() as i64;
        let mut flows = self.flows.lock().ok()?;
        Self::make_room(&mut flows, now);
        if flows.len() >= MAX_FLOWS {
            return None;
        }
        flows.insert(
            id.clone(),
            Flow {
                owner,
                capabilities,
                scopes,
                verifier,
                login_hint,
                expires: now + ttl,
                expires_at_ms,
                phase: Phase::Pending,
            },
        );
        Some(Started {
            state: format!("{STATE_PREFIX}{id}"),
            id,
            challenge,
            expires_at_ms,
        })
    }

    /// Claims the flow a callback state names, once. Nothing is claimed on a
    /// rejection; an expired flow is settled as expired.
    pub(crate) fn claim(&self, state: &str) -> Result<Claimed, Rejection> {
        let id = state
            .strip_prefix(STATE_PREFIX)
            .ok_or(Rejection::IssuerUnknown)?;
        if !well_formed(id) {
            return Err(Rejection::Mismatch);
        }
        let now = Instant::now();
        let mut flows = self.flows.lock().map_err(|_| Rejection::Mismatch)?;
        let flow = flows.get_mut(id).ok_or(Rejection::Mismatch)?;
        if flow.phase != Phase::Pending {
            return Err(Rejection::Replayed);
        }
        if flow.expires <= now {
            flow.phase = Phase::Settled {
                at: now,
                outcome: Outcome::Failed {
                    code: Rejection::Expired.code(),
                    tokens: TokenFate::NotIssued,
                },
            };
            return Err(Rejection::Expired);
        }
        flow.phase = Phase::Claimed;
        Ok(Claimed {
            id: id.to_owned(),
            owner: flow.owner.clone(),
            capabilities: flow.capabilities.clone(),
            scopes: flow.scopes.clone(),
            verifier: std::mem::take(&mut flow.verifier),
            login_hint: flow.login_hint.clone(),
        })
    }

    /// Records how a claimed flow ended.
    pub(crate) fn settle(&self, id: &str, outcome: Outcome) {
        if let Ok(mut flows) = self.flows.lock() {
            if let Some(flow) = flows.get_mut(id) {
                flow.phase = Phase::Settled {
                    at: Instant::now(),
                    outcome,
                };
            }
        }
    }

    /// The owner's view of one of their flows; another owner's flow reads as absent.
    pub(crate) fn view(&self, owner: &OwnerId, id: &str) -> Option<View> {
        if !well_formed(id) {
            return None;
        }
        let now = Instant::now();
        let flows = self.flows.lock().ok()?;
        let flow = flows.get(id).filter(|flow| &flow.owner == owner)?;
        let (status, outcome) = match &flow.phase {
            Phase::Pending if flow.expires <= now => ("expired", None),
            Phase::Pending => ("pending", None),
            Phase::Claimed => ("completing", None),
            Phase::Settled { outcome, .. } => {
                let status = match outcome {
                    Outcome::Granted { .. } => "granted",
                    Outcome::Denied { .. } => "denied",
                    Outcome::Failed { code, .. } if *code == Rejection::Expired.code() => "expired",
                    Outcome::Failed { .. } => "failed",
                };
                (status, Some(outcome.clone()))
            }
        };
        Some(View {
            status,
            capabilities: flow.capabilities.clone(),
            expires_at_ms: flow.expires_at_ms,
            outcome,
        })
    }

    /// A one-time ticket for the owner's start page, bound to that browser session.
    pub(crate) fn ticket(&self, session: [u8; 32]) -> Option<String> {
        let now = Instant::now();
        let mut tickets = self.tickets.lock().ok()?;
        tickets.retain(|_, t| t.expires > now);
        if tickets.len() >= MAX_TICKETS {
            return None;
        }
        let id = random_id();
        tickets.insert(
            id.clone(),
            Ticket {
                session,
                expires: now + TICKET_TTL,
            },
        );
        Some(id)
    }

    /// Uses a ticket once; only the session it was issued to may.
    pub(crate) fn take_ticket(&self, ticket: &str, session: [u8; 32]) -> bool {
        if !well_formed(ticket) {
            return false;
        }
        let now = Instant::now();
        let Ok(mut tickets) = self.tickets.lock() else {
            return false;
        };
        match tickets.get(ticket) {
            Some(t) if t.session == session && t.expires > now => {
                tickets.remove(ticket);
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner() -> OwnerId {
        OwnerId(uuid::Uuid::from_u128(7))
    }

    #[tokio::test(start_paused = true)]
    async fn a_state_is_claimed_once_and_expires() {
        let flows = Flows::default();
        let ttl = Duration::from_secs(60);
        let started = flows
            .start(owner(), vec!["gmail_send"], vec!["openid"], None, ttl)
            .unwrap();
        assert!(started.state.starts_with(STATE_PREFIX));
        let claimed = flows.claim(&started.state).unwrap();
        assert_eq!(claimed.verifier.len(), 43);
        assert_eq!(flows.claim(&started.state).err(), Some(Rejection::Replayed));
        let late = flows
            .start(owner(), vec!["gmail_send"], vec!["openid"], None, ttl)
            .unwrap();
        tokio::time::advance(Duration::from_secs(61)).await;
        assert_eq!(flows.claim(&late.state).err(), Some(Rejection::Expired));
        assert_eq!(flows.claim(&late.state).err(), Some(Rejection::Replayed));
        assert_eq!(flows.view(&owner(), &late.id).unwrap().status, "expired");
        assert!(flows
            .view(&OwnerId(uuid::Uuid::from_u128(8)), &late.id)
            .is_none());
    }

    #[test]
    fn foreign_and_unknown_states_are_refused_without_a_claim() {
        let flows = Flows::default();
        for state in [
            "6f1c3a52-6f1c-4c3a-9a52-000000000001",
            "tenant:vm-1:6f1c3a52-6f1c-4c3a-9a52-000000000001",
            "",
        ] {
            assert_eq!(flows.claim(state).err(), Some(Rejection::IssuerUnknown));
        }
        assert_eq!(flows.claim("ork2g1.short").err(), Some(Rejection::Mismatch));
        assert_eq!(
            flows.claim(&format!("ork2g1.{}", "A".repeat(43))).err(),
            Some(Rejection::Mismatch)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn starting_at_capacity_evicts_only_the_oldest_completed_result() {
        let flows = Flows::default();
        let start = || flows.start(owner(), vec![], vec![], None, Duration::from_secs(60));
        let outcome = Outcome::Failed {
            code: "fixture_refused",
            tokens: TokenFate::NotIssued,
        };
        let newer_result = start().unwrap();
        let older_result = start().unwrap();
        flows.claim(&newer_result.state).unwrap();
        flows.claim(&older_result.state).unwrap();
        flows.settle(&older_result.id, outcome.clone());
        tokio::time::advance(Duration::from_secs(1)).await;
        flows.settle(&newer_result.id, outcome.clone());
        let pending = start().unwrap();
        let completing = start().unwrap();
        flows.claim(&completing.state).unwrap();
        for _ in 4..MAX_FLOWS {
            start().unwrap();
        }

        let admitted = start().unwrap();
        assert_eq!(flows.flows.lock().unwrap().len(), MAX_FLOWS);
        assert!(flows.view(&owner(), &older_result.id).is_none());
        assert_eq!(
            flows.view(&owner(), &newer_result.id).unwrap().outcome,
            Some(outcome)
        );
        assert_eq!(
            flows.claim(&newer_result.state).err(),
            Some(Rejection::Replayed)
        );
        assert_eq!(flows.view(&owner(), &pending.id).unwrap().status, "pending");
        assert_eq!(
            flows.view(&owner(), &completing.id).unwrap().status,
            "completing"
        );
        assert_eq!(
            flows.claim(&completing.state).err(),
            Some(Rejection::Replayed)
        );
        assert_eq!(
            flows.view(&owner(), &admitted.id).unwrap().status,
            "pending"
        );
        start().unwrap();
        assert!(flows.view(&owner(), &newer_result.id).is_none());
        assert!(start().is_none());
        assert_eq!(flows.flows.lock().unwrap().len(), MAX_FLOWS);
    }

    #[tokio::test(start_paused = true)]
    async fn a_ticket_is_single_use_and_bound_to_its_session() {
        let flows = Flows::default();
        let ticket = flows.ticket([1; 32]).unwrap();
        assert!(!flows.take_ticket(&ticket, [2; 32]));
        assert!(flows.take_ticket(&ticket, [1; 32]));
        assert!(!flows.take_ticket(&ticket, [1; 32]));
        let old = flows.ticket([1; 32]).unwrap();
        tokio::time::advance(TICKET_TTL).await;
        assert!(!flows.take_ticket(&old, [1; 32]));
    }
}
