#!/usr/bin/python3
"""Report genuine withdrawals; reconcile only strongly proved internal handbacks.
No Core writes, host replay, execution retarget or result resend.
"""
import fcntl,json,os,sqlite3,subprocess,sys,time
from pathlib import Path
sys.dont_write_bytecode=True
sys.path.insert(0,str(Path(__file__).resolve().parent))
from retained_core import snapshot
from handback_audit import classify
from callback_evidence import Evidence,decode
from queue_observation import journal,observe,LIMIT
from settlement_store import settle,completed
STATE=Path('/var/lib/orkestr-v2-window-queue-watch/state.json')
PENDING_SECONDS=120
# A release restarts Core, so its peer is briefly unavailable. Only an outage
# longer than this fails the unit (and its OnFailure alert).
PEER_GRACE_SECONDS=900
# peer_proof_deadline_expired: on a loaded host the read outlasts the peer's 5 s proof window;
# the read is discarded (nothing consumed) and the next run retries it.
TRANSIENT_PEER=frozenset({'peer_binding_unavailable','peer_kernel_proof_unavailable','peer_proof_deadline_expired'})
# Owner-actionable means a person typed the input (owner rule 4, 2026-10-30): those
# keep the immediate alert. Host-tool results, timer occurrences and agent or
# unattributed inputs go to the daily digest under their own title (alert class
# window-internal-input in /etc/orkestr-notify/alert-classes.json).
HUMAN_AUTHORS=frozenset({'owner','member','v1_owner','v1_external'})
HUMAN_TITLE='Input processing is unconfirmed'
INTERNAL_TITLE='V2 internal input not processed'
INTERNAL_LABEL={'host_result':'An automatic host-tool result','timer':'A timer occurrence',
 'agent':'An agent-written input','unattributed':'An input without a person as author'}
KIND_SQL="SELECT e.id,m.request_key,a.author FROM events e JOIN messages m ON m.id=e.message_id LEFT JOIN message_authors a ON a.message_id=m.id WHERE e.id IN ({})"
# A host-tool result is handed back to the run that requested it, and that run
# polls the result artifact itself; the handback only covers a run that ended
# before it read the result. Once that source run has ended and Core proves the
# handback can never run (retired source_superseded, or held by the Stop that
# ended that same run: an owner Stop, a release cut, a window deadline or a
# shutdown), its withdrawal is stale: one info line per run, no alert
# (2026-11-26: one release cut withdrew 117 such results at once).
STALE_TITLE='V2 internal results not handed back after their run ended'
STALE_SQL="""SELECT e.id,f.source_run_id,
 EXISTS(SELECT 1 FROM owner_input_retirements x WHERE x.event_id=e.id AND x.reason='source_superseded'),
 EXISTS(SELECT 1 FROM production_held_inputs h JOIN production_stop_boundaries b ON b.event_id=h.boundary_event_id WHERE h.event_id=e.id AND b.run_id=f.source_run_id),
 (SELECT c.request_key FROM production_held_inputs h JOIN production_cancellations c ON c.event_id=h.boundary_event_id WHERE h.event_id=e.id)
 FROM events e JOIN messages m ON m.id=e.message_id JOIN source_admission_fences f ON f.message_id=m.id
 JOIN production_runs r ON r.id=f.source_run_id
 WHERE e.id IN ({}) AND m.request_key LIKE 'automatic-host-result-%' AND r.state IN ('cancelled','succeeded','failed')
 AND NOT EXISTS(SELECT 1 FROM production_runs taken WHERE taken.event_id=e.id OR taken.message_id=m.id)"""
# A host-tool result that arrived while its source run was still working was returned to that
# run by its (synchronous) host tool; the queued handback is only the fallback for a run that
# ended first. When the provider of that run reported new progress after the result arrived and
# the run then finished normally (succeeded), the withdrawn handback is no event at all: no
# alert, no info line (2026-12-02: 45 such withdrawals in one long window flooded the digest,
# C-0775). Terminal evidence alone is not enough: Core can accept a completion that the provider
# finished before the result arrived (review), so the proof is the provider's own later progress.
# The fenced run must be the one that requested the operation (the result artifact's own source;
# a re-handed `-hop<n>` result names a successor that never requested it).
READ_SQL="""SELECT e.id,m.request_key,f.source_run_id,q.conversation_id FROM events e JOIN messages m ON m.id=e.message_id
 JOIN execution_window_queue q ON q.event_id=e.id
 JOIN source_admission_fences f ON f.message_id=m.id JOIN production_runs r ON r.id=f.source_run_id
 WHERE e.id IN ({}) AND m.request_key LIKE 'automatic-host-result-%' AND r.state='succeeded'
 AND EXISTS(SELECT 1 FROM production_observations o JOIN events oe ON oe.id=o.event_id
            WHERE o.run_id=r.id AND o.kind='progress' AND oe.occurred_at>e.occurred_at)
 AND NOT EXISTS(SELECT 1 FROM production_runs taken WHERE taken.event_id=e.id OR taken.message_id=m.id)"""
STOP_CAUSE=(('release-','a release cut it'),('forced-release','a release cut it'),
 ('execution-window-work-deadline','its window deadline stopped it'),('isolated-runtime-shutdown','a runtime shutdown stopped it'))

def save(path,value):
 temporary=path.with_suffix('.tmp')
 with temporary.open('w') as stream:
  os.fchmod(stream.fileno(),0o600);json.dump(value,stream,sort_keys=True);stream.flush();os.fsync(stream.fileno())
 temporary.replace(path)
def notify(runner,key,severity,title,summary,impact,action):
 runner(['/usr/local/bin/orkestr-notify','--key',key,'--severity',severity,'--title',title,'--summary',summary,'--body',summary,'--impact',impact,'--action',action,'--email-subject','[orkestr] Window queue reconciliation'],capture_output=True,text=True,check=True,timeout=20)
def input_kind(request_key,author):
 if author in HUMAN_AUTHORS:return 'human'
 if isinstance(request_key,str) and request_key.startswith('automatic-host-result-'):return 'host_result'
 if isinstance(request_key,str) and request_key.startswith('timer:'):return 'timer'
 if author=='v1_agent':return 'agent'
 if author is None:return 'unattributed'
 return 'unknown'
def input_kinds(db,events):
 """{event: kind} for the Core input behind each queue event (read-only, bounded).
 An event without a readable row is absent: the caller alerts at once (fail loud)."""
 kinds={};events=sorted(set(events))
 for start in range(0,len(events),LIMIT):
  part=events[start:start+LIMIT]
  try:rows=db.execute(KIND_SQL.format(','.join('?' for _ in part)),part).fetchall()
  except sqlite3.Error:return {}
  for event,request_key,author in rows:kinds[event]=input_kind(request_key,author)
 return kinds
def stop_cause(key):
 if key is None:return 'a later run took over its session'
 return next((text for prefix,text in STOP_CAUSE if key.startswith(prefix)),'a Stop ended it')
def stale_handbacks(db,events):
 """{event: {'run','cause'}} for withdrawn host-tool results proven stale (read-only,
 bounded). Any read error proves nothing: every withdrawal keeps its alert."""
 stale={};events=sorted(set(events))
 for start in range(0,len(events),LIMIT):
  part=events[start:start+LIMIT]
  try:rows=db.execute(STALE_SQL.format(','.join('?' for _ in part)),part).fetchall()
  except sqlite3.Error:return {}
  for event,run,superseded,stopped,key in rows:
   if stopped:stale[event]={'run':run,'cause':stop_cause(key or '')}
   elif superseded:stale[event]={'run':run,'cause':stop_cause(None)}
 return stale
RESULT_KEY_PREFIX='automatic-host-result-'
def read_evidence():return Evidence()
def requested_by(evidence,request_key,run,conversation):
 """Whether the result artifact names `run` as the run that requested this exact operation."""
 operation=request_key[len(RESULT_KEY_PREFIX):]
 if not request_key.startswith(RESULT_KEY_PREFIX) or len(operation)!=36:return False  # -hop<n>: a successor
 try:
  artifact=decode(evidence.read(evidence.artifacts/(operation+'.json')));source=artifact['source']
  return (artifact.get('format')=='orkestr-host-result-artifact-v1' and source.get('operation_id')==operation
          and source.get('run_id')==run and source.get('conversation_id')==conversation)
 except (ValueError,TypeError,KeyError,OSError):return False
def read_handbacks(db,events,evidence=None):
 """Withdrawn host-tool results their own requesting run read before it finished normally
 (read-only, bounded). Any read error proves nothing: those withdrawals keep their alert."""
 read=set();events=sorted(set(events));evidence=evidence or read_evidence()
 for start in range(0,len(events),LIMIT):
  part=events[start:start+LIMIT]
  try:rows=db.execute(READ_SQL.format(','.join('?' for _ in part)),part).fetchall()
  except sqlite3.Error:return set()
  read.update(event for event,key,run,conversation in rows if requested_by(evidence,key,run,conversation))
 return read
def transient_peer(error):
 """The reason when Core's peer is only briefly unavailable (a release restarts it), else None."""
 if type(error).__name__=='PeerError' and error.args[:1] and error.args[0] in TRANSIENT_PEER:return error.args[0]
 if isinstance(error,(ConnectionRefusedError,ConnectionResetError)):return type(error).__name__
 # Core exited while this run read through /proc/<core pid>/: a restart, not a fault.
 if isinstance(error,FileNotFoundError) and str(error.filename or '').startswith('/proc/'):return 'core_process_exited'
 return None
def peer_unavailable(path,now,reason):
 """Record the outage start; tolerate it for PEER_GRACE_SECONDS, then fail the unit."""
 state=json.loads(path.read_text())
 since=state.setdefault('peer_unavailable_since',now);save(path,state)
 print(f'core peer unavailable ({reason}) for {int(now-since)}s; nothing changed, retrying next run',file=sys.stderr,flush=True)
 return now-since<=PEER_GRACE_SECONDS
def check(path=STATE,runner=subprocess.run,clock=time.time,baseline=False,source=snapshot,auditor=classify,journal_reader=journal):
 now=clock();path=Path(path);path.parent.mkdir(mode=0o700,parents=True,exist_ok=True)
 with path.with_suffix('.lock').open('a') as lock:
  fcntl.flock(lock,fcntl.LOCK_EX)
  initialized=path.exists();state=json.loads(path.read_text()) if initialized else {'since':now,'seen':[]}
  baseline=baseline or not initialized;seen=set(state['seen']);groups=state.setdefault('internal_groups',{})
  observation=journal_reader(runner,state) if not baseline else {'items':[]}
  if isinstance(observation,list):observation={'items':observation} # injectable fixture compatibility
  items=observation['items']
  # Durable unresolved cases remain observable even after they leave the recent
  # DB window. Rotate a bounded subset; never discard unresolved event IDs.
  pending=sorted({event for group in groups.values() for event in group['events']})
  offset=state.get('pending_offset',0)%max(1,len(pending));selected=(pending[offset:]+pending[:offset])[:LIMIT]
  state['pending_offset']=(offset+len(selected))%max(1,len(pending))
  # Canonical live DB comes from the protected selected package and retained
  # actual Core peer. Never read the retired legacy host path.
  try:
   with source() as (db,peer):
    items += observe(db,state,seen)
    if selected:
     marks=','.join('?' for _ in selected)
     rows=db.execute("SELECT conversation_id,event_id,withdrawal FROM execution_window_queue WHERE state='withdrawn' AND event_id IN ("+marks+")",selected).fetchall()
     items += [dict(kind='withdrawn',conversation=r[0],event=r[1],cause=r[2]) for r in rows]
    unique={i['kind']+':'+i['event']:i for i in items}
    items=[item for item in unique.values() if not completed(path,item['event'])]
    decisions={}
    for start in range(0,len(items),LIMIT):decisions.update(auditor(db,items[start:start+LIMIT],expected_owner=peer['owner_id']))
    kinds=input_kinds(db,[i['event'] for i in items if not decisions.get(i['event'],{}).get('trusted_internal')])
    withdrawn_results=[i['event'] for i in items if i['kind']=='withdrawn' and kinds.get(i['event'])=='host_result']
    stale=stale_handbacks(db,withdrawn_results)
    read=read_handbacks(db,withdrawn_results)
  except Exception as error:
   # The journal cursor and the state stay unchanged, so the next run re-reads everything.
   reason=transient_peer(error)
   if reason is None or not initialized or not peer_unavailable(path,now,reason):raise
   return []
  state.pop('peer_unavailable_since',None)
  internal={};ordinary=[];fresh=[]
  for item in items:
   decision=decisions.get(item['event'],{'classification':'ordinary','trusted_internal':False})
   key='v2-window-queue-'+item['kind']+':'+item['event']
   if decision.get('trusted_internal'):
    internal.setdefault(decision['group'],{})[item['event']]=(item,decision,key)
   else:ordinary.append((item,key))
  for group,entries in internal.items():
   values=[v[1] for v in entries.values()];new=any(v[2] not in seen for v in entries.values())
   current=groups.setdefault(group,{'first_seen':now,'status':'pending' if new and not baseline else 'historical_unconfirmed','events':[]})
   if new and not baseline and current['status']=='historical_unconfirmed':current['status']='pending';current['first_seen']=now
   current['events']=sorted(set(current['events'])|set(entries))
   classifications={v['classification'] for v in values}
   label=json.dumps(values[0].get('conversation_label','this conversation'),ensure_ascii=False)
   if classifications=={'settled'}:
    settle(path,group,values,peer);current['status']='settled' if all(completed(path,event) for event in current['events']) else 'pending'
   else:
    warning='warning' in classifications or now-current['first_seen']>=PENDING_SECONDS
    if not baseline and warning and current['status']=='pending':
     notify(runner,'v2-window-internal-warning:'+group,'warn','Internal result handoff needs attention',f"In {label}, {len(entries)} file deliveries are confirmed, but their internal task handoff still needs reconciliation.","The files were already delivered. No resend is needed.","The operator should review the saved handoff evidence; task continuation is unconfirmed.")
     current['status']='warned';fresh.append({'kind':'internal_warning','group':group,'count':len(entries)})
    elif not baseline and new and current['status']=='pending' and not current.get('info_recorded'):
     notify(runner,'v2-window-internal-pending:'+group,'info','Checking completed file deliveries',f"In {label}, {len(entries)} file deliveries are confirmed; their internal task handoff is being reconciled.","The files were already delivered. No resend is needed.","No action is needed while the watcher checks the task continuation.")
     current['info_recorded']=True;fresh.append({'kind':'internal_pending','group':group,'count':len(entries)})
   seen.update(v[2] for v in entries.values())
  # An earlier verified pending case must not become quiet merely because its
  # evidence or queue row later becomes unavailable. Keep it actionable.
  trusted_events={event for entries in internal.values() for event in entries}
  observed_events={item['event'] for item in items}
  checked=set(selected)|observed_events
  for group,current in groups.items():
   degraded=any(event in checked and event not in trusted_events and not completed(path,event) for event in current['events'])
   if degraded and not baseline and current['status']=='pending':
    notify(runner,'v2-window-internal-warning:'+group,'warn','Internal handoff evidence needs review','A previously observed internal handoff can no longer be fully verified.','Task processing and its final outcome are unconfirmed.','The operator should inspect the saved evidence before any retry.')
    current['status']='warned';fresh.append({'kind':'internal_warning','group':group,'reason':'evidence_unavailable'})
  stale_runs={}
  for item,key in ordinary:
   if key in seen:continue
   if item['kind']=='withdrawn' and item['event'] in read:
    seen.add(key);continue  # its own run read it, then finished normally: not an event
   if not baseline:
    kind=kinds.get(item['event'],'unknown')
    proof=stale.get(item['event']) if item['kind']=='withdrawn' and kind=='host_result' else None
    if proof:
     group=stale_runs.setdefault(proof['run'],dict(conversation=item['conversation'],cause=proof['cause'],count=0))
     group['count']+=1
    elif kind in INTERNAL_LABEL:
     what=INTERNAL_LABEL[kind]+(' was deferred before processing.' if item['kind']=='deferred' else ' could not enter its execution window.')
     notify(runner,key,'warn',INTERNAL_TITLE,what,'By its recorded author no person typed this input; the agent may have missed it.','None now. Repeats are counted in the daily digest; one alert follows if they keep happening.')
    else:
     summary='A queued input was deferred before processing.' if item['kind']=='deferred' else 'An input could not enter its execution window.'
     notify(runner,key,'warn',HUMAN_TITLE,summary,'Processing and the final outcome are unconfirmed.','The operator should inspect the saved input and outcome before any retry.')
    if not proof:fresh.append(dict(item,input_kind=kind))
   seen.add(key)
  for run,group in sorted(stale_runs.items()):
   key='v2-window-queue-stale-run:'+run
   if key in seen:continue
   notify(runner,key,'info',STALE_TITLE,f"{group['count']} automatic host-tool result(s) in conversation {group['conversation'][:8]} were not handed back: their run ended first ({group['cause']}).",'The run that asked for them could read each result from its artifact. Core can never run these handbacks, so nothing ran twice and nothing is retried.','None. One line per ended run; the results stay in their artifacts.')
   seen.add(key);fresh.append({'kind':'stale_run','run':run,'count':group['count']})
  # Completed event receipts are immutable and checked on every skip. Terminal
  # summaries can be pruned without losing either seen keys or proof hashes.
  for group in list(groups):
   if all(completed(path,event) for event in groups[group]['events']):del groups[group]
  if observation.get('gap') and state.get('journal_gap_cursor')!=state.get('journal_cursor','initial') and not baseline:
   notify(runner,'v2-window-queue-journal-coverage','warn','Window queue journal coverage changed','The retained journal cursor was unavailable. Recent queue fallback and journal catch-up are running.','Historical monitoring coverage is unconfirmed.','The operator should review the saved journal coverage incident.')
   state['journal_gap_cursor']=state.get('journal_cursor','initial');fresh.append({'kind':'coverage_warning'})
  if observation.get('cursor'):state['journal_cursor']=observation['cursor'];state['journal_stamp']=observation['stamp']
  state['journal_catchup_pending']=observation.get('limited',False)
  state.update(since=now,seen=sorted(seen));save(path,state)
  return fresh
if __name__=='__main__':
 if os.geteuid()!=0:raise SystemExit('root_required')
 os.umask(0o077)
 print(json.dumps({'notifications_enqueued':len(check(baseline='--baseline' in sys.argv))}))
