//! The approval that a post asks for, opened in the post's transaction.
//!
//! The host broker asks the owner before it runs an action. The post is the
//! request's source, so an answer binds like any other approval, and the
//! broker reads the recorded answer instead of the owner's words. No other
//! request can have this post as its source. Until the broker uses a yes, a
//! later recorded no or `request.cancel` withdraws it.
use super::rows::load_request;
use super::*;
use crate::conversation_posts::PostReceipt;
use orkestr_v2_contracts::PostApproval;

const KEY_PREFIX: &str = "post-approval:";

pub(super) fn reserved_key(key: &str) -> bool {
    key.starts_with(KEY_PREFIX)
}

/// A post that asks for an approval is the source of that request only.
pub(super) async fn check_source(
    c: &mut Conn,
    owner: &str,
    request: &LedgerRequest,
    source: &RequestSourceRef,
) -> Result<()> {
    if source.kind != RequestSourceKind::Post {
        return Ok(());
    }
    let taken: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM ledger_requests WHERE owner_id=? AND conversation_id=? AND request_key=? AND id<>?)",
    )
    .bind(owner)
    .bind(request.conversation_id.to_string())
    .bind(format!("{KEY_PREFIX}{}", source.id))
    .bind(request.id.to_string())
    .fetch_one(c)
    .await
    .map_err(unavailable)?;
    if taken {
        return Err(ResourceError::Conflict("ledger_question_source_reserved"));
    }
    Ok(())
}

pub(crate) async fn apply(
    c: &mut Conn,
    owner: &OwnerId,
    receipt: &PostReceipt,
    approval: Option<&PostApproval>,
) -> Result<()> {
    let post = &receipt.post;
    let owner = owner.to_string();
    let conversation = post.conversation_id.to_string();
    let key = format!("{KEY_PREFIX}{}", post.id);
    if !receipt.created {
        // A replay must ask for the same approval, or for none like before.
        let prior: Option<String> = sqlx::query_scalar(
            "SELECT id FROM ledger_requests WHERE owner_id=? AND conversation_id=? AND request_key=?",
        )
        .bind(&owner)
        .bind(&conversation)
        .bind(&key)
        .fetch_optional(&mut *c)
        .await
        .map_err(unavailable)?;
        let prior = match prior {
            Some(id) => {
                Some(load_request(c, &owner, Uuid::parse_str(&id).map_err(unavailable)?).await?)
            }
            None => None,
        };
        let same = match (&prior, approval) {
            (None, None) => true,
            (Some(request), Some(approval)) => {
                request.question == approval.question
                    && request.after_answer == approval.after_answer
                    && request
                        .action
                        .as_ref()
                        .is_some_and(|action| action.digest == approval.action_digest)
            }
            _ => false,
        };
        return if same {
            Ok(())
        } else {
            Err(ResourceError::Conflict("conversation_post_conflict"))
        };
    }
    let Some(approval) = approval else {
        return Ok(());
    };
    if !enrolled(c, &owner, &conversation).await? {
        return Err(ResourceError::Conflict("ledger_not_enrolled"));
    }
    let request = super::system_limits::insert_system_request(
        c,
        &owner,
        &conversation,
        None,
        &super::system_limits::SystemRequest {
            action: Some(&ApprovalAction {
                digest: approval.action_digest.clone(),
                summary: approval.question.clone(),
            }),
            request_key: &key,
            question: &approval.question,
            context: "Nothing runs before the owner's answer.",
            after_answer: &approval.after_answer,
            blocking: false,
        },
        None,
        Some(&key),
        post.created_ms,
    )
    .await?;
    let source = RequestSource {
        reference: RequestSourceRef {
            kind: RequestSourceKind::Post,
            id: post.id,
        },
        request_revision: request.revision,
        text_sha256: crate::digest(&post.text),
    };
    super::request_source::insert(c, &owner, &request, &source, post.created_ms).await
}
