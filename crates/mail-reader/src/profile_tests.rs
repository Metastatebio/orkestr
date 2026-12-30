use super::*;
use std::fs;

#[test]
fn inbox_folders_find_maildir_and_mbox_and_extras() {
    let dir = crate::testdir::tempdir().unwrap();
    let p = dir.path();
    fs::create_dir_all(p.join("ImapMail/imap.gmail.com/INBOX/cur")).unwrap();
    fs::create_dir_all(p.join("ImapMail/imap.gmail.com/Jobs/cur")).unwrap();
    fs::create_dir_all(p.join("Mail/Local Folders")).unwrap();
    fs::write(p.join("Mail/Local Folders/Inbox"), b"").unwrap();
    fs::write(p.join("logins.json"), b"{}").unwrap();
    let folders = inbox_folders(p, &["Jobs".into(), "../x".into(), "logins.json".into()]);
    assert_eq!(
        folders,
        vec![
            MailFolder::Maildir(p.join("ImapMail/imap.gmail.com/INBOX")),
            MailFolder::Maildir(p.join("ImapMail/imap.gmail.com/Jobs")),
            MailFolder::Mbox(p.join("Mail/Local Folders/Inbox")),
        ]
    );
    assert!(is_secret_file("Key4.db"));
    assert!(!is_secret_file("INBOX"));
}

#[test]
fn sent_folders_cover_gmail_names() {
    let dir = crate::testdir::tempdir().unwrap();
    let p = dir.path();
    fs::create_dir_all(p.join("ImapMail/imap.gmail.com/[Gmail].sbd/Sent Mail/cur")).unwrap();
    fs::create_dir_all(p.join("ImapMail/imap.example.org")).unwrap();
    fs::write(p.join("ImapMail/imap.example.org/Sent"), b"").unwrap();
    assert_eq!(
        sent_folders(p),
        vec![
            MailFolder::Mbox(p.join("ImapMail/imap.example.org/Sent")),
            MailFolder::Maildir(p.join("ImapMail/imap.gmail.com/[Gmail].sbd/Sent Mail")),
        ]
    );
}
