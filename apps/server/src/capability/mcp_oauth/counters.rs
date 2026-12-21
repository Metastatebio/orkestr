//! Value-free counters for the MCP route switch: why `/mcp` refused a request
//! and how the token endpoint answered. Counts only, never ids, tokens or
//! arguments; the labels are fixed below.
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy)]
pub(crate) enum Refusal {
    /// No bearer: the first call of a client discovering the server.
    NoBearer,
    /// A bearer that names no current grant (unknown, spent, revoked, expired).
    InvalidBearer,
    /// The grant ended between authentication and the call.
    GrantEnded,
    InvalidArguments,
    InsufficientScope,
}

const REFUSALS: [&str; 5] = [
    "no_bearer",
    "invalid_bearer",
    "grant_ended",
    "invalid_arguments",
    "insufficient_scope",
];

#[derive(Clone, Copy)]
pub(crate) enum Grant {
    AuthorizationCode,
    RefreshToken,
    Other,
}

const GRANTS: [&str; 3] = ["authorization_code", "refresh_token", "other"];

#[derive(Clone, Copy)]
pub(crate) enum Outcome {
    Issued,
    InvalidGrant,
    InvalidClient,
    Unavailable,
    Unsupported,
}

const OUTCOMES: [&str; 5] = [
    "issued",
    "invalid_grant",
    "invalid_client",
    "unavailable",
    "unsupported",
];

static REFUSED: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
static TOKENS: [[AtomicU64; 5]; 3] = [const { [const { AtomicU64::new(0) }; 5] }; 3];

pub(crate) fn refused(reason: Refusal) {
    REFUSED[reason as usize].fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn grant_type(value: &str) -> Grant {
    match value {
        "authorization_code" => Grant::AuthorizationCode,
        "refresh_token" => Grant::RefreshToken,
        _ => Grant::Other,
    }
}

pub(crate) fn token(grant: Grant, outcome: Outcome) {
    TOKENS[grant as usize][outcome as usize].fetch_add(1, Ordering::Relaxed);
}

#[cfg(test)]
pub(crate) fn refused_count(reason: Refusal) -> u64 {
    REFUSED[reason as usize].load(Ordering::Relaxed)
}

#[cfg(test)]
pub(crate) fn token_count(grant: Grant, outcome: Outcome) -> u64 {
    TOKENS[grant as usize][outcome as usize].load(Ordering::Relaxed)
}

pub(crate) fn prometheus(out: &mut String) {
    out.push_str("# TYPE orkestr_mcp_request_refusals_total counter\n");
    for (index, reason) in REFUSALS.iter().enumerate() {
        let _ = writeln!(
            out,
            "orkestr_mcp_request_refusals_total{{reason=\"{reason}\"}} {}",
            REFUSED[index].load(Ordering::Relaxed)
        );
    }
    out.push_str("# TYPE orkestr_mcp_oauth_token_requests_total counter\n");
    for (g, grant) in GRANTS.iter().enumerate() {
        for (o, outcome) in OUTCOMES.iter().enumerate() {
            let _ = writeln!(
                out,
                "orkestr_mcp_oauth_token_requests_total{{grant_type=\"{grant}\",outcome=\"{outcome}\"}} {}",
                TOKENS[g][o].load(Ordering::Relaxed)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_label_pair_is_exported_once_with_fixed_names() {
        let mut out = String::new();
        prometheus(&mut out);
        let samples: Vec<&str> = out.lines().filter(|l| !l.starts_with('#')).collect();
        assert_eq!(
            samples.len(),
            REFUSALS.len() + GRANTS.len() * OUTCOMES.len()
        );
        assert!(out.contains("orkestr_mcp_request_refusals_total{reason=\"invalid_bearer\"} "));
        assert!(out.contains(
            "orkestr_mcp_oauth_token_requests_total{grant_type=\"refresh_token\",outcome=\"invalid_grant\"} "
        ));
        let before = token_count(Grant::Other, Outcome::Unsupported);
        token(grant_type("password"), Outcome::Unsupported);
        assert!(token_count(Grant::Other, Outcome::Unsupported) > before);
    }
}
