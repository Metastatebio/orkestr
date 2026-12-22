//! Provider policy, quota and sign-in.

pub(crate) mod fast_role_settings_http;
#[cfg(test)]
mod provider_handoff_http_tests;
pub(crate) mod provider_payload;
pub(crate) mod provider_policy;
#[cfg(test)]
mod provider_policy_http_tests;
pub mod provider_quota_http;
pub(crate) mod provider_sign_in_http;
