"""Link coordinator answers through Core sequence provenance and timer send receipts."""
import hashlib
import json
import re
import os
import stat
from pathlib import Path


def sha(value):
    return hashlib.sha256(value.encode()).hexdigest()


def coordinator_posts(core, conversation, inputs=None):
    # New private handoffs name the original public input explicitly. A late
    # answer must not move to a newer input merely because it arrived first.
    # Historical posts retain their durable Core sequence anchor.
    posts = {}
    for row in core.execute("SELECT id,after_sequence,request_key FROM conversation_posts WHERE conversation_id=? "
                            "AND author='coordinator'", (conversation,)):
        key=row['request_key'] or ''
        if key.startswith('coordinator-input:'):
            match=re.fullmatch(r'coordinator-input:([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}):answer',key)
            data=(inputs or {}).get(match.group(1)) if match else None
            message=(data.get('intake') or {}).get('message_id') if data else None
            if message and core.execute('SELECT 1 FROM reasoning_inbox WHERE conversation_id=? AND message_id=?',(conversation,message)).fetchone():
                posts.setdefault(message,set()).add(row['id'])
            continue
        parent = core.execute('SELECT message_id FROM reasoning_inbox WHERE conversation_id=? AND sequence<=? '
                              'ORDER BY sequence DESC LIMIT 1', (conversation, row['after_sequence'])).fetchone()
        if parent:
            posts.setdefault(parent['message_id'], set()).add(row['id'])
    return posts


def coordinator_post_times(core, conversation, since=0):
    """Sorted answer times (epoch s) of coordinator-authored posts in a conversation.

    While a chat is attached to the coordinator session its own agent answers NO_REPLY by design and the
    coordinator answers through V2 conversation posts. Only author 'coordinator' counts; 'operator' alerts
    and every other author never do. The time is the delivery time when Core recorded it, else creation.
    """
    return sorted((row['delivered_ms'] or row['created_ms']) / 1000.0 for row in core.execute(
        "SELECT created_ms,delivered_ms FROM conversation_posts WHERE conversation_id=? AND author='coordinator' "
        "AND created_ms>=?", (conversation, int(since * 1000))))


def coordinator_post_proof(post_times, arrived, now):
    """Proof dict for the first coordinator post after an input, or None."""
    for at in post_times:
        if arrived <= at <= now + 30:
            return dict(verified=True, delivered_at=at, via='coordinator_post')
    return None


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


def coordinator_handoffs(directory):
    """Root-custodied, explicitly correlated expectations; never delivery evidence."""
    result={}
    if not directory:return result
    paths=list(Path(directory).glob('*.json'))
    if len(paths)>20000:raise ValueError('coordinator_handoff_audit_bound')
    for path in paths:
        info=path.lstat()
        if not stat.S_ISREG(info.st_mode) or info.st_uid!=os.geteuid() or info.st_mode&0o077 or info.st_size>65536:
            raise ValueError('coordinator_handoff_custody')
        value=json.loads(path.read_text());source=value.get('source_input') or {};binding=value.get('binding') or {}
        public=source.get('public_id')
        if not public:continue
        if value.get('post_key')!='coordinator-input:'+public+':answer':raise ValueError('coordinator_handoff_key')
        key=(binding.get('thread'),binding.get('conversation'),public,source.get('remote_id'))
        if key in result:raise ValueError('duplicate_coordinator_handoff')
        result[key]=dict(core_message_id=source.get('core_message_id'),state=value.get('state'),
            problem='coordinator_'+value['state'] if value.get('state') in ('conflict','expired','uncertain_expired') else None)
    return result
