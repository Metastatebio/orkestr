//! The page of one desk, `/desk/<slug>`: the address chats and settings hand out for a desk.

// The page itself holds nothing private and says nothing about which desks exist. It signs the
// owner in when needed and then uses the owner's own session for the desk's view. It lives outside
// the API prefix, so a tapped link opens it even where the browser withholds the session cookie
// from the first, cross-site request.
use crate::desktop_host::not_found;
use crate::*;
use axum::extract::Path;
use axum::response::Html;

const PAGE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../ui/assets/owner/desk/page.html"
));
const SCRIPT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../ui/assets/owner/desk/page.js"
));
pub(crate) const POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data: blob:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route("/desk/page.js", get(script))
        .route("/desk/{slug}", get(page))
}

/// The address of a desk's page, relative to the app origin.
pub(crate) fn url(slug: &str) -> String {
    format!("/desk/{slug}")
}

async fn page(Path(slug): Path<String>) -> Result<Response, Error> {
    if !desktop_slug_valid(&slug) {
        return Err(not_found());
    }
    Ok((
        [
            (header::CONTENT_SECURITY_POLICY, POLICY),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        Html(PAGE),
    )
        .into_response())
}

async fn script() -> Response {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        SCRIPT,
    )
        .into_response()
}
