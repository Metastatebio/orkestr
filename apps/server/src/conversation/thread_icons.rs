//! A chat's Orkestr icon, drawn from its name ("ORKESTR" over the chat name, "W<n>" for worker
//! sub-chats): `GET /api/v2/thread-icons/{conversation}`.
//! Retires: W4-07 (older-runtime chat icons)

use crate::*;
use axum::{
    extract::Path,
    http::header::{CACHE_CONTROL, CONTENT_TYPE},
};

pub(crate) fn router() -> Router<AppState> {
    Router::new().route("/api/v2/thread-icons/{conversation}", get(icon))
}

/// V1 `splitChatIconWords` (web UI).
fn words(title: &str) -> Vec<String> {
    let lower = title.to_string();
    let replaced = replace_ci(
        &replace_ci(&lower, "personalized", "personal"),
        "metabolimics",
        "metabolomics",
    );
    let cleaned: String = replaced
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { ' ' })
        .collect();
    let list: Vec<String> = cleaned.split_whitespace().map(str::to_owned).collect();
    if list.is_empty() {
        vec!["main".into()]
    } else {
        list
    }
}
fn replace_ci(text: &str, from: &str, to: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::new();
    let mut i = 0;
    while let Some(found) = lower[i..].find(from) {
        out.push_str(&text[i..i + found]);
        out.push_str(to);
        i += found + from.len();
    }
    out.push_str(&text[i..]);
    out
}
fn cut(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

/// V1 `chatIconLines` (web UI, including the worker variant).
pub(crate) fn lines(title: &str) -> Vec<String> {
    let words = words(title);
    if let Some(index) = words.iter().position(|w| w.eq_ignore_ascii_case("worker")) {
        if let Some(number) = words.get(index + 1) {
            let topic = if index == 0 {
                "chat".to_owned()
            } else {
                words[..index].join(" ")
            };
            return vec!["ORKESTR".into(), format!("W{number}"), topic.to_uppercase()]
                .into_iter()
                .map(|l| cut(&l, 11))
                .collect();
        }
    }
    if words.len() == 1 && words[0].eq_ignore_ascii_case("main") {
        return vec!["ORKESTR".into(), "MAIN".into()];
    }
    if words.len() == 1 {
        return vec!["ORKESTR".into(), cut(&words[0].to_uppercase(), 12)];
    }
    vec![
        "ORKESTR".into(),
        cut(&words[0].to_uppercase(), 11),
        cut(&words[1..].join(" ").to_uppercase(), 11),
    ]
}

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// V1 `chatIconSvg` (WhatsApp group picture generator), same geometry and colours.
pub(crate) fn svg(title: &str) -> String {
    let lines = lines(title);
    let longest = lines
        .iter()
        .map(|l| l.chars().count())
        .max()
        .unwrap_or(1)
        .max(1);
    let width_limited = (580.0 / (longest as f64 * 0.5)).floor() as i64;
    let height_limited = if lines.len() >= 3 { 150 } else { 190 };
    let font = width_limited.min(height_limited).max(78);
    let gap = 22.max((font as f64 * 0.16).round() as i64);
    let line_height = (font as f64 * 0.82).round() as i64;
    let n = lines.len() as i64;
    let total = n * line_height + (n - 1) * gap;
    let first = ((640 - total) as f64 / 2.0 + line_height as f64 - 4.0).round() as i64;
    let text: String = lines
        .iter()
        .enumerate()
        .map(|(i, line)| {
            let y = first + i as i64 * (line_height + gap);
            let v = escape(line);
            // Without V1's narrow font a long line would leave the canvas:
            // squeeze it into 600 px instead.
            let fit = if line.chars().count() as f64 * font as f64 * 0.62 > 600.0 {
                " textLength=\"600\" lengthAdjust=\"spacingAndGlyphs\""
            } else {
                ""
            };
            format!("<text x=\"320\" y=\"{y}\" class=\"outer\"{fit}>{v}</text><text x=\"320\" y=\"{y}\" class=\"inner\"{fit}>{v}</text>")
        })
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"640\" height=\"640\" viewBox=\"0 0 640 640\">\
<rect width=\"640\" height=\"640\" fill=\"#061006\"/>\
<circle cx=\"320\" cy=\"320\" r=\"282\" fill=\"#0a1d10\" stroke=\"#25d366\" stroke-width=\"12\"/>\
<circle cx=\"320\" cy=\"320\" r=\"238\" fill=\"none\" stroke=\"#123b20\" stroke-width=\"8\"/>\
<style>text{{font-family:\"Nimbus Sans Narrow\",\"Arial Narrow\",Arial,sans-serif;font-weight:900;font-size:{font}px;text-anchor:middle;dominant-baseline:alphabetic}}\
.outer{{fill:#25d366;stroke:#25d366;stroke-width:14px;stroke-linejoin:round}}\
.inner{{fill:#f6fff8;stroke:#000;stroke-width:6px;stroke-linejoin:round;paint-order:stroke fill}}</style>{text}</svg>\n"
    )
}

async fn icon(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(conversation): Path<String>,
) -> Result<Response, Error> {
    let (owner, credential) =
        crate::archived_history_http::owner_credential(&state, &headers).await?;
    let not_found = || Error(StatusCode::NOT_FOUND, "not_found", "No icon for this chat");
    let conversation = conversation.parse().map_err(|_| not_found())?;
    // A page load asks for every icon at once: this stays a keyed read
    // rather than a full sidebar projection per icon.
    let name = state
        .store
        .sidebar_name(&credential, &owner, &ConversationId(conversation))
        .await
        .map_err(|_| unauthorized())?
        .ok_or_else(not_found)?;
    Ok((
        [
            (CONTENT_TYPE, "image/svg+xml"),
            (CACHE_CONTROL, "private, max-age=3600"),
        ],
        svg(&name),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_follow_the_v1_app() {
        assert_eq!(lines("Orkestr Rust"), ["ORKESTR", "ORKESTR", "RUST"]);
        assert_eq!(
            lines("Orkestr Rust / Worker 1"),
            ["ORKESTR", "W1", "ORKESTR RUS"]
        );
        assert_eq!(lines("synthetic-group"), ["ORKESTR", "SYNTHETIC", "GROUP"]);
        assert_eq!(lines("solo"), ["ORKESTR", "SOLO"]);
        assert_eq!(lines("--"), ["ORKESTR", "MAIN"]);
        assert_eq!(
            lines("personalized-metabolimics"),
            ["ORKESTR", "PERSONAL", "METABOLOMIC"]
        );
    }

    #[test]
    fn svg_is_escaped() {
        let s = svg("a<b>&c");
        assert!(s.contains("ORKESTR"));
        assert!(!s.contains("<b>"));
    }

    /// GET returning status, content type and raw body (icons are not JSON).
    async fn raw_get(state: &AppState, path: &str, headers: &[&str]) -> (u16, String, Vec<u8>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = crate::router(state.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
        let mut request =
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:19882\r\nConnection: close\r\n");
        for h in headers {
            request.push_str(h);
            request.push_str("\r\n");
        }
        request.push_str("\r\n");
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        socket.read_to_end(&mut raw).await.unwrap();
        server.abort();
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&raw[..split]).to_string();
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        let kind = head
            .lines()
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-type: ")
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        (status, kind, raw[split + 4..].to_vec())
    }

    /// A sidebar page requests every icon at once; each must stay a keyed
    /// lookup, never a full sidebar projection per icon.
    #[test]
    fn icon_access_does_not_project_the_whole_sidebar() {
        let handler = include_str!("thread_icons.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        assert!(!handler.contains(concat!("sidebar_", "conversations(")));
    }

    #[tokio::test]
    async fn drawn_from_the_chats_name_for_its_owner() {
        use crate::conversation_resources_http::tests::case;
        let case = case().await;
        let auth = case.auth();
        let path = format!("/api/v2/thread-icons/{}", case.conversation);
        let (status, kind, body) = raw_get(&case.state, &path, &[&auth]).await;
        assert_eq!((status, kind.as_str()), (200, "image/svg+xml"));
        let (owner, _) = case
            .state
            .store
            .credentials("synthetic-owner")
            .await
            .unwrap()
            .unwrap();
        let name = case
            .state
            .store
            .sidebar_name(&case.bearer, &owner, &case.conversation)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(String::from_utf8(body).unwrap(), svg(&name));
        for unknown in [Uuid::new_v4().to_string(), "old-thread".into()] {
            let path = format!("/api/v2/thread-icons/{unknown}");
            let (status, _, _) = raw_get(&case.state, &path, &[&auth]).await;
            assert_eq!(status, 404, "{unknown}");
        }
        let (status, _, _) = raw_get(&case.state, &path, &[]).await;
        assert_eq!(status, 401);
        case.finish().await;
    }
}
