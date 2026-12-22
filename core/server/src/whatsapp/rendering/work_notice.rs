/// Visibility facts from the active binding. The destination audience must
/// also be the verified owner-only group.
pub struct WorkNoticeSettings {
    pub relay_enabled: bool,
    pub binding_enabled: bool,
    pub owner_only_verified: bool,
    pub progress_updates: bool,
    pub deep_heartbeat: bool,
}

impl WorkNoticeSettings {
    pub(super) fn enabled(&self) -> bool {
        self.relay_enabled
            && self.binding_enabled
            && self.owner_only_verified
            && self.progress_updates
            && self.deep_heartbeat
    }
}

/// Work transitions selected by the producer. Rendering owns their wording.
pub enum WorkNotice<'a> {
    Started {
        title: &'a str,
    },
    StillWorking {
        title: &'a str,
        verified: Option<&'a str>,
    },
    Finished {
        title: &'a str,
        result: Option<&'a str>,
    },
    NeedsYou {
        title: &'a str,
    },
    NoActiveRun {
        title: &'a str,
        next: Option<&'a str>,
    },
    Blocked {
        title: &'a str,
        actor: Option<&'a str>,
        detail: &'a str,
    },
    Waiting {
        title: &'a str,
        actor: Option<&'a str>,
        detail: &'a str,
    },
}

impl WorkNotice<'_> {
    pub(super) fn line(self) -> String {
        match self {
            Self::Started { title } => format!("🔵 Started · {title}"),
            Self::StillWorking {
                title,
                verified: Some(result),
            } => {
                format!("🔵 Still working · {title} · Verified · {result}")
            }
            Self::StillWorking {
                title,
                verified: None,
            } => {
                format!("🔵 Still working · {title} · No new verified result yet")
            }
            Self::Finished {
                title,
                result: Some(result),
            } => format!("🟢 Finished · {title} · {result}"),
            Self::Finished {
                title,
                result: None,
            } => format!("🟢 Finished · {title}"),
            Self::NeedsYou { title } => {
                format!("🟠 Needs you · {title} · Open the request in this thread")
            }
            Self::NoActiveRun { title, next } => {
                let detail = next.unwrap_or("No verified completion recorded");
                format!("🟡 No active run · {title} · {detail}")
            }
            Self::Blocked {
                title,
                actor,
                detail,
            } => status("🔴 Blocked", title, actor, detail),
            Self::Waiting {
                title,
                actor,
                detail,
            } => status("🟡 Waiting", title, actor, detail),
        }
    }
}

fn status(label: &str, title: &str, actor: Option<&str>, detail: &str) -> String {
    let actor = actor.unwrap_or("Responsibility unrecorded");
    format!("{label} · {title} · {actor} · {detail}")
}
