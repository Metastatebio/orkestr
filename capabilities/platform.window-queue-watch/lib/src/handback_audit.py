"""Bounded read-only classification; never grants execution or edits Core state."""
import hashlib,unicodedata
from callback_evidence import Evidence
MAX_EVENTS=256
ROW_SQL='''SELECT q.event_id,q.message_id,q.conversation_id,q.input_request_key,q.state queue_state,q.withdrawal,m.owner_id,m.text,m.payload_digest,m.actor_kind,a.author,ms.session_kind,sc.label service_label,f.source_run_id,f.source_native_session_id,f.source_provider,f.source_binding_generation,f.expected_provider_generation,r.session_id,r.message_id source_message_id,r.event_id source_event_id,r.native_session_id original_native,r.provider_kind original_provider,r.binding_generation original_generation,r.state original_state,pa.run_id original_accepted,b.native_session_id binding_native,b.provider_kind binding_provider,b.generation current_generation,b.state binding_state,ob.id competing_binding,COALESCE(s.provider_generation,0) current_provider_generation,COALESCE(s.provider,'codex') current_provider,l.source_thread_id,d.name conversation_name FROM execution_window_queue q JOIN messages m ON m.id=q.message_id LEFT JOIN message_authors a ON a.message_id=m.id LEFT JOIN message_request_sources ms ON ms.message_id=m.id LEFT JOIN service_credentials sc ON sc.id=ms.service_credential_id LEFT JOIN source_admission_fences f ON f.message_id=m.id LEFT JOIN production_runs r ON r.id=f.source_run_id AND r.owner_id=m.owner_id AND r.conversation_id=m.conversation_id AND r.role='deep' LEFT JOIN production_acceptances pa ON pa.run_id=r.id AND pa.owner_id=r.owner_id AND pa.conversation_id=r.conversation_id LEFT JOIN session_bindings b ON b.id=r.session_id AND b.owner_id=r.owner_id AND b.conversation_id=r.conversation_id AND b.role='deep' LEFT JOIN session_bindings ob ON ob.owner_id=b.owner_id AND ob.conversation_id=b.conversation_id AND ob.role='deep' AND ob.deep_slot=b.deep_slot AND ob.state IN ('ready','busy') AND ob.id!=b.id LEFT JOIN conversation_settings s ON s.owner_id=m.owner_id AND s.conversation_id=m.conversation_id LEFT JOIN conversation_lineage l ON l.owner_id=m.owner_id AND l.conversation_id=m.conversation_id LEFT JOIN conversation_directory d ON d.owner_id=m.owner_id AND d.conversation_id=m.conversation_id WHERE q.event_id IN ({})'''
def ordinary(reason):return {'classification':'ordinary','reason':reason,'trusted_internal':False}
def group(row):return hashlib.sha256((row['owner_id']+'\n'+row['conversation_id']+'\n'+row['source_run_id']).encode()).hexdigest()
def descends(run,original,runs,provider_generation):
 by_id={r['id']:r for r in runs};seen=set()
 for _ in range(16):
  parent=by_id.get(run.get('continuation_source_run'))
  if not parent or parent['id'] in seen:return False
  seen.add(parent['id'])
  if any(parent[k]!=run[k] for k in ('session_id','owner_id','conversation_id','native_session_id','provider_kind')):return False
  if not(run.get('continuation_native')==parent['native_session_id'] and run.get('continuation_provider')==parent['provider_kind'] and run.get('continuation_binding_generation')==parent['binding_generation'] and run.get('continuation_provider_generation')==provider_generation and run['binding_generation']>parent['binding_generation']):return False
  if parent['state']!='succeeded' or not parent['accepted']:return False
  if parent['id']==original:return True
  run=parent
 return False

def classify_row(row,runs,evidence,history_limited=False):
 if not row:return ordinary('no_current_core_row')
 if row['queue_state']!='withdrawn' or row['withdrawal']!='input_unavailable':return ordinary('different_queue_outcome')
 if row['actor_kind']!='owner' or row['author']!='v1_agent' or row['session_kind']!='service_browser' or not (row['service_label'] or '').startswith('orkestr-service/root-source/') or not row['source_run_id']:return ordinary('not_authenticated_internal_source')
 try:receipt=evidence.prove(row)
 except (ValueError,TypeError,KeyError,OSError):return ordinary('internal_evidence_unverified')
 result={'trusted_internal':True,'group':group(row),'conversation':row['conversation_id'],'source_run_id':row['source_run_id'],'event':row['event_id'],'receipt':receipt,'conversation_label':''.join(c for c in (row.get('conversation_name') or 'this conversation') if not unicodedata.category(c).startswith('C'))[:80] or 'this conversation'}
 if history_limited:return {**result,'classification':'warning','reason':'continuation_history_bound'}
 exact=(row['source_native_session_id']==row['original_native']==row['binding_native'] and row['source_provider']==row['original_provider']==row['binding_provider']==row['current_provider'] and row['source_binding_generation']==row['original_generation'] and row['expected_provider_generation']==row['current_provider_generation'])
 if not exact:return {**result,'classification':'warning','reason':'source_owner_provider_or_native_changed'}
 if row['binding_state'] not in ('ready','busy') or row['competing_binding'] is not None:return {**result,'classification':'warning','reason':'original_binding_retired_or_ambiguous'}
 if row['original_state']!='succeeded' or not row['original_accepted']:return {**result,'classification':'warning','reason':'original_source_outcome_unresolved'}
 newer=[r for r in runs if r['session_id']==row['session_id'] and r['owner_id']==row['owner_id'] and r['conversation_id']==row['conversation_id'] and r['binding_generation']>row['original_generation']]
 if not newer:return {**result,'classification':'warning','reason':'newer_continuation_unproven'}
 if any(r['native_session_id']!=row['original_native'] or r['provider_kind']!=row['original_provider'] for r in newer):return {**result,'classification':'warning','reason':'newer_continuation_identity_changed'}
 related=[r for r in newer if descends(r,row['source_run_id'],runs,row['expected_provider_generation'])]
 if not related:return {**result,'classification':'warning','reason':'same_task_continuation_unproven'}
 accepted=[r for r in related if r['state']=='succeeded' and r['accepted']]
 if accepted:
  proof=max(accepted,key=lambda r:r['binding_generation'])
  return {**result,'classification':'settled','reason':'receipt_backed_obsolete_internal_handback','accepted_continuation_run':proof['id'],'accepted_continuation_generation':proof['binding_generation']}
 latest=max(related,key=lambda r:r['binding_generation'])
 if latest['state'] in ('running','succeeded') and row['binding_state']=='busy' and row['current_generation']==latest['binding_generation']:
  return {**result,'classification':'pending','reason':'verified_send_current_native_continuation_pending','current_continuation_run':latest['id']}
 return {**result,'classification':'warning','reason':'newer_continuation_failed_or_unresolved'}
def classify(db,items,evidence=None,expected_owner=None):
 if not expected_owner:raise ValueError('expected_owner_required')
 ids=sorted({i['event'] for i in items});
 if len(ids)>MAX_EVENTS:raise ValueError('callback_audit_event_bound')
 if not ids:return {}
 rows={r['event_id']:dict(r) for r in db.execute(ROW_SQL.format(','.join('?' for _ in ids)),ids)}
 sessions=sorted({r['session_id'] for r in rows.values() if r.get('session_id')})
 runs=[];history_limited=False
 if sessions:
  query="SELECT r.id,r.session_id,r.owner_id,r.conversation_id,r.native_session_id,r.provider_kind,r.binding_generation,r.state,CASE WHEN a.run_id IS NULL THEN 0 ELSE 1 END accepted,f.source_run_id continuation_source_run,f.source_native_session_id continuation_native,f.source_provider continuation_provider,f.source_binding_generation continuation_binding_generation,f.expected_provider_generation continuation_provider_generation FROM production_runs r LEFT JOIN source_admission_fences f ON f.message_id=r.message_id LEFT JOIN production_acceptances a ON a.run_id=r.id AND a.owner_id=r.owner_id AND a.conversation_id=r.conversation_id WHERE r.role='deep' AND r.session_id IN ("+','.join('?' for _ in sessions)+') LIMIT 4097'
  runs=[dict(r) for r in db.execute(query,sessions)]
  if len(runs)>4096:runs=[];history_limited=True
 evidence=evidence or Evidence()
 return {event:(classify_row(rows.get(event),runs,evidence,history_limited) if rows.get(event,{}).get('owner_id')==expected_owner else ordinary('owner_scope_mismatch')) for event in ids}
