//! Google's token endpoint, revocation and the client secret, behind small ports so the
//! callback can be tested without a network or a real account.
use super::config::SecretRef;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

pub(crate) type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub(crate) const AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const REVOKE_URL: &str = "https://oauth2.googleapis.com/revoke";
const ISSUERS: [&str; 2] = ["https://accounts.google.com", "accounts.google.com"];
const MAX_SECRET: usize = 4 * 1024;

/// A value that must not reach a log, an answer or a debug print.
pub(crate) struct Secret(String);
impl Secret {
    pub(crate) fn new(value: String) -> Self {
        Self(value)
    }
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}
impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// One authorization code exchange.
pub(crate) struct Exchange<'a> {
    pub(crate) client_id: &'a str,
    pub(crate) client_secret: &'a Secret,
    pub(crate) code: &'a str,
    pub(crate) verifier: &'a str,
    pub(crate) redirect_uri: &'a str,
}

/// What the token endpoint returned.
pub(crate) struct Tokens {
    pub(crate) access_token: Secret,
    pub(crate) refresh_token: Option<Secret>,
    /// Space-separated granted scopes.
    pub(crate) scope: String,
    pub(crate) id_token: Option<Secret>,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum ProviderError {
    /// Google refused the code (used, expired, wrong verifier or client).
    Rejected,
    Unavailable,
}

pub(crate) trait Provider: Send + Sync {
    fn exchange<'a>(
        &'a self,
        request: Exchange<'a>,
    ) -> BoxFuture<'a, Result<Tokens, ProviderError>>;
    /// Revokes a token and with it the grant; `true` when Google confirmed.
    fn revoke<'a>(&'a self, token: &'a Secret) -> BoxFuture<'a, bool>;
}

/// Where the client secret is read; never cached by this process.
pub(crate) trait SecretSource: Send + Sync {
    fn client_secret(&self, reference: &SecretRef) -> Result<Secret, &'static str>;
}

/// A systemd credential (`$CREDENTIALS_DIRECTORY/<name>`) or a private file, read with its
/// custody checked each time.
pub(crate) struct PrivateFiles;
impl SecretSource for PrivateFiles {
    fn client_secret(&self, reference: &SecretRef) -> Result<Secret, &'static str> {
        let path = match reference {
            SecretRef::SystemdCredential(name) => std::path::Path::new(
                &std::env::var_os("CREDENTIALS_DIRECTORY")
                    .ok_or("google_connect_client_secret_unavailable")?,
            )
            .join(name),
            SecretRef::PrivateFile(path) => path.clone(),
        };
        match crate::private_file::read(&path, MAX_SECRET, true) {
            Ok(Some(text)) => {
                let value = text.trim_end_matches(['\n', '\r']);
                if value.is_empty() || value.bytes().any(|b| b.is_ascii_control()) {
                    Err("google_connect_client_secret_unavailable")
                } else {
                    Ok(Secret::new(value.to_owned()))
                }
            }
            _ => Err("google_connect_client_secret_unavailable"),
        }
    }
}

/// The real endpoints, over TLS, without redirects.
pub(crate) struct Google {
    client: reqwest::Client,
}
impl Google {
    pub(crate) fn new() -> Result<Self, &'static str> {
        let client = reqwest::Client::builder()
            .user_agent("orkestr-google-connect")
            .redirect(reqwest::redirect::Policy::none())
            .https_only(true)
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| "google_connect_client_unavailable")?;
        Ok(Self { client })
    }
}

#[derive(serde::Deserialize)]
struct TokenAnswer {
    access_token: Option<String>,
    refresh_token: Option<String>,
    scope: Option<String>,
    id_token: Option<String>,
}

impl Provider for Google {
    fn exchange<'a>(
        &'a self,
        request: Exchange<'a>,
    ) -> BoxFuture<'a, Result<Tokens, ProviderError>> {
        Box::pin(async move {
            let form = [
                ("grant_type", "authorization_code"),
                ("client_id", request.client_id),
                ("client_secret", request.client_secret.expose()),
                ("code", request.code),
                ("code_verifier", request.verifier),
                ("redirect_uri", request.redirect_uri),
            ];
            let answer = self
                .client
                .post(TOKEN_URL)
                .form(&form)
                .send()
                .await
                .map_err(|_| ProviderError::Unavailable)?;
            let status = answer.status();
            if status.is_client_error() {
                return Err(ProviderError::Rejected);
            }
            if !status.is_success() {
                return Err(ProviderError::Unavailable);
            }
            let body: TokenAnswer = answer
                .json()
                .await
                .map_err(|_| ProviderError::Unavailable)?;
            Ok(Tokens {
                access_token: Secret::new(
                    body.access_token
                        .filter(|t| !t.is_empty())
                        .ok_or(ProviderError::Unavailable)?,
                ),
                refresh_token: body
                    .refresh_token
                    .filter(|t| !t.is_empty())
                    .map(Secret::new),
                scope: body.scope.unwrap_or_default(),
                id_token: body.id_token.filter(|t| !t.is_empty()).map(Secret::new),
            })
        })
    }

    fn revoke<'a>(&'a self, token: &'a Secret) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            self.client
                .post(REVOKE_URL)
                .form(&[("token", token.expose())])
                .send()
                .await
                .is_ok_and(|answer| answer.status().is_success())
        })
    }
}

/// The verified Google account of an ID token received directly from the
/// token endpoint over TLS (OpenID Connect Core 3.1.3.7: the TLS connection
/// stands in for the signature). Issuer, audience, expiry and a verified
/// e-mail address are required.
pub(crate) fn verified_account(id_token: &str, client_id: &str, now_s: i64) -> Option<String> {
    let mut parts = id_token.split('.');
    let (_, payload, _) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let claims: serde_json::Value =
        serde_json::from_slice(&crate::push_vapid::b64url_decode(payload)?).ok()?;
    let issuer_ok = claims["iss"]
        .as_str()
        .is_some_and(|iss| ISSUERS.contains(&iss));
    let audience_ok = match &claims["aud"] {
        serde_json::Value::String(aud) => aud == client_id,
        serde_json::Value::Array(list) => list.iter().any(|aud| aud == client_id),
        _ => false,
    };
    let unexpired = claims["exp"].as_i64().is_some_and(|exp| exp > now_s);
    let verified = claims["email_verified"] == true || claims["email_verified"] == "true";
    let email = claims["email"].as_str()?.trim().to_ascii_lowercase();
    let email_ok = (3..=254).contains(&email.len())
        && email.matches('@').count() == 1
        && !email.starts_with('@')
        && !email.ends_with('@')
        && !email
            .bytes()
            .any(|b| b <= b' ' || b == b'"' || b == b'<' || b == b'>');
    (issuer_ok && audience_ok && unexpired && verified && email_ok).then_some(email)
}

#[cfg(test)]
pub(crate) fn synthetic_id_token(claims: serde_json::Value) -> String {
    use crate::push_vapid::b64url;
    format!(
        "{}.{}.{}",
        b64url(br#"{"alg":"RS256","typ":"JWT"}"#),
        b64url(claims.to_string().as_bytes()),
        b64url(b"synthetic-signature")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CLIENT: &str = "000000000000-synthetic.apps.googleusercontent.com";

    #[test]
    fn only_a_verified_unexpired_account_for_this_client_is_accepted() {
        let good = json!({"iss": "https://accounts.google.com", "aud": CLIENT, "exp": 2000,
            "email": "Probe.Account@example.invalid", "email_verified": true});
        assert_eq!(
            verified_account(&synthetic_id_token(good.clone()), CLIENT, 1000).as_deref(),
            Some("probe.account@example.invalid")
        );
        for (key, value) in [
            ("iss", json!("https://accounts.example.invalid")),
            ("aud", json!("someone-else.apps.googleusercontent.com")),
            ("exp", json!(999)),
            ("email_verified", json!(false)),
            ("email", json!("not-an-address")),
        ] {
            let mut claims = good.clone();
            claims[key] = value;
            assert_eq!(
                verified_account(&synthetic_id_token(claims), CLIENT, 1000),
                None,
                "{key}"
            );
        }
        assert_eq!(verified_account("a.b", CLIENT, 1000), None);
    }

    #[cfg(unix)]
    #[test]
    fn the_client_secret_is_read_from_a_private_file_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("google-connect-secret-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("client-secret");
        std::fs::write(&path, "synthetic-Client-Secret-1\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let reference = SecretRef::PrivateFile(path.clone());
        assert_eq!(
            PrivateFiles.client_secret(&reference).unwrap().expose(),
            "synthetic-Client-Secret-1"
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(PrivateFiles.client_secret(&reference).is_err());
        assert!(PrivateFiles
            .client_secret(&SecretRef::PrivateFile(dir.join("absent")))
            .is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn secrets_do_not_print() {
        let secret = Secret::new("synthetic-refresh-value".into());
        assert_eq!(format!("{secret:?}"), "Secret(<redacted>)");
    }
}
