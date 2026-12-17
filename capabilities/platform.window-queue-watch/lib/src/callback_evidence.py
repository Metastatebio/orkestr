"""Narrow protected evidence for the reviewed own-chat file sender, no auth data."""
import hashlib,json,os,re,stat,uuid
from pathlib import Path
ARTIFACTS=Path('/var/lib/orkestr-coordinator/host-tool-results')
CONTEXTS=Path('/var/lib/orkestr-v2-control/automatic-host-contexts')
TRANSACTIONS=Path('/var/lib/orkestr-v2-control/automatic-host-tools')
SENDER=Path('/usr/local/libexec/orkestr-chat-file/send-file')
SENDER_SHA='a760f3d388a15a03868c1bb4d4e5b5858054410af974ab44fad0e23f4fa9596d'
SEND_LOG=Path('/var/log/orkestr-chat-file.log')
HEX=re.compile('[0-9a-f]{64}')
def require(ok,code):
 if not ok:raise ValueError(code)
def digest(raw):return hashlib.sha256(raw).hexdigest()
def unique(pairs):
 out={}
 for k,v in pairs:require(k not in out,'duplicate_key');out[k]=v
 return out
def decode(raw):return json.loads(raw,object_pairs_hook=unique,parse_constant=lambda x:(_ for _ in ()).throw(ValueError('nonfinite_json')))
# A host result's input key. The broker hands a result whose turn was superseded to the
# chat's current successor, and again to the next one when that is superseded too; each
# hop after the first has its own key, `-hop<n>`, for the same operation and text.
CALLBACK_KEY=re.compile('automatic-host-result-([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})(?:-hop[1-9][0-9]?)?')
def callback_operation(key):
 require(isinstance(key,str) and key.startswith('automatic-host-result-'),'not_callback')
 match=CALLBACK_KEY.fullmatch(key);require(match is not None,'operation_shape')
 operation=match.group(1);require(str(uuid.UUID(operation))==operation,'operation_shape')
 return operation
class Evidence:
 def __init__(self,artifacts=ARTIFACTS,contexts=CONTEXTS,transactions=TRANSACTIONS,sender=SENDER,send_log=SEND_LOG,uid=0):
  self.artifacts,self.contexts,self.transactions,self.sender,self.send_log=map(Path,(artifacts,contexts,transactions,sender,send_log));self.uid=uid;self.log=None
 def read(self,path,limit=262144):
  path=Path(path);require(path.is_absolute() and path.resolve(strict=True)==path,'evidence_path_alias')
  # The result directory is Root-owned beneath the existing sticky coordinator
  # parent. Pin its immediate directory by descriptor rather than trusting that
  # open ancestor or following any substituted symlink.
  parent=os.open(path.parent,os.O_RDONLY|os.O_DIRECTORY|os.O_NOFOLLOW|os.O_CLOEXEC)
  fd=None
  try:
   directory=os.fstat(parent);require(directory.st_uid==self.uid and not directory.st_mode&0o022,'evidence_parent_custody')
   fd=os.open(path.name,os.O_RDONLY|os.O_NOFOLLOW|os.O_CLOEXEC,dir_fd=parent);before=os.fstat(fd)
   require(stat.S_ISREG(before.st_mode) and before.st_uid==self.uid and before.st_nlink==1 and not before.st_mode&0o022 and before.st_size<=limit,'evidence_file_custody')
   raw=os.read(fd,limit+1);after=os.fstat(fd)
   stamp=lambda s:(s.st_dev,s.st_ino,s.st_size,s.st_mtime_ns,s.st_ctime_ns)
   require(len(raw)==before.st_size and stamp(before)==stamp(after)==stamp(path.lstat()),'evidence_changed')
   require((directory.st_dev,directory.st_ino)==(path.parent.stat().st_dev,path.parent.stat().st_ino),'evidence_parent_changed')
   return raw
  finally:
   if fd is not None:os.close(fd)
   os.close(parent)
 def logs(self):
  if self.log is None:
   self.log=[]
   for raw in self.read(self.send_log,8*1024*1024).splitlines():
    try:self.log.append(decode(raw))
    except (ValueError,TypeError):continue
  return self.log
 def prove(self,row):
  operation=callback_operation(row['input_request_key'])
  context_raw=self.read(self.contexts/(row['payload_digest']+'.json'),16384);context=decode(context_raw)
  require(context=={'format':'orkestr-internal-context-v1','conversation_id':row['conversation_id'],'text_sha256':row['payload_digest'],'operation_id':operation,'artifact_sha256':context.get('artifact_sha256')},'context_shape_or_binding')
  require(HEX.fullmatch(context['artifact_sha256'] or '') and digest(row['text'].encode())==row['payload_digest'],'context_digest')
  raw=self.read(self.artifacts/(operation+'.json'));artifact=decode(raw)
  require(digest(raw)==context['artifact_sha256'] and artifact['format']=='orkestr-host-result-artifact-v1' and artifact['automatic_retry'] is False,'artifact_digest_or_shape')
  source=artifact['source'];effect=artifact['effect']
  require(source['operation_id']==operation and source['conversation_id']==row['conversation_id'] and source['run_id']==row['source_run_id'] and source['message_id']==row['source_message_id'] and source['event_id']==row['source_event_id'],'artifact_source_changed')
  root=self.transactions/('nrd-'+operation)
  grant_raw=self.read(root/'grant.json');grant=decode(grant_raw)
  consumed=decode(self.read(root/'consumed.json'));intent=decode(self.read(root/'effect-intent.json'));result_raw=self.read(root/'effect-result.json')
  require(consumed['source']==source and intent['source']==source and decode(result_raw)==effect,'transaction_effect_changed')
  require(grant['owner_id']==row['owner_id'] and grant['conversation_id']==row['conversation_id'] and grant['decision_id']=='nrd-'+operation and grant['kind']=='structured_host_command' and grant['authorization_kind']=='standing_owner_policy_no_ai_review' and grant['maximum_uses']==1,'grant_scope_changed')
  command=grant['command'];argv=command.get('argv',[]);host=grant['host_command']
  require(command.get('program')=='host' and len(argv)==5 and argv[0]==str(self.sender) and argv[1]=='--thread' and argv[3]=='--file' and host['executable']==str(self.sender) and host['executable_sha256']==SENDER_SHA and digest(self.read(self.sender,1024*1024))==SENDER_SHA,'sender_provenance_unverified')
  require(argv[2]==row['source_thread_id'],'sender_thread_scope_changed')
  receipt=effect.get('stdout')
  require(effect.get('status')=='verified' and effect.get('kind')=='host_exec' and effect.get('exit_code')==0 and effect.get('executed_uid')==0 and effect.get('executable_sha256')==SENDER_SHA and effect.get('automatic_retry') is False and type(receipt) is dict and receipt.get('ok') is True and receipt.get('status')=='sent' and type(receipt.get('duplicate')) is bool and type(receipt.get('bytes')) is int and receipt['bytes']>0 and HEX.fullmatch(receipt.get('sha256','')) and type(receipt.get('provider_id')) is str and receipt['provider_id'],'transport_receipt_unverified')
  require(Path(argv[4]).name==receipt.get('filename'),'sender_file_identity_changed')
  matches=[v for v in self.logs() if isinstance(v,dict) and v.get('thread')==argv[2] and all(v.get(k)==receipt.get(k) for k in ('ok','status','filename','bytes','sha256','duplicate','provider_id'))]
  require(matches,'trusted_sender_receipt_missing')
  return {'operation_id':operation,'artifact_sha256':digest(raw),'grant_sha256':digest(grant_raw),'effect_sha256':digest(result_raw),'sender_sha256':SENDER_SHA,'transport_provider_id_sha256':digest(receipt['provider_id'].encode()),'file_sha256':receipt['sha256'],'bytes':receipt['bytes'],'duplicate':receipt['duplicate'],'sender_log_receipt_matches':len(matches)}
