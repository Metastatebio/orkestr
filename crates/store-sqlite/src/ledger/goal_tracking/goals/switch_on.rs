//! The agent switches the goals of its chat on because the owner asked for it.
use super::*;
use crate::ledger::source::{binding_input, owner_message, received_ms, NOT_OWNER};

/// Only on, and only with a WhatsApp message that Core itself took from the owner. It may be of
/// another chat, since he can ask for several chats at once. Core proves who wrote it and when,
/// not that it asks for goals: after a switch-off any later message of his passes, so its id is
/// recorded.
pub(in crate::ledger) async fn switch_on(
    c: &mut Conn,
    ctx: &Ctx<'_>,
    cmd: &GoalsOn,
) -> Result<LedgerReceipt> {
    let here = agent_conversation(ctx)?;
    ctx.enter(c, &here).await?;
    let message = cmd.source_message_id;
    let written_in: String =
        sqlx::query_scalar("SELECT conversation_id FROM messages WHERE id=? AND owner_id=?")
            .bind(message.to_string())
            .bind(&ctx.owner)
            .fetch_optional(&mut *c)
            .await
            .map_err(unavailable)?
            .ok_or(NOT_OWNER)?;
    // His current words: `None` when he edited or deleted them since.
    let found = owner_message(c, &ctx.owner, &written_in, message).await?;
    binding_input(c, &ctx.owner, &written_in, message, found)
        .await?
        .ok_or(NOT_OWNER)?;
    let asked_ms = received_ms(c, &ctx.owner, &written_in, message)
        .await?
        .ok_or(NOT_OWNER)?;
    let off_ms: Option<i64> = sqlx::query_scalar(
        "SELECT max(occurred_ms) FROM ledger_goal_events
         WHERE owner_id=? AND conversation_id=? AND event='goals.disabled'",
    )
    .bind(&ctx.owner)
    .bind(&here)
    .fetch_one(&mut *c)
    .await
    .map_err(unavailable)?;
    if off_ms.is_some_and(|off| off >= asked_ms) {
        return Err(ResourceError::Conflict("ledger_goals_off_by_owner"));
    }
    let mut receipt = ctx.receipt("goals.on");
    receipt.applied = read::write_setting(c, ctx, &here, true, Some(message)).await?;
    if !receipt.applied {
        receipt.note = Some("unchanged".into());
    }
    Ok(receipt)
}
