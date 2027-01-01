//! Integration test: IMAP archive undo finds the message again by its
//! `Message-ID` header (decided by Chris, 3 Dec 2026).
//!
//! An IMAP UID is a number inside one folder, and a move gives the message a
//! new one, so the UID saved before an archive cannot find the message after
//! it. `archive_for_undo` records the `Message-ID` and the destination
//! folder instead; `restore_from_archive` searches that folder and moves the
//! message back only when exactly one message has exactly that id. Anything
//! else is skipped, with nothing moved.
//!
//! Drives the real `ImapProvider` against the in-process fake IMAP server,
//! whose `HEADER Message-ID` search is a case-insensitive substring match,
//! as RFC 3501 section 6.4.4 requires of a real server.

#[path = "fake_imap/mod.rs"]
mod fake_imap;

use std::collections::HashMap;

use emailibrium::email::imap::{
    ImapAuth, ImapConfig, ImapEncryption, ImapProvider, ProviderProfile,
};
use emailibrium::email::provider::{ArchiveOutcome, EmailProvider, RestoreOutcome, UndoHandle};

use fake_imap::{FakeImapServer, FixtureMessage};

const ARCHIVE: &str = "Archive";

fn msg(uid: u32) -> FixtureMessage {
    FixtureMessage::new(
        uid,
        "news@example.com",
        "chris@example.com",
        &format!("Issue {uid}"),
        "Mon, 26 Oct 2015 09:00:00 -0400",
        "Body.",
    )
}

async fn server(inbox: Vec<FixtureMessage>, archive: Vec<FixtureMessage>) -> FakeImapServer {
    let mut seed = HashMap::new();
    seed.insert("INBOX".to_string(), inbox);
    seed.insert(ARCHIVE.to_string(), archive);
    FakeImapServer::spawn_with_mailboxes_and_capabilities(seed, &["MOVE", "UIDPLUS"]).await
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
        archive_folder: ARCHIVE.to_string(),
        smtp_host: None,
        smtp_port: 587,
        pinned_addr: None,
    })
}

fn handle(outcome: ArchiveOutcome) -> UndoHandle {
    match outcome {
        ArchiveOutcome::Archived(h) => h,
        ArchiveOutcome::Skipped(why) => panic!("expected an archive, got skipped: {why}"),
    }
}

#[tokio::test]
async fn archive_records_the_message_id_and_destination_folder() {
    let server = server(vec![msg(7)], vec![]).await;
    let p = provider(server.addr.port());

    let h = handle(p.archive_for_undo("unused", "7").await.expect("archive"));

    assert_eq!(
        h,
        UndoHandle::ImapMessageId {
            folder: ARCHIVE.to_string(),
            message_id: "<fixture-7@fake-imap.test>".to_string(),
        }
    );
    assert!(server.mailbox_uids("INBOX").is_empty());
    assert_eq!(server.mailbox_uids(ARCHIVE).len(), 1);
}

#[tokio::test]
async fn apply_undo_reapply_round_trip_follows_the_new_uids() {
    let server = server(vec![msg(7)], vec![msg(1), msg(2)]).await;
    let p = provider(server.addr.port());

    let h = handle(p.archive_for_undo("unused", "7").await.expect("archive"));
    // UID 7 in INBOX became UID 3 in Archive (the fake's next free UID).
    assert_eq!(server.mailbox_uids(ARCHIVE), vec![1, 2, 3]);

    let restored = p
        .restore_from_archive("unused", "7", &h)
        .await
        .expect("restore");
    assert_eq!(server.mailbox_uids(ARCHIVE), vec![1, 2], "the others stay");
    let back = server.mailbox_uids("INBOX");
    assert_eq!(back.len(), 1);
    assert_ne!(back[0], 7, "the restored message has a new INBOX UID");
    assert_eq!(
        restored,
        RestoreOutcome::Restored {
            provider_message_id: Some(back[0].to_string()),
        },
        "undo reports the new INBOX UID, so the local row can follow the message"
    );

    // Re-applying with the stale UID must not report success: nothing has
    // that UID any more, so nothing moves.
    let stale = p.archive_for_undo("unused", "7").await.expect("no error");
    assert!(
        matches!(stale, ArchiveOutcome::Skipped(_)),
        "stale UID: {stale:?}"
    );
    assert_eq!(server.mailbox_uids("INBOX"), back, "nothing moved");

    // With the new UID it archives again.
    let again = handle(
        p.archive_for_undo("unused", &back[0].to_string())
            .await
            .expect("re-archive"),
    );
    assert_eq!(again, h, "same Message-ID, same folder");
    assert!(server.mailbox_uids("INBOX").is_empty());
}

#[tokio::test]
async fn a_message_without_a_message_id_is_left_in_place() {
    let server = server(vec![msg(7).with_message_id(None)], vec![]).await;
    let p = provider(server.addr.port());

    let outcome = p.archive_for_undo("unused", "7").await.expect("no error");

    assert!(
        matches!(outcome, ArchiveOutcome::Skipped(ref why) if why.contains("Message-ID")),
        "{outcome:?}"
    );
    assert_eq!(server.mailbox_uids("INBOX"), vec![7], "not moved");
    assert!(server.mailbox_uids(ARCHIVE).is_empty());
}

#[tokio::test]
async fn a_message_id_unsafe_for_search_is_left_in_place() {
    let server = server(
        vec![msg(7).with_message_id(Some("<a\"b@example.com>"))],
        vec![],
    )
    .await;
    let p = provider(server.addr.port());

    let outcome = p.archive_for_undo("unused", "7").await.expect("no error");

    assert!(matches!(outcome, ArchiveOutcome::Skipped(_)), "{outcome:?}");
    assert_eq!(server.mailbox_uids("INBOX"), vec![7], "not moved");
}

#[tokio::test]
async fn two_messages_with_the_same_message_id_are_skipped_not_guessed() {
    let dup = "<same@example.com>";
    let server = server(
        vec![],
        vec![
            msg(1).with_message_id(Some(dup)),
            msg(2).with_message_id(Some(dup)),
        ],
    )
    .await;
    let p = provider(server.addr.port());
    let h = UndoHandle::ImapMessageId {
        folder: ARCHIVE.to_string(),
        message_id: dup.to_string(),
    };

    let outcome = p
        .restore_from_archive("unused", "99", &h)
        .await
        .expect("no error");

    assert!(
        matches!(outcome, RestoreOutcome::Skipped(ref why) if why.contains('2')),
        "{outcome:?}"
    );
    assert_eq!(server.mailbox_uids(ARCHIVE), vec![1, 2], "nothing moved");
    assert!(server.mailbox_uids("INBOX").is_empty());
}

#[tokio::test]
async fn a_message_no_longer_in_the_folder_is_skipped() {
    let server = server(vec![], vec![msg(1)]).await;
    let p = provider(server.addr.port());
    let h = UndoHandle::ImapMessageId {
        folder: ARCHIVE.to_string(),
        message_id: "<gone@example.com>".to_string(),
    };

    let outcome = p
        .restore_from_archive("unused", "99", &h)
        .await
        .expect("no error");

    assert!(matches!(outcome, RestoreOutcome::Skipped(_)), "{outcome:?}");
    assert_eq!(server.mailbox_uids(ARCHIVE), vec![1], "nothing moved");
}

#[tokio::test]
async fn a_search_hit_that_is_not_an_exact_match_is_ignored() {
    // The server's search is case-insensitive, so it returns both; only
    // UID 2 has exactly the saved id, and only it moves.
    let server = server(
        vec![],
        vec![
            msg(1).with_message_id(Some("<ABC@example.com>")),
            msg(2).with_message_id(Some("<abc@example.com>")),
        ],
    )
    .await;
    let p = provider(server.addr.port());
    let h = UndoHandle::ImapMessageId {
        folder: ARCHIVE.to_string(),
        message_id: "<abc@example.com>".to_string(),
    };

    let outcome = p
        .restore_from_archive("unused", "99", &h)
        .await
        .expect("restore");

    assert_eq!(
        server.mailbox_uids(ARCHIVE),
        vec![1],
        "the look-alike stays"
    );
    let back = server.mailbox_uids("INBOX");
    assert_eq!(back.len(), 1);
    assert_eq!(
        outcome,
        RestoreOutcome::Restored {
            provider_message_id: Some(back[0].to_string()),
        }
    );
}

#[tokio::test]
async fn undo_reports_no_new_uid_when_the_inbox_already_holds_that_message_id() {
    // Another Inbox message already carries the same Message-ID. After the
    // move two Inbox messages match, and undo must not guess which UID the
    // local row should follow.
    let server = server(
        vec![msg(5).with_message_id(Some("<dup@example.com>"))],
        vec![msg(1).with_message_id(Some("<dup@example.com>"))],
    )
    .await;
    let p = provider(server.addr.port());
    let h = UndoHandle::ImapMessageId {
        folder: ARCHIVE.to_string(),
        message_id: "<dup@example.com>".to_string(),
    };

    let outcome = p
        .restore_from_archive("unused", "99", &h)
        .await
        .expect("restore");

    assert!(server.mailbox_uids(ARCHIVE).is_empty(), "the move happened");
    assert_eq!(server.mailbox_uids("INBOX").len(), 2);
    assert_eq!(
        outcome,
        RestoreOutcome::Restored {
            provider_message_id: None,
        },
        "restored, new UID unknown: never an error and never a guess"
    );
}

#[tokio::test]
async fn undo_searches_the_journaled_folder_not_the_current_setting() {
    // The message was archived to "Old Archive" before the setting changed.
    let mut seed = HashMap::new();
    seed.insert("INBOX".to_string(), vec![]);
    seed.insert(ARCHIVE.to_string(), vec![]);
    seed.insert("Old Archive".to_string(), vec![msg(1)]);
    let server =
        FakeImapServer::spawn_with_mailboxes_and_capabilities(seed, &["MOVE", "UIDPLUS"]).await;
    let p = provider(server.addr.port());
    let h = UndoHandle::ImapMessageId {
        folder: "Old Archive".to_string(),
        message_id: "<fixture-1@fake-imap.test>".to_string(),
    };

    let outcome = p
        .restore_from_archive("unused", "99", &h)
        .await
        .expect("restore");

    assert!(server.mailbox_uids("Old Archive").is_empty());
    let back = server.mailbox_uids("INBOX");
    assert_eq!(back.len(), 1);
    assert_eq!(
        outcome,
        RestoreOutcome::Restored {
            provider_message_id: Some(back[0].to_string()),
        }
    );
}

#[tokio::test]
async fn a_tampered_journal_message_id_is_refused_before_any_search() {
    let server = server(vec![], vec![msg(1)]).await;
    let p = provider(server.addr.port());
    let h = UndoHandle::ImapMessageId {
        folder: ARCHIVE.to_string(),
        message_id: "<x@y>\" OR ALL \"".to_string(),
    };

    let result = p.restore_from_archive("unused", "99", &h).await;

    assert!(result.is_err(), "{result:?}");
    assert_eq!(server.mailbox_uids(ARCHIVE), vec![1], "nothing moved");
}

#[tokio::test]
async fn a_same_id_handle_is_refused_on_imap() {
    // `SameId` would mean "unarchive by the saved UID", the unsafe path.
    let server = server(vec![], vec![msg(1)]).await;
    let p = provider(server.addr.port());

    let result = p
        .restore_from_archive("unused", "1", &UndoHandle::SameId)
        .await;

    assert!(result.is_err(), "{result:?}");
    assert_eq!(server.mailbox_uids(ARCHIVE), vec![1], "nothing moved");
}
