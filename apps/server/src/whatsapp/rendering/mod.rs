//! Compose outbound WhatsApp text from authorized Core snapshots.

mod debug_footer;
mod ledger_footer;
mod work_notice;

pub use debug_footer::{DebugFooter, ObservedAgent, ProviderQuota, QuotaStatus, QuotaWindow};
pub use work_notice::{WorkNotice, WorkNoticeSettings};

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

/// The legacy settings endpoint keeps its original wire shape.
pub(crate) fn render_reply_settings(settings: &ConversationSettings, text: &str) -> RenderedReply {
    if is_no_reply(text) {
        return RenderedReply::Suppressed {
            reason: SuppressedReason::NoReply,
        };
    }
    settings.render_reply(text)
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
    let mut needs_you = Vec::new();
    let (mut text, agent, operator) = match message {
        Message::Final {
            text,
            agent,
            binding_goal_footer,
            ledger,
            goals,
        } => {
            let text = match render_reply_settings(settings, text) {
                RenderedReply::Deliver { text } => text,
                RenderedReply::Suppressed { reason } => {
                    return silent(match reason {
                        SuppressedReason::NoReply => SilentReason::NoReply,
                        SuppressedReason::Empty => SilentReason::Empty,
                    });
                }
            };
            let mut text = debug_footer::strip(&text).to_owned();
            let routine = settings.goal_footer.unwrap_or(binding_goal_footer);
            if let Some(ledger) = ledger {
                if let Some(work) = ledger.work.as_deref().filter(|_| routine) {
                    append(&mut text, work);
                }
                if !ledger.text.is_empty() {
                    append(&mut text, &ledger.text);
                    needs_you.clone_from(&ledger.items);
                }
            }
            if let Some(goals) = goals.filter(|_| routine) {
                append(&mut text, &ledger_footer::goals(goals));
            }
            (text, Some((agent, "final")), false)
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
                Some((ObservedAgent::default(), "update")),
                false,
            )
        }
        Message::System(text) => (debug_footer::strip(text).to_owned(), None, false),
        Message::Operator(text) => (text.to_owned(), None, true),
    };
    if text.trim().is_empty() {
        return silent(SilentReason::Empty);
    }
    if destination.scope.chat_kind == ChatKind::Group
        && destination.debug_footer_enabled
        && !destination.tenant_isolated
    {
        if operator {
            text = debug_footer::strip(&text).to_owned();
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

fn append(text: &mut String, footer: &str) {
    if !footer.is_empty() {
        text.push_str("\n\n");
        text.push_str(footer);
    }
}

#[cfg(test)]
mod tests;
