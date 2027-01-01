# ADR-018: Provider-Aware Folder and Label Operations

- **Status**: Accepted
- **Date**: 2026-03-25
- **Updated**: 2026-12-04 — After the app undoes an IMAP archive, the local row now follows the message to its new UID, so the next sync keeps one row. See section 8, "One row per message".
- **Updated**: 2026-12-04 — On Gmail over IMAP, archive now moves the message into All Mail (Gmail's own Archive) and undo copies it back, found by Gmail's message id. A live probe on fastnsilver showed there is no "Archive" mailbox there. See section 8, "Archiving on Gmail".
- **Updated**: 2026-12-03 — IMAP undo of an archive now finds the message by its `Message-ID` header, not the UID saved before the move. See section 8, "Undoing an archive".
- **Updated**: 2026-12-02 — On Gmail over IMAP, labels are now written as real Gmail labels (`X-GM-LABELS`), not IMAP keywords. A live run on fastnsilver showed that a keyword written on Gmail is not a Gmail label. See section 8.
- **Updated**: 2026-10-29 — IMAP is now built: single-message moves that never erase other mail, and a label strategy per IMAP provider (mail-agent milestone 6). See section 8.
- **Extends**: DDD-005 (Account Management Domain)

## Context

Email providers have fundamentally different folder/label semantics:

- **Gmail** uses labels (multiple per message, additive). System labels: `INBOX`, `SENT`, `TRASH`, `SPAM`, `STARRED`, `DRAFT`. Custom labels are user-created and can be nested.
- **Outlook** uses folders (exclusive -- a message lives in one folder) plus categories (additive, similar to labels). System folders: `Inbox`, `Drafts`, `Sent Items`, `Deleted Items`, `Archive`, `Junk Email`.
- **IMAP** uses mailbox folders (exclusive). Standard folders: `INBOX`, `Sent`, `Trash`, `Drafts`. Many servers also keep custom keywords on a message (additive, like labels) — whether a mailbox keeps them is announced per mailbox in `PERMANENTFLAGS` (RFC 3501 section 7.1). Proton Mail Bridge shows Proton labels as folders under `Labels/`; Outlook over IMAP keeps no custom keywords.
- **POP3** has no server-side folder concept. Messages are downloaded and deleted from the server; organization is entirely local.

Without a provider-aware abstraction layer, every UI component and API handler would need provider-specific branching logic. This violates the open/closed principle and makes adding new providers disproportionately expensive.

## Decision

### 1. Unified Type System

Introduce a `MoveKind` enum to distinguish the two fundamental operations:

- `MoveKind::Folder` -- exclusive move (message leaves its current container)
- `MoveKind::Label` -- additive tag (message gains an additional classification)

Introduce a `FolderOrLabel` struct as the unified type returned by all providers:

```rust
pub struct FolderOrLabel {
    pub id: String,          // Provider-specific identifier
    pub name: String,        // Human-readable display name
    pub kind: MoveKind,      // Folder or Label
    pub is_system: bool,     // true for provider-defined, false for user-created
}
```

### 2. EmailProvider Trait Extensions

Add `list_folders`, `move_message`, and `star_message` to the `EmailProvider` trait. All three have default implementations that return `Err(ProviderError::NotSupported)` for backward compatibility, so existing providers (POP3, future providers) compile without changes.

```rust
#[async_trait]
pub trait EmailProvider: Send + Sync {
    // ... existing methods ...

    async fn list_folders(&self, account_id: &str) -> Result<Vec<FolderOrLabel>, ProviderError> {
        Err(ProviderError::NotSupported("list_folders"))
    }

    async fn move_message(&self, message_id: &str, target_id: &str, kind: MoveKind) -> Result<(), ProviderError> {
        Err(ProviderError::NotSupported("move_message"))
    }

    async fn star_message(&self, message_id: &str, starred: bool) -> Result<(), ProviderError> {
        Err(ProviderError::NotSupported("star_message"))
    }
}
```

### 3. Gmail Implementation

- `list_folders`: Calls the Gmail Labels API (`GET /gmail/v1/users/me/labels`). Returns both system labels (`INBOX`, `SENT`, `TRASH`, `SPAM`, `STARRED`, `DRAFT`) and user-created labels. All are returned with `kind: MoveKind::Label`.
- `move_message`: Uses the Gmail modify endpoint (`POST /gmail/v1/users/me/messages/{id}/modify`) to add the target label and remove `INBOX` when the intent is a folder-like move. For label-only additions, only the `addLabelIds` field is populated.
- `star_message`: Adds or removes the `STARRED` label via the same modify endpoint.

### 4. Outlook Implementation

- `list_folders`: Combines two Graph API calls -- `GET /me/mailFolders` (returns folders with `kind: MoveKind::Folder`) and `GET /me/outlook/masterCategories` (returns categories with `kind: MoveKind::Label`). Results are merged into a single `Vec<FolderOrLabel>`.
- `move_message`: For `MoveKind::Folder`, calls `POST /me/messages/{id}/move` with `destinationId`. For `MoveKind::Label`, calls `PATCH /me/messages/{id}` to update the `categories` array.
- `star_message`: Calls `PATCH /me/messages/{id}` to set `flag.flagStatus` to `"flagged"` or `"notFlagged"`.

### 5. Provider Resolution Helper

Provider-specific logic for resolving account type to provider implementation is extracted to a shared `provider_helpers.rs` module. This avoids duplicating match-on-provider-type blocks across API handlers for move, star, archive, and delete operations.

### 6. Best-Effort Provider Sync

Archive, star, delete, and move operations follow a best-effort sync pattern:

1. Call the provider API first (Gmail, Outlook, IMAP).
2. If the provider call succeeds, update the local database to reflect the change.
3. If the provider call fails (network error, rate limit, token expired), log the failure and still update the local database. The local state change is not blocked by provider failures.
4. Failed provider operations are queued for retry by the existing sync mechanism.

This ensures the UI remains responsive even when provider APIs are slow or unavailable.

### 7. Frontend Integration

The frontend dynamically loads available folders and labels from `GET /api/v1/emails/labels?accountId=X`. The response is grouped and rendered in the move dropdown as:

1. **System folders** (Inbox, Sent, Trash, etc.) -- displayed first, in a fixed order
2. **Custom labels/folders** -- displayed below system items, sorted alphabetically

The frontend does not need to know which provider the account uses. The `kind` field on each `FolderOrLabel` determines whether the move operation sends `MoveKind::Folder` or `MoveKind::Label` in the request body.

### 8. IMAP Implementation (added 2026-10-29)

`ImapProvider` (`backend/src/email/imap.rs`) implements the trait over IMAP for app-password providers (Gmail, Google Workspace, iCloud, Fastmail, Yahoo, Zoho), Proton Mail Bridge, and Outlook with OAuth (XOAUTH2).

**Moving one message** (`archive_message`, `unarchive_message`, `move_message` with `MoveKind::Folder`, and every folder-based label) goes through one helper that touches no other message:

1. `UID MOVE` when the server advertises `MOVE` (RFC 6851).
2. Otherwise `UID COPY`, flag `\Deleted`, then `UID EXPUNGE` of that one UID when the server advertises `UIDPLUS` (RFC 4315).
3. Otherwise (iCloud is reported to lack `MOVE`) a plain `EXPUNGE`, but only when `UID SEARCH DELETED` shows no other message is marked — checked before copying and again just before the expunge. A plain `EXPUNGE` erases every `\Deleted` message in the mailbox, including ones another mail client flagged.

**Labels** follow a `ProviderProfile` stored per account (`connected_accounts.imap_auth_profile`):

| Profile | Apply a label | Remove a label | Kind/Topic | State |
| --- | --- | --- | --- | --- |
| `Generic` on Gmail (server offers `X-GM-EXT-1`) | `STORE +X-GM-LABELS` (a real Gmail label) | `STORE -X-GM-LABELS` | Gmail label | Gmail label |
| `Generic`, mailbox keeps keywords | `STORE +FLAGS` keyword | `STORE -FLAGS` | keyword | keyword |
| `Generic`, mailbox refuses keywords | move into a folder named after the label | refused for Kind/Topic (undo is a move back) | folder | not written (ledger only) |
| `ProtonBridge` | `COPY` into `Labels/<label>` (message stays where it is) | delete that copy (`UID EXPUNGE`) | `Labels/` copy | `Labels/` copy |
| `OutlookImap` | move into a folder named after the label | refused for Kind/Topic (undo is a move back) | folder | not written (ledger only) |

**Gmail.** A `Generic` account is treated as Gmail when the logged-in server offers `X-GM-EXT-1`, checked on every label write. On Gmail an IMAP keyword is stored but is not a label: it is missing from the message's `X-GM-LABELS` and does not show in Gmail (live check on fastnsilver, 2 Dec 2026). So both label writes — `label_message`/`remove_labels` and `move_message` with `MoveKind::Label`, which the plan engine's apply uses — send `UID STORE ±X-GM-LABELS` instead, following [Google's IMAP extensions page](https://developers.google.com/workspace/gmail/imap/imap-extensions). `PERMANENTFLAGS` doesn't apply to Gmail labels, so Gmail never takes the folder route. If `CAPABILITY` can't be read, the write is refused instead of falling back to keywords. Labels pass the same `atom` check as keywords; it rejects `\`, so a label write can never name a Gmail system label such as `\Inbox` or `\Trash`.

A `Generic` mailbox keeps keywords when its `PERMANENTFLAGS` contains `\*`, names the keyword, or is not sent at all (RFC 3501 section 7.1). Every keyword is checked against the RFC 3501 `atom` rule before any `STORE` is sent, so label text can't split into two keywords or inject command text; a label that fails the check is rejected and nothing is written.

**Undoing an archive.** An IMAP UID is a number inside one folder, and a move gives the message a new one, so the UID saved before an archive can name a different message afterwards. IMAP undo therefore finds the message by its `Message-ID` header (decided by Chris, 3 Dec 2026):

1. `archive_for_undo` reads the message's `Message-ID` by UID, moves it, and returns the `Message-ID` and the destination folder. The write tools save both in the undo journal.
2. A message is left in place, and listed with a reason, when undo could not find it again later: it has no `Message-ID`, its `Message-ID` fails the same RFC 5322 check used before any `SEARCH`, or its UID is no longer in the mailbox (so a stale UID never counts as archived).
3. `restore_from_archive` selects the journaled folder (not the current archive setting), searches `HEADER Message-ID`, and re-reads each hit, because that search is a case-insensitive substring match (RFC 3501 section 6.4.4). It moves the message back only when exactly one message has exactly that id; none or several is a skip with a reason, and nothing moves.
4. A skipped message stays in the journal entry, so a later undo can retry it; the entry is marked undone once nothing is left. A journal row with no saved `Message-ID` (written before this change) is skipped for IMAP, never acted on by UID. Gmail and Outlook ids survive an archive, so their undo still uses the same id.

**Archiving on Gmail.** Every IMAP account is configured with the archive folder "Archive", but a Gmail account has no such mailbox, so a move there fails. A live probe on one synthetic message in fastnsilver's Inbox (`backend/tests/live_gmail_archive_probe.rs`, 4 Dec 2026) showed that `UID MOVE` from INBOX to All Mail takes the message out of the Inbox with no label added, which is what Gmail's Archive button does. `UID COPY` from All Mail back to INBOX restores it with nothing moved or expunged out of All Mail. Gmail's message id (`X-GM-MSGID`) and the All Mail UID stayed the same throughout; the INBOX UID changed. So, on a server that offers `X-GM-EXT-1` (decided by Chris, 4 Dec 2026):

1. `archive_message` and `archive_for_undo` move the message into the mailbox with the `\All` attribute (RFC 6154), found by attribute because its name depends on the account's language. If there is none, `archive_message` fails and `archive_for_undo` leaves the message in place with a reason.
2. `archive_for_undo` records the All Mail mailbox name and the message's `X-GM-MSGID`, not its `Message-ID`.
3. `restore_from_archive` selects that mailbox, runs `UID SEARCH X-GM-MSGID`, and `UID COPY`s the one hit to INBOX. No hit, or more than one, is a skip with a reason.
4. Journal rows written before this change (folder "Archive", `Message-ID`) still restore by the `Message-ID` path above.

**One row per message.** Sync creates the local `emails` row with the message's UID as both its `id` and its `message_id`. The `id` never changes. `message_id` is the ID the provider is told: every provider call takes it from one rule, `db::provider_message_id`. An undo gives the message a new UID, so the row has to follow it (stable identity, decided by Chris, 4 Dec 2026):

1. `restore_from_archive` reports the message's new UID in the synced mailbox: on Gmail by `UID SEARCH X-GM-MSGID`, elsewhere by its exact `Message-ID`. It reports none when that lookup fails or does not find exactly one message. The restore has already happened by then, and is never failed for it.
2. The write tools' undo saves the new UID in the row's `message_id` (`db::repoint_provider_message_id`), unless the account already has a row with that UID as its `id`. The row keeps its `id`, category and vector, and the next archive names the message by the new UID.
3. IMAP sync looks for the one row of the account whose `message_id` is the listed UID and whose `id` is not (`db::repointed_row_id`, served by the index from migration 035), and writes the message into that row. No such row, or more than one, stores the message under its own UID as before. Gmail-API and Outlook ids never change, so their sync does not do this lookup.
4. A provider call for a row whose stored ID cannot be read is refused, never sent with the row's own `id` as a guess: the cleanup worker fails that one operation, and `POST /emails/:id/move` returns an error before it connects. An IMAP server answers OK for a UID that no longer exists (RFC 3501 section 6.4.8), so a guessed UID would report a move that never happened.

Not built yet: a move made outside the app (another mail client, or an undo whose new UID could not be read) still leaves the old row behind and a second row for the new UID. A test for it (`imap_resync_after_undo_keeps_one_row_per_message`) is written and failing, but parked and not yet committed. Through the write tools, archiving such an old row again is a skip, not a silent no-op. Points 1 to 4 are tested against the in-process fake IMAP server and SQLite only, not yet against a live mailbox.

A provider-adapter conformance suite (`backend/tests/provider_conformance.rs`) applies the same labels on every profile against an in-process fake IMAP server and checks that undo restores the same mailbox state, and that archive → unarchive does too under each move strategy.

## Consequences

### Positive

- Single UI codebase works identically across Gmail, Outlook, and IMAP accounts
- New providers only need to implement the three trait methods; the API layer and frontend are unchanged
- Optimistic local updates with provider sync keep the UI responsive regardless of provider latency
- The `FolderOrLabel` type is extensible (adding fields like `color`, `parent_id` for nested labels) without breaking existing consumers

### Negative

- Folder semantics are not perfectly represented: Gmail's "move to folder" is internally a label add/remove, which means a Gmail message could appear in multiple "folders" if manipulated outside Emailibrium
- POP3 is not built; its trait default methods return `NotSupported`
- A Kind/Topic label that became a folder (Outlook, or a mailbox that refuses keywords) has no undo path in production code yet: `remove_labels` refuses it and `move_message` only moves out of the account's configured mailbox, so moving the message back out of the label folder needs a provider built for that folder
- Gmail over IMAP uses the `Generic` profile, but writes Gmail labels via `X-GM-LABELS` (2 Dec 2026). Label names are limited to the IMAP `atom` characters, so a Topic with a space or a non-ASCII letter is refused on Gmail as on keyword servers. Kind/Topic/State keywords written on a Gmail account before this change stay as hidden keywords; nothing removes them
- On a server with neither `MOVE` nor `UIDPLUS`, a message another client flags as `\Deleted` in the instant between the last check and the plain `EXPUNGE` is lost
- Best-effort sync means local state can temporarily diverge from provider state if retries fail repeatedly

### Neutral

- The `MoveKind` enum may grow in the future (for example, `MoveKind::Category` if a provider distinguishes categories from both folders and labels)
- Provider-specific quirks (Gmail's label nesting, Outlook's well-known folder IDs) are encapsulated within each implementation and do not leak into the unified API

## API Surface

| Method | Endpoint                     | Description                                        |
| ------ | ---------------------------- | -------------------------------------------------- |
| GET    | `/api/v1/emails/labels`      | List folders and labels (`?accountId=X`)           |
| POST   | `/api/v1/emails/:id/move`    | Move email (body: `accountId`, `targetId`, `kind`) |
| POST   | `/api/v1/emails/:id/star`    | Toggle star/flag (provider-aware)                  |
| POST   | `/api/v1/emails/:id/archive` | Archive email (provider-aware)                     |

## Alternatives Considered

### Provider-Specific UI Components

- **Pros**: Exact representation of each provider's semantics, no abstraction leakage
- **Cons**: Triples the frontend code, every new feature must be implemented per-provider, inconsistent UX across accounts
- **Verdict**: Rejected. The abstraction cost is minimal compared to the maintenance cost of per-provider UI code.

### Folder-Only Abstraction (Ignore Labels)

- **Pros**: Simpler model, every provider maps to a flat folder list
- **Cons**: Loses Gmail's multi-label capability entirely, forces Gmail users into a folder mental model that does not match their provider
- **Verdict**: Rejected. The `MoveKind` enum preserves the distinction at minimal complexity cost.

### Synchronous Provider Calls (Block on Failure)

- **Pros**: Local state always matches provider state, no divergence
- **Cons**: UI blocks on slow/failed provider calls, poor UX on flaky networks, operations fail entirely when provider is down
- **Verdict**: Rejected. Best-effort sync with retry is the standard pattern for email clients.
