//! One real owned child that hands over its input pipe and records every byte.
use super::{delivery_fixture::Core, *};
use orkestr_v2_application::runtime::ProviderAdmission;
use orkestr_v2_store_sqlite::{ConsumedProviderDispatch, Store};

const READER: &str = r#"import os,socket,array
s=socket.socket(fileno=3)
r,w=os.pipe()
s.sendmsg([b'provider-stdin-v1'],[(socket.SOL_SOCKET,socket.SCM_RIGHTS,array.array('i',[w]))])
os.close(w);s.close()
with open('native-bytes','wb',buffering=0) as audit:
 while True:
  data=os.read(r,4096)
  if not data: break
  audit.write(data)
"#;

struct DurableFence(Store, ProviderAdmission);
impl DispatchFence for DurableFence {
    fn dispatch(
        &self,
        _: &ExecutionScope,
        action: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.0
            .with_execution_fence(&self.1, action)
            .map_err(|_| Error::Revoked)?
    }
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

pub(super) struct Reader {
    pub scope: ExecutionScope,
    pub child: OwnedChild,
    authority: Authority,
    audit: PathBuf,
}

impl Reader {
    pub(super) async fn spawn(core: &Core, dispatch: &ConsumedProviderDispatch) -> Self {
        let original = dispatch.provider();
        for name in ["workspace", "home", "tmp"] {
            fs::create_dir(core.root.join(name)).unwrap();
        }
        let scope = ExecutionScope::new(
            dispatch.namespace(),
            dispatch.incarnation_id(),
            &original.run.owner_id.to_string(),
            &original.run.session_id.to_string(),
            &original.run.run_id.to_string(),
            original.run.dispatch_fence,
        )
        .unwrap();
        let fence = DurableFence(core.bound.clone(), original.clone());
        let authority = Authority::new(scope.clone(), Arc::new(fence), 1).unwrap();
        let dirs = ChildDirectories::new(
            &core.root.join("workspace"),
            &core.root.join("home"),
            &core.root.join("tmp"),
        )
        .unwrap();
        let process = core
            .bound
            .with_execution_fence(original, || {
                super::super::process::Process::spawn_config_mode(
                    Path::new("/usr/bin/python3"),
                    &[OsString::from("-c"), OsString::from(READER)],
                    &dirs,
                    TransportBounds::default(),
                    &authority.shared.active,
                    &authority.shared.reaper,
                    true,
                    None,
                )
            })
            .unwrap()
            .unwrap();
        authority
            .shared
            .state
            .lock()
            .unwrap()
            .children
            .insert(1, Arc::downgrade(&process));
        let child = OwnedChild {
            shared: authority.shared.clone(),
            process,
        };
        until("synthetic FD handoff timeout", || {
            let mut live = child.process.live.lock().unwrap();
            let writer = live.handoff.as_mut().unwrap().receive().unwrap();
            let received = writer.is_some();
            if received {
                live.provider_writer = writer;
            }
            received
        })
        .await;
        Self {
            scope,
            child,
            authority,
            audit: core.root.join("workspace/native-bytes"),
        }
    }

    pub(super) async fn received(&self, count: usize) {
        until("native bytes not observed", || {
            fs::metadata(&self.audit).map(|m| m.len()).unwrap_or(0) == count as u64
        })
        .await;
    }

    /// Ends and reaps the child, then returns every byte it ever received.
    pub(super) async fn finish(self) -> Vec<u8> {
        self.authority.revoke().unwrap();
        until("owned native reader not reaped", || {
            self.authority.shared.active.load(Ordering::Acquire) == 0
        })
        .await;
        fs::read(&self.audit).unwrap_or_default()
    }
}
