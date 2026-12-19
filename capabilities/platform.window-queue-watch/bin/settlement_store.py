"""Immutable completed-event receipts survive later session/provider changes."""
import hashlib,json,os,re,stat
from pathlib import Path
UUID=re.compile(r'[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}')
def encoded(value):return (json.dumps(value,sort_keys=True)+'\n').encode()
HEX=re.compile('[0-9a-f]{64}')
def require(ok,code):
 if not ok:raise ValueError(code)
def hex_id(value,code):
 require(isinstance(value,str) and HEX.fullmatch(value),code)
 return value
def read(path):
 path=Path(path);uid=os.geteuid();limit=1024*1024
 require(path.is_absolute() and path.resolve(strict=True)==path,'settlement_path_alias')
 parent=os.open(path.parent,os.O_RDONLY|os.O_DIRECTORY|os.O_NOFOLLOW|os.O_CLOEXEC)
 fd=None
 try:
  directory=os.fstat(parent)
  require(stat.S_ISDIR(directory.st_mode) and directory.st_uid==uid and not directory.st_mode&0o022,'settlement_parent_custody')
  fd=os.open(path.name,os.O_RDONLY|os.O_NOFOLLOW|os.O_CLOEXEC|os.O_NONBLOCK,dir_fd=parent)
  before=os.fstat(fd)
  require(stat.S_ISREG(before.st_mode) and before.st_nlink==1 and before.st_uid==uid and not before.st_mode&0o022,'settlement_file_custody')
  require(before.st_size<=limit,'settlement_record_bound')
  with os.fdopen(fd,'rb',closefd=False) as stream:raw=stream.read(limit+1)
  stamp=lambda info:(info.st_dev,info.st_ino,info.st_size,info.st_mode,info.st_uid,info.st_nlink,info.st_mtime_ns,info.st_ctime_ns)
  require(len(raw)==before.st_size and stamp(before)==stamp(os.fstat(fd))==stamp(path.lstat()),'settlement_file_changed')
  after=path.parent.lstat()
  require(stat.S_ISDIR(after.st_mode) and after.st_uid==uid and not after.st_mode&0o022 and (directory.st_dev,directory.st_ino)==(after.st_dev,after.st_ino) and path.resolve(strict=True)==path,'settlement_parent_changed')
  return raw
 finally:
  if fd is not None:os.close(fd)
  os.close(parent)
def immutable(path,raw):
 try:fd=os.open(path,os.O_WRONLY|os.O_CREAT|os.O_EXCL|os.O_NOFOLLOW,0o600)
 except FileExistsError:
  if read(path)!=raw:raise ValueError('settlement_immutable_conflict')
  return
 with os.fdopen(fd,'wb') as stream:stream.write(raw);stream.flush();os.fsync(stream.fileno())
def completed(path,event):
 if not UUID.fullmatch(event):raise ValueError('invalid_settlement_event')
 directory=path.parent/'internal-settlements'
 try:record=json.loads(read(directory/'events'/(event+'.json')))
 except FileNotFoundError:return False
 if record.get('event')!=event:raise ValueError('settlement_event_mismatch')
 digest=hex_id(record.get('proof_sha256'),'settlement_hash_invalid')
 case_id=hex_id(record.get('case'),'settlement_case_invalid')
 hex_id(record.get('group'),'settlement_group_invalid')
 raw=read(directory/(case_id+'.json'))
 if hashlib.sha256(raw).hexdigest()!=digest:raise ValueError('settlement_proof_changed')
 case=json.loads(raw)
 if event not in case['events'] or case['group']!=record['group'] or case['classification']!='receipt_backed_obsolete_internal_handbacks':raise ValueError('settlement_proof_mismatch')
 return True
def settle(path,group,values,peer):
 hex_id(group,'settlement_group_invalid')
 directory=path.parent/'internal-settlements';directory.mkdir(mode=0o700,exist_ok=True)
 index=directory/'events';index.mkdir(mode=0o700,exist_ok=True)
 events=sorted(v['event'] for v in values);scope=hashlib.sha256((group+'\n'+'\n'.join(events)).encode()).hexdigest()
 target=directory/(scope+'.json')
 record={'format':'orkestr-internal-handback-settlement-v1','group':group,'events':events,'classification':'receipt_backed_obsolete_internal_handbacks','proofs':values,'peer':peer,'business_replay':False,'new_owner_input':False,'resolved_notifications':False}
 # A crash between the case and per-event index resumes the original case,
 # rather than changing its historical peer evidence on a later observation.
 if target.exists():raw=read(target)
 else:raw=encoded(record);immutable(target,raw)
 saved=json.loads(raw)
 if saved['events']!=events or saved['group']!=group:raise ValueError('settlement_existing_scope_mismatch')
 digest=hashlib.sha256(raw).hexdigest()
 for event in events:
  immutable(index/(event+'.json'),encoded({'event':event,'group':group,'case':scope,'proof_sha256':digest}))
