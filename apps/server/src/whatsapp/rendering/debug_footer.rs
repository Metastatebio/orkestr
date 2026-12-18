/// Identity observed on the reply's own run.
#[derive(Default)]
pub struct ObservedAgent<'a> {
    pub provider: Option<&'a str>,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub coordinator: bool,
    pub observed_on_post: bool,
    /// Label from the coordinator post that produced this output.
    pub post_label: Option<&'a str>,
}

#[derive(Clone, Copy)]
pub(super) enum Delivery {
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

    fn line(&self, delivery: Delivery) -> String {
        let (activity, delivery) = match self.post_activity() {
            Some((label, delivery)) => (format!(" · {label}"), delivery),
            None => (String::new(), delivery),
        };
        let delivery = delivery.label();
        let role = if self.coordinator {
            "Coordinator"
        } else {
            "Agent"
        };
        let provider = self.provider.filter(|value| observed(value));
        let model = self.model.filter(|value| observed(value));
        if (self.coordinator && !self.observed_on_post) || (provider.is_none() && model.is_none()) {
            return format!("🤖 {role}{activity} · msg:*{delivery}*");
        }
        let provider = provider
            .map(|value| format!("{value} "))
            .unwrap_or_default();
        let model = model.unwrap_or("?");
        let effort = self.effort.filter(|effort| {
            matches!(
                *effort,
                "low" | "medium" | "high" | "xhigh" | "max" | "ultra"
            )
        });
        let effort = effort.map(|value| format!("/{value}")).unwrap_or_default();
        format!("🤖 {provider}{model}{effort} · {role}{activity} · msg:*{delivery}*")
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

#[derive(Default)]
pub struct DebugFooter {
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
            Some((agent, delivery)) => format!("{}\n{body}", agent.line(delivery)),
            None => body,
        }
    }
}

#[derive(Default)]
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

#[derive(Default)]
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

/// Strip trailing debug blocks before appending the current footer.
/// A quota-only block requires the queue line's help suffix.
pub(super) fn strip(text: &str) -> &str {
    let mut body = text.trim();
    for _ in 0..8 {
        let mut tail = body.rsplit('\n').scan(body.len(), |end, line| {
            let start = *end - line.len();
            *end = start.saturating_sub(1);
            Some((start, line))
        });
        let Some(last) = tail.next() else { break };
        let queue = starts_queue(last.1);
        let mut first = last;
        let mut above = if queue { tail.next() } else { Some(last) };
        let mut quota_lines = 0;
        while quota_lines < 2 && above.is_some_and(|(_, line)| starts_provider(line)) {
            first = above.unwrap_or(first);
            above = tail.next();
            quota_lines += 1;
        }
        if let Some(header) = above.filter(|(_, line)| starts_header(line)) {
            first = header;
        } else if !queue || !last.1.to_ascii_lowercase().ends_with("help:/help") {
            break;
        }
        let offset = first.0;
        if offset == 0 {
            break;
        }
        body = body[..offset].trim_end();
    }
    body
}

fn starts_provider(line: &str) -> bool {
    let word = line
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
        .next();
    word.is_some_and(|word| {
        word.eq_ignore_ascii_case("codex") || word.eq_ignore_ascii_case("claude")
    })
}

fn starts_queue(line: &str) -> bool {
    let line = line.to_ascii_lowercase();
    line.starts_with("q:") || line.starts_with("queue:")
}

fn starts_header(line: &str) -> bool {
    let line = line.to_ascii_lowercase();
    ["dbg:", "🤖 ", "⚡ quick:", "🧠 deep:", "🧠 coordinator:"]
        .iter()
        .any(|prefix| line.starts_with(prefix))
}
