//! Native execution and attached process custody.

pub mod claude_execution;
pub(crate) mod delegated_process;
pub(crate) mod native_attach;
pub(crate) mod native_attach_http;
pub mod offline_python;
pub mod owned_children;
pub(crate) mod workspace_exec;
