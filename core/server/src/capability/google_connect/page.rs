//! The small server-rendered pages of the connect flow: no script, no external resource.
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};

/// Form submissions stay here and may continue to Google's consent screen.
const POLICY: &str = "default-src 'none'; style-src 'unsafe-inline'; form-action 'self' https://accounts.google.com; frame-ancestors 'none'; base-uri 'none'";

pub(crate) fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// A complete page; `body` is already escaped HTML.
pub(crate) fn html(status: StatusCode, title: &str, body: &str) -> Response {
    let text = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{title}</title><style>body{{font:16px/1.5 system-ui,sans-serif;max-width:36rem;margin:3rem auto;padding:0 1rem}}label{{display:block;margin:.4rem 0}}button{{font:inherit;padding:.5rem 1rem;margin-top:1rem}}code{{word-break:break-all}}</style></head><body><h1>{title}</h1>{body}</body></html>",
        title = escape(title),
    );
    let mut response = (status, text).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(POLICY),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// A message page with one link back into Orkestr.
pub(crate) fn message(status: StatusCode, title: &str, text: &str, back: &str) -> Response {
    let link = if back.is_empty() {
        String::new()
    } else {
        format!("<p><a href=\"{}\">Back to Orkestr</a></p>", escape(back))
    };
    html(status, title, &format!("<p>{}</p>{link}", escape(text)))
}

pub(super) fn start_form(
    allowed: &[&str],
    ticket: &str,
    checked: impl Fn(&str) -> bool,
    error: Option<&str>,
) -> Response {
    let (status, alert) = match error {
        Some(text) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("<p role=\"alert\">{}</p>", escape(text)),
        ),
        None => (StatusCode::OK, String::new()),
    };
    let mut boxes = String::new();
    for id in allowed {
        let selected = if checked(id) { " checked" } else { "" };
        boxes.push_str(&format!(
            "<label><input type=\"checkbox\" name=\"capability\" value=\"{id}\"{selected}> {}</label>",
            escape(capability_label(id)),
        ));
    }
    html(
        status,
        "Connect Google",
        &format!(
            "{alert}<p>Choose what Orkestr may do with your Google account. Google asks you to confirm exactly this access.</p><form method=\"get\" action=\"{go}\"><input type=\"hidden\" name=\"ticket\" value=\"{}\">{boxes}<label>Google account (optional) <input type=\"email\" name=\"login_hint\" autocomplete=\"email\"></label><button type=\"submit\">Continue to Google</button></form><p>The grant is kept in Orkestr's private vault. No chat can use it until you allow one.</p>",
            escape(ticket),
            go = super::GO,
        ),
    )
}

pub(super) fn capability_label(id: &str) -> &'static str {
    match id {
        "gmail_read" => "Gmail: read messages",
        "gmail_actions" => "Gmail: archive, mark and label",
        "gmail_send" => "Gmail: send messages you approve",
        "gmail_drafts" => "Gmail: create and send drafts you approve",
        "calendar_read" => "Calendar: read events",
        "calendar_actions" => "Calendar: change events you own",
        "drive_file" => "Drive: only files used with Orkestr",
        _ => "Unknown",
    }
}

/// A redirect that carries no referrer.
pub(crate) fn see_other(location: &str) -> Response {
    let mut response = StatusCode::SEE_OTHER.into_response();
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(location) {
        headers.insert(header::LOCATION, value);
    }
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// What the owner reads for one fixed outcome code.
pub(crate) fn explain(code: &str) -> &'static str {
    match code {
        "google_connect_state_issuer_unknown" => "This sign-in answer belongs to another connect flow. Nothing was saved here.",
        "google_connect_state_mismatch" => "This sign-in answer does not match a started connection (it may be from before a restart). Start again from Orkestr.",
        "google_connect_state_replayed" => "This sign-in answer was already used. Nothing more was saved.",
        "google_connect_state_expired" => "This connection request expired. Start again from Orkestr.",
        "google_connect_state_required" | "google_connect_callback_invalid" => "This address is missing its connection details. Start again from Orkestr.",
        "google_connect_consent_denied" => "Google access was not granted. Nothing was saved.",
        "google_connect_scope_denied" => "Google did not grant all requested access, so nothing was saved. Start again and allow the access you selected.",
        "google_connect_scope_widened" => "Google returned more access than was requested, so nothing was saved.",
        "google_connect_account_mismatch" => "You signed in with a different Google account than requested. Nothing was saved.",
        "google_connect_account_unverified" => "Google did not confirm the account's address. Nothing was saved.",
        "google_connect_offline_access_missing" => "Google did not grant lasting access. Nothing was saved.",
        "google_connect_vault_write_failed" | "google_connect_vault_conflict" => "The grant could not be stored in the vault, so nothing was saved. Try again later.",
        "google_connect_exchange_rejected" => "Google refused this sign-in answer. Start again from Orkestr.",
        "google_connect_provider_unavailable" | "google_connect_provider_error" => "Google could not be reached or reported an error. Nothing was saved.",
        "google_connect_client_secret_unavailable" | "google_connect_unconfigured" | "google_connect_vault_unavailable" => "Google connect is not set up on this server. Nothing was saved.",
        _ => "The connection could not be completed. Nothing was saved.",
    }
}

/// What the owner reads about the tokens of a refused attempt.
pub(crate) fn token_fate(fate: super::flows::TokenFate) -> &'static str {
    use super::flows::TokenFate;
    match fate {
        TokenFate::NotIssued => "",
        TokenFate::Discarded => " The tokens Google issued for this attempt were discarded without being stored.",
        TokenFate::Revoked => " The grant was revoked at Google.",
        TokenFate::RevokeFailed => " Revoking the grant at Google failed; remove Orkestr's access in your Google account if you do not want it.",
    }
}
