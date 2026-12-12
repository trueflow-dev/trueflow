use anyhow::{Context, Result, anyhow, bail};
use fs2::FileExt;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::task::{Context as TaskContext, Poll, Wake, Waker};
use std::thread::Thread;
use turso::transaction::TransactionBehavior;
use turso::{Builder, Connection, Database, Row, Value};

use crate::declaration::DeclarationProjectionHash;
use crate::feedback_export::{
    FeedbackCursor, FeedbackCursorCheckpoint, reconcile_feedback_cursor_after_removal,
    validate_feedback_cursor_shape,
};
use crate::github_delivery::{
    GITHUB_DELIVERY_LEDGER_VERSION, GitHubDeliveryLedger, parse_and_validate_ledger_json,
};
use crate::hashing::TreeHash;
use crate::repo_path::RepoPath;

use super::{
    Attestation, BlockDeletion, BlockState, CommentAnchor, CommentScope, CommitId,
    DeclarationDeletion, DeclarationRecordLocator, Identity, Record, RepoRef, ResetStoreOutcome,
    ReviewCheck, ReviewTargetRef, StoreFingerprint, VcsSystem, Verdict,
};

pub(crate) const TURSO_SCHEMA_VERSION: u32 = 1;
const SCHEMA_VERSION_KEY: &str = "schema_version";
const REVIEW_GENERATION_KEY: &str = "review_generation";

const SCHEMA_STATEMENTS: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS schema_meta (
        key TEXT PRIMARY KEY,
        value TEXT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS review_records (
        seq INTEGER PRIMARY KEY AUTOINCREMENT,
        id TEXT NOT NULL UNIQUE,
        version INTEGER NOT NULL,
        target_kind TEXT NOT NULL,
        target_hash TEXT NOT NULL,
        check_name TEXT NOT NULL,
        verdict TEXT NOT NULL,
        identity_type TEXT NOT NULL,
        identity_email TEXT NOT NULL,
        repo_ref_type TEXT NOT NULL,
        repo_ref_vcs_system TEXT,
        repo_ref_revision TEXT,
        effective_revision TEXT,
        block_state TEXT NOT NULL,
        timestamp INTEGER NOT NULL,
        path_hint TEXT,
        line_hint INTEGER,
        note TEXT,
        comment_scope_start_line INTEGER,
        comment_scope_end_line INTEGER,
        comment_context TEXT,
        comment_anchor_json TEXT,
        declaration_path TEXT,
        declaration_key TEXT,
        declaration_locator_json TEXT,
        declaration_deletion_head_revision TEXT,
        block_deletion_head_revision TEXT,
        tags_json TEXT,
        attestations_json TEXT
    )",
    "CREATE INDEX IF NOT EXISTS idx_review_records_target
        ON review_records (target_kind, target_hash, check_name)",
    "CREATE INDEX IF NOT EXISTS idx_review_records_check_ts
        ON review_records (check_name, timestamp DESC, seq DESC)",
    "CREATE INDEX IF NOT EXISTS idx_review_records_verdict_ts
        ON review_records (verdict, timestamp DESC, seq DESC)",
    "CREATE INDEX IF NOT EXISTS idx_review_records_reset_scope
        ON review_records (identity_email, effective_revision)",
    "CREATE INDEX IF NOT EXISTS idx_review_records_path_hint
        ON review_records (path_hint)",
    "CREATE INDEX IF NOT EXISTS idx_review_records_declaration_path
        ON review_records (declaration_path)",
    "CREATE TABLE IF NOT EXISTS feedback_cursor (
        slot INTEGER PRIMARY KEY CHECK (slot = 1),
        version INTEGER NOT NULL,
        record_count INTEGER NOT NULL,
        last_record_id TEXT,
        record_ids_sha256 TEXT NOT NULL,
        pending_record_ids_json TEXT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS github_delivery_ledger (
        slot INTEGER PRIMARY KEY CHECK (slot = 1),
        version INTEGER NOT NULL,
        payload_json TEXT NOT NULL,
        updated_unix_ms INTEGER NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS review_coverage_status_cache (
        cache_key TEXT PRIMARY KEY,
        review_db_fingerprint TEXT NOT NULL,
        status_json TEXT NOT NULL,
        updated_unix_ms INTEGER NOT NULL
    )",
    "CREATE INDEX IF NOT EXISTS idx_coverage_status_updated
        ON review_coverage_status_cache (updated_unix_ms ASC, cache_key ASC)",
    "CREATE TABLE IF NOT EXISTS scan_cache_snapshots (
        snapshot_key TEXT PRIMARY KEY,
        format_version INTEGER NOT NULL,
        root_hash TEXT NOT NULL,
        options_fingerprint TEXT NOT NULL,
        updated_unix_ms INTEGER NOT NULL,
        total_payload_bytes INTEGER NOT NULL
    )",
    "CREATE INDEX IF NOT EXISTS idx_scan_cache_snapshots_updated
        ON scan_cache_snapshots (updated_unix_ms ASC, snapshot_key ASC)",
    "CREATE TABLE IF NOT EXISTS scan_cache_files (
        snapshot_key TEXT NOT NULL,
        path TEXT NOT NULL,
        file_len INTEGER NOT NULL,
        modified_secs INTEGER NOT NULL,
        modified_nanos INTEGER NOT NULL,
        outcome_json TEXT NOT NULL,
        PRIMARY KEY (snapshot_key, path)
    )",
];

const SELECT_REVIEW_RECORDS_COLUMNS: &str = "SELECT
    seq,
    id,
    version,
    target_kind,
    target_hash,
    check_name,
    verdict,
    identity_type,
    identity_email,
    repo_ref_type,
    repo_ref_vcs_system,
    repo_ref_revision,
    effective_revision,
    block_state,
    timestamp,
    path_hint,
    line_hint,
    note,
    comment_scope_start_line,
    comment_scope_end_line,
    comment_context,
    comment_anchor_json,
    declaration_path,
    declaration_key,
    declaration_locator_json,
    declaration_deletion_head_revision,
    block_deletion_head_revision,
    tags_json,
    attestations_json
FROM review_records";

const INSERT_REVIEW_RECORD_SQL: &str = "INSERT INTO review_records (
    id,
    version,
    target_kind,
    target_hash,
    check_name,
    verdict,
    identity_type,
    identity_email,
    repo_ref_type,
    repo_ref_vcs_system,
    repo_ref_revision,
    effective_revision,
    block_state,
    timestamp,
    path_hint,
    line_hint,
    note,
    comment_scope_start_line,
    comment_scope_end_line,
    comment_context,
    comment_anchor_json,
    declaration_path,
    declaration_key,
    declaration_locator_json,
    declaration_deletion_head_revision,
    block_deletion_head_revision,
    tags_json,
    attestations_json
) VALUES (
    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
    ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20,
    ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28
)";

#[derive(Debug, Clone)]
pub(crate) struct TursoStoreBackend {
    db_path: PathBuf,
}

impl TursoStoreBackend {
    pub(crate) fn new(db_path: PathBuf) -> Self {
        Self { db_path }
    }

    pub(crate) fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Executes a read-only database operation if the database file already
    /// exists. Returns `Ok(None)` without creating any files or directories
    /// when absent.
    pub(crate) fn with_existing_read<F, Fut, T>(&self, operation: F) -> Result<Option<T>>
    where
        F: FnOnce(Connection) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        if !self.db_path.exists() {
            return Ok(None);
        }

        with_db_lock(&self.db_path, LockMode::Shared, || {
            if !self.db_path.exists() {
                return Ok(None);
            }

            let path_str = db_path_str(&self.db_path)?;
            let value = block_on_turso(async move {
                let db = open_local_database(path_str, OpenAccessMode::ReadOnly).await?;
                let conn = db
                    .connect()
                    .with_context(|| format!("failed to connect to TursoDB at {path_str}"))?;
                verify_existing_schema(&conn, path_str).await?;
                let result = operation(conn).await?;
                drop(db);
                Ok::<T, anyhow::Error>(result)
            })?;

            Ok(Some(value))
        })
    }

    /// Executes a read-write database operation, initializing the database and
    /// schema if needed.
    pub(crate) fn with_write<F, Fut, T>(&self, operation: F) -> Result<T>
    where
        F: FnOnce(Connection) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        if let Some(parent) = self.db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).with_context(|| {
                format!(
                    "failed to create TursoDB parent directory {}",
                    parent.display()
                )
            })?;
        }

        with_db_lock(&self.db_path, LockMode::Exclusive, || {
            let path_str = db_path_str(&self.db_path)?;

            block_on_turso(async move {
                let db = open_local_database(path_str, OpenAccessMode::ReadWrite).await?;
                let mut conn = db
                    .connect()
                    .with_context(|| format!("failed to connect to TursoDB at {path_str}"))?;
                ensure_schema(&mut conn, path_str).await?;
                let result = operation(conn).await?;
                drop(db);
                Ok::<T, anyhow::Error>(result)
            })
        })
    }

    pub(crate) fn read_history(&self) -> Result<Vec<Record>> {
        let Some(records) = self.with_existing_read(read_all_records_conn)? else {
            return Ok(Vec::new());
        };

        Ok(records)
    }

    pub(crate) fn append(&self, record: &Record) -> Result<()> {
        self.append_batch(std::slice::from_ref(record))
    }

    pub(crate) fn append_batch(&self, records: &[Record]) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }

        let encoded_rows = records
            .iter()
            .map(record_to_params)
            .collect::<Result<Vec<_>>>()?;

        self.with_write(move |mut conn| async move {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .await
                .context("failed to start TursoDB append transaction")?;
            let mut insert_stmt = tx
                .prepare(INSERT_REVIEW_RECORD_SQL)
                .await
                .context("failed to prepare TursoDB review record insert statement")?;

            for params in encoded_rows {
                insert_stmt
                    .execute(params)
                    .await
                    .context("failed to insert review record into TursoDB")?;
            }

            drop(insert_stmt);
            increment_review_generation(&tx).await?;
            tx.commit()
                .await
                .context("failed to commit TursoDB append transaction")?;

            Ok(())
        })
    }

    pub(crate) fn rewrite_with<F, T>(&self, transform: F) -> Result<T>
    where
        F: FnOnce(Vec<Record>) -> Result<(Option<Vec<Record>>, T)>,
    {
        if !self.db_path.exists() {
            let (replacement, out) = transform(Vec::new())?;

            if let Some(records) = replacement
                && !records.is_empty()
            {
                self.append_batch(&records)?;
            }

            return Ok(out);
        }

        self.with_write(move |mut conn| async move {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .await
                .context("failed to start TursoDB rewrite transaction")?;
            let current_records = read_all_records_on(&tx).await?;
            let (replacement, out) = transform(current_records)?;

            if let Some(records) = replacement {
                let encoded_rows = records
                    .iter()
                    .map(record_to_params)
                    .collect::<Result<Vec<_>>>()?;
                tx.execute("DELETE FROM review_records", ())
                    .await
                    .context("failed to clear review_records during rewrite")?;

                if !encoded_rows.is_empty() {
                    let mut insert_stmt = tx
                        .prepare(INSERT_REVIEW_RECORD_SQL)
                        .await
                        .context("failed to prepare TursoDB review record rewrite statement")?;

                    for params in encoded_rows {
                        insert_stmt
                            .execute(params)
                            .await
                            .context("failed to insert rewritten review record into TursoDB")?;
                    }
                }

                increment_review_generation(&tx).await?;
                tx.commit()
                    .await
                    .context("failed to commit TursoDB rewrite transaction")?;
            } else {
                tx.rollback()
                    .await
                    .context("failed to roll back no-op TursoDB rewrite transaction")?;
            }

            Ok(out)
        })
    }

    pub(crate) fn review_database_fingerprint(&self) -> Result<StoreFingerprint> {
        let Some(fingerprint) = self.with_existing_read(|conn| async move {
            let generation = read_review_generation(&conn).await?;
            let mut rows = conn
                .query(
                    "SELECT COUNT(*), COALESCE(MAX(seq), 0) FROM review_records",
                    (),
                )
                .await
                .context("failed to query review_records fingerprint")?;

            let Some(row) = rows
                .next()
                .await
                .context("failed to fetch review_records fingerprint row")?
            else {
                bail!("review_records fingerprint query returned no rows");
            };

            let count_i64 = get_required_i64(&row, 0, "record_count")?;
            let record_count = u64::try_from(count_i64)
                .with_context(|| format!("negative review_records count {count_i64}"))?;
            let max_seq = get_required_i64(&row, 1, "max_seq")?;

            Ok(StoreFingerprint::Turso {
                generation,
                record_count,
                max_seq,
            })
        })?
        else {
            return Ok(StoreFingerprint::Turso {
                generation: 0,
                record_count: 0,
                max_seq: 0,
            });
        };

        Ok(fingerprint)
    }

    pub(crate) fn query_log_filtered(
        &self,
        verdicts: &[Verdict],
        checks: &[ReviewCheck],
        path_filter: Option<&RepoPath>,
        limit: Option<usize>,
    ) -> Result<(Vec<Record>, usize)> {
        let (where_clause, filter_params) = build_log_where_clause(verdicts, checks, path_filter)?;

        let Some(result) = self.with_existing_read(|conn| async move {
            let count_sql = format!("SELECT COUNT(*) FROM review_records{where_clause}");
            let mut count_rows = conn
                .query(&count_sql, filter_params.clone())
                .await
                .context("failed to count matching log records in TursoDB")?;
            let count_row = count_rows
                .next()
                .await
                .context("failed to fetch matching log count row")?
                .ok_or_else(|| anyhow!("log count query returned no rows"))?;
            let total_i64 = get_required_i64(&count_row, 0, "total_matching")?;
            let total_matching = usize::try_from(total_i64)
                .with_context(|| format!("invalid log match count {total_i64}"))?;

            if limit == Some(0) || total_matching == 0 {
                return Ok((Vec::new(), total_matching));
            }

            let mut select_sql = format!(
                "{SELECT_REVIEW_RECORDS_COLUMNS}{where_clause} ORDER BY timestamp DESC, seq DESC"
            );
            let mut select_params = filter_params;

            if let Some(max_items) = limit {
                let limit_i64 = i64::try_from(max_items).with_context(|| {
                    format!("log limit {max_items} exceeds SQLite integer range")
                })?;
                let placeholder = select_params.len() + 1;
                select_sql.push_str(&format!(" LIMIT ?{placeholder}"));
                select_params.push(Value::Integer(limit_i64));
            }

            let mut rows = conn
                .query(&select_sql, select_params)
                .await
                .context("failed to query log records from TursoDB")?;
            let mut records = Vec::new();

            while let Some(row) = rows
                .next()
                .await
                .context("failed to read log record row from TursoDB")?
            {
                records.push(row_to_record(&row)?);
            }

            Ok((records, total_matching))
        })?
        else {
            return Ok((Vec::new(), 0));
        };

        Ok(result)
    }

    pub(crate) fn read_feedback_cursor(&self) -> Result<Option<FeedbackCursor>> {
        let Some(cursor) = self.with_existing_read(read_feedback_cursor_conn)? else {
            return Ok(None);
        };

        Ok(cursor)
    }

    pub(crate) fn write_feedback_cursor(&self, cursor: &FeedbackCursor) -> Result<()> {
        validate_feedback_cursor_shape(cursor)?;
        let params = feedback_cursor_to_params(cursor)?;

        self.with_write(move |mut conn| async move {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .await
                .context("failed to start TursoDB feedback cursor transaction")?;
            write_feedback_cursor_on(&tx, params).await?;
            tx.commit()
                .await
                .context("failed to commit TursoDB feedback cursor transaction")?;

            Ok(())
        })
    }

    pub(crate) fn reset_records_with_cursor_reconcile<F>(
        &self,
        should_remove: F,
    ) -> Result<ResetStoreOutcome>
    where
        F: Fn(&Record) -> bool,
    {
        if !self.db_path.exists() {
            return Ok(ResetStoreOutcome {
                removed_ids: Vec::new(),
                remaining_count: 0,
            });
        }

        self.with_write(move |mut conn| async move {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .await
                .context("failed to start TursoDB reset transaction")?;
            let current_records = read_all_records_on(&tx).await?;
            let removed_ids: Vec<String> = current_records
                .iter()
                .filter(|record| should_remove(record))
                .map(|record| record.id.clone())
                .collect();

            if removed_ids.is_empty() {
                let remaining_count = current_records.len();
                tx.rollback()
                    .await
                    .context("failed to roll back no-op TursoDB reset transaction")?;
                return Ok(ResetStoreOutcome {
                    removed_ids,
                    remaining_count,
                });
            }

            let removed_set: std::collections::HashSet<&str> =
                removed_ids.iter().map(String::as_str).collect();
            let prepared_cursor = match read_feedback_cursor_on(&tx).await? {
                Some(current_cursor) => {
                    let reconciled = reconcile_feedback_cursor_after_removal(
                        &current_cursor,
                        &current_records,
                        &removed_set,
                    )?;

                    Some(feedback_cursor_to_params(&reconciled)?)
                }
                None => None,
            };

            let mut delete_stmt = tx
                .prepare("DELETE FROM review_records WHERE id = ?1")
                .await
                .context("failed to prepare TursoDB reset delete statement")?;

            for id in &removed_ids {
                delete_stmt.execute([id.as_str()]).await.with_context(|| {
                    format!("failed to delete review record {id:?} during TursoDB reset")
                })?;
            }

            drop(delete_stmt);

            if let Some(cursor_params) = prepared_cursor {
                write_feedback_cursor_on(&tx, cursor_params).await?;
            }

            increment_review_generation(&tx).await?;
            tx.commit()
                .await
                .context("failed to commit TursoDB reset transaction")?;

            let remaining_count = current_records.len().saturating_sub(removed_ids.len());

            Ok(ResetStoreOutcome {
                removed_ids,
                remaining_count,
            })
        })
    }

    pub(crate) fn read_github_delivery_ledger(&self) -> Result<Option<GitHubDeliveryLedger>> {
        let Some(ledger) = self.with_existing_read(|conn| async move {
            let mut rows = conn
                .query(
                    "SELECT version, payload_json FROM github_delivery_ledger WHERE slot = 1",
                    (),
                )
                .await
                .context("failed to query github_delivery_ledger from TursoDB")?;

            let Some(row) = rows
                .next()
                .await
                .context("failed to fetch github_delivery_ledger row from TursoDB")?
            else {
                return Ok(None);
            };

            let version_i64 = get_required_i64(&row, 0, "version")?;
            let version = u32::try_from(version_i64)
                .with_context(|| format!("invalid GitHub delivery ledger version {version_i64}"))?;

            if version != GITHUB_DELIVERY_LEDGER_VERSION {
                bail!(
                    "GitHub delivery ledger version {version} is unsupported; expected version {GITHUB_DELIVERY_LEDGER_VERSION}; delivery cannot continue safely until remote state is resolved"
                );
            }

            let payload_json = get_required_text(&row, 1, "payload_json")?;
            let ledger = parse_and_validate_ledger_json(&payload_json, "TursoDB github_delivery_ledger")?;
            Ok(Some(ledger))
        })?
        else {
            return Ok(None);
        };

        Ok(ledger)
    }

    pub(crate) fn write_github_delivery_ledger(&self, ledger: &GitHubDeliveryLedger) -> Result<()> {
        ledger.validate()?;
        let payload_json =
            serde_json::to_string(ledger).context("failed to serialize GitHub delivery ledger")?;
        let updated_unix_ms = current_unix_ms_i64();
        let version = i64::from(GITHUB_DELIVERY_LEDGER_VERSION);

        self.with_write(move |mut conn| async move {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .await
                .context("failed to start TursoDB GitHub delivery ledger transaction")?;
            tx.execute(
                "INSERT OR REPLACE INTO github_delivery_ledger (slot, version, payload_json, updated_unix_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                vec![
                    Value::Integer(1),
                    Value::Integer(version),
                    Value::Text(payload_json),
                    Value::Integer(updated_unix_ms),
                ],
            )
            .await
            .context("failed to persist github_delivery_ledger in TursoDB")?;
            tx.commit()
                .await
                .context("failed to commit TursoDB GitHub delivery ledger transaction")?;

            Ok(())
        })
    }

    pub(crate) fn read_coverage_status_entries(&self) -> Result<Vec<TursoCoverageStatusEntry>> {
        let Some(entries) = self.with_existing_read(|conn| async move {
            let mut rows = conn
                .query(
                    "SELECT cache_key, review_db_fingerprint, status_json, updated_unix_ms
                     FROM review_coverage_status_cache",
                    (),
                )
                .await
                .context("failed to query review_coverage_status_cache from TursoDB")?;
            let mut entries = Vec::new();

            while let Some(row) = rows
                .next()
                .await
                .context("failed to read review_coverage_status_cache row from TursoDB")?
            {
                let cache_key = get_required_text(&row, 0, "cache_key")?;
                let review_db_fingerprint = get_required_text(&row, 1, "review_db_fingerprint")?;
                let status_json = get_required_text(&row, 2, "status_json")?;
                let updated_i64 = get_required_i64(&row, 3, "updated_unix_ms")?;
                let updated_unix_ms = u64::try_from(updated_i64).unwrap_or_default();
                entries.push(TursoCoverageStatusEntry {
                    cache_key,
                    review_db_fingerprint,
                    status_json,
                    updated_unix_ms,
                });
            }

            Ok(entries)
        })?
        else {
            return Ok(Vec::new());
        };

        Ok(entries)
    }

    pub(crate) fn replace_coverage_status_entries(
        &self,
        entries: &[TursoCoverageStatusEntry],
    ) -> Result<()> {
        let rows: Vec<Vec<Value>> = entries
            .iter()
            .map(|entry| {
                let updated = i64::try_from(entry.updated_unix_ms).unwrap_or(i64::MAX);

                vec![
                    Value::Text(entry.cache_key.clone()),
                    Value::Text(entry.review_db_fingerprint.clone()),
                    Value::Text(entry.status_json.clone()),
                    Value::Integer(updated),
                ]
            })
            .collect();

        self.with_write(move |mut conn| async move {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .await
                .context("failed to start TursoDB coverage status cache transaction")?;
            tx.execute("DELETE FROM review_coverage_status_cache", ())
                .await
                .context("failed to clear review_coverage_status_cache in TursoDB")?;

            if !rows.is_empty() {
                let mut insert_stmt = tx
                    .prepare(
                        "INSERT INTO review_coverage_status_cache (
                            cache_key,
                            review_db_fingerprint,
                            status_json,
                            updated_unix_ms
                        ) VALUES (?1, ?2, ?3, ?4)",
                    )
                    .await
                    .context("failed to prepare review_coverage_status_cache insert statement")?;

                for params in rows {
                    insert_stmt
                        .execute(params)
                        .await
                        .context("failed to insert review_coverage_status_cache row in TursoDB")?;
                }
            }

            tx.commit()
                .await
                .context("failed to commit TursoDB coverage status cache transaction")?;

            Ok(())
        })
    }

    pub(crate) fn read_scan_cache_snapshot(
        &self,
        snapshot_key: &str,
        expected_format_version: u32,
        expected_root_hash: &str,
        expected_options_fingerprint: &str,
    ) -> Result<Option<TursoScanCacheSnapshot>> {
        let snapshot_key = snapshot_key.to_string();
        let expected_root_hash = expected_root_hash.to_string();
        let expected_options_fingerprint = expected_options_fingerprint.to_string();

        let Some(snapshot) = self.with_existing_read(move |conn| async move {
            let mut rows = conn
                .query(
                    "SELECT format_version, root_hash, options_fingerprint, updated_unix_ms
                     FROM scan_cache_snapshots WHERE snapshot_key = ?1",
                    vec![Value::Text(snapshot_key.clone())],
                )
                .await
                .context("failed to query scan_cache_snapshots from TursoDB")?;

            let Some(row) = rows
                .next()
                .await
                .context("failed to read scan_cache_snapshots row from TursoDB")?
            else {
                return Ok(None);
            };

            drop(rows);

            let format_version_i64 = get_required_i64(&row, 0, "format_version")?;
            let format_version = u32::try_from(format_version_i64).with_context(|| {
                format!("invalid scan cache format_version {format_version_i64}")
            })?;
            let root_hash = get_required_text(&row, 1, "root_hash")?;
            let options_fingerprint = get_required_text(&row, 2, "options_fingerprint")?;
            let scan_started_i64 = get_required_i64(&row, 3, "updated_unix_ms")?;
            let scan_started_unix_ms = u64::try_from(scan_started_i64).with_context(|| {
                format!("invalid scan cache updated_unix_ms {scan_started_i64}")
            })?;

            if format_version != expected_format_version
                || root_hash != expected_root_hash
                || options_fingerprint != expected_options_fingerprint
            {
                return Ok(None);
            }

            let mut file_rows = conn
                .query(
                    "SELECT path, file_len, modified_secs, modified_nanos, outcome_json
                     FROM scan_cache_files
                     WHERE snapshot_key = ?1
                     ORDER BY path ASC",
                    vec![Value::Text(snapshot_key)],
                )
                .await
                .context("failed to query scan_cache_files from TursoDB")?;
            let mut files = Vec::new();

            while let Some(file_row) = file_rows
                .next()
                .await
                .context("failed to read scan_cache_files row from TursoDB")?
            {
                let path = get_required_text(&file_row, 0, "path")?;
                let file_len_i64 = get_required_i64(&file_row, 1, "file_len")?;
                let file_len = u64::try_from(file_len_i64)
                    .with_context(|| format!("invalid scan cache file_len {file_len_i64}"))?;
                let modified_secs_i64 = get_required_i64(&file_row, 2, "modified_secs")?;
                let modified_secs = u64::try_from(modified_secs_i64).with_context(|| {
                    format!("invalid scan cache modified_secs {modified_secs_i64}")
                })?;
                let modified_nanos_i64 = get_required_i64(&file_row, 3, "modified_nanos")?;
                let modified_nanos = u32::try_from(modified_nanos_i64).with_context(|| {
                    format!("invalid scan cache modified_nanos {modified_nanos_i64}")
                })?;
                let outcome_json = get_required_text(&file_row, 4, "outcome_json")?;
                files.push(TursoScanCacheFileRow {
                    path,
                    file_len,
                    modified_secs,
                    modified_nanos,
                    outcome_json,
                });
            }

            Ok(Some(TursoScanCacheSnapshot {
                format_version,
                root_hash,
                options_fingerprint,
                scan_started_unix_ms,
                files,
            }))
        })?
        else {
            return Ok(None);
        };

        Ok(snapshot)
    }

    pub(crate) fn write_scan_cache_snapshot(&self, write: TursoScanCacheWrite) -> Result<()> {
        let mut total_payload_bytes = 0_u64;
        let mut encoded_files = Vec::with_capacity(write.files.len());

        for file in write.files {
            let path_bytes = u64::try_from(file.path.len()).unwrap_or(u64::MAX);
            let outcome_bytes = u64::try_from(file.outcome_json.len()).unwrap_or(u64::MAX);
            total_payload_bytes = total_payload_bytes
                .saturating_add(path_bytes)
                .saturating_add(outcome_bytes);
            let file_len = i64::try_from(file.file_len).with_context(|| {
                format!(
                    "scan cache file_len {} exceeds SQLite integer range",
                    file.file_len
                )
            })?;
            let modified_secs = i64::try_from(file.modified_secs).with_context(|| {
                format!(
                    "scan cache modified_secs {} exceeds SQLite integer range",
                    file.modified_secs
                )
            })?;
            encoded_files.push(vec![
                Value::Text(write.snapshot_key.clone()),
                Value::Text(file.path),
                Value::Integer(file_len),
                Value::Integer(modified_secs),
                Value::Integer(i64::from(file.modified_nanos)),
                Value::Text(file.outcome_json),
            ]);
        }

        let total_payload_i64 = i64::try_from(total_payload_bytes).unwrap_or(i64::MAX);
        let format_version = i64::from(write.format_version);
        let scan_started_unix_ms =
            i64::try_from(write.scan_started_unix_ms).with_context(|| {
                format!(
                    "scan cache start {} exceeds SQLite integer range",
                    write.scan_started_unix_ms
                )
            })?;
        let snapshot_key = write.snapshot_key;
        let root_hash = write.root_hash;
        let options_fingerprint = write.options_fingerprint;
        let max_snapshots = write.max_snapshots;
        let max_bytes = write.max_bytes;

        self.with_write(move |mut conn| async move {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .await
                .context("failed to start TursoDB scan cache transaction")?;

            tx.execute(
                "DELETE FROM scan_cache_files WHERE snapshot_key = ?1",
                vec![Value::Text(snapshot_key.clone())],
            )
            .await
            .context("failed to clear existing scan_cache_files rows in TursoDB")?;

            // updated_unix_ms holds the scan start: the scanner trusts cached
            // entries against it, and eviction orders snapshots by it.
            tx.execute(
                "INSERT OR REPLACE INTO scan_cache_snapshots (
                    snapshot_key,
                    format_version,
                    root_hash,
                    options_fingerprint,
                    updated_unix_ms,
                    total_payload_bytes
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                vec![
                    Value::Text(snapshot_key.clone()),
                    Value::Integer(format_version),
                    Value::Text(root_hash),
                    Value::Text(options_fingerprint),
                    Value::Integer(scan_started_unix_ms),
                    Value::Integer(total_payload_i64),
                ],
            )
            .await
            .context("failed to upsert scan_cache_snapshots row in TursoDB")?;

            if !encoded_files.is_empty() {
                let mut insert_stmt = tx
                    .prepare(
                        "INSERT INTO scan_cache_files (
                            snapshot_key,
                            path,
                            file_len,
                            modified_secs,
                            modified_nanos,
                            outcome_json
                        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    )
                    .await
                    .context("failed to prepare scan_cache_files insert statement")?;

                for params in encoded_files {
                    insert_stmt
                        .execute(params)
                        .await
                        .context("failed to insert scan_cache_files row in TursoDB")?;
                }
            }

            evict_excess_scan_cache_snapshots(&tx, &snapshot_key, max_snapshots, max_bytes).await?;

            tx.commit()
                .await
                .context("failed to commit TursoDB scan cache transaction")?;

            Ok(())
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TursoCoverageStatusEntry {
    pub(crate) cache_key: String,
    pub(crate) review_db_fingerprint: String,
    pub(crate) status_json: String,
    pub(crate) updated_unix_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TursoScanCacheFileRow {
    pub(crate) path: String,
    pub(crate) file_len: u64,
    pub(crate) modified_secs: u64,
    pub(crate) modified_nanos: u32,
    pub(crate) outcome_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TursoScanCacheSnapshot {
    pub(crate) format_version: u32,
    pub(crate) root_hash: String,
    pub(crate) options_fingerprint: String,
    /// Start of the scan the snapshot's entries are known good as of.
    pub(crate) scan_started_unix_ms: u64,
    pub(crate) files: Vec<TursoScanCacheFileRow>,
}

#[derive(Debug, Clone)]
pub(crate) struct TursoScanCacheWrite {
    pub(crate) snapshot_key: String,
    pub(crate) format_version: u32,
    pub(crate) root_hash: String,
    pub(crate) options_fingerprint: String,
    pub(crate) scan_started_unix_ms: u64,
    pub(crate) files: Vec<TursoScanCacheFileRow>,
    pub(crate) max_snapshots: usize,
    pub(crate) max_bytes: u64,
}

async fn evict_excess_scan_cache_snapshots(
    conn: &Connection,
    keep_snapshot_key: &str,
    max_snapshots: usize,
    max_bytes: u64,
) -> Result<()> {
    let mut rows = conn
        .query(
            "SELECT snapshot_key, total_payload_bytes
             FROM scan_cache_snapshots
             ORDER BY updated_unix_ms ASC, snapshot_key ASC",
            (),
        )
        .await
        .context("failed to query scan_cache_snapshots for eviction")?;
    let mut snapshots = Vec::new();
    let mut total_bytes = 0_u64;

    while let Some(row) = rows
        .next()
        .await
        .context("failed to read scan_cache_snapshots eviction row")?
    {
        let key = get_required_text(&row, 0, "snapshot_key")?;
        let bytes_i64 = get_required_i64(&row, 1, "total_payload_bytes")?;
        let bytes = u64::try_from(bytes_i64).unwrap_or_default();
        total_bytes = total_bytes.saturating_add(bytes);
        snapshots.push((key, bytes));
    }

    drop(rows);

    let mut remaining = snapshots.len();

    if remaining <= max_snapshots && total_bytes <= max_bytes {
        return Ok(());
    }

    for (key, bytes) in snapshots {
        if remaining <= max_snapshots && total_bytes <= max_bytes {
            break;
        }

        if key == keep_snapshot_key {
            continue;
        }

        conn.execute(
            "DELETE FROM scan_cache_files WHERE snapshot_key = ?1",
            vec![Value::Text(key.clone())],
        )
        .await
        .context("failed to delete evicted scan_cache_files rows in TursoDB")?;
        conn.execute(
            "DELETE FROM scan_cache_snapshots WHERE snapshot_key = ?1",
            vec![Value::Text(key)],
        )
        .await
        .context("failed to delete evicted scan_cache_snapshots row in TursoDB")?;
        remaining = remaining.saturating_sub(1);
        total_bytes = total_bytes.saturating_sub(bytes);
    }

    Ok(())
}

pub(crate) fn current_unix_ms_i64() -> i64 {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_millis())
        .unwrap_or_default();

    i64::try_from(millis).unwrap_or(i64::MAX)
}

async fn read_feedback_cursor_conn(conn: Connection) -> Result<Option<FeedbackCursor>> {
    read_feedback_cursor_on(&conn).await
}

async fn read_feedback_cursor_on(conn: &Connection) -> Result<Option<FeedbackCursor>> {
    let mut rows = conn
        .query(
            "SELECT version, record_count, last_record_id, record_ids_sha256, pending_record_ids_json
             FROM feedback_cursor WHERE slot = 1",
            (),
        )
        .await
        .context("failed to query feedback_cursor from TursoDB")?;

    let Some(row) = rows
        .next()
        .await
        .context("failed to read feedback_cursor row from TursoDB")?
    else {
        return Ok(None);
    };

    let version_i64 = get_required_i64(&row, 0, "version")?;
    let version = u32::try_from(version_i64)
        .with_context(|| format!("invalid feedback cursor version {version_i64}"))?;
    let record_count_i64 = get_required_i64(&row, 1, "record_count")?;
    let record_count = u64::try_from(record_count_i64)
        .with_context(|| format!("invalid feedback cursor record_count {record_count_i64}"))?;
    let last_record_id = get_optional_text(&row, 2, "last_record_id")?;
    let record_ids_sha256 = get_required_text(&row, 3, "record_ids_sha256")?;
    let pending_json = get_required_text(&row, 4, "pending_record_ids_json")?;
    let pending_record_ids: Vec<String> = serde_json::from_str(&pending_json)
        .context("invalid pending_record_ids_json in TursoDB feedback_cursor")?;

    let cursor = FeedbackCursor {
        version,
        checkpoint: FeedbackCursorCheckpoint {
            record_count,
            last_record_id,
            record_ids_sha256,
        },
        pending_record_ids,
    };
    validate_feedback_cursor_shape(&cursor)?;
    Ok(Some(cursor))
}

fn feedback_cursor_to_params(cursor: &FeedbackCursor) -> Result<Vec<Value>> {
    validate_feedback_cursor_shape(cursor)?;
    let record_count = i64::try_from(cursor.checkpoint.record_count).with_context(|| {
        format!(
            "feedback cursor record_count {} exceeds SQLite integer range",
            cursor.checkpoint.record_count
        )
    })?;
    let pending_json = serde_json::to_string(&cursor.pending_record_ids)
        .context("failed to serialize feedback cursor pending_record_ids")?;

    Ok(vec![
        Value::Integer(1),
        Value::Integer(i64::from(cursor.version)),
        Value::Integer(record_count),
        opt_text(cursor.checkpoint.last_record_id.clone()),
        Value::Text(cursor.checkpoint.record_ids_sha256.clone()),
        Value::Text(pending_json),
    ])
}

async fn write_feedback_cursor_on(conn: &Connection, params: Vec<Value>) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO feedback_cursor (
            slot,
            version,
            record_count,
            last_record_id,
            record_ids_sha256,
            pending_record_ids_json
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params,
    )
    .await
    .context("failed to persist feedback_cursor in TursoDB")?;

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenAccessMode {
    ReadOnly,
    ReadWrite,
}

async fn open_local_database(path_str: &str, mode: OpenAccessMode) -> Result<Database> {
    let builder = match mode {
        OpenAccessMode::ReadOnly => Builder::new_local(path_str).read_only(true),
        OpenAccessMode::ReadWrite => Builder::new_local(path_str),
    };

    builder
        .build()
        .await
        .with_context(|| format!("failed to open TursoDB at {path_str}"))
}

async fn verify_existing_schema(conn: &Connection, path_str: &str) -> Result<()> {
    let mut table_rows = conn
        .query(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'schema_meta'",
            (),
        )
        .await
        .with_context(|| format!("failed to inspect TursoDB schema at {path_str}"))?;

    let Some(_) = table_rows
        .next()
        .await
        .with_context(|| format!("failed to read TursoDB schema metadata at {path_str}"))?
    else {
        bail!("TursoDB at {path_str} is missing schema_meta table");
    };

    drop(table_rows);

    verify_schema_version_row(conn, path_str).await
}

async fn ensure_schema(conn: &mut Connection, path_str: &str) -> Result<()> {
    let mut table_rows = conn
        .query(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'schema_meta'",
            (),
        )
        .await
        .with_context(|| format!("failed to inspect TursoDB schema at {path_str}"))?;
    let has_meta_table = table_rows
        .next()
        .await
        .with_context(|| format!("failed to read TursoDB schema metadata at {path_str}"))?
        .is_some();
    drop(table_rows);

    if has_meta_table {
        return verify_schema_version_row(conn, path_str).await;
    }

    let mut any_table = conn
        .query(
            "SELECT name FROM sqlite_master WHERE type = 'table' LIMIT 1",
            (),
        )
        .await
        .with_context(|| format!("failed to inspect existing tables at {path_str}"))?;

    if any_table
        .next()
        .await
        .with_context(|| format!("failed to inspect existing table row at {path_str}"))?
        .is_some()
    {
        bail!("TursoDB at {path_str} contains tables without Trueflow schema_meta");
    }

    drop(any_table);

    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .await
        .with_context(|| {
            format!("failed to begin TursoDB schema init transaction at {path_str}")
        })?;

    for statement in SCHEMA_STATEMENTS {
        tx.execute(statement, ())
            .await
            .with_context(|| format!("failed to initialize TursoDB schema at {path_str}"))?;
    }

    tx.execute(
        "INSERT OR IGNORE INTO schema_meta (key, value) VALUES (?1, ?2)",
        [SCHEMA_VERSION_KEY, &TURSO_SCHEMA_VERSION.to_string()],
    )
    .await
    .with_context(|| format!("failed to record TursoDB schema version at {path_str}"))?;
    tx.execute(
        "INSERT OR IGNORE INTO schema_meta (key, value) VALUES (?1, ?2)",
        [REVIEW_GENERATION_KEY, "0"],
    )
    .await
    .with_context(|| format!("failed to initialize TursoDB review generation at {path_str}"))?;
    tx.commit()
        .await
        .with_context(|| format!("failed to commit TursoDB schema init at {path_str}"))?;

    verify_schema_version_row(conn, path_str).await
}

async fn verify_schema_version_row(conn: &Connection, path_str: &str) -> Result<()> {
    let mut rows = conn
        .query(
            "SELECT value FROM schema_meta WHERE key = ?1",
            [SCHEMA_VERSION_KEY],
        )
        .await
        .with_context(|| format!("failed to query schema_version at {path_str}"))?;

    let Some(row) = rows
        .next()
        .await
        .with_context(|| format!("failed to read schema_version row at {path_str}"))?
    else {
        bail!("TursoDB at {path_str} is missing schema_meta.schema_version");
    };

    let raw_version = get_required_text(&row, 0, "schema_version")?;
    let version = raw_version.parse::<u32>().with_context(|| {
        format!("TursoDB at {path_str} has invalid schema_version {raw_version:?}")
    })?;

    if version != TURSO_SCHEMA_VERSION {
        bail!(
            "unsupported TursoDB schema version {version} at {path_str}; expected {TURSO_SCHEMA_VERSION}"
        );
    }

    Ok(())
}

pub(crate) async fn read_all_records_conn(conn: Connection) -> Result<Vec<Record>> {
    read_all_records_on(&conn).await
}

pub(crate) async fn read_all_records_on(conn: &Connection) -> Result<Vec<Record>> {
    let sql = format!("{SELECT_REVIEW_RECORDS_COLUMNS} ORDER BY seq ASC");
    let mut rows = conn
        .query(&sql, ())
        .await
        .context("failed to query review_records from TursoDB")?;
    let mut records = Vec::new();

    while let Some(row) = rows
        .next()
        .await
        .context("failed to read review_records row from TursoDB")?
    {
        records.push(row_to_record(&row)?);
    }

    Ok(records)
}

pub(crate) async fn read_review_generation(conn: &Connection) -> Result<u64> {
    let mut rows = conn
        .query(
            "SELECT value FROM schema_meta WHERE key = ?1",
            [REVIEW_GENERATION_KEY],
        )
        .await
        .context("failed to query review_generation from TursoDB")?;

    let Some(row) = rows
        .next()
        .await
        .context("failed to fetch review_generation row from TursoDB")?
    else {
        return Ok(0);
    };

    let raw = get_required_text(&row, 0, "review_generation")?;

    raw.parse::<u64>()
        .with_context(|| format!("invalid review_generation value {raw:?} in TursoDB"))
}

pub(crate) async fn increment_review_generation(conn: &Connection) -> Result<u64> {
    let next = read_review_generation(conn).await?.saturating_add(1);
    conn.execute(
        "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
        [REVIEW_GENERATION_KEY, &next.to_string()],
    )
    .await
    .context("failed to update review_generation in TursoDB")?;

    Ok(next)
}

fn build_log_where_clause(
    verdicts: &[Verdict],
    checks: &[ReviewCheck],
    path_filter: Option<&RepoPath>,
) -> Result<(String, Vec<Value>)> {
    let mut clauses = Vec::new();
    let mut params = Vec::new();

    if !verdicts.is_empty() {
        let placeholders = verdicts
            .iter()
            .map(|verdict| {
                let idx = params.len() + 1;
                params.push(Value::Text(verdict.as_str().to_string()));
                format!("?{idx}")
            })
            .collect::<Vec<_>>()
            .join(", ");
        clauses.push(format!("verdict IN ({placeholders})"));
    }

    if !checks.is_empty() {
        let placeholders = checks
            .iter()
            .map(|check| {
                let idx = params.len() + 1;
                params.push(Value::Text(check.as_str().to_string()));
                format!("?{idx}")
            })
            .collect::<Vec<_>>()
            .join(", ");
        clauses.push(format!("check_name IN ({placeholders})"));
    }

    if let Some(filter_path) = path_filter
        && !filter_path.is_root()
    {
        let path_with_separator = format!("{}/", filter_path.as_str());
        // SQL text `substr` counts characters, not bytes; `=` uses BINARY
        // collation, so this is a byte-exact prefix test. LIKE would fold ASCII
        // case and diverge from the JSONL backend.
        let prefix_chars = i64::try_from(path_with_separator.chars().count())
            .context("log path filter exceeds SQLite integer range")?;
        let exact_idx = params.len() + 1;
        params.push(Value::Text(filter_path.as_str().to_string()));
        let prefix_len_idx = params.len() + 1;
        params.push(Value::Integer(prefix_chars));
        let prefix_idx = params.len() + 1;
        params.push(Value::Text(path_with_separator));
        clauses.push(format!(
            "(COALESCE(path_hint, declaration_path) = ?{exact_idx} OR substr(COALESCE(path_hint, declaration_path), 1, ?{prefix_len_idx}) = ?{prefix_idx})"
        ));
    }

    if clauses.is_empty() {
        Ok((String::new(), params))
    } else {
        Ok((format!(" WHERE {}", clauses.join(" AND ")), params))
    }
}

pub(crate) fn record_to_params(record: &Record) -> Result<Vec<Value>> {
    record.validate()?;

    let version = i64::from(record.version);
    let (target_kind, target_hash) = match &record.target {
        ReviewTargetRef::Block { hash } => ("block", hash.as_str()),
        ReviewTargetRef::File { hash } => ("file", hash.as_str()),
        ReviewTargetRef::Tree { hash } => ("tree", hash.as_str()),
        ReviewTargetRef::Declaration { hash } => ("declaration", hash.as_str()),
    };
    let (identity_type, identity_email) = match &record.identity {
        Identity::Email { email } => ("email", email.as_str()),
    };
    let (repo_ref_type, repo_ref_vcs_system, repo_ref_revision) = match &record.repo_ref {
        RepoRef::Vcs { system, revision } => (
            "vcs",
            Some(system.as_str().to_string()),
            Some(revision.as_str().to_string()),
        ),
        RepoRef::Unknown => ("unknown", None, None),
    };
    let effective_revision = record
        .effective_revision()
        .map(|rev| rev.as_str().to_string());
    let line_hint = record.line_hint.map(i64::from);
    let (comment_scope_start, comment_scope_end) = match &record.comment_scope {
        Some(scope) => (
            Some(i64::from(scope.start_line)),
            Some(i64::from(scope.end_line)),
        ),
        None => (None, None),
    };
    let comment_anchor_json = record
        .comment_anchor
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .context("failed to serialize comment_anchor")?;
    let (declaration_path, declaration_key, declaration_locator_json) =
        match &record.declaration_locator {
            Some(locator) => (
                Some(locator.path.as_str().to_string()),
                Some(locator.declaration_key.as_str().to_string()),
                Some(
                    serde_json::to_string(locator)
                        .context("failed to serialize declaration_locator")?,
                ),
            ),
            None => (None, None, None),
        };
    let declaration_deletion_head_revision = record
        .declaration_deletion
        .as_ref()
        .map(|deletion| deletion.head_revision.as_str().to_string());
    let block_deletion_head_revision = record
        .block_deletion
        .as_ref()
        .map(|deletion| deletion.head_revision.as_str().to_string());
    let tags_json = record
        .tags
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .context("failed to serialize tags")?;
    let attestations_json = record
        .attestations
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .context("failed to serialize attestations")?;

    Ok(vec![
        Value::Text(record.id.clone()),
        Value::Integer(version),
        Value::Text(target_kind.to_string()),
        Value::Text(target_hash.to_string()),
        Value::Text(record.check.as_str().to_string()),
        Value::Text(record.verdict.as_str().to_string()),
        Value::Text(identity_type.to_string()),
        Value::Text(identity_email.to_string()),
        Value::Text(repo_ref_type.to_string()),
        opt_text(repo_ref_vcs_system),
        opt_text(repo_ref_revision),
        opt_text(effective_revision),
        Value::Text(record.block_state.as_str().to_string()),
        Value::Integer(record.timestamp),
        opt_text(record.path_hint.as_ref().map(|p| p.as_str().to_string())),
        opt_i64(line_hint),
        opt_text(record.note.clone()),
        opt_i64(comment_scope_start),
        opt_i64(comment_scope_end),
        opt_text(record.comment_context.clone()),
        opt_text(comment_anchor_json),
        opt_text(declaration_path),
        opt_text(declaration_key),
        opt_text(declaration_locator_json),
        opt_text(declaration_deletion_head_revision),
        opt_text(block_deletion_head_revision),
        opt_text(tags_json),
        opt_text(attestations_json),
    ])
}

fn row_to_record(row: &Row) -> Result<Record> {
    let seq = get_required_i64(row, 0, "seq")?;

    decode_record_row(row)
        .with_context(|| format!("review history contains malformed record at seq {seq}"))
}

fn decode_record_row(row: &Row) -> Result<Record> {
    let id = get_required_text(row, 1, "id")?;
    let version_i64 = get_required_i64(row, 2, "version")?;
    let version =
        u32::try_from(version_i64).with_context(|| format!("invalid version {version_i64}"))?;
    let target_kind = get_required_text(row, 3, "target_kind")?;
    let target_hash = get_required_text(row, 4, "target_hash")?;
    let target = match target_kind.as_str() {
        "block" => ReviewTargetRef::Block {
            hash: TreeHash::new(target_hash),
        },
        "file" => ReviewTargetRef::File {
            hash: TreeHash::new(target_hash),
        },
        "tree" => ReviewTargetRef::Tree {
            hash: TreeHash::new(target_hash),
        },
        "declaration" => ReviewTargetRef::Declaration {
            hash: DeclarationProjectionHash::new(target_hash),
        },
        other => bail!("unsupported target_kind {other:?}"),
    };

    let check = ReviewCheck::new(get_required_text(row, 5, "check_name")?)?;
    let verdict = get_required_text(row, 6, "verdict")?.parse::<Verdict>()?;

    let identity_type = get_required_text(row, 7, "identity_type")?;
    let identity_email = get_required_text(row, 8, "identity_email")?;
    let identity = match identity_type.as_str() {
        "email" => Identity::Email {
            email: identity_email,
        },
        other => bail!("unsupported identity_type {other:?}"),
    };

    let repo_ref_type = get_required_text(row, 9, "repo_ref_type")?;
    let repo_ref_vcs_system = get_optional_text(row, 10, "repo_ref_vcs_system")?;
    let repo_ref_revision = get_optional_text(row, 11, "repo_ref_revision")?;
    let repo_ref = match (
        repo_ref_type.as_str(),
        repo_ref_vcs_system.as_deref(),
        repo_ref_revision.as_deref(),
    ) {
        ("vcs", Some("git"), Some(revision)) => RepoRef::Vcs {
            system: VcsSystem::Git,
            revision: CommitId::new(revision)?,
        },
        ("unknown", None, None) => RepoRef::Unknown,
        (kind, system, revision) => {
            bail!(
                "inconsistent repo_ref columns: type={kind:?}, system={system:?}, revision={revision:?}"
            );
        }
    };

    let stored_effective_revision = get_optional_text(row, 12, "effective_revision")?;

    let block_state = match get_required_text(row, 13, "block_state")?.as_str() {
        "committed" => BlockState::Committed,
        "uncommitted" => BlockState::Uncommitted,
        "unknown" => BlockState::Unknown,
        other => bail!("unsupported block_state {other:?}"),
    };

    let timestamp = get_required_i64(row, 14, "timestamp")?;
    let path_hint = get_optional_text(row, 15, "path_hint")?
        .map(RepoPath::new)
        .transpose()?;
    let line_hint = get_optional_i64(row, 16, "line_hint")?
        .map(|value| u32::try_from(value).with_context(|| format!("invalid line_hint {value}")))
        .transpose()?;
    let note = get_optional_text(row, 17, "note")?;

    let scope_start = get_optional_i64(row, 18, "comment_scope_start_line")?;
    let scope_end = get_optional_i64(row, 19, "comment_scope_end_line")?;
    let comment_scope = match (scope_start, scope_end) {
        (Some(start), Some(end)) => Some(CommentScope {
            start_line: u32::try_from(start)
                .with_context(|| format!("invalid comment_scope_start_line {start}"))?,
            end_line: u32::try_from(end)
                .with_context(|| format!("invalid comment_scope_end_line {end}"))?,
        }),
        (None, None) => None,
        (start, end) => {
            bail!("inconsistent comment_scope columns: start={start:?}, end={end:?}");
        }
    };

    let comment_context = get_optional_text(row, 20, "comment_context")?;
    let comment_anchor = get_optional_text(row, 21, "comment_anchor_json")?
        .map(|json| serde_json::from_str::<CommentAnchor>(&json))
        .transpose()
        .context("failed to parse comment_anchor_json")?;

    let declaration_path = get_optional_text(row, 22, "declaration_path")?;
    let declaration_key = get_optional_text(row, 23, "declaration_key")?;
    let declaration_locator = get_optional_text(row, 24, "declaration_locator_json")?
        .map(|json| serde_json::from_str::<DeclarationRecordLocator>(&json))
        .transpose()
        .context("failed to parse declaration_locator_json")?;

    match (&declaration_locator, &declaration_path, &declaration_key) {
        (Some(locator), Some(path), Some(key)) => {
            if locator.path.as_str() != path.as_str()
                || locator.declaration_key.as_str() != key.as_str()
            {
                bail!("declaration_path/declaration_key do not match declaration_locator_json");
            }
        }
        (None, None, None) => {}
        _ => bail!("inconsistent declaration locator columns"),
    }

    let declaration_deletion = get_optional_text(row, 25, "declaration_deletion_head_revision")?
        .map(|rev| {
            Ok::<_, anyhow::Error>(DeclarationDeletion {
                head_revision: CommitId::new(rev)?,
            })
        })
        .transpose()?;
    let block_deletion = get_optional_text(row, 26, "block_deletion_head_revision")?
        .map(|rev| {
            Ok::<_, anyhow::Error>(BlockDeletion {
                head_revision: CommitId::new(rev)?,
            })
        })
        .transpose()?;

    let tags = get_optional_text(row, 27, "tags_json")?
        .map(|json| serde_json::from_str::<Vec<String>>(&json))
        .transpose()
        .context("failed to parse tags_json")?;
    let attestations = get_optional_text(row, 28, "attestations_json")?
        .map(|json| serde_json::from_str::<Vec<Attestation>>(&json))
        .transpose()
        .context("failed to parse attestations_json")?;

    let record = Record {
        id,
        version,
        target,
        check,
        verdict,
        identity,
        repo_ref,
        block_state,
        timestamp,
        path_hint,
        line_hint,
        note,
        comment_scope,
        comment_context,
        comment_anchor,
        declaration_locator,
        declaration_deletion,
        block_deletion,
        tags,
        attestations,
    };

    let expected_effective = record.effective_revision().map(CommitId::as_str);

    if stored_effective_revision.as_deref() != expected_effective {
        bail!(
            "effective_revision column {stored_effective_revision:?} does not match record effective revision {expected_effective:?}"
        );
    }

    record.validate()?;
    Ok(record)
}

pub(crate) fn opt_text(value: Option<String>) -> Value {
    match value {
        Some(text) => Value::Text(text),
        None => Value::Null,
    }
}

pub(crate) fn opt_i64(value: Option<i64>) -> Value {
    match value {
        Some(integer) => Value::Integer(integer),
        None => Value::Null,
    }
}

pub(crate) fn get_required_text(row: &Row, idx: usize, name: &str) -> Result<String> {
    match row
        .get_value(idx)
        .with_context(|| format!("missing column {name} at index {idx}"))?
    {
        Value::Text(text) => Ok(text),
        other => bail!("column {name} expected TEXT, got {other:?}"),
    }
}

pub(crate) fn get_optional_text(row: &Row, idx: usize, name: &str) -> Result<Option<String>> {
    match row
        .get_value(idx)
        .with_context(|| format!("missing column {name} at index {idx}"))?
    {
        Value::Null => Ok(None),
        Value::Text(text) => Ok(Some(text)),
        other => bail!("column {name} expected TEXT or NULL, got {other:?}"),
    }
}

pub(crate) fn get_required_i64(row: &Row, idx: usize, name: &str) -> Result<i64> {
    match row
        .get_value(idx)
        .with_context(|| format!("missing column {name} at index {idx}"))?
    {
        Value::Integer(integer) => Ok(integer),
        other => bail!("column {name} expected INTEGER, got {other:?}"),
    }
}

pub(crate) fn get_optional_i64(row: &Row, idx: usize, name: &str) -> Result<Option<i64>> {
    match row
        .get_value(idx)
        .with_context(|| format!("missing column {name} at index {idx}"))?
    {
        Value::Null => Ok(None),
        Value::Integer(integer) => Ok(Some(integer)),
        other => bail!("column {name} expected INTEGER or NULL, got {other:?}"),
    }
}

fn db_path_str(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| anyhow!("TursoDB path is not valid UTF-8: {}", path.display()))
}

fn turso_lock_path(db_path: &Path) -> PathBuf {
    let file_name = db_path
        .file_name()
        .unwrap_or_else(|| OsStr::new("trueflow.db"));
    let mut lock_name = file_name.to_os_string();
    lock_name.push(".lock");
    db_path.with_file_name(lock_name)
}

fn canonicalize_lock_key(path: &Path) -> PathBuf {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let canonical_parent = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());

    match path.file_name() {
        Some(name) => canonical_parent.join(name),
        None => canonical_parent,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockMode {
    Shared,
    Exclusive,
}

fn process_rwlock_for_path(lock_path: &Path) -> Arc<RwLock<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<RwLock<()>>>>> = OnceLock::new();
    let registry = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let key = canonicalize_lock_key(lock_path);
    let mut guard = registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    Arc::clone(
        guard
            .entry(key)
            .or_insert_with(|| Arc::new(RwLock::new(()))),
    )
}

struct FileLockGuard(File);

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn with_db_lock<T>(
    db_path: &Path,
    mode: LockMode,
    action: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let lock_path = turso_lock_path(db_path);
    let process_lock = process_rwlock_for_path(&lock_path);
    let _read_guard;
    let _write_guard;

    match mode {
        LockMode::Shared => {
            _read_guard = Some(
                process_lock
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            _write_guard = None;
        }
        LockMode::Exclusive => {
            _read_guard = None;
            _write_guard = Some(
                process_lock
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
        }
    }

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("failed to open TursoDB lock file {}", lock_path.display()))?;

    match mode {
        LockMode::Shared => file.lock_shared().with_context(|| {
            format!(
                "failed to shared-lock TursoDB lock file {}",
                lock_path.display()
            )
        })?,
        LockMode::Exclusive => file
            .lock_exclusive()
            .with_context(|| format!("failed to lock TursoDB lock file {}", lock_path.display()))?,
    }

    let _file_guard = FileLockGuard(file);
    action()
}

pub(crate) fn block_on_turso<F: Future>(future: F) -> F::Output {
    struct ThreadWaker {
        woken: AtomicBool,
        thread: Thread,
    }

    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.woken.store(true, Ordering::Release);
            self.thread.unpark();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.woken.store(true, Ordering::Release);
            self.thread.unpark();
        }
    }

    let waker_state = Arc::new(ThreadWaker {
        woken: AtomicBool::new(false),
        thread: std::thread::current(),
    });
    let waker = Waker::from(Arc::clone(&waker_state));
    let mut cx = TaskContext::from_waker(&waker);
    let mut future = std::pin::pin!(future);

    loop {
        waker_state.woken.store(false, Ordering::Release);

        match future.as_mut().poll(&mut cx) {
            Poll::Ready(output) => return output,
            Poll::Pending => {
                while !waker_state.woken.load(Ordering::Acquire) {
                    std::thread::park();
                }
            }
        }
    }
}
