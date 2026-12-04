//! Opt-in live probe: what "archive" and "undo" really do to a message in a
//! Gmail Inbox over IMAP (asked for by Chris, 4 Dec 2026).
//!
//! Google's IMAP pages do not say how to archive over IMAP, or what happens
//! when a message leaves All Mail, so this probe watches one synthetic
//! message through three archive/undo pairs and prints where it is after
//! each step: its UID in each mailbox, its Gmail labels (`X-GM-LABELS`) and
//! its Gmail message id (`X-GM-MSGID`).
//!
//! - A: remove the `\Inbox` label, then add it back from All Mail.
//! - B: `UID MOVE` INBOX -> All Mail, then `UID COPY` All Mail -> INBOX.
//! - C: what the app does today: `UID MOVE` INBOX -> "Archive", then back.
//!   Run only when a mailbox named exactly "Archive" exists; nothing is
//!   created.
//!
//! What it writes: one message (`Message-ID:
//! <emailibrium-gmail-probe-<id>@test.invalid>`, marked read, dated
//! 1 Jan 2001 so it sorts far down the Inbox) appended to INBOX. Every
//! command after that names only that message's UID, found by an exact
//! search for its unique Message-ID. Cleanup always runs: it copies the
//! message to Trash and permanently deletes that one UID there with
//! `UID EXPUNGE`, then checks INBOX, All Mail, Trash and "Archive" and
//! prints anything left behind.
//!
//! The live test is `#[ignore]`d and needs every setting below; a missing
//! one is an error, never a skip-pass. `EMAILIBRIUM_TEST_IMAP_ALLOW_INBOX`
//! must be exactly `yes`, because the message sits in the real Inbox for
//! the length of the run. The probe refuses a server that is not Gmail
//! (`X-GM-EXT-1`) before writing anything. Credentials are never printed.
//! `scripts/gmail-archive-probe.sh` asks for the app password without
//! echo and writes the output to a file.

#[path = "fake_imap/mod.rs"]
mod fake_imap;

use std::collections::HashMap;
use std::time::Duration;

use async_imap::types::NameAttribute;
use futures::TryStreamExt;

use emailibrium::email::imap::{
    ImapAuth, ImapConfig, ImapEncryption, ImapProvider, ImapSession, ProviderProfile,
};

use fake_imap::{FakeImapServer, FixtureMessage};

const LIVE_TIMEOUT: Duration = Duration::from_secs(180);
const INBOX: &str = "INBOX";
/// The archive folder every IMAP account is configured with today.
const APP_ARCHIVE: &str = "Archive";

const KEYS: [&str; 5] = [
    "EMAILIBRIUM_TEST_IMAP_HOST",
    "EMAILIBRIUM_TEST_IMAP_PORT",
    "EMAILIBRIUM_TEST_IMAP_ENCRYPTION",
    "EMAILIBRIUM_TEST_IMAP_USERNAME",
    "EMAILIBRIUM_TEST_IMAP_ALLOW_INBOX",
];
const PASSWORD: &str = "EMAILIBRIUM_TEST_IMAP_PASSWORD";

// Deliberately no Debug implementation: credentials must never enter output.
struct Settings {
    host: String,
    port: u16,
    encryption: ImapEncryption,
    username: String,
    password: String,
}

#[derive(Debug, thiserror::Error)]
enum ProbeError {
    #[error("required test setting is missing: {0}")]
    MissingConfiguration(&'static str),
    #[error("test setting is invalid: {0}")]
    InvalidSetting(&'static str),
    #[error("EMAILIBRIUM_TEST_IMAP_ALLOW_INBOX must be exactly `yes`: this probe writes to INBOX")]
    InboxNotAllowed,
    #[error("the server is not Gmail (no X-GM-EXT-1); nothing was written")]
    NotGmail,
    #[error("{0} failed")]
    Stage(&'static str),
    #[error("probe timed out")]
    Timeout,
}

fn settings(get: impl Fn(&str) -> Option<String>) -> Result<Settings, ProbeError> {
    let required = |key: &'static str| {
        get(key)
            .filter(|v| !v.trim().is_empty())
            .ok_or(ProbeError::MissingConfiguration(key))
    };
    for key in KEYS {
        required(key)?;
    }
    if required("EMAILIBRIUM_TEST_IMAP_ALLOW_INBOX")? != "yes" {
        return Err(ProbeError::InboxNotAllowed);
    }
    let encryption = match required("EMAILIBRIUM_TEST_IMAP_ENCRYPTION")?.as_str() {
        "ssl" => ImapEncryption::Ssl,
        "tls" => ImapEncryption::StartTls,
        "none" => ImapEncryption::Plaintext,
        _ => {
            return Err(ProbeError::InvalidSetting(
                "EMAILIBRIUM_TEST_IMAP_ENCRYPTION",
            ))
        }
    };
    Ok(Settings {
        host: required("EMAILIBRIUM_TEST_IMAP_HOST")?,
        port: required("EMAILIBRIUM_TEST_IMAP_PORT")?
            .parse()
            .map_err(|_| ProbeError::InvalidSetting("EMAILIBRIUM_TEST_IMAP_PORT"))?,
        encryption,
        username: required("EMAILIBRIUM_TEST_IMAP_USERNAME")?,
        password: get(PASSWORD)
            .filter(|v| !v.is_empty())
            .ok_or(ProbeError::MissingConfiguration(PASSWORD))?,
    })
}

async fn session(s: &Settings) -> Result<ImapSession, ProbeError> {
    ImapProvider::new(ImapConfig {
        host: s.host.clone(),
        port: s.port,
        encryption: s.encryption,
        username: s.username.clone(),
        auth: ImapAuth::Password(s.password.clone()),
        profile: ProviderProfile::Generic,
        mailbox: INBOX.to_string(),
        archive_folder: APP_ARCHIVE.to_string(),
        smtp_host: None,
        smtp_port: 587,
        pinned_addr: None,
    })
    .open_session_for_tests()
    .await
    .map_err(|_| ProbeError::Stage("login"))
}

/// Where the synthetic message is in one mailbox.
#[derive(Debug, Clone, PartialEq)]
struct Sighting {
    mailbox: String,
    uid: u32,
    labels: Option<Vec<String>>,
    gm_msgid: Option<u64>,
}

/// Special mailboxes found by LIST attribute (their names are localized).
#[derive(Debug, Default)]
struct Layout {
    all_mail: Option<String>,
    trash: Option<String>,
    app_archive_exists: bool,
}

impl Layout {
    fn watched(&self) -> Vec<String> {
        let mut out = vec![INBOX.to_string()];
        out.extend(self.all_mail.clone());
        out.extend(self.trash.clone());
        if self.app_archive_exists {
            out.push(APP_ARCHIVE.to_string());
        }
        out
    }
}

async fn layout(sess: &mut ImapSession) -> Result<Layout, ProbeError> {
    let names = sess
        .list(Some(""), Some("*"))
        .await
        .map_err(|_| ProbeError::Stage("LIST"))?
        .try_collect::<Vec<_>>()
        .await
        .map_err(|_| ProbeError::Stage("LIST"))?;
    let with = |want: fn(&NameAttribute<'_>) -> bool| {
        names
            .iter()
            .find(|n| n.attributes().iter().any(want))
            .map(|n| n.name().to_string())
    };
    Ok(Layout {
        all_mail: with(|a| matches!(a, NameAttribute::All)),
        trash: with(|a| matches!(a, NameAttribute::Trash)),
        app_archive_exists: names.iter().any(|n| n.name() == APP_ARCHIVE),
    })
}

/// UIDs in `mailbox` whose Message-ID header contains `message_id` (which
/// is a fresh UUID, so a substring hit is this run's message).
async fn uids_in(sess: &mut ImapSession, mailbox: &str, message_id: &str) -> Vec<u32> {
    if sess.examine(mailbox).await.is_err() {
        return Vec::new();
    }
    let mut uids: Vec<u32> = sess
        .uid_search(format!("HEADER Message-ID \"{message_id}\""))
        .await
        .map(|set| set.into_iter().collect())
        .unwrap_or_default();
    uids.sort_unstable();
    uids
}

/// Every place the message is, with its Gmail labels and message id.
/// Read-only: `EXAMINE` and a `FETCH` that sets no flags.
async fn sightings(sess: &mut ImapSession, layout: &Layout, message_id: &str) -> Vec<Sighting> {
    let mut out = Vec::new();
    for mailbox in layout.watched() {
        for uid in uids_in(sess, &mailbox, message_id).await {
            let fetched = match sess
                .uid_fetch(uid.to_string(), "(X-GM-LABELS X-GM-MSGID)")
                .await
            {
                Ok(stream) => stream.try_collect::<Vec<_>>().await.unwrap_or_default(),
                Err(_) => Vec::new(),
            };
            let labels = fetched
                .iter()
                .find_map(|f| f.gmail_labels())
                .map(|ls| ls.iter().map(|l| l.to_string()).collect());
            let gm_msgid = fetched.iter().find_map(|f| f.gmail_msg_id()).copied();
            out.push(Sighting {
                mailbox: mailbox.clone(),
                uid,
                labels,
                gm_msgid,
            });
        }
    }
    out
}

fn describe(step: &str, seen: &[Sighting]) -> String {
    if seen.is_empty() {
        return format!("{step}: NOT FOUND in any watched mailbox");
    }
    let places = seen
        .iter()
        .map(|s| {
            format!(
                "{} uid {} labels {} msgid {}",
                s.mailbox,
                s.uid,
                s.labels
                    .as_ref()
                    .map(|l| format!("{l:?}"))
                    .unwrap_or_else(|| "?".into()),
                s.gm_msgid
                    .map(|m| m.to_string())
                    .unwrap_or_else(|| "?".into()),
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    format!("{step}: {places}")
}

/// The message's one UID in `mailbox`, or a failed stage.
async fn the_uid(
    sess: &mut ImapSession,
    mailbox: &str,
    message_id: &str,
    stage: &'static str,
) -> Result<u32, ProbeError> {
    match uids_in(sess, mailbox, message_id).await.as_slice() {
        [uid] => Ok(*uid),
        _ => Err(ProbeError::Stage(stage)),
    }
}

async fn store(
    sess: &mut ImapSession,
    mailbox: &str,
    uid: u32,
    query: &str,
    stage: &'static str,
) -> Result<(), ProbeError> {
    sess.select(mailbox)
        .await
        .map_err(|_| ProbeError::Stage(stage))?;
    sess.uid_store(uid.to_string(), query)
        .await
        .map_err(|_| ProbeError::Stage(stage))?
        .try_collect::<Vec<_>>()
        .await
        .map_err(|_| ProbeError::Stage(stage))?;
    Ok(())
}

/// A: labels only, no move and no expunge.
async fn exp_a(
    sess: &mut ImapSession,
    layout: &Layout,
    all: &str,
    id: &str,
    lines: &mut Vec<String>,
) -> Result<(), ProbeError> {
    let uid = the_uid(sess, INBOX, id, "locate in INBOX").await?;
    store(sess, INBOX, uid, "-X-GM-LABELS (\\Inbox)", "remove \\Inbox").await?;
    lines.push(describe(
        "A archive (-\\Inbox)",
        &sightings(sess, layout, id).await,
    ));
    let uid = the_uid(sess, all, id, "locate in All Mail").await?;
    store(sess, all, uid, "+X-GM-LABELS (\\Inbox)", "add \\Inbox").await?;
    lines.push(describe(
        "A undo (+\\Inbox)",
        &sightings(sess, layout, id).await,
    ));
    Ok(())
}

/// B: move to All Mail, copy back.
async fn exp_b(
    sess: &mut ImapSession,
    layout: &Layout,
    all: &str,
    id: &str,
    lines: &mut Vec<String>,
) -> Result<(), ProbeError> {
    let uid = the_uid(sess, INBOX, id, "locate in INBOX").await?;
    sess.select(INBOX)
        .await
        .map_err(|_| ProbeError::Stage("select INBOX"))?;
    sess.uid_mv(uid.to_string(), all)
        .await
        .map_err(|_| ProbeError::Stage("move to All Mail"))?;
    lines.push(describe(
        "B archive (MOVE to All Mail)",
        &sightings(sess, layout, id).await,
    ));
    let uid = the_uid(sess, all, id, "locate in All Mail").await?;
    sess.select(all)
        .await
        .map_err(|_| ProbeError::Stage("select All Mail"))?;
    sess.uid_copy(uid.to_string(), INBOX)
        .await
        .map_err(|_| ProbeError::Stage("copy to INBOX"))?;
    lines.push(describe(
        "B undo (COPY to INBOX)",
        &sightings(sess, layout, id).await,
    ));
    Ok(())
}

/// C: today's code path, MOVE to "Archive" and MOVE back.
async fn exp_c(
    sess: &mut ImapSession,
    layout: &Layout,
    id: &str,
    lines: &mut Vec<String>,
) -> Result<(), ProbeError> {
    let uid = the_uid(sess, INBOX, id, "locate in INBOX").await?;
    sess.select(INBOX)
        .await
        .map_err(|_| ProbeError::Stage("select INBOX"))?;
    sess.uid_mv(uid.to_string(), APP_ARCHIVE)
        .await
        .map_err(|_| ProbeError::Stage("move to Archive"))?;
    lines.push(describe(
        "C archive (MOVE to Archive)",
        &sightings(sess, layout, id).await,
    ));
    let uid = the_uid(sess, APP_ARCHIVE, id, "locate in Archive").await?;
    sess.select(APP_ARCHIVE)
        .await
        .map_err(|_| ProbeError::Stage("select Archive"))?;
    sess.uid_mv(uid.to_string(), INBOX)
        .await
        .map_err(|_| ProbeError::Stage("move back"))?;
    lines.push(describe(
        "C undo (MOVE back to INBOX)",
        &sightings(sess, layout, id).await,
    ));
    Ok(())
}

/// Run the three archive/undo pairs, one line per step. Each pair starts
/// only if the message is in INBOX exactly once; a pair that fails is
/// reported and the next one still runs. Errors only when the message has
/// left INBOX for good, so later pairs would be meaningless.
async fn experiments(
    sess: &mut ImapSession,
    layout: &Layout,
    id: &str,
    lines: &mut Vec<String>,
) -> Result<(), ProbeError> {
    lines.push(describe("appended", &sightings(sess, layout, id).await));
    for pair in ['A', 'B', 'C'] {
        if uids_in(sess, INBOX, id).await.len() != 1 {
            lines.push(format!(
                "{pair}: not run, the message is not in INBOX exactly once"
            ));
            return Err(ProbeError::Stage("restore to INBOX"));
        }
        let ran = match (pair, layout.all_mail.clone()) {
            ('A', Some(all)) => exp_a(sess, layout, &all, id, lines).await,
            ('B', Some(all)) => exp_b(sess, layout, &all, id, lines).await,
            ('A' | 'B', None) => {
                lines.push(format!(
                    "{pair}: skipped, no mailbox has the \\All attribute"
                ));
                Ok(())
            }
            _ if layout.app_archive_exists => exp_c(sess, layout, id, lines).await,
            _ => {
                lines.push(
                    "C: skipped, no mailbox named exactly \"Archive\" (today's archive would fail)"
                        .into(),
                );
                Ok(())
            }
        };
        if let Err(e) = ran {
            lines.push(describe(
                &format!("{pair} stopped ({e})"),
                &sightings(sess, layout, id).await,
            ));
        }
    }
    Ok(())
}

/// Permanently delete exactly this run's message: copy every sighting to
/// Trash (on Gmail that takes it out of every label), then flag and
/// `UID EXPUNGE` its UID in Trash. Any copy still left anywhere is then
/// flagged and `UID EXPUNGE`d where it is. Returns what is left afterwards.
async fn cleanup(sess: &mut ImapSession, layout: &Layout, id: &str) -> Vec<Sighting> {
    async fn expunge_one(sess: &mut ImapSession, mailbox: &str, uid: u32) {
        if sess.select(mailbox).await.is_err() {
            return;
        }
        if let Ok(s) = sess.uid_store(uid.to_string(), "+FLAGS (\\Deleted)").await {
            let _ = s.try_collect::<Vec<_>>().await;
        }
        if let Ok(s) = sess.uid_expunge(uid.to_string()).await {
            let _ = s.try_collect::<Vec<_>>().await;
        }
    }

    if let Some(trash) = layout.trash.clone() {
        for s in sightings(sess, layout, id).await {
            if s.mailbox != trash && sess.select(&s.mailbox).await.is_ok() {
                let _ = sess.uid_copy(s.uid.to_string(), &trash).await;
            }
        }
        for uid in uids_in(sess, &trash, id).await {
            expunge_one(sess, &trash, uid).await;
        }
    }
    // Anything still left (no Trash, or a server where copying to Trash
    // does not take the message out of its other mailboxes): remove each
    // remaining UID where it is.
    for s in sightings(sess, layout, id).await {
        expunge_one(sess, &s.mailbox, s.uid).await;
    }
    let _ = sess.examine(INBOX).await;
    sightings(sess, layout, id).await
}

struct Outcome {
    lines: Vec<String>,
    left_behind: Vec<Sighting>,
    result: Result<(), ProbeError>,
}

async fn run_probe(s: &Settings) -> Result<Outcome, ProbeError> {
    let mut sess = session(s).await?;
    let caps = sess
        .capabilities()
        .await
        .map_err(|_| ProbeError::Stage("CAPABILITY"))?;
    if !caps.has_str("X-GM-EXT-1") {
        let _ = sess.logout().await;
        return Err(ProbeError::NotGmail);
    }
    let layout = layout(&mut sess).await?;
    let mut lines = vec![
        format!(
            "capabilities: MOVE={} UIDPLUS={}",
            caps.has_str("MOVE"),
            caps.has_str("UIDPLUS")
        ),
        format!(
            "All Mail (\\All): {}",
            layout.all_mail.as_deref().unwrap_or("none")
        ),
        format!(
            "Trash (\\Trash): {}",
            layout.trash.as_deref().unwrap_or("none")
        ),
        format!("\"Archive\" mailbox exists: {}", layout.app_archive_exists),
    ];

    let id = format!(
        "emailibrium-gmail-probe-{}@test.invalid",
        uuid::Uuid::new_v4().simple()
    );
    let message = format!(
        "From: Emailibrium Probe <probe@test.invalid>\r\n\
         To: {}\r\n\
         Subject: emailibrium archive probe (safe to delete)\r\n\
         Message-ID: <{id}>\r\n\
         Date: Mon, 01 Jan 2001 00:00:00 +0000\r\n\r\n\
         Synthetic message for a live Gmail archive probe.\r\n",
        s.username
    );
    let result = async {
        sess.append(
            INBOX,
            Some("(\\Seen)"),
            Some("\"01-Jan-2001 00:00:00 +0000\""),
            message.as_bytes(),
        )
        .await
        .map_err(|_| ProbeError::Stage("append"))?;
        experiments(&mut sess, &layout, &id, &mut lines).await
    }
    .await;
    if let Err(e) = &result {
        lines.push(format!("stopped: {e}"));
    }
    let left_behind = cleanup(&mut sess, &layout, &id).await;
    let _ = sess.logout().await;
    Ok(Outcome {
        lines,
        left_behind,
        result,
    })
}

#[tokio::test]
#[ignore = "explicit settings required; WRITES one synthetic message to the real INBOX"]
async fn live_gmail_archive_probe() -> Result<(), ProbeError> {
    let s = settings(|key| std::env::var(key).ok())?;
    let outcome = tokio::time::timeout(LIVE_TIMEOUT, run_probe(&s))
        .await
        .map_err(|_| ProbeError::Timeout)??;
    for line in &outcome.lines {
        eprintln!("{line}");
    }
    if outcome.left_behind.is_empty() {
        eprintln!("cleanup: the synthetic message is gone from every watched mailbox");
    } else {
        eprintln!(
            "cleanup INCOMPLETE (delete by hand): {}",
            describe("left", &outcome.left_behind)
        );
    }
    assert!(outcome.left_behind.is_empty(), "cleanup incomplete");
    outcome.result
}

// --- The probe itself, run against the fake IMAP server ------------------
//
// The fake does not model Gmail's archive rules (that is what the live run
// is for). These prove the probe's own safety: it refuses non-Gmail before
// writing, touches no other message, and leaves nothing behind.

fn fake_settings(server: &FakeImapServer) -> Settings {
    Settings {
        host: "127.0.0.1".to_string(),
        port: server.addr.port(),
        encryption: ImapEncryption::Plaintext,
        username: "probe@example.test".to_string(),
        password: "fixture-app-password".to_string(),
    }
}

fn bystander() -> FixtureMessage {
    FixtureMessage::new(
        1,
        "friend@example.com",
        "probe@example.test",
        "A real message",
        "Mon, 26 Oct 2015 09:00:00 -0400",
        "Leave me alone.",
    )
}

async fn gmail_like_fake(with_archive: bool) -> FakeImapServer {
    let mut seed = HashMap::new();
    seed.insert(INBOX.to_string(), vec![bystander()]);
    seed.insert("[Gmail]/All Mail".to_string(), Vec::new());
    seed.insert("[Gmail]/Trash".to_string(), Vec::new());
    if with_archive {
        seed.insert(APP_ARCHIVE.to_string(), Vec::new());
    }
    FakeImapServer::spawn_with_mailboxes_and_capabilities(seed, &["MOVE", "UIDPLUS", "X-GM-EXT-1"])
        .await
}

#[tokio::test]
async fn probe_runs_every_step_and_leaves_only_the_bystander() {
    let server = gmail_like_fake(true).await;
    let before = server.snapshot();

    let outcome = run_probe(&fake_settings(&server)).await.expect("probe");

    // The fake has no Gmail All Mail, so pair A stops at its undo; the
    // point is that B and C still run and nothing is left behind.
    outcome.result.expect("ran to the end");
    assert!(
        outcome.lines.iter().any(|l| l.starts_with("A stopped")),
        "{:#?}",
        outcome.lines
    );
    assert!(
        outcome.lines.iter().any(|l| l.starts_with("B undo")),
        "{:#?}",
        outcome.lines
    );
    assert!(
        outcome.lines.iter().any(|l| l.starts_with("C undo")),
        "{:#?}",
        outcome.lines
    );
    assert!(outcome.left_behind.is_empty(), "{:?}", outcome.left_behind);
    assert_eq!(
        server.snapshot(),
        before,
        "only the bystander remains, untouched"
    );
}

#[tokio::test]
async fn probe_skips_the_current_path_when_archive_does_not_exist() {
    let server = gmail_like_fake(false).await;

    let outcome = run_probe(&fake_settings(&server)).await.expect("probe");

    outcome.result.expect("ran");
    assert!(outcome.lines.iter().any(|l| l.starts_with("C: skipped")));
    assert!(!server.mailbox_exists(APP_ARCHIVE), "never created");
    assert!(outcome.left_behind.is_empty());
    assert_eq!(server.mailbox_uids(INBOX), vec![1]);
}

#[tokio::test]
async fn probe_refuses_a_server_that_is_not_gmail_before_writing() {
    let mut seed = HashMap::new();
    seed.insert(INBOX.to_string(), vec![bystander()]);
    let server =
        FakeImapServer::spawn_with_mailboxes_and_capabilities(seed, &["MOVE", "UIDPLUS"]).await;

    let result = run_probe(&fake_settings(&server)).await;

    assert!(matches!(result, Err(ProbeError::NotGmail)));
    assert_eq!(server.mailbox_uids(INBOX), vec![1], "nothing appended");
}

#[test]
fn every_setting_is_required_and_inbox_writes_need_explicit_yes() {
    let full = |overrides: &[(&str, Option<&str>)]| {
        let mut map: HashMap<&str, Option<&str>> = HashMap::from([
            ("EMAILIBRIUM_TEST_IMAP_HOST", Some("imap.gmail.com")),
            ("EMAILIBRIUM_TEST_IMAP_PORT", Some("993")),
            ("EMAILIBRIUM_TEST_IMAP_ENCRYPTION", Some("ssl")),
            ("EMAILIBRIUM_TEST_IMAP_USERNAME", Some("t@example.test")),
            ("EMAILIBRIUM_TEST_IMAP_ALLOW_INBOX", Some("yes")),
            (PASSWORD, Some("app-password")),
        ]);
        for (k, v) in overrides {
            map.insert(k, *v);
        }
        settings(|key| map.get(key).copied().flatten().map(str::to_string))
    };
    assert!(full(&[]).is_ok());
    for key in KEYS {
        assert!(
            matches!(full(&[(key, None)]), Err(ProbeError::MissingConfiguration(k)) if k == key),
            "{key}"
        );
    }
    assert!(matches!(
        full(&[("EMAILIBRIUM_TEST_IMAP_ALLOW_INBOX", Some("true"))]),
        Err(ProbeError::InboxNotAllowed)
    ));
    assert!(matches!(
        full(&[(PASSWORD, None)]),
        Err(ProbeError::MissingConfiguration(_))
    ));
}
