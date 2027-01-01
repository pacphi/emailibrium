//! EmailProvider trait (DDD-005: Anti-Corruption Layer).
//!
//! All email providers are abstracted behind this trait so that provider-specific
//! APIs never leak into the domain. Each implementation translates between the
//! provider's REST API and the domain model types.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use super::types::{EmailMessage, EmailPage, ListParams, OAuthTokens};

/// Whether a move target is a folder (exclusive location) or label (additive tag).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum MoveKind {
    Folder,
    Label,
}

/// A folder or label available for an account.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderOrLabel {
    pub id: String,
    pub name: String,
    pub kind: MoveKind,
    pub is_system: bool,
}

/// What undo needs to find an archived message again, saved in the undo
/// journal at archive time.
///
/// Gmail and Outlook ids are stable across an archive, so undo reuses the
/// same id (`SameId`). An IMAP UID is not: it is a number inside one
/// folder, and a move gives the message a new one. So an IMAP archive
/// records the message's `Message-ID` header and the folder it was moved
/// to, and undo searches that folder for it. Gmail over IMAP archives into
/// All Mail and records Gmail's own message id (`X-GM-MSGID`), which stays
/// the same through every move (live probe, 4 Dec 2026).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UndoHandle {
    SameId,
    ImapMessageId {
        folder: String,
        message_id: String,
    },
    /// Gmail over IMAP: the message was moved into All Mail (`folder`, the
    /// mailbox with the `\All` attribute, whose name depends on the
    /// account's language). Undo copies it back to the Inbox.
    GmailAllMail {
        folder: String,
        gm_msgid: u64,
    },
}

/// Result of [`EmailProvider::archive_for_undo`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveOutcome {
    /// Moved; keep this handle to undo it.
    Archived(UndoHandle),
    /// Left where it was, because it could not be undone later (or is no
    /// longer there). The reason is shown to the user.
    Skipped(String),
}

/// Result of [`EmailProvider::restore_from_archive`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreOutcome {
    /// The message is back where sync reads it.
    Restored {
        /// The ID the provider knows the message by now, when the restore
        /// changed it and the new one could be found. An IMAP restore gives
        /// the message a new UID; the caller saves it so the local row keeps
        /// pointing at the message (`crate::db::repoint_provider_message_id`).
        /// `None` means unchanged (Gmail and Outlook ids survive a restore)
        /// or not found: the message is restored either way.
        provider_message_id: Option<String>,
    },
    /// Nothing was moved, because the message could not be found exactly
    /// once. The reason is shown to the user.
    Skipped(String),
}

/// Errors from email provider operations.
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("OAuth error: {0}")]
    OAuthError(String),

    #[error("API request failed: {0}")]
    RequestFailed(String),

    #[error("Token expired and refresh failed: {0}")]
    TokenExpired(String),

    #[error("Rate limited: retry after {retry_after_secs}s")]
    RateLimited { retry_after_secs: u64 },

    #[error("Message not found: {0}")]
    NotFound(String),

    #[error("Provider configuration error: {0}")]
    ConfigError(String),

    #[error("Deserialization error: {0}")]
    ParseError(String),
}

/// Parameters for composing and sending a new email.
pub struct SendDraft<'a> {
    pub to: &'a str,
    pub cc: Option<&'a str>,
    pub bcc: Option<&'a str>,
    pub subject: &'a str,
    pub body_text: Option<&'a str>,
    pub body_html: Option<&'a str>,
}

/// Unified interface for interacting with email providers (DDD-005 ACL).
///
/// Each provider (Gmail, Outlook, IMAP, POP3) implements this trait,
/// translating provider-specific responses into the domain model.
#[async_trait]
pub trait EmailProvider: Send + Sync {
    /// Exchange an authorization code for OAuth tokens.
    async fn authenticate(&self, auth_code: &str) -> Result<OAuthTokens, ProviderError>;

    /// Refresh an expired access token using a refresh token.
    async fn refresh_token(&self, refresh_token: &str) -> Result<OAuthTokens, ProviderError>;

    /// List messages with pagination and optional filters.
    async fn list_messages(
        &self,
        access_token: &str,
        params: &ListParams,
    ) -> Result<EmailPage, ProviderError>;

    /// Get a single message by provider-specific ID.
    async fn get_message(
        &self,
        access_token: &str,
        id: &str,
    ) -> Result<EmailMessage, ProviderError>;

    /// Archive a message (Gmail: remove INBOX label; Outlook: move to Archive).
    async fn archive_message(&self, access_token: &str, id: &str) -> Result<(), ProviderError>;

    /// Permanently delete a message from the provider mailbox with no recovery path.
    /// Gmail: `DELETE /gmail/v1/users/me/messages/{id}`.
    /// Defaults to ConfigError so providers that don't support permanent delete
    /// surface a clear failure rather than silently succeeding.
    async fn delete_message(&self, _access_token: &str, _id: &str) -> Result<(), ProviderError> {
        Err(ProviderError::ConfigError(
            "delete_message not supported by this provider".into(),
        ))
    }

    /// Apply labels/categories to a message.
    async fn label_message(
        &self,
        access_token: &str,
        id: &str,
        labels: &[String],
    ) -> Result<(), ProviderError>;

    /// Remove labels/categories from a message.
    async fn remove_labels(
        &self,
        access_token: &str,
        id: &str,
        labels: &[String],
    ) -> Result<(), ProviderError>;

    /// Create a label/category in the provider if it doesn't exist.
    async fn create_label(&self, access_token: &str, name: &str) -> Result<String, ProviderError>;

    /// List all labels/categories. Returns `Vec<(id, name)>`.
    async fn list_labels(
        &self,
        _access_token: &str,
    ) -> Result<Vec<(String, String)>, ProviderError> {
        Err(ProviderError::ConfigError(
            "list_labels not supported by this provider".into(),
        ))
    }

    /// Delete a label/category definition by ID.
    async fn delete_label(
        &self,
        _access_token: &str,
        _label_id: &str,
    ) -> Result<(), ProviderError> {
        Err(ProviderError::ConfigError(
            "delete_label not supported by this provider".into(),
        ))
    }

    /// Move a message back to the inbox (undo archive).
    async fn unarchive_message(&self, _access_token: &str, _id: &str) -> Result<(), ProviderError> {
        Err(ProviderError::ConfigError(
            "unarchive not supported by this provider".into(),
        ))
    }

    /// Archive a message and return what undo needs to find it again.
    /// The default suits providers whose ids survive an archive (Gmail,
    /// Outlook); IMAP overrides it.
    async fn archive_for_undo(
        &self,
        access_token: &str,
        id: &str,
    ) -> Result<ArchiveOutcome, ProviderError> {
        self.archive_message(access_token, id).await?;
        Ok(ArchiveOutcome::Archived(UndoHandle::SameId))
    }

    /// Undo [`Self::archive_for_undo`]. The default handles `SameId`;
    /// a provider that hands out another handle must override this.
    async fn restore_from_archive(
        &self,
        access_token: &str,
        id: &str,
        handle: &UndoHandle,
    ) -> Result<RestoreOutcome, ProviderError> {
        match handle {
            UndoHandle::SameId => {
                self.unarchive_message(access_token, id).await?;
                Ok(RestoreOutcome::Restored {
                    provider_message_id: None,
                })
            }
            UndoHandle::ImapMessageId { .. } | UndoHandle::GmailAllMail { .. } => Err(
                ProviderError::ConfigError("this provider cannot restore an IMAP archive".into()),
            ),
        }
    }

    /// List all available folders and labels for the account.
    async fn list_folders(&self, _access_token: &str) -> Result<Vec<FolderOrLabel>, ProviderError> {
        Err(ProviderError::ConfigError(
            "list_folders not supported by this provider".into(),
        ))
    }

    /// Move a message to a folder or add a label.
    /// For folder moves, removes from the current location.
    /// For label adds, the message stays in its current folder.
    async fn move_message(
        &self,
        _access_token: &str,
        _message_id: &str,
        _target_id: &str,
        _kind: MoveKind,
    ) -> Result<(), ProviderError> {
        Err(ProviderError::ConfigError(
            "move_message not supported by this provider".into(),
        ))
    }

    /// Mark a message as read or unread on the provider.
    /// Gmail: add/remove UNREAD label. Outlook: PATCH isRead.
    async fn mark_read(
        &self,
        _access_token: &str,
        _message_id: &str,
        _read: bool,
    ) -> Result<(), ProviderError> {
        Err(ProviderError::ConfigError(
            "mark_read not supported by this provider".into(),
        ))
    }

    /// Star/flag a message on the provider. Gmail: add STARRED label.
    /// Outlook: set flag.flagStatus to "flagged".
    async fn star_message(
        &self,
        _access_token: &str,
        _message_id: &str,
        _starred: bool,
    ) -> Result<(), ProviderError> {
        Err(ProviderError::ConfigError(
            "star_message not supported by this provider".into(),
        ))
    }

    /// Send a new email message.
    /// Returns the provider-assigned message ID.
    async fn send_message(
        &self,
        _access_token: &str,
        _draft: &SendDraft<'_>,
    ) -> Result<String, ProviderError> {
        Err(ProviderError::ConfigError(
            "send_message not supported by this provider".into(),
        ))
    }

    /// Reply to an existing message by provider message ID.
    /// Returns the provider-assigned message ID of the sent reply.
    async fn reply_to_message(
        &self,
        _access_token: &str,
        _message_id: &str,
        _body_text: Option<&str>,
        _body_html: Option<&str>,
    ) -> Result<String, ProviderError> {
        Err(ProviderError::ConfigError(
            "reply_to_message not supported by this provider".into(),
        ))
    }

    /// Forward a message to a new recipient.
    /// Returns the provider-assigned message ID of the forwarded message.
    async fn forward_message(
        &self,
        _access_token: &str,
        _message_id: &str,
        _to: &str,
    ) -> Result<String, ProviderError> {
        Err(ProviderError::ConfigError(
            "forward_message not supported by this provider".into(),
        ))
    }
}
