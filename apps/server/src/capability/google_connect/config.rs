//! Trusted startup configuration: the OAuth client, the callback address Google already knows,
//! the capabilities the owner may grant, and a reference to the client secret.
use std::time::Duration;

pub(crate) const CONFIG_ENV: &str = "ORKESTR_V2_GOOGLE_CONNECT_CONFIG";
pub(crate) const FILE_NAME: &str = "google-connect.json";
const FORMAT: &str = "orkestr-v2-google-connect-v1";
pub(crate) const MAX_CONFIG: usize = 8 * 1024;
/// The callback path Google has on record for this client; it never changes here.
pub(crate) const CALLBACK_PATH: &str = "/oauth/gmail/callback";
/// The longest a started flow may wait for its callback: 30 minutes.
const STATE_TTL_MAX: u64 = 30 * 60;
const STATE_TTL_MIN: u64 = 60;

/// Scopes every grant carries: they identify the Google account.
pub(crate) const BASE_SCOPES: [&str; 3] = [
    "openid",
    "https://www.googleapis.com/auth/userinfo.email",
    "https://www.googleapis.com/auth/userinfo.profile",
];

/// The capability catalog: each capability and the one scope it needs. The
/// identifiers and scopes match the Google grants already in use, so those
/// grants keep their meaning.
pub(crate) const CATALOG: [(&str, &str); 7] = [
    (
        "gmail_read",
        "https://www.googleapis.com/auth/gmail.readonly",
    ),
    (
        "gmail_actions",
        "https://www.googleapis.com/auth/gmail.modify",
    ),
    ("gmail_send", "https://www.googleapis.com/auth/gmail.send"),
    (
        "gmail_drafts",
        "https://www.googleapis.com/auth/gmail.compose",
    ),
    (
        "calendar_read",
        "https://www.googleapis.com/auth/calendar.events.readonly",
    ),
    (
        "calendar_actions",
        "https://www.googleapis.com/auth/calendar.events.owned",
    ),
    ("drive_file", "https://www.googleapis.com/auth/drive.file"),
];
/// Selected when a start names none.
pub(crate) const DEFAULT_CAPABILITIES: [&str; 1] = ["gmail_send"];

pub(crate) fn capability(id: &str) -> Option<&'static str> {
    CATALOG.iter().find(|(c, _)| *c == id).map(|(c, _)| *c)
}
pub(crate) fn scope_of(capability: &str) -> Option<&'static str> {
    CATALOG
        .iter()
        .find(|(c, _)| *c == capability)
        .map(|(_, s)| *s)
}
/// Google may answer with the short names of the identity scopes.
pub(crate) fn normalize_scope(scope: &str) -> &str {
    match scope {
        "email" => BASE_SCOPES[1],
        "profile" => BASE_SCOPES[2],
        other => other,
    }
}

/// Where the client secret is read at exchange time. Never a value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SecretRef {
    /// `$CREDENTIALS_DIRECTORY/<name>` (systemd `LoadCredential=`).
    SystemdCredential(String),
    /// A private file (mode 0600 or 0400, owned by root or this service's user).
    PrivateFile(std::path::PathBuf),
}

/// One validated configuration file: `<home>/google-connect.json`, or the file named by
/// `ORKESTR_V2_GOOGLE_CONNECT_CONFIG`:
///
/// ```json
/// {"format": "orkestr-v2-google-connect-v1",
///  "client_id": "<id>.apps.googleusercontent.com",
///  "client_secret_ref": "credential:google-oauth-client-secret",
///  "redirect_uri": "https://connect.example.invalid/oauth/gmail/callback",
///  "app_origin": "https://app.example.invalid",
///  "allowed_capabilities": ["gmail_send", "gmail_read"],
///  "state_ttl_seconds": 1800,
///  "refused_tokens": "discard"}
/// ```
///
/// `refused_tokens` says what happens to the tokens Google issued for an attempt Core
/// refuses (a scope left unticked, a wrong account, a vault failure). `discard` (the default)
/// drops them unstored; they are never stored anywhere and the access token expires within
/// the hour. `revoke` also revokes them at Google. Google's revocation most likely ends the
/// whole grant of that account to this OAuth client, including tokens another flow holds
/// for the same client, so `revoke` suits only a client no other flow uses.
///
/// The file holds no value: `client_secret_ref` names where the secret is read at exchange
/// time, a systemd credential (`credential:<name>` in `$CREDENTIALS_DIRECTORY`) or a private
/// file (`file:<absolute path>`, custody checked on every read). A file that
/// carries any other key, an inline secret or a capability outside the catalog is refused.
#[derive(Clone, Debug)]
pub struct Config {
    pub(crate) client_id: String,
    pub(crate) client_secret: SecretRef,
    pub(crate) redirect_uri: String,
    pub(crate) app_origin: String,
    pub(crate) allowed: Vec<&'static str>,
    pub(crate) state_ttl: Duration,
    pub(crate) refused_tokens: RefusedTokens,
}

/// What happens to the tokens of a refused attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RefusedTokens {
    /// Dropped unstored; the grant at Google stays as it was.
    Discard,
    /// Also revoked at Google.
    Revoke,
}

fn https_origin(text: &str) -> bool {
    let Some(rest) = text.strip_prefix("https://") else {
        return false;
    };
    !rest.is_empty()
        && rest.len() <= 253
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        && !rest.starts_with(['.', '-'])
        && !rest.ends_with(['.', '-'])
}

impl Config {
    pub(crate) fn parse(text: &str) -> Result<Config, &'static str> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct File {
            format: String,
            client_id: String,
            client_secret_ref: String,
            redirect_uri: String,
            app_origin: String,
            allowed_capabilities: Vec<String>,
            #[serde(default)]
            state_ttl_seconds: Option<u64>,
            #[serde(default)]
            refused_tokens: Option<String>,
        }
        let file: File = serde_json::from_str(text).map_err(|_| "invalid_json")?;
        if file.format != FORMAT {
            return Err("unknown_format");
        }
        let client_id = file.client_id;
        if !(8..=256).contains(&client_id.len())
            || !client_id.ends_with(".apps.googleusercontent.com")
            || !client_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_')
        {
            return Err("invalid_client_id");
        }
        let reference = file.client_secret_ref.as_str();
        let client_secret = if let Some(name) = reference.strip_prefix("credential:") {
            if !(1..=64).contains(&name.len())
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            {
                return Err("invalid_client_secret_ref");
            }
            SecretRef::SystemdCredential(name.to_owned())
        } else if let Some(path) = reference.strip_prefix("file:") {
            let path = std::path::PathBuf::from(path);
            if path.as_os_str().len() > 512
                || !path.is_absolute()
                || path
                    .components()
                    .skip(1)
                    .any(|c| !matches!(c, std::path::Component::Normal(_)))
            {
                return Err("invalid_client_secret_ref");
            }
            SecretRef::PrivateFile(path)
        } else {
            return Err("invalid_client_secret_ref");
        };
        let redirect_uri = file.redirect_uri;
        match redirect_uri.strip_suffix(CALLBACK_PATH) {
            Some(origin) if https_origin(origin) => {}
            _ => return Err("invalid_redirect_uri"),
        }
        if !https_origin(&file.app_origin) {
            return Err("invalid_app_origin");
        }
        let mut allowed = Vec::new();
        for id in &file.allowed_capabilities {
            let id = capability(id).ok_or("unknown_capability")?;
            if allowed.contains(&id) {
                return Err("duplicate_capability");
            }
            allowed.push(id);
        }
        if allowed.is_empty() {
            return Err("no_capability");
        }
        let ttl = file.state_ttl_seconds.unwrap_or(STATE_TTL_MAX);
        if !(STATE_TTL_MIN..=STATE_TTL_MAX).contains(&ttl) {
            return Err("invalid_state_ttl");
        }
        let refused_tokens = match file.refused_tokens.as_deref() {
            None | Some("discard") => RefusedTokens::Discard,
            Some("revoke") => RefusedTokens::Revoke,
            Some(_) => return Err("invalid_refused_tokens"),
        };
        Ok(Config {
            client_id,
            client_secret,
            redirect_uri,
            app_origin: file.app_origin,
            allowed,
            state_ttl: Duration::from_secs(ttl),
            refused_tokens,
        })
    }

    /// The capabilities of one start: the named ones, or the default, all of
    /// them allowed by this configuration. Never widened beyond the request.
    pub(crate) fn select(&self, requested: &[String]) -> Result<Vec<&'static str>, &'static str> {
        let mut selected = Vec::new();
        let names: Vec<&str> = if requested.is_empty() {
            DEFAULT_CAPABILITIES.to_vec()
        } else {
            requested.iter().map(String::as_str).collect()
        };
        if names.len() > CATALOG.len() {
            return Err("google_connect_capability_unknown");
        }
        for name in names {
            let id = capability(name).ok_or("google_connect_capability_unknown")?;
            if !self.allowed.contains(&id) {
                return Err("google_connect_capability_not_allowed");
            }
            if !selected.contains(&id) {
                selected.push(id);
            }
        }
        Ok(selected)
    }
}

/// The exact scopes requested for these capabilities: identity first.
pub(crate) fn scopes_for(capabilities: &[&'static str]) -> Vec<&'static str> {
    let mut scopes: Vec<&'static str> = BASE_SCOPES.to_vec();
    for capability in capabilities {
        if let Some(scope) = scope_of(capability) {
            if !scopes.contains(&scope) {
                scopes.push(scope);
            }
        }
    }
    scopes
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    pub(crate) fn file(extra: serde_json::Value) -> String {
        let mut base = json!({"format": FORMAT,
            "client_id": "000000000000-synthetic.apps.googleusercontent.com",
            "client_secret_ref": "credential:google-oauth-client-secret",
            "redirect_uri": "https://connect.example.invalid/oauth/gmail/callback",
            "app_origin": "https://app.example.invalid",
            "allowed_capabilities": ["gmail_send", "gmail_read"]});
        for (k, v) in extra.as_object().unwrap() {
            if v.is_null() {
                base.as_object_mut().unwrap().remove(k);
            } else {
                base[k] = v.clone();
            }
        }
        base.to_string()
    }

    #[test]
    fn a_valid_file_keeps_the_callback_and_holds_only_references() {
        let config = Config::parse(&file(json!({}))).unwrap();
        assert_eq!(
            config.redirect_uri,
            "https://connect.example.invalid/oauth/gmail/callback"
        );
        assert_eq!(
            config.client_secret,
            SecretRef::SystemdCredential("google-oauth-client-secret".into())
        );
        assert_eq!(config.state_ttl, Duration::from_secs(30 * 60));
        assert_eq!(config.refused_tokens, RefusedTokens::Discard);
        assert_eq!(
            Config::parse(&file(json!({"refused_tokens": "revoke"})))
                .unwrap()
                .refused_tokens,
            RefusedTokens::Revoke
        );
        let file_ref = Config::parse(&file(
            json!({"client_secret_ref": "file:/srv/synthetic/google-oauth-client-secret"}),
        ))
        .unwrap();
        assert_eq!(
            file_ref.client_secret,
            SecretRef::PrivateFile("/srv/synthetic/google-oauth-client-secret".into())
        );
        assert_eq!(config.allowed, vec!["gmail_send", "gmail_read"]);
    }

    #[test]
    fn inline_secrets_foreign_callbacks_and_unknown_scopes_are_refused() {
        for (extra, reason) in [
            (json!({"client_secret": "inline"}), "invalid_json"),
            (
                json!({"client_secret_ref": "synthetic-inline-secret"}),
                "invalid_client_secret_ref",
            ),
            (
                json!({"client_secret_ref": "credential:../x"}),
                "invalid_client_secret_ref",
            ),
            (
                json!({"client_secret_ref": "file:relative/secret"}),
                "invalid_client_secret_ref",
            ),
            (
                json!({"client_secret_ref": "file:/srv/synthetic/../secret"}),
                "invalid_client_secret_ref",
            ),
            (
                json!({"redirect_uri": "http://connect.example.invalid/oauth/gmail/callback"}),
                "invalid_redirect_uri",
            ),
            (
                json!({"redirect_uri": "https://connect.example.invalid/api/v2/callback"}),
                "invalid_redirect_uri",
            ),
            (
                json!({"redirect_uri": "https://user@connect.example.invalid/oauth/gmail/callback"}),
                "invalid_redirect_uri",
            ),
            (
                json!({"app_origin": "https://app.example.invalid/"}),
                "invalid_app_origin",
            ),
            (
                json!({"allowed_capabilities": ["gmail_send", "admin"]}),
                "unknown_capability",
            ),
            (json!({"allowed_capabilities": []}), "no_capability"),
            (json!({"state_ttl_seconds": 3600}), "invalid_state_ttl"),
            (json!({"refused_tokens": "keep"}), "invalid_refused_tokens"),
            (json!({"client_id": "someone"}), "invalid_client_id"),
            (json!({"format": "v0"}), "unknown_format"),
        ] {
            assert_eq!(
                Config::parse(&file(extra.clone())).err(),
                Some(reason),
                "{extra}"
            );
        }
    }

    #[test]
    fn a_start_never_widens_beyond_the_allowed_capabilities() {
        let config = Config::parse(&file(json!({}))).unwrap();
        assert_eq!(config.select(&[]).unwrap(), vec!["gmail_send"]);
        assert_eq!(
            config
                .select(&["gmail_read".into(), "gmail_read".into()])
                .unwrap(),
            vec!["gmail_read"]
        );
        assert_eq!(
            config.select(&["drive_file".into()]),
            Err("google_connect_capability_not_allowed")
        );
        assert_eq!(
            config.select(&["owner".into()]),
            Err("google_connect_capability_unknown")
        );
        assert_eq!(
            scopes_for(&["gmail_send"]),
            vec![
                "openid",
                "https://www.googleapis.com/auth/userinfo.email",
                "https://www.googleapis.com/auth/userinfo.profile",
                "https://www.googleapis.com/auth/gmail.send"
            ]
        );
    }
}
