/// Identity observed on the reply's own run.
#[derive(Default)]
pub struct ObservedAgent<'a> {
    pub provider: Option<&'a str>,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub coordinator: bool,
    /// The identity is a Deep run's own (not Fast, a post or a digest).
    pub deep_run: bool,
    pub observed_on_post: bool,
    /// Label from the coordinator post that produced this output.
    pub post_label: Option<&'a str>,
}

#[derive(Clone, Copy)]
pub enum Delivery {
    Final,
    Update,
}

impl Delivery {
    fn label(self) -> &'static str {
        match self {
            Self::Final => "final",
            Self::Update => "update",
        }
    }
}

impl ObservedAgent<'_> {
    fn post_activity(&self) -> Option<(&'static str, Delivery)> {
        if !self.coordinator || !self.observed_on_post {
            return None;
        }
        match self.post_label? {
            "Coordinator · Working" => Some(("🔵 Working", Delivery::Update)),
            "Coordinator · Starting" => Some(("Starting", Delivery::Update)),
            "Coordinator · Interrupted" => Some(("🔴 Interrupted", Delivery::Update)),
            "Coordinator · Answer part" => Some(("Answer part", Delivery::Update)),
            "Coordinator · Finished" => Some(("Reply", Delivery::Final)),
            _ => None,
        }
    }

    fn line(&self, delivery: Delivery, configured: &ConfiguredAgent) -> String {
        let (activity, delivery) = match self.post_activity() {
            Some((label, delivery)) => (format!(" · {label}"), delivery),
            None => (String::new(), delivery),
        };
        let role = if self.coordinator {
            "Coordinator"
        } else {
            "Agent"
        };
        let provider = self.provider.filter(|value| observed(value));
        let model = self.model.filter(|value| observed(value));
        if (self.coordinator && !self.observed_on_post) || (provider.is_none() && model.is_none()) {
            return format!("🤖 {role}{activity} · msg:*{}*", delivery.label());
        }
        // Codex often confirms a run's model only with its answer, so an update,
        // which only a running Deep run sends, falls back to what the chat is
        // configured with. A final never does: the chat may have changed since.
        let fallback = (matches!(delivery, Delivery::Update)
            && model.is_none()
            && self.deep_run
            && provider == configured.provider.as_deref())
        .then_some(configured);
        let model = model.or_else(|| {
            fallback
                .and_then(|configured| configured.model.as_deref())
                .filter(|value| observed(value))
        });
        let configured_effort = fallback.and_then(|configured| configured.effort.as_deref());
        let effort = self.effort.or(configured_effort).filter(|effort| {
            matches!(
                *effort,
                "low" | "medium" | "high" | "xhigh" | "max" | "ultra"
            )
        });
        let model = model.map(|model| match effort {
            Some(effort) => format!("{model}/{effort}"),
            None => model.to_owned(),
        });
        let agent = [provider.map(str::to_owned), model]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        format!("🤖 {agent} · {role}{activity} · msg:*{}*", delivery.label())
    }
}

fn observed(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
        && !["unknown", "unreported", "pending"]
            .iter()
            .any(|entry| entry.eq_ignore_ascii_case(value))
}

/// The chat's selected provider, model and effort, as its next Deep turn
/// requests them. Shown only on updates of a run that named no model yet.
#[derive(Clone, Default)]
pub struct ConfiguredAgent {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Clone, Default)]
pub struct DebugFooter {
    pub configured: ConfiguredAgent,
    pub codex: ProviderQuota,
    pub claude: ProviderQuota,
    pub now_ms: u64,
    pub queue_depth: u64,
    pub load_pct: u32,
    pub process_cpu_pct: u32,
}

impl DebugFooter {
    pub(super) fn render(&self, agent: Option<(ObservedAgent<'_>, Delivery)>) -> String {
        let codex = self.codex.line("codex", self.now_ms);
        let claude = self.claude.line("claude", self.now_ms);
        let (queued, load, cpu) = (self.queue_depth, self.load_pct, self.process_cpu_pct);
        let queue = format!("q:{queued} · load:{load}% · api:{cpu}% · help:/help");
        let body = format!("{codex}\n{claude}\n{queue}");
        match agent {
            Some((agent, delivery)) => {
                format!("{}\n{body}", agent.line(delivery, &self.configured))
            }
            None => body,
        }
    }
}

#[derive(Clone, Default)]
pub struct ProviderQuota {
    pub five_hour: QuotaWindow,
    pub weekly: QuotaWindow,
    pub limited: bool,
    pub stale: bool,
}

impl ProviderQuota {
    fn line(&self, provider: &str, now: u64) -> String {
        let mut line = provider.to_owned();
        let (mut shown_window, mut shown_limit) = (false, false);
        for (label, window) in [("5h", &self.five_hour), ("wk", &self.weekly)] {
            if let Some((value, limited)) = window.label(self.limited) {
                shown_window = true;
                shown_limit |= limited;
                line.push_str(&format!(" {label}: {value}"));
                if let Some(reset) = window.resets_at_ms {
                    let countdown = countdown(reset, now);
                    let prefix = if limited { "resets " } else { "" };
                    line.push_str(&format!(" ({prefix}{countdown})"));
                }
            }
        }
        if !shown_window {
            line.push_str(": no data");
        }
        if self.limited && !shown_limit {
            line.push_str(" (limited)");
        }
        if self.stale {
            line.push_str(" (stale)");
        }
        line
    }
}

#[derive(Clone, Default)]
pub struct QuotaWindow {
    pub remaining_pct: Option<f64>,
    pub status: Option<QuotaStatus>,
    pub resets_at_ms: Option<u64>,
}

#[derive(Clone, Copy)]
pub enum QuotaStatus {
    Allowed,
    AllowedWarning,
    Rejected,
}

impl QuotaWindow {
    fn label(&self, limited: bool) -> Option<(String, bool)> {
        if let Some(pct) = self.remaining_pct.filter(|pct| pct.is_finite()) {
            return Some((format!("{pct}%"), false));
        }
        match self.status {
            Some(QuotaStatus::Allowed) => Some(("ok".into(), false)),
            Some(QuotaStatus::AllowedWarning) => Some(("low".into(), false)),
            Some(QuotaStatus::Rejected) => Some(("limited".into(), true)),
            None if limited && self.resets_at_ms.is_some() => Some(("limited".into(), true)),
            None => None,
        }
    }
}

fn countdown(reset: u64, now: u64) -> String {
    let minutes = reset.saturating_sub(now).saturating_add(30_000) / 60_000;
    let days = minutes / 1440;
    let hours = minutes % 1440 / 60;
    let minutes = minutes % 60;
    if days > 0 {
        format!("{days}d{hours}h")
    } else if hours > 0 {
        format!("{hours}h{minutes:02}")
    } else {
        format!("{minutes}m")
    }
}
