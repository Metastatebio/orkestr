"""Verify adapter exports against imported messages and confirmed relay receipts."""
from datetime import datetime
import hashlib
import json


def timestamp(value):
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        return value
    try:
        parsed = datetime.fromisoformat(value.replace('Z', '+00:00'))
        return parsed.timestamp() if parsed.tzinfo else None
    except (AttributeError, ValueError, OverflowError):
        return None


def sha(value):
    return hashlib.sha256(value.encode()).hexdigest()


def group_source_ok(final, head):
    """A real input's final names itself as `sourceInputId`; only a grouped Deep
    head's one final (V2 #377) quotes the group's LAST folded input instead."""
    source = final['message'].get('sourceInputId')
    if not source or source == head['remote_id']:
        return True
    group = head.get('deep_group') or {}
    return bool(final['message'].get('quoteSource') is True and group.get('inputs')
                and source == group.get('last') and source in group['inputs'])


def burst_head(data, by_remote):
    """The head that settles a folded input, or None when the fold is unproven.

    Legacy intake bursts list the member in the head's `burst`. A grouped Deep
    turn (V2 #377, deep_group.py) folds it via `deep_group_of.head` and lists it
    in the head's `deep_group.inputs`; it settles with the head's one final."""
    head = by_remote.get(data['absorbed_into'])
    if head is None or head.get('remote_id') != data['absorbed_into']:
        return None
    if data['remote_id'] in head.get('burst', []):
        return head
    group = head.get('deep_group') or {}
    if ((data.get('deep_group_of') or {}).get('head') == head['remote_id']
            and data['remote_id'] in (group.get('inputs') or ()) and not head.get('absorbed_into')):
        return head
    return None


def visible_receipt(final, imports, head, binding, relay, routes, progress=False):
    """Prove the adapter export's exact parent, V1 import and confirmed relay chunks."""
    if not progress and not group_source_ok(final, head):
        return dict(verified=False, reason='final_source_input_mismatch')
    matches = imports.get(final['export_id'], [])
    if len(matches) != 1:
        return dict(verified=False, reason='missing_or_duplicate_v1_import', imports=len(matches))
    local = matches[0]
    phases = ('commentary', 'progress', 'progress_update') if progress else ('final_answer', 'final')
    if (local.get('role') != 'assistant' or local.get('phase') not in phases
            or local.get('parentMessageId') != head['public_id']
            or local.get('remoteThreadId') != binding['remote_thread_id']):
        return dict(verified=False, reason='final_scope_mismatch')
    if final['message'].get('noReply'):
        ack = final.get('ack') or {}
        silent = (final.get('outcome') == 'no_reply' and ack.get('outcome') == 'no_reply'
                  and ack.get('parentPublicMessageId') == head['public_id']
                  and ack.get('localMessageId') == local['id'] and not ack.get('connectorMessageIds'))
        return dict(verified=False, silent_verified=silent, reason='no_reply', imports=1)
    if final['message'].get('refusal') or (head.get('refused') and not progress):
        return dict(verified=False, reason='failure_notice_is_not_an_answer')
    routed = routes.get((binding['public_thread_id'], head['public_id']), [])
    if len(routed) != 1:
        return dict(verified=False, reason='missing_or_duplicate_relay_parent')
    relay_input = routed[0]
    payload = sha(relay_input + ':' + local['id'])
    row = relay.execute('SELECT json_array_length(chunks) FROM reply_payloads WHERE id=?', (payload,)).fetchone()
    chunks = row[0] if row else 0
    if not isinstance(chunks, int) or not 1 <= chunks <= 64:
        return dict(verified=False, reason='missing_relay_chunk_inventory')
    request_ids, providers = [], []
    for index in range(chunks):
        request = 'reply:' + sha(relay_input + ':' + local['id'] + ':' + str(index))
        request_ids.append(request)
        row = relay.execute("SELECT p.provider_ids FROM reply_receipts p JOIN replies r ON r.id=p.id "
                            "WHERE p.id=? AND r.state='sent'", (request,)).fetchone()
        ids = json.loads(row[0]) if row else []
        if not ids or not all(isinstance(value, str) and value for value in ids):
            return dict(verified=False, reason='missing_confirmed_provider_receipt')
        providers.extend(ids)
    outbox = 'scoped-relay:' + sha('\n'.join(request_ids))[:40]
    if (local.get('deliveryState') != 'delivered' or local.get('mirrorOutboxJobId') != outbox
            or local.get('whatsappMessageIds') != providers):
        return dict(verified=False, reason='v1_relay_receipt_mismatch')
    ack = final.get('ack')
    if ack and (ack.get('outcome') != 'delivered' or ack.get('parentPublicMessageId') != head['public_id']
                or ack.get('localMessageId') != local['id'] or ack.get('outboxJobId') != outbox
                or ack.get('connectorMessageIds') != providers):
        return dict(verified=False, reason='adapter_ack_receipt_mismatch')
    delivered = timestamp(local.get('deliveredAt'))
    if delivered is None:
        return dict(verified=False, reason='missing_receipt_timestamp')
    return dict(verified=True, delivered_at=delivered, provider_receipts=len(providers), imports=1,
                export=final['export_id'], local_message=local['id'], adapter_ack_pending=not bool(ack))


def post_receipt(final, imports, pseudo, binding, parents, proofs, timestamp, purpose='coordinator'):
    matches = imports.get(final['export_id'], [])
    if len(matches) != 1:
        return None
    local = matches[0]
    parent = parents.get(pseudo['public_id'], {})
    if (parent.get('source') != 'orkestr-v2-timer' or parent.get('role') != 'user'
            or parent.get('remoteMessageId') != pseudo['remote_id']
            or parent.get('remoteThreadId') != binding['remote_thread_id']
            or (purpose == 'coordinator' and parent.get('postAuthor') != 'coordinator')
            or (purpose == 'fast' and parent.get('timerId') != 'fast')
            or (purpose == 'question' and parent.get('postAuthor') != 'assistant_question')
            or local.get('role') != 'assistant' or local.get('phase') not in ('final', 'final_answer')
            or local.get('parentMessageId') != pseudo['public_id']
            or local.get('remoteThreadId') != binding['remote_thread_id']
            or final['message'].get('noReply') or final['message'].get('refusal')):
        return None
    base = 'timer:' + sha(json.dumps([binding['public_thread_id'], pseudo['public_id']], separators=(',', ':')))
    rows = proofs.execute('SELECT id,thread_id,chat_id,parent_id,answer_id,state FROM timer_notification_proofs '
                          'WHERE id LIKE ? ORDER BY CAST(substr(id,?) AS INTEGER)', (base + ':%', len(base) + 2)).fetchall()
    if not 1 <= len(rows) <= 64:
        return None
    requests, providers = [], []
    for index, row in enumerate(rows):
        if (row['id'] != base + ':' + str(index) or row['state'] != 'sent'
                or row['thread_id'] != binding['public_thread_id'] or row['chat_id'] != binding['chat_id']
                or row['parent_id'] != pseudo['public_id'] or row['answer_id'] != local['id']):
            return None
        receipt = proofs.execute('SELECT provider_ids FROM timer_notification_receipts WHERE id=?', (row['id'],)).fetchone()
        ids = json.loads(receipt['provider_ids']) if receipt else []
        if not ids or not all(isinstance(value, str) and value for value in ids):
            return None
        requests.append(row['id'])
        providers.extend(value for value in ids if value not in providers)
    outbox = 'scoped-relay:' + sha('\n'.join(requests))[:40]
    if (local.get('deliveryState') != 'delivered' or local.get('mirrorOutboxJobId') != outbox
            or local.get('whatsappMessageIds') != providers):
        return None
    ack = final.get('ack')
    if ack and (ack.get('outcome') != 'delivered' or ack.get('parentPublicMessageId') != pseudo['public_id']
                or ack.get('localMessageId') != local['id'] or ack.get('outboxJobId') != outbox
                or ack.get('connectorMessageIds') != providers):
        return None
    delivered = timestamp(local.get('deliveredAt'))
    if delivered is None:
        return None
    result=dict(verified=True, delivered_at=delivered, provider_receipts=len(providers), imports=1,
                export=final['export_id'], local_message=local['id'], adapter_ack_pending=not bool(ack))
    if purpose=='coordinator':
        result.update(coordinator_post=pseudo['post']['id'],core_sequence_parent=True)
    elif purpose=='fast':
        result.update(notification_purpose=purpose,originating_input=pseudo['first_response_for']['input_id'])
    elif purpose=='question':
        result.update(notification_purpose=purpose,native_question_payload=pseudo['post']['id'])
    return result
