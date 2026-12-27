//! Task center, thread asks and worker operations.

pub(crate) mod accepted_results_http;
pub(crate) mod reserved_pool;
pub(crate) mod task_center_enrollment_http;
pub(crate) mod task_center_http;
#[cfg(test)]
mod task_center_http_tests;
pub(crate) mod thread_asks_http;
pub(crate) mod worker_discovery;
pub mod worker_execution;
pub mod worker_tasks;
