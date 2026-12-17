"""Read-only live Core snapshot bound to maintained socket peer and actual DB inode.
Reads service configuration/peer code, never service credential or auth files.
"""
from contextlib import contextmanager
import hashlib,importlib.util,json,os,sqlite3,stat
from pathlib import Path
from urllib.parse import urlsplit

def require(ok,code):
 if not ok:raise ValueError(code)
def module(name,path):
 spec=importlib.util.spec_from_file_location(name,path);value=importlib.util.module_from_spec(spec);spec.loader.exec_module(value);return value
def database_identity(path,inside,descriptors,uid):
 meta=Path(path).lstat();key=lambda info:(info.st_dev,info.st_ino)
 require(stat.S_ISREG(meta.st_mode) and meta.st_nlink==1 and meta.st_uid==uid and not meta.st_mode&0o077,'core_database_custody')
 require(key(meta)==key(Path(inside).stat()),'core_database_namespace_mismatch')
 matching=[]
 for item in descriptors:
  try:
   if key(item.stat())==key(meta):matching.append(item.name)
  except FileNotFoundError:pass
 require(matching,'database_not_open_by_original_core')
 return meta,matching

@contextmanager
def snapshot():
 require(os.geteuid()==0,'core_audit_root_required')
 factory_path=Path('/usr/local/libexec/orkestr-service-consumers/clients.py')
 for part in (factory_path,*factory_path.parents):
  info=part.lstat();require(info.st_uid==0 and not info.st_mode&0o022 and not stat.S_ISLNK(info.st_mode),'service_factory_custody')
 factory=module('host_audit_service_factory',factory_path)
 bootstrap=factory.bootstrap()
 config=bootstrap.read_config('/etc/orkestr-services/root-source/service.json')
 peer_path=bootstrap.protected(Path(config['runtime_directory'])/'service_peer.py')
 require(hashlib.sha256(peer_path.read_bytes()).hexdigest()==config['runtime_files']['service_peer.py'],'peer_module_changed')
 peer=module('host_audit_service_peer',peer_path)
 endpoint=urlsplit(config['loopback_url']);require(endpoint.scheme=='http' and endpoint.hostname=='127.0.0.1' and endpoint.port,'core_endpoint_refused')
 connection=peer.Connection(endpoint.hostname,endpoint.port,descriptor_path=config['peer_descriptor_path'],owner=config['expected_owner'],source=config['expected_source'],timeout=5)
 database=None;held=None
 try:
  connection.connect();identity=connection.binding.value;actor=identity['core'];pid=actor['pid']
  package=Path(actor['exe_path']).parent;service=peer.protected(package/'service.json');raw=service.read_bytes();runtime=json.loads(raw)
  require(runtime['owner_id']==identity['owner_id'] and runtime.get('authority_uid',runtime['uid'])==actor['uid'],'core_runtime_owner_changed')
  manifest_path=peer.protected(package/'manifest.json');manifest_raw=manifest_path.read_bytes();manifest=json.loads(manifest_raw)
  require(manifest['source_commit']==identity['source_commit'] and manifest['files']['server']==actor['exe_sha256'] and manifest['files']['service.json']==hashlib.sha256(raw).hexdigest(),'core_manifest_runtime_changed')
  home=Path(runtime['home']);require(home.is_absolute() and home.resolve(strict=True)==home,'core_home_alias')
  path=home/'data/core.sqlite3';inside=Path('/proc',str(pid),'root')/path.relative_to('/')
  meta,matching=database_identity(path,inside,Path('/proc',str(pid),'fd').iterdir(),actor['uid'])
  key=lambda info:(info.st_dev,info.st_ino)
  held=os.open(path,os.O_RDONLY|os.O_NOFOLLOW|os.O_CLOEXEC);require(key(os.fstat(held))==key(meta),'core_database_changed')
  database=sqlite3.connect('file:'+str(path)+'?mode=ro',uri=True,timeout=1);database.row_factory=sqlite3.Row
  database.execute('PRAGMA query_only=ON');database.execute('BEGIN')
  proof={'source':identity['source_commit'],'owner_id':identity['owner_id'],'core_pid':pid,'core_start':actor['start'],'core_uid':actor['uid'],'core_executable_sha256':actor['exe_sha256'],'package':str(package),'manifest_sha256':hashlib.sha256(manifest_raw).hexdigest(),'service_sha256':hashlib.sha256(raw).hexdigest(),'database':str(path),'database_device':meta.st_dev,'database_inode':meta.st_ino,'matching_core_fds':sorted(matching),'socket_peer_retained':True,'credentials_opened':False}
  yield database,proof
  require(key(path.stat())==key(meta)==key(inside.stat()) and service.read_bytes()==raw,'core_audit_selection_changed')
  connection.binding.verify(connection.sock)
 finally:
  if database is not None:database.rollback();database.close()
  if held is not None:os.close(held)
  connection.close()
