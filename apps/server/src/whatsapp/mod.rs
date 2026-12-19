//! WhatsApp chat identity and endpoints.

#[cfg(unix)]
pub mod automatic_reply_transport;
pub mod egress;
pub mod ingress_peer;
pub mod rendering;
pub mod whatsapp_chats;
pub(crate) mod whatsapp_chats_http;

#[cfg(test)]
mod adapter_routes_tests;
