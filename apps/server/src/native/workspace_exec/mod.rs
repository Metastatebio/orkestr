//! The start check of the workspace command settings. No agent can start a
//! workspace command, but a host whose files name this setting must stay valid,
//! so a window still checks it and settles old job records.
mod jobs;

use crate::beta_config::workspace_exec_trusted::TrustedConfig;
use orkestr_runtime::workspace_exec::{profile::TrustedProfile, WorkspaceExecSandbox};
use std::path::Path;

/// Commands run by the server's own sandbox.
pub(crate) fn check(
    cgroup_root: &Path,
    toolchain_root: &Path,
    trusted: Option<TrustedProfile>,
    jobs_directory: &Path,
) -> Result<(), &'static str> {
    let sandbox = match trusted {
        Some(trusted) => {
            if trusted.max_jobs > 0 {
                jobs::settle(jobs_directory)?;
            }
            WorkspaceExecSandbox::configured_trusted(cgroup_root, toolchain_root, trusted)
        }
        None => WorkspaceExecSandbox::configured(cgroup_root, toolchain_root),
    };
    sandbox
        .map(drop)
        .map_err(|_| "workspace command sandbox unavailable")
}

/// Commands run by the root manager.
pub(crate) fn check_managed(
    trusted: &TrustedConfig,
    jobs_directory: &Path,
) -> Result<(), &'static str> {
    trusted.validate_managed_runtime()?;
    if trusted.max_jobs.unwrap_or(1) > 0 {
        jobs::settle(jobs_directory)?;
    }
    Ok(())
}
