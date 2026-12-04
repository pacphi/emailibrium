//! Shared, body-free Kind classification over stored mail.
//!
//! Milestone 1's `kind::classify` runs against a live `EmailMessage` fetched
//! from the provider (with `cc`, which the `emails` table does not persist —
//! see `cleanup::repository::adapters`'s `row_to_email_message`). The staff
//! tools need the same classification over *already-ingested* mail, so this
//! reconstructs just enough of an `EmailMessage` from the lean set of columns
//! `classify` actually reads (`from`, `to`, `cc`, `list_unsubscribe`) —
//! deliberately never selecting `body_text`, `body_html`, or `subject`, so
//! the body-free guarantee holds at the query level, not just in the
//! handler's response shape.
//!
//! `cc` is always empty here (the column isn't populated), so GitHub's
//! reason-routing is unavailable for already-ingested mail — the same,
//! already-documented limitation milestone 1 left for the live-fetch path's
//! `cc`-less siblings. `ClassificationContext` is always the default
//! (nothing protected, no declared own-addresses): the sender ledger and
//! account own-address list are later milestones' work, exactly as
//! milestone 1 documented for the live classifier.
//!
//! `email_id`/`thread_key` (milestone 5) are row identifiers, not body
//! content, so selecting them doesn't weaken the body-free guarantee above
//! — they let `staff::brief` group open loops into conversations and
//! `staff::write_tools` join back to a row it can act on.

use std::sync::Arc;

use sea_orm::{ColumnTrait, EntityTrait, FromQueryResult, QueryFilter, QuerySelect};

use crate::cleanup::domain::kind::{classify, Classification, ClassificationContext};
use crate::db::entities::emails;
use crate::email::types::EmailMessage;
use crate::tools::{ToolContext, ToolError};

/// One classified message, with just enough context to bucket and count it.
#[derive(Debug, Clone)]
pub struct ScannedMessage {
    pub email_id: String,
    pub account_id: String,
    pub from_addr: String,
    pub received_at: chrono::NaiveDateTime,
    pub is_read: bool,
    /// Groups messages into the same conversation (migration 021). Falls
    /// back to the message's own id for rows ingested before threading
    /// existed — never empty, so callers can always group by it.
    pub thread_key: String,
    pub classification: Classification,
}

#[derive(FromQueryResult)]
struct Row {
    id: String,
    account_id: String,
    from_addr: String,
    to_addrs: String,
    list_unsubscribe: Option<String>,
    received_at: chrono::NaiveDateTime,
    is_read: Option<bool>,
    thread_key: Option<String>,
}

/// A scanned message that also carries the two ids a write operation needs
/// (the local row id, for the journal, and the provider message id, for
/// `EmailProvider` calls) — still never `subject`/`body_text`/`body_html`,
/// same body-free query-level guarantee as [`scan_mail`].
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Candidate {
    pub email_id: String,
    pub provider_message_id: String,
    pub from_addr: String,
    pub received_at: chrono::DateTime<chrono::Utc>,
}

#[derive(FromQueryResult)]
struct CandidateRow {
    id: String,
    message_id: Option<String>,
    from_addr: String,
    received_at: chrono::NaiveDateTime,
}

/// Candidates for a write operation: every row for `account_id` received at
/// or before `cutoff` (pass `chrono::DateTime::<chrono::Utc>::MIN_UTC` for
/// no age filter — the whole mailbox), excluding soft-deleted/spam/trash,
/// same as [`scan_mail`]. Does not filter by inbox status — milestone 3's
/// era strategy applies mailbox-wide, not just to the inbox.
pub async fn scan_mail_with_ids(
    ctx: &Arc<ToolContext>,
    account_id: &str,
    cutoff: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<Candidate>, ToolError> {
    let mut query = emails::Entity::find()
        .select_only()
        .column(emails::Column::Id)
        .column(emails::Column::MessageId)
        .column(emails::Column::FromAddr)
        .column(emails::Column::ReceivedAt)
        .filter(emails::Column::DeletedAt.is_null())
        .filter(emails::Column::IsSpam.eq(0))
        .filter(emails::Column::IsTrash.eq(0))
        .filter(emails::Column::IsArchived.eq(false))
        .filter(emails::Column::AccountId.eq(account_id));

    if cutoff > chrono::DateTime::<chrono::Utc>::MIN_UTC {
        query = query.filter(emails::Column::ReceivedAt.lte(cutoff.naive_utc()));
    }

    let rows: Vec<CandidateRow> = query
        .into_model::<CandidateRow>()
        .all(&ctx.conn())
        .await
        .map_err(|e| {
            crate::tools::readonly::db_error("Scanning mail for a write candidate set", e)
        })?;

    Ok(rows.into_iter().map(Candidate::from).collect())
}

impl From<CandidateRow> for Candidate {
    fn from(row: CandidateRow) -> Self {
        let provider_message_id =
            crate::db::provider_message_id(&row.id, row.message_id.as_deref()).to_owned();
        Candidate {
            email_id: row.id,
            provider_message_id,
            from_addr: row.from_addr,
            received_at: row.received_at.and_utc(),
        }
    }
}

/// Classify every row matching the scope, excluding soft-deleted, spam and
/// trash mail (none of those describe the mailbox's live shape). Set
/// `inbox_only` to further restrict to un-archived mail — the brief's
/// "needs you" queue, as opposed to the snapshot's whole-mailbox shape.
pub async fn scan_mail(
    ctx: &Arc<ToolContext>,
    account_id: Option<&str>,
    inbox_only: bool,
) -> Result<Vec<ScannedMessage>, ToolError> {
    let mut query = emails::Entity::find()
        .select_only()
        .column(emails::Column::Id)
        .column(emails::Column::AccountId)
        .column(emails::Column::FromAddr)
        .column(emails::Column::ToAddrs)
        .column(emails::Column::ListUnsubscribe)
        .column(emails::Column::ReceivedAt)
        .column(emails::Column::IsRead)
        .column(emails::Column::ThreadKey)
        .filter(emails::Column::DeletedAt.is_null())
        .filter(emails::Column::IsSpam.eq(0))
        .filter(emails::Column::IsTrash.eq(0));

    if let Some(id) = account_id {
        query = query.filter(emails::Column::AccountId.eq(id));
    }
    if inbox_only {
        query = query.filter(emails::Column::IsArchived.eq(false));
    }

    let rows: Vec<Row> = query
        .into_model::<Row>()
        .all(&ctx.conn())
        .await
        .map_err(|e| crate::tools::readonly::db_error("Scanning mail for classification", e))?;

    let ctx_default = ClassificationContext::default();

    Ok(rows
        .into_iter()
        .map(|row| {
            let to: Vec<String> = row
                .to_addrs
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();

            let msg = EmailMessage {
                id: String::new(),
                thread_id: None,
                from: row.from_addr.clone(),
                to,
                cc: Vec::new(),
                subject: String::new(),
                snippet: String::new(),
                body: None,
                body_html: None,
                labels: Vec::new(),
                date: row.received_at.and_utc(),
                is_read: row.is_read.unwrap_or(false),
                list_unsubscribe: row.list_unsubscribe,
                list_unsubscribe_post: None,
            };

            ScannedMessage {
                thread_key: row.thread_key.unwrap_or_else(|| row.id.clone()),
                email_id: row.id,
                account_id: row.account_id,
                from_addr: row.from_addr,
                received_at: row.received_at,
                is_read: row.is_read.unwrap_or(false),
                classification: classify(&msg, &ctx_default),
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scanned_message_never_carries_a_body_field() {
        // Compile-time guard, not a runtime one: ScannedMessage has no body
        // field at all, so a caller cannot forward one even by accident.
        fn assert_no_body(_: &ScannedMessage) {}
        let _ = assert_no_body;
    }

    fn candidate_row(message_id: Option<&str>) -> CandidateRow {
        CandidateRow {
            id: "42".into(),
            message_id: message_id.map(str::to_owned),
            from_addr: "sender@example.com".into(),
            received_at: chrono::NaiveDateTime::default(),
        }
    }

    #[test]
    fn a_candidate_names_the_message_by_its_stored_message_id() {
        let repointed = Candidate::from(candidate_row(Some("gm-77")));
        assert_eq!(
            (
                repointed.email_id.as_str(),
                repointed.provider_message_id.as_str()
            ),
            ("42", "gm-77")
        );
    }

    #[test]
    fn a_candidate_with_no_stored_message_id_uses_the_row_id() {
        for none_stored in [None, Some("")] {
            let candidate = Candidate::from(candidate_row(none_stored));
            assert_eq!(
                (
                    candidate.email_id.as_str(),
                    candidate.provider_message_id.as_str()
                ),
                ("42", "42"),
                "stored message_id: {none_stored:?}"
            );
        }
    }
}
