//! Integration test: on a Gmail server (one that offers `X-GM-EXT-1`), the
//! `Generic` profile writes Kind/Topic/State as real Gmail labels with
//! `UID STORE ±X-GM-LABELS`, never as IMAP keywords. A live run on
//! 2 Dec 2026 showed that a keyword written on Gmail is not a Gmail label:
//! it is absent from `X-GM-LABELS` and invisible in Gmail.
//!
//! Drives the real `ImapProvider` against the in-process fake IMAP server,
//! spawned with `X-GM-EXT-1` so it models Gmail labels apart from keywords.

#[path = "fake_imap/mod.rs"]
mod fake_imap;

use std::collections::HashMap;

use emailibrium::email::imap::{
    ImapAuth, ImapConfig, ImapEncryption, ImapProvider, ProviderProfile,
};
use emailibrium::email::provider::{EmailProvider, MoveKind};

use fake_imap::{FakeImapServer, FixtureMessage};

const UID: u32 = 1;
const KIND: &str = "Kind/Newsletters";
const TOPIC: &str = "Topic/Kitchen";
const STATE: &str = "State/New";

fn msg(uid: u32) -> FixtureMessage {
    FixtureMessage::new(
        uid,
        "news@example.com",
        "chris@example.com",
        &format!("Issue {uid}"),
        "Mon, 26 Oct 2026 09:00:00 -0400",
        "Body.",
    )
}

/// A Gmail-like server: `X-GM-EXT-1`, `MOVE`, `UIDPLUS`, and keywords
/// allowed (as Gmail's read-write `SELECT` reports), so a keyword write
/// would succeed silently — exactly the case the Gmail path must avoid.
async fn gmail() -> FakeImapServer {
    let mut seed = HashMap::new();
    seed.insert("INBOX".to_string(), vec![msg(UID)]);
    let server = FakeImapServer::spawn_with_mailboxes_and_capabilities(
        seed,
        &["MOVE", "UIDPLUS", "X-GM-EXT-1"],
    )
    .await;
    server.set_permanent_flags("\\Seen \\Deleted \\*");
    server
}

fn provider(port: u16) -> ImapProvider {
    ImapProvider::new(ImapConfig {
        host: "127.0.0.1".to_string(),
        port,
        encryption: ImapEncryption::Plaintext,
        username: "chris@example.com".to_string(),
        auth: ImapAuth::Password("fixture-app-password".to_string()),
        profile: ProviderProfile::Generic,
        mailbox: "INBOX".to_string(),
        archive_folder: "Archive".to_string(),
        smtp_host: None,
        smtp_port: 587,
        pinned_addr: None,
    })
}

fn labels(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| s.to_string()).collect()
}

#[tokio::test]
async fn gmail_labels_are_written_as_gmail_labels_not_keywords() {
    let server = gmail().await;
    let p = provider(server.addr.port());

    p.label_message("unused", &UID.to_string(), &labels(&[KIND, TOPIC, STATE]))
        .await
        .expect("label");

    assert_eq!(
        server.gmail_labels("INBOX", UID),
        labels(&[KIND, STATE, TOPIC]),
        "every label is a real Gmail label"
    );
    assert!(
        server.keywords("INBOX", UID).is_empty(),
        "no hidden IMAP keyword is written on Gmail"
    );
    assert_eq!(server.mailbox_uids("INBOX"), vec![UID], "message not moved");
}

#[tokio::test]
async fn gmail_label_removal_undoes_exactly_the_named_labels() {
    let server = gmail().await;
    let p = provider(server.addr.port());
    let uid = UID.to_string();

    p.label_message("unused", &uid, &labels(&[KIND, STATE]))
        .await
        .expect("label");
    p.remove_labels("unused", &uid, &labels(&[STATE]))
        .await
        .expect("unlabel");
    assert_eq!(server.gmail_labels("INBOX", UID), labels(&[KIND]));

    p.remove_labels("unused", &uid, &labels(&[KIND]))
        .await
        .expect("unlabel");
    assert!(
        server.gmail_labels("INBOX", UID).is_empty(),
        "back to start"
    );
    assert!(server.keywords("INBOX", UID).is_empty());
}

#[tokio::test]
async fn gmail_move_message_label_writes_a_gmail_label() {
    // The plan engine's apply path labels through move_message(Label).
    let server = gmail().await;
    let p = provider(server.addr.port());

    p.move_message("unused", &UID.to_string(), KIND, MoveKind::Label)
        .await
        .expect("label move");

    assert_eq!(server.gmail_labels("INBOX", UID), labels(&[KIND]));
    assert!(server.keywords("INBOX", UID).is_empty());
    assert_eq!(server.mailbox_uids("INBOX"), vec![UID], "message not moved");
}

#[tokio::test]
async fn gmail_ignores_permanentflags_and_never_falls_back_to_folders() {
    // Keyword support is irrelevant on Gmail: labels are not keywords.
    let server = gmail().await;
    server.set_permanent_flags("\\Seen \\Deleted");
    let p = provider(server.addr.port());

    p.label_message("unused", &UID.to_string(), &labels(&[KIND]))
        .await
        .expect("label");

    assert_eq!(server.gmail_labels("INBOX", UID), labels(&[KIND]));
    assert!(!server.mailbox_exists(KIND), "no label folder created");
    assert_eq!(server.mailbox_uids("INBOX"), vec![UID], "message not moved");
}

#[tokio::test]
async fn gmail_invalid_label_is_rejected_before_any_label_is_written() {
    let server = gmail().await;
    let p = provider(server.addr.port());

    for bad in [
        "Topic/Kitchen Remodel",
        "Kind/A) (B",
        "\\Trash",
        "\\Inbox",
        "",
    ] {
        let err = p
            .label_message("unused", &UID.to_string(), &labels(&[KIND, bad]))
            .await;
        assert!(err.is_err(), "{bad:?} must be refused");
        let err = p
            .move_message("unused", &UID.to_string(), bad, MoveKind::Label)
            .await;
        assert!(err.is_err(), "{bad:?} must be refused by move_message");
    }
    assert!(
        server.gmail_labels("INBOX", UID).is_empty(),
        "a bad label never leaves the others half-applied"
    );
    assert!(server.keywords("INBOX", UID).is_empty());
}

#[tokio::test]
async fn non_gmail_server_still_uses_keywords() {
    // Same fake, no X-GM-EXT-1: the pre-existing keyword path is unchanged.
    let mut seed = HashMap::new();
    seed.insert("INBOX".to_string(), vec![msg(UID)]);
    let server =
        FakeImapServer::spawn_with_mailboxes_and_capabilities(seed, &["MOVE", "UIDPLUS"]).await;
    server.set_permanent_flags("\\Seen \\Deleted \\*");
    let p = provider(server.addr.port());

    p.label_message("unused", &UID.to_string(), &labels(&[KIND]))
        .await
        .expect("label");

    assert_eq!(server.keywords("INBOX", UID), labels(&[KIND]));
    assert!(server.gmail_labels("INBOX", UID).is_empty());
}
