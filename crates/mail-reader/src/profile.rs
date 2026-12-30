//! Inbox and sent folders of a Thunderbird profile. The profile's credential,
//! key and cookie stores are never opened (see [`is_secret_file`]).
use crate::scoped_fs::Scope;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailFolder {
    /// A directory with `cur/` and/or `new/` (one file per message).
    Maildir(PathBuf),
    /// One file of concatenated messages separated by `From ` lines.
    Mbox(PathBuf),
}

/// Files a mail reader must never open: Thunderbird's saved passwords,
/// key and certificate stores, cookies and session state.
pub fn is_secret_file(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "logins.json"
            | "logins-backup.json"
            | "key4.db"
            | "key3.db"
            | "cert9.db"
            | "cert8.db"
            | "signons.sqlite"
            | "cookies.sqlite"
            | "pkcs11.txt"
            | "sessionstore.jsonlz4"
            | "oauth.json"
    )
}

/// Inbox folders of a profile: `ImapMail/<server>/INBOX` and
/// `Mail/<account>/Inbox`, as a Maildir directory or an mbox file, plus any
/// `extra` folder names (for example a Gmail label "Jobs").
pub fn inbox_folders(profile: &Path, extra: &[String]) -> Vec<MailFolder> {
    let mut folders = Vec::new();
    let Ok(scope) = Scope::new(profile) else {
        return folders;
    };
    for (kind, names) in [
        ("ImapMail", ["INBOX", "Inbox"]),
        ("Mail", ["Inbox", "INBOX"]),
    ] {
        let base = profile.join(kind);
        let Ok(accounts) = scope.entries(&base) else {
            continue;
        };
        let mut accounts: Vec<PathBuf> = accounts
            .take(256)
            .flatten()
            .map(|name| base.join(name))
            .filter(|p| scope.directory(p).is_ok())
            .collect();
        accounts.sort();
        for account in accounts {
            // The inbox is `INBOX` (IMAP) or `Inbox` (local); take the first
            // that exists so case-insensitive filesystems never list it twice.
            let inbox = names
                .iter()
                .map(|n| account.join(n))
                .find(|p| folder(&scope, p).is_some());
            let extras = extra
                .iter()
                .filter(|n| {
                    !n.is_empty() && !n.contains(['/', '\\']) && *n != ".." && !is_secret_file(n)
                })
                .map(|n| account.join(n))
                .filter(|p| folder(&scope, p).is_some());
            for path in inbox.into_iter().chain(extras) {
                let Some(folder) = folder(&scope, &path) else {
                    continue;
                };
                if !folders.contains(&folder) {
                    folders.push(folder);
                }
            }
        }
    }
    folders
}

#[cfg(test)]
#[path = "profile_tests.rs"]
mod tests;

/// Sent-mail folder names Thunderbird uses (Gmail `[Gmail]/Sent Mail` and
/// its German name, generic IMAP and local folders).
const SENT: [&str; 7] = [
    "[Gmail].sbd/Sent Mail",
    "[Gmail].sbd/Gesendet",
    "[Google Mail].sbd/Gesendet",
    "[Google Mail].sbd/Sent Mail",
    "Sent",
    "Sent Messages",
    "Gesendet",
];

/// The user's sent folders of a profile.
pub fn sent_folders(profile: &Path) -> Vec<MailFolder> {
    let mut folders = Vec::new();
    let Ok(scope) = Scope::new(profile) else {
        return folders;
    };
    for kind in ["ImapMail", "Mail"] {
        let base = profile.join(kind);
        let Ok(accounts) = scope.entries(&base) else {
            continue;
        };
        let mut accounts: Vec<PathBuf> = accounts
            .take(256)
            .flatten()
            .map(|name| base.join(name))
            .filter(|p| scope.directory(p).is_ok())
            .collect();
        accounts.sort();
        for account in accounts {
            for name in SENT {
                let path = account.join(name);
                let Some(folder) = folder(&scope, &path) else {
                    continue;
                };
                if !folders.contains(&folder) {
                    folders.push(folder);
                }
                break;
            }
        }
    }
    folders
}

fn folder(scope: &Scope, path: &Path) -> Option<MailFolder> {
    if scope.directory(path).is_ok() {
        Some(MailFolder::Maildir(path.to_owned()))
    } else if scope.file(path).is_ok() {
        Some(MailFolder::Mbox(path.to_owned()))
    } else {
        None
    }
}
