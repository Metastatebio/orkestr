//! Shared limits, cancellation and output of owned Worker commands.
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerSandboxError {
    Unsupported,
    InvalidConfig,
    InvalidInput,
    Busy,
    Io,
    Timeout,
    OutputLimit,
    Cancelled,
}
pub type WorkerSandboxResult<T> = Result<T, WorkerSandboxError>;

#[derive(Clone, Default)]
pub struct WorkerCancellation(Arc<AtomicBool>);
impl WorkerCancellation {
    /// Trusted control only; a caller must persist its required cancellation first.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }
    /// Trusted reapers may observe cancellation without acquiring authority.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled()
    }
    pub(crate) fn cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct WorkerLimits {
    pub timeout: Duration,
    pub max_output_bytes: usize,
}

/// Bounded untrusted bytes. Neither exit zero nor output is a task-acceptance grant.
pub struct WorkerOutput {
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}
