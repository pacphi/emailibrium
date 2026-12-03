//! `MailWriter` — live, write-capable access to a connected account's real
//! mailbox, for write-capable staff tools (milestone 3).
//!
//! This trait exists only to cross a crate boundary cleanly. `main.rs`
//! declares its own `mod cleanup;` — a second, independent compilation of
//! `src/cleanup/` distinct from this lib crate's `pub mod cleanup { domain;
//! repository; }` (which deliberately does not re-export `orchestrator`:
//! `cleanup::orchestrator::ApplyOrchestrator` and the REST route handlers
//! around it are binary-side concerns). Because Rust gives every crate
//! compilation its own, non-interchangeable copy of a type, a value of
//! `main.rs`'s `cleanup::orchestrator::ApplyOrchestrator` cannot be stored
//! in a struct defined in this lib crate, even though the source is
//! identical.
//!
//! The fix is the standard one for this shape of problem: define the
//! capability as a trait here, in the lib crate, and let the binary provide
//! the implementation, wrapping whatever binary-only types it needs. See
//! `main.rs`'s `OrchestratorMailWriter` for the real implementation, which
//! resolves a live `EmailProvider` via `ApplyOrchestrator`'s existing
//! `provider_factory` — the same hardened, already-wired connection path
//! `AccountWorker` uses for every other apply — rather than reimplementing
//! any provider or connection logic here.

use async_trait::async_trait;
use thiserror::Error;

use crate::email::provider::{ArchiveOutcome, RestoreOutcome, UndoHandle};
use crate::email::types::ProviderKind;

#[derive(Debug, Error)]
pub enum MailWriteError {
    #[error("account not found or not connected: {0}")]
    AccountNotFound(String),
    #[error("provider error: {0}")]
    Provider(String),
}

/// Archive/unarchive a message on the account's real mailbox. Scoped to
/// exactly what milestone 3's write tools need today (era-archive,
/// close-out); label/unlabel is not yet required by any built tool and is
/// deliberately not added speculatively.
///
/// `archive` returns what undo needs to find the message again (an
/// [`UndoHandle`], journaled by the caller), or why the message was left in
/// place. `unarchive` takes the journaled handle, or `None` for a journal
/// row written before handles existed.
#[async_trait]
pub trait MailWriter: Send + Sync {
    async fn archive(
        &self,
        account_id: &str,
        provider_message_id: &str,
    ) -> Result<ArchiveOutcome, MailWriteError>;

    async fn unarchive(
        &self,
        account_id: &str,
        provider_message_id: &str,
        undo: Option<&UndoHandle>,
    ) -> Result<RestoreOutcome, MailWriteError>;
}

/// The undo handle to use for one journaled message, or why it must be
/// skipped. A pure, directly-testable policy check: the real `MailWriter`
/// implementation (`main.rs`'s `OrchestratorMailWriter`) calls this before
/// issuing any real unarchive request.
///
/// IMAP UIDs are numbers inside one folder (`UIDVALIDITY`/`UIDNEXT` per
/// folder), and an archive moves the message to another folder, where it
/// gets a different UID. A UID saved before the archive can name an
/// unrelated message afterwards, so IMAP undo is only ever done by the
/// journaled `Message-ID` (Chris, 3 Dec 2026). A row with no handle (written
/// before 3 Dec 2026) or a `SameId` handle is skipped for IMAP, never acted
/// on. Gmail and Outlook ids survive an archive, so `SameId` is safe there.
pub fn undo_handle_for(
    kind: ProviderKind,
    journaled: Option<&UndoHandle>,
) -> Result<UndoHandle, String> {
    match (kind, journaled) {
        (ProviderKind::Imap, None | Some(UndoHandle::SameId)) => Err(
            "archived without a saved Message-ID, so this IMAP message cannot be found safely \
             after the move; restore it by hand"
                .to_string(),
        ),
        (_, Some(handle)) => Ok(handle.clone()),
        (_, None) => Ok(UndoHandle::SameId),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn imap_handle() -> UndoHandle {
        UndoHandle::ImapMessageId {
            folder: "Archive".to_string(),
            message_id: "<a@example.com>".to_string(),
        }
    }

    #[test]
    fn imap_undo_uses_the_journaled_message_id() {
        assert_eq!(
            undo_handle_for(ProviderKind::Imap, Some(&imap_handle())),
            Ok(imap_handle())
        );
    }

    #[test]
    fn imap_undo_never_falls_back_to_the_saved_uid() {
        assert!(undo_handle_for(ProviderKind::Imap, None).is_err());
        assert!(undo_handle_for(ProviderKind::Imap, Some(&UndoHandle::SameId)).is_err());
    }

    #[test]
    fn gmail_and_outlook_undo_reuse_their_stable_ids() {
        for kind in [ProviderKind::Gmail, ProviderKind::Outlook] {
            assert_eq!(undo_handle_for(kind, None), Ok(UndoHandle::SameId));
            assert_eq!(
                undo_handle_for(kind, Some(&UndoHandle::SameId)),
                Ok(UndoHandle::SameId)
            );
        }
    }
}
