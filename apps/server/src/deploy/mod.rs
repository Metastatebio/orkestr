//! Startup configuration, deployment identity and release control.

pub(crate) mod beta_config;
pub(crate) mod beta_discovery_http;
pub mod build_identity;
pub mod cut_release;
pub mod deploy_drain;
pub(crate) mod deploy_maintenance;
pub(crate) mod deployment_identity;
pub(crate) mod private_file;
pub(crate) mod release_interruption;
