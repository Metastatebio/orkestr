"""Plan and apply one bundled older-runtime thread into a conversation as archived history.
Retires: W4-09 (history migration tooling)
"""

# Dry-run is the default. Apply sends bounded batches after the per-source
# cursor. MCP refreshes select the verified snapshot after its batches land.
# The report holds counts, identifiers and checksums.
import hashlib
import json
import re

import archive_digest
from v1_export import ExportError
import lineage

BATCH_MESSAGES = 500
BATCH_BYTES = 4 * 1024 * 1024
TRANSPORT_MAX = 7 * 1024 * 1024
MCP_SOURCE = re.compile(r'v1:([0-9a-f])[sd]:')


def request_key(source_instance, thread_id):
    digest = hashlib.sha256(f'{source_instance}\0{thread_id}'.encode('utf-8')).hexdigest()
    return f'v1-import-{digest[:40]}'


def _size(message):
    return len(json.dumps(message, ensure_ascii=False, separators=(',', ':')).encode('utf-8'))


def batches(messages, max_messages=None, max_bytes=None):
    max_messages = max_messages or BATCH_MESSAGES
    max_bytes = max_bytes or BATCH_BYTES
    current, size = [], 0
    for message in messages:
        length = _size(message)
        if current and (len(current) >= max_messages or size + length > max_bytes):
            yield current
            current, size = [], 0
        current.append(message)
        size += length
    if current:
        yield current


def _source(status, source_instance, thread_id):
    for source in (status or {}).get('sources', []):
        if source['source_instance'] == source_instance and source['source_thread_id'] == thread_id:
            return source
    return None


def _path(conversation):
    return f'/api/v2/conversations/{conversation}/archived-history'


def mcp_visibility(messages):
    count, checksum = 0, ''
    for message in messages:
        source = message.get('source_kind') or ''
        marker = MCP_SOURCE.match(source)
        if marker is None:
            raise ExportError('mcp_visibility_refresh_requires_new_export_and_existing_conversation')
        if marker[1] == '0':
            checksum = archive_digest.chain_next(checksum, f'{archive_digest.digest(message)}:{source}')
            count += 1
    return {'visible_count': count, 'visible_checksum': checksum}


def import_thread(client, manifest, messages_by_thread, thread_id, conversation=None,
                  create_name=None, apply=False, refresh_mcp_visibility=False):
    if (conversation is None) == (create_name is None):
        raise ExportError('choose_conversation_or_create_name')
    thread = next((t for t in manifest['threads'] if t['thread_id'] == thread_id), None)
    if thread is None:
        raise ExportError('thread_not_in_bundle')
    instance, snapshot = manifest['source_instance'], manifest['snapshot_id']
    messages = messages_by_thread[thread_id]
    if refresh_mcp_visibility:
        if conversation is None:
            raise ExportError('mcp_visibility_refresh_requires_new_export_and_existing_conversation')
        # A separate archive preserves the original append-only owner history.
        instance = f'mcp-visibility-v1:staged/{snapshot}'
    sendable = [m for m in messages if _size(m) <= TRANSPORT_MAX]
    oversized = len(messages) - len(sendable)
    report = {
        'mode': 'apply' if apply else 'dry_run', 'snapshot_id': snapshot,
        'source_instance': instance, 'thread_id': thread_id,
        'bundle': {'source_messages': thread['source_messages'], 'exported': thread['exported'],
                   'watermark': thread['watermark'], 'unsettled_tail': thread['unsettled_tail'],
                   'quarantined_local': thread['quarantined'], 'oversized_local': oversized,
                   'attachments': thread['attachments'], 'roles': thread['roles']},
    }
    if refresh_mcp_visibility:
        report['quarantined_rows'] = sum(thread['quarantined'].values()) + oversized
        if report['quarantined_rows']:
            # Publishing an incomplete export could hide previously verified history.
            report.update(conversation_id=conversation, verified='skipped_quarantined_rows')
            return report
        report['expected_visible'] = mcp_visibility(sendable)
    report['expected_checksum'] = archive_digest.checksum(sendable)
    created = False
    if conversation is None:
        if apply:
            summary = client.post('/api/v2/conversations', {
                'client_request_id': request_key(instance, thread_id), 'name': create_name})
            conversation, created = summary['conversation_id'], True
    report['conversation_id'] = conversation
    report['conversation_created_or_replayed'] = created
    before = _source(client.get(_path(conversation) + '/status'), instance, thread_id) if conversation else None
    cursor = before['cursor'] if before else 0
    delta = [m for m in sendable if m['source_position'] > cursor]
    planned = list(batches(delta))
    report['target_before'] = {k: before[k] for k in ('cursor', 'message_count', 'quarantined')} if before else None
    report['delta'] = {'messages': len(delta), 'batches': len(planned)}
    # The V1 parent of a worker sub-thread travels with the import, so the
    # conversation keeps its parent link (`PUT .../lineage`, write-once).
    planned_lineage = lineage.from_registry(instance, thread_id, thread.get('registry'))
    report['lineage'] = {'parent_thread_id': planned_lineage['source_parent_thread_id'],
                         'state': 'planned'}
    if not apply:
        return report
    if refresh_mcp_visibility and thread['unsettled_tail']:
        raise ExportError('mcp_visibility_refresh_requires_complete_export')
    inserted = duplicates = 0
    quarantined = {}
    quarantined_ids = []
    for batch in planned:
        receipt = client.post(_path(conversation), {
            'source_instance': instance, 'source_thread_id': thread_id,
            'snapshot_id': snapshot, 'messages': batch})
        inserted += receipt['inserted']
        duplicates += receipt['duplicates']
        for item in receipt['quarantined']:
            quarantined[item['reason']] = quarantined.get(item['reason'], 0) + 1
            quarantined_ids.append(item['source_message_id'])
    report['result'] = {'inserted': inserted, 'duplicates': duplicates,
                        'quarantined': quarantined, 'quarantined_ids': quarantined_ids}
    if refresh_mcp_visibility:
        if quarantined:
            raise ExportError('mcp_visibility_refresh_quarantined')
        expected = report['expected_visible']
        _, selected = client.put(_path(conversation) + '/mcp-visibility', {
            'source_thread_id': thread_id, 'snapshot_id': snapshot,
            'message_count': len(sendable), 'checksum': report['expected_checksum'], **expected})
        after = selected['source']
        report['target_visible'] = {key: selected[key] for key in expected}
        report['verified'] = (verify(after, sendable)
                              if report['target_visible'] == expected else 'visibility_mismatch')
    else:
        after = _source(client.get(_path(conversation) + '/status'), instance, thread_id)
        report['verified'] = verify(after, sendable)
    report['target_after'] = {k: after[k] for k in ('cursor', 'message_count', 'quarantined', 'checksum')} if after else None
    if after and not refresh_mcp_visibility:
        report['lineage']['state'] = lineage.record(client, conversation, planned_lineage)
    return report


def verify(after, messages):
    """Exact equality with the bundle, or a prefix match when the target is newer."""
    if not after:
        return 'nothing_imported' if not messages else 'missing_target_source'
    count = after['message_count']
    if count == len(messages) and after['checksum'] == archive_digest.checksum(messages):
        return 'exact_match'
    if count > len(messages):
        return 'target_ahead_of_bundle'
    if after['checksum'] == archive_digest.checksum(messages[:count]):
        return 'prefix_match'
    return 'checksum_mismatch'
