use super::{all_observation, Call};
use crate::mcp_oauth::now_ms;
use orkestr_v2_store_sqlite::mcp_oauth::Principal;
use serde_json::{json, Value};

const NOTES: [&str;4]=[
    "Subscription allowance only: percentages of each usage window's allowance as the provider reports them. Providers report no token, message or credit counts for these windows.",
    "Readings are passive: recorded from the provider's own rate-limit events during ordinary runs. Orkestr never queries the provider for this report, and nothing is derived from active or queued runs.",
    "A value is as of its observedAt; usage may have grown since. Stale, reset (expired), unreported and unavailable windows carry no current percentage.",
    "API-credit or billing balances are not collected and are not the same as these subscription windows.",
];

pub(super) fn iso(ms: i64) -> Option<String> {
    (ms > 0)
        .then(|| jiff::Timestamp::from_millisecond(ms).ok())
        .flatten()
        .map(|time| format!("{time:.3}"))
}
fn time(value: &Value) -> i64 {
    value
        .as_str()
        .and_then(|v| v.parse::<jiff::Timestamp>().ok())
        .map(|v| v.as_millisecond())
        .unwrap_or_default()
}
fn seconds(ms: i64) -> i64 {
    (ms.max(0) + 500) / 1000
}

fn window(
    entry: &Value,
    prefix: &str,
    key: &str,
    duration: u32,
    stale: i64,
    now: i64,
    available: bool,
) -> Value {
    let remaining = entry[format!("{prefix}RemainingPct")]
        .as_f64()
        .filter(|n| (0.0..=100.0).contains(n))
        .map(|n| n.round() as i64);
    let status = entry[format!("{prefix}Status")].as_str();
    let reset = time(&entry[format!("{prefix}ResetsAt")]);
    let observed = time(&entry["observedAt"]);
    let known = (observed > 0 && observed <= now + 60_000).then(|| seconds(now - observed));
    let state = if !available {
        "unavailable"
    } else if remaining.is_none() && status.is_none() && reset == 0 {
        "not_reported"
    } else if reset > 0 && reset <= now {
        "expired"
    } else if known.is_some()
        && now - observed <= stale
        && entry["source"] == "telemetry"
        && entry["stale"] != true
    {
        "current"
    } else {
        "stale"
    };
    let measured_state = matches!(state, "expired" | "current" | "stale");
    let source = measured_state.then(|| observation_kind(entry)).flatten();
    let reset_local = iso(reset).and_then(|value| {
        value
            .strip_suffix(".000Z")
            .map(|prefix| format!("{prefix}+00:00"))
            .or_else(|| {
                value
                    .split_once('.')
                    .map(|(prefix, _)| format!("{prefix}+00:00"))
            })
    });
    let mut result = json!({"window":key,"durationMinutes":duration,"state":state,"usedPercent":null,"remainingPercent":null,
        "unit":"percent_of_window_allowance","providerStatus":null,"resetsAt":null,"resetsAtLocal":null,"resetsInSeconds":null,
        "observedAt":measured_state.then(||iso(observed)).flatten(),"ageSeconds":measured_state.then_some(known).flatten(),"source":source,"lastObserved":null});
    let measured = json!({
        "usedPercent":(state!="expired").then(||remaining.map(|value|100-value)).flatten(),
        "remainingPercent":(state!="expired").then_some(remaining).flatten(),
        "providerStatus":(state!="expired").then_some(status).flatten(),"observedAt":iso(observed),
        "resetsAt":iso(reset),"resetsAtLocal":reset_local,
        "resetsInSeconds":(state!="expired" && reset>0).then(||seconds(reset-now))
    });
    if state == "current" {
        if let (Some(result), Some(values)) = (result.as_object_mut(), measured.as_object()) {
            result.extend(values.clone());
        }
    } else if matches!(state, "stale" | "expired") {
        result["lastObserved"] = measured;
    }
    result
}

fn observation_kind(entry: &Value) -> Option<&'static str> {
    match entry["source"].as_str() {
        Some("telemetry") => Some("thread_telemetry"),
        Some("thread-activity") => Some("thread_activity_estimate"),
        _ => None,
    }
}

fn provider(entry: &Value, key: &str, stale: i64, now: i64, available: bool) -> Value {
    let specs = [
        ("fiveHour", "five_hour", 300, "5-hour"),
        ("weekly", "weekly", 10080, "weekly"),
    ];
    let windows = specs.map(|(prefix, key, duration, _)| {
        window(entry, prefix, key, duration, stale, now, available)
    });
    let mut warnings = Vec::new();
    let mut blockers = Vec::new();
    for (value, (_, key, _, label)) in windows.iter().zip(specs) {
        let state = value["state"].as_str().unwrap_or_default();
        let status = &value["providerStatus"];
        if state == "current" && (*status == "rejected" || value["remainingPercent"] == 0) {
            blockers.push(json!({"code":"rate_limited","window":key,
                "message":format!("The {label} window allows no further use until it resets."),
                "until":value["resetsAt"],"evidence":if *status=="rejected" {"provider_status_rejected"} else {"no_remaining_allowance"}}));
        } else if state == "current" && *status == "allowed_warning" {
            warnings.push(json!({"code":"near_limit","window":key,"message":format!("The provider reports the {label} window as near its limit.")}));
        } else if state == "stale" {
            let (code, message) = if value["ageSeconds"].is_null() {
                ("observation_age_unknown",format!("The {label} reading has no known observation time; its values are not current."))
            } else if now - time(&value["observedAt"]) > stale {
                ("stale_observation",format!("The newest {label} reading is older than the freshness limit; its values are not current."))
            } else {
                ("observation_time_estimated",format!("The {label} reading's time is only estimated, not stamped by telemetry; its values are not shown as current."))
            };
            warnings.push(json!({"code":code,"window":key,"message":message}));
            if value["lastObserved"]["providerStatus"] == "rejected" {
                warnings.push(json!({"code":"last_seen_rate_limited","window":key,"message":format!("The {label} window was rate-limited when last read; that reading is not current."),"observedAt":value["lastObserved"]["observedAt"]}));
            }
        } else if state == "expired" {
            warnings.push(json!({"code":"window_expired","window":key,"message":format!("The last {label} reading belongs to a window that has since reset; current usage is unknown.")}));
        }
    }
    let source = observation_kind(entry);
    let state = if available {
        ["current", "stale", "expired"]
            .into_iter()
            .find(|state| windows.iter().any(|w| w["state"] == *state))
            .unwrap_or("unknown")
    } else {
        "unavailable"
    };
    if !available {
        warnings.push(json!({"code":"quota_unavailable","window":null,"message":"The quota snapshot could not be read; nothing is known about this provider's quota right now."}));
    } else {
        if entry["limited"] == true
            && blockers.is_empty()
            && entry["fiveHourStatus"] != "rejected"
            && entry["weeklyStatus"] != "rejected"
        {
            warnings.push(json!({"code":"account_marked_rate_limited","window":null,"message":"An Orkestr account record marks this provider rate-limited, but no window reading confirms it; when that mark was set is not recorded."}));
        }
        if state == "unknown" {
            warnings.push(json!({"code":"no_observation","window":null,"message":"No quota reading has been observed for this provider's account."}));
        }
    }
    json!({"provider":key,"name":if key=="codex" {"OpenAI / Codex"} else {"Claude"},"allowanceType":"subscription",
        "state":state,"source":source,"newestObservedAt":iso(windows.iter().map(|value|time(&value["observedAt"])).max().unwrap_or_default()),
        "windows":windows,"modelSpecificWindows":{"state":"not_collected","reason":"Only account-wide windows are recorded; model-specific limits are not collected.","windows":[]},
        "apiCredits":{"state":"not_collected","reason":"Orkestr reads no API-credit or billing balance; the windows are subscription allowance, not API credits.","balance":null,"unit":null},
        "warnings":warnings,"blockers":blockers})
}

pub(super) async fn read(cx: &Call, p: &Principal, filter: &str) -> Result<Value, &'static str> {
    if !all_observation(p) {
        return Err("bridge_quota_not_granted");
    }
    let mut reason = "quota_snapshot_unavailable";
    let snapshot = if let Some(source) = &cx.state.provider_quota {
        match tokio::time::timeout(
            std::time::Duration::from_secs(3),
            source.mcp_snapshot(&p.grant.owner_id),
        )
        .await
        {
            Ok(view) => view,
            Err(_) => {
                reason = "quota_snapshot_timeout";
                None
            }
        }
    } else {
        None
    };
    if !all_observation(&cx.current().await.ok_or("bridge_grant_revoked")?) {
        return Err("bridge_quota_not_granted");
    }
    let now = now_ms();
    let available = snapshot.is_some();
    let snapshot = snapshot.unwrap_or_default();
    let stale = snapshot["staleAfterMs"].as_i64().unwrap_or(6 * 3600 * 1000);
    let providers: Vec<_> = ["codex", "claude"]
        .into_iter()
        .filter(|key| filter.is_empty() || filter == *key)
        .map(|key| provider(&snapshot["quota"][key], key, stale, now, available))
        .collect();
    Ok(
        json!({"format":"orkestr-provider-quotas-v1","generatedAt":iso(now),"timezone":{"name":"UTC","source":"default"},
        "staleAfterSeconds":seconds(stale),"source":{"kind":"passive_telemetry","providerContacted":false,"sharedWith":["whatsapp_footer","web_quota_display","GET /api/quota/providers"]},
        "notes":NOTES,"available":available,"reason":(!available).then_some(reason),"snapshotGeneratedAt":iso(time(&snapshot["generatedAt"])),"providers":providers}),
    )
}
