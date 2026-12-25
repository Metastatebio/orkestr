//! Copies of stored files that agents open, written one after another.
//!
//! The stored object is sealed for the owner's browsers, so only the bytes in
//! memory can make a copy. A copy therefore stays queued until it is written.
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::oneshot;

/// Resolves after the first try of one copy.
pub type CopyTried = oneshot::Receiver<()>;

const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_LAST: Duration = Duration::from_secs(60);
/// Failed copies kept in memory for another try, like the files one binding
/// can have staged.
const FAILED_BYTES: usize = super::media::STAGED_BYTES as usize;

struct Job {
    path: PathBuf,
    size: usize,
    write: Box<dyn Fn() -> bool + Send>,
    tried: Option<oneshot::Sender<()>>,
}

#[derive(Default)]
struct Queue {
    waiting: VecDeque<Job>,
    failed: VecDeque<Job>,
    current: Option<PathBuf>,
    running: bool,
}

#[derive(Clone, Default)]
pub(crate) struct AgentCopies(Arc<(Mutex<Queue>, Condvar)>);

impl AgentCopies {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.0 .0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queue one copy of `size` bytes. `write` holds them until it succeeds.
    pub(super) fn push(
        &self,
        path: PathBuf,
        size: usize,
        write: impl Fn() -> bool + Send + 'static,
    ) -> CopyTried {
        let (tried, first) = oneshot::channel();
        let mut queue = self.queue();
        queue.waiting.push_back(Job {
            path,
            size,
            write: Box::new(write),
            tried: Some(tried),
        });
        if !queue.running {
            // A thread of its own: a hanging disk must not hold up a shutdown.
            let copies = self.clone();
            queue.running = std::thread::Builder::new()
                .name("agent-copies".into())
                .spawn(move || copies.run())
                .is_ok();
            if !queue.running {
                eprintln!("ALERT whatsapp_attachment_copy_failed");
            }
        }
        self.0 .1.notify_one();
        first
    }

    /// The copy at `path` is still to be written.
    pub(super) fn pending(&self, path: &Path) -> bool {
        let queue = self.queue();
        queue.current.as_deref() == Some(path)
            || queue
                .waiting
                .iter()
                .chain(&queue.failed)
                .any(|job| job.path == path)
    }

    fn run(&self) {
        let mut delay = RETRY_FIRST;
        while let Some(mut job) = self.next(&mut delay) {
            let written = (job.write)();
            let mut queue = self.queue();
            queue.current = None;
            let first = job.tried.take();
            if written {
                delay = RETRY_FIRST;
            } else {
                if first.is_some() {
                    eprintln!("ALERT whatsapp_attachment_copy_failed");
                }
                queue.failed.push_back(job);
                while queue.failed.iter().map(|job| job.size).sum::<usize>() > FAILED_BYTES {
                    queue.failed.pop_front();
                    eprintln!("ALERT whatsapp_attachment_copy_dropped");
                }
            }
            drop(queue);
            if let Some(first) = first {
                let _ = first.send(());
            }
        }
    }

    /// The next copy to write: new ones first, then the failed ones after a
    /// pause. `None` ends the thread.
    fn next(&self, delay: &mut Duration) -> Option<Job> {
        let mut queue = self.queue();
        loop {
            if let Some(job) = queue.waiting.pop_front() {
                queue.current = Some(job.path.clone());
                return Some(job);
            }
            if queue.failed.is_empty() {
                queue.running = false;
                return None;
            }
            let (guard, pause) = self
                .0
                 .1
                .wait_timeout(queue, *delay)
                .unwrap_or_else(PoisonError::into_inner);
            queue = guard;
            if pause.timed_out() {
                *delay = (*delay * 2).min(RETRY_LAST);
                let failed = std::mem::take(&mut queue.failed);
                queue.waiting.extend(failed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    #[tokio::test]
    async fn copies_wait_behind_a_hanging_one_and_a_failed_one_is_repeated() {
        let copies = AgentCopies::default();
        let (release, hang) = mpsc::channel::<()>();
        let hanging = copies.push("/a".into(), 1, move || hang.recv().is_ok());
        let tries = Arc::new(AtomicUsize::new(0));
        let count = tries.clone();
        let failing = copies.push("/b".into(), 1, move || {
            count.fetch_add(1, Ordering::SeqCst) > 0
        });
        assert!(copies.pending(Path::new("/a")) && copies.pending(Path::new("/b")));
        assert_eq!(tries.load(Ordering::SeqCst), 0);
        release.send(()).unwrap();
        hanging.await.unwrap();
        failing.await.unwrap();
        // The first try failed. The copy stays announced until it is written.
        while copies.pending(Path::new("/b")) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(tries.load(Ordering::SeqCst), 2);
        assert!(!copies.pending(Path::new("/a")));
    }
}
