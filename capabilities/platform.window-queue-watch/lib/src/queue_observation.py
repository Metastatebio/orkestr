"""Bounded ascending journal coverage and recent/keyset queue observations."""
import json,os,re,selectors,subprocess,time
PREFIX='ALERT orkestr-v2-server window_queue_'
UUID=r'[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}'
LINE=re.compile('^'+PREFIX+r'(deferred|withdrawn) conversation=('+UUID+r') event=('+UUID+r') cause=(admission_refused|input_unavailable|reconciliation_required)$')
LIMIT=128

def _read(args,popen=subprocess.Popen):
 process=popen(args,stdout=subprocess.PIPE,stderr=subprocess.PIPE)
 items=[];cursor=None;stamp=None;buffer=b'';count=0;total=0;limited=False
 try:
  with selectors.DefaultSelector() as selector:
   selector.register(process.stdout,selectors.EVENT_READ)
   deadline=time.monotonic()+20
   while True:
    remaining=deadline-time.monotonic()
    if remaining<=0:raise RuntimeError('queue_journal_timeout')
    ready=selector.select(remaining)
    if not ready:raise RuntimeError('queue_journal_timeout')
    chunk=os.read(process.stdout.fileno(),65536)
    if not chunk:
     if buffer:raise RuntimeError('queue_journal_truncated_record')
     break
    total+=len(chunk);buffer+=chunk
    if total>1024*1024 or len(buffer)>131072:raise RuntimeError('queue_journal_byte_bound')
    while b'\n' in buffer:
     raw,buffer=buffer.split(b'\n',1);value=json.loads(raw);count+=1
     cursor=value.get('__CURSOR');stamp=int(value['__REALTIME_TIMESTAMP'])/1000000
     if not isinstance(cursor,str) or not cursor or len(cursor)>4096:raise RuntimeError('queue_journal_cursor_invalid')
     match=LINE.fullmatch(value.get('MESSAGE',''))
     if match:
      kind,conversation,event,cause=match.groups();items.append(dict(kind=kind,conversation=conversation,event=event,cause=cause))
     if count>=LIMIT:limited=True;break
    if limited:break
  if limited:process.terminate()
  try:status=process.wait(timeout=2)
  except subprocess.TimeoutExpired:process.kill();process.wait(timeout=2);raise RuntimeError('queue_journal_exit_timeout')
  error=process.stderr.read(8193)
  if not limited and status and not(status==1 and not error and not items):raise RuntimeError('queue_journal_cursor_unavailable')
  return {'items':items,'cursor':cursor,'stamp':stamp,'limited':limited,'gap':False}
 finally:
  if process.poll() is None:process.kill();process.wait(timeout=2)
  process.stdout.close();process.stderr.close()

def journal(_runner,state):
 args=['journalctl','-u','orkestr-v2-pilot.service','--no-pager','--no-tail','-o','json','--grep='+PREFIX]
 cursor=state.get('journal_cursor')
 if cursor:
  try:return _read(args+['--after-cursor='+cursor])
  except RuntimeError as error:
   if str(error)!='queue_journal_cursor_unavailable':raise
   result=_read(args+['--since=@%.6f'%max(0,state.get('journal_stamp',state['since'])-1)])
   result['gap']=True;return result
 return _read(args+['--since=@%.6f'%max(0,state['since']-1)])

def observe(db,state,seen):
 if 'db_baseline_position' not in state:
  state['db_baseline_position']=db.execute('SELECT coalesce(max(position),0) FROM execution_window_queue').fetchone()[0]
  state['db_cursor_position']=state['db_baseline_position']
 floor=state['db_baseline_position'];cursor=state['db_cursor_position']
 page=db.execute("SELECT position,conversation_id,event_id,withdrawal FROM execution_window_queue WHERE state='withdrawn' AND position>? ORDER BY position LIMIT ?",(cursor,LIMIT)).fetchall()
 recent=db.execute("SELECT position,conversation_id,event_id,withdrawal FROM execution_window_queue WHERE state='withdrawn' ORDER BY position DESC LIMIT ?",(LIMIT,)).fetchall()
 # Old state migration preserves since/seen and implicitly baselines earlier
 # unknown rows. New journal events and previously seen internal callbacks are
 # still processed, without paging a previously silent historical backlog.
 rows={r[2]:r for r in page}
 for row in recent:
  if row[0]>floor or 'v2-window-queue-withdrawn:'+row[2] in seen:rows[row[2]]=row
 state['db_cursor_position']=page[-1][0] if len(page)==LIMIT else db.execute('SELECT coalesce(max(position),0) FROM execution_window_queue').fetchone()[0]
 return [dict(kind='withdrawn',conversation=r[1],event=r[2],cause=r[3]) for r in rows.values()]
