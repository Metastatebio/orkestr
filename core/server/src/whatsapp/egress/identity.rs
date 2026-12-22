//! Output identities shared with the Python WhatsApp adapter.
//!
//! The adapter names every export with a UUIDv5 under a fixed namespace. Core
//! uses the same namespaces and names, so an output Core queues carries the
//! export ID the adapter would have written for the same source. The hard
//! switch compares those IDs to find outputs the adapter already exported.

use sha1::{Digest, Sha1};
use uuid::{Builder, Uuid};

/// RFC 4122 UUIDv5, byte-identical to Python's `uuid.uuid5(namespace, name)`.
pub fn uuid5(namespace: Uuid, name: &str) -> Uuid {
    let mut hash = Sha1::new();
    hash.update(namespace.as_bytes());
    hash.update(name.as_bytes());
    let digest = hash.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    Builder::from_sha1_bytes(bytes).into_uuid()
}

const fn ns(value: u128) -> Uuid {
    Uuid::from_u128(value)
}

/// `ledger.TIMER_NAMESPACE`: timer occurrence, ledger and digest parents.
pub const TIMER: Uuid = ns(0x0c6f7a52_5d8e_4b1f_9a3c_2e7d4b8f1a60);
/// `ledger.DIGEST_NAMESPACE`: digest replies (`worker.DIGEST_REPLY_NAMESPACE`).
pub const DIGEST: Uuid = ns(0x9b1e6a44_3c2d_4f8a_8d57_0a6c1e4b7f32);
/// `ledger.POST_NAMESPACE`: conversation post parents and replies.
pub const POST: Uuid = ns(0x3e8a1d5c_7b24_4f69_8c0e_5a9d2b6f4c17);
/// `ledger.WEB_NAMESPACE`: web mirror, web answer and web progress.
pub const WEB: Uuid = ns(0x7c2e9b14_6d3a_4f8e_a1b5_9e0d4c7f2a68);
/// `ledger.NOTICE_NAMESPACE`: refusal, continuation and status notices.
pub const NOTICE: Uuid = ns(0x5d0c3f7e_8a41_4c2b_9e6d_1b7f2a9c4e83);
/// `deep_updates.NAMESPACE`: long-run `Update:` lines and their group copies.
pub const DEEP_UPDATE: Uuid = ns(0x2b7d4e91_0c5a_4f36_9e18_7a3c6d2f8b04);
/// `first_response_store.FIRST_RESPONSE_NAMESPACE`: retired Quick replies.
pub const FIRST_RESPONSE: Uuid = ns(0xe1cc360c_9c08_4cc5_8798_817864e93f23);
/// `local_reply_mirror.NAMESPACE`: group copies of V1-local replies.
pub const LOCAL_REPLY: Uuid = ns(0x4f6c2d1a_9b7e_4c35_8e0a_6d2b9f1c7a54);
/// `switch_command.NAMESPACE`: `/help`, `/status`, `/model`, `/switch` replies.
pub const SWITCH_COMMAND: Uuid = ns(0x2a7c4e91_5b3d_4f08_9e6a_c1d2b3a4f5e6);
/// `goals_command.NAMESPACE`: `/goal`, `/task`, `/tasks` replies.
pub const GOALS_COMMAND: Uuid = ns(0xce72c1c6_a2a5_4db4_b00b_b6be84e7ffc1);
/// `caps_command.NAMESPACE`: `/caps` replies.
pub const CAPS_COMMAND: Uuid = ns(0xcc5f1c0c_39de_4e51_9699_a8f07b4f55c2);
/// `lanes_command.NAMESPACE`: `/lanes` replies.
pub const LANES_COMMAND: Uuid = ns(0x7d0f2b64_3c1a_4e55_9a8b_5e6f1c2d3a47);

/// Core-only namespace for answers keyed by the Core input message ID. The
/// adapter keys these exports by its own ledger row, which Core never sees.
pub const CORE_FINAL: Uuid = ns(0x6c1f0e2a_8d4b_4e57_9a31_2f7b5c8e0d94);

/// The pseudo timer parent ID the adapter lists for a post, web or status
/// output (`publicMessageId` is `v2timer-<id>`).
pub const TIMER_PREFIX: &str = "v2timer-";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid5_matches_python() {
        // python3 -c 'import uuid;print(uuid.uuid5(uuid.NAMESPACE_DNS,"python.org"))'
        assert_eq!(
            uuid5(uuid::Uuid::NAMESPACE_DNS, "python.org").to_string(),
            "886313e1-3b8a-5372-9b90-0c9aee199e5d"
        );
        assert_eq!(
            POST.to_string(),
            "3e8a1d5c-7b24-4f69-8c0e-5a9d2b6f4c17",
            "namespace literal"
        );
    }
}
