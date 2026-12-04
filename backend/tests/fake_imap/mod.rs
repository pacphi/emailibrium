//! Minimal in-process IMAP server for integration tests (mail-agent plan,
//! Milestone 0; extended for Milestone 6's provider-adapter conformance
//! suite).
//!
//! This is not a conformant IMAP4rev1 server — it implements only the exact
//! command shapes emailibrium's real `ImapProvider` (built on `async-imap`)
//! sends: `LOGIN`, `AUTHENTICATE XOAUTH2`, `SELECT`/`EXAMINE`, `CREATE`,
//! `UID SEARCH` (including `HEADER Message-ID "<id>"`), `UID FETCH`,
//! `UID COPY`, `UID STORE`, `UID MOVE`, `EXPUNGE`, `UID EXPUNGE`, `LOGOUT`.
//! It never validates
//! credentials (LOGIN or XOAUTH2) — the point is to exercise the real
//! client code against a real (if tiny) wire-protocol server, not to test
//! auth failure paths (those are covered by the config-validation unit
//! tests in `src/email/imap.rs`).
//!
//! It tracks real per-UID `\Seen` state across connections: a fetch item
//! without `PEEK` (`RFC822`, `BODY[]`, `BODY[HEADER]`) sets `\Seen` as a side
//! effect, matching real IMAP server behavior (RFC 3501 §6.4.5); a `PEEK`
//! variant never does. This is what proves/disproves "scanning marks nothing
//! read" for the real client code, not a reimplementation of it.
//!
//! Milestone 6 adds real multi-mailbox state (`CREATE`/`UID COPY`/
//! `UID STORE \Deleted`/`EXPUNGE`) so the Proton Bridge (`Labels/*`
//! non-destructive copy) and Outlook (no custom keywords; Kind/Topic
//! redirected to a real folder) adapter paths can be exercised end to end
//! against a real wire protocol, not just unit-tested in isolation.
//! A server spawned with the `X-GM-EXT-1` capability also models Gmail
//! labels (`X-GM-LABELS`): `UID STORE ±X-GM-LABELS (...)` and
//! `UID FETCH ... (X-GM-LABELS)`, stored apart from keywords, as on Gmail,
//! where an IMAP keyword is not a label. Without that capability both are
//! answered `BAD`, and any `STORE` item other than `FLAGS`/`X-GM-LABELS` is
//! always `BAD`, so a client can't write to an item this fixture ignores.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

/// One fixture message: an IMAP UID plus its full raw RFC822 text (headers
/// + blank line + body, CRLF line endings).
#[derive(Clone)]
pub struct FixtureMessage {
    pub uid: u32,
    pub raw: String,
    /// Set by `UID STORE ... +FLAGS (\Deleted)`; cleared by `EXPUNGE`
    /// removing the message. Not part of the original milestone-0 fixture
    /// shape, so it defaults to `false` via `new()`/`with_header()`.
    deleted: bool,
    /// Custom IMAP keywords set by `UID STORE +FLAGS (<keyword> ...)` and
    /// cleared by `-FLAGS`; carried over by COPY/MOVE as a real server does.
    keywords: BTreeSet<String>,
    /// Gmail labels set by `UID STORE +X-GM-LABELS (...)` and cleared by
    /// `-X-GM-LABELS` (only on an `X-GM-EXT-1` server); separate from
    /// `keywords`, as on Gmail.
    gmail_labels: BTreeSet<String>,
}

impl FixtureMessage {
    /// Build a minimal, realistic RFC822 message from header fields. Bodies
    /// are intentionally short — this fixture is about protocol conformance,
    /// not volume.
    #[allow(dead_code)] // see with_header's comment: per-binary usage varies
    pub fn new(
        uid: u32,
        from: &str,
        to: &str,
        subject: &str,
        date_rfc2822: &str,
        body: &str,
    ) -> Self {
        let raw = format!(
            "From: {from}\r\nTo: {to}\r\nSubject: {subject}\r\nDate: {date_rfc2822}\r\nMessage-ID: <fixture-{uid}@fake-imap.test>\r\n\r\n{body}\r\n"
        );
        Self {
            uid,
            raw,
            deleted: false,
            keywords: BTreeSet::new(),
            gmail_labels: BTreeSet::new(),
        }
    }

    /// Insert an extra raw header line (e.g. `Cc` or `List-Unsubscribe`)
    /// before the blank line that separates headers from the body. Added
    /// as a builder method rather than a `new()` parameter so the six
    /// existing milestone-0 call sites don't need updating — milestone 1's
    /// golden-mailbox fixtures are the first to need Cc/List-Unsubscribe.
    // `fake_imap/mod.rs` is included separately, per test binary, via
    // `#[path]` (not a shared library module) — a method or field unused
    // by one binary's particular tests is still live code for another's,
    // so `dead_code` is allowed per-item here rather than silencing the
    // lint for the whole file.
    #[allow(dead_code)]
    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        let insert_at = self.raw.find("\r\n\r\n").unwrap_or(self.raw.len());
        self.raw
            .insert_str(insert_at, &format!("\r\n{name}: {value}"));
        self
    }

    /// Replace the default `Message-ID: <fixture-{uid}@fake-imap.test>`
    /// header with `value`, or drop the header entirely with `None` — for
    /// duplicate, look-alike and missing Message-ID cases.
    #[allow(dead_code)] // see with_header's comment: per-binary usage varies
    pub fn with_message_id(mut self, value: Option<&str>) -> Self {
        let lines: Vec<String> = self
            .raw
            .split("\r\n")
            .scan(true, |in_headers, line| {
                if line.is_empty() {
                    *in_headers = false;
                }
                let is_mid = *in_headers
                    && (line.starts_with("Message-ID:") || line.starts_with("Message-Id:"));
                Some(match (is_mid, value) {
                    (true, Some(v)) => Some(format!("Message-ID: {v}")),
                    (true, None) => None,
                    (false, _) => Some(line.to_string()),
                })
            })
            .flatten()
            .collect();
        self.raw = lines.join("\r\n");
        self
    }

    /// Pre-mark this message `\Deleted` (flagged but not yet expunged), the
    /// state another mail client can leave a message in. A move must never
    /// expunge it as a side effect.
    #[allow(dead_code)] // see with_header's comment: per-binary usage varies
    pub fn marked_deleted(mut self) -> Self {
        self.deleted = true;
        self
    }

    /// Gmail's message id (`X-GM-MSGID`). A real Gmail keeps it the same
    /// in every mailbox and through every move and copy (live probe,
    /// 4 Dec 2026); here it is a hash of the raw message, which `UID COPY`
    /// and `UID MOVE` carry unchanged.
    pub fn gm_msgid(&self) -> u64 {
        // FNV-1a, kept below 2^63 like Gmail's ids.
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in self.raw.bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h >> 1
    }

    /// Extract the raw value of the `Message-ID` header (angle brackets
    /// included), used by `HEADER Message-ID "<id>"` search matching.
    fn message_id(&self) -> Option<String> {
        for line in self.raw.split("\r\n") {
            if let Some(rest) = line
                .strip_prefix("Message-ID:")
                .or_else(|| line.strip_prefix("Message-Id:"))
            {
                return Some(rest.trim().to_string());
            }
            if line.is_empty() {
                break; // end of headers
            }
        }
        None
    }
}

/// One mailbox's message list plus its own UID-allocation counter — real
/// IMAP servers hand out UIDs per-mailbox, which matters once `UID COPY`
/// gives a message a *different* UID in its destination mailbox (the exact
/// behavior `proton_remove_label`'s Message-ID re-lookup depends on).
#[derive(Clone, Default)]
struct Mailbox {
    messages: Vec<FixtureMessage>,
    next_uid: u32,
}

type Mailboxes = Arc<Mutex<HashMap<String, Mailbox>>>;

/// A running fake IMAP server bound to an ephemeral loopback port.
pub struct FakeImapServer {
    pub addr: SocketAddr,
    #[allow(dead_code)] // see with_header's comment: per-binary usage varies
    seen: Arc<Mutex<HashSet<u32>>>,
    #[allow(dead_code)] // see with_header's comment: per-binary usage varies
    mailboxes: Mailboxes,
    #[allow(dead_code)] // see with_header's comment: per-binary usage varies
    permanent_flags: Arc<Mutex<Option<String>>>,
}

impl FakeImapServer {
    /// Bind `127.0.0.1:0` and start serving a single `INBOX` mailbox seeded
    /// with `messages` to any number of incoming connections in the
    /// background. Returns once the listener is bound; the serving loop
    /// runs on spawned tasks.
    #[allow(dead_code)] // see with_header's comment: per-binary usage varies
    pub async fn spawn(messages: Vec<FixtureMessage>) -> Self {
        let next_uid = messages.iter().map(|m| m.uid).max().unwrap_or(0) + 1;
        let mut map = HashMap::new();
        map.insert("INBOX".to_string(), Mailbox { messages, next_uid });
        Self::spawn_with(map, "IMAP4rev1".to_string()).await
    }

    /// Like `spawn`, but seeding an arbitrary set of named mailboxes up
    /// front (milestone 6's conformance suite pre-creates `Labels/*` or
    /// folder mailboxes the way a real account would already have them,
    /// to test COPY/STORE/EXPUNGE against an existing target without also
    /// exercising `CREATE` in the same assertion).
    #[allow(dead_code)] // see with_header's comment: per-binary usage varies
    pub async fn spawn_with_mailboxes(seed: HashMap<String, Vec<FixtureMessage>>) -> Self {
        Self::spawn_with_mailboxes_and_capabilities(seed, &[]).await
    }

    /// Like `spawn_with_mailboxes`, additionally advertising `extra`
    /// capabilities (e.g. `MOVE`, `UIDPLUS`) after `IMAP4rev1`, so a test can
    /// pin which move strategy the client picks.
    #[allow(dead_code)] // see with_header's comment: per-binary usage varies
    pub async fn spawn_with_mailboxes_and_capabilities(
        seed: HashMap<String, Vec<FixtureMessage>>,
        extra: &[&str],
    ) -> Self {
        let mut map = HashMap::new();
        for (name, messages) in seed {
            let next_uid = messages.iter().map(|m| m.uid).max().unwrap_or(0) + 1;
            map.insert(name, Mailbox { messages, next_uid });
        }
        let capabilities = std::iter::once("IMAP4rev1")
            .chain(extra.iter().copied())
            .collect::<Vec<_>>()
            .join(" ");
        Self::spawn_with(map, capabilities).await
    }

    async fn spawn_with(map: HashMap<String, Mailbox>, capabilities: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake IMAP listener");
        let addr = listener.local_addr().expect("fake IMAP local_addr");
        let mailboxes: Mailboxes = Arc::new(Mutex::new(map));
        let seen: Arc<Mutex<HashSet<u32>>> = Arc::new(Mutex::new(HashSet::new()));
        let capabilities: Arc<str> = capabilities.into();
        let permanent_flags: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        {
            let mailboxes = Arc::clone(&mailboxes);
            let seen = Arc::clone(&seen);
            let permanent_flags = Arc::clone(&permanent_flags);
            tokio::spawn(async move {
                loop {
                    let (stream, _peer) = match listener.accept().await {
                        Ok(pair) => pair,
                        Err(_) => break,
                    };
                    let mailboxes = Arc::clone(&mailboxes);
                    let seen = Arc::clone(&seen);
                    let capabilities = Arc::clone(&capabilities);
                    let permanent_flags = Arc::clone(&permanent_flags);
                    tokio::spawn(async move {
                        let _ = serve_connection(
                            stream,
                            &mailboxes,
                            &seen,
                            &capabilities,
                            &permanent_flags,
                        )
                        .await;
                    });
                }
            });
        }

        Self {
            addr,
            seen,
            mailboxes,
            permanent_flags,
        }
    }

    /// Make every later `SELECT` announce `* OK [PERMANENTFLAGS (<flags>)]`,
    /// e.g. `\Seen \Deleted \*` (keywords accepted) or `\Seen \Deleted`
    /// (none). Unset, no `PERMANENTFLAGS` is sent, which RFC 3501 §7.1 says
    /// means every flag is permanent.
    #[allow(dead_code)] // see with_header's comment: per-binary usage varies
    pub fn set_permanent_flags(&self, flags: &str) {
        *self
            .permanent_flags
            .lock()
            .expect("permanent_flags mutex poisoned") = Some(flags.to_string());
    }

    /// Every non-empty mailbox's messages as (Message-ID, keywords), sorted —
    /// what a label/move/undo round trip must restore. UIDs are left out on
    /// purpose: a message moved away and back gets a new UID, as on a real
    /// server. Empty mailboxes are left out too: a folder created by a label
    /// stays behind (empty) after undo, as on a real server.
    #[allow(dead_code)] // see with_header's comment: per-binary usage varies
    pub fn snapshot(&self) -> std::collections::BTreeMap<String, Vec<(String, Vec<String>)>> {
        self.mailboxes
            .lock()
            .expect("mailboxes mutex poisoned")
            .iter()
            .filter(|(_, mb)| !mb.messages.is_empty())
            .map(|(name, mb)| {
                let mut msgs: Vec<(String, Vec<String>)> = mb
                    .messages
                    .iter()
                    .map(|m| {
                        (
                            m.message_id().unwrap_or_default(),
                            m.keywords.iter().cloned().collect(),
                        )
                    })
                    .collect();
                msgs.sort();
                (name.clone(), msgs)
            })
            .collect()
    }

    /// The custom keywords currently set on a message, sorted.
    #[allow(dead_code)] // see with_header's comment: per-binary usage varies
    pub fn keywords(&self, mailbox: &str, uid: u32) -> Vec<String> {
        self.mailboxes
            .lock()
            .expect("mailboxes mutex poisoned")
            .get(mailbox)
            .and_then(|mb| mb.messages.iter().find(|m| m.uid == uid))
            .map(|m| m.keywords.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Gmail labels (`X-GM-LABELS`) on one message, sorted. Always empty on
    /// a server without `X-GM-EXT-1`.
    #[allow(dead_code)] // see with_header's comment: per-binary usage varies
    pub fn gmail_labels(&self, mailbox: &str, uid: u32) -> Vec<String> {
        self.mailboxes
            .lock()
            .expect("mailboxes mutex poisoned")
            .get(mailbox)
            .and_then(|mb| mb.messages.iter().find(|m| m.uid == uid))
            .map(|m| m.gmail_labels.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Whether the fake server's persisted state currently has `\Seen` set
    /// for this UID — the real-side-effect assertion for the `\Seen`
    /// side-effect fix: a `PEEK` fetch must leave this `false`.
    #[allow(dead_code)] // see with_header's comment: per-binary usage varies
    pub fn is_seen(&self, uid: u32) -> bool {
        self.seen
            .lock()
            .expect("seen mutex poisoned")
            .contains(&uid)
    }

    /// The current (non-expunged) UIDs present in a named mailbox, in
    /// insertion order — the conformance suite's read-back for "did the
    /// label land where the adapter claims."
    #[allow(dead_code)] // see with_header's comment: per-binary usage varies
    pub fn mailbox_uids(&self, name: &str) -> Vec<u32> {
        self.mailboxes
            .lock()
            .expect("mailboxes mutex poisoned")
            .get(name)
            .map(|mb| mb.messages.iter().map(|m| m.uid).collect())
            .unwrap_or_default()
    }

    /// Whether a named mailbox exists at all (distinguishes "exists but
    /// empty" from "never created").
    #[allow(dead_code)] // see with_header's comment: per-binary usage varies
    pub fn mailbox_exists(&self, name: &str) -> bool {
        self.mailboxes
            .lock()
            .expect("mailboxes mutex poisoned")
            .contains_key(name)
    }
}

/// Decode one base64 SASL response line. Never fails closed on malformed
/// input in this fixture — credentials are never checked either way (see
/// module docs) — it only needs to consume the line so the connection
/// state machine advances.
fn decode_sasl_line(line: &str) -> Vec<u8> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(line.trim())
        .unwrap_or_default()
}

async fn serve_connection(
    stream: tokio::net::TcpStream,
    mailboxes: &Mailboxes,
    seen: &Arc<Mutex<HashSet<u32>>>,
    capabilities: &str,
    permanent_flags: &Mutex<Option<String>>,
) -> std::io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let gmail = capabilities.split_whitespace().any(|c| c == "X-GM-EXT-1");

    writer.write_all(b"* OK Fake IMAP ready\r\n").await?;

    let mut current_mailbox: Option<String> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            break; // client closed the connection
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            continue;
        }

        let mut parts = trimmed.splitn(3, ' ');
        let tag = parts.next().unwrap_or("*").to_string();
        let cmd = parts.next().unwrap_or("").to_ascii_uppercase();
        let rest = parts.next().unwrap_or("");

        match cmd.as_str() {
            "LOGIN" => {
                // Credentials are never checked — this fixture only proves
                // the real client's wire format round-trips correctly.
                writer
                    .write_all(format!("{tag} OK LOGIN completed\r\n").as_bytes())
                    .await?;
            }
            "AUTHENTICATE" => {
                // SASL XOAUTH2 (milestone 6, Outlook): no real challenge —
                // the client sends its full credential on the first turn
                // regardless of what we send back. One continuation, one
                // client response line, then the final tagged OK.
                writer.write_all(b"+ \r\n").await?;
                let mut resp_line = String::new();
                reader.read_line(&mut resp_line).await?;
                let _ = decode_sasl_line(&resp_line); // never validated, see module docs
                writer
                    .write_all(format!("{tag} OK AUTHENTICATE completed\r\n").as_bytes())
                    .await?;
            }
            "CREATE" => {
                let name = rest.trim().trim_matches('"').to_string();
                mailboxes
                    .lock()
                    .expect("mailboxes mutex poisoned")
                    .entry(name)
                    .or_insert_with(|| Mailbox {
                        messages: Vec::new(),
                        next_uid: 1,
                    });
                writer
                    .write_all(format!("{tag} OK CREATE completed\r\n").as_bytes())
                    .await?;
            }
            "LIST" => {
                // `LIST "" "<pattern>"`: `*` lists every mailbox; anything
                // else matches one name exactly (all this fixture needs).
                let pattern = rest
                    .rsplit_once(' ')
                    .map(|(_, p)| p.trim().trim_matches('"').to_string())
                    .unwrap_or_default();
                let names: Vec<String> = {
                    let guard = mailboxes.lock().expect("mailboxes mutex poisoned");
                    let mut names: Vec<String> = guard
                        .keys()
                        .filter(|n| pattern == "*" || **n == pattern)
                        .cloned()
                        .collect();
                    names.sort();
                    names
                };
                for name in names {
                    // Gmail's special-use mailboxes carry their RFC 6154
                    // attribute; everything else has none.
                    let attrs = match name.as_str() {
                        "[Gmail]/All Mail" => "\\All",
                        "[Gmail]/Trash" => "\\Trash",
                        _ => "",
                    };
                    writer
                        .write_all(format!("* LIST ({attrs}) \"/\" \"{name}\"\r\n").as_bytes())
                        .await?;
                }
                writer
                    .write_all(format!("{tag} OK LIST completed\r\n").as_bytes())
                    .await?;
            }
            "DELETE" => {
                let name = rest.trim().trim_matches('"').to_string();
                let existed = mailboxes
                    .lock()
                    .expect("mailboxes mutex poisoned")
                    .remove(&name)
                    .is_some();
                let reply = if existed {
                    format!("{tag} OK DELETE completed\r\n")
                } else {
                    format!("{tag} NO [NONEXISTENT] no such mailbox\r\n")
                };
                writer.write_all(reply.as_bytes()).await?;
            }
            "APPEND" => {
                // `APPEND <mailbox> [flags] [date] {<n>}`: send a continuation,
                // read exactly <n> bytes of literal, then the trailing CRLF.
                let (name, size) = match rest.rsplit_once(" {") {
                    Some((head, size)) => (
                        // The mailbox is the first word (or quoted string);
                        // optional flags and a date follow it and are ignored.
                        match head.trim().strip_prefix('"') {
                            Some(quoted) => quoted.split('"').next().unwrap_or("").to_string(),
                            None => head.split_whitespace().next().unwrap_or("").to_string(),
                        },
                        size.trim_end_matches('}').parse::<usize>().unwrap_or(0),
                    ),
                    None => (String::new(), 0),
                };
                writer.write_all(b"+ Ready for literal data\r\n").await?;
                let mut literal = vec![0u8; size];
                reader.read_exact(&mut literal).await?;
                let mut crlf = String::new();
                reader.read_line(&mut crlf).await?;
                let reply = {
                    let mut guard = mailboxes.lock().expect("mailboxes mutex poisoned");
                    match guard.get_mut(&name) {
                        Some(mb) => {
                            let uid = mb.next_uid.max(1);
                            mb.next_uid = uid + 1;
                            mb.messages.push(FixtureMessage {
                                uid,
                                raw: String::from_utf8_lossy(&literal).into_owned(),
                                deleted: false,
                                keywords: BTreeSet::new(),
                                gmail_labels: BTreeSet::new(),
                            });
                            format!("{tag} OK [APPENDUID 1 {uid}] APPEND completed\r\n")
                        }
                        None => format!("{tag} NO [TRYCREATE] no such mailbox\r\n"),
                    }
                };
                writer.write_all(reply.as_bytes()).await?;
            }
            "SELECT" | "EXAMINE" => {
                let name = rest.trim().trim_matches('"').to_string();
                // Like a real server, a mailbox that doesn't exist can't be
                // selected (and is never created as a side effect).
                let exists = mailboxes
                    .lock()
                    .expect("mailboxes mutex poisoned")
                    .get(&name)
                    .map(|mb| mb.messages.len());
                let Some(exists) = exists else {
                    writer
                        .write_all(format!("{tag} NO [NONEXISTENT] no such mailbox\r\n").as_bytes())
                        .await?;
                    continue;
                };
                current_mailbox = Some(name);
                writer
                    .write_all(format!("* {exists} EXISTS\r\n").as_bytes())
                    .await?;
                writer.write_all(b"* 0 RECENT\r\n").await?;
                writer
                    .write_all(b"* FLAGS (\\Answered \\Flagged \\Deleted \\Seen \\Draft)\r\n")
                    .await?;
                let permanent = permanent_flags
                    .lock()
                    .expect("permanent_flags mutex poisoned")
                    .clone();
                if let Some(flags) = permanent {
                    writer
                        .write_all(
                            format!("* OK [PERMANENTFLAGS ({flags})] Limited\r\n").as_bytes(),
                        )
                        .await?;
                }
                writer
                    .write_all(b"* OK [UIDVALIDITY 1] UIDs valid\r\n")
                    .await?;
                writer
                    .write_all(
                        format!("* OK [UIDNEXT {}] Predicted next UID\r\n", exists + 1).as_bytes(),
                    )
                    .await?;
                let readwrite = if cmd == "EXAMINE" {
                    "READ-ONLY"
                } else {
                    "READ-WRITE"
                };
                writer
                    .write_all(format!("{tag} OK [{readwrite}] {cmd} completed\r\n").as_bytes())
                    .await?;
            }
            "EXPUNGE" => {
                if let Some(name) = &current_mailbox {
                    let mut guard = mailboxes.lock().expect("mailboxes mutex poisoned");
                    if let Some(mb) = guard.get_mut(name) {
                        mb.messages.retain(|m| !m.deleted);
                    }
                }
                writer
                    .write_all(format!("{tag} OK EXPUNGE completed\r\n").as_bytes())
                    .await?;
            }
            "UID" => {
                let mut sub = rest.splitn(2, ' ');
                let subcmd = sub.next().unwrap_or("").to_ascii_uppercase();
                let subrest = sub.next().unwrap_or("");

                match subcmd.as_str() {
                    "SEARCH" => {
                        handle_uid_search(&tag, subrest, &current_mailbox, mailboxes, &mut writer)
                            .await?;
                    }
                    "FETCH" => {
                        handle_uid_fetch(
                            &tag,
                            subrest,
                            &current_mailbox,
                            mailboxes,
                            seen,
                            gmail,
                            &mut writer,
                        )
                        .await?;
                    }
                    "COPY" => {
                        handle_uid_copy(&tag, subrest, &current_mailbox, mailboxes, &mut writer)
                            .await?;
                    }
                    "STORE" => {
                        handle_uid_store(
                            &tag,
                            subrest,
                            &current_mailbox,
                            mailboxes,
                            gmail,
                            &mut writer,
                        )
                        .await?;
                    }
                    "MOVE" => {
                        handle_uid_move(&tag, subrest, &current_mailbox, mailboxes, &mut writer)
                            .await?;
                    }
                    "EXPUNGE" => {
                        handle_uid_expunge(&tag, subrest, &current_mailbox, mailboxes, &mut writer)
                            .await?;
                    }
                    _ => {
                        writer
                            .write_all(format!("{tag} BAD unknown UID subcommand\r\n").as_bytes())
                            .await?;
                    }
                }
            }
            "CAPABILITY" => {
                writer
                    .write_all(format!("* CAPABILITY {capabilities}\r\n").as_bytes())
                    .await?;
                writer
                    .write_all(format!("{tag} OK CAPABILITY completed\r\n").as_bytes())
                    .await?;
            }
            "LOGOUT" => {
                writer.write_all(b"* BYE logging out\r\n").await?;
                writer
                    .write_all(format!("{tag} OK LOGOUT completed\r\n").as_bytes())
                    .await?;
                break;
            }
            _ => {
                writer
                    .write_all(format!("{tag} BAD unrecognized command\r\n").as_bytes())
                    .await?;
            }
        }
    }
    Ok(())
}

/// `UID SEARCH <criteria>`. Three shapes are understood: `HEADER Message-ID
/// "<id>"` (matches against the currently-selected mailbox's messages, as
/// a case-insensitive substring of the header value, which is what RFC 3501
/// section 6.4.4 requires of a real server, so callers must compare the hits
/// exactly themselves), `DELETED` (messages marked
/// `\Deleted`, checked before a plain-EXPUNGE move), and everything else, which keeps
/// milestone 0's behavior of matching every seeded message (the only
/// criterion the real client's plain `ALL`-style search ever sent before
/// this milestone).
async fn handle_uid_search(
    tag: &str,
    criteria: &str,
    current_mailbox: &Option<String>,
    mailboxes: &Mailboxes,
    writer: &mut (impl AsyncWriteExt + Unpin),
) -> std::io::Result<()> {
    // Scoped so the std MutexGuard is gone before the first `.await`.
    let uids: Vec<u32> = {
        let guard = mailboxes.lock().expect("mailboxes mutex poisoned");
        let mb = current_mailbox.as_ref().and_then(|n| guard.get(n));

        let upper = criteria.to_ascii_uppercase();
        if upper.starts_with("HEADER MESSAGE-ID") {
            let wanted = criteria
                .split_once('"')
                .map(|(_, s)| s.trim_end_matches('"'))
                .unwrap_or("");
            mb.map(|mb| {
                mb.messages
                    .iter()
                    .filter(|m| {
                        m.message_id().is_some_and(|id| {
                            id.to_ascii_lowercase()
                                .contains(&wanted.to_ascii_lowercase())
                        })
                    })
                    .map(|m| m.uid)
                    .collect()
            })
            .unwrap_or_default()
        } else if let Some(id) = upper.trim().strip_prefix("X-GM-MSGID ") {
            let wanted: u64 = id.trim().parse().unwrap_or(0);
            mb.map(|mb| {
                mb.messages
                    .iter()
                    .filter(|m| m.gm_msgid() == wanted)
                    .map(|m| m.uid)
                    .collect()
            })
            .unwrap_or_default()
        } else if upper.trim() == "DELETED" {
            mb.map(|mb| {
                mb.messages
                    .iter()
                    .filter(|m| m.deleted)
                    .map(|m| m.uid)
                    .collect()
            })
            .unwrap_or_default()
        } else {
            mb.map(|mb| mb.messages.iter().map(|m| m.uid).collect())
                .unwrap_or_default()
        }
    };

    let body = uids
        .iter()
        .map(|u| u.to_string())
        .collect::<Vec<_>>()
        .join(" ");
    writer
        .write_all(format!("* SEARCH {body}\r\n").as_bytes())
        .await?;
    writer
        .write_all(format!("{tag} OK UID SEARCH completed\r\n").as_bytes())
        .await?;
    Ok(())
}

async fn handle_uid_fetch(
    tag: &str,
    subrest: &str,
    current_mailbox: &Option<String>,
    mailboxes: &Mailboxes,
    seen: &Arc<Mutex<HashSet<u32>>>,
    gmail: bool,
    writer: &mut (impl AsyncWriteExt + Unpin),
) -> std::io::Result<()> {
    // subrest is "<uid-set> (<data items>)", e.g.
    // "12,34 (FLAGS RFC822)" or "12 (FLAGS BODY.PEEK[HEADER])".
    let mut uid_and_items = subrest.splitn(2, ' ');
    let uidset = uid_and_items.next().unwrap_or("");
    let items_spec = uid_and_items
        .next()
        .unwrap_or("")
        .trim()
        .trim_start_matches('(')
        .trim_end_matches(')');
    let items_upper = items_spec.to_ascii_uppercase();

    if items_upper.contains("X-GM-LABELS") || items_upper.contains("X-GM-MSGID") {
        return fetch_gmail_labels(
            tag,
            uidset,
            &items_upper,
            current_mailbox,
            mailboxes,
            gmail,
            writer,
        )
        .await;
    }

    let wants_header_only = items_upper.contains("BODY.PEEK[HEADER")
        || items_upper.contains("BODY[HEADER")
        || items_upper.contains("RFC822.HEADER");
    let is_peek = items_upper.contains("PEEK");
    let response_attr = if wants_header_only {
        "BODY[HEADER]"
    } else if items_upper.contains("RFC822") {
        "RFC822"
    } else {
        // BODY[] / BODY.PEEK[] (full message, no section).
        "BODY[]"
    };

    let wanted: HashSet<u32> = uidset.split(',').filter_map(|s| s.parse().ok()).collect();

    let messages: Vec<FixtureMessage> = {
        let guard = mailboxes.lock().expect("mailboxes mutex poisoned");
        current_mailbox
            .as_ref()
            .and_then(|n| guard.get(n))
            .map(|mb| mb.messages.clone())
            .unwrap_or_default()
    };

    for (idx, m) in messages.iter().enumerate() {
        if !wanted.contains(&m.uid) {
            continue;
        }
        let seq = idx + 1;

        let payload: &[u8] = if wants_header_only {
            // Header section ends at the blank line separating it from the
            // body (RFC 5322), trailing CRLFCRLF included.
            match m.raw.find("\r\n\r\n") {
                Some(pos) => m.raw.as_bytes()[..pos + 4].as_ref(),
                None => m.raw.as_bytes(),
            }
        } else {
            m.raw.as_bytes()
        };

        // `PEEK` suppresses the implicit \Seen side effect (RFC 3501
        // §6.4.5); anything else sets it, persisted across connections so
        // a later fetch/check sees the real accumulated state.
        let now_seen = if is_peek {
            seen.lock().expect("seen mutex poisoned").contains(&m.uid)
        } else {
            seen.lock().expect("seen mutex poisoned").insert(m.uid);
            true
        };
        let mut flag_list: Vec<String> = Vec::new();
        if now_seen {
            flag_list.push("\\Seen".to_string());
        }
        if m.deleted {
            flag_list.push("\\Deleted".to_string());
        }
        flag_list.extend(m.keywords.iter().cloned());
        let flags = flag_list.join(" ");

        writer
            .write_all(
                format!(
                    "* {seq} FETCH (UID {} FLAGS ({flags}) {response_attr} {{{}}}\r\n",
                    m.uid,
                    payload.len()
                )
                .as_bytes(),
            )
            .await?;
        writer.write_all(payload).await?;
        writer.write_all(b")\r\n").await?;
    }
    writer
        .write_all(format!("{tag} OK UID FETCH completed\r\n").as_bytes())
        .await?;
    Ok(())
}

/// `UID FETCH <uid-set> (X-GM-LABELS X-GM-MSGID)` (either or both) on an
/// `X-GM-EXT-1` server: one untagged `FETCH` per message with just those
/// items, never touching `\Seen`. Any
/// other server, or a mix with body items, is answered `BAD`.
async fn fetch_gmail_labels(
    tag: &str,
    uidset: &str,
    items_upper: &str,
    current_mailbox: &Option<String>,
    mailboxes: &Mailboxes,
    gmail: bool,
    writer: &mut (impl AsyncWriteExt + Unpin),
) -> std::io::Result<()> {
    if !gmail || items_upper.contains("BODY") || items_upper.contains("RFC822") {
        writer
            .write_all(format!("{tag} BAD X-GM-LABELS not supported here\r\n").as_bytes())
            .await?;
        return Ok(());
    }
    let wanted: HashSet<u32> = uidset.split(',').filter_map(|s| s.parse().ok()).collect();
    let lines: Vec<String> = {
        let guard = mailboxes.lock().expect("mailboxes mutex poisoned");
        current_mailbox
            .as_ref()
            .and_then(|n| guard.get(n))
            .map(|mb| {
                mb.messages
                    .iter()
                    .enumerate()
                    .filter(|(_, m)| wanted.contains(&m.uid))
                    .map(|(idx, m)| {
                        let mut items = format!("UID {}", m.uid);
                        if items_upper.contains("X-GM-LABELS") {
                            let labels = m
                                .gmail_labels
                                .iter()
                                .map(|l| format!("\"{l}\""))
                                .collect::<Vec<_>>()
                                .join(" ");
                            items.push_str(&format!(" X-GM-LABELS ({labels})"));
                        }
                        if items_upper.contains("X-GM-MSGID") {
                            items.push_str(&format!(" X-GM-MSGID {}", m.gm_msgid()));
                        }
                        format!("* {} FETCH ({items})\r\n", idx + 1)
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    for line in lines {
        writer.write_all(line.as_bytes()).await?;
    }
    writer
        .write_all(format!("{tag} OK UID FETCH completed\r\n").as_bytes())
        .await?;
    Ok(())
}

/// The items of a parenthesized `STORE` list: bare atoms or quoted strings
/// (no escapes — the client only sends validated atoms, quoted or not).
fn store_list_items(rest: &str) -> Vec<String> {
    let Some(list) = rest
        .split_once('(')
        .and_then(|(_, list)| list.rsplit_once(')'))
        .map(|(list, _)| list)
    else {
        return Vec::new();
    };
    let mut items = Vec::new();
    let mut chars = list.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
        } else if c == '"' {
            chars.next();
            items.push(chars.by_ref().take_while(|&c| c != '"').collect());
        } else {
            let mut item = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() {
                    break;
                }
                item.push(c);
                chars.next();
            }
            items.push(item);
        }
    }
    items
}

/// `UID COPY <uid> <mailbox>` — the mechanism behind Proton's non-destructive
/// label-as-mailbox apply and Outlook's folder redirect. The target mailbox
/// must already exist (real servers reject `COPY` to a nonexistent mailbox
/// with `NO [TRYCREATE]`; emailibrium's adapters always `CREATE` first).
async fn handle_uid_copy(
    tag: &str,
    subrest: &str,
    current_mailbox: &Option<String>,
    mailboxes: &Mailboxes,
    writer: &mut (impl AsyncWriteExt + Unpin),
) -> std::io::Result<()> {
    let mut parts = subrest.splitn(2, ' ');
    let uid: u32 = parts.next().unwrap_or("").parse().unwrap_or(0);
    let target = parts.next().unwrap_or("").trim().trim_matches('"');

    // Scoped so the std MutexGuard is gone before the `.await` below.
    let response = {
        let mut guard = mailboxes.lock().expect("mailboxes mutex poisoned");
        let found = current_mailbox.as_ref().map(|source_name| {
            guard
                .get(source_name)
                .and_then(|mb| mb.messages.iter().find(|m| m.uid == uid).cloned())
        });
        match found {
            None => format!("{tag} NO no mailbox selected\r\n"),
            Some(None) => format!("{tag} NO [NONEXISTENT] UID {uid} not found\r\n"),
            Some(Some(found)) => match guard.get_mut(target) {
                None => format!("{tag} NO [TRYCREATE] mailbox '{target}' does not exist\r\n"),
                Some(target_mb) => {
                    let new_uid = target_mb.next_uid;
                    target_mb.next_uid += 1;
                    target_mb.messages.push(FixtureMessage {
                        uid: new_uid,
                        raw: found.raw,
                        deleted: false,
                        keywords: found.keywords,
                        gmail_labels: found.gmail_labels,
                    });
                    format!("{tag} OK [COPYUID 1 {uid} {new_uid}] COPY completed\r\n")
                }
            },
        }
    };

    writer.write_all(response.as_bytes()).await?;
    Ok(())
}

/// `UID STORE <uid> +FLAGS (...)` / `-FLAGS (...)`. `\Deleted` and custom
/// keywords (any token not starting with `\`) are tracked; other system
/// flags are accepted and silently ignored, matching the "never reject
/// something we don't model" ethos of the rest of this fixture. Like a real
/// server, it does not check `PERMANENTFLAGS` — that is the client's job.
async fn handle_uid_store(
    tag: &str,
    subrest: &str,
    current_mailbox: &Option<String>,
    mailboxes: &Mailboxes,
    gmail: bool,
    writer: &mut (impl AsyncWriteExt + Unpin),
) -> std::io::Result<()> {
    let mut parts = subrest.splitn(2, ' ');
    let uid: u32 = parts.next().unwrap_or("").parse().unwrap_or(0);
    let rest = parts.next().unwrap_or("");
    let item = rest
        .trim_start_matches(['+', '-'])
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();

    if item == "X-GM-LABELS" && gmail {
        let labels = store_list_items(rest);
        if let Some(name) = current_mailbox {
            let mut guard = mailboxes.lock().expect("mailboxes mutex poisoned");
            if let Some(m) = guard
                .get_mut(name)
                .and_then(|mb| mb.messages.iter_mut().find(|m| m.uid == uid))
            {
                for l in labels {
                    if rest.starts_with('+') {
                        m.gmail_labels.insert(l);
                    } else if rest.starts_with('-') {
                        m.gmail_labels.remove(&l);
                    } else {
                        m.gmail_labels.insert(l);
                    }
                }
            }
        }
        writer
            .write_all(format!("{tag} OK UID STORE completed\r\n").as_bytes())
            .await?;
        return Ok(());
    }
    if item != "FLAGS" && item != "FLAGS.SILENT" {
        writer
            .write_all(format!("{tag} BAD unsupported STORE item {item}\r\n").as_bytes())
            .await?;
        return Ok(());
    }
    let upper = rest.to_ascii_uppercase();
    let sets_deleted = upper.starts_with('+') && upper.contains("\\DELETED");
    let clears_deleted = upper.starts_with('-') && upper.contains("\\DELETED");
    let adding = rest.starts_with('+');
    let removing = rest.starts_with('-');
    let keywords: Vec<String> = rest
        .split_once('(')
        .and_then(|(_, list)| list.split_once(')'))
        .map(|(list, _)| list.split_whitespace())
        .into_iter()
        .flatten()
        .filter(|t| !t.starts_with('\\'))
        .map(str::to_string)
        .collect();

    if let Some(name) = current_mailbox {
        let mut guard = mailboxes.lock().expect("mailboxes mutex poisoned");
        if let Some(mb) = guard.get_mut(name) {
            if let Some(m) = mb.messages.iter_mut().find(|m| m.uid == uid) {
                if sets_deleted {
                    m.deleted = true;
                } else if clears_deleted {
                    m.deleted = false;
                }
                for k in &keywords {
                    if adding {
                        m.keywords.insert(k.clone());
                    } else if removing {
                        m.keywords.remove(k);
                    }
                }
            }
        }
    }

    writer
        .write_all(format!("{tag} OK UID STORE completed\r\n").as_bytes())
        .await?;
    Ok(())
}

/// `UID MOVE <uid> <mailbox>` (RFC 6851): moves exactly the named message
/// from the selected mailbox to the target, leaving every other message —
/// including ones already marked `\Deleted` — where it is.
async fn handle_uid_move(
    tag: &str,
    subrest: &str,
    current_mailbox: &Option<String>,
    mailboxes: &Mailboxes,
    writer: &mut (impl AsyncWriteExt + Unpin),
) -> std::io::Result<()> {
    let mut parts = subrest.splitn(2, ' ');
    let uid: u32 = parts.next().unwrap_or("").parse().unwrap_or(0);
    let target = parts.next().unwrap_or("").trim().trim_matches('"');

    // Scoped so the std MutexGuard is gone before the `.await` below.
    let response = {
        let mut guard = mailboxes.lock().expect("mailboxes mutex poisoned");
        match current_mailbox {
            None => format!("{tag} NO no mailbox selected\r\n"),
            Some(_) if !guard.contains_key(target) => {
                format!("{tag} NO [TRYCREATE] mailbox '{target}' does not exist\r\n")
            }
            Some(source_name) => {
                let taken = guard.get_mut(source_name).and_then(|mb| {
                    let pos = mb.messages.iter().position(|m| m.uid == uid)?;
                    Some(mb.messages.remove(pos))
                });
                match taken {
                    None => format!("{tag} NO [NONEXISTENT] UID {uid} not found\r\n"),
                    Some(found) => {
                        let target_mb = guard.get_mut(target).expect("target checked above");
                        let new_uid = target_mb.next_uid;
                        target_mb.next_uid += 1;
                        target_mb.messages.push(FixtureMessage {
                            uid: new_uid,
                            raw: found.raw,
                            deleted: false,
                            keywords: found.keywords,
                            gmail_labels: found.gmail_labels,
                        });
                        format!("{tag} OK [COPYUID 1 {uid} {new_uid}] MOVE completed\r\n")
                    }
                }
            }
        }
    };

    writer.write_all(response.as_bytes()).await?;
    Ok(())
}

/// `UID EXPUNGE <uid-set>` (UIDPLUS, RFC 4315): removes only the named
/// messages, and only if they are marked `\Deleted`. Plain `EXPUNGE` keeps
/// removing every `\Deleted` message in the mailbox, as a real server does.
async fn handle_uid_expunge(
    tag: &str,
    subrest: &str,
    current_mailbox: &Option<String>,
    mailboxes: &Mailboxes,
    writer: &mut (impl AsyncWriteExt + Unpin),
) -> std::io::Result<()> {
    let wanted: HashSet<u32> = subrest
        .trim()
        .split(',')
        .filter_map(|s| s.parse().ok())
        .collect();

    if let Some(name) = current_mailbox {
        let mut guard = mailboxes.lock().expect("mailboxes mutex poisoned");
        if let Some(mb) = guard.get_mut(name) {
            mb.messages
                .retain(|m| !(m.deleted && wanted.contains(&m.uid)));
        }
    }

    writer
        .write_all(format!("{tag} OK UID EXPUNGE completed\r\n").as_bytes())
        .await?;
    Ok(())
}
