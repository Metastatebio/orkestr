//! Capability registration, scoped reads and catalogs.

pub(crate) mod app_links_http;
pub(crate) mod capability_read_http;
pub(crate) mod capability_registry_http;
#[cfg(target_os = "linux")]
pub mod capability_shadow_read;
pub mod google_registry_metadata;
pub(crate) mod intelligence_http;
pub(crate) mod local_files_http;
pub(crate) mod local_files_waiting_http;
pub(crate) mod memory_service;
pub(crate) mod sites_http;
pub(crate) mod workspace_files_http;
