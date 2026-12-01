//! SQLite session index (derived from JSONL sessions).

use crate::config::Config;
use crate::error::{Error, Result};
use crate::session::{Session, SessionEntry, SessionHeader};
use crate::session_sqlite::{SqliteConnection, run_on_sqlite_thread};
use crate::session_workdir::{WORKDIR_BINDING_PREFIX, binding_path_from_entries};
use fsqlite::SqliteValue as Value;
use serde::Deserialize;
use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_JSONL_LINE_BYTES: usize = 100 * 1024 * 1024;
// Directory locks become reclaimable after the proper-lockfile-compatible
// 10-second stale horizon. Waiting longer than that is required for immediate
// recovery when a process is killed while updating the session index.
const SESSION_INDEX_LOCK_TIMEOUT: Duration = Duration::from_secs(15);
const SESSION_INDEX_GENERATION_FILENAME: &str = "session-index.generation";
const SESSION_INDEX_METADATA_VERSION: &str = "2";

/// Path spellings used only to discover saved sessions. Keep the recorded
/// directory intact and never canonicalize every historical workspace (which
/// could include offline network shares) while listing one project.
#[derive(Clone)]
pub(crate) struct DiscoveryWorkspace {
    spellings: Vec<String>,
}

impl DiscoveryWorkspace {
    pub(crate) fn new(cwd: &Path) -> Self {
        let mut spellings = vec![cwd.display().to_string()];
        if cwd.is_absolute()
            && let Ok(canonical) = cwd.canonicalize()
            && let Some(text) = canonical.to_str()
        {
            if text != spellings[0] {
                spellings.push(text.to_owned());
            }
            #[cfg(windows)]
            {
                // An extended path can designate a different directory from
                // its plain spelling (e.g. a final dot). Verify the ordinary
                // form before using it to select historical session rows.
                let ordinary = text.strip_prefix(r"\\?\UNC\").map_or_else(
                    || {
                        text.strip_prefix(r"\\?\")
                            .filter(|path| path.as_bytes().get(1) == Some(&b':'))
                            .map(str::to_owned)
                    },
                    |unc| Some(format!(r"\\{unc}")),
                );
                if let Some(ordinary) = ordinary
                    && !spellings.contains(&ordinary)
                    && Path::new(&ordinary).canonicalize().ok().as_ref() == Some(&canonical)
                {
                    spellings.push(ordinary);
                }
            }
        }
        Self { spellings }
    }

    pub(crate) fn matches(&self, recorded: &str) -> bool {
        self.spellings
            .iter()
            .any(|spelling| Path::new(spelling) == Path::new(recorded))
    }
}

#[derive(Debug, Clone)]
pub struct SessionMeta {
    pub path: String,
    pub id: String,
    /// Effective discovery directory, including the latest saved attachment.
    /// The session header retains its original cwd as provenance.
    pub cwd: String,
    pub timestamp: String,
    pub message_count: u64,
    pub last_modified_ms: i64,
    pub size_bytes: u64,
    pub name: Option<String>,
}

/// Pick one representative per logical session. Mixed-backend copies and
/// alternate path spellings can carry the same header ID.
pub(crate) fn picker_rows(
    rows: impl Iterator<Item = SessionMeta>,
) -> (Vec<SessionMeta>, HashMap<String, Vec<String>>) {
    let mut result: Vec<_> = rows.collect();
    result.sort_unstable_by(SessionMeta::resume_order);
    let mut seen = HashSet::new();
    let mut alternates = HashMap::<String, Vec<String>>::new();
    result.retain(|row| {
        if row.id.is_empty() || seen.insert(row.id.clone()) {
            true
        } else {
            alternates
                .entry(row.id.clone())
                .or_default()
                .push(row.path.clone());
            false
        }
    });
    (result, alternates)
}

impl SessionMeta {
    pub(crate) fn resume_order(a: &Self, b: &Self) -> std::cmp::Ordering {
        b.last_modified_ms
            .cmp(&a.last_modified_ms)
            .then_with(|| b.message_count.cmp(&a.message_count))
            .then_with(|| b.size_bytes.cmp(&a.size_bytes))
            .then_with(|| a.path.cmp(&b.path))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionIndexRefreshSummary {
    pub scanned_files: usize,
    pub reused_files: usize,
    pub refreshed_files: usize,
    pub pruned_rows: usize,
    pub failed_files: usize,
}

#[derive(Debug, Clone)]
pub struct SessionIndex {
    db_path: PathBuf,
    lock_path: PathBuf,
}

impl SessionIndex {
    pub fn new() -> Self {
        let root = Config::sessions_dir();
        Self::for_sessions_root(&root)
    }

    pub fn for_sessions_root(root: &Path) -> Self {
        Self {
            db_path: root.join("session-index.sqlite"),
            lock_path: root.join("session-index.lock"),
        }
    }

    pub fn index_session(&self, session: &Session) -> Result<()> {
        let Some(path) = session.path.as_ref() else {
            return Ok(());
        };

        // This public row-repair API receives an already-persisted session, so
        // it cannot publish a genuinely write-ahead witness. Invalidate global
        // freshness and update only the known row; the managed Session save
        // paths use `index_session_snapshot_at_generation` with a ticket taken
        // before persistence and may advance a contiguous generation instead.
        note_session_namespace_change(self.sessions_root())?;
        let meta = if session.has_partial_v2_hydration() {
            // A V2 tail can omit an off-branch attachment. Read its original
            // metadata without hydrating the conversation or mutating caches.
            build_meta_from_file(path)?
        } else {
            build_meta(path, &session.header, &session.entries)?
        };
        self.upsert_meta(meta, None)
    }

    /// Update index metadata for an already-persisted session snapshot.
    ///
    /// This avoids requiring a full `Session` clone when callers already have
    /// header, persisted entries, and aggregate entry stats. The entries must
    /// include off-branch metadata so the latest workspace binding is retained.
    /// Because the snapshot is already on disk,
    /// this conservative repair invalidates global freshness instead of
    /// pretending to have witnessed the preceding write.
    pub fn index_session_snapshot(
        &self,
        path: &Path,
        header: &SessionHeader,
        entries: &[SessionEntry],
        message_count: u64,
        name: Option<String>,
    ) -> Result<()> {
        note_session_namespace_change(self.sessions_root())?;
        let (last_modified_ms, size_bytes) = session_file_stats(path)?;
        let meta = SessionMeta {
            path: path.display().to_string(),
            id: header.id.clone(),
            cwd: binding_path_from_entries(header, entries)?
                .display()
                .to_string(),
            timestamp: header.timestamp.clone(),
            message_count,
            last_modified_ms,
            size_bytes,
            name,
        };
        self.upsert_meta(meta, None)
    }

    fn index_session_snapshot_at_generation(
        &self,
        path: &Path,
        header: &SessionHeader,
        entries: &[SessionEntry],
        message_count: u64,
        name: Option<String>,
        generation: u64,
    ) -> Result<()> {
        let (last_modified_ms, size_bytes) = session_file_stats(path)?;
        let meta = SessionMeta {
            path: path.display().to_string(),
            id: header.id.clone(),
            cwd: binding_path_from_entries(header, entries)?
                .display()
                .to_string(),
            timestamp: header.timestamp.clone(),
            message_count,
            last_modified_ms,
            size_bytes,
            name,
        };
        self.upsert_meta(meta, Some(generation))
    }

    pub(crate) fn upsert_session_meta(&self, meta: SessionMeta) -> Result<()> {
        self.upsert_meta(meta, None)
    }

    fn upsert_meta(&self, meta: SessionMeta, generation: Option<u64>) -> Result<()> {
        self.with_lock(|conn| {
            init_schema(conn)?;

            conn.execute_raw("BEGIN IMMEDIATE")
                .map_err(|e| Error::session(format!("BEGIN failed: {e}")))?;

            let result = (|| -> Result<()> {
                // A row-local save cannot prove that every other session path
                // was discovered successfully. Preserve the last complete-scan
                // epoch (including its deliberate absence after a partial scan).
                upsert_meta_row(conn, meta)?;
                if let Some(generation) = generation {
                    accept_namespace_generation_if_complete(conn, generation)?;
                }
                Ok(())
            })();

            match result {
                Ok(()) => {
                    conn.execute_raw("COMMIT")
                        .map_err(|e| Error::session(format!("COMMIT failed: {e}")))?;
                    Ok(())
                }
                Err(e) => {
                    let _ = conn.execute_raw("ROLLBACK");
                    Err(e)
                }
            }
        })
    }

    pub fn list_sessions(&self, cwd: Option<&str>) -> Result<Vec<SessionMeta>> {
        self.list_sessions_for_cwds(cwd.as_slice())
    }

    /// Query indexed sessions for any verified path spelling of `cwd` without
    /// triggering a full namespace reindex (suitable for latency-sensitive
    /// shell completion queries).
    ///
    /// # Errors
    ///
    /// Returns an error if the session index database cannot be opened or queried.
    pub fn list_sessions_for_workspace(&self, cwd: &Path) -> Result<Vec<SessionMeta>> {
        let workspace = DiscoveryWorkspace::new(cwd);
        let keys: Vec<_> = workspace.spellings.iter().map(String::as_str).collect();
        self.list_sessions_for_cwds(&keys)
    }

    fn list_sessions_for_cwds(&self, cwds: &[&str]) -> Result<Vec<SessionMeta>> {
        self.with_lock(|conn| {
            init_schema(conn)?;

            let mut sql = String::from(
                "SELECT path,id,cwd,timestamp,message_count,last_modified_ms,size_bytes,name FROM sessions",
            );
            let mut params = Vec::with_capacity(cwds.len());
            if !cwds.is_empty() {
                sql.push_str(" WHERE cwd IN (");
                for cwd in cwds {
                    if !params.is_empty() {
                        sql.push(',');
                    }
                    sql.push('?');
                    params.push(Value::from((*cwd).to_owned()));
                }
                sql.push(')');
            }
            sql.push_str(" ORDER BY last_modified_ms DESC");
            let rows = conn
                .query_sync(&sql, &params)
                .map_err(|e| Error::session(format!("Query failed: {e}")))?;

            let mut result = Vec::new();
            for row in rows {
                result.push(row_to_meta(&row)?);
            }
            Ok(result)
        })
    }

    /// Discover a workspace through the derived index, falling back to the
    /// managed session namespace if that cache cannot be read or repaired.
    /// A recovered session need not live in this workspace's storage folder.
    ///
    /// Unlike `list_sessions(Some(cwd))`, discovery includes verified path
    /// spellings of this workspace and repairs a stale index before reading.
    pub fn discover_sessions(&self, cwd: &str) -> Vec<SessionMeta> {
        self.discover_sessions_for_workspace(&DiscoveryWorkspace::new(Path::new(cwd)))
    }

    pub(crate) fn discover_sessions_for_workspace(
        &self,
        workspace: &DiscoveryWorkspace,
    ) -> Vec<SessionMeta> {
        let keys: Vec<_> = workspace.spellings.iter().map(String::as_str).collect();
        let indexed = (|| -> Result<Vec<SessionMeta>> {
            self.reindex_if_stale(Duration::from_secs(60))?;
            let mut sessions = self.list_sessions_for_cwds(&keys)?;
            if sessions.is_empty() {
                self.reindex_all()?;
                sessions = self.list_sessions_for_cwds(&keys)?;
            }
            Ok(sessions)
        })();
        match indexed {
            Ok(sessions) => sessions,
            Err(error) => {
                tracing::warn!(error = %error, "Session index unavailable; reading saved metadata");
                let mut sessions: Vec<SessionMeta> = walk_sessions(self.sessions_root())
                    .into_iter()
                    .filter_map(|path| {
                        let path = path.ok()?;
                        match build_meta_from_file(&path) {
                            Ok(meta) if workspace.matches(&meta.cwd) => Some(meta),
                            Ok(_) => None,
                            Err(error) => {
                                tracing::warn!(
                                    path = %path.display(),
                                    error = %error,
                                    "Skipping invalid session metadata"
                                );
                                None
                            }
                        }
                    })
                    .collect();
                sessions.sort_by(|a, b| {
                    b.last_modified_ms
                        .cmp(&a.last_modified_ms)
                        .then_with(|| a.path.cmp(&b.path))
                });
                sessions
            }
        }
    }

    pub fn delete_session_path(&self, path: &Path) -> Result<()> {
        note_session_namespace_change(self.sessions_root())?;
        let path = path.to_string_lossy().to_string();
        self.with_lock(|conn| {
            init_schema(conn)?;

            conn.execute_raw("BEGIN IMMEDIATE")
                .map_err(|e| Error::session(format!("BEGIN failed: {e}")))?;

            let result = (|| -> Result<()> {
                conn.execute_sync("DELETE FROM sessions WHERE path=?1", &[Value::from(path)])
                    .map_err(|e| Error::session(format!("Delete failed: {e}")))?;
                // Like an upsert, deleting one known row says nothing about
                // undiscovered paths. Only a complete scan may advance the
                // global freshness epoch.
                Ok(())
            })();

            match result {
                Ok(()) => {
                    conn.execute_raw("COMMIT")
                        .map_err(|e| Error::session(format!("COMMIT failed: {e}")))?;
                    Ok(())
                }
                Err(e) => {
                    let _ = conn.execute_raw("ROLLBACK");
                    Err(e)
                }
            }
        })
    }

    pub fn reindex_all(&self) -> Result<()> {
        self.reindex_all_with_after_scan(|| {})
    }

    fn reindex_all_with_after_scan(&self, after_scan: impl FnOnce() + Send) -> Result<()> {
        let sessions_root = self.sessions_root();
        if !sessions_root.exists() {
            return Ok(());
        }
        let sessions_root = sessions_root.to_path_buf();

        self.with_lock(move |conn| {
            let scan_generation = load_session_namespace_generation(&sessions_root)?;
            let mut metas = Vec::new();
            let mut invalid_paths = Vec::new();
            let mut traversal_complete = true;
            let mut metadata_complete = true;
            for entry in walk_sessions(&sessions_root) {
                let path = match entry {
                    Ok(path) => path,
                    Err(err) => {
                        traversal_complete = false;
                        tracing::warn!(
                            error = %err,
                            "Failed to traverse sessions while rebuilding index"
                        );
                        continue;
                    }
                };
                match build_meta_from_file(&path) {
                    Ok(meta) => metas.push(meta),
                    Err(err) => {
                        metadata_complete = false;
                        invalid_paths.push(path.clone());
                        tracing::warn!(
                            path = %path.display(),
                            error = %err,
                            "Failed to rebuild session metadata"
                        );
                    }
                }
            }

            // Keep the advisory index lock across discovery and replacement.
            // Otherwise an upsert that lands after the scan but before DELETE
            // can be erased by this rebuild.
            after_scan();
            let generation_unchanged =
                load_session_namespace_generation(&sessions_root)? == scan_generation;
            init_schema(conn)?;

            conn.execute_raw("BEGIN IMMEDIATE")
                .map_err(|e| Error::session(format!("BEGIN failed: {e}")))?;

            let result = (|| -> Result<()> {
                if traversal_complete {
                    // We reached the complete namespace, so replacement is
                    // safe even if a known file failed metadata validation.
                    // Invalid files are omitted instead of allowing their old
                    // derived rows (or unrelated deleted rows) to survive.
                    conn.execute_sync("DELETE FROM sessions", &[])
                        .map_err(|e| Error::session(format!("Delete failed: {e}")))?;
                } else {
                    // An incomplete scan can leave some subtrees unknown, so
                    // preserve their existing rows. A path that was reached
                    // but failed metadata validation is known-invalid and its
                    // old derived row must not survive.
                    for path in invalid_paths {
                        conn.execute_sync(
                            "DELETE FROM sessions WHERE path=?1",
                            &[Value::from(path.display().to_string())],
                        )
                        .map_err(|e| Error::session(format!("Delete failed: {e}")))?;
                    }
                }

                for meta in metas {
                    upsert_meta_row(conn, meta)?;
                }
                record_scan_completeness(
                    conn,
                    traversal_complete && metadata_complete && generation_unchanged,
                    scan_generation,
                )?;

                Ok(())
            })();

            match result {
                Ok(()) => {
                    conn.execute_raw("COMMIT")
                        .map_err(|e| Error::session(format!("COMMIT failed: {e}")))?;
                    Ok(())
                }
                Err(e) => {
                    let _ = conn.execute_raw("ROLLBACK");
                    Err(e)
                }
            }
        })
    }

    /// Check whether the on-disk index is stale enough to reindex.
    pub fn should_reindex(&self, max_age: Duration) -> bool {
        if !self.db_path.exists() {
            return true;
        }
        // Prefer the persisted sync epoch over the main SQLite file mtime.
        // In WAL mode, recent writes can live in the sidecar files while the
        // base database timestamp stays old enough to look stale.
        let scan_state = self.with_lock(|conn| {
            init_schema(conn)?;
            Ok((
                load_last_sync_epoch_ms(conn)?,
                load_last_scan_generation(conn)?,
            ))
        });
        let Ok((Some(last_sync_epoch_ms), Some(last_scan_generation))) = scan_state else {
            return true;
        };
        let Ok(current_generation) = load_session_namespace_generation(self.sessions_root()) else {
            return true;
        };
        current_generation != last_scan_generation || epoch_ms_is_stale(last_sync_epoch_ms, max_age)
    }

    /// Reindex the session database if the index is stale.
    pub fn reindex_if_stale(&self, max_age: Duration) -> Result<bool> {
        if !self.should_reindex(max_age) {
            return Ok(false);
        }
        self.refresh_incremental()?;
        Ok(true)
    }

    /// Refresh the derived index from disk without reparsing unchanged session files.
    ///
    /// Existing rows are reused when both the on-disk mtime and size match the
    /// indexed snapshot. Changed or new files are streamed for metadata only,
    /// while rows for paths that no longer exist are pruned from the index.
    pub fn refresh_incremental(&self) -> Result<SessionIndexRefreshSummary> {
        self.refresh_incremental_with_file_stats(session_file_stats)
    }

    fn refresh_incremental_with_file_stats(
        &self,
        file_stats: impl Fn(&Path) -> Result<(i64, u64)> + Send,
    ) -> Result<SessionIndexRefreshSummary> {
        self.refresh_incremental_with_file_stats_and_after_scan(file_stats, || {})
    }

    #[allow(clippy::too_many_lines)]
    fn refresh_incremental_with_file_stats_and_after_scan(
        &self,
        file_stats: impl Fn(&Path) -> Result<(i64, u64)> + Send,
        after_scan: impl FnOnce() + Send,
    ) -> Result<SessionIndexRefreshSummary> {
        let sessions_root = self.sessions_root().to_path_buf();
        if !sessions_root.exists() {
            return Ok(SessionIndexRefreshSummary::default());
        }

        // Keep one advisory lock across the indexed snapshot, filesystem scan,
        // and transaction. Otherwise a concurrent newer upsert can be erased
        // or overwritten by conclusions derived from the older snapshot.
        self.with_lock(move |conn| {
            init_schema(conn)?;
            let scan_generation = load_session_namespace_generation(&sessions_root)?;
            let indexed_by_path = load_indexed_sessions_by_path(conn)?;
            let last_complete_scan_epoch_ms = load_last_sync_epoch_ms(conn)?;
            let mut summary = SessionIndexRefreshSummary::default();
            let mut seen_paths = HashSet::new();
            let mut refreshed = Vec::new();
            let mut pruned_paths = HashSet::new();

            for path_result in walk_sessions(&sessions_root) {
                let path = match path_result {
                    Ok(path) => path,
                    Err(err) => {
                        summary.failed_files = summary.failed_files.saturating_add(1);
                        tracing::warn!(
                            error = %err,
                            "Failed to traverse sessions while incrementally refreshing index"
                        );
                        continue;
                    }
                };
                summary.scanned_files = summary.scanned_files.saturating_add(1);
                seen_paths.insert(path.clone());

                let stats = match file_stats(&path) {
                    Ok(stats) => stats,
                    Err(err) => {
                        summary.failed_files = summary.failed_files.saturating_add(1);
                        if indexed_by_path.contains_key(&path) {
                            // The directory entry was observed, but its current
                            // identity can no longer be validated. Keeping the old
                            // derived row selectable would present stale metadata
                            // as though it described the unreadable/racing file.
                            pruned_paths.insert(path.clone());
                        }
                        tracing::warn!(
                            path = %path.display(),
                            error = %err,
                            "Failed to stat session while incrementally refreshing index"
                        );
                        continue;
                    }
                };

                if let Some(indexed) = indexed_by_path.get(&path) {
                    let (last_modified_ms, size_bytes) = stats;
                    // A file whose timestamp shares the complete-scan
                    // millisecond may have been rewritten later in that same
                    // tick. Only strictly older matching identities are safe
                    // to reuse without reparsing.
                    let predates_complete_scan = last_complete_scan_epoch_ms
                        .is_some_and(|epoch_ms| last_modified_ms < epoch_ms);
                    if predates_complete_scan
                        && indexed.last_modified_ms == last_modified_ms
                        && indexed.size_bytes == size_bytes
                    {
                        summary.reused_files = summary.reused_files.saturating_add(1);
                        continue;
                    }
                }

                match build_meta_from_file(&path) {
                    Ok(meta) => {
                        summary.refreshed_files = summary.refreshed_files.saturating_add(1);
                        refreshed.push(meta);
                    }
                    Err(err) => {
                        summary.failed_files = summary.failed_files.saturating_add(1);
                        if indexed_by_path.contains_key(&path) {
                            pruned_paths.insert(path.clone());
                        }
                        tracing::warn!(
                            path = %path.display(),
                            error = %err,
                            "Failed to refresh session metadata while incrementally refreshing index"
                        );
                    }
                }
            }

            for path in indexed_by_path.into_keys() {
                if seen_paths.contains(&path) {
                    continue;
                }
                match session_path_is_missing(&path) {
                    Ok(true) => {
                        pruned_paths.insert(path);
                    }
                    Ok(false) => {}
                    Err(err) => {
                        summary.failed_files = summary.failed_files.saturating_add(1);
                        tracing::warn!(
                            path = %path.display(),
                            error = %err,
                            "Failed to determine whether indexed session path exists during incremental refresh"
                        );
                    }
                }
            }
            summary.pruned_rows = pruned_paths.len();
            after_scan();
            let generation_unchanged =
                load_session_namespace_generation(&sessions_root)? == scan_generation;
            apply_refresh_changes_on_conn(
                conn,
                refreshed,
                pruned_paths.into_iter().collect(),
                summary.failed_files == 0 && generation_unchanged,
                scan_generation,
            )?;
            Ok(summary)
        })
    }

    fn with_lock<T: Send>(
        &self,
        f: impl FnOnce(&SqliteConnection) -> Result<T> + Send,
    ) -> Result<T> {
        if let Some(parent) = self.db_path.parent() {
            fs::create_dir_all(parent)?;
        }
        // `self.lock_path` is `<sessions>/session-index.lock` — the same path
        // upstream TS pi locks with `proper-lockfile`. Use the directory-based
        // protocol (see `crate::file_lock`) so the two interoperate.
        let _lock = crate::file_lock::DirLock::acquire(&self.lock_path, SESSION_INDEX_LOCK_TIMEOUT)
            .map_err(|e| Error::session(format!("session index lock: {e}")))?;

        run_on_sqlite_thread(|| {
            // Opens with strict multi-process refusal and a 5s busy timeout.
            let conn = SqliteConnection::open_read_write(&self.db_path)
                .map_err(|e| Error::session(format!("SQLite open: {e}")))?;

            // Set pragmas for performance
            conn.execute_raw("PRAGMA journal_mode = WAL")
                .map_err(|e| Error::session(format!("PRAGMA journal_mode: {e}")))?;
            conn.execute_raw("PRAGMA synchronous = NORMAL")
                .map_err(|e| Error::session(format!("PRAGMA synchronous: {e}")))?;
            conn.execute_raw("PRAGMA wal_autocheckpoint = 1000")
                .map_err(|e| Error::session(format!("PRAGMA wal_autocheckpoint: {e}")))?;
            conn.execute_raw("PRAGMA foreign_keys = ON")
                .map_err(|e| Error::session(format!("PRAGMA foreign_keys: {e}")))?;

            let result = f(&conn)?;
            conn.close()
                .map_err(|e| Error::session(format!("SQLite close: {e}")))?;
            Ok(result)
        })
    }

    fn apply_refresh_changes(
        &self,
        refreshed: Vec<SessionMeta>,
        pruned_paths: Vec<PathBuf>,
        scan_complete: bool,
    ) -> Result<()> {
        let generation = load_session_namespace_generation(self.sessions_root())?;
        self.with_lock(|conn| {
            init_schema(conn)?;
            apply_refresh_changes_on_conn(conn, refreshed, pruned_paths, scan_complete, generation)
        })
    }

    fn sessions_root(&self) -> &Path {
        self.db_path.parent().unwrap_or_else(|| Path::new("."))
    }
}

impl Default for SessionIndex {
    fn default() -> Self {
        Self::new()
    }
}

fn apply_refresh_changes_on_conn(
    conn: &SqliteConnection,
    refreshed: Vec<SessionMeta>,
    pruned_paths: Vec<PathBuf>,
    scan_complete: bool,
    scan_generation: u64,
) -> Result<()> {
    conn.execute_raw("BEGIN IMMEDIATE")
        .map_err(|e| Error::session(format!("BEGIN failed: {e}")))?;

    let result = (|| -> Result<()> {
        for path in pruned_paths {
            conn.execute_sync(
                "DELETE FROM sessions WHERE path=?1",
                &[Value::from(path.display().to_string())],
            )
            .map_err(|e| Error::session(format!("Delete failed: {e}")))?;
        }

        for meta in refreshed {
            upsert_meta_row(conn, meta)?;
        }

        record_scan_completeness(conn, scan_complete, scan_generation)
    })();

    match result {
        Ok(()) => conn
            .execute_raw("COMMIT")
            .map_err(|e| Error::session(format!("COMMIT failed: {e}"))),
        Err(err) => {
            let _ = conn.execute_raw("ROLLBACK");
            Err(err)
        }
    }
}

/// Queue (currently immediate) index update for a persisted session snapshot.
///
/// Callers use this helper from save paths where index freshness is
/// best-effort and must not fail the underlying session write.
pub(crate) fn enqueue_session_index_snapshot_update(
    sessions_root: &Path,
    path: &Path,
    header: &SessionHeader,
    entries: &[SessionEntry],
    message_count: u64,
    name: Option<String>,
    generation: Option<u64>,
) {
    let sessions_root = sessions_root.to_path_buf();
    let path = path.to_path_buf();
    let header = header.clone();

    let index = SessionIndex::for_sessions_root(&sessions_root);
    let result = if let Some(generation) = generation {
        index.index_session_snapshot_at_generation(
            &path,
            &header,
            entries,
            message_count,
            name,
            generation,
        )
    } else {
        let meta = binding_path_from_entries(&header, entries).and_then(|cwd| {
            session_file_stats(&path).map(|(last_modified_ms, size_bytes)| SessionMeta {
                path: path.display().to_string(),
                id: header.id.clone(),
                cwd: cwd.display().to_string(),
                timestamp: header.timestamp.clone(),
                message_count,
                last_modified_ms,
                size_bytes,
                name,
            })
        });
        meta.and_then(|meta| index.upsert_meta(meta, None))
    };
    if let Err(err) = result {
        // An invalid new binding must not leave the older workspace selectable.
        // Persistence succeeded; index repair remains best-effort.
        let _ = index.delete_session_path(&path);
        tracing::warn!(
            sessions_root = %sessions_root.display(),
            path = %path.display(),
            error = %err,
            "Failed to update session index snapshot"
        );
    }
}

pub(crate) fn begin_session_index_namespace_change(sessions_root: &Path) -> Result<u64> {
    note_session_namespace_change(sessions_root)
}

fn init_schema(conn: &SqliteConnection) -> Result<()> {
    conn.execute_raw(
        "CREATE TABLE IF NOT EXISTS sessions (
            path TEXT PRIMARY KEY,
            id TEXT NOT NULL,
            cwd TEXT NOT NULL,
            timestamp TEXT NOT NULL,
            message_count INTEGER NOT NULL,
            last_modified_ms INTEGER NOT NULL,
            size_bytes INTEGER NOT NULL,
            name TEXT
        )",
    )
    .map_err(|e| Error::session(format!("Create sessions table: {e}")))?;

    conn.execute_raw(
        "CREATE TABLE IF NOT EXISTS meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        )",
    )
    .map_err(|e| Error::session(format!("Create meta table: {e}")))?;

    let version = conn
        .query_sync("SELECT value FROM meta WHERE key='metadata_version'", &[])
        .map_err(|e| Error::session(format!("Read index metadata version: {e}")))?;
    if !matches!(
        version.first().and_then(|row| row.get(0)),
        Some(Value::Text(version)) if version.as_str() == SESSION_INDEX_METADATA_VERSION
    ) {
        // Old rows describe header.cwd, even when mtime and size still match.
        // Invalidate the complete derived snapshot atomically before it can
        // be reused under the new attachment-aware grouping semantics.
        conn.execute_raw("BEGIN IMMEDIATE")
            .map_err(|e| Error::session(format!("BEGIN metadata migration: {e}")))?;
        let result = (|| -> Result<()> {
            conn.execute_raw("DELETE FROM sessions")
                .map_err(|e| Error::session(format!("Clear old session metadata: {e}")))?;
            record_scan_completeness(conn, false, 0)?;
            conn.execute_sync(
                "INSERT OR REPLACE INTO meta (key,value) VALUES ('metadata_version', ?1)",
                &[Value::from(SESSION_INDEX_METADATA_VERSION)],
            )
            .map_err(|e| Error::session(format!("Store index metadata version: {e}")))?;
            Ok(())
        })();
        match result {
            Ok(()) => conn
                .execute_raw("COMMIT")
                .map_err(|e| Error::session(format!("COMMIT metadata migration: {e}")))?,
            Err(err) => {
                let _ = conn.execute_raw("ROLLBACK");
                return Err(err);
            }
        }
    }

    Ok(())
}

fn upsert_meta_row(conn: &SqliteConnection, meta: SessionMeta) -> Result<()> {
    let message_count = sqlite_i64_from_u64("message_count", meta.message_count)?;
    let size_bytes = sqlite_i64_from_u64("size_bytes", meta.size_bytes)?;
    conn.execute_sync(
        "INSERT INTO sessions (path,id,cwd,timestamp,message_count,last_modified_ms,size_bytes,name)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
         ON CONFLICT(path) DO UPDATE SET
           id=excluded.id,
           cwd=excluded.cwd,
           timestamp=excluded.timestamp,
           message_count=excluded.message_count,
           last_modified_ms=excluded.last_modified_ms,
           size_bytes=excluded.size_bytes,
           name=excluded.name",
        &[
            Value::from(meta.path),
            Value::from(meta.id),
            Value::from(meta.cwd),
            Value::from(meta.timestamp),
            Value::from(message_count),
            Value::from(meta.last_modified_ms),
            Value::from(size_bytes),
            meta.name.map_or(Value::Null, Value::from),
        ],
    )
    .map_err(|e| Error::session(format!("Insert failed: {e}")))?;
    Ok(())
}

fn store_sync_epoch(conn: &SqliteConnection) -> Result<()> {
    conn.execute_sync(
        "INSERT INTO meta (key,value) VALUES ('last_sync_epoch_ms', ?1)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        &[Value::from(current_epoch_ms())],
    )
    .map_err(|e| Error::session(format!("Meta update failed: {e}")))?;
    Ok(())
}

fn store_scan_generation(conn: &SqliteConnection, generation: u64) -> Result<()> {
    conn.execute_sync(
        "INSERT INTO meta (key,value) VALUES ('last_scan_generation', ?1)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        &[Value::from(generation.to_string())],
    )
    .map_err(|e| Error::session(format!("Generation update failed: {e}")))?;
    Ok(())
}

fn accept_namespace_generation_if_complete(conn: &SqliteConnection, generation: u64) -> Result<()> {
    if load_last_sync_epoch_ms(conn)?.is_some() {
        let Some(current) = load_last_scan_generation(conn)? else {
            return record_scan_completeness(conn, false, generation);
        };
        if current.checked_add(1) == Some(generation) {
            store_scan_generation(conn, generation)?;
        } else {
            record_scan_completeness(conn, false, generation)?;
        }
    }
    Ok(())
}

fn record_scan_completeness(
    conn: &SqliteConnection,
    scan_complete: bool,
    scan_generation: u64,
) -> Result<()> {
    if scan_complete {
        store_sync_epoch(conn)?;
        return store_scan_generation(conn, scan_generation);
    }

    conn.execute_sync("DELETE FROM meta WHERE key='last_sync_epoch_ms'", &[])
        .map_err(|e| Error::session(format!("Meta invalidation failed: {e}")))?;
    conn.execute_sync("DELETE FROM meta WHERE key='last_scan_generation'", &[])
        .map_err(|e| Error::session(format!("Generation invalidation failed: {e}")))?;
    Ok(())
}

fn session_namespace_generation_path(sessions_root: &Path) -> PathBuf {
    sessions_root.join(SESSION_INDEX_GENERATION_FILENAME)
}

fn load_session_namespace_generation(sessions_root: &Path) -> Result<u64> {
    match fs::metadata(session_namespace_generation_path(sessions_root)) {
        Ok(metadata) => Ok(metadata.len()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(err) => Err(err.into()),
    }
}

/// Open the namespace generation counter for a locked append.
///
/// The handle must carry read access, not just append. On Windows an
/// `append(true)`-only handle is opened with `FILE_APPEND_DATA` and without
/// `GENERIC_READ`/`GENERIC_WRITE`, and `LockFileEx` refuses such a handle with
/// `ERROR_ACCESS_DENIED` (os error 5) — which failed every session save there
/// (gh #239). Unix `flock` ignores the access mode, so the bug never showed up
/// on Linux or macOS. Adding read keeps the append-only write semantics.
fn open_session_namespace_generation_for_lock(path: &Path) -> std::io::Result<std::fs::File> {
    OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(path)
}

fn note_session_namespace_change(sessions_root: &Path) -> Result<u64> {
    fs::create_dir_all(sessions_root)?;
    let path = session_namespace_generation_path(sessions_root);
    let mut generation = open_session_namespace_generation_for_lock(&path)?;
    fs4::FileExt::lock(&generation)?;
    generation.write_all(b"\n")?;
    generation.sync_data()?;
    generation
        .metadata()
        .map(|metadata| metadata.len())
        .map_err(Into::into)
}

fn sqlite_i64_from_u64(field: &str, value: u64) -> Result<i64> {
    i64::try_from(value)
        .map_err(|_| Error::session(format!("{field} exceeds SQLite INTEGER range: {value}")))
}

fn sqlite_u64_from_i64(field: &str, value: i64) -> Result<u64> {
    u64::try_from(value).map_err(|_| {
        Error::session(format!(
            "{field} must be non-negative in session index: {value}"
        ))
    })
}

fn row_text(row: &fsqlite::Row, index: usize, column: &str) -> Result<String> {
    match row.get(index) {
        Some(Value::Text(text)) => Ok(text.as_str().to_string()),
        other => Err(Error::session(format!(
            "get {column}: expected TEXT, got {other:?}"
        ))),
    }
}

fn row_i64(row: &fsqlite::Row, index: usize, column: &str) -> Result<i64> {
    match row.get(index) {
        Some(Value::Integer(value)) => Ok(*value),
        other => Err(Error::session(format!(
            "get {column}: expected INTEGER, got {other:?}"
        ))),
    }
}

// Column order matches the `SELECT path,id,cwd,timestamp,message_count,
// last_modified_ms,size_bytes,name` projection used by every sessions query.
fn row_to_meta(row: &fsqlite::Row) -> Result<SessionMeta> {
    let message_count = row_i64(row, 4, "message_count")?;
    let size_bytes = row_i64(row, 6, "size_bytes")?;

    Ok(SessionMeta {
        path: row_text(row, 0, "path")?,
        id: row_text(row, 1, "id")?,
        cwd: row_text(row, 2, "cwd")?,
        timestamp: row_text(row, 3, "timestamp")?,
        message_count: sqlite_u64_from_i64("message_count", message_count)?,
        last_modified_ms: row_i64(row, 5, "last_modified_ms")?,
        size_bytes: sqlite_u64_from_i64("size_bytes", size_bytes)?,
        name: match row.get(7) {
            Some(Value::Text(text)) => Some(text.as_str().to_string()),
            Some(Value::Null) | None => None,
            other => {
                return Err(Error::session(format!(
                    "get name: expected TEXT or NULL, got {other:?}"
                )));
            }
        },
    })
}

fn load_indexed_sessions_by_path(conn: &SqliteConnection) -> Result<HashMap<PathBuf, SessionMeta>> {
    let rows = conn
        .query_sync(
            "SELECT path,id,cwd,timestamp,message_count,last_modified_ms,size_bytes,name
             FROM sessions",
            &[],
        )
        .map_err(|e| Error::session(format!("Query failed: {e}")))?;
    let mut indexed = HashMap::with_capacity(rows.len());
    for row in rows {
        let meta = row_to_meta(&row)?;
        indexed.insert(PathBuf::from(&meta.path), meta);
    }
    Ok(indexed)
}

fn build_meta(
    path: &Path,
    header: &SessionHeader,
    entries: &[SessionEntry],
) -> Result<SessionMeta> {
    header
        .validate()
        .map_err(|reason| Error::session(format!("Invalid session header: {reason}")))?;
    let (message_count, name) = session_stats(entries);
    let (last_modified_ms, size_bytes) = session_file_stats(path)?;
    Ok(SessionMeta {
        path: path.display().to_string(),
        id: header.id.clone(),
        cwd: binding_path_from_entries(header, entries)?
            .display()
            .to_string(),
        timestamp: header.timestamp.clone(),
        message_count,
        last_modified_ms,
        size_bytes,
        name,
    })
}

fn read_capped_utf8_line_with_limit<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<Option<String>> {
    let limit = u64::try_from(max_bytes)
        .unwrap_or(u64::MAX.saturating_sub(2))
        .saturating_add(2);
    let mut bytes = Vec::new();
    let bytes_read = reader.take(limit).read_until(b'\n', &mut bytes)?;
    if bytes_read == 0 {
        return Ok(None);
    }

    let content_len = bytes.strip_suffix(b"\n").map_or(bytes.len(), <[u8]>::len);
    if content_len > max_bytes {
        if !bytes.ends_with(b"\n") {
            let mut discard = Vec::new();
            loop {
                discard.clear();
                let discarded = reader.read_until(b'\n', &mut discard)?;
                if discarded == 0 || discard.ends_with(b"\n") {
                    break;
                }
            }
        }
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("JSONL line exceeds {max_bytes} bytes"),
        ));
    }

    String::from_utf8(bytes)
        .map(Some)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

fn read_capped_utf8_line<R: BufRead>(reader: &mut R) -> std::io::Result<Option<String>> {
    read_capped_utf8_line_with_limit(reader, MAX_JSONL_LINE_BYTES)
}

pub(crate) fn build_meta_from_file(path: &Path) -> Result<SessionMeta> {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("jsonl") => build_meta_from_jsonl(path),
        #[cfg(feature = "sqlite-sessions")]
        Some("sqlite") => build_meta_from_sqlite(path),
        _ => build_meta_from_jsonl(path),
    }
}

#[derive(Deserialize)]
struct PartialEntry<'a> {
    #[serde(borrow)]
    r#type: Option<&'a serde_json::value::RawValue>,
    #[serde(borrow)]
    name: Option<&'a serde_json::value::RawValue>,
    #[serde(borrow, rename = "customType")]
    custom_type: Option<&'a serde_json::value::RawValue>,
    #[serde(borrow)]
    data: Option<&'a serde_json::value::RawValue>,
}

#[allow(clippy::too_many_lines)]
fn build_meta_from_jsonl(path: &Path) -> Result<SessionMeta> {
    crate::session::ensure_session_file_readable(path)?;
    let file = File::open(path)
        .map_err(|err| Error::session(format!("Read session file {}: {err}", path.display())))?;
    let mut reader = BufReader::new(file);
    let Some(header_line) = read_capped_utf8_line(&mut reader)
        .map_err(|err| Error::session(format!("Read session header {}: {err}", path.display())))?
    else {
        return Err(Error::session(format!(
            "Empty session file {}",
            path.display()
        )));
    };

    let header: SessionHeader = serde_json::from_str(&header_line)
        .map_err(|err| Error::session(format!("Parse session header {}: {err}", path.display())))?;
    header.validate().map_err(|reason| {
        Error::session(format!(
            "Invalid session header {}: {reason}",
            path.display()
        ))
    })?;

    let mut message_count = 0u64;
    let mut name = None;
    let mut binding = Vec::new();
    while let Some(line_buf) = read_capped_utf8_line(&mut reader).map_err(|err| {
        Error::session(format!("Read session entry line {}: {err}", path.display()))
    })? {
        if line_buf.trim().is_empty() {
            continue;
        }
        // A malformed row may be a newer attachment. Never silently revive
        // an older workspace; audit/export still own damaged-source recovery.
        let invalid = |err| {
            Error::session(format!(
                "PI_SESSION_WORKDIR_SOURCE_INVALID: invalid session metadata {}: {err}",
                path.display()
            ))
        };
        let entry: PartialEntry<'_> = serde_json::from_str(&line_buf).map_err(invalid)?;
        let kind: Option<String> = entry
            .r#type
            .map(|value| serde_json::from_str(value.get()))
            .transpose()
            .map_err(invalid)?;
        let kind = kind.ok_or_else(|| {
            Error::session("PI_SESSION_WORKDIR_SOURCE_INVALID: missing session entry type")
        })?;
        let custom_type: Option<String> = entry
            .custom_type
            .map(|value| serde_json::from_str(value.get()))
            .transpose()
            .map_err(invalid)?;
        if kind == "custom" && custom_type.is_none() {
            return Err(Error::session(
                "PI_SESSION_WORKDIR_SOURCE_INVALID: custom entry is missing its type",
            ));
        }
        if custom_type
            .as_deref()
            .is_some_and(|kind| kind.starts_with(WORKDIR_BINDING_PREFIX))
        {
            if kind != "custom" || entry.data.is_some_and(|data| data.get().len() > 64 * 1024) {
                return Err(Error::session(
                    "PI_SESSION_WORKDIR_BINDING_INVALID: invalid workdir metadata",
                ));
            }
            let custom: SessionEntry = serde_json::from_str(&line_buf).map_err(|err| {
                Error::session(format!("PI_SESSION_WORKDIR_BINDING_INVALID: {err}"))
            })?;
            binding.clear();
            binding.push(custom);
        }
        match kind.as_str() {
            "message" => message_count += 1,
            "session_info" if entry.name.is_some() => {
                name = entry
                    .name
                    .map(|value| serde_json::from_str(value.get()))
                    .transpose()
                    .map_err(invalid)?;
            }
            "session" => {
                return Err(Error::session(
                    "PI_SESSION_WORKDIR_SOURCE_INVALID: duplicate session header",
                ));
            }
            _ => {}
        }
    }

    let cwd = binding_path_from_entries(&header, &binding)?
        .display()
        .to_string();

    let meta = fs::metadata(path)?;
    let size_bytes = meta.len();
    let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    let millis = modified
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let last_modified_ms = i64::try_from(millis).unwrap_or(i64::MAX);

    Ok(SessionMeta {
        path: path.display().to_string(),
        id: header.id,
        cwd,
        timestamp: header.timestamp,
        message_count,
        last_modified_ms,
        size_bytes,
        name,
    })
}

#[cfg(feature = "sqlite-sessions")]
fn build_meta_from_sqlite(path: &Path) -> Result<SessionMeta> {
    let meta = futures::executor::block_on(crate::session_sqlite::load_session_meta(path))?;
    let header = meta.header;
    header.validate().map_err(|reason| {
        Error::session(format!(
            "Invalid session header {}: {reason}",
            path.display()
        ))
    })?;
    let (last_modified_ms, size_bytes) = session_file_stats(path)?;

    Ok(SessionMeta {
        path: path.display().to_string(),
        id: header.id,
        cwd: meta.cwd,
        timestamp: header.timestamp,
        message_count: meta.message_count,
        last_modified_ms,
        size_bytes,
        name: meta.name,
    })
}

fn session_stats<T>(entries: &[T]) -> (u64, Option<String>)
where
    T: Borrow<SessionEntry>,
{
    let mut message_count = 0u64;
    let mut name = None;
    for entry in entries {
        match entry.borrow() {
            SessionEntry::Message(_) => message_count += 1,
            SessionEntry::SessionInfo(info) if info.name.is_some() => {
                name.clone_from(&info.name);
            }
            _ => {}
        }
    }
    (message_count, name)
}

#[cfg(feature = "sqlite-sessions")]
fn sqlite_auxiliary_paths(path: &Path) -> [PathBuf; 7] {
    crate::session_sqlite::SQLITE_SIDECAR_SUFFIXES.map(|suffix| {
        let mut candidate = path.as_os_str().to_os_string();
        candidate.push(suffix);
        PathBuf::from(candidate)
    })
}

pub(crate) fn session_file_stats(path: &Path) -> Result<(i64, u64)> {
    let meta = fs::metadata(path)?;
    #[cfg(feature = "sqlite-sessions")]
    let (size, modified) = {
        let mut size = meta.len();
        let mut modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);

        if matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("sqlite")
        ) {
            for auxiliary_path in sqlite_auxiliary_paths(path) {
                let Ok(aux_meta) = fs::metadata(&auxiliary_path) else {
                    continue;
                };
                size = size.saturating_add(aux_meta.len());
                let aux_modified = aux_meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                if aux_modified > modified {
                    modified = aux_modified;
                }
            }
        }

        (size, modified)
    };

    #[cfg(not(feature = "sqlite-sessions"))]
    let (size, modified) = (
        meta.len(),
        meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
    );

    let millis = modified
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let ms = i64::try_from(millis).unwrap_or(i64::MAX);
    Ok((ms, size))
}

pub(crate) fn is_session_file_path(path: &Path) -> bool {
    if let Some(name) = path.file_name().and_then(|n| n.to_str())
        && name.starts_with("session-index.")
    {
        return false;
    }
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("jsonl") => true,
        #[cfg(feature = "sqlite-sessions")]
        Some("sqlite") => true,
        _ => false,
    }
}

fn is_v2_sidecar_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            Path::new(name)
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("v2"))
                || name.contains(".v2.")
        })
}

fn session_path_is_missing(path: &Path) -> std::io::Result<bool> {
    path.try_exists().map(|exists| !exists)
}

pub(crate) fn walk_sessions(root: &Path) -> Vec<std::io::Result<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) => {
                out.push(Err(std::io::Error::new(
                    err.kind(),
                    format!("Read sessions directory {}: {err}", dir.display()),
                )));
                continue;
            }
        };

        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    out.push(Err(std::io::Error::new(
                        err.kind(),
                        format!("Read sessions directory entry {}: {err}", dir.display()),
                    )));
                    continue;
                }
            };
            let path = entry.path();
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(err) => {
                    out.push(Err(std::io::Error::new(
                        err.kind(),
                        format!("Read session file type {}: {err}", path.display()),
                    )));
                    continue;
                }
            };

            if file_type.is_dir() {
                if is_v2_sidecar_dir(&path) {
                    continue;
                }
                stack.push(path);
            } else if file_type.is_symlink() {
                // Allow symlinks to files, but skip symlinked directories to avoid cycles.
                if !is_session_file_path(&path) {
                    continue;
                }
                match fs::metadata(&path) {
                    Ok(meta) if meta.is_file() => {
                        out.push(Ok(path));
                    }
                    Ok(_) => {}
                    Err(err) => out.push(Err(std::io::Error::new(
                        err.kind(),
                        format!("Read session symlink target {}: {err}", path.display()),
                    ))),
                }
            } else if is_session_file_path(&path) {
                out.push(Ok(path));
            }
        }
    }
    out
}

fn current_epoch_ms() -> String {
    chrono::Utc::now().timestamp_millis().to_string()
}

fn current_epoch_ms_i64() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    i64::try_from(millis).unwrap_or(i64::MAX)
}

fn epoch_ms_is_stale(epoch_ms: i64, max_age: Duration) -> bool {
    epoch_ms_is_stale_at(current_epoch_ms_i64(), epoch_ms, max_age)
}

fn epoch_ms_is_stale_at(now_epoch_ms: i64, epoch_ms: i64, max_age: Duration) -> bool {
    let age_ms = now_epoch_ms.saturating_sub(epoch_ms);
    u128::try_from(age_ms).unwrap_or(u128::MAX) >= max_age.as_millis()
}

fn load_last_sync_epoch_ms(conn: &SqliteConnection) -> Result<Option<i64>> {
    let rows = conn
        .query_sync(
            "SELECT value FROM meta WHERE key='last_sync_epoch_ms' LIMIT 1",
            &[],
        )
        .map_err(|err| Error::session(format!("Query meta failed: {err}")))?;
    let Some(row) = rows.into_iter().next() else {
        return Ok(None);
    };
    let value = row_text(&row, 0, "value")?;
    Ok(value.parse::<i64>().ok())
}

fn load_last_scan_generation(conn: &SqliteConnection) -> Result<Option<u64>> {
    let rows = conn
        .query_sync(
            "SELECT value FROM meta WHERE key='last_scan_generation' LIMIT 1",
            &[],
        )
        .map_err(|err| Error::session(format!("Query generation failed: {err}")))?;
    let Some(row) = rows.into_iter().next() else {
        return Ok(None);
    };
    let value = row_text(&row, 0, "last_scan_generation")?;
    value
        .parse::<u64>()
        .map(Some)
        .map_err(|err| Error::session(format!("Invalid last_scan_generation: {err}")))
}

#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod test_common;

#[cfg(test)]
mod tests {
    use super::*;

    use super::test_common::TestHarness;
    use crate::model::UserContent;
    use crate::session::{EntryBase, MessageEntry, SessionInfoEntry, SessionMessage};
    use pretty_assertions::assert_eq;
    use proptest::prelude::*;
    use proptest::string::string_regex;
    use std::collections::HashMap;
    use std::fs;
    #[cfg(unix)]
    use std::process::Command;
    use std::time::{Duration, Instant};

    /// gh #239: the handle `note_session_namespace_change` locks must carry
    /// read access. Windows `LockFileEx` rejects an append-only handle with
    /// `ERROR_ACCESS_DENIED`; Unix `flock` does not care, so the lock itself
    /// cannot demonstrate the bug here. Reading through the handle can: an
    /// append-only handle refuses reads on every platform.
    #[test]
    fn namespace_generation_handle_is_readable_so_windows_can_lock_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(SESSION_INDEX_GENERATION_FILENAME);
        fs::write(&path, b"\n\n").expect("seed generation");

        let mut handle =
            open_session_namespace_generation_for_lock(&path).expect("open generation");
        let mut existing = Vec::new();
        handle
            .read_to_end(&mut existing)
            .expect("the generation handle must be readable; append-only handles cannot be locked on Windows");
        assert_eq!(existing, b"\n\n");

        fs4::FileExt::lock(&handle).expect("lock generation");
        handle.write_all(b"\n").expect("append under lock");
        fs4::FileExt::unlock(&handle).expect("unlock generation");
        drop(handle);
        assert_eq!(
            fs::read(&path).expect("read generation"),
            b"\n\n\n",
            "the write must still append, never overwrite from offset 0"
        );
    }

    #[test]
    fn namespace_change_counts_up_from_an_absent_generation_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("sessions");
        assert_eq!(load_session_namespace_generation(&root).expect("absent"), 0);
        assert_eq!(note_session_namespace_change(&root).expect("first"), 1);
        assert_eq!(note_session_namespace_change(&root).expect("second"), 2);
        assert_eq!(load_session_namespace_generation(&root).expect("load"), 2);
    }

    fn write_session_jsonl(path: &Path, header: &SessionHeader, entries: &[SessionEntry]) {
        let mut jsonl = String::new();
        jsonl.push_str(&serde_json::to_string(header).expect("serialize session header"));
        jsonl.push('\n');
        for entry in entries {
            jsonl.push_str(&serde_json::to_string(entry).expect("serialize session entry"));
            jsonl.push('\n');
        }
        fs::write(path, jsonl).expect("write session jsonl");
    }

    fn make_header(id: &str, cwd: &str) -> SessionHeader {
        let mut header = SessionHeader::new();
        header.id = id.to_string();
        header.cwd = cwd.to_string();
        header
    }

    fn make_user_entry(parent_id: Option<String>, id: &str, text: &str) -> SessionEntry {
        SessionEntry::Message(MessageEntry {
            base: EntryBase::new(parent_id, id.to_string()),
            message: SessionMessage::User {
                content: UserContent::Text(text.to_string()),
                timestamp: Some(chrono::Utc::now().timestamp_millis()),
            },
        })
    }

    fn make_session_info_entry(
        parent_id: Option<String>,
        id: &str,
        name: Option<&str>,
    ) -> SessionEntry {
        SessionEntry::SessionInfo(SessionInfoEntry {
            base: EntryBase::new(parent_id, id.to_string()),
            name: name.map(ToString::to_string),
            source: None,
        })
    }

    fn read_meta_last_sync_epoch_ms(index: &SessionIndex) -> String {
        index
            .with_lock(|conn| {
                init_schema(conn)?;
                let rows = conn
                    .query_sync(
                        "SELECT value FROM meta WHERE key='last_sync_epoch_ms' LIMIT 1",
                        &[],
                    )
                    .map_err(|err| Error::session(format!("Query meta failed: {err}")))?;
                let row = rows
                    .into_iter()
                    .next()
                    .ok_or_else(|| Error::session("Missing meta row".to_string()))?;
                row_text(&row, 0, "value")
            })
            .expect("read meta.last_sync_epoch_ms")
    }

    #[derive(Debug, Clone)]
    struct ArbitraryMetaRow {
        id: String,
        cwd: String,
        timestamp: String,
        message_count: i64,
        last_modified_ms: i64,
        size_bytes: i64,
        name: Option<String>,
    }

    fn ident_strategy() -> impl Strategy<Value = String> {
        string_regex("[a-z0-9_-]{1,16}").expect("valid identifier regex")
    }

    fn cwd_strategy() -> impl Strategy<Value = String> {
        prop_oneof![
            Just("cwd-a".to_string()),
            Just("cwd-b".to_string()),
            string_regex("[a-z0-9_./-]{1,20}").expect("valid cwd regex"),
        ]
    }

    fn timestamp_strategy() -> impl Strategy<Value = String> {
        string_regex("[0-9TZ:.-]{10,32}").expect("valid timestamp regex")
    }

    fn optional_name_strategy() -> impl Strategy<Value = Option<String>> {
        prop::option::of(string_regex("[A-Za-z0-9 _.:-]{0,32}").expect("valid name regex"))
    }

    fn arbitrary_meta_row_strategy() -> impl Strategy<Value = ArbitraryMetaRow> {
        (
            ident_strategy(),
            cwd_strategy(),
            timestamp_strategy(),
            any::<i64>(),
            any::<i64>(),
            any::<i64>(),
            optional_name_strategy(),
        )
            .prop_map(
                |(id, cwd, timestamp, message_count, last_modified_ms, size_bytes, name)| {
                    ArbitraryMetaRow {
                        id,
                        cwd,
                        timestamp,
                        message_count,
                        last_modified_ms,
                        size_bytes,
                        name,
                    }
                },
            )
    }

    #[test]
    fn index_session_on_in_memory_session_is_noop() {
        let harness = TestHarness::new("index_session_on_in_memory_session_is_noop");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(&root).expect("create root dir");
        let index = SessionIndex::for_sessions_root(&root);
        let session = Session::in_memory();

        index
            .index_session(&session)
            .expect("index in-memory session");

        harness
            .log()
            .info_ctx("verify", "No index files created", |ctx| {
                ctx.push(("db_path".into(), index.db_path.display().to_string()));
                ctx.push(("lock_path".into(), index.lock_path.display().to_string()));
            });
        assert!(!index.db_path.exists());
        assert!(!index.lock_path.exists());
    }

    #[test]
    fn index_session_inserts_row_without_claiming_global_scan_freshness() {
        let harness =
            TestHarness::new("index_session_inserts_row_without_claiming_global_scan_freshness");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(&root).expect("create root dir");
        let index = SessionIndex::for_sessions_root(&root);

        let session_path = harness.temp_path("sessions/project/a.jsonl");
        fs::create_dir_all(session_path.parent().expect("parent")).expect("create session dir");
        fs::write(&session_path, "hello").expect("write session file");

        let mut session = Session::in_memory();
        session.header = make_header("id-a", "cwd-a");
        session.path = Some(session_path.clone());
        session.entries.push(make_user_entry(None, "m1", "hi"));

        index.index_session(&session).expect("index session");

        let sessions = index.list_sessions(Some("cwd-a")).expect("list sessions");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "id-a");
        assert_eq!(sessions[0].cwd, "cwd-a");
        assert_eq!(sessions[0].message_count, 1);
        assert_eq!(sessions[0].path, session_path.display().to_string());

        assert!(
            index.should_reindex(Duration::from_secs(3600)),
            "indexing one row must not claim a complete namespace scan"
        );
    }

    #[test]
    fn index_session_updates_existing_row() {
        let harness = TestHarness::new("index_session_updates_existing_row");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(&root).expect("create root dir");
        let index = SessionIndex::for_sessions_root(&root);

        let session_path = harness.temp_path("sessions/project/update.jsonl");
        fs::create_dir_all(session_path.parent().expect("parent")).expect("create session dir");
        fs::write(&session_path, "first").expect("write session file");

        let mut session = Session::in_memory();
        session.header = make_header("id-update", "cwd-update");
        session.path = Some(session_path.clone());
        session.entries.push(make_user_entry(None, "m1", "hi"));

        index
            .index_session(&session)
            .expect("index session first time");
        let first_meta = index
            .list_sessions(Some("cwd-update"))
            .expect("list sessions")[0]
            .clone();

        std::thread::sleep(Duration::from_millis(10));
        fs::write(&session_path, "second-longer").expect("rewrite session file");
        session
            .entries
            .push(make_user_entry(Some("m1".to_string()), "m2", "again"));

        index
            .index_session(&session)
            .expect("index session second time");
        let second_meta = index
            .list_sessions(Some("cwd-update"))
            .expect("list sessions")[0]
            .clone();

        harness.log().info_ctx("verify", "row updated", |ctx| {
            ctx.push((
                "first_message_count".into(),
                first_meta.message_count.to_string(),
            ));
            ctx.push((
                "second_message_count".into(),
                second_meta.message_count.to_string(),
            ));
            ctx.push(("first_size".into(), first_meta.size_bytes.to_string()));
            ctx.push(("second_size".into(), second_meta.size_bytes.to_string()));
        });

        assert_eq!(second_meta.message_count, 2);
        assert!(second_meta.size_bytes >= first_meta.size_bytes);
        assert!(second_meta.last_modified_ms >= first_meta.last_modified_ms);
        assert!(index.should_reindex(Duration::from_secs(3600)));
    }

    #[test]
    fn list_sessions_orders_by_last_modified_desc() {
        let harness = TestHarness::new("list_sessions_orders_by_last_modified_desc");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(&root).expect("create root dir");
        let index = SessionIndex::for_sessions_root(&root);

        let path_a = harness.temp_path("sessions/project/a.jsonl");
        fs::create_dir_all(path_a.parent().expect("parent")).expect("create dirs");
        fs::write(&path_a, "a").expect("write file a");

        let mut session_a = Session::in_memory();
        session_a.header = make_header("id-a", "cwd-a");
        session_a.path = Some(path_a);
        session_a.entries.push(make_user_entry(None, "m1", "a"));
        index.index_session(&session_a).expect("index a");

        std::thread::sleep(Duration::from_millis(10));

        let path_b = harness.temp_path("sessions/project/b.jsonl");
        fs::create_dir_all(path_b.parent().expect("parent")).expect("create dirs");
        fs::write(&path_b, "bbbbb").expect("write file b");

        let mut session_b = Session::in_memory();
        session_b.header = make_header("id-b", "cwd-b");
        session_b.path = Some(path_b);
        session_b.entries.push(make_user_entry(None, "m1", "b"));
        index.index_session(&session_b).expect("index b");

        let sessions = index.list_sessions(None).expect("list sessions");
        harness
            .log()
            .info("verify", format!("listed {} sessions", sessions.len()));
        assert!(sessions.len() >= 2);
        assert_eq!(sessions[0].id, "id-b");
        assert_eq!(sessions[1].id, "id-a");
        assert!(sessions[0].last_modified_ms >= sessions[1].last_modified_ms);
    }

    #[test]
    fn list_sessions_filters_by_cwd() {
        let harness = TestHarness::new("list_sessions_filters_by_cwd");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(&root).expect("create root dir");
        let index = SessionIndex::for_sessions_root(&root);

        for (id, cwd) in [("id-a", "cwd-a"), ("id-b", "cwd-b")] {
            let path = harness.temp_path(format!("sessions/project/{id}.jsonl"));
            fs::create_dir_all(path.parent().expect("parent")).expect("create dirs");
            fs::write(&path, id).expect("write session file");

            let mut session = Session::in_memory();
            session.header = make_header(id, cwd);
            session.path = Some(path);
            session.entries.push(make_user_entry(None, "m1", id));
            index.index_session(&session).expect("index session");
        }

        let only_a = index
            .list_sessions(Some("cwd-a"))
            .expect("list sessions cwd-a");
        assert_eq!(only_a.len(), 1);
        assert_eq!(only_a[0].id, "id-a");
    }

    #[test]
    fn discovery_finds_canonical_attachments_from_another_workspace_spelling() {
        let temp = tempfile::tempdir().expect("fixture");
        let project = temp.path().join("project");
        let other = temp.path().join("other");
        let storage = temp.path().join("sessions");
        for directory in [&project, &other, &storage] {
            fs::create_dir(directory).expect("fixture directory");
        }
        for (id, cwd) in [("target", &project), ("unrelated", &other)] {
            let cwd = cwd.canonicalize().expect("canonical cwd");
            write_session_jsonl(
                &storage.join(format!("{id}.jsonl")),
                &make_header(id, cwd.to_str().expect("UTF-8 cwd")),
                &[make_user_entry(None, "m1", "saved turn")],
            );
        }
        let workspace = DiscoveryWorkspace::new(&project.join("."));
        let index = SessionIndex::for_sessions_root(&storage);
        let rows = index.discover_sessions(project.join(".").to_str().expect("UTF-8 cwd"));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "target");
        assert!(workspace.matches(&rows[0].cwd));

        let fast_rows = index
            .list_sessions_for_workspace(&project.join("."))
            .expect("indexed workspace spelling lookup");
        assert_eq!(fast_rows.len(), 1);
        assert_eq!(fast_rows[0].id, "target");
        let other_rows = index
            .list_sessions_for_workspace(&other.join("."))
            .expect("other workspace spelling lookup");
        assert_eq!(other_rows.len(), 1);
        assert_eq!(other_rows[0].id, "unrelated");
    }

    #[test]
    fn discover_sessions_fallback_sorts_newest_first() {
        let temp = tempfile::tempdir().expect("fixture");
        let project = temp.path().join("project");
        let storage = temp.path().join("sessions");
        fs::create_dir(&project).expect("project dir");
        fs::create_dir(&storage).expect("storage dir");

        let canonical_cwd = project.canonicalize().expect("canonical cwd");
        let cwd_str = canonical_cwd.to_str().expect("UTF-8 cwd");
        let older_path = storage.join("aaa-older.jsonl");
        let newer_path = storage.join("zzz-newer.jsonl");
        let newest_path = storage.join("mmm-newest.jsonl");
        for (path, id, mtime_secs) in [
            (&older_path, "older", 1_700_000_100),
            (&newer_path, "newer", 1_700_000_200),
            (&newest_path, "newest", 1_700_000_300),
        ] {
            write_session_jsonl(
                path,
                &make_header(id, cwd_str),
                &[make_user_entry(None, "m1", "turn")],
            );
            filetime::set_file_mtime(path, filetime::FileTime::from_unix_time(mtime_secs, 0))
                .expect("set deterministic mtime");
        }

        let index = SessionIndex::for_sessions_root(&storage);
        // Place a directory at db_path so SQLite open fails even when running as root,
        // forcing the walk_sessions() fallback path.
        fs::create_dir(&index.db_path).expect("block db_path with directory");

        let rows = index.discover_sessions(project.join(".").to_str().expect("UTF-8 cwd"));
        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, vec!["newest", "newer", "older"]);
    }

    #[test]
    fn reindex_all_is_noop_when_sessions_root_missing() {
        let harness = TestHarness::new("reindex_all_is_noop_when_sessions_root_missing");
        let missing_root = harness.temp_path("does-not-exist");
        let index = SessionIndex::for_sessions_root(&missing_root);

        index.reindex_all().expect("reindex_all");
        assert!(!index.db_path.exists());
        assert!(!index.lock_path.exists());
    }

    #[test]
    fn reindex_all_rebuilds_index_from_disk() {
        let harness = TestHarness::new("reindex_all_rebuilds_index_from_disk");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(&root).expect("create root dir");
        let index = SessionIndex::for_sessions_root(&root);

        let path = harness.temp_path("sessions/project/reindex.jsonl");
        fs::create_dir_all(path.parent().expect("parent")).expect("create dirs");

        let header = make_header("id-reindex", "cwd-reindex");
        let entries = vec![
            make_user_entry(None, "m1", "hello"),
            make_session_info_entry(Some("m1".to_string()), "info1", Some("My Session")),
            make_user_entry(Some("info1".to_string()), "m2", "world"),
        ];
        write_session_jsonl(&path, &header, &entries);

        index.reindex_all().expect("reindex_all");

        let sessions = index
            .list_sessions(Some("cwd-reindex"))
            .expect("list sessions");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "id-reindex");
        assert_eq!(sessions[0].message_count, 2);
        assert_eq!(sessions[0].name.as_deref(), Some("My Session"));

        let meta_value = read_meta_last_sync_epoch_ms(&index);
        harness.log().info_ctx("verify", "meta updated", |ctx| {
            ctx.push(("value".into(), meta_value.clone()));
        });
        assert!(meta_value.parse::<i64>().unwrap_or(0) > 0);
    }

    #[test]
    fn reindex_all_holds_index_lock_across_scan_and_replacement() {
        let harness = TestHarness::new("reindex_all_holds_index_lock_across_scan_and_replacement");
        let root = harness.temp_path("sessions");
        let project_dir = root.join("project");
        fs::create_dir_all(&project_dir).expect("create dirs");

        let first_path = project_dir.join("first.jsonl");
        let first_header = make_header("id-first", "cwd-reindex-lock");
        write_session_jsonl(
            &first_path,
            &first_header,
            &[make_user_entry(None, "m1", "first")],
        );

        let index = SessionIndex::for_sessions_root(&root);
        let reindex = index.clone();
        let lock_path = reindex.lock_path.clone();
        let (scan_ready_tx, scan_ready_rx) = std::sync::mpsc::sync_channel(0);
        let (release_scan_tx, release_scan_rx) = std::sync::mpsc::sync_channel(0);
        let reindex_handle = std::thread::spawn(move || {
            reindex.reindex_all_with_after_scan(move || {
                assert!(
                    lock_path.is_dir(),
                    "the index lock directory must exist throughout replacement"
                );
                scan_ready_tx.send(()).expect("signal completed scan");
                release_scan_rx.recv().expect("release completed scan");
            })
        });
        scan_ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reindex should reach completed-scan hook");

        let second_path = project_dir.join("second.jsonl");
        let second_header = make_header("id-second", "cwd-reindex-lock");
        write_session_jsonl(
            &second_path,
            &second_header,
            &[make_user_entry(None, "m2", "second")],
        );

        let updater = index.clone();
        let (update_done_tx, update_done_rx) = std::sync::mpsc::channel();
        let generation_before =
            load_session_namespace_generation(&root).expect("read generation before update");
        let update_handle = std::thread::spawn(move || {
            let result = updater.index_session_snapshot(&second_path, &second_header, &[], 1, None);
            update_done_tx.send(()).expect("signal update completion");
            result
        });
        let generation_deadline = Instant::now() + Duration::from_secs(5);
        while load_session_namespace_generation(&root).expect("read concurrent generation")
            <= generation_before
            && Instant::now() < generation_deadline
        {
            std::thread::yield_now();
        }
        assert!(
            load_session_namespace_generation(&root).expect("read changed generation")
                > generation_before,
            "concurrent update must publish its namespace generation"
        );
        assert!(
            matches!(
                update_done_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ),
            "concurrent upsert must not complete while the scan lock is held"
        );

        release_scan_tx.send(()).expect("release reindex");
        reindex_handle
            .join()
            .expect("join reindex thread")
            .expect("reindex should succeed");
        update_handle
            .join()
            .expect("join update thread")
            .expect("concurrent update should succeed");

        let ids: HashSet<_> = index
            .list_sessions(Some("cwd-reindex-lock"))
            .expect("list sessions after concurrent rebuild")
            .into_iter()
            .map(|meta| meta.id)
            .collect();
        assert_eq!(
            ids,
            HashSet::from(["id-first".to_string(), "id-second".to_string()]),
            "the rebuild must not erase an upsert that began after its scan"
        );
        assert!(
            index.should_reindex(Duration::from_secs(3600)),
            "a namespace change during discovery must prevent a fresh-scan claim"
        );
    }

    #[test]
    fn reindex_all_skips_invalid_jsonl_files() {
        let harness = TestHarness::new("reindex_all_skips_invalid_jsonl_files");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(&root).expect("create root dir");
        let index = SessionIndex::for_sessions_root(&root);

        let good = harness.temp_path("sessions/project/good.jsonl");
        fs::create_dir_all(good.parent().expect("parent")).expect("create dirs");
        let header = make_header("id-good", "cwd-good");
        let entries = vec![make_user_entry(None, "m1", "ok")];
        write_session_jsonl(&good, &header, &entries);

        let bad = harness.temp_path("sessions/project/bad.jsonl");
        fs::write(&bad, "not-json\n{").expect("write bad jsonl");

        index.reindex_all().expect("reindex_all should succeed");
        let sessions = index.list_sessions(None).expect("list sessions");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "id-good");
        assert!(
            index.should_reindex(Duration::from_secs(3600)),
            "a partial rebuild must remain stale so the invalid file is retried"
        );
    }

    #[test]
    fn reindex_all_complete_traversal_drops_stale_rows_despite_invalid_file() {
        let harness = TestHarness::new(
            "reindex_all_complete_traversal_drops_stale_rows_despite_invalid_file",
        );
        let root = harness.temp_path("sessions");
        let project_dir = root.join("project");
        fs::create_dir_all(&project_dir).expect("create dirs");
        let index = SessionIndex::for_sessions_root(&root);

        let stale_path = project_dir.join("stale.jsonl");
        index
            .apply_refresh_changes(
                vec![SessionMeta {
                    path: stale_path.display().to_string(),
                    id: "id-stale".to_string(),
                    cwd: "cwd-stale".to_string(),
                    timestamp: "2026-01-01T00:00:00.000Z".to_string(),
                    message_count: 1,
                    last_modified_ms: 1,
                    size_bytes: 1,
                    name: None,
                }],
                Vec::new(),
                true,
            )
            .expect("seed stale derived row");

        let good_path = project_dir.join("good.jsonl");
        write_session_jsonl(
            &good_path,
            &make_header("id-good", "cwd-good"),
            &[make_user_entry(None, "m1", "valid")],
        );
        fs::write(project_dir.join("bad.jsonl"), "not-json\n").expect("write invalid session");

        index.reindex_all().expect("partial metadata rebuild");
        let listed = index.list_sessions(None).expect("list rebuilt sessions");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "id-good");
        assert!(index.should_reindex(Duration::from_secs(3600)));
    }

    #[cfg(unix)]
    #[test]
    fn reindex_all_incomplete_traversal_preserves_unknown_rows() {
        use std::os::unix::fs::symlink;

        let harness = TestHarness::new("reindex_all_incomplete_traversal_preserves_unknown_rows");
        let root = harness.temp_path("sessions");
        let project_dir = root.join("project");
        fs::create_dir_all(&project_dir).expect("create dirs");
        let index = SessionIndex::for_sessions_root(&root);
        let stale_path = project_dir.join("unknown.jsonl");
        index
            .apply_refresh_changes(
                vec![SessionMeta {
                    path: stale_path.display().to_string(),
                    id: "id-unknown".to_string(),
                    cwd: "cwd-unknown".to_string(),
                    timestamp: "2026-01-01T00:00:00.000Z".to_string(),
                    message_count: 1,
                    last_modified_ms: 1,
                    size_bytes: 1,
                    name: None,
                }],
                Vec::new(),
                true,
            )
            .expect("seed unknown row");
        write_session_jsonl(
            &project_dir.join("good.jsonl"),
            &make_header("id-good", "cwd-good"),
            &[make_user_entry(None, "m1", "valid")],
        );
        symlink(
            project_dir.join("missing-target.jsonl"),
            project_dir.join("broken.jsonl"),
        )
        .expect("create broken session symlink");

        index.reindex_all().expect("incomplete traversal rebuild");
        let ids: HashSet<_> = index
            .list_sessions(None)
            .expect("list preserved rows")
            .into_iter()
            .map(|meta| meta.id)
            .collect();
        assert_eq!(
            ids,
            HashSet::from(["id-unknown".to_string(), "id-good".to_string()])
        );
        assert!(index.should_reindex(Duration::from_secs(3600)));
    }

    #[test]
    fn build_meta_from_file_returns_session_error_on_invalid_header() {
        let harness =
            TestHarness::new("build_meta_from_file_returns_session_error_on_invalid_header");
        let path = harness.temp_path("bad_header.jsonl");
        fs::write(&path, "not json\n").expect("write bad header");

        let err = build_meta_from_file(&path).expect_err("expected error");
        harness.log().info("verify", format!("error: {err}"));

        assert!(
            matches!(err, Error::Session(ref msg) if msg.contains("Parse session header")),
            "Expected Error::Session containing Parse session header, got {err:?}",
        );
    }

    #[test]
    fn build_meta_from_file_rejects_semantically_invalid_header() {
        let harness = TestHarness::new("build_meta_from_file_rejects_semantically_invalid_header");
        let path = harness.temp_path("bad_semantic_header.jsonl");
        let header = SessionHeader {
            r#type: "note".to_string(),
            id: "bad-id".to_string(),
            cwd: "/tmp".to_string(),
            timestamp: "2026-01-01T00:00:00.000Z".to_string(),
            ..SessionHeader::default()
        };
        write_session_jsonl(&path, &header, &[]);

        let err = build_meta_from_file(&path).expect_err("expected invalid header error");
        harness.log().info("verify", format!("error: {err}"));

        assert!(
            matches!(err, Error::Session(ref msg) if msg.contains("Invalid session header")),
            "Expected Error::Session containing Invalid session header, got {err:?}",
        );
    }

    #[test]
    fn build_meta_from_file_returns_session_error_on_empty_file() {
        let harness = TestHarness::new("build_meta_from_file_returns_session_error_on_empty_file");
        let path = harness.temp_path("empty.jsonl");
        fs::write(&path, "").expect("write empty");

        let err = build_meta_from_file(&path).expect_err("expected error");
        if let Error::Session(msg) = &err {
            harness.log().info("verify", msg.clone());
        }
        assert!(
            matches!(err, Error::Session(ref msg) if msg.contains("Empty session file")),
            "Expected Error::Session containing Empty session file, got {err:?}",
        );
    }

    #[test]
    fn list_sessions_returns_session_error_when_db_path_is_directory() {
        let harness =
            TestHarness::new("list_sessions_returns_session_error_when_db_path_is_directory");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(&root).expect("create root dir");

        let db_dir = root.join("session-index.sqlite");
        fs::create_dir_all(&db_dir).expect("create db dir to force sqlite open failure");

        let index = SessionIndex::for_sessions_root(&root);
        let err = index.list_sessions(None).expect_err("expected error");
        if let Error::Session(msg) = &err {
            harness.log().info("verify", msg.clone());
        }
        assert!(
            matches!(err, Error::Session(ref msg) if msg.contains("SQLite open")),
            "Expected Error::Session containing SQLite open, got {err:?}",
        );
    }

    #[test]
    fn dir_lock_prevents_concurrent_access() {
        use crate::file_lock::DirLock;
        let harness = TestHarness::new("dir_lock_prevents_concurrent_access");
        let lock_path = harness.temp_path("session-index.lock");

        let guard1 = DirLock::acquire(&lock_path, Duration::from_millis(50)).expect("acquire lock");
        assert!(lock_path.is_dir(), "held lock must be a directory");
        let err = DirLock::acquire(&lock_path, Duration::from_millis(50))
            .expect_err("expected lock timeout while held");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        drop(guard1);
        assert!(
            !lock_path.exists(),
            "lock directory must be removed on release"
        );

        let _guard2 =
            DirLock::acquire(&lock_path, Duration::from_millis(50)).expect("lock after release");
    }

    #[test]
    fn should_reindex_returns_true_when_db_missing() {
        let harness = TestHarness::new("should_reindex_returns_true_when_db_missing");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(&root).expect("create root dir");
        let index = SessionIndex::for_sessions_root(&root);

        assert!(index.should_reindex(Duration::from_secs(60)));
    }

    // ── session_stats ────────────────────────────────────────────────

    #[test]
    fn session_stats_empty_entries() {
        let (count, name) = session_stats::<SessionEntry>(&[]);
        assert_eq!(count, 0);
        assert!(name.is_none());
    }

    #[test]
    fn session_stats_counts_messages_only() {
        let entries = vec![
            make_user_entry(None, "m1", "hello"),
            make_session_info_entry(Some("m1".to_string()), "info1", None),
            make_user_entry(Some("info1".to_string()), "m2", "world"),
        ];
        let (count, name) = session_stats(&entries);
        assert_eq!(count, 2);
        assert!(name.is_none());
    }

    #[test]
    fn session_stats_extracts_last_name() {
        let entries = vec![
            make_session_info_entry(None, "info1", Some("First Name")),
            make_user_entry(Some("info1".to_string()), "m1", "msg"),
            make_session_info_entry(Some("m1".to_string()), "info2", Some("Final Name")),
        ];
        let (count, name) = session_stats(&entries);
        assert_eq!(count, 1);
        assert_eq!(name.as_deref(), Some("Final Name"));
    }

    #[test]
    fn session_stats_name_not_overwritten_by_none() {
        let entries = vec![
            make_session_info_entry(None, "info1", Some("My Session")),
            make_session_info_entry(Some("info1".to_string()), "info2", None),
        ];
        let (_, name) = session_stats(&entries);
        // None doesn't overwrite previous name because of `if info.name.is_some()`
        assert_eq!(name.as_deref(), Some("My Session"));
    }

    // ── file_stats ──────────────────────────────────────────────────

    #[test]
    fn file_stats_returns_size_and_mtime() {
        let harness = TestHarness::new("file_stats_returns_size_and_mtime");
        let path = harness.temp_path("test_file.txt");
        fs::write(&path, "hello world").expect("write");

        let (last_modified_ms, size_bytes) = session_file_stats(&path).expect("file_stats");
        assert_eq!(size_bytes, 11); // "hello world" = 11 bytes
        assert!(last_modified_ms > 0, "Expected positive modification time");
    }

    #[cfg(feature = "sqlite-sessions")]
    #[test]
    fn file_stats_sqlite_includes_wal_and_shm_sizes() {
        let harness = TestHarness::new("file_stats_sqlite_includes_wal_and_shm_sizes");
        let path = harness.temp_path("test_session.sqlite");
        let [wal_path, shm_path, ..] = sqlite_auxiliary_paths(&path);

        fs::write(&path, b"db").expect("write sqlite db");
        fs::write(&wal_path, b"walpayload").expect("write sqlite wal");
        fs::write(&shm_path, b"shm!").expect("write sqlite shm");

        let (_, size_bytes) = session_file_stats(&path).expect("file_stats");
        assert_eq!(size_bytes, 2 + 10 + 4);
    }

    #[cfg(feature = "sqlite-sessions")]
    #[test]
    fn index_session_snapshot_uses_newest_sqlite_sidecar_mtime_and_size() {
        let harness =
            TestHarness::new("index_session_snapshot_uses_newest_sqlite_sidecar_mtime_and_size");
        let root = harness.temp_path("sessions");
        let project_dir = root.join("project");
        fs::create_dir_all(&project_dir).expect("create project dir");

        let path = project_dir.join("test.sqlite");
        let [wal_path, ..] = sqlite_auxiliary_paths(&path);
        fs::write(&path, b"db").expect("write sqlite db");

        let base_millis = fs::metadata(&path)
            .expect("base metadata")
            .modified()
            .expect("base modified")
            .duration_since(UNIX_EPOCH)
            .expect("base since epoch")
            .as_millis();
        std::thread::sleep(Duration::from_millis(1_100));
        fs::write(&wal_path, b"walpayload").expect("write sqlite wal");
        let wal_millis = fs::metadata(&wal_path)
            .expect("wal metadata")
            .modified()
            .expect("wal modified")
            .duration_since(UNIX_EPOCH)
            .expect("wal since epoch")
            .as_millis();

        assert!(
            wal_millis > base_millis,
            "test requires WAL sidecar mtime to be newer than base db mtime"
        );

        let index = SessionIndex::for_sessions_root(&root);
        let header = make_header("sqlite-id", "sqlite-cwd");
        index
            .index_session_snapshot(&path, &header, &[], 3, Some("sqlite session".to_string()))
            .expect("index sqlite snapshot");

        let listed = index
            .list_sessions(Some("sqlite-cwd"))
            .expect("list sqlite session");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].size_bytes, 2 + 10);
        assert_eq!(
            listed[0].last_modified_ms,
            i64::try_from(wal_millis).expect("wal mtime fits in i64")
        );
    }

    #[test]
    fn enqueue_session_index_snapshot_update_persists_row_immediately() {
        let harness =
            TestHarness::new("enqueue_session_index_snapshot_update_persists_row_immediately");
        let root = harness.temp_path("sessions");
        let project_dir = root.join("project");
        fs::create_dir_all(&project_dir).expect("create project dir");

        let path = project_dir.join("session.jsonl");
        fs::write(&path, b"{\"type\":\"header\"}\n").expect("write session file");

        let header = make_header("queued-id", "queued-cwd");
        enqueue_session_index_snapshot_update(
            &root,
            &path,
            &header,
            &[],
            3,
            Some("Queued Session".to_string()),
            None,
        );

        let index = SessionIndex::for_sessions_root(&root);
        let listed = index
            .list_sessions(Some("queued-cwd"))
            .expect("list queued snapshot rows");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "queued-id");
        assert_eq!(listed[0].path, path.display().to_string());
        assert_eq!(listed[0].message_count, 3);
        assert_eq!(listed[0].name.as_deref(), Some("Queued Session"));
    }

    #[test]
    fn file_stats_missing_file_returns_error() {
        let err = session_file_stats(Path::new("/nonexistent/file.txt"));
        assert!(err.is_err());
    }

    #[test]
    fn list_sessions_errors_on_negative_message_count() {
        let harness = TestHarness::new("list_sessions_errors_on_negative_message_count");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(&root).expect("create root dir");
        let index = SessionIndex::for_sessions_root(&root);

        index
            .with_lock(|conn| {
                init_schema(conn)?;
                conn.execute_sync(
                    "INSERT INTO sessions (path,id,cwd,timestamp,message_count,last_modified_ms,size_bytes,name)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                    &[
                        Value::from("/tmp/negative-message-count.jsonl".to_string()),
                        Value::from("id-neg".to_string()),
                        Value::from("cwd-neg".to_string()),
                        Value::from("2026-01-01T00:00:00Z".to_string()),
                        Value::from(-1),
                        Value::from(1),
                        Value::from(1),
                        Value::Null,
                    ],
                )
                .map_err(|err| Error::session(format!("insert negative row: {err}")))?;
                Ok(())
            })
            .expect("seed negative row");

        let err = index
            .list_sessions(None)
            .expect_err("negative count should error");
        assert!(
            matches!(err, Error::Session(ref msg) if msg.contains("message_count must be non-negative")),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn list_sessions_errors_on_negative_size_bytes() {
        let harness = TestHarness::new("list_sessions_errors_on_negative_size_bytes");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(&root).expect("create root dir");
        let index = SessionIndex::for_sessions_root(&root);

        index
            .with_lock(|conn| {
                init_schema(conn)?;
                conn.execute_sync(
                    "INSERT INTO sessions (path,id,cwd,timestamp,message_count,last_modified_ms,size_bytes,name)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                    &[
                        Value::from("/tmp/negative-size-bytes.jsonl".to_string()),
                        Value::from("id-neg".to_string()),
                        Value::from("cwd-neg".to_string()),
                        Value::from("2026-01-01T00:00:00Z".to_string()),
                        Value::from(1),
                        Value::from(1),
                        Value::from(-1),
                        Value::Null,
                    ],
                )
                .map_err(|err| Error::session(format!("insert negative row: {err}")))?;
                Ok(())
            })
            .expect("seed negative row");

        let err = index
            .list_sessions(None)
            .expect_err("negative size should error");
        assert!(
            matches!(err, Error::Session(ref msg) if msg.contains("size_bytes must be non-negative")),
            "unexpected error: {err:?}"
        );
    }

    // ── is_session_file_path ────────────────────────────────────────

    #[test]
    fn is_session_file_path_jsonl() {
        assert!(is_session_file_path(Path::new("session.jsonl")));
        assert!(is_session_file_path(Path::new("/foo/bar/test.jsonl")));
    }

    #[test]
    fn is_session_file_path_non_session() {
        assert!(!is_session_file_path(Path::new("session.txt")));
        assert!(!is_session_file_path(Path::new("session.json")));
        assert!(!is_session_file_path(Path::new("session")));
    }

    // ── walk_sessions ───────────────────────────────────────────────

    #[test]
    fn walk_sessions_finds_jsonl_files_recursively() {
        let harness = TestHarness::new("walk_sessions_finds_jsonl_files_recursively");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(root.join("project")).expect("create dirs");

        fs::write(root.join("a.jsonl"), "").expect("write");
        fs::write(root.join("project/b.jsonl"), "").expect("write");
        fs::write(root.join("not_session.txt"), "").expect("write");

        let paths = walk_sessions(&root);
        let ok_paths: Vec<_> = paths
            .into_iter()
            .filter_map(std::result::Result::ok)
            .collect();
        assert_eq!(ok_paths.len(), 2);
        assert!(ok_paths.iter().any(|p| p.ends_with("a.jsonl")));
        assert!(ok_paths.iter().any(|p| p.ends_with("b.jsonl")));
    }

    #[test]
    fn walk_sessions_skips_v2_sidecar_jsonl_files() {
        let harness = TestHarness::new("walk_sessions_skips_v2_sidecar_jsonl_files");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(root.join("project/session.v2/index")).expect("create sidecar index");
        fs::create_dir_all(root.join("project/session.v2.staging.abc/migrations"))
            .expect("create staging sidecar ledger");

        fs::write(root.join("project/session.jsonl"), "").expect("write session");
        fs::write(root.join("project/session.v2/index/offsets.jsonl"), "")
            .expect("write sidecar index");
        fs::write(
            root.join("project/session.v2.staging.abc/migrations/ledger.jsonl"),
            "",
        )
        .expect("write staging sidecar ledger");

        let paths = walk_sessions(&root);
        let ok_paths: Vec<_> = paths
            .into_iter()
            .filter_map(std::result::Result::ok)
            .collect();
        assert_eq!(ok_paths, vec![root.join("project/session.jsonl")]);
    }

    #[test]
    fn walk_sessions_empty_dir() {
        let harness = TestHarness::new("walk_sessions_empty_dir");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(&root).expect("create dirs");

        let paths = walk_sessions(&root);
        assert!(paths.is_empty());
    }

    /// Walking a directory that is not there yields exactly one error entry.
    ///
    /// This used to point at the literal path `/nonexistent/path`, which is a
    /// bet that no other process on the machine ever creates it. That bet lost:
    /// the full test lane failed here on rch worker vmi1227854, where
    /// `/nonexistent/path` is a real, empty directory dated 2026-09-04 —
    /// something on that host took a `/nonexistent` HOME or similar literally
    /// and made it. `walk_sessions` then found a perfectly good empty directory,
    /// returned no entries, and the test failed for a reason that had nothing to
    /// do with this code.
    ///
    /// Deriving the path from a temp directory we own removes the bet: the
    /// parent exists because the harness made it, and the child does not
    /// because nothing creates it.
    #[test]
    fn walk_sessions_nonexistent_dir() {
        let harness = TestHarness::new("walk_sessions_nonexistent_dir");
        let missing = harness.temp_path("sessions").join("definitely-not-created");
        assert!(
            !missing.exists(),
            "the fixture must name a path that does not exist: {}",
            missing.display()
        );

        let paths = walk_sessions(&missing);
        assert_eq!(paths.len(), 1);
        assert!(paths[0].is_err());
    }

    // ── current_epoch_ms ────────────────────────────────────────────

    #[test]
    fn current_epoch_ms_is_valid_number() {
        let ms = current_epoch_ms();
        let parsed: i64 = ms.parse().expect("should be valid i64");
        assert!(parsed > 0, "Epoch ms should be positive");
        // Should be after 2020-01-01
        assert!(parsed > 1_577_836_800_000, "Epoch ms should be after 2020");
    }

    #[test]
    fn epoch_ms_is_stale_at_fails_closed_on_exact_boundary() {
        assert!(
            epoch_ms_is_stale_at(1_000, 1_000, Duration::ZERO),
            "zero max_age should always request a reindex, even within the same millisecond"
        );
        assert!(
            epoch_ms_is_stale_at(1_000, 999, Duration::from_millis(1)),
            "age exactly equal to max_age is stale"
        );
        assert!(
            !epoch_ms_is_stale_at(1_000, 1_000, Duration::from_millis(1)),
            "fresh entries younger than max_age should be reused"
        );
    }

    // ── delete_session_path ─────────────────────────────────────────

    #[test]
    fn delete_session_path_removes_row() {
        let harness = TestHarness::new("delete_session_path_removes_row");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(&root).expect("create root dir");
        let index = SessionIndex::for_sessions_root(&root);

        let session_path = harness.temp_path("sessions/project/del.jsonl");
        fs::create_dir_all(session_path.parent().expect("parent")).expect("create dirs");
        fs::write(&session_path, "data").expect("write");

        let mut session = Session::in_memory();
        session.header = make_header("id-del", "cwd-del");
        session.path = Some(session_path.clone());
        session.entries.push(make_user_entry(None, "m1", "hi"));
        index.index_session(&session).expect("index session");

        let before = index.list_sessions(None).expect("list before");
        assert_eq!(before.len(), 1);

        index
            .delete_session_path(&session_path)
            .expect("delete session path");

        let after = index.list_sessions(None).expect("list after");
        assert!(after.is_empty());
    }

    #[test]
    fn delete_session_path_noop_when_not_exists() {
        let harness = TestHarness::new("delete_session_path_noop_when_not_exists");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(&root).expect("create root dir");
        let index = SessionIndex::for_sessions_root(&root);

        // Delete a path that was never indexed — should succeed without error
        index
            .delete_session_path(Path::new("/nonexistent/session.jsonl"))
            .expect("delete nonexistent should succeed");
    }

    // ── should_reindex ──────────────────────────────────────────────

    #[test]
    fn should_reindex_returns_false_when_db_is_fresh() {
        let harness = TestHarness::new("should_reindex_returns_false_when_db_is_fresh");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(&root).expect("create root dir");
        let index = SessionIndex::for_sessions_root(&root);

        let session_path = harness.temp_path("sessions/project/fresh.jsonl");
        fs::create_dir_all(session_path.parent().expect("parent")).expect("create dirs");
        write_session_jsonl(
            &session_path,
            &make_header("id-fresh", "cwd-fresh"),
            &[make_user_entry(None, "m1", "hi")],
        );
        index.refresh_incremental().expect("complete refresh");

        // DB just created — should not need reindex for large max_age
        assert!(!index.should_reindex(Duration::from_secs(3600)));
    }

    #[test]
    fn should_reindex_fails_stale_when_generation_proof_is_corrupt() {
        let harness =
            TestHarness::new("should_reindex_fails_stale_when_generation_proof_is_corrupt");
        let root = harness.temp_path("sessions");
        let session_path = root.join("project/fresh.jsonl");
        fs::create_dir_all(session_path.parent().expect("parent")).expect("create dirs");
        write_session_jsonl(
            &session_path,
            &make_header("id-fresh", "cwd-fresh"),
            &[make_user_entry(None, "m1", "hi")],
        );
        let index = SessionIndex::for_sessions_root(&root);
        index.refresh_incremental().expect("complete refresh");
        index
            .with_lock(|conn| {
                conn.execute_sync(
                    "UPDATE meta SET value='not-a-generation' WHERE key='last_scan_generation'",
                    &[],
                )
                .map_err(|err| Error::session(format!("Corrupt generation failed: {err}")))
            })
            .expect("corrupt generation proof");

        assert!(
            index.should_reindex(Duration::from_secs(3600)),
            "an unreadable completeness witness must fail stale"
        );
    }

    #[cfg(unix)]
    #[test]
    fn should_reindex_prefers_meta_timestamp_over_stale_db_mtime() {
        let harness = TestHarness::new("should_reindex_prefers_meta_timestamp_over_stale_db_mtime");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(&root).expect("create root dir");
        let index = SessionIndex::for_sessions_root(&root);

        let session_path = harness.temp_path("sessions/project/fresh-meta.jsonl");
        fs::create_dir_all(session_path.parent().expect("parent")).expect("create dirs");
        write_session_jsonl(
            &session_path,
            &make_header("id-fresh-meta", "cwd-fresh-meta"),
            &[make_user_entry(None, "m1", "hi")],
        );
        index.refresh_incremental().expect("complete refresh");

        let status = Command::new("touch")
            .args([
                "-t",
                "200001010000",
                index.db_path.to_str().expect("utf-8 db path"),
            ])
            .status()
            .expect("run touch");
        assert!(status.success(), "touch should succeed");

        assert!(
            !index.should_reindex(Duration::from_secs(3600)),
            "fresh meta.last_sync_epoch_ms should outrank stale db mtime"
        );
    }

    // ── reindex_if_stale ────────────────────────────────────────────

    #[test]
    fn reindex_if_stale_returns_false_when_fresh() {
        let harness = TestHarness::new("reindex_if_stale_returns_false_when_fresh");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(&root).expect("create root dir");
        let index = SessionIndex::for_sessions_root(&root);

        // Create a session file on disk
        let session_path = harness.temp_path("sessions/project/stale_test.jsonl");
        fs::create_dir_all(session_path.parent().expect("parent")).expect("create dirs");
        let header = make_header("id-stale", "cwd-stale");
        let entries = vec![make_user_entry(None, "m1", "msg")];
        write_session_jsonl(&session_path, &header, &entries);

        // First reindex (no db exists yet)
        let result = index
            .reindex_if_stale(Duration::from_secs(3600))
            .expect("reindex");
        assert!(result, "First reindex should return true (no db)");

        // Second call with large max_age should return false (fresh)
        let result = index
            .reindex_if_stale(Duration::from_secs(3600))
            .expect("reindex");
        assert!(!result, "Second reindex should return false (fresh)");
    }

    #[test]
    fn reindex_if_stale_returns_true_when_stale() {
        let harness = TestHarness::new("reindex_if_stale_returns_true_when_stale");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(&root).expect("create root dir");
        let index = SessionIndex::for_sessions_root(&root);

        // Create a session on disk
        let session_path = harness.temp_path("sessions/project/stale.jsonl");
        fs::create_dir_all(session_path.parent().expect("parent")).expect("create dirs");
        let header = make_header("id-stale2", "cwd-stale2");
        let entries = vec![make_user_entry(None, "m1", "msg")];
        write_session_jsonl(&session_path, &header, &entries);

        // Reindex with zero max_age — always stale
        let result = index.reindex_if_stale(Duration::ZERO).expect("reindex");
        assert!(result, "Should reindex with zero max_age");
    }

    #[test]
    fn refresh_incremental_reuses_unchanged_and_refreshes_changed_files() {
        let harness =
            TestHarness::new("refresh_incremental_reuses_unchanged_and_refreshes_changed_files");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(root.join("project")).expect("create dirs");
        let index = SessionIndex::for_sessions_root(&root);

        let session_path = root.join("project").join("large.jsonl");
        let header = make_header("id-large", "cwd-large");
        let first_entries = vec![make_user_entry(None, "m1", "one")];
        write_session_jsonl(&session_path, &header, &first_entries);

        let first = index.refresh_incremental().expect("first refresh");
        assert_eq!(first.scanned_files, 1);
        assert_eq!(first.refreshed_files, 1);
        assert_eq!(first.reused_files, 0);

        let indexed_mtime =
            index.list_sessions(None).expect("list indexed session")[0].last_modified_ms;
        index
            .with_lock(move |conn| {
                conn.execute_sync(
                    "INSERT INTO meta (key,value) VALUES ('last_sync_epoch_ms', ?1)
                     ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                    &[Value::from(indexed_mtime.saturating_add(1))],
                )
                .map_err(|err| Error::session(format!("Set scan epoch failed: {err}")))
            })
            .expect("place complete scan after fixture mtime");

        let unchanged = index.refresh_incremental().expect("unchanged refresh");
        assert_eq!(unchanged.scanned_files, 1);
        assert_eq!(unchanged.reused_files, 1);
        assert_eq!(unchanged.refreshed_files, 0);

        let changed_entries = vec![
            make_user_entry(None, "m1", "one"),
            make_session_info_entry(Some("m1".to_string()), "info1", Some("renamed")),
        ];
        write_session_jsonl(&session_path, &header, &changed_entries);

        let changed = index.refresh_incremental().expect("changed refresh");
        assert_eq!(changed.scanned_files, 1);
        assert_eq!(changed.reused_files, 0);
        assert_eq!(changed.refreshed_files, 1);

        let listed = index
            .list_sessions(Some("cwd-large"))
            .expect("list refreshed session");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name.as_deref(), Some("renamed"));
    }

    #[test]
    fn refresh_incremental_invalid_changed_header_evicts_stale_row_and_stays_stale() {
        let harness = TestHarness::new(
            "refresh_incremental_invalid_changed_header_evicts_stale_row_and_stays_stale",
        );
        let root = harness.temp_path("sessions");
        fs::create_dir_all(root.join("project")).expect("create dirs");
        let index = SessionIndex::for_sessions_root(&root);

        let session_path = root.join("project").join("changed.jsonl");
        let header = make_header("id-before-corruption", "cwd-before-corruption");
        write_session_jsonl(
            &session_path,
            &header,
            &[make_user_entry(None, "m1", "valid")],
        );
        let seeded = index.refresh_incremental().expect("seed index");
        assert_eq!(seeded.failed_files, 0);
        assert_eq!(index.list_sessions(None).expect("list seeded").len(), 1);

        fs::write(&session_path, "not a valid session header\n")
            .expect("replace session with invalid header");
        let refreshed = index
            .refresh_incremental()
            .expect("partial refresh should preserve usable index state");

        assert_eq!(refreshed.failed_files, 1);
        assert_eq!(refreshed.pruned_rows, 1);
        assert!(
            index
                .list_sessions(None)
                .expect("list after failure")
                .is_empty(),
            "derived metadata from the old header must not survive corruption"
        );
        assert!(
            index.should_reindex(Duration::from_secs(3600)),
            "a partial refresh must invalidate the global freshness epoch"
        );

        let later_path = root.join("project").join("later.jsonl");
        let later_header = make_header("id-later", "cwd-later");
        write_session_jsonl(
            &later_path,
            &later_header,
            &[make_user_entry(None, "m2", "later")],
        );
        index
            .index_session_snapshot(&later_path, &later_header, &[], 1, None)
            .expect("upsert one later session");
        assert!(
            index.should_reindex(Duration::from_secs(3600)),
            "a row-local upsert must not conceal an unresolved partial scan"
        );
        index
            .delete_session_path(&later_path)
            .expect("delete later indexed row");
        assert!(
            index.should_reindex(Duration::from_secs(3600)),
            "a row-local delete must not conceal an unresolved partial scan"
        );
    }

    #[test]
    fn direct_snapshot_repair_invalidates_complete_scan_freshness() {
        let harness =
            TestHarness::new("direct_snapshot_repair_invalidates_complete_scan_freshness");
        let root = harness.temp_path("sessions");
        let project_dir = root.join("project");
        fs::create_dir_all(&project_dir).expect("create dirs");
        let index = SessionIndex::for_sessions_root(&root);

        let path = project_dir.join("session.jsonl");
        let header = make_header("id-direct-repair", "cwd-direct-repair");
        write_session_jsonl(&path, &header, &[make_user_entry(None, "m1", "initial")]);
        index.refresh_incremental().expect("complete initial scan");
        assert!(!index.should_reindex(Duration::from_secs(3600)));

        index
            .index_session_snapshot(&path, &header, &[], 1, None)
            .expect("repair one persisted snapshot");
        assert!(
            index.should_reindex(Duration::from_secs(3600)),
            "an after-the-write row repair must not claim a write-ahead generation"
        );
    }

    #[test]
    fn later_success_cannot_acknowledge_past_a_failed_generation() {
        let harness = TestHarness::new("later_success_cannot_acknowledge_past_a_failed_generation");
        let root = harness.temp_path("sessions");
        let project_dir = root.join("project");
        fs::create_dir_all(&project_dir).expect("create dirs");
        let index = SessionIndex::for_sessions_root(&root);
        write_session_jsonl(
            &project_dir.join("base.jsonl"),
            &make_header("id-base", "cwd-base"),
            &[make_user_entry(None, "m1", "base")],
        );
        index.refresh_incremental().expect("complete base scan");
        assert!(!index.should_reindex(Duration::from_secs(3600)));

        let _failed_generation =
            begin_session_index_namespace_change(&root).expect("issue failed generation");
        let later_generation =
            begin_session_index_namespace_change(&root).expect("issue later generation");
        let later_path = project_dir.join("later.jsonl");
        let later_header = make_header("id-later", "cwd-later");
        write_session_jsonl(
            &later_path,
            &later_header,
            &[make_user_entry(None, "m2", "later")],
        );
        index
            .index_session_snapshot_at_generation(
                &later_path,
                &later_header,
                &[],
                1,
                None,
                later_generation,
            )
            .expect("apply later generation");

        assert!(
            index.should_reindex(Duration::from_secs(3600)),
            "a later success must not conceal an earlier failed mutation ticket"
        );
    }

    #[test]
    fn refresh_incremental_reparses_equal_stats_at_complete_scan_millisecond() {
        let harness = TestHarness::new(
            "refresh_incremental_reparses_equal_stats_at_complete_scan_millisecond",
        );
        let root = harness.temp_path("sessions");
        let project_dir = root.join("project");
        fs::create_dir_all(&project_dir).expect("create dirs");
        let index = SessionIndex::for_sessions_root(&root);
        let path = project_dir.join("same-tick.jsonl");
        write_session_jsonl(
            &path,
            &make_header("id-before", "cwd-before"),
            &[make_user_entry(None, "m1", "valid")],
        );
        index.refresh_incremental().expect("seed index");
        let seeded = index
            .list_sessions(None)
            .expect("list seeded index")
            .into_iter()
            .next()
            .expect("seeded row");

        index
            .with_lock(|conn| {
                conn.execute_sync(
                    "INSERT INTO meta (key,value) VALUES ('last_sync_epoch_ms', ?1)
                     ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                    &[Value::from(seeded.last_modified_ms)],
                )
                .map_err(|err| Error::session(format!("Set scan epoch failed: {err}")))
            })
            .expect("align scan epoch with file millisecond");

        let invalid_len = usize::try_from(seeded.size_bytes).expect("fixture size fits usize");
        fs::write(&path, "x".repeat(invalid_len)).expect("same-size invalid rewrite");
        let old_mtime = seeded.last_modified_ms;
        let old_size = seeded.size_bytes;
        let summary = index
            .refresh_incremental_with_file_stats(move |_| Ok((old_mtime, old_size)))
            .expect("same-stat refresh");

        assert_eq!(summary.reused_files, 0);
        assert_eq!(summary.failed_files, 1);
        assert_eq!(summary.pruned_rows, 1);
        assert!(
            index
                .list_sessions(None)
                .expect("list after rewrite")
                .is_empty()
        );
        assert!(index.should_reindex(Duration::from_secs(3600)));
    }

    #[test]
    fn refresh_incremental_holds_index_lock_across_scan_and_apply() {
        let harness =
            TestHarness::new("refresh_incremental_holds_index_lock_across_scan_and_apply");
        let root = harness.temp_path("sessions");
        let project_dir = root.join("project");
        fs::create_dir_all(&project_dir).expect("create dirs");
        let index = SessionIndex::for_sessions_root(&root);
        write_session_jsonl(
            &project_dir.join("one.jsonl"),
            &make_header("id-one", "cwd-one"),
            &[make_user_entry(None, "m1", "one")],
        );
        let scan_lock_path = index.lock_path.clone();
        let apply_lock_path = index.lock_path.clone();

        index
            .refresh_incremental_with_file_stats_and_after_scan(
                move |path| {
                    assert!(
                        scan_lock_path.is_dir(),
                        "the index lock directory must exist during traversal"
                    );
                    session_file_stats(path)
                },
                move || {
                    assert!(
                        apply_lock_path.is_dir(),
                        "the index lock directory must exist between scan and apply"
                    );
                },
            )
            .expect("locked incremental refresh");
    }

    #[test]
    fn refresh_incremental_stat_failure_evicts_stale_row_and_stays_stale() {
        let harness =
            TestHarness::new("refresh_incremental_stat_failure_evicts_stale_row_and_stays_stale");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(root.join("project")).expect("create dirs");
        let index = SessionIndex::for_sessions_root(&root);

        let session_path = root.join("project").join("unreadable.jsonl");
        let header = make_header("id-before-stat-failure", "cwd-before-stat-failure");
        write_session_jsonl(
            &session_path,
            &header,
            &[make_user_entry(None, "m1", "valid")],
        );
        let seeded = index.refresh_incremental().expect("seed index");
        assert_eq!(seeded.failed_files, 0);
        assert_eq!(index.list_sessions(None).expect("list seeded").len(), 1);

        let rejected_path = session_path;
        let refreshed = index
            .refresh_incremental_with_file_stats(|path| {
                if path == rejected_path {
                    Err(Error::session("injected session stat failure"))
                } else {
                    session_file_stats(path)
                }
            })
            .expect("partial refresh should preserve usable index state");

        assert_eq!(refreshed.failed_files, 1);
        assert_eq!(refreshed.pruned_rows, 1);
        assert!(
            index
                .list_sessions(None)
                .expect("list after failure")
                .is_empty(),
            "metadata that can no longer be tied to the current file must not remain selectable"
        );
        assert!(
            index.should_reindex(Duration::from_secs(3600)),
            "a stat failure must invalidate the global freshness epoch"
        );
    }

    #[cfg(unix)]
    #[test]
    fn refresh_incremental_surfaces_traversal_errors_and_stays_stale() {
        use std::os::unix::fs::symlink;

        let harness =
            TestHarness::new("refresh_incremental_surfaces_traversal_errors_and_stays_stale");
        let root = harness.temp_path("sessions");
        let project_dir = root.join("project");
        fs::create_dir_all(&project_dir).expect("create dirs");
        let index = SessionIndex::for_sessions_root(&root);

        let session_path = project_dir.join("valid.jsonl");
        let header = make_header("id-valid", "cwd-valid");
        write_session_jsonl(
            &session_path,
            &header,
            &[make_user_entry(None, "m1", "valid")],
        );
        symlink(
            project_dir.join("missing-target.jsonl"),
            project_dir.join("broken.jsonl"),
        )
        .expect("create broken session symlink");

        let summary = index
            .refresh_incremental()
            .expect("refresh with traversal error");
        assert_eq!(summary.scanned_files, 1);
        assert_eq!(summary.refreshed_files, 1);
        assert_eq!(summary.failed_files, 1);
        assert!(
            index.should_reindex(Duration::from_secs(3600)),
            "a traversal error must keep the index stale for retry"
        );
    }

    #[test]
    fn refresh_incremental_prunes_rows_for_missing_paths_without_full_rebuild() {
        let harness = TestHarness::new(
            "refresh_incremental_prunes_rows_for_missing_paths_without_full_rebuild",
        );
        let root = harness.temp_path("sessions");
        fs::create_dir_all(root.join("project")).expect("create dirs");
        let index = SessionIndex::for_sessions_root(&root);

        let existing_path = root.join("project").join("existing.jsonl");
        let existing_header = make_header("id-existing", "cwd-existing");
        write_session_jsonl(
            &existing_path,
            &existing_header,
            &[make_user_entry(None, "m1", "existing")],
        );
        index.refresh_incremental().expect("seed existing row");

        let missing_path = root.join("project").join("missing.jsonl");
        index
            .apply_refresh_changes(
                vec![SessionMeta {
                    path: missing_path.display().to_string(),
                    id: "id-missing".to_string(),
                    cwd: "cwd-missing".to_string(),
                    timestamp: "2026-05-08T00:00:00Z".to_string(),
                    message_count: 1,
                    last_modified_ms: 1,
                    size_bytes: 1,
                    name: None,
                }],
                Vec::new(),
                true,
            )
            .expect("seed missing row");

        let before = index.list_sessions(None).expect("list before prune");
        assert_eq!(before.len(), 2);

        let summary = index.refresh_incremental().expect("incremental refresh");
        assert_eq!(summary.scanned_files, 1);
        assert_eq!(summary.reused_files, 1);
        assert_eq!(summary.pruned_rows, 1);

        let after = index.list_sessions(None).expect("list after prune");
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].path, existing_path.display().to_string());
    }

    const SESSION_INDEX_SCALE_SESSION_COUNT: usize = 256;
    const SESSION_INDEX_SCALE_EVIDENCE_SCHEMA: &str = "pi.session_index.cold_start_scalability.v1";

    struct SessionIndexScaleEvidence {
        seed_summary: SessionIndexRefreshSummary,
        seed_elapsed_us: u128,
        listed_sessions: usize,
        list_elapsed_us: u128,
        refresh_summary: SessionIndexRefreshSummary,
        refresh_elapsed_us: u128,
    }

    fn write_swarm_scale_sessions(project_dir: &Path, cwd: &str) -> Vec<PathBuf> {
        (0..SESSION_INDEX_SCALE_SESSION_COUNT)
            .map(|i| {
                let path = project_dir.join(format!("session-{i:04}.jsonl"));
                let header = make_header(&format!("id-{i:04}"), cwd);
                let entries = vec![make_user_entry(None, "m1", &format!("message {i}"))];
                write_session_jsonl(&path, &header, &entries);
                path
            })
            .collect()
    }

    fn seed_missing_session_index_row(index: &SessionIndex, path: &Path, cwd: &str) {
        index
            .apply_refresh_changes(
                vec![SessionMeta {
                    path: path.display().to_string(),
                    id: "id-missing".to_string(),
                    cwd: cwd.to_string(),
                    timestamp: "2026-05-15T00:00:00Z".to_string(),
                    message_count: 1,
                    last_modified_ms: 1,
                    size_bytes: 1,
                    name: None,
                }],
                Vec::new(),
                true,
            )
            .expect("seed missing row without creating file");
    }

    fn refresh_summary_evidence_row(
        scenario: &str,
        summary: SessionIndexRefreshSummary,
        elapsed_us: u128,
    ) -> serde_json::Value {
        serde_json::json!({
            "schema": SESSION_INDEX_SCALE_EVIDENCE_SCHEMA,
            "scenario": scenario,
            "session_count": SESSION_INDEX_SCALE_SESSION_COUNT,
            "scanned_files": summary.scanned_files,
            "reused_files": summary.reused_files,
            "refreshed_files": summary.refreshed_files,
            "pruned_rows": summary.pruned_rows,
            "failed_files": summary.failed_files,
            "elapsed_us": elapsed_us,
            "verdict": "pass",
        })
    }

    fn write_session_index_cold_start_evidence(
        harness: &TestHarness,
        evidence: &SessionIndexScaleEvidence,
    ) {
        let evidence_path = harness.temp_path("session_index_cold_start_scalability.jsonl");
        let evidence_rows = [
            refresh_summary_evidence_row(
                "seed_index",
                evidence.seed_summary,
                evidence.seed_elapsed_us,
            ),
            serde_json::json!({
                "schema": SESSION_INDEX_SCALE_EVIDENCE_SCHEMA,
                "scenario": "fresh_index_common_path",
                "session_count": SESSION_INDEX_SCALE_SESSION_COUNT,
                "listed_sessions": evidence.listed_sessions,
                "triggered_reindex": false,
                "scanned_files": 0,
                "elapsed_us": evidence.list_elapsed_us,
                "verdict": "pass",
            }),
            refresh_summary_evidence_row(
                "bounded_stale_refresh",
                evidence.refresh_summary,
                evidence.refresh_elapsed_us,
            ),
        ];
        let mut jsonl = String::new();
        for row in &evidence_rows {
            jsonl.push_str(&serde_json::to_string(row).expect("serialize evidence row"));
            jsonl.push('\n');
        }
        fs::write(&evidence_path, jsonl).expect("write evidence");
        harness.record_artifact("session_index_cold_start_scalability.jsonl", &evidence_path);

        let written = fs::read_to_string(&evidence_path).expect("read evidence");
        let parsed: std::result::Result<Vec<serde_json::Value>, serde_json::Error> =
            written.lines().map(serde_json::from_str).collect();
        let parsed = parsed.expect("parse evidence rows");
        assert_eq!(parsed.len(), evidence_rows.len());
        assert!(parsed.iter().all(|row| matches!(
            row.get("schema").and_then(serde_json::Value::as_str),
            Some(SESSION_INDEX_SCALE_EVIDENCE_SCHEMA)
        )));
        assert!(parsed.iter().all(|row| matches!(
            row.get("verdict").and_then(serde_json::Value::as_str),
            Some("pass")
        )));
    }

    #[test]
    fn cold_start_scalability_evidence_preserves_fast_index_and_bounded_refresh() {
        let harness = TestHarness::new(
            "cold_start_scalability_evidence_preserves_fast_index_and_bounded_refresh",
        );
        let root = harness.temp_path("sessions");
        let project_dir = root.join("swarm-project");
        fs::create_dir_all(&project_dir).expect("create session project dir");
        let index = SessionIndex::for_sessions_root(&root);
        let cwd = "cwd-swarm-scale";

        let session_paths = write_swarm_scale_sessions(&project_dir, cwd);

        let seed_start = Instant::now();
        let seed_summary = index.refresh_incremental().expect("seed index");
        let seed_elapsed_us = seed_start.elapsed().as_micros();
        assert_eq!(
            seed_summary.scanned_files,
            SESSION_INDEX_SCALE_SESSION_COUNT
        );
        assert_eq!(
            seed_summary.refreshed_files,
            SESSION_INDEX_SCALE_SESSION_COUNT
        );
        assert_eq!(seed_summary.reused_files, 0);
        assert_eq!(seed_summary.pruned_rows, 0);
        assert_eq!(seed_summary.failed_files, 0);

        let list_start = Instant::now();
        let listed = index
            .list_sessions(Some(cwd))
            .expect("list from fresh index");
        let list_elapsed_us = list_start.elapsed().as_micros();
        assert_eq!(listed.len(), SESSION_INDEX_SCALE_SESSION_COUNT);
        assert!(
            !index
                .reindex_if_stale(Duration::from_secs(3600))
                .expect("fresh index should not reindex"),
            "fresh index should skip disk refresh on common cold-start list path",
        );

        let changed_path = session_paths[SESSION_INDEX_SCALE_SESSION_COUNT / 2].clone();
        let changed_header = make_header("id-changed", cwd);
        let changed_entries = vec![
            make_user_entry(None, "m1", "changed"),
            make_session_info_entry(Some("m1".to_string()), "info1", Some("renamed")),
        ];
        write_session_jsonl(&changed_path, &changed_header, &changed_entries);

        let missing_path = project_dir.join("session-missing-row.jsonl");
        seed_missing_session_index_row(&index, &missing_path, cwd);

        let refresh_start = Instant::now();
        let refresh_summary = index.refresh_incremental().expect("bounded stale refresh");
        let refresh_elapsed_us = refresh_start.elapsed().as_micros();
        assert_eq!(
            refresh_summary.scanned_files,
            SESSION_INDEX_SCALE_SESSION_COUNT
        );
        assert_eq!(
            refresh_summary.reused_files,
            SESSION_INDEX_SCALE_SESSION_COUNT - 1
        );
        assert_eq!(refresh_summary.refreshed_files, 1);
        assert_eq!(refresh_summary.pruned_rows, 1);
        assert_eq!(refresh_summary.failed_files, 0);

        let after_refresh = index
            .list_sessions(Some(cwd))
            .expect("list after bounded refresh");
        assert_eq!(after_refresh.len(), SESSION_INDEX_SCALE_SESSION_COUNT);
        assert!(
            after_refresh
                .iter()
                .any(|meta| matches!(meta.name.as_deref(), Some("renamed"))),
            "changed session should refresh its derived name",
        );
        assert!(
            after_refresh
                .iter()
                .all(|meta| !meta.path.ends_with("session-missing-row.jsonl")),
            "missing-path row should be pruned without a full rebuild",
        );

        write_session_index_cold_start_evidence(
            &harness,
            &SessionIndexScaleEvidence {
                seed_summary,
                seed_elapsed_us,
                listed_sessions: listed.len(),
                list_elapsed_us,
                refresh_summary,
                refresh_elapsed_us,
            },
        );
    }

    // ── build_meta ──────────────────────────────────────────────────

    #[test]
    fn build_meta_from_file_returns_correct_fields() {
        let harness = TestHarness::new("build_meta_from_file_returns_correct_fields");
        let path = harness.temp_path("test_session.jsonl");
        let header = make_header("id-bm", "cwd-bm");
        let entries = vec![
            make_user_entry(None, "m1", "hello"),
            make_user_entry(Some("m1".to_string()), "m2", "world"),
            make_session_info_entry(Some("m2".to_string()), "info1", Some("Named Session")),
        ];
        write_session_jsonl(&path, &header, &entries);

        let meta = build_meta_from_file(&path).expect("build_meta_from_file");
        assert_eq!(meta.id, "id-bm");
        assert_eq!(meta.cwd, "cwd-bm");
        assert_eq!(meta.message_count, 2);
        assert_eq!(meta.name.as_deref(), Some("Named Session"));
        assert!(meta.size_bytes > 0);
        assert!(meta.last_modified_ms > 0);
        assert!(meta.path.contains("test_session.jsonl"));
    }

    // ── for_sessions_root path construction ─────────────────────────

    #[test]
    fn for_sessions_root_constructs_correct_paths() {
        let root = Path::new("/home/user/.pi/sessions");
        let index = SessionIndex::for_sessions_root(root);
        assert_eq!(
            index.db_path,
            PathBuf::from("/home/user/.pi/sessions/session-index.sqlite")
        );
        assert_eq!(
            index.lock_path,
            PathBuf::from("/home/user/.pi/sessions/session-index.lock")
        );
    }

    // ── sessions_root accessor ──────────────────────────────────────

    #[test]
    fn sessions_root_returns_parent_of_db_path() {
        let root = Path::new("/home/user/.pi/sessions");
        let index = SessionIndex::for_sessions_root(root);
        assert_eq!(index.sessions_root(), root);
    }

    // ── reindex_all clears old rows ─────────────────────────────────

    #[test]
    fn reindex_all_replaces_stale_rows() {
        let harness = TestHarness::new("reindex_all_replaces_stale_rows");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(root.join("project")).expect("create dirs");

        // Index two sessions manually
        let index = SessionIndex::for_sessions_root(&root);

        let path_a = harness.temp_path("sessions/project/a.jsonl");
        let header_a = make_header("id-a", "cwd-a");
        write_session_jsonl(&path_a, &header_a, &[make_user_entry(None, "m1", "a")]);

        let path_b = harness.temp_path("sessions/project/b.jsonl");
        let header_b = make_header("id-b", "cwd-b");
        write_session_jsonl(&path_b, &header_b, &[make_user_entry(None, "m1", "b")]);

        // Index both
        index.reindex_all().expect("reindex_all");
        let all = index.list_sessions(None).expect("list all");
        assert_eq!(all.len(), 2);

        // Now delete one file on disk and reindex
        fs::remove_file(&path_a).expect("remove file");
        index.reindex_all().expect("reindex_all after delete");
        let all = index.list_sessions(None).expect("list after reindex");
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, "id-b");
    }

    // ── Session with multiple info entries ───────────────────────────

    #[test]
    fn index_session_with_session_name() {
        let harness = TestHarness::new("index_session_with_session_name");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(&root).expect("create root dir");
        let index = SessionIndex::for_sessions_root(&root);

        let session_path = harness.temp_path("sessions/project/named.jsonl");
        fs::create_dir_all(session_path.parent().expect("parent")).expect("create dirs");
        fs::write(&session_path, "data").expect("write");

        let mut session = Session::in_memory();
        session.header = make_header("id-named", "cwd-named");
        session.path = Some(session_path);
        session.entries.push(make_user_entry(None, "m1", "hi"));
        session.entries.push(make_session_info_entry(
            Some("m1".to_string()),
            "info1",
            Some("My Project"),
        ));

        index.index_session(&session).expect("index session");

        let sessions = index.list_sessions(None).expect("list");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].name.as_deref(), Some("My Project"));
    }

    #[test]
    fn index_session_update_clears_stale_session_name() {
        let harness = TestHarness::new("index_session_update_clears_stale_session_name");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(&root).expect("create root dir");
        let index = SessionIndex::for_sessions_root(&root);

        let session_path = harness.temp_path("sessions/project/clear-name.jsonl");
        fs::create_dir_all(session_path.parent().expect("parent")).expect("create dirs");
        fs::write(&session_path, "first").expect("write");

        let mut named = Session::in_memory();
        named.header = make_header("id-clear-name", "cwd-clear-name");
        named.path = Some(session_path.clone());
        named.entries.push(make_user_entry(None, "m1", "hi"));
        named.entries.push(make_session_info_entry(
            Some("m1".to_string()),
            "info1",
            Some("My Project"),
        ));

        index.index_session(&named).expect("index named session");
        let first = index.list_sessions(None).expect("list named");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].name.as_deref(), Some("My Project"));

        std::thread::sleep(Duration::from_millis(10));
        fs::write(&session_path, "second").expect("rewrite");

        let mut unnamed = Session::in_memory();
        unnamed.header = make_header("id-clear-name", "cwd-clear-name");
        unnamed.path = Some(session_path);
        unnamed.entries.push(make_user_entry(None, "m1", "hi"));

        index
            .index_session(&unnamed)
            .expect("index unnamed session");
        let second = index.list_sessions(None).expect("list unnamed");
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].name, None);
    }

    // ── Multiple cwd filtering ──────────────────────────────────────

    #[test]
    fn list_sessions_no_cwd_returns_all() {
        let harness = TestHarness::new("list_sessions_no_cwd_returns_all");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(&root).expect("create root dir");
        let index = SessionIndex::for_sessions_root(&root);

        for (id, cwd) in [("id-x", "cwd-x"), ("id-y", "cwd-y"), ("id-z", "cwd-z")] {
            let path = harness.temp_path(format!("sessions/project/{id}.jsonl"));
            fs::create_dir_all(path.parent().expect("parent")).expect("create dirs");
            fs::write(&path, id).expect("write");

            let mut session = Session::in_memory();
            session.header = make_header(id, cwd);
            session.path = Some(path);
            session.entries.push(make_user_entry(None, "m1", id));
            index.index_session(&session).expect("index session");
        }

        let all = index.list_sessions(None).expect("list all");
        assert_eq!(all.len(), 3);
    }

    // ── build_meta_from_jsonl with entries having parse errors ───────

    #[test]
    fn workspace_metadata_version_rebuilds_rows_despite_matching_file_stats() {
        let harness = TestHarness::new("workspace_metadata_version_rebuilds_rows");
        let root = harness.temp_path("sessions");
        let original = harness.temp_path("original");
        let replacement = harness.temp_path("replacement");
        fs::create_dir_all(&root).expect("sessions root");
        fs::create_dir_all(&replacement).expect("replacement workspace");
        let path = root.join("attached.jsonl");
        let mut session = Session::in_memory();
        session.header.cwd = original.display().to_string();
        crate::session_workdir::attach_session_workdir(&mut session, &replacement).expect("attach");
        write_session_jsonl(&path, &session.header, &session.entries);
        let index = SessionIndex::for_sessions_root(&root);
        index.reindex_all().expect("seed complete scan");
        let before = index.list_sessions(None).expect("initial row").remove(0);
        index
            .with_lock(|conn| {
                conn.execute_sync(
                    "UPDATE sessions SET cwd=?1 WHERE path=?2",
                    &[
                        Value::from(session.header.cwd.clone()),
                        Value::from(before.path.clone()),
                    ],
                )
                .map_err(|err| Error::session(err.to_string()))?;
                conn.execute_raw("DELETE FROM meta WHERE key='metadata_version'")
                    .map_err(|err| Error::session(err.to_string()))?;
                conn.execute_sync(
                    "UPDATE meta SET value=?1 WHERE key='last_sync_epoch_ms'",
                    &[Value::from(
                        before.last_modified_ms.saturating_add(1).to_string(),
                    )],
                )
                .map_err(|err| Error::session(err.to_string()))?;
                Ok(())
            })
            .expect("emulate old header-cwd metadata semantics");

        let refreshed = index
            .refresh_incremental()
            .expect("semantic migration refresh");
        assert_eq!(
            refreshed.reused_files, 0,
            "old semantics cannot reuse matching stats"
        );
        assert_eq!(refreshed.refreshed_files, 1);
        let after = index.list_sessions(None).expect("migrated row").remove(0);
        assert_eq!(
            after.cwd,
            replacement
                .canonicalize()
                .expect("canonical")
                .display()
                .to_string()
        );
        assert_eq!(after.size_bytes, before.size_bytes);
        assert_eq!(after.last_modified_ms, before.last_modified_ms);
        assert_eq!(after.path, before.path);
        assert!(
            index
                .list_sessions(Some(&session.header.cwd))
                .expect("old cwd")
                .is_empty()
        );
    }

    #[test]
    fn latest_binding_is_not_hidden_by_malformed_row_or_optional_display_fields() {
        let harness = TestHarness::new("latest_binding_is_not_hidden");
        let replacement = harness.temp_path("replacement");
        fs::create_dir_all(&replacement).expect("replacement");
        let mut session = Session::in_memory();
        session.header.cwd = harness.temp_path("original").display().to_string();
        crate::session_workdir::attach_session_workdir(&mut session, &replacement).expect("attach");
        let valid =
            serde_json::to_value(session.entries.last().expect("binding")).expect("binding JSON");
        for (index, mutation) in [
            "wrong-type",
            "missing-type",
            "null-type",
            "missing-custom-type",
            "null-custom-type",
            "unsupported",
            "malformed-data",
            "torn",
        ]
        .iter()
        .enumerate()
        {
            let path = harness.temp_path(format!("invalid-{index}.jsonl"));
            write_session_jsonl(&path, &session.header, &session.entries);
            let mut latest = valid.clone();
            latest["id"] = serde_json::json!(format!("latest-{index}"));
            match *mutation {
                "wrong-type" => latest["type"] = serde_json::json!(42),
                "missing-type" => {
                    latest.as_object_mut().expect("object").remove("type");
                }
                "null-type" => latest["type"] = serde_json::Value::Null,
                "missing-custom-type" => {
                    latest.as_object_mut().expect("object").remove("customType");
                }
                "null-custom-type" => latest["customType"] = serde_json::Value::Null,
                "unsupported" => {
                    latest["customType"] = serde_json::json!("pi.session.workdir.v999");
                }
                "malformed-data" => latest["data"] = serde_json::json!({"cwd": "relative"}),
                _ => {}
            }
            let mut file = OpenOptions::new()
                .append(true)
                .open(&path)
                .expect("append later row");
            if *mutation == "torn" {
                writeln!(
                    file,
                    "{{\"type\":\"custom\",\"customType\":\"pi.session.workdir.v1\","
                )
                .expect("torn row");
            } else {
                writeln!(file, "{latest}").expect("latest row");
            }
            assert!(
                build_meta_from_file(&path).is_err(),
                "must not revive old binding after {mutation}"
            );
        }

        let path = harness.temp_path("valid-extra-fields.jsonl");
        let mut valid = valid;
        valid["name"] = serde_json::json!(42);
        let mut file = File::create(&path).expect("create valid fixture");
        writeln!(
            file,
            "{}",
            serde_json::to_string(&session.header).expect("header")
        )
        .expect("write header");
        writeln!(file, "{valid}").expect("unrelated custom name is ignored");
        let meta = build_meta_from_file(&path).expect("valid attachment with unrelated fields");
        assert_eq!(
            meta.cwd,
            replacement
                .canonicalize()
                .expect("canonical")
                .display()
                .to_string()
        );
    }

    #[test]
    fn build_meta_from_jsonl_rejects_bad_entry_lines() {
        let harness = TestHarness::new("build_meta_from_jsonl_rejects_bad_entry_lines");
        let path = harness.temp_path("mixed.jsonl");

        let header = make_header("id-mixed", "cwd-mixed");
        let good_entry = make_user_entry(None, "m1", "good");
        let mut content = serde_json::to_string(&header).expect("ser header");
        content.push('\n');
        content.push_str(&serde_json::to_string(&good_entry).expect("ser entry"));
        content.push('\n');
        content.push_str("not valid json\n");
        content.push_str(
            &serde_json::to_string(&make_user_entry(Some("m1".to_string()), "m2", "another"))
                .expect("ser entry"),
        );
        content.push('\n');

        fs::write(&path, content).expect("write");

        let error = build_meta_from_jsonl(&path)
            .expect_err("malformed later row is not resumable metadata");
        assert!(
            error
                .to_string()
                .contains("PI_SESSION_WORKDIR_SOURCE_INVALID")
        );
    }

    #[test]
    fn build_meta_from_jsonl_errors_on_invalid_utf8_entry_line() {
        let harness = TestHarness::new("build_meta_from_jsonl_errors_on_invalid_utf8_entry_line");
        let path = harness.temp_path("invalid_utf8.jsonl");

        let header = make_header("id-invalid", "cwd-invalid");
        let mut bytes = serde_json::to_vec(&header).expect("serialize header");
        bytes.push(b'\n');
        bytes.extend_from_slice(br#"{"type":"message","message":{"role":"user","content":"ok"}}"#);
        bytes.push(b'\n');
        bytes.extend_from_slice(&[0xFF, 0xFE, b'\n']);

        fs::write(&path, bytes).expect("write");

        let err = build_meta_from_jsonl(&path).expect_err("invalid utf8 should error");
        assert!(
            matches!(err, Error::Session(ref msg) if msg.contains("Read session entry line")),
            "Expected entry line read error, got {err:?}"
        );
    }

    #[test]
    fn read_capped_utf8_line_with_limit_rejects_oversized_line_without_newline() {
        let oversized = "x".repeat(5);
        let mut reader = std::io::Cursor::new(oversized.into_bytes());

        let err = read_capped_utf8_line_with_limit(&mut reader, 4).expect_err("oversized line");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("JSONL line exceeds 4 bytes"));
    }

    #[test]
    fn read_capped_utf8_line_with_limit_allows_exact_limit_before_newline() {
        let mut reader = std::io::Cursor::new(b"abcd\n".to_vec());

        let line = read_capped_utf8_line_with_limit(&mut reader, 4)
            .expect("read line")
            .expect("line present");
        assert_eq!(line, "abcd\n");
        assert!(
            read_capped_utf8_line_with_limit(&mut reader, 4)
                .expect("read eof")
                .is_none()
        );
    }

    #[test]
    fn read_capped_utf8_line_with_limit_drains_oversized_line_remainder() {
        let mut reader = std::io::Cursor::new(b"xxxxx\ny\n".to_vec());

        let err = read_capped_utf8_line_with_limit(&mut reader, 4).expect_err("oversized line");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

        let next_line = read_capped_utf8_line_with_limit(&mut reader, 4)
            .expect("read next line")
            .expect("next line present");
        assert_eq!(next_line, "y\n");
    }

    #[test]
    fn index_session_snapshot_rejects_message_count_over_i64_max() {
        let harness = TestHarness::new("index_session_snapshot_rejects_message_count_over_i64_max");
        let root = harness.temp_path("sessions");
        fs::create_dir_all(root.join("project")).expect("create project dir");
        let index = SessionIndex::for_sessions_root(&root);

        let path = root.join("project").join("overflow.jsonl");
        fs::write(&path, "").expect("write session payload");

        let header = make_header("id-overflow", "cwd-overflow");
        let err = index
            .index_session_snapshot(&path, &header, &[], (i64::MAX as u64) + 1, None)
            .expect_err("out-of-range message_count should error");
        assert!(
            matches!(err, Error::Session(ref msg) if msg.contains("message_count exceeds SQLite INTEGER range")),
            "expected out-of-range message_count error, got {err:?}"
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 128, .. ProptestConfig::default() })]

        #[test]
        fn proptest_list_sessions_handles_arbitrary_sql_rows(
            rows in prop::collection::vec(arbitrary_meta_row_strategy(), 1..16)
        ) {
            let harness = TestHarness::new("proptest_list_sessions_handles_arbitrary_sql_rows");
            let root = harness.temp_path("sessions");
            fs::create_dir_all(&root).expect("create root dir");
            let index = SessionIndex::for_sessions_root(&root);

            let expected_by_path: HashMap<String, ArbitraryMetaRow> = rows
                .iter()
                .cloned()
                .enumerate()
                .map(|(idx, row)| (format!("/tmp/pi-session-index-{idx}.jsonl"), row))
                .collect();

            index
                .with_lock(|conn| {
                    init_schema(conn)?;
                    conn.execute_sync("DELETE FROM sessions", &[])
                        .map_err(|err| Error::session(format!("delete sessions: {err}")))?;

                    for (idx, row) in rows.iter().enumerate() {
                        let path = format!("/tmp/pi-session-index-{idx}.jsonl");
                        conn.execute_sync(
                            "INSERT INTO sessions (path,id,cwd,timestamp,message_count,last_modified_ms,size_bytes,name)
                             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                            &[
                                Value::from(path),
                                Value::from(row.id.clone()),
                                Value::from(row.cwd.clone()),
                                Value::from(row.timestamp.clone()),
                                Value::from(row.message_count),
                                Value::from(row.last_modified_ms),
                                Value::from(row.size_bytes),
                                row.name.clone().map_or(Value::Null, Value::from),
                            ],
                        )
                        .map_err(|err| Error::session(format!("insert session row {idx}: {err}")))?;
                    }

                    Ok(())
                })
                .expect("seed session rows");

            let has_invalid_unsigned = rows
                .iter()
                .any(|row| row.message_count < 0 || row.size_bytes < 0);

            let listed = index.list_sessions(None);
            if has_invalid_unsigned {
                prop_assert!(listed.is_err(), "negative message_count/size_bytes should error");
                return Ok(());
            }
            let listed = listed.expect("list all sessions");
            prop_assert_eq!(listed.len(), rows.len());
            for pair in listed.windows(2) {
                prop_assert!(pair[0].last_modified_ms >= pair[1].last_modified_ms);
            }

            for meta in &listed {
                let expected = expected_by_path
                    .get(&meta.path)
                    .expect("expected row should exist");
                prop_assert_eq!(&meta.id, &expected.id);
                prop_assert_eq!(&meta.cwd, &expected.cwd);
                prop_assert_eq!(&meta.timestamp, &expected.timestamp);
                prop_assert_eq!(
                    meta.message_count,
                    u64::try_from(expected.message_count).expect("filtered non-negative count")
                );
                prop_assert_eq!(
                    meta.size_bytes,
                    u64::try_from(expected.size_bytes).expect("filtered non-negative size")
                );
                prop_assert_eq!(&meta.name, &expected.name);
            }

            let filtered = index
                .list_sessions(Some("cwd-a"))
                .expect("list cwd-a sessions");
            let expected_filtered = rows
                .iter()
                .filter(|row| row.cwd.as_str().eq("cwd-a"))
                .count();
            prop_assert_eq!(filtered.len(), expected_filtered);
            prop_assert!(filtered.iter().all(|meta| meta.cwd.as_str().eq("cwd-a")));
            for pair in filtered.windows(2) {
                prop_assert!(pair[0].last_modified_ms >= pair[1].last_modified_ms);
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 128, .. ProptestConfig::default() })]

        #[test]
        fn proptest_index_session_snapshot_roundtrip_metadata(
            id in ident_strategy(),
            cwd in cwd_strategy(),
            timestamp in timestamp_strategy(),
            message_count in any::<u64>(),
            name in optional_name_strategy(),
            content in prop::collection::vec(any::<u8>(), 0..256)
        ) {
            let harness = TestHarness::new("proptest_index_session_snapshot_roundtrip_metadata");
            let root = harness.temp_path("sessions");
            fs::create_dir_all(root.join("project")).expect("create project dir");
            let index = SessionIndex::for_sessions_root(&root);

            let path = root.join("project").join(format!("{id}.jsonl"));
            fs::write(&path, &content).expect("write session payload");

            let mut header = make_header(&id, &cwd);
            header.timestamp = timestamp.clone();
            let index_result =
                index.index_session_snapshot(&path, &header, &[], message_count, name.clone());
            if message_count > i64::MAX as u64 {
                prop_assert!(
                    index_result.is_err(),
                    "expected out-of-range message_count to fail indexing"
                );
            } else {
                index_result.expect("index snapshot");

                let listed = index
                    .list_sessions(Some(&cwd))
                    .expect("list sessions for cwd");
                prop_assert_eq!(listed.len(), 1);

                let meta = &listed[0];
                let expected_count = message_count;
                prop_assert_eq!(&meta.id, &id);
                prop_assert_eq!(&meta.cwd, &cwd);
                prop_assert_eq!(&meta.timestamp, &timestamp);
                prop_assert_eq!(&meta.path, &path.display().to_string());
                prop_assert_eq!(meta.message_count, expected_count);
                prop_assert_eq!(meta.size_bytes, content.len() as u64);
                prop_assert_eq!(&meta.name, &name);
                prop_assert!(meta.last_modified_ms >= 0);

                let other_cwd = index
                    .list_sessions(Some("definitely-not-this-cwd"))
                    .expect("list sessions for unmatched cwd");
                prop_assert!(other_cwd.is_empty());
            }
        }
    }
}
