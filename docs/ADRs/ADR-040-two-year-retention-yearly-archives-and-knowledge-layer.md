# ADR-040: Two-Year Retention, Yearly Archives, and an Archive Knowledge Layer

- **Status:** Accepted (2026-12-02)
- **Date:** 2026-12-02
- **Deciders:** Chris Phillipson (all decisions in §2, including OD-1 to OD-10 and the two §4 gate and Topic rules, decided one at a time on 2026-12-02; Chris accepted the ADR the same day)
- **Related:** ADR-003 (RuVector is the primary vector store, which the knowledge layer reuses), ADR-018 (provider-aware folder and label operations, which carry the reorganization labels), ADR-020 (attachment management), ADR-029 (thread keys and RAG), ADR-030 (plan, apply and undo journal, reused for pruning), ADR-037 (MCP caller identity, which scopes the new archive tools), ADR-038 (authority model, planned) and ADR-039 (header Kind classifier, planned). `docs/plan/mail-agent-2026-10.md` §1, §7, §8, §10 and §11.
- **Supersedes:** The plan's no-delete stance: §1 decision 5, the §11 open-question answer on deletion, and two rows of the §11 decisions log. The plan marks each of those passages as superseded instead of erasing it. Two more passages get a pointer to this ADR but are not superseded: the §8 rule that a reset never deletes (the reset still never deletes; pruning is a separate step) and the §8 monthly retention row (per-rule retention is replaced by the two-year policy, OD-10).
- **Prior decision records:** The decision-record store was searched on 2026-12-02, but recall was unavailable, so it is **unknown** whether any earlier record covers retention or archiving.

## 1. Context

### Situation

The mail-agent plan (Oct 2026) said the agent should never delete mail. The only exception was an opt-in, per-rule trash of old Notifications, and it never applied to the personal account. On 2026-12-02 Chris reversed that stance (§2). Every account will keep only its last two years of mail. Older mail is exported into yearly archives and removed from the server.

Chris also wants those archived years to stay useful, as a second brain that agents can ask about history. Examples: who he worked with in 2019, what he spent with a vendor, or which subscriptions he started and stopped.

### What is true in the code today (checked on `origin/develop` at `5fc3dca`, 2026-12-02)

- **Full-message fetch already exists.** The brief for this ADR said `backend/src/email/imap.rs` fetches only headers. That is only half right. `list_message_headers` (the mail-agent scan path) fetches `BODY.PEEK[HEADER]`. But `list_messages` and `get_message` already fetch whole messages with `UID FETCH … (FLAGS BODY.PEEK[])`. The real gaps for archiving are different:
  - `parse_fetched` parses the bytes into an `EmailMessage` and throws the raw bytes away. An archive needs those exact bytes.
  - Nothing streams a large fetch to disk with a checkpoint so it can resume.
  - Nothing reads Gmail's `X-GM-LABELS` or `X-GM-MSGID`, or finds All Mail through the `\All` special-use flag.
- **Moving to Trash is possible, carefully.** `move_uid` uses `UID MOVE` when the server has it. Otherwise it uses `COPY` + `\Deleted` + `UID EXPUNGE` (UIDPLUS). On a server with neither, it uses a guarded plain `EXPUNGE` (commit `9524104`, #330). That last path works one UID at a time and refuses to run if any other message in the mailbox is marked `\Deleted`. The code comment says iCloud is reported to lack MOVE.
- **`encryption.rs` cannot encrypt an archive yet.** `backend/src/vectors/encryption.rs` offers `derive_key` (Argon2id) and `encrypt_vector` / `decrypt_vector`, which work on `f32` slices. Its key comes from a fixed salt (`emailibrium-vector-encryption-v1`). There is no API for encrypting a byte stream.
- **Reusable parts:**
  - thread keys built from `References` and `X-GM-THRID` (`vectors/thread.rs`, ADR-029)
  - an `email_fts` FTS5 table (`vectors/search.rs`)
  - RuVector collections (ADR-003)
  - the plan, apply and undo journal (ADR-030)
  - the staff tool registry (`backend/src/tools/staff/`)
- **No attachment text extraction exists.** ADR-020 stores and streams attachments but never reads the text inside them.
- **Outlook XOAUTH2** exists only on `origin/milestone-6-providers` (`device_flow.rs`, `XOAuth2Authenticator` in `imap.rs`). It is not merged into `develop`.

### Provider facts this design leans on

| Fact | Source | Status |
| --- | --- | --- |
| Gmail allows 2,500 MB of IMAP download per day per account | [Gmail bandwidth limits](https://support.google.com/a/answer/1071518) | Checked 2026-12-02. Google says limits can change, so `doctor` re-reads the account's behavior instead of trusting the number. |
| Gmail keeps Trash for 30 days, then deletes permanently. Workspace admins get 25 more days to restore. | [Delete or recover Gmail messages](https://support.google.com/mail/answer/7401), [Restore a user's deleted email](https://support.google.com/a/answer/112445) | Checked 2026-12-02 |
| Trash retention on iCloud, Fastmail, Yahoo, Outlook.com and Proton | none checked yet | **Not verified.** Milestone A0 must confirm each one from the vendor's own help page before pruning is enabled for that provider. |

### Opportunity

Pruning cuts storage and noise on the server. It is also the moment to turn ten-plus years of mail into something an agent can search and reason over. That is worth more than a pile of old messages nobody opens.

### Impact if done badly

Once the server copy is gone, the archive is the only copy. A bad export, a lost encryption key, or a single disk failure would destroy mail for good. So this ADR treats safety and recovery as the core of the design, not an add-on.

## 2. Decisions made (Chris, 2026-12-02)

1. **Keep only the last two years of mail in every account.** Older mail is exported to yearly archives and removed from the server. This reverses the plan's no-delete decisions (§1 decision 5, and the §11 rows on deletion and the personal account).
2. **Reorganize first, then export and prune.** Each account is reorganized first: Kind, Topic and State labels are applied through the existing plan, approve, apply and undo flow. Only then is it exported and pruned, so the labels travel into the archive.
3. **The cutoff is a rolling 24 months by `INTERNALDATE`, run monthly (OD-1).** A thread stays on the server whole while its newest message is inside the window.
4. **Pruning follows the §5 pipeline (OD-2).** Export, read back and hash every message, check sizes, re-fetch a 2% sample, then move to Trash, journaled with undo. Trash is never expunged by the agent.
5. **No Kind is exempt from pruning (OD-3).** Starred messages and `State/Enrolled` threads stay on the server until they are unstarred or the enrollment ends.
6. **Archive key custody (OD-4).** A random data key for each account, wrapped by an Argon2id key from the master password and a per-archive salt, plus a one-time offline recovery key shown at setup. Chris consents to the `encryption.rs` change this needs, for this purpose only.
7. **A verified second copy is required before the first prune (OD-5).** The user picks a second location (an external drive or a cloud-synced folder); its hashes are verified before the first prune and re-checked by the monthly `doctor`.
8. **Attachment text includes local OCR (OD-6).** Text, HTML, PDF text layer, `.docx`, `.xlsx`, `.pptx` and `.ics` with pure-Rust parsers, plus local Tesseract OCR for images and scanned PDFs. OCR runs on this machine only.
9. **The knowledge index is separate (OD-7).** A separate `archive.db` (FTS5 and metadata) and a separate RuVector collection for each account, next to the archive.
10. **Archive MCP tools return metadata, digest lines, short snippets and `Message-ID` pointers by default (OD-8).** Full thread text only with the per-account setting `archive.mcp_full_text`, off by default. Sensitive threads are never returned and are indexed for counts only.
11. **Milestone order (OD-9).** A0–A2 (export and prune) right after M6 and the fastnsilver live proof, then M7 (Publish), then A3–A4 (knowledge and insights).
12. **The two-year policy replaces M5's per-rule retention (OD-10).** The monthly `/mail suggest` stops proposing per-rule trash windows, and A2 owns all pruning.
13. **Prune gate: the whole account is reorganized first.** Every era of the plan §8 reset, including the last two years, is applied, not just planned, before any prune runs on that account (§4).
14. **No Topic is added at export for mail older than five years.** The knowledge layer may derive Topic later in its own index; it is never written back into the archive files, which stay write-once (§4).

The sections below give the design. Where they say *proposed*, the detail (such as how Tesseract is installed, or whether OCR runs as a background job) is for its milestone to settle, within these decisions.

## 3. Overview: three layers, one source of truth

```text
 Mail server (last 2 years only)
        │  reorganize (plan → approve → apply → undo)        [§2 decision 2]
        ▼
 ┌─────────────────────────────────────────────────────────────┐
 │ 1. Preservation layer (source of truth, encrypted)          │
 │    account/YYYY: mboxrd + X-Emailibrium-Labels + manifest   │
 └─────────────────────────────────────────────────────────────┘
        │ verified? ──► move to Trash (journaled; undo = move back)
        │ derived (rebuildable at any time from layer 1)
        ▼
 ┌─────────────────────────────────────────────────────────────┐
 │ 2. Knowledge layer: one JSONL record per thread,            │
 │    RuVector embeddings + SQLite FTS, MCP read tools         │
 └─────────────────────────────────────────────────────────────┘
        │ derived
        ▼
 ┌─────────────────────────────────────────────────────────────┐
 │ 3. Insight layer: Markdown digests with YAML front matter   │
 │    and [[wikilinks]], plus a JSON sidecar                   │
 └─────────────────────────────────────────────────────────────┘
```

The rule that holds it together: layer 1 is the only thing that must never be lost. Layers 2 and 3 can always be rebuilt from layer 1, so the code can change them freely.

## 4. Preservation layer

### 4.1 Format: mboxrd per account per year, plus a manifest

- **Logical unit:** one mbox per account per calendar year. "Logical" because it is stored in monthly segments (see below).
- **Format:** `mboxrd`, the variant that escapes every `>*From` line so a round trip returns the exact original bytes.
- **Labels:** each message gets one extra header line at the top: `X-Emailibrium-Labels: Kind/Receipts,Topic/Shopping,\Important`. Gmail Takeout does the same with `X-Gmail-Labels`. The value comes from Gmail `X-GM-LABELS`, or from the folder path plus IMAP keywords on other providers. Values are comma-separated and use RFC 2047 encoding where needed. A new header added at the top does not break DKIM, because DKIM only signs the headers listed in its `h=` tag.
- **Manifest** (`manifest.jsonl`, one line per message):
  - the provider's message identity (`X-GM-MSGID` on Gmail, otherwise the mailbox path, `UIDVALIDITY` and UID)
  - `Message-ID`
  - `INTERNALDATE` and the `Date` header
  - labels
  - `RFC822.SIZE`
  - SHA-256 of the **original server bytes, taken before the label header is added**
  - the segment and byte offset where the message lives
- **Layout on disk:**

```text
archive/<account-id>/<YYYY>/
  YYYY-MM.mbox.enc     # monthly segments; decrypt + concatenate = a valid mboxrd for the year
  manifest.jsonl.enc
  SEALED               # written once the year is fully past the cutoff and verified
```

**Why monthly segments.** Pruning runs every month (open decision OD-1). Appending to one big encrypted file would mean rewriting it each time. Segments are written once and never changed afterwards. `emailibrium archive export --year 2019` decrypts the segments and writes a single plain `2019.mbox` that any mail client can open.

**Compared with the alternatives:**

| Format | For | Against | Verdict |
| --- | --- | --- | --- |
| **mboxrd per year (chosen)** | One file per year. Thunderbird, Apple Mail, `mutt` and Takeout all read it. Easy to encrypt and copy as a unit. | A plain text append format, not random access, so the manifest supplies offsets. | Chosen |
| Maildir (one file per message) | Safe to write concurrently. No escaping problems. | About 100k small files per account, which is slow to encrypt, back up and check. Labels have no standard home, since Maildir flags cover only a few states. | Rejected |
| `.eml` per message | Universal single-message format. | Same file-count problems as Maildir, and labels still need a sidecar. | Rejected. The export command can write `.eml` on demand. |

### 4.2 What gets fetched, per provider

The fetch is `UID FETCH <set> (UID FLAGS INTERNALDATE RFC822.SIZE BODY.PEEK[])`. On Gmail it also asks for `X-GM-LABELS X-GM-MSGID X-GM-THRID`. `PEEK` keeps the export from marking mail as read.

| Provider | Folders read | Duplicates removed by | Notes |
| --- | --- | --- | --- |
| Gmail and Workspace | All Mail only (found by `\All`, never by its localized name) | `X-GM-MSGID` | A label is not a folder, so reading All Mail fetches each message once. Spam and Trash are skipped. The 2,500 MB/day cap makes this a multi-day job. As an illustration only: about 80k messages at an *assumed* 75 KB average is about 6 GB, so about 3 days. A0's `doctor` estimate replaces this guess with the account's real `RFC822.SIZE` total. Hence the checkpoints below. |
| iCloud (unverified) | every folder except Trash, Junk and Drafts | `Message-ID`, then SHA-256 | Reported to lack MOVE, so pruning uses the guarded one-UID path. That path is slow, and the estimate must say so. |
| Fastmail (unverified) | every folder except Trash, Spam and Drafts | `Message-ID`, then SHA-256 | Keywords become labels. |
| Yahoo (unverified) | every folder except Trash, Bulk and Draft | `Message-ID`, then SHA-256 | App password over IMAP. |
| Proton via Bridge (unverified) | All Mail (the one complete folder). The other folders are read only for label names. | `Message-ID`, then SHA-256 | Bridge exposes labels as folders. **This reverses the plan §11 risk row's "skip All Mail" mitigation**, which was written for scanning, where All Mail double-counts. For export, All Mail is the only folder that holds everything once. Re-scan on a `UIDVALIDITY` change, as that row says. |
| Outlook / Microsoft 365 (unverified) | every folder except Deleted Items, Junk and Drafts | not needed, since a message lives in one folder | Needs M6's XOAUTH2 (`milestone-6-providers`) merged first. |

Every row except Gmail is unverified until A0 runs it against a live or fake server. Trash, Junk, Spam and Drafts are found by their special-use flags (`\Trash`, `\Junk`, `\Drafts`, RFC 6154), never by their names, which vary by provider and language. The names in the table are only examples.

Sent mail is archived and pruned like any other mail, because the decision says every account. Drafts are never pruned.

**Where the labels come from.** Labels on the server are not the whole story:

- Plan §7 lets State live only in the ledger on single-folder providers.
- M6 writes keywords only where the mailbox keeps them.

So `X-Emailibrium-Labels` is the union of the server's labels (or folder path plus keywords) and the ledger's Kind, Topic and State for that message.

**What "reorganized" means for the gate.** The reorganize-first decision (§2) needs a test the code can check. **Decided 2 Dec 2026 (Chris):** every era of the account's reset (plan §8), including the last two years, is applied, not just planned, before any prune runs on that account. (The earlier proposal gated only on the eras the prune touches.) That leaves a gap. The §8 reset gives mail older than five years Kind only, with no Topic. **Decided 2 Dec 2026 (Chris):** the archive does not add Topic at export time. The knowledge layer (§6) may assign Topic later as derived data, and it never writes that back into the mbox. Both are part of milestone A2, and both are decided.

**Checkpointing.** The export is a resumable job. It records the last UID it finished for each mailbox and `UIDVALIDITY`, flushed after each segment. If `UIDVALIDITY` changes, the job restarts that mailbox and drops duplicates by message identity. On Gmail, when the account nears the daily cap, the job pauses until the next day and shows an estimate ("2019: 61% exported, about 1 day left"). It never retries in a tight loop.

### 4.3 Encryption

The encryption change stays inside `backend/src/vectors/encryption.rs`, as CLAUDE.md requires, and needs the user's consent, which is collected the first time archiving is enabled. The new API is a chunked stream that encrypts and decrypts with AES-256-GCM:

- 64 KiB chunks
- a nonce for each chunk, made from a random per-file prefix and a counter
- a final-chunk flag, so a cut-off file fails to decrypt instead of decrypting short

The key comes from Argon2id with a **random salt per archive**, not the fixed vector salt. Who holds the key, and how it is recovered, is open decision OD-4. With the server copy gone, losing the key means losing the mail.

## 5. Pruning safety (proposed; the pipeline is OD-2)

Pruning is a write. It goes through the same journal as plan, apply and undo (ADR-030): a hashed plan, an approval, an applied journal, and an undo.

```text
reorganized? ─no─► stop ("apply the reorg plan for this account first")   [§2 decision 2]
     │yes
export year-segment ──► read back + decrypt ──► SHA-256 of every message == manifest?
     │                                              │no ─► stop, nothing on the server touched
     │yes
server check: every UID in the prune set still exists, size matches RFC822.SIZE,
              re-fetch sample matches hash
     │
second archive copy present and verified? (OD-5)
     │yes
plan (hash) ─► approve ─► MOVE to Trash, chunked, journaled ─► undo = MOVE back from Trash
                                                   (only while the provider still has it)
```

- **Undo has to find messages again.** A move gives each message a new UID in Trash, so the journal cannot rely on the old UID. It records the provider identity instead: `X-GM-MSGID` on Gmail, the `COPYUID` response where the server supports UIDPLUS, and `Message-ID` otherwise. Undo moves the message back to its original folder. On Gmail, A0 must check whether a message moved to Trash keeps its labels. If it does not, undo restores them from the manifest.
- **Size check per provider.** Some servers report an estimated `RFC822.SIZE`. A0 checks, per provider, that the reported size equals the length of the fetched bytes. Where it does not, the size check is skipped for that provider and the re-fetch sample is raised to compensate.

- **Checking against the server.** IMAP has no server-side checksum. Proving that the archived bytes match the server means downloading them again. On Gmail that doubles a download that already runs into the daily cap. The proposal is a three-part check:
  1. Read back every message from the archive and compare its hash with the manifest.
  2. Compare every message's server `RFC822.SIZE`, which costs almost nothing.
  3. Re-fetch a random sample of about 2% (at least 200 messages) and compare hashes.

  A full re-fetch can be switched on for anyone who wants it.
- **"Never hard-delete" means precisely this:** the agent never runs an `EXPUNGE` on Trash and never empties Trash. It only moves mail into Trash. The provider then deletes it permanently on its own schedule (30 days on Gmail). **That automatic purge is still permanent deletion,** so the archive must be verified before the move. After the purge window, undo stops working and the archive becomes the only copy. The undo screen shows the date the window closes.
- **Server without MOVE or UIDPLUS (iCloud):** pruning there uses the guarded plain-`EXPUNGE` fallback, one UID at a time. It refuses if anything else in the mailbox is marked `\Deleted`, exactly as `move_uid` already does. A prune on such a server is slow, and the estimate says so.
- **Enabling per account.** The two-year policy applies to every account (§2). Each account's **first** prune run still needs that account to be enabled explicitly, after its first export has been verified. This sets when pruning starts; it is not a way to opt the account out of the policy.
- **Exemptions** (open decision OD-3) and **threads that straddle the cutoff** (open decision OD-1).
- **fastnsilver goes first, with an outside check.** The plan already asks for a manual GYB or Takeout backup of fastnsilver before milestone 3. Before that account's first prune, the archive's message counts for each year are compared with a Takeout export as an independent cross-check.

## 6. Knowledge layer (derived; for agents)

A raw mbox is a poor input for an agent:

- one huge file of MIME parts in base64 and quoted-printable
- reply chains quoted over and over
- signatures and legal footers
- no structure

So the agent never reads the mbox. It reads records **derived** from it.

**One record per thread** in `knowledge/<account>/<YYYY>.jsonl`:

```json
{
  "thread_id": "gm:1782…",
  "account": "acct_…",
  "subject": "Kitchen remodel quote",
  "participants": [{"key": "pat@builder.example", "name": "Pat", "role": "from"}],
  "first": "2019-03-02T14:01:00Z", "last": "2019-04-11T09:30:00Z",
  "kind": "People", "topics": ["Household"], "labels": ["Topic/Household"],
  "message_ids": ["<abc@builder.example>", "…"],
  "text": "Cleaned plain text, newest-last, quoted replies and signatures removed …",
  "attachments": [{"name": "quote.pdf", "mime": "application/pdf", "text": "…"}],
  "sensitive": false
}
```

- **Thread grouping** uses `vectors/thread.rs` (ADR-029): `X-GM-THRID` first, then the root of `References`.
- **Cleaning:**
  - HTML is converted to text
  - quoted replies are removed (`>` lines and "On … wrote:" blocks)
  - signatures are removed (the standard dash-dash-space delimiter line and common patterns)
  - each message keeps its `Message-ID`, so every sentence can be traced back to the exact archived message
- **Attachment text** is extracted locally by pure-Rust parsers, plus local Tesseract OCR for images and scanned PDFs (OD-6, decided). *Proposed, not decided:* OCR runs as a resumable background job after the rest of the index is built, so search works before OCR finishes. How Tesseract is installed and pinned (a project-level dependency, not a change to the machine's global toolchain) is for A3 to propose.
- **Index:** local embeddings in a separate RuVector collection (ADR-003) and a separate SQLite FTS5 table, stored in `archive.db` next to the archive rather than the live database (OD-7). Wiping or re-indexing live mail then never touches history.
- **Access** is through MCP tools, not raw files:
  - `search_archive(query, account?, years?, kind?, topic?)` returns ranked threads
  - `get_thread(thread_id)` returns the record
  - `get_digest(scope)` returns a §7 digest

  All three are read-only staff tools. Their identity scoping is the same as ADR-037: the caller is derived, never supplied. **What text they return to an MCP client is open decision OD-8.** The plan's header-only payload contract and the privacy guarantee mean full email text should not reach a cloud model by default.
- **Sensitive categories** (plan §7: health, legal and similar) are flagged `sensitive: true`. They are excluded from digests and from MCP results. Whether they get indexed at all is part of OD-8.

## 7. Insight layer (derived; for people and agents)

Digests are written locally to `insights/<account>/…` as Markdown with YAML front matter and `[[wikilinks]]`, so an Obsidian or Logseq vault can open the folder as is. Each digest also has a JSON sidecar with the same numbers for agents.

| Digest | Contents |
| --- | --- |
| `years/2019.md` | volume by Kind and Topic, top correspondents, new and lost correspondents, notable threads |
| `topics/Household.md` | per-year trend, key threads, vendors |
| `people/pat-builder.md` | first and last contact, thread count by year, shared topics, open loops at the time of archiving |
| `subscriptions.md` | each sender's lifecycle: first seen, last seen, volume, whether it was ever opened |
| `spend.md` | receipt timeline by vendor and year, from Receipts mail. Amounts only where the receipt states them; nothing is guessed. |
| `open-loops.md` | threads whose last message was someone else's and never answered |

```markdown
---
type: person
key: pat@builder.example
first_contact: 2019-03-02
last_contact: 2021-06-30
threads: 14
topics: [Household]
---
# Pat (builder.example)
Worked with [[Topic/Household]] on the [[2019]] kitchen remodel …
```

- The counts, graphs and timelines are computed with no model at all.
- Written summaries use a **local** model (Ollama, or LM Studio once it ships) by default.
- Sensitive categories never appear by name (plan §7). A test scans the digests for excluded senders, as plan §11 already requires for reports.
- Digests survive pruning by design: they are built from the archive, not from the server.

## 8. Decisions (all decided by Chris, 2 Dec 2026, one at a time)

Each option list starts with the recommended option. "Blocks" names the first milestone (§9) that cannot finish without the answer.

**OD-1. Where exactly is the two-year line, and what about threads that cross it?** *Blocks A2.*

**Decided 2 Dec 2026 (Chris): option 1.**

1. **(Recommended)** Rolling 24 months by `INTERNALDATE`, run monthly. A thread stays on the server whole while its newest message is inside the window. Cost: low. Time: none extra. Risk: a long-running thread keeps some old messages on the server longer, which is harmless.
2. Calendar years: keep the current year plus the previous full year, and prune whole years each January. Cost: lowest. Risk: up to 36 months stay on the server for part of the year, which does not match "only two years".
3. Rolling 24 months per message, splitting threads. Cost: low. Risk: the Gmail thread view shows half-conversations, and replies lose their context on the server.

**OD-2. Pruning pipeline.** *Blocks A2.*

**Decided 2 Dec 2026 (Chris): option 1.**

1. **(Recommended)** As in §5: export, read back and hash every message, check sizes and re-fetch a 2% sample, then move to Trash, journaled with undo. Never `EXPUNGE` Trash. Cost: moderate code. Time: small. A 2% sample of about 6 GB is about 120 MB, about 5% of one day's Gmail cap. Risk: low; a corrupt message outside the sample is caught only by the read-back hash, which proves the archive is self-consistent but not that it matches the server.
2. The same, but re-fetch every message instead of a sample. Cost: the same code. Time: doubles the export window on Gmail (about 3 extra days for fastnsilver). Risk: lowest.
3. Archive with IMAP `COPY` to a local server, or rely on Takeout as the check. Cost: high, since it is manual and per provider. Risk: no automated proof for each message.

**OD-3. Is any mail exempt from pruning?** *Blocks A2.*

**Decided 2 Dec 2026 (Chris): option 1.**

1. **(Recommended)** No Kind is exempt. Starred messages and `State/Enrolled` threads stay on the server until they are unstarred or the enrollment ends. The §7 protected list keeps mail from being *filed*; it does not decide *retention*. Cost: low. Risk: an old receipt needed for a warranty claim must be found in the archive, which search makes easy.
2. Exempt Receipts, security alerts and People. Cost: low. Risk: this keeps much of the most valuable mail on the server and weakens the two-year decision.
3. Nothing is exempt, not even starred mail. Cost: lowest. Risk: surprises a user who stars mail precisely to keep it handy.

**OD-4. Who holds the archive key, and how is it recovered?** *Blocks A1.*

**Decided 2 Dec 2026 (Chris): option 1.**

1. **(Recommended)** A random data key for each account, wrapped by a key derived with Argon2id from the master password and a per-archive salt. A one-time **recovery key** is shown at setup for the user to store offline. Cost: moderate, a change to `encryption.rs` that needs consent. Risk: losing both the password and the recovery key loses the archive, and the setup screen says so in plain words.
2. A random key kept only in the OS keychain. Cost: low. Risk: a new Mac or a reset keychain means every archive is lost.
3. No app encryption; rely on FileVault. Cost: none. Risk: archive copies on external drives or cloud folders sit in the clear, which breaks the plan's encryption-at-rest promise.

**OD-5. Must a second copy exist before the first prune?** *Blocks A2.*

**Decided 2 Dec 2026 (Chris): option 1.**

1. **(Recommended)** Yes. The user picks a second location, such as an external drive or a cloud-synced folder; the files are encrypted, so a cloud folder is acceptable. Its hashes are verified before the first prune and re-checked by the monthly `doctor`. Cost: one setup step. Risk: a little friction once.
2. Warn only: `doctor` reports a missing second copy, but pruning goes ahead. Cost: none. Risk: one disk failure loses mail older than two years for good.
3. Make Time Machine the second copy. Cost: none. Risk: the app cannot verify the backup, and the archive folder may be excluded from it.

**OD-6. How much attachment text to extract.** *Blocks A3.*

**Decided 2 Dec 2026 (Chris): option 2, add local OCR.**

1. **(Recommended)** Text, HTML, PDF text layer, `.docx`, `.xlsx`, `.pptx` and `.ics`, with pure-Rust parsers, a 10 MB per-file cap and no OCR. Cost: about 2 days. Risk: scanned PDFs stay unsearchable.
2. Add local OCR (Tesseract) for images and scanned PDFs. Cost: about 1 extra week plus a system dependency. Risk: slow on 10+ years of mail.
3. No attachment text; index file names only. Cost: none. Risk: receipts and quotes that arrive as PDFs are invisible to search.

**OD-7. Where the knowledge index lives.** *Blocks A3.*

**Decided 2 Dec 2026 (Chris): option 1.**

1. **(Recommended)** A separate `archive.db` (FTS5 and metadata) and a separate RuVector collection for each account, next to the archive. Cost: low. Risk: two indexes to keep healthy, which `doctor` covers.
2. Inside the live database, flagged `archived = true`. Cost: lowest. Risk: a live-mail wipe or re-index can take history with it, and live search gets cluttered.
3. Index files inside each year folder. Cost: moderate. Risk: searching across years has to merge many small indexes.

**OD-8. What archive tools may return to an MCP client.** *Blocks A3.*

**Decided 2 Dec 2026 (Chris): option 1.**

1. **(Recommended)** By default: metadata, digest lines, short snippets (about 300 characters) and `Message-ID` pointers. Full thread text only with a per-account setting `archive.mcp_full_text`, off by default. Sensitive threads are never returned, and they are indexed for counts only. Cost: low. Risk: an agent may need a follow-up ask before it reads a full thread.
2. Full cleaned text to any authenticated MCP client. Cost: none. Risk: archived email reaches a cloud model by default, which breaks the CLAUDE.md privacy guarantee and the plan's header-only contract.
3. No MCP access; the archive is searchable only in the SPA with local models. Cost: none. Risk: loses the agent use case that motivated this ADR.

**OD-9. Where the archive milestones go relative to M7 (Publish).** *Blocks scheduling.*

**Decided 2 Dec 2026 (Chris): option 1.**

1. **(Recommended)** A0–A2 (export and prune) right after M6 and the fastnsilver live proof, then M7, then A3–A4 (knowledge and insights). Cost: none. Risk: Publish ships without the second brain, but nothing in it depends on that.
2. All of A0–A4 before M7. Cost: Publish slips about 5–6 weeks (OCR added a week to A3). Risk: a later Publish.
3. All of A0–A4 after M7. Cost: none. Risk: the reversed retention stance would ship undocumented, because the docs and the behavior disagree until A2.

**OD-10. How this relates to M5's "retention per rule".** *Blocks A2.*

**Decided 2 Dec 2026 (Chris): option 1.**

1. **(Recommended)** The two-year policy replaces per-rule retention. The monthly `/mail suggest` stops proposing per-rule trash windows, and A2 owns all pruning. Cost: removes code. Risk: none known.
2. Keep both: a rule can prune *sooner* than two years, for example noisy alerts after 90 days. Cost: two retention paths to test. Risk: their interaction confuses undo.
3. Keep both with no interaction rules. Risk: two writers can trash the same mail.

## 9. Milestones (proposed; they fit after M6 and the fastnsilver live proof)

| # | Milestone | Deliverable | Exit test |
| --- | --- | --- | --- |
| A0 | Archive readiness | Provider Trash-retention facts verified and cited. `doctor` reports archive size, the Gmail day-cap estimate and the second-copy status. Read `X-GM-LABELS`/`X-GM-MSGID` and `\All`. Raw-byte retention in the IMAP fetch path. | `doctor` shows a correct estimate on fastnsilver; fake-IMAP tests cover `\All` and label reads |
| A1 | Export (no server writes) | Streaming, checkpointed export to encrypted monthly segments, manifest, `X-Emailibrium-Labels`. `archive export` (decrypt to plain mbox or `.eml`). Chunked stream API in `encryption.rs` (OD-4, consent-gated). Reorg-first gate. | fastnsilver years older than 2 years export across several days with resume; the plain mbox opens in Thunderbird and Apple Mail; every hash matches; counts match Takeout |
| A2 | Verify and prune | Verify pipeline (OD-2), second-copy check (OD-5), prune plan, apply and undo over the ADR-030 journal, exemptions (OD-3), monthly cadence (OD-1), per-account enablement | on fastnsilver: one year pruned to Trash, undone, re-applied; undo date shown; nothing ever expunged from Trash (journal + fake-IMAP assert) |
| A3 | Knowledge layer | thread JSONL, cleaning, attachment text (OD-6), `archive.db` and RuVector collection (OD-7), MCP `search_archive`/`get_thread`/`get_digest` (OD-8) | a fixed question set over a golden archive ("who quoted the kitchen remodel in 2019?") returns the right thread with `Message-ID`s that resolve in the mbox; a test proves sensitive threads never leave via MCP |
| A4 | Insight layer | year, topic, person, subscription, spend and open-loop digests; JSON sidecars; local-model summaries | the vault opens in Obsidian with working links; the excluded-sender scan passes; deleting `insights/` and rebuilding gives the same output |

Rough size, at the plan's rate (one experienced engineer with Claude Code, in Rust): A0 3 days, A1 1 week, A2 1 week, A3 2.5 weeks (including OCR, OD-6), A4 1 week. As in the rest of the plan, the schedule risk is live-test time. Gmail's day cap alone makes each fastnsilver export a several-day job.

## 10. Consequences

**Positive**

- Servers hold two years of mail, so they are smaller and quieter.
- History stays fully kept, labelled and searchable, and agents can ask about it without touching the server.
- Layers 2 and 3 can be rebuilt, so they can change freely.
- mboxrd keeps the archive readable without emailibrium.

**Negative**

- The archive becomes the only copy of old mail. Key custody (OD-4) and a second copy (OD-5) become real obligations for the user.
- Gmail's day cap turns each first export into a multi-day job.
- New code in `encryption.rs`, a security-sensitive module.
- Local OCR (OD-6) needs Tesseract installed on the machine, a system dependency the rest of the app does not have. The first OCR run over 10+ years of mail is slow. If OCR runs as the proposed background job (§6), search works before it finishes.
- The plan's "never delete" promise is gone, and user docs must say so plainly when A2 ships.

**Neutral**

- Pruning reuses the existing plan, apply and undo journal, not a new mechanism.
- Outlook pruning waits for M6's XOAUTH2 to merge.

## 11. Alternatives considered

- **Keep everything on the server and only index it** (the old stance). Rejected by Chris's 2026-12-02 decision.
- **Rely on Google Takeout or GYB for preservation.** Rejected as the main path: it covers Google only, is manual, has no per-message proof tied to the prune, and has no label mapping for other providers. Kept as an independent check for fastnsilver.
- **Let agents read the mbox directly.** Rejected for the reasons in §6. It costs many tokens, buries the signal in quoted text, and gives no way to filter sensitive threads before content leaves the machine.
