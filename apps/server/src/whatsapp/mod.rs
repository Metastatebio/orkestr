//! WhatsApp chat identity and endpoints.

#[cfg(unix)]
pub mod automatic_reply_transport;
pub mod whatsapp_chats;
pub(crate) mod whatsapp_chats_http;
