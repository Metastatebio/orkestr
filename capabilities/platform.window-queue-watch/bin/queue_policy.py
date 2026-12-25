"""Reconcile window queue observations after bounded evidence collection."""
import fcntl
import json
import os
from pathlib import Path
import sys
import time

from settlement_store import completed, settle

PENDING_SECONDS=120
# A release restarts Core, so its peer is briefly unavailable. Only an outage
# longer than this fails the unit (and its OnFailure alert).
PEER_GRACE_SECONDS=900
# peer_proof_deadline_expired: on a loaded host the read outlasts the peer's 5 s proof window;
# the read is discarded (nothing consumed) and the next run retries it.
TRANSIENT_PEER=frozenset({'peer_binding_unavailable','peer_kernel_proof_unavailable','peer_proof_deadline_expired'})
HUMAN_TITLE='Input processing is unconfirmed'
INTERNAL_TITLE='V2 internal input not processed'
INTERNAL_LABEL={'host_result':'An automatic host-tool result','timer':'A timer occurrence',
 'agent':'An agent-written input','unattributed':'An input without a person as author'}
STALE_TITLE='V2 internal results not handed back after their run ended'
LIMIT=128

def save(path,value):
 temporary=path.with_suffix('.tmp')
 with temporary.open('w') as stream:
  os.fchmod(stream.fileno(),0o600);json.dump(value,stream,sort_keys=True);stream.flush();os.fsync(stream.fileno())
 temporary.replace(path)
def notify(runner,key,severity,title,summary,impact,action):
 runner(['orkestr-notify','--key',key,'--severity',severity,'--title',title,'--summary',summary,'--body',summary,'--impact',impact,'--action',action,'--email-subject','[orkestr] Window queue reconciliation'],capture_output=True,text=True,check=True,timeout=20)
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
def check(path, runner, collect, journal_reader, clock=time.time, baseline=False):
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
  try:
   items, decisions, kinds, stale, read, peer = collect(state, seen, items, selected, path)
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
