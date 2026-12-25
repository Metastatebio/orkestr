//! Compose outbound WhatsApp text from authorized Core snapshots.

mod debug_footer;
mod ledger_footer;
mod work_notice;

pub use debug_footer::{
    ConfiguredAgent, DebugFooter, ObservedAgent, ProviderQuota, QuotaStatus, QuotaWindow,
};
pub use work_notice::{WorkNotice, WorkNoticeSettings};

use crate::whatsapp::egress::relay::{strip_debug_footer, trim_js};
pub use debug_footer::Delivery as FooterDelivery;
use debug_footer::Delivery;
use orkestr_v2_contracts::{
    is_no_reply,
    ledger::whatsapp_goals::WhatsappGoalsFooter,
    whatsapp_transport::{
        rendering::{Audience, RenderOutcome, RenderReceipt, SilentReason},
        ChatKind, Scope,
    },
    ConversationSettings, RenderedReply, SuppressedReason,
};
use orkestr_v2_store_sqlite::ledger::WhatsappLedgerFooter;

/// The caller resolves the verified chat binding and authenticated conversation
/// before rendering. Ledger data belongs to that same conversation.
pub struct Destination {
    pub scope: Scope,
    pub audience: Audience,
    /// Membership verification for this chat binding.
    pub owner_only_verified: bool,
    pub debug_footer_enabled: bool,
    pub tenant_isolated: bool,
}

pub enum Message<'a> {
    Final {
        text: &'a str,
        agent: ObservedAgent<'a>,
        binding_goal_footer: bool,
        ledger: Option<&'a WhatsappLedgerFooter>,
        goals: Option<&'a WhatsappGoalsFooter>,
    },
    Work {
        notice: WorkNotice<'a>,
        visibility: WorkNoticeSettings,
    },
    System(&'a str),
    Operator(&'a str),
}

/// Render once before enqueue. The dispatcher can persist this decision with
/// its source identity and reuse the exact deliverable text on retry.
pub fn render(
    destination: Destination,
    settings: &ConversationSettings,
    message: Message<'_>,
    debug: &DebugFooter,
) -> RenderOutcome {
    let silent = |reason| RenderOutcome::Silent {
        receipt: RenderReceipt {
            settings_revision: settings.revision,
            reason,
        },
    };
    let (mut text, agent, operator, needs_you) = match message {
        Message::Final {
            text,
            agent,
            binding_goal_footer,
            ledger,
            goals,
        } => {
            if is_no_reply(text) {
                return silent(SilentReason::NoReply);
            }
            let text = match settings.render_reply(text) {
                RenderedReply::Deliver { text } => text,
                RenderedReply::Suppressed { reason } => {
                    return silent(match reason {
                        SuppressedReason::NoReply => SilentReason::NoReply,
                        SuppressedReason::Empty => SilentReason::Empty,
                    });
                }
            };
            let routine = settings.goal_footer.unwrap_or(binding_goal_footer);
            let shared =
                destination.audience == Audience::Participants || !destination.owner_only_verified;
            let Some(mut text) =
                ledger_footer::local_paths::rewrite(&strip_debug_footer(&text), shared)
            else {
                return silent(SilentReason::Empty);
            };
            let needs_you = ledger_footer::append(&mut text, ledger, goals, routine, shared);
            (text, Some((agent, Delivery::Final)), false, needs_you)
        }
        Message::Work { notice, visibility } => {
            if destination.scope.chat_kind != ChatKind::Group
                || destination.audience != Audience::Owner
                || !visibility.enabled()
            {
                return silent(SilentReason::WorkNoticeDisabled);
            }
            (
                notice.line(),
                Some((ObservedAgent::default(), Delivery::Update)),
                false,
                Vec::new(),
            )
        }
        Message::System(text) => (strip_debug_footer(text), None, false, Vec::new()),
        Message::Operator(text) => (text.to_owned(), None, true, Vec::new()),
    };
    // The relay's whitespace: JS `trim()` (U+FEFF counts, U+0085 does not).
    if trim_js(&text).is_empty() {
        return silent(SilentReason::Empty);
    }
    if destination.scope.chat_kind == ChatKind::Group
        && destination.debug_footer_enabled
        && !destination.tenant_isolated
    {
        if operator {
            text = strip_debug_footer(&text);
        }
        append(&mut text, &debug.render(agent));
    }
    RenderOutcome::Deliver {
        scope: destination.scope,
        audience: destination.audience,
        text,
        needs_you,
    }
}

/// The adapter's local file and folder rewrite: bare paths too in shared chats.
pub fn rewrite_local_paths(text: &str, shared: bool) -> Option<String> {
    ledger_footer::local_paths::rewrite(text, shared)
}

impl DebugFooter {
    /// The footer block for an egress output: a layer line, the quota lines
    /// and the queue/load line, or only the last two for a notice.
    pub fn block(&self, agent: Option<(ObservedAgent<'_>, FooterDelivery)>) -> String {
        self.render(agent)
    }
}

fn append(text: &mut String, footer: &str) {
    if !footer.is_empty() {
        text.push_str("\n\n");
        text.push_str(footer);
    }
}

#[cfg(test)]
mod tests;
