//! Database layer — SQLite or PostgreSQL via SQLx, selected by the connection URL's scheme.
//!
//! See `docs/ADRs/ADR-033-postgresql-backend-support.md` for why URL-scheme dispatch (not a
//! separate config flag) is the one backend-selection mechanism, applied consistently across
//! every deploy/run mode (native, Docker dev, Docker prod).

use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::sqlite::{SqlitePool, SqlitePoolOptions};

pub mod entities;

/// Does this URL select PostgreSQL? Both documented spellings do; everything else —
/// including the default `sqlite:...?mode=rwc` — selects SQLite (ADR-033 §2).
///
/// Extracted from [`Database::connect`] so the selector is testable without a live
/// server. `connect` itself cannot be, and the consequence was that the `postgresql://`
/// half of the documented contract had no test at all: it could be deleted with the
/// whole suite green, silently putting a deployer who used that spelling on SQLite —
/// the exact failure class this pipeline exists to eliminate.
fn selects_postgres(url: &str) -> bool {
    url.starts_with("postgres://") || url.starts_with("postgresql://")
}

/// A connection URL with every credential-bearing part removed, safe to log.
///
/// Exists because this pipeline made `EMAILIBRIUM_DATABASE_URL` actually work. It was
/// inert before — set it and nothing happened — so anyone who still has it lingering in
/// a shell profile or a Compose `.env` from an earlier attempt now gets that database
/// instead of the one they have been running on. Naming only the driver ("PostgreSQL")
/// makes such a switch invisible: the log looks correct while the app is attached to a
/// different server entirely. Naming the endpoint makes it loud.
///
/// Redaction has to survive two competing pressures, and getting either wrong defeats
/// the purpose:
/// - Redact too little and a password lands in the log permanently. So userinfo is
///   redacted whether or not the URL has a `://` (a bare `user:pass@host/db` is not a
///   shape this app should ever see, but "should never" is not a redaction strategy),
///   and the split is on the LAST `@` in the whole remainder rather than within a
///   pre-computed authority. Locating the authority first looked more precise and was
///   strictly worse: an unencoded `/` in a password (`postgres://alice:s3/cret@host/db`)
///   moved the `@` out of the "authority" and defeated redaction entirely. Anything
///   before the last `@` is now treated as credential material.
///   The cost is paid by SQLite paths: a filename containing `@` is displayed redacted.
///   That is the trade accepted deliberately — showing less than the truth is survivable,
///   printing a password is not.
/// - Redact too much and the endpoint is hidden, which is the very thing this exists to
///   prevent. PostgreSQL accepts `?host=`/`?port=` as the connection target, so dropping
///   the whole query string would silently erase the identity of the database being
///   reported. Those two parameters are kept; every other parameter is dropped, because
///   `?password=` is also legal there and an allowlist is the only safe direction.
///
/// The marker is `***@` rather than deletion so a reader can tell redaction happened.
fn sanitized_endpoint(url: &str) -> String {
    // ORDER IS LOAD-BEARING: redact first, split the query second.
    //
    // Splitting the query first re-created the bug this function was rewritten to fix,
    // one delimiter over: an unencoded '?' in a password (`postgres://user:p?ss@host/db`)
    // made the split land INSIDE the credential, leaving `postgres://user:p` with no '@'
    // to redact against — so the password's prefix went to the log. Redacting against the
    // last '@' in the WHOLE url first means no credential text survives to be parsed.
    let (scheme, rest) = match url.split_once("://") {
        Some((scheme, rest)) => (format!("{scheme}://"), rest),
        None => (String::new(), url),
    };
    // LAST '@' in the whole remainder — see the doc comment: narrowing to an authority
    // first is what let an unencoded '/' inside a password escape redaction.
    let remainder = match rest.rsplit_once('@') {
        Some((_userinfo, after)) => format!("***@{after}"),
        None => rest.to_string(),
    };

    let (base, query) = match remainder.split_once('?') {
        Some((base, query)) => (base.to_string(), Some(query.to_string())),
        None => (remainder, None),
    };

    // Allowlist, never a denylist: an unknown future parameter is dropped, not exposed.
    let identifying: Vec<&str> = query
        .as_deref()
        .map(|q| {
            q.split('&')
                .filter(|param| {
                    let key = param.split('=').next().unwrap_or_default();
                    key.eq_ignore_ascii_case("host") || key.eq_ignore_ascii_case("port")
                })
                .collect()
        })
        .unwrap_or_default();

    let mut endpoint = format!("{scheme}{base}");
    if !identifying.is_empty() {
        endpoint.push('?');
        endpoint.push_str(&identifying.join("&"));
    }
    endpoint
}

/// Database connection pool, dispatched to SQLite or PostgreSQL by the connection URL's scheme
/// (`sqlite:...` vs `postgres://...` / `postgresql://...`) — see ADR-033.
///
/// Application code talks to the database exclusively through [`Database::sea_orm`], the
/// single dialect-dispatching code path (ADR-036). This enum's own surface is just the
/// connection layer: [`Database::connect`], [`Database::run_migrations`], and the
/// `sea_orm()` wrap.
#[derive(Debug, Clone)]
pub enum Database {
    Sqlite(SqlitePool),
    Postgres(PgPool),
}

impl Database {
    /// Connect to SQLite or PostgreSQL, chosen by `url`'s scheme.
    ///
    /// `postgres://` or `postgresql://` selects PostgreSQL; anything else (including the
    /// default `sqlite:...?mode=rwc`) selects SQLite. See ADR-033 for why the URL scheme alone
    /// is the selector — no separate feature flag exists, or should be added, for this choice.
    pub async fn connect(url: &str) -> Result<Self, sqlx::Error> {
        if selects_postgres(url) {
            let pool = PgPoolOptions::new().max_connections(5).connect(url).await?;
            Ok(Self::Postgres(pool))
        } else {
            let pool = SqlitePoolOptions::new()
                .max_connections(5)
                .connect(url)
                .await?;
            Ok(Self::Sqlite(pool))
        }
    }

    /// Run all pending migrations for the connected backend.
    ///
    /// Each backend has its own migration directory (`migrations/sqlite/`,
    /// `migrations/postgres/`) rather than one shared, dialect-straddling set — see ADR-033
    /// §2.3 for why. The two directories carry the same relational schema under matching
    /// filenames/numbers, with one deliberate exception: `migrations/postgres/` omits the 3
    /// SQLite FTS5 migrations (005/019/020), since PostgreSQL has no FTS5 equivalent — full-text
    /// search there is a separate, later capability (ADR-034), not part of this phase's schema
    /// port. Connecting to PostgreSQL and running migrations works end to end for everything
    /// except full-text search.
    pub async fn run_migrations(&self) -> Result<(), sqlx::Error> {
        match self {
            Self::Sqlite(pool) => sqlx::migrate!("./migrations/sqlite").run(pool).await?,
            Self::Postgres(pool) => sqlx::migrate!("./migrations/postgres").run(pool).await?,
        }
        Ok(())
    }

    /// The name of the backend this connection actually opened — `"SQLite"` or
    /// `"PostgreSQL"`.
    ///
    /// Derived from the connected variant, deliberately NOT by re-reading
    /// `config.database_url`: a diagnostic that re-parses the requested URL agrees
    /// with the config even when the app is running on something else, which is the
    /// exact failure this exists to make visible (a `postgres://` URL silently
    /// serving SQLite went unnoticed for the life of the smoke workflow — ADR-033
    /// Context). `.github/workflows/smoke.yml` asserts on the startup line built from
    /// this, so it is a load-bearing string, not decoration.
    ///
    /// Safe to log: it names the driver only. The endpoint is logged too, but through
    /// [`sanitized_endpoint`] — the raw URL is never logged, because it carries the
    /// database password.
    pub fn backend_name(&self) -> &'static str {
        match self {
            Self::Sqlite(_) => "SQLite",
            Self::Postgres(_) => "PostgreSQL",
        }
    }

    /// The startup diagnostic line, whose `Database backend: <name>` prefix
    /// `.github/workflows/smoke.yml` greps for verbatim.
    ///
    /// It lives here, next to [`Database::backend_name`], so the string smoke asserts on
    /// is pinned by a unit test instead of only by a ten-minute CI leg — a silent rename
    /// would otherwise turn that leg's grep into a check of nothing.
    ///
    /// The endpoint follows the name so "which database am I actually on" is answerable
    /// from the log, not just "which driver" — see [`sanitized_endpoint`] for why that
    /// distinction became load-bearing, and for what is stripped before it is logged.
    pub fn startup_backend_line(&self, url: &str) -> String {
        format!(
            "Database backend: {} ({})",
            self.backend_name(),
            sanitized_endpoint(url)
        )
    }

    /// A SeaORM handle over the SAME underlying pool this enum already holds (ADR-036).
    ///
    /// `sea_orm::DatabaseConnection` is itself a backend-dispatching wrapper, so this match
    /// is the one place application code still branches on the backend — the composition-root
    /// wrap proven by the ADR-036 spike (§3 check #2): legacy sqlx call sites and SeaORM share the
    /// identical pool during the incremental port, so there is no second pool to configure,
    /// exhaust, or keep consistent. Cloning the returned handle is cheap (it wraps the pool,
    /// itself a cheap-clone handle); repositories hold their own clone.
    pub fn sea_orm(&self) -> sea_orm::DatabaseConnection {
        match self {
            Self::Sqlite(pool) => sea_orm::SqlxSqliteConnector::from_sqlx_sqlite_pool(pool.clone()),
            Self::Postgres(pool) => {
                sea_orm::SqlxPostgresConnector::from_sqlx_postgres_pool(pool.clone())
            }
        }
    }
}

/// Test-only constructor: an in-memory SQLite [`Database`] on a single
/// connection (so `:memory:` state survives across pooled acquires).
///
/// This helper — together with [`Database::connect`] — is deliberately the
/// ONE place in the crate that names the SQLite pool types; every test module
/// builds its database here rather than assembling a pool by hand (ADR-036 —
/// the phase-3 sweep removes all other `SqlitePool` call sites). Gated on
/// `test-vectors` like `embedding.rs`'s mock provider: the binary's and
/// `backend/tests/`' test targets reach it through the self-dev-dependency's
/// feature (Cargo.toml), while production builds never compile it.
#[cfg(any(test, feature = "test-vectors"))]
pub async fn test_sqlite_database() -> Database {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect(":memory:")
        .await
        .expect("in-memory sqlite");
    Database::Sqlite(pool)
}

/// Test-only migration replay: strip `--` line comments, split on `;`, and
/// execute each statement. The ONE copy of the replay loop every test module
/// used to hand-roll (the naive splitter is fine for these migration files —
/// no semicolons or `--` inside string literals).
#[cfg(any(test, feature = "test-vectors"))]
pub async fn apply_sqlite_migrations(
    conn: &sea_orm::DatabaseConnection,
    migrations: &[&str],
) -> Result<(), sea_orm::DbErr> {
    use sea_orm::ConnectionTrait;

    for raw in migrations {
        let cleaned: String = raw
            .lines()
            .map(|l| l.find("--").map_or(l, |idx| &l[..idx]))
            .collect::<Vec<_>>()
            .join("\n");
        for stmt in cleaned.split(';') {
            let s = stmt.trim();
            if !s.is_empty() {
                conn.execute_unprepared(s).await?;
            }
        }
    }
    Ok(())
}

/// The application-owned `YYYY-MM-DD HH:MM:SS` UTC wall-clock string written
/// to TEXT timestamp columns (ADR-035 §2.5) — the Rust-side replacement for
/// the `datetime('now')` / `to_char(now() AT TIME ZONE 'UTC', ...)` SQL the
/// ADR-036 port deleted. ONE copy on purpose: this format string is the
/// on-disk compatibility contract for every TEXT-timestamp table, so write
/// sites call this instead of spelling the format locally.
pub fn now_text() -> String {
    chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

// ---------------------------------------------------------------------------
// Email state update helper (Phase 4: delta sync state mapping)
// ---------------------------------------------------------------------------

/// Update the local email state columns (`is_trash`, `is_spam`, `folder`,
/// `deleted_at`) for a single email identified by its provider message ID.
///
/// This is the single authoritative function for mutating email folder/state
/// columns and is called from both the delta-sync path and the API endpoints.
///
/// `is_trash`/`is_spam` are INTEGER 0/1 columns (migration 016), so the bool
/// arguments are widened to `i32` here — the entity mirrors the DDL (ADR-036).
///
/// Returns the number of rows affected (0 if the email was not found).
pub async fn update_email_state(
    conn: &sea_orm::DatabaseConnection,
    email_id: &str,
    is_trash: bool,
    is_spam: bool,
    folder: &str,
    deleted_at: Option<&str>,
) -> Result<u64, sea_orm::DbErr> {
    use sea_orm::sea_query::Expr;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    use entities::emails;

    let result = emails::Entity::update_many()
        .col_expr(emails::Column::IsTrash, Expr::value(is_trash as i32))
        .col_expr(emails::Column::IsSpam, Expr::value(is_spam as i32))
        .col_expr(emails::Column::Folder, Expr::value(folder))
        .col_expr(emails::Column::DeletedAt, Expr::value(deleted_at))
        .filter(emails::Column::Id.eq(email_id))
        .exec(conn)
        .await?;

    Ok(result.rows_affected)
}

// ---------------------------------------------------------------------------
// Provider message ID resolver
// ---------------------------------------------------------------------------

/// The ID a mail provider knows a stored email by: `emails.message_id` when it
/// holds a value, else `emails.id`.
///
/// ONE copy on purpose. Every `EmailProvider` call that names a stored email
/// takes its ID from here (or from the two lookups below), so there is a single
/// rule to follow for a row whose two columns differ. Local reads and writes
/// (filters, state updates, attachment paths, logs) keep using `emails.id`.
///
/// A NULL and an empty `message_id` both mean "none stored" — a row restored
/// from a backup carries no `message_id` at all.
pub fn provider_message_id<'a>(id: &'a str, message_id: Option<&'a str>) -> &'a str {
    match message_id {
        Some(stored) if !stored.is_empty() => stored,
        _ => id,
    }
}

/// [`provider_message_id`] for one stored email, read from the database.
///
/// `Ok(None)` means no row has that `id`.
pub async fn lookup_provider_message_id(
    conn: &sea_orm::DatabaseConnection,
    email_id: &str,
) -> Result<Option<String>, sea_orm::DbErr> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QuerySelect};

    use entities::emails;

    let row: Option<(Option<String>,)> = emails::Entity::find()
        .select_only()
        .column(emails::Column::MessageId)
        .filter(emails::Column::Id.eq(email_id))
        .into_tuple()
        .one(conn)
        .await?;

    Ok(row.map(|(message_id,)| provider_message_id(email_id, message_id.as_deref()).to_owned()))
}

/// Point a stored email at the ID its provider knows it by now, after a move
/// the app made itself gave the message a new one (an IMAP restore puts the
/// message back under a new UID).
///
/// The row keeps its `id`, so its category, vector and history stay with it.
/// Only `message_id` changes; [`provider_message_id`] then names the message
/// by the new ID, and sync finds the row again with [`repointed_row_id`].
///
/// Returns whether a row was updated. Nothing is updated when the account
/// already has a row whose `id` is the new ID (sync stored the restored
/// message before this ran): two rows would then claim one message.
pub async fn repoint_provider_message_id(
    conn: &sea_orm::DatabaseConnection,
    account_id: &str,
    email_id: &str,
    new_provider_id: &str,
) -> Result<bool, sea_orm::DbErr> {
    use sea_orm::sea_query::{Expr, ExprTrait, Query};
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    use entities::emails;

    let already_stored = Query::select()
        .expr(Expr::val(1))
        .from(emails::Entity)
        .and_where(emails::Column::AccountId.eq(account_id))
        .and_where(emails::Column::Id.eq(new_provider_id))
        .to_owned();

    let result = emails::Entity::update_many()
        .col_expr(emails::Column::MessageId, Expr::value(new_provider_id))
        .filter(emails::Column::Id.eq(email_id))
        .filter(emails::Column::AccountId.eq(account_id))
        .filter(Expr::exists(already_stored).not())
        .exec(conn)
        .await?;

    Ok(result.rows_affected > 0)
}

/// The row a provider message belongs to when that row's `id` is not the
/// message's own ID: the one row in the account that
/// [`repoint_provider_message_id`] pointed at `provider_message_id`.
///
/// `Ok(None)` when no row was pointed there, and also when more than one
/// was: the caller then stores the message under its own ID, as it always
/// has, rather than guess between rows.
pub async fn repointed_row_id(
    conn: &sea_orm::DatabaseConnection,
    account_id: &str,
    provider_message_id: &str,
) -> Result<Option<String>, sea_orm::DbErr> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QuerySelect};

    use entities::emails;

    let rows: Vec<String> = emails::Entity::find()
        .select_only()
        .column(emails::Column::Id)
        .filter(emails::Column::AccountId.eq(account_id))
        .filter(emails::Column::MessageId.eq(provider_message_id))
        .filter(emails::Column::Id.ne(provider_message_id))
        .limit(2)
        .into_tuple()
        .all(conn)
        .await?;

    Ok(match rows.as_slice() {
        [only] => Some(only.clone()),
        _ => None,
    })
}

/// Derive `(is_trash, is_spam, folder)` from a comma-separated label string.
///
/// Rules (applied in priority order):
/// - If labels contain "TRASH" → `(true, false, "TRASH")`
/// - If labels contain "SPAM"  → `(false, true, "SPAM")`
/// - If labels contain "SENT"  → `(false, false, "SENT")`
/// - If labels contain "DRAFT" → `(false, false, "DRAFT")`
/// - Otherwise                 → `(false, false, "INBOX")`
pub fn derive_state_from_labels(labels: &[String]) -> (bool, bool, &'static str) {
    let has = |name: &str| labels.iter().any(|l| l.eq_ignore_ascii_case(name));

    if has("TRASH") {
        (true, false, "TRASH")
    } else if has("SPAM") {
        (false, true, "SPAM")
    } else if has("SENT") {
        (false, false, "SENT")
    } else if has("DRAFT") {
        (false, false, "DRAFT")
    } else {
        (false, false, "INBOX")
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// The startup diagnostic must report the backend that was CONNECTED. Both arms
    /// are covered without infrastructure: `connect_lazy` builds a `PgPool` handle
    /// without contacting a server, so the PostgreSQL arm is exercised in the default
    /// suite rather than only in the live-Postgres job.
    #[tokio::test]
    async fn backend_name_reports_the_connected_variant() {
        let sqlite = test_sqlite_database().await;
        assert_eq!(sqlite.backend_name(), "SQLite");

        let postgres = Database::Postgres(
            PgPoolOptions::new()
                .connect_lazy("postgres://user:pw@localhost:5432/db")
                .expect("lazy postgres pool"),
        );
        assert_eq!(postgres.backend_name(), "PostgreSQL");
    }

    /// The startup line is a contract with `.github/workflows/smoke.yml`, which greps
    /// for its prefix verbatim in both legs. Asserting the whole string here means a
    /// rename fails in seconds rather than silently reducing that CI leg to a no-op grep.
    #[tokio::test]
    async fn startup_backend_line_matches_what_smoke_greps_for() {
        let sqlite = test_sqlite_database().await;
        assert_eq!(
            sqlite.startup_backend_line("sqlite:emailibrium.db?mode=rwc"),
            "Database backend: SQLite (sqlite:emailibrium.db)"
        );

        let postgres = Database::Postgres(
            PgPoolOptions::new()
                .connect_lazy("postgres://user:pw@localhost:5432/db")
                .expect("lazy postgres pool"),
        );
        assert_eq!(
            postgres.startup_backend_line("postgres://user:pw@localhost:5432/db"),
            "Database backend: PostgreSQL (postgres://***@localhost:5432/db)"
        );
        // The prefix smoke greps for must survive the endpoint being appended.
        assert!(postgres
            .startup_backend_line("postgres://user:pw@localhost:5432/db")
            .starts_with("Database backend: PostgreSQL"));
    }

    /// This string is logged, so a leak here writes a database password into the log
    /// permanently. Every credential-bearing shape gets its own case, including the
    /// awkward ones: a password containing `@` and `:`, and PostgreSQL's `?password=`
    /// query parameter.
    #[test]
    fn sanitized_endpoint_never_leaks_a_credential() {
        for (raw, expected) in [
            (
                "postgres://emailibrium:s3cret@postgres:5432/emailibrium",
                "postgres://***@postgres:5432/emailibrium",
            ),
            // Password containing the delimiters — the LAST '@' in the authority wins.
            (
                "postgres://user:p@ss:w0rd@db.internal:5432/app",
                "postgres://***@db.internal:5432/app",
            ),
            // PostgreSQL accepts the password as a query parameter too.
            (
                "postgres://user@host:5432/db?password=s3cret&sslmode=require",
                "postgres://***@host:5432/db",
            ),
            // ...and accepts the HOST as one, which is identity, not secret. Dropping the
            // whole query would hide the very endpoint this line exists to reveal.
            (
                "postgresql:///app?host=db.internal&port=5432&password=s3cret",
                "postgresql:///app?host=db.internal&port=5432",
            ),
            // No credentials at all — nothing to redact, everything else preserved.
            (
                "postgres://host:5432/emailibrium",
                "postgres://host:5432/emailibrium",
            ),
            // No scheme. Not a shape this app should produce, but "should not" is not a
            // redaction strategy — the credential must not survive it either.
            ("alice:s3cret@db.internal/app", "***@db.internal/app"),
            // SQLite: no authority, so the path IS the identity; the query is dropped.
            ("sqlite:emailibrium.db?mode=rwc", "sqlite:emailibrium.db"),
            (
                "sqlite:/app/data/emailibrium.db",
                "sqlite:/app/data/emailibrium.db",
            ),
            // Password containing an unencoded '/', which defeated an earlier version
            // that located the authority before looking for the '@'.
            (
                "postgres://alice:s3/cret@db.internal/app",
                "postgres://***@db.internal/app",
            ),
            // Password containing an unencoded '?', which defeated the version that
            // split the query string before redacting.
            (
                "postgres://alice:s3?cret@db.internal/app",
                "postgres://***@db.internal/app",
            ),
            // Percent-encoded '@' inside the password must not be mistaken for the
            // delimiter — the LAST '@' is still the real one.
            (
                "postgres://alice:p%40s3cret@db.internal/app",
                "postgres://***@db.internal/app",
            ),
            // Empty password, and no password at all: both still redact the userinfo.
            (
                "postgres://alice:@db.internal/app",
                "postgres://***@db.internal/app",
            ),
            (
                "postgres://alice@db.internal/app",
                "postgres://***@db.internal/app",
            ),
            // The accepted cost of that fix: a '@' in a SQLite FILENAME is redacted too,
            // taking the `sqlite:` prefix with it because nothing distinguishes a scheme
            // from a username without a heuristic that could be wrong in the leaking
            // direction. Deliberate, and cheap — the same log line already names the
            // backend as SQLite, so the prefix carried no information the reader lacks.
            ("sqlite:/app/data/mail@home.db", "***@home.db"),
            // Bracketed IPv6 authority.
            (
                "postgres://user:s3cret@[::1]:5432/db",
                "postgres://***@[::1]:5432/db",
            ),
        ] {
            let sanitized = sanitized_endpoint(raw);
            assert_eq!(sanitized, expected, "sanitizing {raw}");
            assert!(
                !sanitized.contains("s3cret")
                    && !sanitized.contains("p@ss:w0rd")
                    && !sanitized.contains("s3/cret"),
                "credential survived sanitizing {raw}: {sanitized}"
            );
        }
    }

    /// ADR-033 §2 names TWO PostgreSQL spellings, and `connect` cannot be tested
    /// without a live server — so before this, `postgresql://` could be dropped from
    /// the selector with the entire suite green, silently routing a deployer who used
    /// that spelling to SQLite.
    #[test]
    fn both_documented_postgres_spellings_select_postgres() {
        assert!(selects_postgres("postgres://user:pw@host:5432/db"));
        assert!(selects_postgres("postgresql://user:pw@host:5432/db"));

        assert!(!selects_postgres("sqlite:emailibrium.db?mode=rwc"));
        assert!(!selects_postgres("emailibrium.db"));
        // Near-misses must NOT match: a typo has to fail loudly on connect, not
        // quietly open the other backend.
        assert!(!selects_postgres("postgre://user@host/db"));
        assert!(!selects_postgres("sqlite:postgres://not-a-scheme"));
    }

    #[test]
    fn test_derive_state_inbox() {
        let labels = vec!["INBOX".to_string(), "UNREAD".to_string()];
        let (trash, spam, folder) = derive_state_from_labels(&labels);
        assert!(!trash);
        assert!(!spam);
        assert_eq!(folder, "INBOX");
    }

    #[test]
    fn test_derive_state_trash() {
        let labels = vec!["TRASH".to_string()];
        let (trash, spam, folder) = derive_state_from_labels(&labels);
        assert!(trash);
        assert!(!spam);
        assert_eq!(folder, "TRASH");
    }

    #[test]
    fn test_derive_state_spam() {
        let labels = vec!["SPAM".to_string(), "UNREAD".to_string()];
        let (trash, spam, folder) = derive_state_from_labels(&labels);
        assert!(!trash);
        assert!(spam);
        assert_eq!(folder, "SPAM");
    }

    #[test]
    fn test_derive_state_sent() {
        let labels = vec!["SENT".to_string()];
        let (trash, spam, folder) = derive_state_from_labels(&labels);
        assert!(!trash);
        assert!(!spam);
        assert_eq!(folder, "SENT");
    }

    #[test]
    fn test_derive_state_draft() {
        let labels = vec!["DRAFT".to_string()];
        let (trash, spam, folder) = derive_state_from_labels(&labels);
        assert!(!trash);
        assert!(!spam);
        assert_eq!(folder, "DRAFT");
    }

    #[test]
    fn test_derive_state_empty_labels() {
        let labels: Vec<String> = vec![];
        let (trash, spam, folder) = derive_state_from_labels(&labels);
        assert!(!trash);
        assert!(!spam);
        assert_eq!(folder, "INBOX");
    }

    #[test]
    fn test_derive_state_case_insensitive() {
        let labels = vec!["trash".to_string()];
        let (trash, spam, folder) = derive_state_from_labels(&labels);
        assert!(trash);
        assert!(!spam);
        assert_eq!(folder, "TRASH");
    }

    /// Two-row pin for `update_email_state`: the `Id` filter is the only thing
    /// standing between "trash this email" and "rewrite the state of every
    /// email in the table" — a lost per-row filter in the `update_many` port
    /// must fail here.
    #[tokio::test]
    async fn update_email_state_touches_only_the_target_row() {
        use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QuerySelect};

        let db = test_sqlite_database().await;
        let conn = db.sea_orm();
        for raw in [
            include_str!("../../migrations/sqlite/001_initial_schema.sql"),
            include_str!("../../migrations/sqlite/016_soft_delete_trash_spam.sql"),
        ] {
            let cleaned: String = raw
                .lines()
                .map(|l| l.find("--").map_or(l, |idx| &l[..idx]))
                .collect::<Vec<_>>()
                .join("\n");
            for stmt in cleaned.split(';') {
                let s = stmt.trim();
                if !s.is_empty() {
                    conn.execute_unprepared(s).await.expect("migrate");
                }
            }
        }
        for id in ["target", "bystander"] {
            conn.execute_unprepared(&format!(
                "INSERT INTO emails (id, account_id, provider, subject, from_addr, to_addrs, \
                 received_at) VALUES ('{id}', 'acct-1', 'gmail', 's', 'a@x.com', 'b@x.com', \
                 '2026-08-01T10:00:00+00:00')"
            ))
            .await
            .expect("seed");
        }

        let n = update_email_state(&conn, "target", true, false, "TRASH", Some("2026-08-02"))
            .await
            .expect("update");
        assert_eq!(n, 1, "exactly one row updated");

        let rows: Vec<(String, i32, i32, String, Option<String>)> =
            entities::emails::Entity::find()
                .select_only()
                .column(entities::emails::Column::Id)
                .column(entities::emails::Column::IsTrash)
                .column(entities::emails::Column::IsSpam)
                .column(entities::emails::Column::Folder)
                .column(entities::emails::Column::DeletedAt)
                .filter(entities::emails::Column::Id.is_in(["target", "bystander"]))
                .into_tuple()
                .all(&conn)
                .await
                .expect("read back");
        let target = rows.iter().find(|r| r.0 == "target").expect("target row");
        let bystander = rows
            .iter()
            .find(|r| r.0 == "bystander")
            .expect("bystander row");
        assert_eq!(
            (target.1, target.2, target.3.as_str(), target.4.as_deref()),
            (1, 0, "TRASH", Some("2026-08-02")),
            "target takes the new state"
        );
        assert_eq!(
            (
                bystander.1,
                bystander.2,
                bystander.3.as_str(),
                bystander.4.as_deref()
            ),
            (0, 0, "INBOX", None),
            "the bystander row keeps its defaults untouched"
        );
    }

    #[test]
    fn provider_message_id_prefers_a_stored_message_id_over_the_row_id() {
        assert_eq!(provider_message_id("row-1", Some("gm-77")), "gm-77");
        assert_eq!(provider_message_id("row-1", Some("row-1")), "row-1");
    }

    #[test]
    fn provider_message_id_falls_back_to_the_row_id_when_none_is_stored() {
        assert_eq!(provider_message_id("row-1", None), "row-1");
        assert_eq!(provider_message_id("row-1", Some("")), "row-1");
    }

    /// Four rows, one per stored shape: a `message_id` that differs from `id`,
    /// one equal to it, a NULL, and an empty string.
    async fn conn_with_message_id_shapes() -> sea_orm::DatabaseConnection {
        use sea_orm::ConnectionTrait;

        let conn = test_sqlite_database().await.sea_orm();
        apply_sqlite_migrations(
            &conn,
            &[include_str!(
                "../../migrations/sqlite/001_initial_schema.sql"
            )],
        )
        .await
        .expect("migrate");
        for (id, message_id) in [
            ("differs", "'gm-77'"),
            ("same", "'same'"),
            ("null", "NULL"),
            ("empty", "''"),
        ] {
            conn.execute_unprepared(&format!(
                "INSERT INTO emails (id, account_id, provider, message_id, subject, from_addr, \
                 to_addrs, received_at) VALUES ('{id}', 'acct-1', 'imap', {message_id}, 's', \
                 'a@x.com', 'b@x.com', '2026-08-01T10:00:00+00:00')"
            ))
            .await
            .expect("seed");
        }
        conn
    }

    #[tokio::test]
    async fn lookup_provider_message_id_reads_the_stored_message_id_or_the_row_id() {
        let conn = conn_with_message_id_shapes().await;

        for (id, expected) in [
            ("differs", Some("gm-77")),
            ("same", Some("same")),
            ("null", Some("null")),
            ("empty", Some("empty")),
            ("no-such-row", None),
        ] {
            assert_eq!(
                lookup_provider_message_id(&conn, id)
                    .await
                    .expect("lookup")
                    .as_deref(),
                expected,
                "looking up {id}"
            );
        }
    }

    /// One IMAP row per `(account, id)` given, each with `message_id = id`,
    /// as sync stores them.
    async fn conn_with_imap_rows(rows: &[(&str, &str)]) -> sea_orm::DatabaseConnection {
        use sea_orm::ConnectionTrait;

        let conn = test_sqlite_database().await.sea_orm();
        apply_sqlite_migrations(
            &conn,
            &[include_str!(
                "../../migrations/sqlite/001_initial_schema.sql"
            )],
        )
        .await
        .expect("migrate");
        for (account, id) in rows {
            conn.execute_unprepared(&format!(
                "INSERT INTO emails (id, account_id, provider, message_id, subject, from_addr, \
                 to_addrs, received_at) VALUES ('{id}', '{account}', 'imap', '{id}', 's', \
                 'a@x.com', 'b@x.com', '2026-08-01T10:00:00+00:00')"
            ))
            .await
            .expect("seed");
        }
        conn
    }

    #[tokio::test]
    async fn repointing_a_row_changes_what_the_provider_is_told_and_nothing_else() {
        let conn = conn_with_imap_rows(&[("acct-1", "7")]).await;

        assert!(repoint_provider_message_id(&conn, "acct-1", "7", "31")
            .await
            .expect("repoint"));

        assert_eq!(
            lookup_provider_message_id(&conn, "7")
                .await
                .expect("lookup")
                .as_deref(),
            Some("31"),
            "the provider is now told the new UID"
        );
        assert_eq!(
            repointed_row_id(&conn, "acct-1", "31")
                .await
                .expect("match")
                .as_deref(),
            Some("7"),
            "sync finds the same row by the new UID"
        );
        assert_eq!(
            repointed_row_id(&conn, "acct-1", "7").await.expect("match"),
            None,
            "the old UID no longer names the row"
        );
    }

    #[tokio::test]
    async fn repointing_is_refused_when_sync_already_stored_the_new_id() {
        // Sync ran between the restore and the save, so UID 31 has its own row.
        let conn = conn_with_imap_rows(&[("acct-1", "7"), ("acct-1", "31")]).await;

        assert!(!repoint_provider_message_id(&conn, "acct-1", "7", "31")
            .await
            .expect("repoint"));
        assert_eq!(
            lookup_provider_message_id(&conn, "7")
                .await
                .expect("lookup")
                .as_deref(),
            Some("7"),
            "row 7 is left as it was"
        );
    }

    #[tokio::test]
    async fn repointing_stays_inside_one_account() {
        // Another account happens to use the same numbers.
        let conn = conn_with_imap_rows(&[("acct-1", "7"), ("acct-2", "31"), ("acct-2", "8")]).await;

        assert!(
            repoint_provider_message_id(&conn, "acct-1", "7", "31")
                .await
                .expect("repoint"),
            "another account's row 31 does not block the save"
        );
        assert!(
            !repoint_provider_message_id(&conn, "acct-1", "8", "40")
                .await
                .expect("repoint"),
            "a row of another account is never re-pointed"
        );
        assert_eq!(
            repointed_row_id(&conn, "acct-2", "31")
                .await
                .expect("match"),
            None,
            "the other account does not see account 1's re-pointed row"
        );
    }

    #[tokio::test]
    async fn rows_that_were_never_repointed_never_match() {
        // `message_id == id` is how every provider's sync stores a row.
        let conn = conn_with_imap_rows(&[("acct-1", "7")]).await;
        assert_eq!(
            repointed_row_id(&conn, "acct-1", "7").await.expect("match"),
            None
        );
    }

    #[tokio::test]
    async fn two_rows_pointed_at_one_id_are_not_guessed_between() {
        use sea_orm::ConnectionTrait;

        let conn = conn_with_imap_rows(&[("acct-1", "7"), ("acct-1", "8")]).await;
        conn.execute_unprepared("UPDATE emails SET message_id = '31'")
            .await
            .expect("seed the ambiguity");

        assert_eq!(
            repointed_row_id(&conn, "acct-1", "31")
                .await
                .expect("match"),
            None
        );
    }
}
