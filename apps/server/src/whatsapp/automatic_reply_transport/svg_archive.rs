//! SVG reply files as ZIP documents.
//!
//! WhatsApp Web refuses an SVG upload, also when it is sent as a document, so
//! an SVG or SVGZ file goes as `<name>.zip` with the unchanged file inside.
//! The archive is one stored entry with a fixed date: the same name and bytes
//! always give the same archive, so Core builds it again for a replay or a
//! read and checks it against the digest recorded with the send.

use orkestr_v2_contracts::AttachmentReference;

pub(super) const MEDIA_TYPE: &str = "application/zip";
/// The local header, central header and end record without the entry name.
const RECORDS: u64 = 30 + 46 + 22;

/// WhatsApp Web refuses this file, by its media type or its extension.
pub(super) fn needed(item: &AttachmentReference) -> bool {
    let extension = std::path::Path::new(&item.filename).extension();
    item.media_type.eq_ignore_ascii_case("image/svg+xml")
        || extension.is_some_and(|value| {
            value.eq_ignore_ascii_case("svg") || value.eq_ignore_ascii_case("svgz")
        })
}

/// `name` as the entry, safe to extract on any system: no path separator, no
/// character Windows refuses and no Windows device name (`NUL.svg`).
fn entry_name(name: &str) -> String {
    let entry: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let stem = entry.split('.').next().unwrap_or_default();
    let stem = stem.trim_end().to_uppercase();
    let numbered = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|port| {
            let mut port = port.chars();
            matches!(port.next(), Some('0'..='9' | '¹' | '²' | '³')) && port.next().is_none()
        });
    if numbered || matches!(&*stem, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
        return format!("_{entry}");
    }
    entry
}

/// Bytes the archive adds to a file named `name`.
pub(super) fn overhead(name: &str) -> u64 {
    RECORDS + 2 * entry_name(name).len() as u64
}

/// The bytes WhatsApp receives for `item`; limits apply to this size.
pub(crate) fn sent_length(item: &AttachmentReference) -> u64 {
    let added = if needed(item) {
        overhead(&item.filename)
    } else {
        0
    };
    item.byte_length.saturating_add(added)
}

/// A ZIP archive with `data` stored as `name`. Core's file limit (64 MiB)
/// keeps every field within ZIP32.
pub(super) fn archive(name: &str, data: &[u8]) -> Vec<u8> {
    let entry = entry_name(name);
    let mut crc = flate2::Crc::new();
    crc.update(data);
    let size = (data.len() as u32).to_le_bytes();

    // The fields both headers share: version 2.0, UTF-8 name, stored,
    // 1980-01-01 00:00, checksum, both sizes, name length and no extra field.
    let mut shared = Vec::with_capacity(26);
    for value in [20u16, 1 << 11, 0, 0, 0x21] {
        shared.extend(value.to_le_bytes());
    }
    shared.extend(crc.sum().to_le_bytes());
    shared.extend(size);
    shared.extend(size);
    shared.extend((entry.len() as u16).to_le_bytes());
    shared.extend([0; 2]);

    let mut zip = Vec::with_capacity(data.len() + overhead(name) as usize);
    zip.extend(b"PK\x03\x04");
    zip.extend(&shared);
    zip.extend(entry.as_bytes());
    zip.extend(data);
    let central = zip.len() as u32;
    zip.extend(b"PK\x01\x02");
    zip.extend(20u16.to_le_bytes());
    zip.extend(&shared);
    // Comment length, disk, attributes and the local header's offset: all 0.
    zip.extend([0; 14]);
    zip.extend(entry.as_bytes());
    let central_size = zip.len() as u32 - central;
    zip.extend(b"PK\x05\x06");
    zip.extend([0, 0, 0, 0, 1, 0, 1, 0]);
    zip.extend(central_size.to_le_bytes());
    zip.extend(central.to_le_bytes());
    zip.extend([0; 2]);
    zip
}

#[cfg(test)]
mod tests {
    use super::*;
    use orkestr_v2_contracts::AttachmentState;

    fn item(filename: &str, media_type: &str, byte_length: u64) -> AttachmentReference {
        AttachmentReference {
            reference_id: uuid::Uuid::from_u128(1),
            message_id: None,
            filename: filename.into(),
            media_type: media_type.into(),
            byte_length,
            sha256: "a".repeat(64),
            state: AttachmentState::Available,
        }
    }

    #[test]
    fn only_svg_types_and_extensions_are_archived() {
        for (name, media_type) in [
            ("chart.svg", "application/octet-stream"),
            ("ölçüm.SVG", "text/xml"),
            ("chart.svgz", "application/gzip"),
            ("chart", "image/svg+xml"),
        ] {
            assert!(needed(&item(name, media_type, 10)), "{name}");
            let expected = archive(name, &[7; 10]).len() as u64;
            assert_eq!(sent_length(&item(name, media_type, 10)), expected);
        }
        for (name, media_type) in [
            ("report.pdf", "application/pdf"),
            ("chart.png", "image/png"),
            ("chart.svg.zip", "application/zip"),
            ("svg", "application/octet-stream"),
        ] {
            assert!(!needed(&item(name, media_type, 10)), "{name}");
            assert_eq!(sent_length(&item(name, media_type, 10)), 10);
        }
    }

    #[test]
    fn the_archive_is_one_stored_entry_with_fixed_bytes() {
        let zip = archive("a:b.svg", b"<svg/>");
        // The digest of the archive an independent ZIP reader accepted.
        assert_eq!(
            format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(&zip)),
            "cae423c00300d299cac8dfd1db07b0f097dcb26acec40df9c754f9bf1d477a8d"
        );
        assert_eq!(zip.len() as u64, 6 + overhead("a:b.svg"));
        assert_eq!(&zip[..4], b"PK\x03\x04");
        assert_eq!(&zip[30..43], b"a_b.svg<svg/>");
        for (name, entry) in [
            ("../x.svg", ".._x.svg"),
            ("C:\\x.svg", "C__x.svg"),
            ("a\nb.svg", "a_b.svg"),
            ("NUL.svg", "_NUL.svg"),
            ("con .tar.svg", "_con .tar.svg"),
            ("com1.svgz", "_com1.svgz"),
            ("LPT².svg", "_LPT².svg"),
            ("com10.svg", "com10.svg"),
            ("null.svg", "null.svg"),
        ] {
            let zip = archive(name, b"<svg/>");
            assert_eq!(&zip[30..30 + entry.len()], entry.as_bytes(), "{name}");
            assert_eq!(zip.len() as u64, 6 + overhead(name), "{name}");
        }
    }
}
