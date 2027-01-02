//! WhatsApp chat identity and endpoints.

#[cfg(unix)]
pub mod automatic_reply_transport;
pub(crate) mod device_link;
pub mod egress;
pub(crate) mod group_profile_http;
pub mod ingress_peer;
pub mod leaf_link;
#[cfg(unix)]
pub mod listener;
pub(crate) mod presentation_http;
pub mod rendering;
#[cfg(unix)]
pub mod route;
pub mod tables;
pub mod whatsapp_chats;
pub(crate) mod whatsapp_chats_http;

#[cfg(test)]
mod adapter_routes_tests;
