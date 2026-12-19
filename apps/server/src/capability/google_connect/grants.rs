//! Connector grants in the private vault. Core keeps the reference, never the value.
//!
//! A grant is one OpenBao credential `<mount>/<prefix>/google-connect-<digest>` (the digest
//! of owner and account, so connecting the same account again writes a new version of the
//! same entry): type `token`, site `google.com`, no chat allowed, the refresh token in
//! `token` and the account in `username`, and metadata naming the connector, the account
//! and the granted capabilities. An entry with that name that Core did not write is never
//! overwritten.
use super::provider::{BoxFuture, Secret};
use crate::credentials_http::Backend;
use orkestr_v2_contracts::OwnerId;
use serde_json::{json, Map, Value};

pub(crate) const SOURCE: &str = "google-connect";

/// One grant to write.
pub(crate) struct GrantWrite<'a> {
    pub(crate) owner: &'a OwnerId,
    pub(crate) account: &'a str,
    pub(crate) capabilities: &'a [&'static str],
    pub(crate) refresh_token: &'a Secret,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum VaultFailure {
    Unavailable,
    /// An entry with the grant's name exists and was not written by Core.
    Conflict,
}

pub(crate) trait GrantVault: Send + Sync {
    /// Writes the grant; the answer is its vault reference.
    fn store<'a>(&'a self, grant: GrantWrite<'a>) -> BoxFuture<'a, Result<String, VaultFailure>>;
}

/// The entry name for one owner's account.
pub(crate) fn slug(owner: &OwnerId, account: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("{}\0{}", owner.0, account).as_bytes());
    let hex: String = digest[..6].iter().map(|b| format!("{b:02x}")).collect();
    format!("google-connect-{hex}")
}

/// The metadata Core owns on a grant entry.
pub(crate) fn metadata(grant: &GrantWrite<'_>) -> Map<String, Value> {
    let mut custom = Map::new();
    for (key, value) in [
        ("type", "token".to_owned()),
        ("site", "google.com".to_owned()),
        ("label", format!("Google: {}", grant.account)),
        ("source", SOURCE.to_owned()),
        ("connector", "google".to_owned()),
        ("owner", grant.owner.0.to_string()),
        ("account", grant.account.to_owned()),
        ("capabilities", grant.capabilities.join(",")),
    ] {
        custom.insert(key.to_owned(), json!(value));
    }
    custom
}

/// An entry Core may write a new version of: the Google grant of the same owner and
/// account. These keys survive edits on the credentials page (which only rewrites
/// `source` and the keys it shows), so a grant the owner allowed a chat to use stays ours.
pub(crate) fn owned_by_core(custom: &Map<String, Value>, owner: &OwnerId, account: &str) -> bool {
    let text = |key: &str| custom.get(key).and_then(Value::as_str);
    text("connector") == Some("google")
        && text("owner") == Some(owner.0.to_string().as_str())
        && text("account") == Some(account)
}

/// The OpenBao store selected for the credentials page.
pub(crate) struct BaoGrants {
    backend: Backend,
}
impl BaoGrants {
    /// Only an OpenBao store can take a value from Core: the built-in vault
    /// seals values in the owner's browser.
    pub(crate) fn from_backend(backend: &Backend) -> Option<Self> {
        matches!(backend, Backend::OpenBao { .. }).then(|| Self {
            backend: backend.clone(),
        })
    }
}
impl GrantVault for BaoGrants {
    fn store<'a>(&'a self, grant: GrantWrite<'a>) -> BoxFuture<'a, Result<String, VaultFailure>> {
        Box::pin(async move {
            let Backend::OpenBao { client, .. } = &self.backend else {
                return Err(VaultFailure::Unavailable);
            };
            let slug = slug(grant.owner, grant.account);
            let owner = grant.owner.clone();
            client
                .put_connector_grant(
                    &slug,
                    metadata(&grant),
                    &[
                        ("token", grant.refresh_token.expose()),
                        ("username", grant.account),
                    ],
                    |custom| owned_by_core(custom, &owner, grant.account),
                )
                .await
                .map_err(|error| match error {
                    crate::credentials_http::BaoError::Changed => VaultFailure::Conflict,
                    _ => VaultFailure::Unavailable,
                })?;
            Ok(client.reference(&slug))
        })
    }
}
