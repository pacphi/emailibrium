//! Stable identity, step 2 (milestone 6): after the write tools undo an IMAP
//! archive, the local `emails` row follows the message to its new UID.
//!
//! An IMAP restore gives the message a new UID. `restore_from_archive`
//! reports it (`RestoreOutcome::Restored { provider_message_id }`, proven
//! against the fake IMAP server in `imap_gmail_archive.rs` and
//! `imap_undo_by_message_id.rs`). The undo then saves it in the row's
//! `message_id` (`db::repoint_provider_message_id`), so the row keeps its
//! `id`, category and embedding state, and the next archive names the
//! message by the UID it has now.
//!
//! The mailbox is replaced by a double at the `MailWriter` seam, the same
//! seam `milestone3_write_tools.rs` uses. What sync does with the new UID is
//! proven beside `upsert_email` (`api::ingestion`'s `persistence_tests`),
//! which lives in the binary and cannot be reached from here.
//!
//! The database is file-backed and built by `run_migrations()`, so these
//! tests also run every SQLite migration, 035's index included.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use emailibrium::db::entities::{connected_accounts, emails};
use emailibrium::db::Database;
use emailibrium::email::provider::{ArchiveOutcome, RestoreOutcome, UndoHandle};
use emailibrium::tools::mail_writer::{MailWriteError, MailWriter};
use emailibrium::tools::staff::params::{
    EraArchiveApplyRequest, EraArchivePreviewRequest, EraArchiveUndoRequest,
};
use emailibrium::tools::staff::write_tools::{
    era_archive_apply_tool, era_archive_preview_tool, era_archive_undo_tool,
};
use emailibrium::tools::ToolContext;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait,
    PaginatorTrait, QueryFilter, Set, Statement,
};

const ACCOUNT_ID: &str = "44444444-4444-4444-8444-444444444444";

/// A mailbox that renumbers a message when it is restored, as IMAP does.
/// It records the ID each call named, and answers every restore with
/// `restores_as` as the message's new ID.
struct RenumberingMailbox {
    archived: Mutex<Vec<String>>,
    restored: Mutex<Vec<String>>,
    restores_as: Option<String>,
}

impl RenumberingMailbox {
    fn restoring_as(new_id: Option<&str>) -> Arc<Self> {
        Arc::new(Self {
            archived: Mutex::new(Vec::new()),
            restored: Mutex::new(Vec::new()),
            restores_as: new_id.map(str::to_string),
        })
    }
}

#[async_trait]
impl MailWriter for RenumberingMailbox {
    async fn archive(
        &self,
        _account_id: &str,
        provider_message_id: &str,
    ) -> Result<ArchiveOutcome, MailWriteError> {
        self.archived
            .lock()
            .unwrap()
            .push(provider_message_id.to_string());
        Ok(ArchiveOutcome::Archived(UndoHandle::GmailAllMail {
            folder: "[Gmail]/All Mail".to_string(),
            gm_msgid: 1_700_000_000_000_000_001,
        }))
    }

    async fn unarchive(
        &self,
        _account_id: &str,
        provider_message_id: &str,
        _undo: Option<&UndoHandle>,
    ) -> Result<RestoreOutcome, MailWriteError> {
        self.restored
            .lock()
            .unwrap()
            .push(provider_message_id.to_string());
        Ok(RestoreOutcome::Restored {
            provider_message_id: self.restores_as.clone(),
        })
    }
}

/// A fully migrated, file-backed database holding one IMAP account. The
/// `TempDir` must outlive the database.
async fn migrated_db() -> (tempfile::TempDir, Arc<Database>) {
    let dir = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("test.db").display());
    let db = Database::connect(&url).await.expect("connect");
    db.run_migrations().await.expect("migrations");

    connected_accounts::ActiveModel {
        id: Set(ACCOUNT_ID.to_string()),
        provider: Set("imap".to_string()),
        email_address: Set("owner@example.com".to_string()),
        role: Set(Some("personal".to_string())),
        ..Default::default()
    }
    .insert(&db.sea_orm())
    .await
    .expect("seed connected_accounts");

    (dir, Arc::new(db))
}

/// One old, read IMAP message stored the way sync stores it (`message_id`
/// equal to `id`, the UID), already categorized and embedded.
async fn seed_old_message(conn: &DatabaseConnection, uid: &str) {
    emails::ActiveModel {
        id: Set(uid.to_string()),
        account_id: Set(ACCOUNT_ID.to_string()),
        provider: Set("imap".to_string()),
        message_id: Set(Some(uid.to_string())),
        subject: Set("fixture".to_string()),
        from_addr: Set("news@old.example".to_string()),
        to_addrs: Set("owner@example.com".to_string()),
        received_at: Set(chrono::Utc::now().naive_utc() - chrono::Duration::days(2000)),
        folder: Set("INBOX".to_string()),
        is_read: Set(Some(true)),
        is_archived: Set(false),
        is_spam: Set(0),
        is_trash: Set(0),
        category: Set(Some("Newsletters".to_string())),
        embedding_status: Set(Some("embedded".to_string())),
        vector_id: Set(Some(format!("vec-{uid}"))),
        ..Default::default()
    }
    .insert(conn)
    .await
    .expect("seed email");
}

fn ctx_with(db: Arc<Database>, mailbox: Arc<RenumberingMailbox>) -> Arc<ToolContext> {
    let writer: Arc<dyn MailWriter> = mailbox;
    Arc::new(ToolContext::new(db).with_mail_writer(writer))
}

/// Preview, then apply with the key the preview returned. Returns that key.
async fn preview_and_apply(ctx: &Arc<ToolContext>) -> String {
    let preview = era_archive_preview_tool(
        ctx.clone(),
        EraArchivePreviewRequest {
            account_id: ACCOUNT_ID.to_string(),
        },
    )
    .await
    .expect("preview");
    let key = preview["batch_key"]
        .as_str()
        .expect("batch_key")
        .to_string();
    let applied = era_archive_apply_tool(
        ctx.clone(),
        EraArchiveApplyRequest {
            account_id: ACCOUNT_ID.to_string(),
            batch_key: key.clone(),
        },
    )
    .await
    .expect("apply");
    assert_eq!(applied["archived_count"], 1, "the one old message moved");
    key
}

async fn undo(ctx: &Arc<ToolContext>, key: &str) -> serde_json::Value {
    era_archive_undo_tool(
        ctx.clone(),
        EraArchiveUndoRequest {
            account_id: ACCOUNT_ID.to_string(),
            batch_key: key.to_string(),
        },
    )
    .await
    .expect("undo")
}

async fn row(conn: &DatabaseConnection, id: &str) -> emails::Model {
    emails::Entity::find_by_id(id.to_string())
        .one(conn)
        .await
        .expect("query")
        .expect("row")
}

async fn rows_in_account(conn: &DatabaseConnection) -> u64 {
    emails::Entity::find()
        .filter(emails::Column::AccountId.eq(ACCOUNT_ID))
        .count(conn)
        .await
        .expect("count")
}

#[tokio::test]
async fn undo_saves_the_new_uid_and_the_row_keeps_its_identity() {
    let (_dir, db) = migrated_db().await;
    let conn = db.sea_orm();
    seed_old_message(&conn, "7").await;
    let mailbox = RenumberingMailbox::restoring_as(Some("31"));
    let ctx = ctx_with(db, mailbox.clone());

    let key = preview_and_apply(&ctx).await;
    assert!(row(&conn, "7").await.is_archived);

    let undone = undo(&ctx, &key).await;
    assert_eq!(undone["restored_count"], 1);

    // Still one row, still the same row: only what the provider is told changed.
    assert_eq!(rows_in_account(&conn).await, 1);
    let after = row(&conn, "7").await;
    assert!(!after.is_archived, "undo cleared the archived flag");
    assert_eq!(
        after.message_id.as_deref(),
        Some("31"),
        "the new UID is saved"
    );
    assert_eq!(after.category.as_deref(), Some("Newsletters"));
    assert_eq!(after.embedding_status.as_deref(), Some("embedded"));
    assert_eq!(after.vector_id.as_deref(), Some("vec-7"));
    assert_eq!(
        emailibrium::db::lookup_provider_message_id(&conn, "7")
            .await
            .expect("lookup")
            .as_deref(),
        Some("31"),
        "every provider call now names the message by its new UID"
    );

    // Archiving again goes through scan, which hands the provider the new UID.
    preview_and_apply(&ctx).await;
    assert_eq!(
        *mailbox.archived.lock().unwrap(),
        vec!["7".to_string(), "31".to_string()],
        "the second archive names UID 31, not the UID that no longer exists"
    );
    assert!(row(&conn, "7").await.is_archived);
}

#[tokio::test]
async fn undo_without_a_new_uid_leaves_the_row_pointing_where_it_was() {
    // Gmail-API and Outlook ids survive a restore, and an IMAP restore
    // reports no UID when it cannot find exactly one message: both are
    // "restored, nothing to save".
    let (_dir, db) = migrated_db().await;
    let conn = db.sea_orm();
    seed_old_message(&conn, "7").await;
    let ctx = ctx_with(db, RenumberingMailbox::restoring_as(None));

    let key = preview_and_apply(&ctx).await;
    let undone = undo(&ctx, &key).await;

    assert_eq!(undone["restored_count"], 1);
    let after = row(&conn, "7").await;
    assert!(!after.is_archived);
    assert_eq!(after.message_id.as_deref(), Some("7"));
}

#[tokio::test]
async fn undo_still_succeeds_when_sync_already_stored_the_new_uid() {
    // Sync ran between the restore on the mailbox and the save, so UID 31
    // already has a row of its own. The undo must not fail and must not
    // point a second row at UID 31.
    let (_dir, db) = migrated_db().await;
    let conn = db.sea_orm();
    seed_old_message(&conn, "7").await;
    let ctx = ctx_with(db, RenumberingMailbox::restoring_as(Some("31")));
    let key = preview_and_apply(&ctx).await;
    seed_old_message(&conn, "31").await;

    let undone = undo(&ctx, &key).await;

    assert_eq!(undone["restored_count"], 1, "the undo itself succeeded");
    let old = row(&conn, "7").await;
    assert!(!old.is_archived);
    assert_eq!(
        old.message_id.as_deref(),
        Some("7"),
        "row 7 is not pointed at a UID another row already holds"
    );
    assert_eq!(row(&conn, "31").await.message_id.as_deref(), Some("31"));
}

#[tokio::test]
async fn migration_035_gives_the_sync_lookup_an_index() {
    let (_dir, db) = migrated_db().await;
    let conn = db.sea_orm();

    let index = conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT name FROM sqlite_master \
             WHERE type = 'index' AND name = 'idx_emails_account_message_id'",
        ))
        .await
        .expect("query");
    assert!(index.is_some(), "migration 035 created the index");

    // The lookup sync runs for every IMAP message (`db::repointed_row_id`)
    // is answered from that index, not by reading the account's rows.
    let plan = conn
        .query_all_raw(Statement::from_string(
            conn.get_database_backend(),
            "EXPLAIN QUERY PLAN SELECT id FROM emails \
             WHERE account_id = 'a' AND message_id = '31' AND id <> '31' LIMIT 2",
        ))
        .await
        .expect("explain");
    let details: Vec<String> = plan
        .iter()
        .map(|r| r.try_get::<String>("", "detail").expect("detail"))
        .collect();
    assert!(
        details
            .iter()
            .any(|d| d.contains("idx_emails_account_message_id")),
        "the lookup should use the new index, got: {details:?}"
    );
}
