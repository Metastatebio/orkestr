//! The operator-selected rules for a Core-routed WhatsApp binding.
use super::switch::RouteManifest;
use crate::{db, Store};
use orkestr_v2_application::{Result, StoreError};
use sqlx::SqliteConnection;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{OnceLock, RwLock};

mod watch;

/// The rule line of a chat for one turn.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum RuleLine {
    /// The chat has no rules file.
    Unset,
    Unreadable,
    Line(String),
}

#[derive(Default)]
pub(crate) struct ChatRules {
    manifest: RwLock<Option<BTreeMap<String, ReviewedBinding>>>,
    new_chat_dir: OnceLock<PathBuf>,
    /// Where files that arrive with a message are copied for the agents.
    #[cfg(unix)]
    pub(super) attachment_export: OnceLock<crate::attachment_files::ExportDir>,
    #[cfg(unix)]
    pub(super) copies: super::ingress::copies::AgentCopies,
}

struct ReviewedBinding {
    instructions_path: Option<String>,
    label_owner: bool,
}

pub(super) fn valid_path(path: &str) -> bool {
    path.starts_with('/')
        && path.chars().count() <= 1024
        && !path.chars().any(|c| c < ' ' || c == '[' || c == ']')
}

impl Store {
    /// Call from trusted startup after enrolling the reviewed manifest and
    /// before granting the route to Core. All supervisor handles share it.
    pub fn configure_whatsapp_route_rules(&self, manifest: &RouteManifest) -> Result<()> {
        manifest.validate()?;
        let bindings = manifest
            .bindings
            .iter()
            .map(|binding| {
                (
                    binding.binding_id.clone(),
                    ReviewedBinding {
                        instructions_path: binding.instructions_path.clone(),
                        label_owner: binding.label_owner,
                    },
                )
            })
            .collect();
        *self
            .whatsapp_chat_rules
            .manifest
            .write()
            .map_err(|_| StoreError::Unavailable)? = Some(bindings);
        Ok(())
    }

    /// Trusted startup only. Every handle of this store shares the first value.
    #[cfg(unix)]
    pub fn configure_attachment_export(&self, export: crate::attachment_files::ExportDir) {
        let _ = self.whatsapp_chat_rules.attachment_export.set(export);
    }

    /// Same directory as the Core new-chat provisioner uses to write rules.
    pub fn configure_whatsapp_new_chat_rules(&self, dir: PathBuf) -> Result<()> {
        self.whatsapp_chat_rules
            .new_chat_dir
            .set(dir)
            .map_err(|_| StoreError::Conflict)
    }
}

impl ChatRules {
    pub(super) fn labels_owner(&self, binding: &str) -> Result<bool> {
        let manifest = self.manifest.read().map_err(|_| StoreError::Unavailable)?;
        Ok(manifest
            .as_ref()
            .and_then(|bindings| bindings.get(binding))
            .is_some_and(|binding| binding.label_owner))
    }

    fn configured(&self) -> Result<bool> {
        Ok(self
            .manifest
            .read()
            .map_err(|_| StoreError::Unavailable)?
            .is_some())
    }

    /// A manifest entry is authoritative even when its optional path is unset.
    async fn path_for_binding(
        &self,
        tx: &mut SqliteConnection,
        binding: &str,
        owner: &str,
        conversation: &str,
    ) -> Result<Option<String>> {
        let reviewed = {
            let manifest = self.manifest.read().map_err(|_| StoreError::Unavailable)?;
            let Some(bindings) = manifest.as_ref() else {
                return Ok(None);
            };
            bindings
                .get(binding)
                .map(|entry| entry.instructions_path.clone())
        };
        let path = match (reviewed, self.new_chat_dir.get()) {
            (Some(path), _) => path,
            (None, Some(dir)) => {
                let provisioned: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM whatsapp_chat_provisions
                     WHERE remote_thread_id=? AND owner_id=? AND conversation_id=? AND stage>=3)",
                )
                .bind(binding)
                .bind(owner)
                .bind(conversation)
                .fetch_one(tx)
                .await
                .map_err(db)?;
                if provisioned {
                    dir.join(format!("chat-{conversation}.md"))
                        .to_str()
                        .map(str::to_owned)
                } else {
                    None
                }
            }
            _ => None,
        };
        Ok(path)
    }

    pub(super) async fn line_for_binding(
        &self,
        tx: &mut SqliteConnection,
        binding: &str,
        owner: &str,
        conversation: &str,
    ) -> Result<RuleLine> {
        let Some(path) = self
            .path_for_binding(tx, binding, owner, conversation)
            .await?
        else {
            return Ok(RuleLine::Unset);
        };
        let line = tokio::task::spawn_blocking(move || read_line(&path))
            .await
            .map_err(db)?;
        Ok(line.map_or(RuleLine::Unreadable, RuleLine::Line))
    }

    /// Return whether this is a Core-routed conversation and, for an input
    /// without a frozen WhatsApp intake, the rule line for the launch.
    pub(crate) async fn for_dispatch(
        &self,
        tx: &mut SqliteConnection,
        owner: &str,
        conversation: &str,
        message: &str,
    ) -> Result<(bool, Option<String>)> {
        if !self.configured()? {
            return Ok((false, None));
        }
        let bindings: Vec<(String, bool)> = sqlx::query_as(
            "SELECT b.binding_id, EXISTS(SELECT 1 FROM whatsapp_ingress_events e
               WHERE e.binding_id=b.binding_id AND e.message_id=? AND e.state='admitted')
             FROM whatsapp_ingress_bindings b JOIN whatsapp_sender_accounts a USING(account_id)
             WHERE b.owner_id=? AND b.conversation_id=? AND b.state!='revoked'
               AND a.owner_kind='core' LIMIT 2",
        )
        .bind(message)
        .bind(owner)
        .bind(conversation)
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        match bindings.as_slice() {
            [] => Ok((false, None)),
            // Without a readable file the turn runs without its rules; the
            // watch reports the file.
            [(binding, false)] => match self
                .line_for_binding(tx, binding, owner, conversation)
                .await?
            {
                RuleLine::Line(line) => Ok((true, Some(line))),
                RuleLine::Unset | RuleLine::Unreadable => Ok((true, None)),
            },
            [(_, true)] => Ok((true, None)),
            _ => Err(StoreError::Conflict),
        }
    }
}

pub(crate) fn prefix(line: Option<&str>, text: String) -> String {
    match line {
        Some(line) => format!("{line}\n\n{text}"),
        None => text,
    }
}

#[cfg(unix)]
fn open_rules(path: &str) -> Option<(std::fs::File, std::fs::Metadata)> {
    use rustix::fs::{open, Mode, OFlags};
    let fd = open(
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let file = std::fs::File::from(fd);
    let info = file.metadata().ok()?;
    info.is_file().then_some((file, info))
}

#[cfg(not(unix))]
fn open_rules(_: &str) -> Option<(std::fs::File, std::fs::Metadata)> {
    None
}

/// The adapter hashes the raw bytes up to the open file's size. Above 16 MiB
/// it hashes Python's decimal stat tuple, keeping the read bounded.
#[cfg(unix)]
fn read_line(path: &str) -> Option<String> {
    use sha2::{Digest, Sha256};
    use std::{io::Read, os::unix::fs::MetadataExt};

    const HARD_BYTES: u64 = 16 * 1024 * 1024;
    let (file, info) = open_rules(path)?;
    let mut digest = Sha256::new();
    if info.len() > HARD_BYTES {
        let ns = |seconds: i64, nanos: i64| i128::from(seconds) * 1_000_000_000 + i128::from(nanos);
        digest.update(format!(
            "({}, {}, {}, {}, {})",
            info.dev(),
            info.ino(),
            info.len(),
            ns(info.mtime(), info.mtime_nsec()),
            ns(info.ctime(), info.ctime_nsec()),
        ));
    } else {
        std::io::copy(&mut file.take(info.len()), &mut digest).ok()?;
    }
    let version = format!("{:x}", digest.finalize());
    Some(format!("[Chat rules v{}: before answering, read {path} (cat it) unless you already read this version in this session, and follow it.]", &version[..12]))
}

#[cfg(not(unix))]
fn read_line(_: &str) -> Option<String> {
    None
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{fs, path::Path};

    /// The fixed text and version of the V1 adapter; the version is the start of the content's SHA-256.
    fn expected(version: &str, path: &Path, text: &str) -> String {
        format!("[Chat rules v{version}: before answering, read {} (cat it) unless you already read this version in this session, and follow it.]\n\n{text}", path.display())
    }

    #[test]
    fn rule_prefix_keeps_the_adapter_text() {
        let dir = crate::capability_registry::tests::Scratch::new();
        let folder = dir.db();
        fs::create_dir(&folder).unwrap();
        let rules = folder.join("Règles du chat.md");
        let alias = folder.join("alias.md");
        let fifo = folder.join("fifo.md");
        let text = "[WhatsApp: Synthetic]\n\nÜye 📎\n";
        let line = |path: &Path| read_line(path.to_str().unwrap());
        let compare = |path: &Path, version: &str| {
            let actual = prefix(line(path).as_deref(), text.to_owned());
            assert_eq!(actual, expected(version, path, text));
        };

        assert_eq!(prefix(None, text.to_owned()), text);
        assert!(line(&rules).is_none());
        assert!(line(&folder).is_none());
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RUSR,
            0,
        )
        .unwrap();
        assert!(line(&fifo).is_none());
        fs::write(&rules, b"First\r\n\xff\0\n").unwrap();
        compare(&rules, "375275fd0840");
        std::os::unix::fs::symlink(&rules, &alias).unwrap();
        compare(&alias, "375275fd0840");
        fs::write(&rules, b"Other\r\n\xff\0\n").unwrap();
        compare(&rules, "36ff915decd0");
        for (size, version) in [
            (0, "e3b0c44298fc"),
            (32 * 1024 + 1, "7ef43086d6ff"),
            (16 * 1024 * 1024, "080acf35a507"),
        ] {
            fs::File::create(&rules).unwrap().set_len(size).unwrap();
            compare(&rules, version);
        }
        // Above 16 MiB the version follows the file's size and time, not its content.
        let large = fs::File::create(&rules).unwrap();
        large.set_len(16 * 1024 * 1024 + 1).unwrap();
        let changed = |seconds| {
            large
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds))
                .unwrap();
            line(&rules).unwrap()
        };
        let first = changed(1);
        assert!(!first.contains("1003b1b5dc07"));
        assert_ne!(first, changed(2));
        fs::remove_file(&rules).unwrap();
        assert!(line(&alias).is_none());
    }

    #[tokio::test]
    async fn core_provision_reads_the_generated_file_by_conversation() {
        let dir = crate::capability_registry::tests::Scratch::new();
        let path = dir.db();
        let store = Store::open(&path).await.unwrap();
        let conversation = store
            .setup("synthetic-owner", "synthetic-hash")
            .await
            .unwrap();
        let (owner, _) = store.credentials("synthetic-owner").await.unwrap().unwrap();
        let owner = owner.to_string();
        let conversation = conversation.to_string();
        let provision = uuid::Uuid::new_v4().to_string();
        let folder = path.with_file_name("rules");
        fs::create_dir(&folder).unwrap();
        let rules = folder.join(format!("chat-{conversation}.md"));
        fs::write(&rules, b"abc").unwrap();
        store.configure_whatsapp_new_chat_rules(folder).unwrap();
        let manifest = serde_json::from_value(serde_json::json!({
            "format":"orkestr-whatsapp-route-manifest-v1", "account_id":"sender",
            "peer_id": "a".repeat(64), "owner_id": owner, "bindings":[{
                "binding_id":"another-binding", "chat_id":"fixture@g.us", "chat_kind":"group",
                "conversation_id":conversation, "pending_limit":8, "attachments_enabled":false,
                "aliases":[{"sender_id":"owner@c.us","participant_id":"owner","role":"owner","label":"Owner"}]
            }]
        })).unwrap();
        store.configure_whatsapp_route_rules(&manifest).unwrap();
        let mut tx = store.pool.begin().await.unwrap();
        sqlx::query(
            "INSERT INTO whatsapp_chat_provisions(owner_id,request_key,conversation_id,name,
                    v1_thread_id,remote_thread_id,chat_id,stage,created_at_ms,updated_at_ms)
                    VALUES (?, ?, ?, 'Synthetic', ?, ?, 'new@g.us', 6, 1, 1)",
        )
        .bind(&owner)
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(&conversation)
        .bind(format!("whatsapp-core:{provision}"))
        .bind(&provision)
        .execute(&mut *tx)
        .await
        .unwrap();
        let line = store
            .whatsapp_chat_rules
            .line_for_binding(&mut tx, &provision, &owner, &conversation)
            .await
            .unwrap();
        assert_eq!(
            line,
            RuleLine::Line(read_line(rules.to_str().unwrap()).unwrap())
        );
        let unmatched = store
            .whatsapp_chat_rules
            .line_for_binding(&mut tx, "another-binding", &owner, &conversation)
            .await
            .unwrap();
        assert_eq!(unmatched, RuleLine::Unset);
    }
}
