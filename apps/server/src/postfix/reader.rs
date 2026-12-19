//! Publish the Postfix projection into a tracker-readable, private Maildir.
use super::{Binding, DispatchError};
use orkestr_v2_mail_reader::{envelope, mime, profile, MailFolder};
use orkestr_v2_store_sqlite::postfix_mail::AttachmentPolicy;
use rustix::fs::{open, openat, renameat, unlinkat, AtFlags, Mode, OFlags};
use serde::Deserialize;
use std::fs::File;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RustInbox {
    mailbox_id: String,
    owner_id: String,
    profile: PathBuf,
    pub inbox: PathBuf,
}

impl RustInbox {
    pub fn matches(&self, binding: &Binding) -> bool {
        binding.route == "main"
            && binding.mailbox_id == self.mailbox_id
            && binding.owner_id == self.owner_id
    }

    pub fn verify(&self) -> Result<(), DispatchError> {
        self.directories().map(|_| ())
    }

    fn directories(&self) -> Result<(File, File), DispatchError> {
        let discovery = profile::DiscoveryEnv::from_process();
        if !profile::discover(&discovery)
            .iter()
            .any(|profile| profile.path == self.profile)
            || profile::sent_folders(&self.profile).is_empty()
            || !profile::inbox_folders(&self.profile, &[])
                .contains(&MailFolder::Maildir(self.inbox.clone()))
            || std::fs::canonicalize(&self.inbox)? != self.inbox
        {
            return Err(DispatchError::Configuration);
        }
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let inbox = private_directory(open(&self.inbox, flags, Mode::empty())?)?;
        let tmp = private_directory(openat(&inbox, "tmp", flags, Mode::empty())?)?;
        let new = private_directory(openat(&inbox, "new", flags, Mode::empty())?)?;
        Ok((tmp, new))
    }

    pub fn deliver(
        &self,
        key: &str,
        raw: &[u8],
        attachment_policy: AttachmentPolicy,
    ) -> Result<String, DispatchError> {
        let (tmp, new) = self.directories()?;
        let rendered = reader_mime(raw, key, attachment_policy);
        let temp_name = format!("postfix-{}", uuid::Uuid::new_v4());
        let published_name = format!("postfix-{key}");
        let mut file = File::from(openat(
            &tmp,
            temp_name.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        let mut publish = || -> Result<(), DispatchError> {
            file.write_all(&rendered)?;
            file.sync_all()?;
            // A retry after publication uses the same Maildir name. The
            // reader cursor and tracker deduplication see the same message.
            renameat(&tmp, temp_name.as_str(), &new, published_name.as_str())?;
            new.sync_all()?;
            tmp.sync_all()?;
            Ok(())
        };
        if let Err(error) = publish() {
            let _ = unlinkat(&tmp, temp_name.as_str(), AtFlags::empty());
            return Err(error);
        }

        let message = envelope::parse(&rendered);
        Ok(serde_json::json!({
            "messageRef": message.message_ref,
            "dateMs": message.date_ms,
            "from": message.from_addr.chars().filter(|c| !c.is_control()).take(500).collect::<String>(),
            "subject": message.subject.chars().filter(|c| !c.is_control()).collect::<String>(),
        })
        .to_string())
    }
}

fn private_directory(fd: rustix::fd::OwnedFd) -> Result<File, DispatchError> {
    let file = File::from(fd);
    let meta = file.metadata()?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(DispatchError::Configuration);
    }
    Ok(file)
}

impl From<rustix::io::Errno> for DispatchError {
    fn from(error: rustix::io::Errno) -> Self {
        std::io::Error::from(error).into()
    }
}

fn reader_mime(raw: &[u8], key: &str, attachment_policy: AttachmentPolicy) -> Vec<u8> {
    let message = envelope::parse(raw);
    let (headers, _) = mime::split(raw);
    let mut rendered = Vec::new();
    // Keep only fields interpreted by the tracker. Postfix ingress has no
    // configured trust in authentication headers carried by the sender.
    for name in [
        "From",
        "To",
        "Cc",
        "Date",
        "Subject",
        "Message-ID",
        "In-Reply-To",
        "References",
    ] {
        if let Some(value) = headers.get(name).filter(|value| !value.trim().is_empty()) {
            let value: String = value
                .chars()
                .filter(|c| !c.is_control())
                .take(2_048)
                .collect();
            writeln!(rendered, "{name}: {value}").expect("writing to memory");
        }
    }
    if headers
        .get("Message-ID")
        .is_none_or(|id| id.trim().is_empty())
    {
        writeln!(rendered, "Message-ID: <{key}@postfix.invalid>").expect("writing to memory");
    }
    if message.list_unsubscribe {
        rendered.extend_from_slice(b"List-Unsubscribe: \n");
    }
    if message.bulk {
        rendered.extend_from_slice(b"Precedence: bulk\n");
    }
    rendered.extend_from_slice(b"Content-Type: text/plain; charset=utf-8\n\n");
    // Legacy inspection identifies attachments for custody but returns no part
    // identities. With quarantine in force, publish headers only.
    if attachment_policy == AttachmentPolicy::None {
        rendered.extend_from_slice(message.text.as_bytes());
        for link in &message.links {
            if !message.text.contains(link) && link.len() <= 2_048 {
                rendered.push(b'\n');
                rendered.extend_from_slice(link.as_bytes());
            }
        }
    }
    rendered
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quarantined_mime_keeps_thread_identity_and_discards_body_and_auth_claim() {
        let raw = b"From: Sender <sender@example.test>\r\nSubject: Your application\r\n\
            Message-ID: <reply@example.test>\r\nIn-Reply-To: <sent@example.test>\r\n\
            Authentication-Results: mx.google.com; dkim=pass header.d=example.test\r\n\
            Content-Type: multipart/mixed; boundary=part\r\n\r\n\
            --part\r\nContent-Type: text/plain\r\n\r\nReader text\r\n\
            --part\r\nContent-Type: text/plain; name=sample.txt\r\n\r\nAttachment data\r\n--part--\r\n";
        let rendered = reader_mime(raw, "fixture", AttachmentPolicy::Quarantined);
        let message = envelope::parse(&rendered);
        assert_eq!(
            message.message_ref,
            envelope::message_ref("<reply@example.test>")
        );
        assert_eq!(
            message.reply_refs,
            [envelope::message_ref("<sent@example.test>")]
        );
        assert!(message.text.is_empty());
        assert_eq!(message.authserv, None);
        assert!(!String::from_utf8(rendered)
            .unwrap()
            .contains("Attachment data"));
    }

    #[test]
    fn custody_quarantine_blocks_body_and_links_when_parsers_disagree() {
        let raw = b"From: sender@example.test\r\nSubject: Fixture\r\nMIME-Version: 1.0\r\n\
            Content-Type: text/plain\r\nContent-Disposition: attachment (fixture)\r\n\r\n\
            Synthetic attachment https://attachment.test/private";
        assert!(!envelope::parse(raw).text.is_empty());
        assert!(!envelope::parse(raw).links.is_empty());
        let rendered = reader_mime(raw, "fixture", AttachmentPolicy::Quarantined);
        let message = envelope::parse(&rendered);
        assert_eq!(message.subject, "Fixture");
        assert!(message.text.is_empty());
        assert!(message.links.is_empty());
    }

    #[test]
    fn mail_without_attachments_preserves_reader_text_and_links() {
        let raw =
            b"From: sender@example.test\r\nSubject: Fixture\r\nContent-Type: text/html\r\n\r\n\
            <a href=\"https://example.test/reply\">Reply here</a>";
        let rendered = reader_mime(raw, "fixture", AttachmentPolicy::None);
        let message = envelope::parse(&rendered);
        assert!(message.text.contains("Reply here"));
        assert_eq!(message.links, ["https://example.test/reply"]);
    }
}
