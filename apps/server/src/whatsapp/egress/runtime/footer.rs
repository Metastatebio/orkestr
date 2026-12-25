//! The debug footer's live lines, from what Core has.
//!
//! A footer ends with both providers' quota lines and
//! `q:<queued> · load:<host>% · api:<process cpu>% · help:/help`, the lines
//! the group relay printed. Core reads the same quota snapshot through the
//! provider quota route's source (`ORKESTR_V2_PROVIDER_QUOTA_SOURCES`), counts
//! the conversation's queued inputs, and samples the host load and its own
//! CPU use once per producer pass. Without a quota source a provider reads
//! "no data", as the relay printed it. The layer line (provider, model and
//! writer) comes from each output's own run or post identity.

use crate::whatsapp::rendering::{ConfiguredAgent, DebugFooter, ProviderQuota};
use crate::AppState;
use orkestr_v2_contracts::{ConversationSettings, OwnerId};
use orkestr_v2_store_sqlite::{codex_default_model, with_codex_default};
use std::time::Instant;

/// Host load and process CPU, sampled between producer passes.
#[derive(Default)]
pub(super) struct Telemetry {
    /// Process CPU seconds and when they were read.
    last_cpu: Option<(f64, Instant)>,
}

impl Telemetry {
    /// `(load_pct, process_cpu_pct)`: the one-minute load per CPU, and this
    /// process's CPU use since the previous sample (0 for the first), both
    /// clamped to 0..=999 like the relay's `loadDebugPercent` and
    /// `processCpuDebugPercent`.
    pub(super) fn sample(&mut self) -> (u32, u32) {
        let load = load_pct().unwrap_or(0);
        let now = Instant::now();
        let cpu = process_cpu_seconds();
        let pct = match (self.last_cpu, cpu) {
            (Some((before, at)), Some(after)) => {
                let elapsed = now.duration_since(at).as_secs_f64().max(0.001);
                percent((after - before) / elapsed * 100.0)
            }
            _ => 0,
        };
        self.last_cpu = cpu.map(|seconds| (seconds, now));
        (load, pct)
    }
}

fn percent(value: f64) -> u32 {
    if value.is_finite() {
        value.round().clamp(0.0, 999.0) as u32
    } else {
        0
    }
}

fn load_pct() -> Option<u32> {
    let text = std::fs::read_to_string("/proc/loadavg").ok()?;
    let load: f64 = text.split_whitespace().next()?.parse().ok()?;
    let cpus = std::thread::available_parallelism().map_or(1, |cpus| cpus.get());
    Some(percent(load / cpus as f64 * 100.0))
}

/// User plus system CPU seconds of this process (`/proc/self/stat`).
fn process_cpu_seconds() -> Option<f64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // The command name may contain spaces; the fields follow its last ')'.
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    // utime and stime are fields 14 and 15; the slice starts at field 3.
    let ticks: u64 = fields.get(11)?.parse::<u64>().ok()? + fields.get(12)?.parse::<u64>().ok()?;
    let per_second = rustix::param::clock_ticks_per_second().max(1);
    Some(ticks as f64 / per_second as f64)
}

/// Both providers' quota lines for `owner`, or "no data" for each.
pub(super) async fn quota(
    app: Option<&AppState>,
    owner: &OwnerId,
) -> (ProviderQuota, ProviderQuota) {
    match app.and_then(|app| app.provider_quota.clone()) {
        Some(source) => source.footer_quota(owner).await.unwrap_or_default(),
        None => Default::default(),
    }
}

/// What the chat's next Deep turn requests: its own selection, else the Codex
/// default a dispatch names.
pub(super) fn configured(settings: &ConversationSettings) -> ConfiguredAgent {
    let launch = with_codex_default(settings.launch(), &codex_default_model());
    ConfiguredAgent {
        provider: Some(launch.provider.as_str().to_owned()),
        model: launch.model,
        effort: launch.reasoning_effort,
    }
}

/// The footer for one binding pass.
pub(super) fn footer(
    configured: ConfiguredAgent,
    quota: &(ProviderQuota, ProviderQuota),
    queued: i64,
    (load_pct, process_cpu_pct): (u32, u32),
) -> DebugFooter {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64);
    DebugFooter {
        configured,
        codex: quota.0.clone(),
        claude: quota.1.clone(),
        now_ms,
        queue_depth: u64::try_from(queued).unwrap_or(0),
        load_pct,
        process_cpu_pct,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telemetry_is_bounded_and_starts_at_zero_cpu() {
        let mut telemetry = Telemetry::default();
        let (load, cpu) = telemetry.sample();
        assert!(load <= 999);
        assert_eq!(cpu, 0, "the first sample has no interval");
        let (_, cpu) = telemetry.sample();
        assert!(cpu <= 999);
        assert_eq!(percent(f64::NAN), 0);
        assert_eq!(percent(-3.0), 0);
        assert_eq!(percent(12_345.0), 999);
    }

    #[test]
    fn a_footer_without_a_quota_source_reads_no_data() {
        let footer = footer(Default::default(), &Default::default(), 2, (25, 3));
        assert_eq!(
            footer.block(None),
            "codex: no data\nclaude: no data\nq:2 · load:25% · api:3% · help:/help"
        );
    }
}
