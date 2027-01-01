//! Integration test: on Gmail over IMAP, archive moves the message into All
//! Mail and undo copies it back to the Inbox (decided by Chris, 4 Dec 2026,
//! after the live probe in `live_gmail_archive_probe.rs`).
//!
//! The live probe showed, on a real Gmail account: there is no "Archive"
//! mailbox, so moving there fails; `UID MOVE` INBOX -> All Mail takes the
//! message out of the Inbox with no label added (Gmail's own Archive);
//! `UID COPY` All Mail -> INBOX brings it back with a new INBOX UID; Gmail's
//! message id (`X-GM-MSGID`) stays the same throughout. All Mail is found
//! by its `\All` attribute because its name depends on the language.
//!
//! The fake starts with an empty All Mail, so a move there leaves exactly
//! one copy, as the probe saw on Gmail.

#[path = "fake_imap/mod.rs"]
mod fake_imap;

use std::collections::HashMap;

use emailibrium::email::imap::{
    ImapAuth, ImapConfig, ImapEncryption, ImapProvider, ProviderProfile,
};
use emailibrium::email::provider::{ArchiveOutcome, EmailProvider, RestoreOutcome, UndoHandle};

use fake_imap::{FakeImapServer, FixtureMessage};

const ALL_MAIL: &str = "[Gmail]/All Mail";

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

async fn gmail(
    inbox: Vec<FixtureMessage>,
    all_mail: Option<Vec<FixtureMessage>>,
) -> FakeImapServer {
    let mut seed = HashMap::new();
    seed.insert("INBOX".to_string(), inbox);
    if let Some(all) = all_mail {
        seed.insert(ALL_MAIL.to_string(), all);
    }
    seed.insert("[Gmail]/Trash".to_string(), Vec::new());
    FakeImapServer::spawn_with_mailboxes_and_capabilities(seed, &["MOVE", "UIDPLUS", "X-GM-EXT-1"])
        .await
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
        // What every IMAP account is configured with today; Gmail has no
        // such mailbox, and it must not be used there.
        archive_folder: "Archive".to_string(),
        smtp_host: None,
        smtp_port: 587,
        pinned_addr: None,
    })
}

#[tokio::test]
async fn gmail_archive_moves_to_all_mail_and_records_gmails_message_id() {
    let server = gmail(vec![msg(7)], Some(vec![])).await;
    let p = provider(server.addr.port());
    let expected = msg(7).gm_msgid();

    let outcome = p.archive_for_undo("unused", "7").await.expect("archive");

    assert_eq!(
        outcome,
        ArchiveOutcome::Archived(UndoHandle::GmailAllMail {
            folder: ALL_MAIL.to_string(),
            gm_msgid: expected,
        })
    );
    assert!(server.mailbox_uids("INBOX").is_empty(), "out of the Inbox");
    assert_eq!(server.mailbox_uids(ALL_MAIL).len(), 1);
    assert!(!server.mailbox_exists("Archive"), "no Archive mailbox made");
}

#[tokio::test]
async fn gmail_undo_copies_back_to_the_inbox_and_keeps_all_mail() {
    let server = gmail(vec![msg(7)], Some(vec![])).await;
    let p = provider(server.addr.port());
    let ArchiveOutcome::Archived(h) = p.archive_for_undo("unused", "7").await.unwrap() else {
        panic!("not archived");
    };

    let restored = p
        .restore_from_archive("unused", "7", &h)
        .await
        .expect("undo");

    let back = server.mailbox_uids("INBOX");
    assert_eq!(back.len(), 1, "back in the Inbox");
    assert_ne!(back[0], 7, "with a new INBOX UID, as on Gmail");
    assert_eq!(
        restored,
        RestoreOutcome::Restored {
            provider_message_id: Some(back[0].to_string()),
        },
        "undo reports the new INBOX UID, so the local row can follow the message"
    );
    assert_eq!(
        server.mailbox_uids(ALL_MAIL).len(),
        1,
        "still in All Mail: copied, never moved or expunged out of it"
    );
}

#[tokio::test]
async fn gmail_undo_reports_no_new_uid_when_two_inbox_messages_share_the_gmail_id() {
    // The same message is already in the Inbox (same raw message, so the
    // same Gmail id) when undo copies it back. Two Inbox messages then carry
    // that id, and undo must not guess which UID the row should follow.
    let archived = msg(7);
    let mut already_in_inbox = msg(7);
    already_in_inbox.uid = 40;
    let gm_msgid = archived.gm_msgid();
    assert_eq!(already_in_inbox.gm_msgid(), gm_msgid);
    let server = gmail(vec![already_in_inbox], Some(vec![archived])).await;
    let p = provider(server.addr.port());
    let h = UndoHandle::GmailAllMail {
        folder: ALL_MAIL.to_string(),
        gm_msgid,
    };

    let restored = p
        .restore_from_archive("unused", "7", &h)
        .await
        .expect("undo");

    assert_eq!(
        server.mailbox_uids("INBOX").len(),
        2,
        "the copy still happened"
    );
    assert_eq!(
        restored,
        RestoreOutcome::Restored {
            provider_message_id: None,
        },
        "restored, new UID unknown: never an error and never a guess"
    );
}

#[tokio::test]
async fn gmail_reapply_after_undo_archives_the_same_message_again() {
    let server = gmail(vec![msg(7)], Some(vec![])).await;
    let p = provider(server.addr.port());
    let ArchiveOutcome::Archived(h) = p.archive_for_undo("unused", "7").await.unwrap() else {
        panic!("not archived");
    };
    p.restore_from_archive("unused", "7", &h).await.unwrap();
    let new_uid = server.mailbox_uids("INBOX")[0];

    // The stale UID is a skip, never a silent success.
    let stale = p.archive_for_undo("unused", "7").await.expect("no error");
    assert!(matches!(stale, ArchiveOutcome::Skipped(_)), "{stale:?}");

    // Archiving the restored message again, by its new UID, records the
    // same Gmail id. (The fake keeps a second All Mail copy where Gmail
    // would keep one; only the Inbox side is checked.)
    let again = p
        .archive_for_undo("unused", &new_uid.to_string())
        .await
        .expect("re-archive");
    assert_eq!(again, ArchiveOutcome::Archived(h), "same Gmail message id");
    assert!(server.mailbox_uids("INBOX").is_empty());
}

#[tokio::test]
async fn gmail_undo_of_a_message_no_longer_in_all_mail_is_skipped() {
    let server = gmail(vec![], Some(vec![msg(1)])).await;
    let p = provider(server.addr.port());
    let h = UndoHandle::GmailAllMail {
        folder: ALL_MAIL.to_string(),
        gm_msgid: 12345,
    };

    let outcome = p
        .restore_from_archive("unused", "9", &h)
        .await
        .expect("no error");

    assert!(matches!(outcome, RestoreOutcome::Skipped(_)), "{outcome:?}");
    assert!(server.mailbox_uids("INBOX").is_empty(), "nothing copied");
}

#[tokio::test]
async fn gmail_without_an_all_mail_mailbox_leaves_the_message_in_place() {
    let server = gmail(vec![msg(7)], None).await;
    let p = provider(server.addr.port());

    let outcome = p.archive_for_undo("unused", "7").await.expect("no error");

    assert!(
        matches!(outcome, ArchiveOutcome::Skipped(ref why) if why.contains("All Mail")),
        "{outcome:?}"
    );
    assert_eq!(server.mailbox_uids("INBOX"), vec![7], "not moved");
}

#[tokio::test]
async fn plain_archive_on_gmail_also_goes_to_all_mail() {
    // `archive_message` is what rules, the cleanup worker and the emails
    // API call; on Gmail it must not try the missing "Archive" mailbox.
    let server = gmail(vec![msg(7)], Some(vec![])).await;
    let p = provider(server.addr.port());

    p.archive_message("unused", "7").await.expect("archive");

    assert!(server.mailbox_uids("INBOX").is_empty());
    assert_eq!(server.mailbox_uids(ALL_MAIL).len(), 1);
}

#[tokio::test]
async fn non_gmail_servers_still_archive_by_message_id() {
    let mut seed = HashMap::new();
    seed.insert("INBOX".to_string(), vec![msg(7)]);
    seed.insert("Archive".to_string(), vec![]);
    let server =
        FakeImapServer::spawn_with_mailboxes_and_capabilities(seed, &["MOVE", "UIDPLUS"]).await;
    let p = provider(server.addr.port());

    let outcome = p.archive_for_undo("unused", "7").await.expect("archive");

    assert!(
        matches!(
            outcome,
            ArchiveOutcome::Archived(UndoHandle::ImapMessageId { ref folder, .. }) if folder == "Archive"
        ),
        "{outcome:?}"
    );
}
