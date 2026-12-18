//! Publish the Postfix projection into a tracker-readable, private Maildir.
use super::{Binding, DispatchError};
use orkestr_v2_mail_reader::{envelope, mime, profile, MailFolder};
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

    pub fn deliver(&self, key: &str, raw: &[u8]) -> Result<String, DispatchError> {
        let (tmp, new) = self.directories()?;
        let rendered = reader_mime(raw, key);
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

fn reader_mime(raw: &[u8], key: &str) -> Vec<u8> {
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
    rendered.extend_from_slice(message.text.as_bytes());
    for link in &message.links {
        if !message.text.contains(link) && link.len() <= 2_048 {
            rendered.push(b'\n');
            rendered.extend_from_slice(link.as_bytes());
        }
    }
    rendered
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_mime_keeps_thread_identity_and_discards_attachment_and_auth_claim() {
        let raw = b"From: Sender <sender@example.test>\r\nSubject: Your application\r\n\
            Message-ID: <reply@example.test>\r\nIn-Reply-To: <sent@example.test>\r\n\
            Authentication-Results: mx.google.com; dkim=pass header.d=example.test\r\n\
            Content-Type: multipart/mixed; boundary=part\r\n\r\n\
            --part\r\nContent-Type: text/plain\r\n\r\nReader text\r\n\
            --part\r\nContent-Type: text/plain; name=sample.txt\r\n\r\nAttachment data\r\n--part--\r\n";
        let rendered = reader_mime(raw, "fixture");
        let message = envelope::parse(&rendered);
        assert_eq!(
            message.message_ref,
            envelope::message_ref("<reply@example.test>")
        );
        assert_eq!(
            message.reply_refs,
            [envelope::message_ref("<sent@example.test>")]
        );
        assert_eq!(message.text, "Reader text");
        assert_eq!(message.authserv, None);
        assert!(!String::from_utf8(rendered)
            .unwrap()
            .contains("Attachment data"));
    }
}
