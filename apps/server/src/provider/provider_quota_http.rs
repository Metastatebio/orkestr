//! Passive, explicitly owner-bound projection of the provider quota files the
//! broker writes. Never contacts a provider.
use crate::{browser, AppState, Error};
use axum::{
    extract::{RawQuery, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use orkestr_v2_contracts::OwnerId;
use orkestr_v2_store_sqlite::ledger::GoalSessions;
use serde::{Deserialize, Serialize};

#[path = "provider_quota_files.rs"]
mod files;

/// Set by the service package from its quota projections: the owner, the user
/// that writes the files, and each provider's file and account reference.
pub const SOURCES_ENV: &str = "ORKESTR_V2_PROVIDER_QUOTA_SOURCES";
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    owner_id: OwnerId,
    writer_uid: u32,
    codex: Option<files::File>,
    claude: Option<files::File>,
}
impl Source {
    pub(crate) async fn mcp_snapshot(&self, owner: &str) -> Option<serde_json::Value> {
        if owner != self.owner_id.to_string() {
            return None;
        }
        let snapshot = self.snapshot().await;
        let mut projection = serde_json::to_value(&snapshot).ok()?;
        projection["generatedAt"] = serde_json::to_value(snapshot.quota.generated_at).ok()?;
        projection["staleAfterMs"] = files::STALE_AFTER_MS.into();
        projection["quota"]["codex"]["source"] =
            serde_json::to_value(snapshot.quota.codex.source).ok()?;
        projection["quota"]["claude"]["source"] =
            serde_json::to_value(snapshot.quota.claude.source).ok()?;
        Some(projection)
    }

    pub fn parse(value: &str) -> Result<Self, &'static str> {
        let source: Self =
            serde_json::from_str(value).map_err(|_| "provider quota sources invalid")?;
        let absolute =
            |file: &Option<files::File>| file.as_ref().is_none_or(|file| file.path.is_absolute());
        if source.owner_id.0.is_nil() || !absolute(&source.codex) || !absolute(&source.claude) {
            return Err("provider quota sources invalid");
        }
        Ok(source)
    }

    /// The Codex file's identities, for the parallel-slot gate.
    pub fn codex_identity(&self) -> Option<(uuid::Uuid, uuid::Uuid)> {
        let codex = self.codex.as_ref()?;
        Some((self.owner_id.0, codex.account_ref))
    }

    /// Both files, read now, each within a short wait.
    async fn snapshot(&self) -> Snapshot {
        let now = jiff::Timestamp::now().as_millisecond();
        let read = |file: &Option<files::File>, name| {
            let file = file.clone();
            async move {
                match file {
                    Some(file) => {
                        files::read(&file, name, self.owner_id.0, self.writer_uid, now).await
                    }
                    None => Provider::default(),
                }
            }
        };
        let (codex, claude) =
            tokio::join!(read(&self.codex, "codex"), read(&self.claude, "claude"));
        Snapshot {
            quota: Quotas {
                codex,
                claude,
                generated_at: files::iso(now),
            },
            stale_after_ms: None,
        }
    }
}
impl Source {
    /// The WhatsApp debug footer's quota lines (codex, claude) for `owner`.
    /// `None` for another owner; the footer then reads "no data", as it does
    /// for a provider without a reading.
    pub(crate) async fn footer_quota(&self, owner: &OwnerId) -> Option<(FooterQuota, FooterQuota)> {
        if *owner != self.owner_id {
            return None;
        }
        let snapshot = self.snapshot().await;
        Some(footer_quotas(&snapshot.quota))
    }

    /// The providers whose weekly allowance has room for more than one goal session a day.
    pub(crate) async fn goal_sessions(&self, now: i64) -> GoalSessions {
        let (codex, claude) = footer_quotas(&self.snapshot().await.quota);
        GoalSessions {
            codex: has_spare(&codex, now),
            claude: has_spare(&claude, now),
        }
    }
}

use crate::whatsapp::rendering::{
    ProviderQuota as FooterQuota, QuotaStatus as FooterStatus, QuotaWindow as FooterWindow,
};

/// A fifth of the week's allowance is left, and no less of it than of the week.
fn has_spare(quota: &FooterQuota, now: i64) -> bool {
    const WEEK_MS: f64 = 7.0 * 24.0 * 60.0 * 60.0 * 1000.0;
    let (Some(left), Some(resets)) = (quota.weekly.remaining_pct, quota.weekly.resets_at_ms) else {
        return false;
    };
    let week_left = (resets as f64 - now as f64) / WEEK_MS * 100.0;
    !quota.stale && !quota.limited && left >= 20.0 && left >= week_left
}

fn footer_quotas(quota: &Quotas) -> (FooterQuota, FooterQuota) {
    (
        footer_provider(&quota.codex),
        footer_provider(&quota.claude),
    )
}

/// One provider's snapshot entry as the footer renders it
/// (`providerQuotaLine` in the Legacy relay).
fn footer_provider(provider: &Provider) -> FooterQuota {
    let window =
        |pct: Option<f64>, status: Option<WindowStatus>, resets: &Option<String>| FooterWindow {
            remaining_pct: pct,
            status: status.map(|status| match status {
                WindowStatus::Allowed => FooterStatus::Allowed,
                WindowStatus::AllowedWarning => FooterStatus::AllowedWarning,
                WindowStatus::Rejected => FooterStatus::Rejected,
            }),
            resets_at_ms: resets.as_deref().and_then(epoch_ms),
        };
    FooterQuota {
        five_hour: window(
            provider.five_hour_remaining_pct,
            provider.five_hour_status,
            &provider.five_hour_resets_at,
        ),
        weekly: window(
            provider.weekly_remaining_pct,
            provider.weekly_status,
            &provider.weekly_resets_at,
        ),
        limited: provider.limited,
        stale: provider.stale,
    }
}

/// `quotaEpochMs`: epoch seconds or milliseconds, or an RFC 3339 time.
fn epoch_ms(value: &str) -> Option<u64> {
    if let Ok(number) = value.parse::<f64>() {
        if number.is_finite() && number > 0.0 {
            let ms = if number < 1e12 {
                number * 1000.0
            } else {
                number
            };
            return Some(ms as u64);
        }
        return None;
    }
    let ms = value.parse::<jiff::Timestamp>().ok()?.as_millisecond();
    u64::try_from(ms).ok().filter(|ms| *ms > 0)
}

// Closed, non-sensitive provider status. A login connection is not quota telemetry.
#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum WindowStatus {
    Allowed,
    AllowedWarning,
    Rejected,
}
#[derive(Clone, Copy, Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "kebab-case")]
enum ObservationSource {
    Telemetry,
}
#[derive(Clone, Default, Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "camelCase")]
struct Provider {
    five_hour_remaining_pct: Option<f64>,
    weekly_remaining_pct: Option<f64>,
    five_hour_resets_at: Option<String>,
    weekly_resets_at: Option<String>,
    observed_at: Option<String>,
    five_hour_status: Option<WindowStatus>,
    weekly_status: Option<WindowStatus>,
    #[serde(default, skip_serializing)]
    source: Option<ObservationSource>,
    #[serde(default)]
    stale: bool,
    #[serde(default)]
    limited: bool,
}
#[derive(Clone, Default, Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "camelCase")]
struct Quotas {
    codex: Provider,
    claude: Provider,
    #[serde(default, skip_serializing)]
    generated_at: Option<String>,
}
#[derive(Clone, Serialize)]
#[cfg_attr(test, derive(Deserialize))]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    quota: Quotas,
    stale_after_ms: Option<u64>,
}
fn unavailable() -> Error {
    Error(
        StatusCode::SERVICE_UNAVAILABLE,
        "quota_unavailable",
        "Provider quotas unavailable",
    )
}
pub(crate) async fn read(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Result<Response, Error> {
    // Cookie-only owner session; no requested owner/account selector.
    let owner = browser::owner(&state, &headers).await?;
    if query.is_some() {
        return Err(Error(
            StatusCode::BAD_REQUEST,
            "quota_query_rejected",
            "Quota query rejected",
        ));
    }
    let source = state
        .provider_quota
        .as_ref()
        .filter(|s| s.owner_id == owner)
        .ok_or_else(unavailable)?;
    let snapshot = source.snapshot().await;
    // Revalidate after any wait, including session revocation.
    if browser::owner(&state, &headers).await? != owner {
        return Err(crate::unauthorized());
    }
    let mut response = Json(snapshot).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    Ok(response)
}
#[cfg(test)]
#[path = "provider_quota_http_tests.rs"]
mod http_tests;
#[cfg(test)]
mod tests {
    use super::*;
    /// The snapshot the quota route serves renders the quota lines the
    /// Legacy relay printed for the same snapshot (rendering baseline).
    #[test]
    fn footer_quota_lines_match_the_legacy_relay() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../tests/contracts/whatsapp/v1/rendering-baseline.json"
        ))
        .unwrap();
        let snapshot: Snapshot =
            serde_json::from_value(serde_json::json!({"quota": fixture["quota"]})).unwrap();
        let (codex, claude) = footer_quotas(&snapshot.quota);
        let now = fixture["now"]
            .as_str()
            .unwrap()
            .parse::<jiff::Timestamp>()
            .unwrap();
        let footer = crate::whatsapp::rendering::DebugFooter {
            configured: Default::default(),
            codex,
            claude,
            now_ms: now.as_millisecond() as u64,
            queue_depth: 1,
            load_pct: 25,
            process_cpu_pct: 0,
        };
        let legacy = fixture["group"][1]["text"].as_str().unwrap();
        let block = footer.block(None);
        assert!(
            legacy.ends_with(&block),
            "{block:?} not at the end of {legacy:?}"
        );
        assert_eq!(
            block,
            "codex wk: 80%\nclaude 5h: 90% (1h30) wk: 70%\nq:1 · load:25% · api:0% · help:/help"
        );
    }
    #[test]
    fn footer_quota_reset_times_accept_seconds_milliseconds_and_rfc3339() {
        assert_eq!(epoch_ms("1767267000"), Some(1_767_267_000_000));
        assert_eq!(epoch_ms("1767267000000"), Some(1_767_267_000_000));
        assert_eq!(epoch_ms("2026-01-01T11:30:00Z"), Some(1_767_267_000_000));
        assert_eq!(epoch_ms("0"), None);
    }
}
