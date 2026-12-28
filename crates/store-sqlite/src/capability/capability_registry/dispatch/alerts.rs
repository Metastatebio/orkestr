//! Immediate operator posts on the reviewed Core route. Core admits the post
//! and its effect receipt in the same writer transaction as dispatch settlement.
use super::{recovery::StoredReceipt, *};
use crate::conversation_posts::{
    insert_operator_or_coordinator_post, normalized, CAPABILITY_NOTIFY_PREFIX,
};
use orkestr_v2_contracts::{
    operator_alerts::Severity, ConversationPostAuthor, ConversationPostRequest,
};

const MAX_ALERTS: usize = 8;
const MAX_ALERT_BYTES: usize = 6_000;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, untagged)]
pub enum DispatchAlert {
    Plain {
        event_id: String,
        severity: Severity,
        title: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        summary: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        body: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        link: String,
    },
    Prerendered {
        event_id: String,
        text: String,
    },
}

impl DispatchAlert {
    fn event_id(&self) -> &str {
        match self {
            Self::Plain { event_id, .. } | Self::Prerendered { event_id, .. } => event_id,
        }
    }

    fn render(&self) -> Result<String> {
        let event_id = self.event_id();
        if event_id.is_empty()
            || event_id.len() > 128
            || !event_id.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':' | b'.')
            })
        {
            return Err(ResourceError::Invalid);
        }
        match self {
            Self::Plain {
                severity,
                title,
                summary,
                body,
                link,
                ..
            } => render_plain(
                *severity,
                title,
                if summary.is_empty() { body } else { summary },
                link,
            ),
            Self::Prerendered { text, .. } => Ok(text.clone()),
        }
    }
}

fn render_plain(severity: Severity, title: &str, summary: &str, link: &str) -> Result<String> {
    if title.trim_matches(python_whitespace).is_empty()
        || link.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(ResourceError::Invalid);
    }
    let (emoji, prefix) = match severity {
        Severity::Info => ("ℹ️", ""),
        Severity::Warn => ("⚠️", ""),
        Severity::Crit => ("🚨", ""),
        Severity::Ok => ("✅", "Resolved: "),
    };
    let mut lines = vec![format!("{emoji} {prefix}{}", clip(title, 140))];
    lines.extend(
        summary
            .split(python_line_break)
            .filter(|line| !line.trim_matches(python_whitespace).is_empty())
            .take(4)
            .map(|line| clip(line, 200)),
    );
    if !link.is_empty() {
        lines.push(link.to_owned());
    }
    Ok(lines.join("\n"))
}

fn python_whitespace(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}')
}

fn python_line_break(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}'..='\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

fn clip(value: &str, max: usize) -> String {
    let mut text = value
        .split(python_whitespace)
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if let Some((index, _)) = text.char_indices().nth(max) {
        let last = text[..index]
            .char_indices()
            .next_back()
            .map_or(0, |(at, _)| at);
        text.truncate(last);
        text.push('…');
    }
    text
}

pub(super) fn digest_alerts(alerts: &[DispatchAlert]) -> Result<String> {
    let payload = json(&alerts)?;
    if alerts.len() > MAX_ALERTS || payload.len() > MAX_ALERT_BYTES {
        return Err(ResourceError::Invalid);
    }
    Ok(crate::digest(&payload))
}

/// Returns a policy refusal before creating any effect. The caller rolls back
/// the savepoint on refusal, including prior items from the same batch.
pub(super) async fn admit(
    store: &Store,
    tx: &mut Transaction<'_, Sqlite>,
    receipt: &StoredReceipt,
    settlement: &DispatchSettle,
    now: i64,
) -> Result<AlertPostIds> {
    let row: VersionRow = sqlx::query_as("SELECT * FROM capability_versions WHERE seq=?")
        .bind(receipt.capability_seq)
        .fetch_one(&mut **tx)
        .await
        .map_err(unavailable)?;
    let manifest = row.manifest()?;
    let permissions = match &manifest.v1().kind {
        CapabilityKind::HostTool { operations, .. } => operations
            .iter()
            .find(|operation| operation.name.as_str() == receipt.operation)
            .map(|operation| &operation.permissions),
        CapabilityKind::Watcher { .. } if receipt.watcher_activation.is_some() => {
            Some(&manifest.v1().permissions)
        }
        _ => None,
    };
    if row.required_tier < ReviewTier::T1 as i64
        || !permissions.is_some_and(|permissions| {
            permissions
                .iter()
                .any(|permission| permission.as_str() == OPERATOR_ALERT_PERMISSION)
        })
        || row.lifecycle != "active"
        || !row.current_install
        || settlement.stop.boot_id.to_string() != receipt.boot_id
        || capability_grant(tx, row.seq, &settlement.scope.conversation).await?
            != receipt.grant_event_seq
    {
        return Err(ResourceError::Unauthorized);
    }
    let still_attested: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM capability_dispatch_bindings d
         JOIN capability_audit a ON a.seq=d.receipt_seq
         JOIN agent_timer_grants g ON g.owner_id=d.owner_id AND g.conversation_id=a.conversation_id
         WHERE d.receipt_seq=?1 AND g.generation=d.chat_grant_generation AND g.grant_hash=d.chat_grant_hash
         AND NOT EXISTS(SELECT 1 FROM restricted_threads WHERE conversation_id=a.conversation_id AND enabled=1)
         AND NOT EXISTS(SELECT 1 FROM whatsapp_chat_provisions
             WHERE owner_id=d.owner_id AND conversation_id=a.conversation_id AND archived=1)
         AND CASE WHEN d.watcher_activation IS NULL THEN EXISTS(
             SELECT 1 FROM production_runs r WHERE r.id=d.run_id AND r.owner_id=d.owner_id
               AND r.conversation_id=a.conversation_id AND r.dispatch_fence=CAST(d.dispatch_fence AS INTEGER)
               AND r.state IN ('starting','running') AND r.dispatch_state='delivery_unknown'
               AND r.lease_deadline_ms>?2)
         ELSE EXISTS(SELECT 1 FROM capability_watch_timers w WHERE w.capability_seq=a.capability_seq
               AND w.generation=d.watcher_activation AND w.run_id=d.run_id AND w.shadow=0
               AND w.attempt=CAST(d.dispatch_fence AS INTEGER) AND w.deadline_at_ms>?2) END)",
    )
    .bind(receipt.seq)
    .bind(settlement.stop.observed_at_ms)
    .fetch_one(&mut **tx)
    .await
    .map_err(unavailable)?;
    if !still_attested {
        return Err(ResourceError::Unauthorized);
    }

    let route: String = sqlx::query_scalar(
        "SELECT c.id FROM capability_alert_routes d JOIN conversations c ON c.id=d.conversation_id
         WHERE d.capability_seq=? AND c.owner_id=?
           AND NOT EXISTS(SELECT 1 FROM restricted_threads WHERE conversation_id=c.id AND enabled=1)
           AND NOT EXISTS(SELECT 1 FROM whatsapp_chat_provisions
               WHERE owner_id=c.owner_id AND conversation_id=c.id AND archived=1)",
    )
    .bind(row.seq)
    .bind(&receipt.owner_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(unavailable)?
    .ok_or(ResourceError::NotFound)?;
    let conversation = ConversationId(Uuid::parse_str(&route).map_err(unavailable)?);
    if receipt.capability_id == "platform.owner-notify-delivery"
        && (receipt.watcher_activation.is_none()
            || store
                .live_runner(&row, manifest.v1())?
                .map(|runner| runner.target)
                != Some(conversation.0))
    {
        return Err(ResourceError::Unauthorized);
    }
    let mut post_ids = AlertPostIds::new();
    for alert in &settlement.operator_alerts {
        let key = format!(
            "{CAPABILITY_NOTIFY_PREFIX}{}",
            crate::digest(&json(&(
                &receipt.owner_id,
                &receipt.capability_id,
                alert.event_id(),
            ))?)
        );
        let request = normalized(&ConversationPostRequest {
            request_key: key.clone(),
            author: ConversationPostAuthor::Operator,
            label: None,
            provider: None,
            model: None,
            reasoning_effort: None,
            include_needs_you_footer: false,
            text: alert.render()?,
            approval: None,
        })?;
        let post = insert_operator_or_coordinator_post(
            tx,
            &settlement.scope.owner,
            &conversation,
            &request,
            now,
        )
        .await?;
        let post_id = post.post.id;
        let target: Option<String> = sqlx::query_scalar(
            "INSERT INTO capability_effects(effect_key,capability_seq,shadow,target_id,prepared_at_ms,committed_at_ms)
             VALUES(?,?,0,?,?,?) ON CONFLICT(effect_key) DO NOTHING RETURNING target_id",
        )
        .bind(&key)
        .bind(row.seq)
        .bind(post_id.to_string())
        .bind(now)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(unavailable)?;
        if target.is_none() {
            let same: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM capability_effects WHERE effect_key=? AND shadow=0
                   AND target_id=? AND committed_at_ms IS NOT NULL)",
            )
            .bind(key)
            .bind(post_id.to_string())
            .fetch_one(&mut **tx)
            .await
            .map_err(unavailable)?;
            if !same {
                return Err(ResourceError::Conflict(
                    "capability_operator_alert_conflict",
                ));
            }
        }
        post_ids.insert(alert.event_id().to_owned(), post_id);
    }
    Ok(post_ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{
        io::Write,
        path::PathBuf,
        process::{Command, Stdio},
    };

    #[test]
    fn operator_alert_rejects_mixed_plain_and_prerendered_fields() {
        assert!(serde_json::from_value::<DispatchAlert>(json!({
            "event_id": "fixture:batch", "text": "Rendered", "severity": "warn", "title": "Plain"
        }))
        .is_err());
    }

    #[test]
    fn dispatch_operator_alert_rendering_matches_the_pinned_legacy_renderer() {
        let fixtures = json!([
            {"event_id":"n:1","severity":"warn","title":"Local fixture", "summary":" one\r\n\n two\u{85}three\u{2028}four\nfive", "link":"https://example.invalid/evidence"},
            {"event_id":"n:2","severity":"ok","title":"é".repeat(150), "body":format!("{}\nNext", "α".repeat(210))},
            {"event_id":"n:3","severity":"crit","title":"a\u{a0}\u{1f}b", "summary":"  x\u{2003}y", "body":"ignored"},
            {"event_id":"n:4","severity":"info","title":"Report"}
        ]);
        let rendered: Vec<String> = serde_json::from_value::<Vec<DispatchAlert>>(fixtures.clone())
            .unwrap()
            .iter()
            .map(|alert| alert.render().unwrap())
            .collect();
        assert_eq!(
            rendered,
            [
                "⚠️ Local fixture\none\ntwo\nthree\nfour\nhttps://example.invalid/evidence"
                    .to_owned(),
                format!(
                    "✅ Resolved: {}…\n{}…\nNext",
                    "é".repeat(139),
                    "α".repeat(199)
                ),
                "🚨 a b\nx y".to_owned(),
                "ℹ️ Report".to_owned(),
            ]
        );
        let Some(host) = std::env::var_os("ORKESTR_PARITY_HOST_CHECKOUT") else {
            return;
        };
        let source =
            PathBuf::from(host).join("ops/owner-alerts-20261110/usr/local/bin/orkestr-notify");
        // Execute only the three pure definitions. The legacy module's imports,
        // config, transport, entry point and state are outside this fixture.
        let script = r#"
import ast, json, pathlib, sys
source = pathlib.Path(sys.argv[1])
body = ast.parse(source.read_bytes(), str(source)).body
selected = [node for node in body if
    (isinstance(node, ast.FunctionDef) and node.name in ('clip', 'render_item')) or
    (isinstance(node, ast.Assign) and isinstance(node.targets[0], ast.Name) and node.targets[0].id == 'EMOJI')]
scope = {}
exec(compile(ast.Module(body=selected, type_ignores=[]), str(source), 'exec'), scope)
print(json.dumps([scope['render_item']({'body': '', **item}) for item in json.load(sys.stdin)]))
"#;
        let mut oracle = Command::new("python3")
            .args(["-I", "-S", "-B", "-c", script])
            .arg(source)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        oracle
            .stdin
            .take()
            .unwrap()
            .write_all(fixtures.to_string().as_bytes())
            .unwrap();
        let output = oracle.wait_with_output().unwrap();
        assert!(output.status.success());
        assert_eq!(
            serde_json::from_slice::<Vec<String>>(&output.stdout).unwrap(),
            rendered
        );
    }
}
