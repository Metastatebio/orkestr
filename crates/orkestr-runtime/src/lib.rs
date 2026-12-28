//! Runtime protocols and capability-consuming process transport.
pub mod ports;
pub mod supervisor;

pub mod broker;
pub mod capacity_fallback;
pub mod claude_rpc;
pub mod codex_rpc;
pub mod containment;
pub mod execution;
pub mod provider_access;
pub mod store_diagnostics;
pub mod worker_sandbox;
pub mod workspace_exec;

mod agent_plan;
mod setup_diagnostics;
