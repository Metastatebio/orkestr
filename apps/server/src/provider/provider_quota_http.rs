//! Passive, explicitly owner-bound projection of the older runtime's provider quota. Never
//! contacts a provider.
//! Retires: W4-07 (older-runtime quota projection)
use crate::{browser, desktop_broker::Broker, AppState, Error};
use axum::{
    extract::{RawQuery, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use orkestr_v2_contracts::OwnerId;
use serde::{Deserialize, Serialize};
use std::{os::unix::fs::MetadataExt, path::Path};

#[path = "provider_quota_cache.rs"]
mod cache;

pub const CONFIG_ENV: &str = "ORKESTR_V2_PROVIDER_QUOTA_CONFIG";
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    v1_url: String,
    bearer_token: String,
    owner_id: OwnerId,
    legacy_owner_id: String,
}
pub(crate) struct Source {
    broker: Broker,
    owner: OwnerId,
    legacy_owner: String,
    cache: cache::Cache,
}
impl Source {
    pub(crate) async fn mcp_snapshot(
        self: &std::sync::Arc<Self>,
        owner: &str,
    ) -> Option<serde_json::Value> {
        if owner != self.owner.to_string() {
            return None;
        }
        let snapshot = self.snapshot().await.ok()?;
        let mut projection = serde_json::to_value(&snapshot).ok()?;
        projection["generatedAt"] = serde_json::to_value(snapshot.quota.generated_at).ok()?;
        if let Some(stale_after_ms) = snapshot.quota.stale_after_ms {
            projection["staleAfterMs"] = stale_after_ms.into();
        }
        projection["quota"]["codex"]["source"] =
            serde_json::to_value(snapshot.quota.codex.source).ok()?;
        projection["quota"]["claude"]["source"] =
            serde_json::to_value(snapshot.quota.claude.source).ok()?;
        Some(projection)
    }

    pub fn load(path: &Path) -> Result<Self, &'static str> {
        let meta = std::fs::symlink_metadata(path).map_err(|_| "quota config unreadable")?;
        if !meta.is_file()
            || meta.mode() & 0o077 != 0
            || meta.uid() != rustix::process::getuid().as_raw()
            || meta.len() > 8192
        {
            return Err("quota config must be a private regular file");
        }
        let cfg: Config =
            serde_json::from_slice(&std::fs::read(path).map_err(|_| "quota config unreadable")?)
                .map_err(|_| "quota config invalid")?;
        if cfg.owner_id.0.is_nil()
            || cfg.legacy_owner_id.is_empty()
            || cfg.legacy_owner_id.len() > 128
            || !cfg
                .legacy_owner_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
        {
            return Err("explicit quota owner binding required");
        }
        Ok(Self {
            broker: Broker::new(&cfg.v1_url, cfg.bearer_token)?,
            owner: cfg.owner_id,
            legacy_owner: cfg.legacy_owner_id,
            cache: cache::Cache::default(),
        })
    }
}
impl Source {
    /// The WhatsApp debug footer's quota lines (codex, claude) for `owner`,
    /// from the cached snapshot the quota route serves. `None` for another
    /// owner, or when no snapshot arrives within a quarter second, like the
    /// Legacy relay's lookup; the footer then reads "no data".
    pub(crate) async fn footer_quota(
        self: &std::sync::Arc<Self>,
        owner: &OwnerId,
    ) -> Option<(FooterQuota, FooterQuota)> {
        if *owner != self.owner {
            return None;
        }
        let snapshot = tokio::time::timeout(std::time::Duration::from_millis(250), self.snapshot())
            .await
            .ok()?
            .ok()?;
        Some(footer_quotas(&snapshot.quota))
    }
}

use crate::whatsapp::rendering::{
    ProviderQuota as FooterQuota, QuotaStatus as FooterStatus, QuotaWindow as FooterWindow,
};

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
#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum ObservationSource {
    Telemetry,
    ThreadActivity,
    #[serde(other)]
    Unknown,
}
#[derive(Clone, Default, Deserialize, Serialize)]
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
impl Provider {
    fn valid(&self) -> bool {
        [self.five_hour_remaining_pct, self.weekly_remaining_pct]
            .iter()
            .all(|v| v.is_none_or(|p| p.is_finite() && (0.0..=100.0).contains(&p)))
            && [
                &self.five_hour_resets_at,
                &self.weekly_resets_at,
                &self.observed_at,
            ]
            .iter()
            .all(|v| {
                v.as_ref().is_none_or(|s| {
                    !s.is_empty()
                        && s.len() <= 40
                        && s.bytes()
                            .all(|b| b.is_ascii_digit() || b"-:.TZ+".contains(&b))
                })
            })
    }
}
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Quotas {
    codex: Provider,
    claude: Provider,
    #[serde(default, skip_serializing)]
    generated_at: Option<String>,
    #[serde(default, skip_serializing)]
    stale_after_ms: Option<u64>,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    quota: Quotas,
    stale_after_ms: Option<u64>,
}
impl Snapshot {
    fn valid(&self) -> bool {
        self.quota.codex.valid()
            && self.quota.claude.valid()
            && self.stale_after_ms.is_none_or(|ms| ms <= 604_800_000)
            && self.quota.stale_after_ms.is_none_or(|ms| ms <= 604_800_000)
            && self
                .quota
                .generated_at
                .as_ref()
                .is_none_or(|time| time.len() <= 40 && time.parse::<jiff::Timestamp>().is_ok())
    }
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
        .filter(|s| s.owner == owner)
        .ok_or_else(unavailable)?;
    let snapshot = source.snapshot().await.map_err(|_| unavailable())?;
    // Revalidate after any wait, including session revocation on cache hits.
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
    #[test]
    fn projection_drops_raw_telemetry_and_owner_fields() {
        let value = serde_json::json!({"quota":{"codex":{"fiveHourRemainingPct":42,"weeklyRemainingPct":8,"fiveHourResetsAt":null,"weeklyResetsAt":null,"observedAt":null,"stale":true,"limited":false,"account_ref":"private","source":"raw"},"claude":{}}});
        let snapshot: Snapshot = serde_json::from_value(value).unwrap();
        assert!(snapshot.quota.codex.valid());
        let text = serde_json::to_string(&snapshot).unwrap();
        assert!(!text.contains("private") && !text.contains("source"));
    }
    #[test]
    fn projection_preserves_status_only_claude_and_owner_freshness_policy() {
        let value = serde_json::json!({"quota":{"codex":{},"claude":{"weeklyStatus":"allowed","weeklyRemainingPct":null}},"staleAfterMs":90000});
        let snapshot: Snapshot = serde_json::from_value(value).unwrap();
        assert!(snapshot.valid());
        let projected = serde_json::to_value(snapshot).unwrap();
        assert_eq!(projected["quota"]["claude"]["weeklyStatus"], "allowed");
        assert!(projected["quota"]["claude"]["fiveHourStatus"].is_null());
        assert_eq!(projected["staleAfterMs"], 90000);
        for status in ["connected", "https://example.invalid/private", "ALLOWED"] {
            assert!(
                serde_json::from_value::<Provider>(serde_json::json!({"weeklyStatus":status}))
                    .is_err()
            );
        }
    }
    #[test]
    fn producer_freshness_policy_is_bounded() {
        for (age, valid) in [(0, true), (604_800_000, true), (604_800_001, false)] {
            let snapshot: Snapshot = serde_json::from_value(
                serde_json::json!({"quota":{"codex":{},"claude":{}},"staleAfterMs":age}),
            )
            .unwrap();
            assert_eq!(snapshot.valid(), valid);
        }
    }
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
        assert!(snapshot.valid());
        let (codex, claude) = footer_quotas(&snapshot.quota);
        let now = fixture["now"]
            .as_str()
            .unwrap()
            .parse::<jiff::Timestamp>()
            .unwrap();
        let footer = crate::whatsapp::rendering::DebugFooter {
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
    #[test]
    fn projection_rejects_invalid_numeric_and_text_fields() {
        let mut value = Provider {
            weekly_remaining_pct: Some(101.0),
            ..Provider::default()
        };
        assert!(!value.valid());
        value.weekly_remaining_pct = Some(0.0);
        assert!(value.valid());
        value.observed_at = Some("https://example.invalid/secret".into());
        assert!(!value.valid());
    }
}
