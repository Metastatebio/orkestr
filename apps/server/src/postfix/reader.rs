//! Publish the Postfix projection into a tracker-readable, private Maildir.
use super::DispatchError;
use orkestr_v2_mail_reader::{envelope, mime, profile, MailFolder};
use orkestr_v2_store_sqlite::postfix_mail::AttachmentPolicy;
use rustix::fs::{open, openat, renameat_with, unlinkat, AtFlags, Dir, Mode, OFlags, RenameFlags};
use rustix::io::Errno;
use serde::Deserialize;
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RustInbox {
    pub mailbox_id: String,
    pub owner_id: String,
    profile: PathBuf,
    pub inbox: PathBuf,
    pub raw: PathBuf,
}

impl RustInbox {
    pub fn verify(&self, discovery: &profile::DiscoveryEnv) -> Result<(), DispatchError> {
        self.archive_directory()?.open_cur()?;
        self.directories(discovery)?.open_cur().map(|_| ())
    }

    fn archive_directory(&self) -> Result<Maildir, DispatchError> {
        if !self.raw.is_absolute()
            || self.raw.starts_with(&self.profile)
            || std::fs::canonicalize(&self.raw)? != self.raw
        {
            return Err(DispatchError::Configuration);
        }
        Maildir::open(&self.raw)
    }

    pub fn archive(&self, key: &str, raw: &[u8]) -> Result<(), DispatchError> {
        self.archive_directory()?
            .publish(&format!("postfix-{key}"), raw)
    }

    fn directories(&self, discovery: &profile::DiscoveryEnv) -> Result<Maildir, DispatchError> {
        if !profile::discover(discovery)
            .iter()
            .any(|profile| profile.path == self.profile)
            || profile::sent_folders(&self.profile).is_empty()
            || !profile::inbox_folders(&self.profile, &[])
                .contains(&MailFolder::Maildir(self.inbox.clone()))
            || std::fs::canonicalize(&self.inbox)? != self.inbox
        {
            return Err(DispatchError::Configuration);
        }
        Maildir::open(&self.inbox)
    }

    pub fn deliver(
        &self,
        discovery: &profile::DiscoveryEnv,
        key: &str,
        raw: &[u8],
        attachment_policy: AttachmentPolicy,
    ) -> Result<String, DispatchError> {
        let maildir = self.directories(discovery)?;
        let rendered = reader_mime(raw, key, attachment_policy);
        maildir.publish(&format!("postfix-{key}"), &rendered)?;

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

struct Maildir {
    inbox: File,
    tmp: File,
    new: File,
}

const OPEN_DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const READ_PUBLICATION: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);

impl Maildir {
    fn open(path: &std::path::Path) -> Result<Self, DispatchError> {
        let inbox = private_directory(open(path, OPEN_DIRECTORY, Mode::empty())?)?;
        let tmp = private_directory(openat(&inbox, "tmp", OPEN_DIRECTORY, Mode::empty())?)?;
        let new = private_directory(openat(&inbox, "new", OPEN_DIRECTORY, Mode::empty())?)?;
        Ok(Self { inbox, tmp, new })
    }

    fn open_cur(&self) -> Result<Option<File>, DispatchError> {
        match openat(&self.inbox, "cur", OPEN_DIRECTORY, Mode::empty()) {
            Ok(fd) => private_directory(fd).map(Some),
            // Provisioning initially creates Inbox, tmp and new.
            Err(Errno::NOENT) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn publish(&self, name: &str, rendered: &[u8]) -> Result<(), DispatchError> {
        // The Postfix service serializes deliveries. Check new first so an entry
        // renamed to cur by the reader is found at one location or the other.
        let in_new = self.reconcile_new(name, rendered)?;
        let cur = self.open_cur()?;
        let in_cur = match &cur {
            Some(dir) => Self::reconcile_cur(dir, name, rendered)?,
            None => false,
        };
        if in_new || in_cur {
            return self.sync_publication(cur.as_ref());
        }
        let staging = format!("postfix-{}", uuid::Uuid::new_v4());
        let mut file = File::from(openat(
            &self.tmp,
            staging.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        let mut publish = || -> Result<(), DispatchError> {
            file.write_all(rendered)?;
            file.sync_all()?;
            renameat_with(
                &self.tmp,
                staging.as_str(),
                &self.new,
                name,
                RenameFlags::NOREPLACE,
            )?;
            self.sync_publication(cur.as_ref())
        };
        let result = publish();
        if result.is_err() {
            let _ = unlinkat(&self.tmp, staging.as_str(), AtFlags::empty());
        }
        result
    }

    fn reconcile_new(&self, name: &str, rendered: &[u8]) -> Result<bool, DispatchError> {
        match openat(&self.new, name, READ_PUBLICATION, Mode::empty()) {
            Ok(fd) => verify_publication(File::from(fd), rendered).map(|()| true),
            Err(Errno::NOENT) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn reconcile_cur(cur: &File, name: &str, rendered: &[u8]) -> Result<bool, DispatchError> {
        let before = cur.metadata()?;
        let mut matched = None;
        for entry in Dir::read_from(cur)? {
            let entry = entry?;
            let filename = entry.file_name();
            let Some(suffix) = filename.to_bytes().strip_prefix(name.as_bytes()) else {
                continue;
            };
            if !(suffix.is_empty() || suffix.starts_with(b":2,") || suffix.starts_with(b"!2,")) {
                continue;
            }
            if matched.is_some() {
                return Err(DispatchError::Configuration);
            }
            matched = Some(filename.to_owned());
        }
        if let Some(filename) = &matched {
            let fd = openat(cur, filename.as_c_str(), READ_PUBLICATION, Mode::empty())?;
            verify_publication(File::from(fd), rendered)?;
        }
        let after = cur.metadata()?;
        // A flag rename during enumeration can move an entry past the cursor.
        // Keep custody pending when the scan cannot account for every match.
        if before.modified()? != after.modified()?
            || (before.ctime(), before.ctime_nsec()) != (after.ctime(), after.ctime_nsec())
        {
            return Err(DispatchError::Configuration);
        }
        Ok(matched.is_some())
    }

    fn sync_publication(&self, cur: Option<&File>) -> Result<(), DispatchError> {
        self.new.sync_all()?;
        if let Some(cur) = cur {
            cur.sync_all()?;
        }
        self.tmp.sync_all()?;
        Ok(())
    }
}

fn verify_publication(file: File, rendered: &[u8]) -> Result<(), DispatchError> {
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || meta.len() != rendered.len() as u64
    {
        return Err(DispatchError::Configuration);
    }
    let mut stored = Vec::with_capacity(rendered.len());
    file.take(meta.len() + 1).read_to_end(&mut stored)?;
    if stored != rendered {
        return Err(DispatchError::Configuration);
    }
    Ok(())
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
    // Keep attachments in the private raw archive. The tracker sees headers only
    // when quarantine applies.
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
    use std::fs::{self, DirBuilder};
    use std::os::unix::fs::DirBuilderExt;

    const SYNTHETIC_MAIL: &[u8] = b"Subject: First\n\nMessage";

    struct ProvisionedInbox {
        discovery: profile::DiscoveryEnv,
        route: RustInbox,
        root: PathBuf,
    }

    impl ProvisionedInbox {
        fn new() -> Self {
            let root = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("postfix-profile-{}", uuid::Uuid::new_v4()));
            let profile = root.join(".thunderbird/fixture");
            let account = profile.join("Mail/local");
            let inbox = account.join("Inbox");
            for path in [
                inbox.join("tmp"),
                inbox.join("new"),
                root.join("raw/tmp"),
                root.join("raw/new"),
            ] {
                DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(path)
                    .unwrap();
            }
            fs::write(account.join("Sent"), b"").unwrap();
            fs::write(
                root.join(".thunderbird/profiles.ini"),
                "[Profile0]\nName=fixture\nIsRelative=1\nPath=fixture\nDefault=1\n",
            )
            .unwrap();
            Self {
                discovery: profile::DiscoveryEnv {
                    os: profile::Os::Linux,
                    home: Some(root.clone()),
                    appdata: None,
                },
                route: RustInbox {
                    mailbox_id: "synthetic-mailbox".into(),
                    owner_id: "synthetic-owner".into(),
                    profile,
                    inbox,
                    raw: root.join("raw"),
                },
                root,
            }
        }

        fn deliver(&self) -> Result<String, DispatchError> {
            self.route.deliver(
                &self.discovery,
                "fixture",
                SYNTHETIC_MAIL,
                AttachmentPolicy::None,
            )
        }
    }

    impl Drop for ProvisionedInbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn verifies_and_delivers_to_an_inbox_provisioned_without_cur() {
        let fixture = ProvisionedInbox::new();
        fixture.route.verify(&fixture.discovery).unwrap();
        let first = fixture.deliver().unwrap();
        let inbox = &fixture.route.inbox;
        let published = inbox.join("new/postfix-fixture");
        let original = published.metadata().unwrap().ino();
        assert_eq!(fixture.deliver().unwrap(), first);
        assert_eq!(published.metadata().unwrap().ino(), original);
        assert_eq!(
            fs::read(published).unwrap(),
            reader_mime(SYNTHETIC_MAIL, "fixture", AttachmentPolicy::None)
        );
        assert!(!inbox.join("cur").exists());
        assert_eq!(fs::read_dir(inbox.join("tmp")).unwrap().count(), 0);
    }

    #[test]
    fn retry_rejects_conflicting_cur_bytes_even_when_new_matches() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = ProvisionedInbox::new();
        let inbox = &fixture.route.inbox;
        let cur = inbox.join("cur");
        DirBuilder::new().mode(0o700).create(&cur).unwrap();
        fixture.route.verify(&fixture.discovery).unwrap();
        let first = fixture.deliver().unwrap();
        let published = inbox.join("new/postfix-fixture");
        let matching = fs::read(&published).unwrap();
        let current = cur.join("postfix-fixture:2,S");
        fs::copy(&published, &current).unwrap();
        assert_eq!(fixture.deliver().unwrap(), first);

        let mut conflicting = matching.clone();
        *conflicting.last_mut().unwrap() ^= 1;
        fs::write(&current, &conflicting).unwrap();
        assert!(matches!(
            fixture.deliver(),
            Err(DispatchError::Configuration)
        ));
        assert_eq!(fs::read(&published).unwrap(), matching);
        assert_eq!(fs::read(&current).unwrap(), conflicting);
        assert_eq!(fs::read_dir(inbox.join("tmp")).unwrap().count(), 0);

        fs::set_permissions(&cur, fs::Permissions::from_mode(0o750)).unwrap();
        assert!(matches!(
            fixture.route.verify(&fixture.discovery),
            Err(DispatchError::Configuration)
        ));
    }

    #[test]
    fn retry_reuses_the_original_maildir_publication_and_refuses_a_conflict() {
        let root = std::env::temp_dir().join(format!("postfix-maildir-{}", uuid::Uuid::new_v4()));
        let tmp = root.join("tmp");
        let new = root.join("new");
        let cur = root.join("cur");
        let maildir = test_maildir(&tmp, &new, &cur);
        let published = new.join("postfix-fixture");
        let message = b"Subject: First\n\nMessage";

        maildir.publish("postfix-fixture", message).unwrap();
        let original = published.metadata().unwrap();
        maildir.publish("postfix-fixture", message).unwrap();
        assert_eq!(published.metadata().unwrap().ino(), original.ino());

        let conflict = b"Subject: Other\n\nMessage";
        assert_eq!(message.len(), conflict.len());
        assert!(matches!(
            maildir.publish("postfix-fixture", conflict),
            Err(DispatchError::Configuration)
        ));
        assert_eq!(std::fs::read(&published).unwrap(), message);
        assert_eq!(published.metadata().unwrap().ino(), original.ino());
        assert_eq!(std::fs::read_dir(&tmp).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(&new).unwrap().count(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn retry_reuses_a_publication_moved_to_cur_with_flags() {
        let root = std::env::temp_dir().join(format!("postfix-maildir-{}", uuid::Uuid::new_v4()));
        let tmp = root.join("tmp");
        let new = root.join("new");
        let cur = root.join("cur");
        let maildir = test_maildir(&tmp, &new, &cur);
        let message = b"Subject: First\n\nMessage";
        let name = "postfix-fixture";
        let current = cur.join("postfix-fixture:2,S");

        maildir.publish(name, message).unwrap();
        let original = new.join(name).metadata().unwrap();
        std::fs::rename(new.join(name), &current).unwrap();
        maildir.publish(name, message).unwrap();

        assert_eq!(std::fs::read_dir(&new).unwrap().count(), 0);
        assert_eq!(current.metadata().unwrap().ino(), original.ino());
        assert_eq!(std::fs::read(&current).unwrap(), message);
        assert!(matches!(
            maildir.publish(name, b"Subject: Other\n\nMessage"),
            Err(DispatchError::Configuration)
        ));
        assert_eq!(std::fs::read_dir(&cur).unwrap().count(), 1);
        assert_eq!(std::fs::read_dir(&tmp).unwrap().count(), 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn test_maildir(
        tmp: &std::path::Path,
        new: &std::path::Path,
        cur: &std::path::Path,
    ) -> Maildir {
        for dir in [tmp, new, cur] {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .unwrap();
        }
        Maildir {
            inbox: File::open(tmp.parent().unwrap()).unwrap(),
            tmp: File::open(tmp).unwrap(),
            new: File::open(new).unwrap(),
        }
    }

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
