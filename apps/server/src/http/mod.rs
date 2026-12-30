//! Router assembly, authentication and shared HTTP endpoints.

pub(crate) mod auth;
pub(crate) mod auth_limits;
pub(crate) mod credentials_http;
pub(crate) mod owner_password;
pub(crate) mod removed;
pub(crate) mod response_shaping;
pub mod restricted_http;
pub(crate) mod routes;
pub(crate) mod service_credentials;
pub(crate) mod static_ui;
pub(crate) mod vault_http;
