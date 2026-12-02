use crate::error::{Error, Result};
use crate::session::{SessionEntry, SessionHeader};
use crate::session_metrics;
use fsqlite::{FrankenError as SqliteError, Row as SqliteRow, SqliteValue};
use sha2::{Digest as _, Sha256};
use std::io::Read as _;
use std::path::{Path, PathBuf};

mod attachments;
mod entry_io;

/// Suffixes of every auxiliary file the fsqlite engine may create or read
/// beside a database file. `-journal` covers legacy rollback-journal
/// artifacts from the previous libsqlite3-backed engine; the four
/// `-fsqlite-*`/`-wal-cert*` entries are fsqlite's namespace and WAL
/// certification sidecars, which persist across connections by design.
pub(crate) const SQLITE_SIDECAR_SUFFIXES: [&str; 7] = [
    "-wal",
    "-shm",
    "-journal",
    "-fsqlite-ns-gate",
    "-fsqlite-ns-use",
    "-wal-cert",
    "-wal-cert-head",
];

/// fsqlite's engine futures are deeply nested and overflow the platform
/// default stack for spawned threads (512 KiB on macOS), so every thread
/// that drives them needs an explicit, generous stack.
const SQLITE_THREAD_STACK_BYTES: usize = 16 * 1024 * 1024;

/// Run `f` on a dedicated thread with a stack large enough for fsqlite's
/// engine futures and no ambient asupersync runtime, so the `!Send`
/// connection futures can be driven to completion by a plain block-on
/// executor without deadlocking a current-thread consumer runtime.
pub(crate) fn run_on_sqlite_thread<T: Send>(f: impl FnOnce() -> Result<T> + Send) -> Result<T> {
    std::thread::scope(|scope| {
        let handle = std::thread::Builder::new()
            .name("pi-sqlite".to_string())
            .stack_size(SQLITE_THREAD_STACK_BYTES)
            .spawn_scoped(scope, f)
            .map_err(|err| Error::session(format!("Failed to spawn SQLite thread: {err}")))?;
        match handle.join() {
            Ok(result) => result,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    })
}

/// Synchronous facade over an async [`fsqlite::Connection`].
///
/// Must be created and used entirely within a [`run_on_sqlite_thread`]
/// closure: the wrapped connection is `!Send`, and each method re-enters a
/// local block-on executor (cheap re-entry, no reactor required).
pub(crate) struct SqliteConnection {
    conn: fsqlite::Connection,
    /// The private copy a read-only open is served from, when there is one
    /// (see `open_read_only_snapshot`). Declared after `conn` so the
    /// connection closes before the directory is removed.
    _snapshot: Option<tempfile::TempDir>,
}

impl SqliteConnection {
    pub(crate) fn open_read_write(path: &Path) -> std::result::Result<Self, SqliteError> {
        let conn = futures::executor::block_on(fsqlite::Connection::open_strict_multi_process(
            path.to_string_lossy().into_owned(),
        ))?;
        futures::executor::block_on(conn.execute("PRAGMA busy_timeout = 5000"))?;
        Ok(Self {
            conn,
            _snapshot: None,
        })
    }

    pub(crate) fn open_read_only(path: &Path) -> std::result::Result<Self, SqliteError> {
        // Schema-only opens use fsqlite's read-only pager mode: row data is
        // still served through pager-backed cursors, and every write path is
        // refused with `FrankenError::ReadOnly`.
        let conn = futures::executor::block_on(fsqlite::Connection::open_schema_only(
            path.to_string_lossy().into_owned(),
        ))?;
        Ok(Self {
            conn,
            _snapshot: None,
        })
    }

    /// Execute one or more statements without parameters.
    pub(crate) fn execute_raw(&self, sql: &str) -> std::result::Result<(), SqliteError> {
        futures::executor::block_on(self.conn.execute_batch(sql))
    }

    /// Execute a single parameterized statement.
    pub(crate) fn execute_sync(
        &self,
        sql: &str,
        params: &[SqliteValue],
    ) -> std::result::Result<usize, SqliteError> {
        futures::executor::block_on(self.conn.execute_with_params(sql, params))
    }

    /// Run a parameterized query and collect all rows.
    pub(crate) fn query_sync(
        &self,
        sql: &str,
        params: &[SqliteValue],
    ) -> std::result::Result<Vec<SqliteRow>, SqliteError> {
        futures::executor::block_on(self.conn.query_with_params(sql, params))
    }

    /// Close the connection, checkpointing the WAL like a final libsqlite3
    /// close did. Read-only connections may simply be dropped instead.
    pub(crate) fn close(self) -> std::result::Result<(), SqliteError> {
        futures::executor::block_on(self.conn.close())
    }
}

const INIT_SQL: &str = r"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS pi_session_header (
  id TEXT PRIMARY KEY,
  json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS pi_session_entries (
  seq INTEGER PRIMARY KEY,
  json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS pi_session_meta (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
";

const MAX_SQLITE_JSON_BYTES: usize = 100 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct SqliteSessionMeta {
    pub header: SessionHeader,
    /// Effective saved binding used for discovery; `header.cwd` is provenance.
    pub cwd: String,
    pub message_count: u64,
    pub name: Option<String>,
}

fn map_sqlite_result<T>(result: std::result::Result<T, SqliteError>) -> Result<T> {
    result.map_err(|err| Error::session(format!("SQLite session error: {err}")))
}

fn ensure_regular_sqlite_artifact_if_present(path: &Path) -> Result<bool> {
    if !crate::session::session_path_entry_exists(path).map_err(|err| Error::Io(Box::new(err)))? {
        return Ok(false);
    }
    let metadata = std::fs::symlink_metadata(path).map_err(|err| Error::Io(Box::new(err)))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(Error::Io(Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "SQLite session artifacts must be regular files, not symlinks or special files: {}",
                path.display()
            ),
        ))));
    }
    Ok(true)
}

fn open_sqlite_connection_read_only(path: &Path) -> Result<SqliteConnection> {
    ensure_regular_sqlite_artifact_if_present(path)?;
    crate::session::ensure_session_file_readable(path).map_err(|err| Error::Io(Box::new(err)))?;
    if opened_sidecar_is_read_only(path)? {
        return open_read_only_snapshot(path);
    }
    let all_sidecars_exist = ensure_preexisting_sqlite_sidecar_access(path, false)?;
    // Validates the database header bytes even though fsqlite reads through
    // both WAL and rollback-journal databases.
    let uses_wal = sqlite_database_uses_wal(path)?;
    if uses_wal && !all_sidecars_exist {
        // WAL sessions retain the directory-write preflight for missing
        // runtime companions. A rollback-mode read uses the engine's native
        // reader locks and admits missing namespace records without creating
        // them, so a database-only archive needs no directory write access.
        crate::session::ensure_session_parent_writable(path)
            .map_err(|err| Error::Io(Box::new(err)))?;
    }
    map_sqlite_result(SqliteConnection::open_read_only(path))
}

/// fsqlite opens these existing sidecars read-write even for a read-only
/// connection (and maps `-shm`), so one this process may only read makes the
/// open fail in place.
const READ_WRITE_OPENED_SIDECARS: [&str; 4] =
    ["-wal", "-shm", "-fsqlite-ns-gate", "-fsqlite-ns-use"];

fn opened_sidecar_is_read_only(path: &Path) -> Result<bool> {
    for suffix in READ_WRITE_OPENED_SIDECARS {
        let sidecar = append_sidecar_suffix(path, suffix);
        if ensure_regular_sqlite_artifact_if_present(&sidecar)?
            && crate::session::ensure_session_file_read_write(&sidecar).is_err()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Serve a read-only open from a private copy of the database and the WAL
/// family it reads, for a session whose sidecars fsqlite cannot open in place
/// (`opened_sidecar_is_read_only`). fsqlite rebuilds the WAL index and its
/// namespace sidecars beside the copy, which a read-only connection cannot do
/// ("recovery in progress"), so the copy is opened read-write; callers only
/// read through it and it is discarded with the connection. Retain the
/// rollback journal too: omitting it could expose pages whose transaction
/// still requires recovery. Hold an existing Pi writer lock shared during
/// copying. External writers and archives without a lock also get a check
/// for observed file changes; this is not an engine transaction against an
/// uncooperative writer.
fn open_read_only_snapshot(path: &Path) -> Result<SqliteConnection> {
    // Check even the companions that the private connection reconstructs.
    // An early read-only WAL/SHM match must not bypass the source family's
    // regular-file and read-access checks. Metadata-only validation avoids
    // opening and closing a second SHM descriptor, which could release a
    // native connection's process-scoped locks on that file.
    for suffix in SQLITE_SIDECAR_SUFFIXES {
        let source = append_sidecar_suffix(path, suffix);
        if ensure_regular_sqlite_artifact_if_present(&source)? {
            crate::session::ensure_session_file_readable(&source)
                .map_err(|err| Error::Io(Box::new(err)))?;
        }
    }
    let snapshot = tempfile::Builder::new()
        .prefix("pi-session-snapshot-")
        .tempdir()
        .map_err(|err| Error::session(format!("Failed to create a SQLite snapshot: {err}")))?;
    let name = path.file_name().ok_or_else(|| {
        Error::session(format!(
            "SQLite session path has no file name: {}",
            path.display()
        ))
    })?;
    let copy = snapshot.path().join(name);
    copy_sqlite_snapshot(path, &copy)?;
    // Validate exactly the bytes the engine will use, including after a
    // name replacement between the initial access checks and capture.
    sqlite_database_uses_wal(&copy)?;
    let conn = map_sqlite_result(SqliteConnection::open_read_write(&copy))?;
    Ok(SqliteConnection {
        _snapshot: Some(snapshot),
        ..conn
    })
}

const SNAPSHOT_FILES: [&str; 5] = ["-wal-cert-head", "-wal-cert", "-wal", "-journal", ""];

#[derive(PartialEq, Eq)]
struct SnapshotFileStamp {
    identity: crate::file_identity::FileIdentity,
    len: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    changed: (i64, i64),
}

impl SnapshotFileStamp {
    fn at(path: &Path) -> Result<Option<Self>> {
        if !ensure_regular_sqlite_artifact_if_present(path)? {
            return Ok(None);
        }
        let metadata = std::fs::symlink_metadata(path)?;
        Ok(Some(Self {
            identity: crate::file_identity::FileIdentity::of_path_nofollow(path)?,
            len: metadata.len(),
            modified: metadata.modified()?,
            #[cfg(unix)]
            changed: {
                use std::os::unix::fs::MetadataExt as _;
                (metadata.ctime(), metadata.ctime_nsec())
            },
        }))
    }
}

fn snapshot_changed(path: &Path) -> Error {
    Error::session(format!(
        "SQLite snapshot source changed during capture: {}. Retry the read.",
        path.display()
    ))
}

struct SnapshotSource {
    path: PathBuf,
    target: PathBuf,
    stamp: Option<SnapshotFileStamp>,
}

fn snapshot_sources(path: &Path, copy: &Path) -> Result<Vec<SnapshotSource>> {
    SNAPSHOT_FILES
        .iter()
        .map(|suffix| {
            let source = append_sidecar_suffix(path, suffix);
            let stamp = SnapshotFileStamp::at(&source)?;
            if suffix.is_empty() && stamp.is_none() {
                return Err(snapshot_changed(&source));
            }
            Ok(SnapshotSource {
                path: source,
                target: append_sidecar_suffix(copy, suffix),
                stamp,
            })
        })
        .collect()
}

fn copy_sqlite_snapshot(path: &Path, copy: &Path) -> Result<()> {
    let lock_path = crate::session::session_persistence_lock_path(path);
    let lock_stamp = SnapshotFileStamp::at(&lock_path)?;
    let _reader_lease = if let Some(stamp) = &lock_stamp {
        match crate::session::open_existing_session_file_for_read(&lock_path) {
            Ok(file) => {
                if crate::file_identity::FileIdentity::of_open_file(&file)? != stamp.identity {
                    return Err(snapshot_changed(&lock_path));
                }
                fs4::FileExt::try_lock_shared(&file).map_err(|err| {
                    Error::session(format!(
                        "Cannot acquire read lock for SQLite snapshot {}: {err}. Retry the read.",
                        path.display()
                    ))
                })?;
                Some(file)
            }
            // A copied archive may include another user's private lock. The
            // database and its readable sidecars remain eligible for verified copy.
            Err(Error::Io(err)) if err.kind() == std::io::ErrorKind::PermissionDenied => None,
            Err(err) => return Err(err),
        }
    } else {
        None
    };

    // Take the complete inventory before copying any one member. In
    // particular, a checkpoint can replace the WAL and database as a pair.
    let sources = snapshot_sources(path, copy)?;
    for source in &sources {
        if let Some(stamp) = &source.stamp {
            let reader = crate::session::open_existing_session_file_for_read(&source.path)?;
            if crate::file_identity::FileIdentity::of_open_file(&reader)? != stamp.identity {
                return Err(snapshot_changed(&source.path));
            }
            let mut writer = std::fs::File::create_new(&source.target)?;
            if std::io::copy(&mut reader.take(stamp.len), &mut writer)? != stamp.len {
                return Err(snapshot_changed(&source.path));
            }
        }
    }
    verify_sqlite_snapshot(&sources)?;
    if SnapshotFileStamp::at(&lock_path)? != lock_stamp {
        return Err(snapshot_changed(&lock_path));
    }
    Ok(())
}

fn verify_sqlite_snapshot(sources: &[SnapshotSource]) -> Result<()> {
    // Compare bytes as well as metadata. Filesystems may report equal
    // modification times for different, same-length writes. Fixed lengths
    // also bound this pass if a WAL continues to grow.
    let mut source_bytes = vec![0; 64 * 1024];
    let mut copied_bytes = vec![0; source_bytes.len()];
    for source in sources {
        if let Some(stamp) = &source.stamp {
            let mut reader = crate::session::open_existing_session_file_for_read(&source.path)?;
            if crate::file_identity::FileIdentity::of_open_file(&reader)? != stamp.identity {
                return Err(snapshot_changed(&source.path));
            }
            let mut copy = std::fs::File::open(&source.target)?;
            let mut remaining = stamp.len;
            while remaining > 0 {
                let n = usize::try_from(remaining)
                    .unwrap_or(usize::MAX)
                    .min(source_bytes.len());
                reader.read_exact(&mut source_bytes[..n])?;
                copy.read_exact(&mut copied_bytes[..n])?;
                if source_bytes[..n] != copied_bytes[..n] {
                    return Err(snapshot_changed(&source.path));
                }
                remaining -= n as u64;
            }
        }
    }
    for source in sources {
        if SnapshotFileStamp::at(&source.path)? != source.stamp {
            return Err(snapshot_changed(&source.path));
        }
    }
    Ok(())
}

fn sqlite_database_uses_wal(path: &Path) -> Result<bool> {
    let mut file = crate::session::open_existing_session_file_for_read(path)?;
    let mut header = [0u8; 20];
    file.read_exact(&mut header).map_err(|err| {
        Error::session(format!(
            "Failed to read SQLite database header {}: {err}",
            path.display()
        ))
    })?;
    if &header[..16] != b"SQLite format 3\0" {
        return Err(Error::Io(Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Invalid SQLite database header: {}", path.display()),
        ))));
    }
    match (header[18], header[19]) {
        (1, 1) => Ok(false),
        (2, 2) => Ok(true),
        (write_version, read_version) => Err(Error::Io(Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "Unsupported SQLite file format versions for {}: write={write_version} read={read_version}",
                path.display()
            ),
        )))),
    }
}

fn open_sqlite_connection_read_write(path: &Path) -> Result<SqliteConnection> {
    // SQLite may create or update WAL/SHM sidecars beside an existing database,
    // so the parent must remain creatable as well as the database read-write.
    crate::session::ensure_session_parent_writable(path).map_err(|err| Error::Io(Box::new(err)))?;
    if ensure_regular_sqlite_artifact_if_present(path)? {
        crate::session::ensure_session_file_read_write(path)
            .map_err(|err| Error::Io(Box::new(err)))?;
    }
    ensure_preexisting_sqlite_sidecar_access(path, true)?;
    map_sqlite_result(SqliteConnection::open_read_write(path))
}

fn row_get_string(row: &SqliteRow, index: usize, column: &str) -> Result<String> {
    match row.get(index) {
        Some(SqliteValue::Text(text)) => Ok(text.as_str().to_string()),
        other => Err(Error::session(format!(
            "SQLite row read failed: expected TEXT for column {column}, got {other:?}"
        ))),
    }
}

fn malformed_json_error(kind: &str, json: &str, error: &serde_json::Error) -> Error {
    let digest = crate::package_manager::hex_encode(&Sha256::digest(json.as_bytes()));
    Error::session(format!(
        "Failed to parse SQLite {kind}: line={} column={} bytes={} sha256={digest}",
        error.line(),
        error.column(),
        json.len()
    ))
}

fn validate_sqlite_json_length(kind: &str, byte_length: usize) -> Result<()> {
    if byte_length > MAX_SQLITE_JSON_BYTES {
        return Err(Error::session(format!(
            "SQLite {kind} exceeds JSON limit: bytes={byte_length} limit={MAX_SQLITE_JSON_BYTES}"
        )));
    }
    Ok(())
}

fn validate_sqlite_json_for_write(kind: &str, json: &str) -> Result<()> {
    validate_sqlite_json_length(kind, json.len())
}

fn parse_sqlite_json<T: serde::de::DeserializeOwned>(kind: &str, json: &str) -> Result<T> {
    if json.len() > MAX_SQLITE_JSON_BYTES {
        let digest = crate::package_manager::hex_encode(&Sha256::digest(json.as_bytes()));
        return Err(Error::session(format!(
            "SQLite {kind} exceeds JSON limit: bytes={} limit={MAX_SQLITE_JSON_BYTES} sha256={digest}",
            json.len()
        )));
    }
    serde_json::from_str(json).map_err(|error| malformed_json_error(kind, json, &error))
}

fn read_stored_header(conn: &SqliteConnection) -> Result<Option<SessionHeader>> {
    entry_io::preflight_header(conn)?;
    let mut rows = map_sqlite_result(conn.query_sync(
        "SELECT id,json FROM pi_session_header ORDER BY id LIMIT 2",
        &[],
    ))?;
    if rows.len() > 1 {
        return Err(Error::session(
            "SQLite session contains multiple header rows",
        ));
    }
    let Some(row) = rows.pop() else {
        return Ok(None);
    };
    let row_id = row_get_string(&row, 0, "id")?;
    let header_json = row_get_string(&row, 1, "json")?;
    let header: SessionHeader = parse_sqlite_json("session header", &header_json)?;
    header
        .validate()
        .map_err(|reason| Error::session(format!("Invalid session header: {reason}")))?;
    if row_id != header.id {
        return Err(Error::session(
            "SQLite session header row ID does not match its serialized header ID",
        ));
    }
    Ok(Some(header))
}

fn rollback_quietly(conn: &SqliteConnection) {
    let _ = conn.execute_raw("ROLLBACK");
}

fn sqlite_artifact_paths(path: &Path) -> [PathBuf; 8] {
    let [wal, shm, journal, ns_gate, ns_use, wal_cert, wal_cert_head] =
        SQLITE_SIDECAR_SUFFIXES.map(|suffix| append_sidecar_suffix(path, suffix));
    [
        path.to_path_buf(),
        wal,
        shm,
        journal,
        ns_gate,
        ns_use,
        wal_cert,
        wal_cert_head,
    ]
}

fn append_sidecar_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut sidecar = path.as_os_str().to_os_string();
    sidecar.push(suffix);
    PathBuf::from(sidecar)
}

fn ensure_preexisting_sqlite_sidecar_access(path: &Path, writable: bool) -> Result<bool> {
    let mut missing_runtime_sidecars = false;
    for suffix in SQLITE_SIDECAR_SUFFIXES {
        let sidecar = append_sidecar_suffix(path, suffix);
        if !ensure_regular_sqlite_artifact_if_present(&sidecar)? {
            // A rollback journal only exists transiently during recovery; its
            // absence never forces sidecar creation on open.
            if suffix != "-journal" {
                missing_runtime_sidecars = true;
            }
            continue;
        }

        // WAL/SHM/journal sidecars follow the connection mode: readable for a
        // read-only open, writable for a read-write one. fsqlite's namespace
        // gate/use sidecars are locked (and may be written) even by read-only
        // opens, so they must always be read-write.
        let needs_write = writable || matches!(suffix, "-fsqlite-ns-gate" | "-fsqlite-ns-use");
        let access = if needs_write {
            crate::session::ensure_session_file_read_write(&sidecar)
        } else {
            crate::session::ensure_session_file_readable(&sidecar)
        };
        access.map_err(|err| Error::Io(Box::new(err)))?;
    }
    Ok(!missing_runtime_sidecars)
}

#[cfg(unix)]
fn set_private_permissions_if_present(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if ensure_regular_sqlite_artifact_if_present(path)? {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(|err| {
            Error::session(format!(
                "Failed to secure SQLite session artifact {}: {err}",
                path.display()
            ))
        })?;
    }
    Ok(())
}

// Mirrors the Unix arm's fallible signature, which really can fail.
#[cfg(not(unix))]
#[allow(clippy::unnecessary_wraps, clippy::missing_const_for_fn)]
fn set_private_permissions_if_present(_path: &Path) -> Result<()> {
    Ok(())
}

fn ensure_private_sqlite_permissions(path: &Path) -> Result<()> {
    for artifact in sqlite_artifact_paths(path) {
        set_private_permissions_if_present(&artifact)?;
    }
    Ok(())
}

fn read_stored_entries(conn: &SqliteConnection) -> Result<Vec<SessionEntry>> {
    let mut entries = entry_io::read_entries(conn)?;
    if entries.iter().any(|entry| entry.base_id().is_none()) {
        // Reconcile the persisted prefix using the same IDs that resume exposes.
        crate::session::normalize_loaded_entry_ids(&mut entries);
    }
    Ok(entries)
}

fn read_all_entries(conn: &SqliteConnection) -> Result<Vec<SessionEntry>> {
    read_stored_entries(conn)
}

fn is_missing_meta_table_error(err: &SqliteError) -> bool {
    matches!(err, SqliteError::NoSuchTable { name } if name == "pi_session_meta")
}

fn query_session_meta_rows(conn: &SqliteConnection) -> Result<Vec<SqliteRow>> {
    match conn.query_sync(
        "SELECT key,value FROM pi_session_meta \
         WHERE key IN ('message_count','name','name_json','workdir_binding_json')",
        &[],
    ) {
        Ok(rows) => Ok(rows),
        Err(err) if is_missing_meta_table_error(&err) => Ok(Vec::new()),
        Err(err) => Err(Error::session(format!(
            "SQLite session meta query failed: {err}"
        ))),
    }
}

fn compute_message_count_and_name(entries: &[SessionEntry]) -> (u64, Option<String>) {
    let mut message_count = 0u64;
    let mut name = None;

    for entry in entries {
        match entry {
            SessionEntry::Message(_) => message_count += 1,
            SessionEntry::SessionInfo(info) if info.name.is_some() => {
                name.clone_from(&info.name);
            }
            _ => {}
        }
    }

    (message_count, name)
}

#[derive(Default)]
struct HistoryMetadata {
    message_count: u64,
    name: Option<String>,
    binding: Option<SessionEntry>,
}

/// Reconstruct missing discovery fields in sequence order, inside the caller's
/// read transaction. Attachment bytes are only needed when opening the session.
fn read_history_metadata(
    conn: &SqliteConnection,
    need_name: bool,
    need_binding: bool,
) -> Result<HistoryMetadata> {
    #[derive(serde::Deserialize)]
    struct EntryKind {
        #[serde(rename = "type")]
        kind: String,
        #[serde(default, rename = "customType")]
        custom_type: Option<String>,
    }

    #[derive(serde::Deserialize)]
    struct EntryName {
        name: Option<String>,
    }

    let mut metadata = HistoryMetadata::default();
    entry_io::visit_entry_json(conn, |json| {
        let kind: EntryKind = parse_sqlite_json("session entry metadata", json)?;
        if kind.kind == "message" {
            metadata.message_count += 1;
        } else if need_name && kind.kind == "session_info" {
            let entry: EntryName = parse_sqlite_json("session name entry", json)?;
            if entry.name.is_some() {
                metadata.name = entry.name;
            }
        }
        if kind.kind == "custom" && kind.custom_type.is_none() {
            return Err(Error::session(
                "PI_SESSION_WORKDIR_SOURCE_INVALID: custom entry is missing its type",
            ));
        }
        if kind
            .custom_type
            .as_deref()
            .is_some_and(|kind| kind.starts_with(crate::session_workdir::WORKDIR_BINDING_PREFIX))
        {
            if kind.kind != "custom" {
                return Err(Error::session(
                    "PI_SESSION_WORKDIR_BINDING_INVALID: workdir metadata is not a custom entry",
                ));
            }
            if need_binding {
                metadata.binding = Some(parse_sqlite_json("session workdir metadata", json)?);
            }
        }
        Ok(())
    })?;
    Ok(metadata)
}

struct ReconciledEntries {
    entries: Vec<SessionEntry>,
    appended_start: usize,
}

fn validate_unique_incoming_entry_ids(entries: &[SessionEntry], context: &str) -> Result<()> {
    let mut ids = std::collections::HashSet::with_capacity(entries.len());
    for entry in entries {
        let id = entry
            .base_id()
            .ok_or_else(|| Error::session(format!("{context} entry is missing its ID")))?;
        if !ids.insert(id.as_str()) {
            return Err(Error::session(format!(
                "{context} contains duplicate entry ID {id}"
            )));
        }
    }
    Ok(())
}

fn reconcile_entries(
    stored_entries: Vec<SessionEntry>,
    incoming_entries: &[SessionEntry],
) -> Result<ReconciledEntries> {
    let mut entries = stored_entries;
    let appended_start = entries.len();
    let mut by_id = std::collections::HashMap::with_capacity(entries.len());

    for (index, stored) in entries.iter().enumerate() {
        let id = stored
            .base_id()
            .ok_or_else(|| Error::session("persisted SQLite session entry is missing its ID"))?;
        if by_id.insert(id.clone(), index).is_some() {
            return Err(Error::session(format!(
                "persisted SQLite session contains duplicate entry ID {id}"
            )));
        }
    }

    for incoming in incoming_entries {
        let id = incoming
            .base_id()
            .ok_or_else(|| Error::session("SQLite session entry is missing its ID"))?;
        if let Some(&index) = by_id.get(id) {
            // Compare exact canonical bytes for this ID only. Do not keep a
            // second serialized copy of every hydrated media entry alive.
            if !entry_io::canonical_matches(&entries[index], incoming)? {
                return Err(Error::session(format!(
                    "SQLite session entry ID {id} has conflicting persisted content"
                )));
            }
            continue;
        }
        by_id.insert(id.clone(), entries.len());
        entries.push(incoming.clone());
    }

    Ok(ReconciledEntries {
        entries,
        appended_start,
    })
}

fn validate_sqlite_sequence_range(start_seq: usize, entry_count: usize) -> Result<()> {
    let start = i64::try_from(start_seq)
        .map_err(|_| Error::session("SQLite start sequence exceeds i64"))?;
    let count =
        i64::try_from(entry_count).map_err(|_| Error::session("SQLite entry count exceeds i64"))?;
    start
        .checked_add(count)
        .ok_or_else(|| Error::session("SQLite session sequence range overflow"))?;
    Ok(())
}

fn insert_entry_jsons(
    conn: &SqliteConnection,
    json: impl ExactSizeIterator<Item = Result<String>>,
    existing_entry_count: usize,
) -> Result<()> {
    validate_sqlite_sequence_range(existing_entry_count, json.len())?;
    if json.len() == 0 {
        return Ok(());
    }
    let mut seq = i64::try_from(existing_entry_count)
        .map_err(|_| Error::session("SQLite existing entry count exceeds i64"))?
        .checked_add(1)
        .ok_or_else(|| Error::session("SQLite session sequence overflow"))?;
    let entry_count = json.len();
    // The caller owns the transaction: blobs and the entries referencing them
    // must commit or roll back together, on full saves and incremental appends.
    let mut encoder = attachments::EntryEncoder::new(conn);
    let mut batch = entry_io::InsertBatch::new(conn);
    for (index, entry_json) in json.enumerate() {
        let stored = encoder.encode(&entry_json?)?;
        batch.push(seq, stored)?;
        if index + 1 < entry_count {
            seq = seq
                .checked_add(1)
                .ok_or_else(|| Error::session("SQLite session sequence overflow"))?;
        }
    }
    batch.finish()
}

/// The write transaction has already validated the persisted prefix, including
/// referenced attachments. Only legacy rows that need migration are updated.
fn checkpoint_existing_entries(conn: &SqliteConnection, prefix: &[SessionEntry]) -> Result<()> {
    if prefix.is_empty() {
        return Ok(());
    }
    let mut entries = prefix.iter().enumerate();
    let mut encoder = attachments::EntryEncoder::new(conn);
    entry_io::visit_entry_json(conn, |json| {
        // The paged reader enforces contiguous, one-based sequence numbers.
        let (index, entry) = entries
            .next()
            .ok_or_else(|| Error::session("SQLite checkpoint found an unexpected entry"))?;
        let id = entry
            .base_id()
            .ok_or_else(|| Error::session("SQLite checkpoint entry is missing its ID"))?;
        if let Some(updated) = encoder.migrate_existing(json, id)? {
            let seq = i64::try_from(index + 1)
                .map_err(|_| Error::session("SQLite session sequence overflow"))?;
            let changed = map_sqlite_result(conn.execute_sync(
                "UPDATE pi_session_entries SET json = ?1 WHERE seq = ?2",
                &[SqliteValue::from(updated), SqliteValue::from(seq)],
            ))?;
            if changed != 1 {
                return Err(Error::session(
                    "SQLite checkpoint failed to update an entry",
                ));
            }
        }
        Ok(())
    })?;
    if entries.len() != 0 {
        return Err(Error::session(
            "SQLite checkpoint is missing persisted entries",
        ));
    }
    Ok(())
}

fn write_session_meta(conn: &SqliteConnection, entries: &[SessionEntry]) -> Result<()> {
    let (message_count, name) = compute_message_count_and_name(entries);
    // Keep an explicit cached absence distinct from a missing cache row, and
    // preserve Some("") separately from None. The old plain-text name row
    // cannot represent that distinction; it remains available to older readers.
    let name_json = serde_json::to_string(&name)?;
    validate_sqlite_json_for_write("session name metadata", &name_json)?;
    map_sqlite_result(conn.execute_sync(
        "INSERT OR REPLACE INTO pi_session_meta (key,value) VALUES (?1,?2)",
        &[
            SqliteValue::from("message_count"),
            SqliteValue::from(message_count.to_string()),
        ],
    ))?;
    map_sqlite_result(conn.execute_sync(
        "INSERT OR REPLACE INTO pi_session_meta (key,value) VALUES (?1,?2)",
        &[
            SqliteValue::from("name"),
            SqliteValue::from(name.unwrap_or_default()),
        ],
    ))?;
    map_sqlite_result(conn.execute_sync(
        "INSERT OR REPLACE INTO pi_session_meta (key,value) VALUES (?1,?2)",
        &[SqliteValue::from("name_json"), SqliteValue::from(name_json)],
    ))?;
    // Persist the latest session-wide record, including explicit absence, in
    // the same transaction as the entries. Preserve unsupported or malformed
    // binding data so discovery rejects it instead of reviving an older cwd.
    let binding_json =
        serde_json::to_string(&crate::session_workdir::latest_workdir_binding(entries))?;
    validate_sqlite_json_for_write("session workdir metadata", &binding_json)?;
    map_sqlite_result(conn.execute_sync(
        "INSERT OR REPLACE INTO pi_session_meta (key,value) VALUES (?1,?2)",
        &[
            SqliteValue::from("workdir_binding_json"),
            SqliteValue::from(binding_json),
        ],
    ))?;
    Ok(())
}

/// Inspect the authoritative header in one read snapshot without materializing
/// entries or attachments. The existing read-only open preserves backend
/// integrity checks and its handling of the SQLite sidecar family.
pub(crate) fn load_session_header(path: &Path) -> Result<SessionHeader> {
    if !crate::session::session_path_try_exists(path).map_err(|err| Error::Io(Box::new(err)))? {
        return Err(Error::SessionNotFound {
            path: path.display().to_string(),
        });
    }
    run_on_sqlite_thread(|| {
        let conn = open_sqlite_connection_read_only(path)?;
        let snapshot = entry_io::ReadSnapshot::begin(&conn)?;
        let header = read_stored_header(&conn)?
            .ok_or_else(|| Error::session("SQLite session missing header row"))?;
        snapshot.finish()?;
        Ok(header)
    })
}

#[allow(
    clippy::unused_async,
    reason = "session storage keeps an async backend contract"
)]
pub async fn load_session(path: &Path) -> Result<(SessionHeader, Vec<SessionEntry>)> {
    let metrics = session_metrics::global();
    let _timer = metrics.start_timer(&metrics.sqlite_load);

    if !crate::session::session_path_try_exists(path).map_err(|err| Error::Io(Box::new(err)))? {
        return Err(Error::SessionNotFound {
            path: path.display().to_string(),
        });
    }

    run_on_sqlite_thread(|| {
        let conn = open_sqlite_connection_read_only(path)?;
        let snapshot = entry_io::ReadSnapshot::begin(&conn)?;

        let header = read_stored_header(&conn)?
            .ok_or_else(|| Error::session("SQLite session missing header row"))?;

        let entries = read_all_entries(&conn)?;
        crate::session::validate_loaded_session_entry_graph(&entries)?;
        snapshot.finish()?;

        Ok((header, entries))
    })
}

#[allow(
    clippy::unused_async,
    reason = "session storage keeps an async backend contract"
)]
pub async fn load_session_meta(path: &Path) -> Result<SqliteSessionMeta> {
    let metrics = session_metrics::global();
    let _timer = metrics.start_timer(&metrics.sqlite_load_meta);

    if !crate::session::session_path_try_exists(path).map_err(|err| Error::Io(Box::new(err)))? {
        return Err(Error::SessionNotFound {
            path: path.display().to_string(),
        });
    }

    run_on_sqlite_thread(|| {
        let conn = open_sqlite_connection_read_only(path)?;
        let snapshot = entry_io::ReadSnapshot::begin(&conn)?;

        let header = read_stored_header(&conn)?
            .ok_or_else(|| Error::session("SQLite session missing header row"))?;

        let meta_rows = query_session_meta_rows(&conn)?;

        let mut message_count: Option<u64> = None;
        let mut name: Option<String> = None;
        let mut name_cached = false;
        let mut legacy_name: Option<String> = None;
        let mut binding: Option<Option<SessionEntry>> = None;
        for row in meta_rows {
            let key = row_get_string(&row, 0, "key")?;
            let value = row_get_string(&row, 1, "value")?;
            match key.as_str() {
                "message_count" => message_count = value.parse::<u64>().ok(),
                "name_json" => {
                    name = parse_sqlite_json("session name metadata", &value)?;
                    name_cached = true;
                }
                "name" if !value.is_empty() => {
                    legacy_name = Some(value);
                }
                "workdir_binding_json" => {
                    binding = Some(parse_sqlite_json("session workdir metadata", &value)?);
                }
                _ => {}
            }
        }

        // Old databases without a typed cache can still use a nonempty name
        // row. An empty old row is ambiguous, so only that legacy case needs
        // the historical scan. New unnamed sessions take the metadata-only path.
        if !name_cached && legacy_name.is_some() {
            name = legacy_name;
            name_cached = true;
        }
        if message_count.is_none() || !name_cached || binding.is_none() {
            let history = read_history_metadata(&conn, !name_cached, binding.is_none())?;
            message_count.get_or_insert(history.message_count);
            if !name_cached {
                name = history.name;
            }
            binding.get_or_insert(history.binding);
        }

        let binding = binding.flatten().into_iter().collect::<Vec<_>>();
        if !binding.is_empty() && crate::session_workdir::latest_workdir_binding(&binding).is_none()
        {
            return Err(Error::session(
                "PI_SESSION_WORKDIR_BINDING_INVALID: invalid cached workdir record",
            ));
        }
        let cwd = crate::session_workdir::binding_path_from_entries(&header, &binding)?
            .display()
            .to_string();

        snapshot.finish()?;
        Ok(SqliteSessionMeta {
            header,
            cwd,
            message_count: message_count.unwrap_or(0),
            name,
        })
    })
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;
    use crate::model::UserContent;
    use crate::session::{EntryBase, MessageEntry, SessionInfoEntry, SessionMessage};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn with_write_connection<T: Send>(
        path: &Path,
        f: impl FnOnce(&SqliteConnection) -> Result<T> + Send,
    ) -> Result<T> {
        run_on_sqlite_thread(|| {
            let conn = map_sqlite_result(SqliteConnection::open_read_write(path))?;
            let result = f(&conn)?;
            map_sqlite_result(conn.close())?;
            Ok(result)
        })
    }

    #[cfg(unix)]
    struct UnixModeGuard {
        path: PathBuf,
        original: Option<std::fs::Permissions>,
    }

    #[cfg(unix)]
    impl UnixModeGuard {
        fn apply(path: &Path, mode: u32) -> Self {
            use std::os::unix::fs::PermissionsExt as _;

            let original = std::fs::metadata(path)
                .expect("permission fixture metadata")
                .permissions();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
                .expect("apply permission fixture mode");
            Self {
                path: path.to_path_buf(),
                original: Some(original),
            }
        }

        fn restore(&mut self) {
            if let Some(original) = self.original.as_ref() {
                std::fs::set_permissions(&self.path, original.clone())
                    .expect("restore permission fixture mode");
                self.original = None;
            }
        }
    }

    #[cfg(unix)]
    impl Drop for UnixModeGuard {
        fn drop(&mut self) {
            if let Some(original) = self.original.take() {
                let _ = std::fs::set_permissions(&self.path, original);
            }
        }
    }

    #[cfg(unix)]
    fn assert_permission_denied(error: &Error) {
        let kind = match error {
            Error::Io(io_error) => Some(io_error.kind()),
            _ => None,
        };
        assert_eq!(
            kind,
            Some(std::io::ErrorKind::PermissionDenied),
            "expected typed PermissionDenied error, got {error}"
        );
    }

    fn dummy_base() -> EntryBase {
        static NEXT_ENTRY_ID: AtomicU64 = AtomicU64::new(1);
        let entry_id = NEXT_ENTRY_ID.fetch_add(1, Ordering::Relaxed);
        EntryBase {
            id: Some(format!("test-id-{entry_id}")),
            parent_id: None,
            timestamp: "2026-01-01T00:00:00.000Z".to_string(),
        }
    }

    fn message_entry() -> SessionEntry {
        SessionEntry::Message(MessageEntry {
            base: dummy_base(),
            message: SessionMessage::User {
                content: UserContent::Text("hello".to_string()),
                timestamp: None,
            },
        })
    }

    fn message_entry_with_id(id: &str, text: &str) -> SessionEntry {
        SessionEntry::Message(MessageEntry {
            base: EntryBase {
                id: Some(id.to_string()),
                parent_id: None,
                timestamp: "2026-01-01T00:00:00.000Z".to_string(),
            },
            message: SessionMessage::User {
                content: UserContent::Text(text.to_string()),
                timestamp: None,
            },
        })
    }

    fn session_info_entry(name: Option<String>) -> SessionEntry {
        SessionEntry::SessionInfo(SessionInfoEntry {
            base: dummy_base(),
            name,
            source: None,
        })
    }

    // Write raw rows so the writer's graph checks cannot repair or reject
    // the historical/corrupt states the reader needs to handle.
    fn seed_sqlite_history(path: &Path, entries: &[SessionEntry]) -> Result<SessionHeader> {
        let header = SessionHeader::default();
        with_write_connection(path, |conn| {
            map_sqlite_result(conn.execute_raw(INIT_SQL))?;
            map_sqlite_result(conn.execute_sync(
                "INSERT INTO pi_session_header (id,json) VALUES (?1,?2)",
                &[
                    SqliteValue::from(header.id.clone()),
                    SqliteValue::from(serde_json::to_string(&header)?),
                ],
            ))?;
            insert_entry_jsons(conn, entries.iter().map(entry_io::encode_entry), 0)
        })?;
        Ok(header)
    }

    #[test]
    fn full_save_preserves_untouched_rows_and_migrates_idless_rows_without_field_loss() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("forward-compatible.sqlite");
        let original = message_entry_with_id("first", "original message");
        let legacy = message_entry_with_id("temporary", "legacy message");
        seed_sqlite_history(&path, &[original.clone(), legacy.clone()]).expect("seed session");
        let mut original_json = serde_json::to_value(&original).expect("serialize fixture");
        original_json["producer"] = serde_json::json!({"version": 8});
        original_json["message"]["annotations"] = serde_json::json!(["original note"]);
        let raw = serde_json::to_string_pretty(&original_json).expect("format stored row");
        let mut legacy_json = serde_json::to_value(&legacy).expect("serialize fixture");
        legacy_json
            .as_object_mut()
            .expect("entry object")
            .remove("id");
        legacy_json["message"]["annotations"] = serde_json::json!(["legacy note"]);
        with_write_connection(&path, |conn| {
            for (seq, json) in [
                (1_i64, raw.clone()),
                (2, serde_json::to_string(&legacy_json)?),
            ] {
                map_sqlite_result(conn.execute_sync(
                    "UPDATE pi_session_entries SET json = ?1 WHERE seq = ?2",
                    &[SqliteValue::from(json), SqliteValue::from(seq)],
                ))?;
            }
            Ok(())
        })
        .expect("seed historical rows");
        let legacy_id = futures::executor::block_on(async {
            let (header, mut entries) = load_session(&path).await?;
            let legacy_id = entries[1].base_id().expect("normalized ID").clone();
            let mut next = message_entry_with_id("next", "reply");
            next.base_mut().parent_id = Some(legacy_id.clone());
            entries.push(next);
            save_session(&path, &header, &entries, false).await?;
            let (_, saved) = load_session(&path).await?;
            assert_eq!(saved.len(), 3);
            assert_eq!(saved[1].base_id(), Some(&legacy_id));
            assert_eq!(saved[2].base_id().map(String::as_str), Some("next"));
            Ok::<_, Error>(legacy_id)
        })
        .expect("checkpoint with a new message");
        with_write_connection(&path, |conn| {
            let rows = map_sqlite_result(
                conn.query_sync("SELECT json FROM pi_session_entries ORDER BY seq", &[]),
            )?;
            assert_eq!(row_get_string(&rows[0], 0, "json")?, raw);
            let migrated: serde_json::Value =
                serde_json::from_str(&row_get_string(&rows[1], 0, "json")?)?;
            legacy_json["id"] = serde_json::Value::String(legacy_id);
            assert_eq!(migrated, legacy_json);
            Ok(())
        })
        .expect("preserve original bytes and legacy extension fields");
    }

    #[test]
    fn sqlite_resume_rejects_ambiguous_ids_and_cycles_before_replay() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = message_entry_with_id("root", "first");
        let duplicate = message_entry_with_id("root", "second");
        let mut cyclic = message_entry_with_id("child", "cyclic");
        cyclic.base_mut().parent_id = Some("child".to_string());
        for (name, entry, expected) in [
            ("duplicate", duplicate, "duplicate entry ID"),
            ("cycle", cyclic, "parent graph contains a cycle"),
        ] {
            let path = dir.path().join(format!("{name}.sqlite"));
            seed_sqlite_history(&path, &[root.clone(), entry]).expect("seed raw rows");
            let err = futures::executor::block_on(load_session(&path))
                .expect_err("invalid graph reached replay");
            assert!(err.to_string().contains(expected), "{err}");
        }
    }

    #[test]
    fn sqlite_resume_reports_orphan_and_fences_persistence() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("orphan.sqlite");
        let mut child = message_entry_with_id("child", "recoverable");
        child.base_mut().parent_id = Some("absent".to_string());
        seed_sqlite_history(&path, &[child]).expect("seed orphan");
        futures::executor::block_on(async {
            let (mut session, diagnostics) = crate::session::Session::open_with_diagnostics(
                path.to_str().expect("fixture path"),
            )
            .await?;
            assert_eq!(diagnostics.orphaned_parent_links.len(), 1);
            let orphan = &diagnostics.orphaned_parent_links[0];
            assert_eq!(orphan.entry_id, "child");
            assert_eq!(orphan.missing_parent_id, "absent");
            let err = session.save().await.expect_err("recovery is read-only");
            assert!(
                err.to_string()
                    .contains("PI_SESSION_SOURCE_INTEGRITY_FAILED")
            );
            Ok::<_, Error>(())
        })
        .expect("inspect recoverable SQLite session");
    }

    #[test]
    fn idless_sqlite_history_survives_incremental_append_and_full_rewrite() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("legacy.sqlite");
        let mut legacy = message_entry();
        legacy.base_mut().id = None;
        let header = seed_sqlite_history(&path, &[legacy]).expect("seed legacy row");
        futures::executor::block_on(async {
            let (_, original) = load_session(&path).await?;
            let parent = original[0].base_id().expect("stable legacy ID").clone();
            let mut child = message_entry_with_id("child", "new turn");
            child.base_mut().parent_id = Some(parent.clone());
            append_entries(&path, &header.id, &[child], 1).await?;
            let (_, appended) = load_session(&path).await?;
            assert_eq!(appended.len(), 2);
            assert_eq!(appended[0].base_id(), Some(&parent));
            assert_eq!(appended[1].base().parent_id.as_ref(), Some(&parent));
            save_session(&path, &header, &appended, false).await?;
            let (_, rewritten) = load_session(&path).await?;
            assert_eq!(
                serde_json::to_value(rewritten)?,
                serde_json::to_value(appended)?
            );
            Ok::<_, Error>(())
        })
        .expect("append and checkpoint a legacy SQLite session");
    }

    #[test]
    fn reconciliation_keeps_concurrent_entries_and_only_appends_new_ids() {
        let original = message_entry_with_id("original", "one");
        let concurrent = message_entry_with_id("concurrent", "two");
        let incoming = message_entry_with_id("incoming", "three");
        let reconciled =
            reconcile_entries(vec![original.clone(), concurrent], &[original, incoming])
                .expect("merge stale snapshot");
        assert_eq!(reconciled.appended_start, 2);
        let ids: Vec<_> = reconciled
            .entries
            .iter()
            .map(|entry| entry.base_id().expect("ID").as_str())
            .collect();
        assert_eq!(ids, ["original", "concurrent", "incoming"]);
    }

    #[test]
    fn reconciliation_does_not_treat_equal_length_payloads_as_equal() {
        let original = message_entry_with_id("same", "one");
        let conflicting = message_entry_with_id("same", "two");
        let error = reconcile_entries(vec![original], &[conflicting])
            .err()
            .expect("conflicting ID");
        assert!(error.to_string().contains("conflicting persisted content"));
    }

    #[test]
    fn reconciliation_checks_persisted_ids_even_without_incoming_entries() {
        let original = message_entry_with_id("duplicate", "content");
        let error = reconcile_entries(vec![original.clone(), original], &[])
            .err()
            .expect("persisted duplicate ID");
        assert!(error.to_string().contains("duplicate entry ID"));
    }

    #[test]
    fn idempotent_reconciliation_has_an_empty_append_range() {
        let original = message_entry_with_id("unchanged", "quotes: \"\\\n🙂");
        let reconciled =
            reconcile_entries(vec![original.clone()], &[original]).expect("idempotent replay");
        assert_eq!(reconciled.entries.len(), 1);
        assert_eq!(reconciled.appended_start, 1);
        assert!(reconciled.entries[reconciled.appended_start..].is_empty());
    }

    #[test]
    fn compute_counts_empty() {
        let (count, name) = compute_message_count_and_name(&[]);
        assert_eq!(count, 0);
        assert!(name.is_none());
    }

    #[test]
    fn sqlite_json_write_limit_accepts_exact_cap_and_rejects_cap_plus_one() {
        validate_sqlite_json_length("session entry", MAX_SQLITE_JSON_BYTES)
            .expect("exact SQLite JSON cap must be accepted");
        let error = validate_sqlite_json_length("session entry", MAX_SQLITE_JSON_BYTES + 1)
            .expect_err("SQLite JSON cap plus one must be rejected");
        assert!(error.to_string().contains("exceeds JSON limit"));
    }

    #[test]
    fn compute_counts_messages_only() {
        let entries = vec![message_entry(), message_entry(), message_entry()];
        let (count, name) = compute_message_count_and_name(&entries);
        assert_eq!(count, 3);
        assert!(name.is_none());
    }

    #[test]
    fn compute_counts_session_info_with_name() {
        let entries = vec![
            message_entry(),
            session_info_entry(Some("My Session".to_string())),
            message_entry(),
        ];
        let (count, name) = compute_message_count_and_name(&entries);
        assert_eq!(count, 2);
        assert_eq!(name, Some("My Session".to_string()));
    }

    #[test]
    fn compute_counts_session_info_none_name_ignored() {
        let entries = vec![
            session_info_entry(Some("First".to_string())),
            session_info_entry(None),
            message_entry(),
        ];
        let (count, name) = compute_message_count_and_name(&entries);
        assert_eq!(count, 1);
        // The second SessionInfo has name=None, so it doesn't overwrite.
        assert_eq!(name, Some("First".to_string()));
    }

    #[test]
    fn compute_counts_latest_name_wins() {
        let entries = vec![
            session_info_entry(Some("First".to_string())),
            session_info_entry(Some("Second".to_string())),
        ];
        let (_, name) = compute_message_count_and_name(&entries);
        assert_eq!(name, Some("Second".to_string()));
    }

    // -- Non-message / non-session-info entries are ignored --

    #[test]
    fn compute_counts_ignores_model_change_entries() {
        use crate::session::ModelChangeEntry;
        let entries = vec![
            message_entry(),
            SessionEntry::ModelChange(ModelChangeEntry {
                base: dummy_base(),
                provider: "anthropic".to_string(),
                model_id: "claude-sonnet-4-5".to_string(),
                role: None,
                failover: None,
            }),
            message_entry(),
        ];
        let (count, name) = compute_message_count_and_name(&entries);
        assert_eq!(count, 2);
        assert!(name.is_none());
    }

    #[test]
    fn compute_counts_ignores_label_entries() {
        use crate::session::LabelEntry;
        let entries = vec![
            message_entry(),
            SessionEntry::Label(LabelEntry {
                base: dummy_base(),
                target_id: "some-id".to_string(),
                label: Some("important".to_string()),
            }),
        ];
        let (count, name) = compute_message_count_and_name(&entries);
        assert_eq!(count, 1);
        assert!(name.is_none());
    }

    #[test]
    fn compute_counts_ignores_custom_entries() {
        use crate::session::CustomEntry;
        let entries = vec![
            SessionEntry::Custom(CustomEntry {
                base: dummy_base(),
                custom_type: "my_custom".to_string(),
                data: Some(serde_json::json!({"key": "value"})),
            }),
            message_entry(),
        ];
        let (count, name) = compute_message_count_and_name(&entries);
        assert_eq!(count, 1);
        assert!(name.is_none());
    }

    #[test]
    fn compute_counts_ignores_compaction_entries() {
        use crate::session::CompactionEntry;
        let entries = vec![
            message_entry(),
            SessionEntry::Compaction(CompactionEntry {
                base: dummy_base(),
                summary: "summary text".to_string(),
                first_kept_entry_id: "e1".to_string(),
                tokens_before: 500,
                details: None,
                from_hook: None,
            }),
            message_entry(),
            message_entry(),
        ];
        let (count, name) = compute_message_count_and_name(&entries);
        assert_eq!(count, 3);
        assert!(name.is_none());
    }

    #[test]
    fn compute_counts_mixed_entry_types() {
        use crate::session::{CompactionEntry, CustomEntry, LabelEntry, ModelChangeEntry};
        let entries = vec![
            message_entry(),
            SessionEntry::ModelChange(ModelChangeEntry {
                base: dummy_base(),
                provider: "openai".to_string(),
                model_id: "gpt-4".to_string(),
                role: None,
                failover: None,
            }),
            session_info_entry(Some("Named".to_string())),
            SessionEntry::Label(LabelEntry {
                base: dummy_base(),
                target_id: "t1".to_string(),
                label: None,
            }),
            message_entry(),
            SessionEntry::Compaction(CompactionEntry {
                base: dummy_base(),
                summary: "s".to_string(),
                first_kept_entry_id: "e1".to_string(),
                tokens_before: 100,
                details: None,
                from_hook: None,
            }),
            SessionEntry::Custom(CustomEntry {
                base: dummy_base(),
                custom_type: "ct".to_string(),
                data: None,
            }),
            message_entry(),
        ];
        let (count, name) = compute_message_count_and_name(&entries);
        assert_eq!(count, 3);
        assert_eq!(name, Some("Named".to_string()));
    }

    // -- map_sqlite_result tests --

    #[test]
    fn map_sqlite_result_ok() {
        let result = map_sqlite_result::<i32>(Ok(42));
        assert_eq!(result.unwrap(), 42);
    }

    #[test]
    fn map_sqlite_result_err() {
        let result = map_sqlite_result::<i32>(Err(SqliteError::NoSuchTable {
            name: "pi_probe_table".to_string(),
        }));
        let err = result.unwrap_err();
        match err {
            Error::Session(message) => {
                assert!(message.contains("SQLite session error"));
            }
            other => unreachable!("Unexpected error: {:?}", other),
        }
    }

    // -- SqliteSessionMeta struct --

    #[test]
    fn sqlite_session_meta_fields() {
        let meta = SqliteSessionMeta {
            header: SessionHeader {
                id: "test-session".to_string(),
                ..SessionHeader::default()
            },
            cwd: "/workspace".to_string(),
            message_count: 42,
            name: Some("My Session".to_string()),
        };
        assert_eq!(meta.header.id, "test-session");
        assert_eq!(meta.message_count, 42);
        assert_eq!(meta.name.as_deref(), Some("My Session"));
    }

    #[test]
    fn sqlite_session_meta_no_name() {
        let meta = SqliteSessionMeta {
            header: SessionHeader::default(),
            cwd: "/workspace".to_string(),
            message_count: 0,
            name: None,
        };
        assert_eq!(meta.message_count, 0);
        assert!(meta.name.is_none());
    }

    // -- compute_message_count_and_name: large input --

    #[test]
    fn compute_counts_large_message_set() {
        let entries: Vec<SessionEntry> = (0..1000).map(|_| message_entry()).collect();
        let (count, name) = compute_message_count_and_name(&entries);
        assert_eq!(count, 1000);
        assert!(name.is_none());
    }

    // -- compute_message_count_and_name: name then messages only --

    #[test]
    fn compute_counts_name_set_early_persists() {
        let entries = vec![
            session_info_entry(Some("Early Name".to_string())),
            message_entry(),
            message_entry(),
            message_entry(),
        ];
        let (count, name) = compute_message_count_and_name(&entries);
        assert_eq!(count, 3);
        assert_eq!(name, Some("Early Name".to_string()));
    }

    // -- compute_message_count_and_name: branch summary entry --

    #[test]
    fn compute_counts_ignores_branch_summary() {
        use crate::session::BranchSummaryEntry;
        let entries = vec![
            message_entry(),
            SessionEntry::BranchSummary(BranchSummaryEntry {
                base: dummy_base(),
                from_id: "parent-id".to_string(),
                summary: "branch summary".to_string(),
                details: None,
                from_hook: None,
            }),
        ];
        let (count, name) = compute_message_count_and_name(&entries);
        assert_eq!(count, 1);
        assert!(name.is_none());
    }

    // -- compute_message_count_and_name: thinking level change --

    #[test]
    fn compute_counts_ignores_thinking_level_change() {
        use crate::session::ThinkingLevelChangeEntry;
        let entries = vec![
            SessionEntry::ThinkingLevelChange(ThinkingLevelChangeEntry {
                base: dummy_base(),
                thinking_level: "high".to_string(),
            }),
            message_entry(),
        ];
        let (count, name) = compute_message_count_and_name(&entries);
        assert_eq!(count, 1);
        assert!(name.is_none());
    }

    #[test]
    fn save_session_rejects_semantically_invalid_header() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("invalid.sqlite");
        let header = SessionHeader {
            r#type: "note".to_string(),
            ..SessionHeader::default()
        };

        let err =
            futures::executor::block_on(async { save_session(&path, &header, &[], true).await })
                .expect_err("invalid header should fail");
        let message = err.to_string();
        assert!(
            message.contains("Invalid session header"),
            "expected invalid session header error, got {message}"
        );
    }

    #[test]
    fn load_session_meta_rejects_semantically_invalid_header() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("invalid.sqlite");
        let header = SessionHeader {
            id: "sqlite-test".to_string(),
            ..SessionHeader::default()
        };

        futures::executor::block_on(async { save_session(&path, &header, &[], true).await })
            .expect("save sqlite session");

        let invalid_header = SessionHeader {
            r#type: "note".to_string(),
            ..header
        };
        let invalid_json =
            serde_json::to_string(&invalid_header).expect("serialize invalid session header");
        with_write_connection(&path, |conn| {
            map_sqlite_result(conn.execute_sync(
                "UPDATE pi_session_header SET json = ?1",
                &[SqliteValue::from(invalid_json)],
            ))
        })
        .expect("corrupt sqlite header row");

        let err = futures::executor::block_on(async { load_session_meta(&path).await })
            .expect_err("invalid header should fail");
        let message = err.to_string();
        assert!(
            message.contains("Invalid session header"),
            "expected invalid session header error, got {message}"
        );
    }

    #[test]
    fn load_session_meta_falls_back_to_entries_when_name_row_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("missing-name-row.sqlite");
        let header = SessionHeader {
            id: "sqlite-name-fallback".to_string(),
            ..SessionHeader::default()
        };
        let entries = vec![
            session_info_entry(Some("Recovered Name".to_string())),
            message_entry(),
            message_entry(),
        ];

        futures::executor::block_on(async { save_session(&path, &header, &entries, true).await })
            .expect("save sqlite session");

        with_write_connection(&path, |conn| {
            map_sqlite_result(conn.execute_sync(
                "DELETE FROM pi_session_meta WHERE key IN (?1,?2)",
                &[SqliteValue::from("name"), SqliteValue::from("name_json")],
            ))
        })
        .expect("remove both cached name representations");

        let meta = futures::executor::block_on(async { load_session_meta(&path).await })
            .expect("load sqlite meta");
        assert_eq!(meta.message_count, 2);
        assert_eq!(meta.name.as_deref(), Some("Recovered Name"));
    }

    #[test]
    fn typed_name_cache_preserves_absence_empty_and_unicode_names() {
        for name in [None, Some(String::new()), Some("音声 review".to_string())] {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("typed-name.sqlite");
            let header = SessionHeader {
                id: "typed-name-cache".to_string(),
                ..SessionHeader::default()
            };
            let entries = vec![message_entry(), session_info_entry(name.clone())];
            futures::executor::block_on(save_session(&path, &header, &entries, true))
                .expect("save name cache");
            with_write_connection(&path, |conn| {
                let rows = map_sqlite_result(conn.query_sync(
                    "SELECT value FROM pi_session_meta WHERE key = 'name_json'",
                    &[],
                ))?;
                assert_eq!(rows.len(), 1);
                assert_eq!(
                    row_get_string(&rows[0], 0, "value")?,
                    serde_json::to_string(&name)?
                );
                // A metadata lookup is not an integrity audit. Corrupt entry
                // bytes prove that it does not read/hydrate the conversation.
                map_sqlite_result(conn.execute_sync(
                    "UPDATE pi_session_entries SET json = ?1 WHERE seq = 1",
                    &[SqliteValue::from("{")],
                ))?;
                Ok(())
            })
            .expect("inspect cache and poison history");
            let meta =
                futures::executor::block_on(load_session_meta(&path)).expect("metadata-only read");
            assert_eq!(meta.name, name);
            assert_eq!(meta.message_count, 1);
            assert_eq!(
                load_session_header(&path).expect("header-only read").id,
                header.id
            );
            futures::executor::block_on(load_session(&path))
                .expect_err("full load must still detect corrupt history");
        }
    }

    #[test]
    fn unnamed_session_listing_does_not_read_attachment_blobs() {
        use crate::model::{ContentBlock, ImageContent};
        use base64::Engine as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("media-listing.sqlite");
        let header = SessionHeader {
            id: "media-listing".to_string(),
            ..SessionHeader::default()
        };
        let entry = SessionEntry::Message(MessageEntry {
            base: dummy_base(),
            message: SessionMessage::User {
                content: UserContent::Blocks(vec![ContentBlock::Image(ImageContent {
                    data: base64::engine::general_purpose::STANDARD.encode(vec![1u8; 65 * 1024]),
                    mime_type: "image/png".to_string(),
                })]),
                timestamp: None,
            },
        });
        let mut source = crate::session::Session::in_memory();
        source.header = header.clone();
        source.entries.push(entry);
        crate::session_workdir::attach_session_workdir(&mut source, dir.path())
            .expect("attach metadata fixture");
        futures::executor::block_on(save_session(&path, &header, &source.entries, true))
            .expect("save large attachment");
        with_write_connection(&path, |conn| {
            // Keep the same byte count so only payload verification, not a
            // superficial length check, can catch this corruption.
            map_sqlite_result(conn.execute_sync(
                "UPDATE pi_session_blobs SET data = ?1",
                &[SqliteValue::from(vec![2u8; 65 * 1024])],
            ))
        })
        .expect("poison blob payload");
        let meta = futures::executor::block_on(load_session_meta(&path))
            .expect("listing must not hydrate attachments");
        assert_eq!(meta.message_count, 1);
        assert!(meta.name.is_none());
        with_write_connection(&path, |conn| {
            map_sqlite_result(
                conn.execute_raw("DELETE FROM pi_session_meta WHERE key='workdir_binding_json'"),
            )
        })
        .expect("emulate metadata written before workspace bindings were cached");
        let legacy_meta = futures::executor::block_on(load_session_meta(&path))
            .expect("legacy workspace scan must not hydrate attachment blobs");
        assert_eq!(
            legacy_meta.cwd,
            dir.path()
                .canonicalize()
                .expect("canonical")
                .display()
                .to_string()
        );
        assert_eq!(legacy_meta.header.cwd, header.cwd);
        assert_eq!(legacy_meta.message_count, 1);
        with_write_connection(&path, |conn| {
            map_sqlite_result(conn.execute_raw("DROP TABLE pi_session_meta"))
        })
        .expect("emulate a session without any metadata cache");
        let uncached_meta = futures::executor::block_on(load_session_meta(&path))
            .expect("count, name and workspace discovery must not open media blobs");
        assert_eq!(uncached_meta.cwd, legacy_meta.cwd);
        assert_eq!(uncached_meta.message_count, 1);
        assert_eq!(uncached_meta.name, None);
        let error = futures::executor::block_on(load_session(&path))
            .expect_err("opening the session verifies the attachment");
        assert!(error.to_string().contains("PI_SESSION_ATTACHMENT_INVALID"));
    }

    #[test]
    fn legacy_plain_name_rows_are_never_interpreted_as_json() {
        for name in ["null", "\"literal quotes\"", "{not JSON}", ""] {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("legacy-name.sqlite");
            let header = SessionHeader {
                id: "legacy-name".to_string(),
                ..SessionHeader::default()
            };
            let entries = vec![message_entry(), session_info_entry(Some(name.to_string()))];
            futures::executor::block_on(save_session(&path, &header, &entries, true))
                .expect("seed legacy name fixture");
            with_write_connection(&path, |conn| {
                map_sqlite_result(
                    conn.execute_raw("DELETE FROM pi_session_meta WHERE key = 'name_json'"),
                )
            })
            .expect("leave the legacy plain-text name row");
            let meta =
                futures::executor::block_on(load_session_meta(&path)).expect("legacy metadata");
            assert_eq!(meta.name.as_deref(), Some(name));
            assert_eq!(meta.message_count, 1);
        }
    }

    #[test]
    fn append_refreshes_the_typed_name_cache_in_the_same_transaction() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rename-cache.sqlite");
        let header = SessionHeader {
            id: "rename-cache".to_string(),
            ..SessionHeader::default()
        };
        futures::executor::block_on(async {
            save_session(&path, &header, &[message_entry()], true).await?;
            for (index, name) in ["named", "", "latest"].into_iter().enumerate() {
                append_entries(
                    &path,
                    &header.id,
                    &[session_info_entry(Some(name.to_string()))],
                    index + 1,
                )
                .await?;
                let meta = load_session_meta(&path).await?;
                assert_eq!(meta.name.as_deref(), Some(name));
                assert_eq!(meta.message_count, 1);
            }
            Ok::<_, Error>(())
        })
        .expect("renaming through incremental persistence");
    }

    #[test]
    fn invalid_count_cache_still_falls_back_without_losing_an_empty_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("count-fallback.sqlite");
        let header = SessionHeader {
            id: "count-fallback".to_string(),
            ..SessionHeader::default()
        };
        let entries = vec![message_entry(), session_info_entry(Some(String::new()))];
        futures::executor::block_on(save_session(&path, &header, &entries, true))
            .expect("seed count fallback");
        with_write_connection(&path, |conn| {
            map_sqlite_result(conn.execute_raw(
                "UPDATE pi_session_meta SET value = 'not-a-count' WHERE key = 'message_count'",
            ))
        })
        .expect("invalidate count cache");
        let meta = futures::executor::block_on(load_session_meta(&path))
            .expect("recompute count from history");
        assert_eq!(meta.message_count, 1);
        assert_eq!(meta.name.as_deref(), Some(""));
    }

    #[test]
    fn malformed_typed_name_cache_fails_with_redacted_diagnostics() {
        const SECRET: &str = "PRIVATE_NAME_METADATA_DO_NOT_ECHO";
        for value in [
            format!("{{\"secret\":\"{SECRET}\","),
            format!("{{\"secret\":\"{SECRET}\"}}"),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("invalid-name-cache.sqlite");
            let header = SessionHeader {
                id: "invalid-name-cache".to_string(),
                ..SessionHeader::default()
            };
            futures::executor::block_on(save_session(&path, &header, &[], true))
                .expect("seed metadata");
            with_write_connection(&path, |conn| {
                map_sqlite_result(conn.execute_sync(
                    "UPDATE pi_session_meta SET value = ?1 WHERE key = 'name_json'",
                    &[SqliteValue::from(value.clone())],
                ))
            })
            .expect("poison name metadata");
            let error = futures::executor::block_on(load_session_meta(&path))
                .expect_err("invalid typed name is not an unnamed session");
            let diagnostic = error.to_string();
            assert!(diagnostic.contains("session name metadata"));
            assert!(diagnostic.contains("sha256="));
            assert!(!diagnostic.contains(SECRET));
            futures::executor::block_on(load_session(&path))
                .expect("metadata corruption does not alter the actual conversation");
        }
    }

    #[test]
    fn load_session_meta_falls_back_when_meta_table_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("missing-meta-table.sqlite");
        let header = SessionHeader {
            id: "sqlite-missing-meta".to_string(),
            ..SessionHeader::default()
        };
        let entries = vec![
            session_info_entry(Some("Recovered From Entries".to_string())),
            message_entry(),
        ];

        futures::executor::block_on(async { save_session(&path, &header, &entries, true).await })
            .expect("save sqlite session");

        with_write_connection(&path, |conn| {
            map_sqlite_result(conn.execute_raw("DROP TABLE pi_session_meta"))
        })
        .expect("drop sqlite meta table");

        let meta = futures::executor::block_on(async { load_session_meta(&path).await })
            .expect("load sqlite meta");
        assert_eq!(meta.message_count, 1);
        assert_eq!(meta.name.as_deref(), Some("Recovered From Entries"));
    }

    #[test]
    fn load_session_meta_rejects_invalid_meta_table_schema() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("invalid-meta-schema.sqlite");
        let header = SessionHeader {
            id: "sqlite-invalid-meta-schema".to_string(),
            ..SessionHeader::default()
        };

        futures::executor::block_on(async {
            save_session(&path, &header, &[message_entry()], true).await
        })
        .expect("save sqlite session");

        with_write_connection(&path, |conn| {
            map_sqlite_result(conn.execute_raw("DROP TABLE pi_session_meta"))?;
            map_sqlite_result(
                conn.execute_raw("CREATE TABLE pi_session_meta (key TEXT PRIMARY KEY)"),
            )
        })
        .expect("rebuild invalid sqlite meta table");

        let err = futures::executor::block_on(async { load_session_meta(&path).await })
            .expect_err("invalid meta schema should fail");
        let message = err.to_string();
        assert!(
            message.contains("SQLite session meta query failed"),
            "expected meta query error, got {message}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn load_paths_accept_read_only_sqlite_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("readonly.sqlite");
        let header = SessionHeader {
            id: "sqlite-readonly".to_string(),
            ..SessionHeader::default()
        };
        let entries = vec![
            session_info_entry(Some("Read Only".to_string())),
            message_entry(),
        ];

        futures::executor::block_on(async { save_session(&path, &header, &entries, true).await })
            .expect("save sqlite session");

        // Retained intentionally: this verifies that read-only load paths need
        // read permission only and never attempt to mutate the database.
        let mut mode_guard = UnixModeGuard::apply(&path, 0o444);

        let (loaded_header, loaded_entries) =
            futures::executor::block_on(async { load_session(&path).await })
                .expect("load readonly sqlite session");
        let meta = futures::executor::block_on(async { load_session_meta(&path).await })
            .expect("load readonly sqlite meta");

        assert_eq!(loaded_header.id, header.id);
        assert_eq!(loaded_entries.len(), entries.len());
        assert_eq!(meta.header.id, header.id);
        assert_eq!(meta.message_count, 1);
        assert_eq!(meta.name.as_deref(), Some("Read Only"));
        mode_guard.restore();
    }

    #[cfg(unix)]
    #[test]
    fn save_session_rejects_read_only_sqlite_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("readonly-save.sqlite");
        let original_header = SessionHeader {
            id: "sqlite-readonly-save".to_string(),
            ..SessionHeader::default()
        };
        let original_entries = vec![message_entry()];

        futures::executor::block_on(async {
            save_session(&path, &original_header, &original_entries, true).await
        })
        .expect("seed sqlite session");

        let mut mode_guard = UnixModeGuard::apply(&path, 0o444);
        let replacement_header = SessionHeader {
            id: "sqlite-replacement".to_string(),
            ..SessionHeader::default()
        };
        let result = futures::executor::block_on(async {
            save_session(
                &path,
                &replacement_header,
                &[message_entry(), message_entry()],
                true,
            )
            .await
        });
        mode_guard.restore();

        let error = result.expect_err("saving a mode-0444 SQLite session must fail");
        assert_permission_denied(&error);

        let (loaded_header, loaded_entries) =
            futures::executor::block_on(async { load_session(&path).await })
                .expect("reload original sqlite session");
        assert_eq!(loaded_header.id, original_header.id);
        assert_eq!(loaded_entries.len(), original_entries.len());
    }

    #[cfg(unix)]
    #[test]
    fn fresh_eyes_sqlite_save_rejects_unwritable_preexisting_sidecars_before_mutation() {
        for (suffix, sentinel) in [
            ("-wal", b"wal-sentinel".as_slice()),
            ("-shm", b"shm-sentinel".as_slice()),
            ("-journal", b"journal-sentinel".as_slice()),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("guarded-sidecars.sqlite");
            let original_header = SessionHeader {
                id: format!("sqlite-sidecar-original-{suffix}"),
                ..SessionHeader::default()
            };
            futures::executor::block_on(async {
                save_session(&path, &original_header, &[message_entry()], true).await
            })
            .expect("seed sqlite session");
            let original_database = std::fs::read(&path).expect("read original database");
            let sidecar = append_sidecar_suffix(&path, suffix);
            std::fs::write(&sidecar, sentinel).expect("write guarded sidecar");
            let mut mode_guard = UnixModeGuard::apply(&sidecar, 0o466);
            let replacement_header = SessionHeader {
                id: format!("must-not-persist-{suffix}"),
                ..SessionHeader::default()
            };

            let result = futures::executor::block_on(async {
                save_session(
                    &path,
                    &replacement_header,
                    &[message_entry(), message_entry()],
                    true,
                )
                .await
            });
            let database_after = std::fs::read(&path).expect("read database after denial");
            let sidecar_after = std::fs::read(&sidecar).expect("read sidecar after denial");
            mode_guard.restore();

            let error = result.expect_err("selected owner class must deny sidecar mutation");
            assert_permission_denied(&error);
            assert!(
                error.to_string().contains(suffix),
                "denial must identify intended {suffix} sidecar: {error}"
            );
            assert_eq!(
                database_after, original_database,
                "database changed for {suffix}"
            );
            assert_eq!(sidecar_after, sentinel, "sidecar changed for {suffix}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn save_rejects_terminal_sqlite_symlink_without_changing_target() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("target.sqlite");
        let original_header = SessionHeader {
            id: "sqlite-symlink-target".to_string(),
            ..SessionHeader::default()
        };
        futures::executor::block_on(async {
            save_session(&target, &original_header, &[message_entry()], true).await
        })
        .expect("seed SQLite target");
        let original_database = std::fs::read(&target).expect("read SQLite target");
        let link = dir.path().join("linked.sqlite");
        symlink(&target, &link).expect("create SQLite symlink");

        let replacement_header = SessionHeader {
            id: "must-not-follow-main-symlink".to_string(),
            ..SessionHeader::default()
        };
        let result = futures::executor::block_on(async {
            save_session(
                &link,
                &replacement_header,
                &[message_entry(), message_entry()],
                true,
            )
            .await
        });

        let error = result.expect_err("SQLite persistence must reject a terminal symlink");
        assert!(
            matches!(&error, Error::Io(io_error) if io_error.kind() == std::io::ErrorKind::InvalidData),
            "expected typed InvalidData error, got {error}"
        );
        assert!(
            std::fs::symlink_metadata(&link)
                .expect("SQLite link metadata")
                .file_type()
                .is_symlink(),
            "rejected save must preserve the SQLite symlink"
        );
        assert_eq!(
            std::fs::read(&target).expect("read preserved SQLite target"),
            original_database,
            "rejected main-artifact symlink changed the target database"
        );
    }

    #[cfg(unix)]
    #[test]
    fn fresh_eyes_sqlite_save_rejects_sidecar_symlinks_without_touching_targets() {
        use std::os::unix::fs::symlink;

        for suffix in ["-wal", "-shm", "-journal"] {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("sidecar-link.sqlite");
            let original_header = SessionHeader {
                id: format!("sqlite-sidecar-link-{suffix}"),
                ..SessionHeader::default()
            };
            futures::executor::block_on(async {
                save_session(&path, &original_header, &[message_entry()], true).await
            })
            .expect("seed SQLite session");
            let original_database = std::fs::read(&path).expect("read SQLite database");

            let external_target = dir.path().join(format!("external{suffix}"));
            let sentinel = format!("external target for {suffix}");
            std::fs::write(&external_target, sentinel.as_bytes()).expect("write external target");
            let sidecar = append_sidecar_suffix(&path, suffix);
            // fsqlite persists WAL/SHM sidecars after close; replace any real
            // sidecar with the symlink under test.
            if std::fs::symlink_metadata(&sidecar).is_ok() {
                std::fs::remove_file(&sidecar).expect("remove persisted sidecar fixture");
            }
            symlink(&external_target, &sidecar).expect("create SQLite sidecar symlink");

            let replacement_header = SessionHeader {
                id: format!("must-not-follow-{suffix}"),
                ..SessionHeader::default()
            };
            let result = futures::executor::block_on(async {
                save_session(
                    &path,
                    &replacement_header,
                    &[message_entry(), message_entry()],
                    true,
                )
                .await
            });

            let error = result.expect_err("SQLite persistence must reject sidecar symlinks");
            assert!(
                matches!(&error, Error::Io(io_error) if io_error.kind() == std::io::ErrorKind::InvalidData),
                "expected typed InvalidData for {suffix}, got {error}"
            );
            assert!(
                std::fs::symlink_metadata(&sidecar)
                    .expect("sidecar link metadata")
                    .file_type()
                    .is_symlink(),
                "rejected save must preserve {suffix} symlink"
            );
            assert_eq!(
                std::fs::read(&external_target).expect("read external target"),
                sentinel.as_bytes(),
                "rejected {suffix} symlink changed its external target"
            );
            assert_eq!(
                std::fs::read(&path).expect("read preserved SQLite database"),
                original_database,
                "rejected {suffix} symlink changed the primary database"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn readonly_open_accepts_readable_existing_wal_and_shm() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("readonly-shm.sqlite");
        let header = SessionHeader {
            id: "sqlite-readonly-shm".to_string(),
            ..SessionHeader::default()
        };
        futures::executor::block_on(async {
            save_session(&path, &header, &[message_entry()], true).await
        })
        .expect("seed sqlite session");

        // fsqlite's WAL and SHM sidecars persist after a checkpointing close,
        // so the seeded session already has both on disk.
        let wal_path = append_sidecar_suffix(&path, "-wal");
        let shm_path = append_sidecar_suffix(&path, "-shm");
        assert!(wal_path.exists(), "WAL sidecar must persist after close");
        assert!(shm_path.exists(), "SHM sidecar must persist after close");
        let mut wal_mode_guard = UnixModeGuard::apply(&wal_path, 0o400);
        let mut shm_mode_guard = UnixModeGuard::apply(&shm_path, 0o400);
        let result = futures::executor::block_on(async { load_session(&path).await });
        wal_mode_guard.restore();
        shm_mode_guard.restore();

        let (loaded_header, loaded_entries) =
            result.expect("readable existing WAL and SHM must support a read-only open");
        assert_eq!(loaded_header.id, header.id);
        assert_eq!(loaded_entries.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn readonly_snapshot_refuses_active_writer_then_loads_after_release() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.sqlite");
        let header = SessionHeader::default();
        let entries = [message_entry()];
        futures::executor::block_on(save_session(&path, &header, &entries, true)).unwrap();
        let _wal_mode = UnixModeGuard::apply(&append_sidecar_suffix(&path, "-wal"), 0o400);

        let writer = crate::session::lock_session_persistence(&path).unwrap();
        for error in [
            load_session_header(&path).unwrap_err(),
            futures::executor::block_on(load_session_meta(&path)).unwrap_err(),
            futures::executor::block_on(load_session(&path)).unwrap_err(),
        ] {
            assert!(
                error
                    .to_string()
                    .contains("Cannot acquire read lock for SQLite snapshot")
            );
        }
        drop(writer);
        let (loaded, history) = futures::executor::block_on(load_session(&path)).unwrap();
        assert_eq!(loaded.id, header.id);
        assert_eq!(
            serde_json::to_value(history).unwrap(),
            serde_json::to_value(entries).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn readonly_snapshot_rejects_wal_family_changes_after_copy() {
        for change in ["rewrite", "replace", "remove", "create", "checkpoint"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("db");
            let target = dir.path().join("copy");
            let wal = append_sidecar_suffix(&path, "-wal");
            let journal = append_sidecar_suffix(&path, "-journal");
            std::fs::write(&path, b"main").unwrap();
            std::fs::write(&wal, b"frames").unwrap();
            let sources = snapshot_sources(&path, &target).unwrap();
            copy_sqlite_snapshot(&path, &target).unwrap();
            verify_sqlite_snapshot(&sources).unwrap();
            assert!(!crate::session::session_persistence_lock_path(&path).exists());

            match change {
                "rewrite" => {
                    std::fs::write(&wal, b"FRAMES").unwrap();
                    // Even with stamps freshly observed after the same-size
                    // rewrite, the earlier private bytes cannot pass validation.
                    let same_stamps = snapshot_sources(&path, &target).unwrap();
                    assert!(verify_sqlite_snapshot(&same_stamps).is_err());
                }
                "replace" => {
                    let replacement = dir.path().join("replacement");
                    std::fs::write(&replacement, b"frames").unwrap();
                    std::fs::rename(replacement, &wal).unwrap();
                }
                "remove" => std::fs::remove_file(&wal).unwrap(),
                "create" => std::fs::write(&journal, b"undo").unwrap(),
                "checkpoint" => {
                    std::fs::write(&path, b"next").unwrap();
                    std::fs::write(&wal, b"").unwrap();
                }
                _ => unreachable!(),
            }
            assert!(verify_sqlite_snapshot(&sources).is_err(), "{change}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn readonly_open_requires_writable_parent_unless_all_sidecars_exist() {
        for missing_suffix in ["-wal", "-shm", "-fsqlite-ns-gate", "-fsqlite-ns-use"] {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("readonly-incomplete-sidecars.sqlite");
            let header = SessionHeader {
                id: format!("sqlite-readonly-incomplete-{missing_suffix}"),
                ..SessionHeader::default()
            };
            futures::executor::block_on(async {
                save_session(&path, &header, &[message_entry()], true).await
            })
            .expect("seed sqlite session");
            // fsqlite persists its full sidecar family after close; removing
            // one simulates a database copied without every sidecar, which
            // forces the read-only open to recreate it in the parent.
            let missing_path = append_sidecar_suffix(&path, missing_suffix);
            assert!(
                missing_path.exists(),
                "seeded session must have the {missing_suffix} sidecar"
            );
            std::fs::remove_file(&missing_path).expect("remove sidecar fixture");

            let mut mode_guard = UnixModeGuard::apply(dir.path(), 0o577);
            let result = futures::executor::block_on(async { load_session(&path).await });
            mode_guard.restore();

            let error =
                result.expect_err("an absent runtime sidecar requires a writable parent directory");
            assert_permission_denied(&error);
            assert!(path.exists(), "denied open must preserve the database");
        }
    }

    #[cfg(unix)]
    #[test]
    fn readonly_rollback_journal_database_does_not_require_writable_parent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("readonly-rollback.sqlite");
        let header = SessionHeader {
            id: "sqlite-readonly-rollback".to_string(),
            ..SessionHeader::default()
        };
        futures::executor::block_on(async {
            save_session(&path, &header, &[message_entry()], true).await
        })
        .expect("seed SQLite session");
        with_write_connection(&path, |conn| {
            map_sqlite_result(conn.execute_raw("PRAGMA journal_mode = DELETE;"))
        })
        .expect("switch fixture to rollback-journal mode");
        assert!(
            !sqlite_database_uses_wal(&path).expect("inspect SQLite header"),
            "fixture must advertise rollback-journal mode in its database header"
        );

        let mut mode_guard = UnixModeGuard::apply(dir.path(), 0o577);
        let result = futures::executor::block_on(async { load_session(&path).await });
        mode_guard.restore();

        let (loaded_header, loaded_entries) =
            result.expect("rollback-journal read-only open must not create WAL sidecars");
        assert_eq!(loaded_header.id, header.id);
        assert_eq!(loaded_entries.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn readonly_rollback_archive_loads_without_sidecars_or_directory_writes() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.sqlite");
        let header = SessionHeader {
            id: "sqlite-readonly-archive".to_string(),
            ..SessionHeader::default()
        };
        let entries = vec![
            session_info_entry(Some("Read-only archive".to_string())),
            message_entry(),
        ];
        futures::executor::block_on(save_session(&source, &header, &entries, true))
            .expect("seed SQLite session");
        with_write_connection(&source, |conn| {
            map_sqlite_result(conn.execute_raw("PRAGMA journal_mode = DELETE;"))
        })
        .expect("checkpoint fixture in rollback-journal mode");

        let archive_dir = dir.path().join("archive");
        std::fs::create_dir(&archive_dir).expect("create archive directory");
        let archive = archive_dir.join("session.sqlite");
        std::fs::copy(&source, &archive).expect("copy only the database into the archive");
        assert!(!sqlite_database_uses_wal(&archive).expect("archive journal mode"));
        let original_bytes = std::fs::read(&archive).expect("archive database bytes");
        let _file_mode = UnixModeGuard::apply(&archive, 0o400);
        let _directory_mode = UnixModeGuard::apply(&archive_dir, 0o500);
        assert_eq!(
            crate::session::ensure_session_parent_writable(&archive)
                .expect_err("archive directory must deny writes even under UID 0")
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );

        let loaded_header = load_session_header(&archive).expect("read archive header");
        let (session_header, loaded_entries) =
            futures::executor::block_on(load_session(&archive)).expect("read archive session");
        let meta = futures::executor::block_on(load_session_meta(&archive))
            .expect("read archive discovery metadata");
        assert_eq!(loaded_header.id, header.id);
        assert_eq!(session_header.id, header.id);
        assert_eq!(
            serde_json::to_value(&loaded_entries).expect("loaded entries"),
            serde_json::to_value(&entries).expect("source entries")
        );
        assert_eq!(meta.header.id, header.id);
        assert_eq!(meta.message_count, 1);
        assert_eq!(meta.name.as_deref(), Some("Read-only archive"));

        run_on_sqlite_thread(|| {
            let conn = open_sqlite_connection_read_only(&archive)?;
            assert!(matches!(
                conn.execute_raw("DELETE FROM pi_session_entries;"),
                Err(SqliteError::ReadOnly)
            ));
            Ok(())
        })
        .expect("archive connection must remain read-only");
        assert_eq!(
            std::fs::read(&archive).expect("preserved archive"),
            original_bytes
        );
        assert_eq!(
            std::fs::metadata(&archive)
                .expect("archive mode")
                .permissions()
                .mode()
                & 0o777,
            0o400
        );
        assert_eq!(
            std::fs::metadata(&archive_dir)
                .expect("archive directory mode")
                .permissions()
                .mode()
                & 0o777,
            0o500
        );
        let files = std::fs::read_dir(&archive_dir)
            .expect("archive directory")
            .map(|entry| entry.expect("archive entry").file_name())
            .collect::<Vec<_>>();
        assert_eq!(files, vec![std::ffi::OsString::from("session.sqlite")]);
    }

    #[cfg(unix)]
    #[test]
    fn readonly_rollback_archive_refuses_malformed_recovery_journal_without_mutation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.sqlite");
        let header = SessionHeader {
            id: "sqlite-readonly-archive-journal".to_string(),
            ..SessionHeader::default()
        };
        futures::executor::block_on(save_session(&source, &header, &[message_entry()], true))
            .expect("seed SQLite session");
        with_write_connection(&source, |conn| {
            map_sqlite_result(conn.execute_raw("PRAGMA journal_mode = DELETE;"))
        })
        .expect("checkpoint fixture in rollback-journal mode");

        let archive_dir = dir.path().join("archive");
        std::fs::create_dir(&archive_dir).expect("create archive directory");
        let archive = archive_dir.join("session.sqlite");
        std::fs::copy(&source, &archive).expect("copy archived database");
        let original_bytes = std::fs::read(&archive).expect("archive database bytes");
        let journal = append_sidecar_suffix(&archive, "-journal");
        let journal_bytes = [0xd9, 0xd5, 0x05];
        std::fs::write(&journal, journal_bytes).expect("write interrupted journal magic");
        let _file_mode = UnixModeGuard::apply(&archive, 0o400);
        let _journal_mode = UnixModeGuard::apply(&journal, 0o400);
        let _directory_mode = UnixModeGuard::apply(&archive_dir, 0o500);

        let error = futures::executor::block_on(load_session(&archive))
            .expect_err("a read-only archive must not ignore a malformed recovery journal");
        assert!(
            error.to_string().contains("rollback journal"),
            "expected the native journal validation error, got {error}"
        );
        assert_eq!(
            std::fs::read(&archive).expect("preserved archive"),
            original_bytes
        );
        assert_eq!(
            std::fs::read(&journal).expect("preserved journal"),
            journal_bytes
        );
        assert_eq!(
            std::fs::read_dir(&archive_dir)
                .expect("archive directory")
                .count(),
            2,
            "refused read must not create runtime companions or a persistence lock"
        );
    }

    #[cfg(unix)]
    #[test]
    fn readonly_snapshot_retains_rollback_journal_validation_without_source_mutation() {
        use std::os::unix::fs::PermissionsExt as _;

        for malformed in [false, true] {
            let dir = tempfile::tempdir().expect("tempdir");
            let source = dir.path().join("source.sqlite");
            let header = SessionHeader {
                id: "sqlite-readonly-snapshot-journal".to_string(),
                ..SessionHeader::default()
            };
            futures::executor::block_on(save_session(&source, &header, &[message_entry()], true))
                .expect("seed SQLite session");
            with_write_connection(&source, |conn| {
                map_sqlite_result(conn.execute_raw("PRAGMA journal_mode = DELETE;"))
            })
            .expect("checkpoint fixture in rollback-journal mode");

            let archive_dir = dir.path().join("archive");
            std::fs::create_dir(&archive_dir).expect("create archive directory");
            let archive = archive_dir.join("session.sqlite");
            std::fs::copy(&source, &archive).expect("copy archived database");
            assert!(!sqlite_database_uses_wal(&archive).unwrap());
            // A retained read-only WAL companion selects the private-copy
            // path even when the database itself is in rollback mode.
            let wal = append_sidecar_suffix(&archive, "-wal");
            std::fs::write(&wal, []).expect("retained empty WAL");
            let journal = append_sidecar_suffix(&archive, "-journal");
            let journal_bytes = if malformed {
                vec![0xd9, 0xd5, 0x05]
            } else {
                vec![0; 28]
            };
            std::fs::write(&journal, &journal_bytes).expect("rollback journal");
            let _database_mode = UnixModeGuard::apply(&archive, 0o400);
            let _wal_mode = UnixModeGuard::apply(&wal, 0o400);
            let _journal_mode = UnixModeGuard::apply(&journal, 0o400);
            let _directory_mode = UnixModeGuard::apply(&archive_dir, 0o500);
            assert!(opened_sidecar_is_read_only(&archive).unwrap());
            let original_files = [&archive, &wal, &journal].map(|path| {
                (
                    path.clone(),
                    std::fs::read(path).unwrap(),
                    std::fs::metadata(path).unwrap().permissions().mode(),
                )
            });

            let header_result = load_session_header(&archive);
            let session_result = futures::executor::block_on(load_session(&archive));
            let meta_result = futures::executor::block_on(load_session_meta(&archive));
            if malformed {
                for result in [
                    header_result.map(|_| ()),
                    session_result.map(|_| ()),
                    meta_result.map(|_| ()),
                ] {
                    let error = result.expect_err("private copy must retain recovery requirements");
                    assert!(
                        error.to_string().contains("rollback journal"),
                        "expected native journal validation, got {error}"
                    );
                }
            } else {
                assert_eq!(header_result.expect("cold journal header").id, header.id);
                let (loaded_header, entries) = session_result.expect("cold journal session");
                assert_eq!(loaded_header.id, header.id);
                assert_eq!(entries.len(), 1);
                let meta = meta_result.expect("cold journal metadata");
                assert_eq!(meta.header.id, header.id);
                assert_eq!(meta.message_count, 1);
            }
            for (path, bytes, mode) in original_files {
                assert_eq!(std::fs::read(&path).unwrap(), bytes);
                assert_eq!(std::fs::metadata(path).unwrap().permissions().mode(), mode);
            }
            assert_eq!(
                std::fs::metadata(&archive_dir)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o500
            );
            assert_eq!(std::fs::read_dir(&archive_dir).unwrap().count(), 3);
        }
    }

    #[cfg(unix)]
    #[test]
    fn readonly_snapshot_rejects_unreadable_and_nonregular_companions() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.sqlite");
        futures::executor::block_on(save_session(
            &source,
            &SessionHeader::default(),
            &[message_entry()],
            true,
        ))
        .expect("seed SQLite session");
        let database_bytes = std::fs::read(&source).unwrap();
        let external = dir.path().join("external-companion");
        std::fs::write(&external, b"must not follow or change this target").unwrap();

        for suffix in SQLITE_SIDECAR_SUFFIXES {
            if suffix == "-wal" {
                continue;
            }
            for kind in ["unreadable", "symlink", "directory"] {
                let archive_dir = dir.path().join(format!("archive{suffix}-{kind}"));
                std::fs::create_dir(&archive_dir).unwrap();
                let archive = archive_dir.join("session.sqlite");
                std::fs::copy(&source, &archive).unwrap();
                let wal = append_sidecar_suffix(&archive, "-wal");
                std::fs::write(&wal, []).unwrap();
                let _wal_mode = UnixModeGuard::apply(&wal, 0o400);
                let companion = append_sidecar_suffix(&archive, suffix);
                let unreadable_mode = match kind {
                    "unreadable" => {
                        std::fs::write(&companion, b"unreadable companion").unwrap();
                        Some(UnixModeGuard::apply(&companion, 0o000))
                    }
                    "symlink" => {
                        symlink(&external, &companion).unwrap();
                        None
                    }
                    "directory" => {
                        std::fs::create_dir(&companion).unwrap();
                        None
                    }
                    _ => unreachable!(),
                };
                assert!(opened_sidecar_is_read_only(&archive).unwrap());
                let results = [
                    load_session_header(&archive).map(|_| ()),
                    futures::executor::block_on(load_session(&archive)).map(|_| ()),
                    futures::executor::block_on(load_session_meta(&archive)).map(|_| ()),
                ];
                for result in results {
                    let error = result.expect_err("snapshot must validate every source companion");
                    let expected_kind = if kind == "unreadable" {
                        std::io::ErrorKind::PermissionDenied
                    } else {
                        std::io::ErrorKind::InvalidData
                    };
                    assert!(
                        matches!(&error, Error::Io(error) if error.kind() == expected_kind),
                        "expected {expected_kind:?} for {suffix}/{kind}, got {error}"
                    );
                    assert!(error.to_string().contains(suffix));
                }
                assert_eq!(std::fs::read(&archive).unwrap(), database_bytes);
                assert!(std::fs::read(&wal).unwrap().is_empty());
                assert_eq!(std::fs::read_dir(&archive_dir).unwrap().count(), 3);
                let metadata = std::fs::symlink_metadata(&companion).unwrap();
                match kind {
                    "unreadable" => {
                        assert_eq!(metadata.permissions().mode() & 0o777, 0);
                        drop(unreadable_mode);
                        assert_eq!(std::fs::read(&companion).unwrap(), b"unreadable companion");
                    }
                    "symlink" => assert!(metadata.file_type().is_symlink()),
                    "directory" => assert!(metadata.is_dir()),
                    _ => unreachable!(),
                }
                assert_eq!(
                    std::fs::read(&external).unwrap(),
                    b"must not follow or change this target"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn save_session_sets_private_permissions_for_sqlite_artifacts() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("secure.sqlite");
        let header = SessionHeader {
            id: "sqlite-secure".to_string(),
            ..SessionHeader::default()
        };

        futures::executor::block_on(async {
            save_session(&path, &header, &[message_entry()], true).await
        })
        .expect("save sqlite session");
        let rollback_journal = append_sidecar_suffix(&path, "-journal");
        std::fs::write(&rollback_journal, b"rollback journal fixture")
            .expect("write rollback journal fixture");
        ensure_private_sqlite_permissions(&path).expect("secure rollback journal fixture");

        for artifact in sqlite_artifact_paths(&path) {
            if artifact.exists() {
                let mode = std::fs::metadata(&artifact)
                    .expect("sqlite artifact metadata")
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(
                    mode,
                    0o600,
                    "expected private permissions for {}",
                    artifact.display()
                );
            }
        }
    }

    #[test]
    fn stale_full_saves_merge_entries_without_lost_updates() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("stale-save.sqlite");
        let header = SessionHeader {
            id: "stale-save".to_string(),
            ..SessionHeader::default()
        };
        let first = message_entry_with_id("entry-a", "a");
        let second = message_entry_with_id("entry-b", "b");
        let third = message_entry_with_id("entry-c", "c");

        futures::executor::block_on(async {
            save_session(&path, &header, std::slice::from_ref(&first), true).await
        })
        .expect("seed SQLite snapshot");
        futures::executor::block_on(async {
            save_session(&path, &header, &[first.clone(), second.clone()], true).await
        })
        .expect("save first stale descendant");
        futures::executor::block_on(async {
            save_session(&path, &header, &[first.clone(), third.clone()], true).await
        })
        .expect("merge second stale descendant");

        let (_, entries) = futures::executor::block_on(async { load_session(&path).await })
            .expect("load merged SQLite session");
        let ids: Vec<_> = entries
            .iter()
            .map(|entry| entry.base_id().expect("entry id"))
            .collect();
        assert_eq!(ids, ["entry-a", "entry-b", "entry-c"]);
        let meta = futures::executor::block_on(async { load_session_meta(&path).await })
            .expect("load reconciled meta");
        assert_eq!(meta.message_count, 3);
    }

    #[test]
    fn full_save_rejects_identical_duplicate_local_ids_before_creating_sqlite() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("duplicate-full-save.sqlite");
        let header = SessionHeader {
            id: "duplicate-full-save".to_string(),
            ..SessionHeader::default()
        };
        let duplicate = message_entry_with_id("entry-duplicate", "same payload");

        let error = futures::executor::block_on(async {
            save_session(&path, &header, &[duplicate.clone(), duplicate], true).await
        })
        .expect_err("duplicate in-memory IDs must fail closed");

        assert!(
            error
                .to_string()
                .contains("in-memory SQLite session contains duplicate entry ID entry-duplicate"),
            "unexpected duplicate-ID diagnostic: {error}"
        );
        assert!(
            !path.exists(),
            "duplicate-ID validation must precede SQLite creation"
        );
    }

    #[test]
    fn full_save_rejects_different_session_id_without_mutation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("identity-guard.sqlite");
        let original_header = SessionHeader {
            id: "sqlite-session-a".to_string(),
            ..SessionHeader::default()
        };
        let original_entry = message_entry_with_id("entry-a", "persisted");
        futures::executor::block_on(async {
            save_session(
                &path,
                &original_header,
                std::slice::from_ref(&original_entry),
                true,
            )
            .await
        })
        .expect("seed SQLite session");
        let different_header = SessionHeader {
            id: "sqlite-session-b".to_string(),
            ..original_header.clone()
        };

        let error = futures::executor::block_on(async {
            save_session(
                &path,
                &different_header,
                &[message_entry_with_id("entry-b", "must not persist")],
                true,
            )
            .await
        })
        .expect_err("different session identity must fail closed");
        let (loaded_header, loaded_entries) =
            futures::executor::block_on(async { load_session(&path).await })
                .expect("reload guarded SQLite session");

        assert!(error.to_string().contains("header ID"), "{error}");
        assert_eq!(loaded_header.id, original_header.id);
        assert_eq!(
            serde_json::to_value(loaded_entries).expect("serialize loaded entries"),
            serde_json::to_value([original_entry]).expect("serialize expected entries")
        );
    }

    #[test]
    fn stale_clean_full_save_preserves_newer_sqlite_header() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("header-intent.sqlite");
        let original_header = SessionHeader {
            id: "sqlite-header-intent".to_string(),
            ..SessionHeader::default()
        };
        futures::executor::block_on(async {
            save_session(&path, &original_header, &[], true).await
        })
        .expect("seed SQLite session");
        let mut newer_header = original_header.clone();
        newer_header.provider = Some("newer-provider".to_string());
        let (saved_header, _) = futures::executor::block_on(async {
            save_session(&path, &newer_header, &[], true).await
        })
        .expect("persist explicit same-session header update");
        assert_eq!(saved_header.provider.as_deref(), Some("newer-provider"));

        let (adopted_header, _) = futures::executor::block_on(async {
            save_session(&path, &original_header, &[], false).await
        })
        .expect("stale clean save must adopt the disk header");
        let (reloaded_header, _) = futures::executor::block_on(async { load_session(&path).await })
            .expect("reload SQLite session");

        assert_eq!(adopted_header.provider.as_deref(), Some("newer-provider"));
        assert_eq!(reloaded_header.provider.as_deref(), Some("newer-provider"));
    }

    #[test]
    fn stale_incremental_appends_merge_and_recompute_meta() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("stale-append.sqlite");
        let header = SessionHeader {
            id: "stale-append".to_string(),
            ..SessionHeader::default()
        };
        let first = message_entry_with_id("entry-a", "a");
        let second = message_entry_with_id("entry-b", "b");
        let third = message_entry_with_id("entry-c", "c");
        futures::executor::block_on(async { save_session(&path, &header, &[first], true).await })
            .expect("seed SQLite session");

        futures::executor::block_on(async {
            append_entries(&path, &header.id, &[second], 1).await
        })
        .expect("append first writer");
        futures::executor::block_on(async { append_entries(&path, &header.id, &[third], 1).await })
            .expect("merge stale second writer");

        let (_, entries) = futures::executor::block_on(async { load_session(&path).await })
            .expect("load merged SQLite session");
        let ids: Vec<_> = entries
            .iter()
            .map(|entry| entry.base_id().expect("entry id"))
            .collect();
        assert_eq!(ids, ["entry-a", "entry-b", "entry-c"]);
        let meta = futures::executor::block_on(async { load_session_meta(&path).await })
            .expect("load recomputed SQLite meta");
        assert_eq!(meta.message_count, 3);
        assert!(meta.name.is_none());
    }

    #[test]
    fn incremental_append_rejects_identical_duplicate_local_ids_without_mutation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("duplicate-append.sqlite");
        let header = SessionHeader {
            id: "duplicate-append".to_string(),
            ..SessionHeader::default()
        };
        let original = message_entry_with_id("entry-a", "persisted");
        futures::executor::block_on(async {
            save_session(&path, &header, std::slice::from_ref(&original), true).await
        })
        .expect("seed SQLite session");
        let duplicate = message_entry_with_id("entry-b", "same pending payload");

        let error = futures::executor::block_on(async {
            append_entries(&path, &header.id, &[duplicate.clone(), duplicate], 1).await
        })
        .expect_err("duplicate incremental IDs must fail closed");
        let (loaded_header, loaded_entries) =
            futures::executor::block_on(async { load_session(&path).await })
                .expect("reload preserved SQLite session");

        assert!(
            error
                .to_string()
                .contains("incremental SQLite session append contains duplicate entry ID entry-b"),
            "unexpected duplicate-ID diagnostic: {error}"
        );
        assert_eq!(loaded_header.id, header.id);
        assert_eq!(
            serde_json::to_value(loaded_entries).expect("serialize loaded entries"),
            serde_json::to_value([original]).expect("serialize expected entries")
        );
    }

    #[test]
    fn incremental_append_rejects_different_session_id_without_mutation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("append-identity-guard.sqlite");
        let header = SessionHeader {
            id: "sqlite-append-identity".to_string(),
            ..SessionHeader::default()
        };
        let original = message_entry_with_id("entry-a", "persisted");
        futures::executor::block_on(async {
            save_session(&path, &header, std::slice::from_ref(&original), true).await
        })
        .expect("seed SQLite session");

        let error = futures::executor::block_on(async {
            append_entries(
                &path,
                "different-session-id",
                &[message_entry_with_id("entry-b", "must not persist")],
                1,
            )
            .await
        })
        .expect_err("incremental append must bind to the expected session identity");
        let (_, loaded_entries) = futures::executor::block_on(async { load_session(&path).await })
            .expect("reload guarded SQLite session");

        assert!(error.to_string().contains("header ID"), "{error}");
        assert_eq!(
            serde_json::to_value(loaded_entries).expect("serialize loaded entries"),
            serde_json::to_value([original]).expect("serialize expected entries")
        );
    }

    #[test]
    fn conflicting_stale_entry_is_rejected_without_mutation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("conflicting-entry.sqlite");
        let header = SessionHeader {
            id: "conflicting-entry".to_string(),
            ..SessionHeader::default()
        };
        let original = message_entry_with_id("entry-a", "original");
        futures::executor::block_on(async {
            save_session(&path, &header, std::slice::from_ref(&original), true).await
        })
        .expect("seed SQLite session");

        let conflicting = message_entry_with_id("entry-a", "conflicting secret payload");
        let error = futures::executor::block_on(async {
            append_entries(&path, &header.id, &[conflicting], 1).await
        })
        .expect_err("conflicting entry ID must fail");
        assert!(error.to_string().contains("conflicting persisted content"));

        let (_, entries) = futures::executor::block_on(async { load_session(&path).await })
            .expect("load preserved SQLite session");
        assert_eq!(
            serde_json::to_value(&entries).expect("serialize persisted entries"),
            serde_json::to_value([original]).expect("serialize expected entries")
        );
    }

    #[test]
    fn full_save_rejects_missing_parent_without_mutation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("missing-parent.sqlite");
        let header = SessionHeader {
            id: "sqlite-missing-parent".to_string(),
            ..SessionHeader::default()
        };
        let original = message_entry_with_id("entry-a", "persisted");
        futures::executor::block_on(async {
            save_session(&path, &header, std::slice::from_ref(&original), true).await
        })
        .expect("seed SQLite session");

        let mut orphan = message_entry_with_id("entry-orphan", "must not persist");
        orphan.base_mut().parent_id = Some("missing-parent".to_string());
        let error = futures::executor::block_on(async {
            save_session(&path, &header, &[original.clone(), orphan], true).await
        })
        .expect_err("a missing parent must reject the reconciled graph");

        assert!(error.to_string().contains("references missing parent"));
        let (loaded_header, loaded_entries) =
            futures::executor::block_on(async { load_session(&path).await })
                .expect("load preserved SQLite session");
        assert_eq!(
            serde_json::to_value(loaded_header).expect("serialize loaded header"),
            serde_json::to_value(header).expect("serialize expected header")
        );
        assert_eq!(
            serde_json::to_value(loaded_entries).expect("serialize loaded entries"),
            serde_json::to_value([original]).expect("serialize expected entries")
        );
    }

    #[test]
    fn incremental_append_rejects_parent_cycle_without_mutation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("parent-cycle.sqlite");
        let header = SessionHeader {
            id: "sqlite-parent-cycle".to_string(),
            ..SessionHeader::default()
        };
        let original = message_entry_with_id("entry-root", "persisted");
        futures::executor::block_on(async {
            save_session(&path, &header, std::slice::from_ref(&original), true).await
        })
        .expect("seed SQLite session");

        let mut cycle_a = message_entry_with_id("cycle-a", "must not persist a");
        cycle_a.base_mut().parent_id = Some("cycle-b".to_string());
        let mut cycle_b = message_entry_with_id("cycle-b", "must not persist b");
        cycle_b.base_mut().parent_id = Some("cycle-a".to_string());
        let error = futures::executor::block_on(async {
            append_entries(&path, &header.id, &[cycle_a, cycle_b], 1).await
        })
        .expect_err("a parent cycle must reject the reconciled graph");

        assert!(error.to_string().contains("parent graph contains a cycle"));
        let (loaded_header, loaded_entries) =
            futures::executor::block_on(async { load_session(&path).await })
                .expect("load preserved SQLite session");
        assert_eq!(
            serde_json::to_value(loaded_header).expect("serialize loaded header"),
            serde_json::to_value(header).expect("serialize expected header")
        );
        assert_eq!(
            serde_json::to_value(loaded_entries).expect("serialize loaded entries"),
            serde_json::to_value([original]).expect("serialize expected entries")
        );
    }

    #[test]
    fn append_sequence_range_and_ahead_snapshot_fail_closed() {
        #[cfg(target_pointer_width = "64")]
        {
            let sqlite_integer_max =
                usize::try_from(i64::MAX).expect("i64::MAX fits a 64-bit usize");
            validate_sqlite_sequence_range(sqlite_integer_max, 0)
                .expect("exact SQLite sequence ceiling with no append is valid");
            validate_sqlite_sequence_range(sqlite_integer_max, 1)
                .expect_err("SQLite sequence ceiling plus one must overflow");
            validate_sqlite_sequence_range(usize::MAX, 1)
                .expect_err("usize range beyond SQLite INTEGER must fail");
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ahead-snapshot.sqlite");
        let header = SessionHeader {
            id: "ahead-snapshot".to_string(),
            ..SessionHeader::default()
        };
        let first = message_entry_with_id("entry-a", "a");
        futures::executor::block_on(async {
            save_session(&path, &header, std::slice::from_ref(&first), true).await
        })
        .expect("seed SQLite session");
        let error = futures::executor::block_on(async {
            append_entries(
                &path,
                &header.id,
                &[message_entry_with_id("entry-b", "b")],
                2,
            )
            .await
        })
        .expect_err("snapshot ahead of persisted count must fail");
        assert!(error.to_string().contains("ahead of persisted state"));
        let (_, entries) = futures::executor::block_on(async { load_session(&path).await })
            .expect("load preserved session");
        assert_eq!(
            serde_json::to_value(&entries).expect("serialize persisted entries"),
            serde_json::to_value([first]).expect("serialize expected entries")
        );
    }

    #[test]
    fn malformed_sqlite_json_diagnostics_are_redacted_and_bounded() {
        const SENTINEL: &str = "DO_NOT_ECHO_THIS_SQLITE_SECRET";
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("redacted-json.sqlite");
        let header = SessionHeader {
            id: "redacted-json".to_string(),
            ..SessionHeader::default()
        };
        futures::executor::block_on(async {
            save_session(
                &path,
                &header,
                &[message_entry_with_id("entry-a", "a")],
                true,
            )
            .await
        })
        .expect("seed SQLite session");
        let malformed = format!("{{\"secret\":\"{SENTINEL}\",");
        with_write_connection(&path, |conn| {
            map_sqlite_result(conn.execute_sync(
                "UPDATE pi_session_entries SET json = ?1 WHERE seq = 1",
                &[SqliteValue::from(malformed.clone())],
            ))
        })
        .expect("write malformed entry JSON");

        let error = futures::executor::block_on(async { load_session(&path).await })
            .expect_err("malformed entry JSON must fail");
        let diagnostic = error.to_string();
        assert!(!diagnostic.contains(SENTINEL));
        assert!(diagnostic.contains(&format!("bytes={}", malformed.len())));
        assert!(diagnostic.contains("sha256="));
        assert!(diagnostic.contains("line="));
        assert!(diagnostic.contains("column="));

        let header_path = dir.path().join("redacted-header.sqlite");
        futures::executor::block_on(async { save_session(&header_path, &header, &[], true).await })
            .expect("seed header redaction session");
        with_write_connection(&header_path, |conn| {
            map_sqlite_result(conn.execute_sync(
                "UPDATE pi_session_header SET json = ?1",
                &[SqliteValue::from(malformed.clone())],
            ))
        })
        .expect("write malformed header JSON");
        let header_error =
            futures::executor::block_on(async { load_session_meta(&header_path).await })
                .expect_err("malformed header JSON must fail");
        let header_diagnostic = header_error.to_string();
        assert!(!header_diagnostic.contains(SENTINEL));
        assert!(header_diagnostic.contains(&format!("bytes={}", malformed.len())));
        assert!(header_diagnostic.contains("sha256="));
        assert!(header_diagnostic.contains("line="));
        assert!(header_diagnostic.contains("column="));
    }
}

pub async fn save_session(
    path: &Path,
    header: &SessionHeader,
    entries: &[SessionEntry],
    header_dirty: bool,
) -> Result<(SessionHeader, Vec<SessionEntry>)> {
    save_session_snapshot(path, header, entries, header_dirty, None).await
}

pub(crate) async fn save_session_snapshot(
    path: &Path,
    header: &SessionHeader,
    entries: &[SessionEntry],
    header_dirty: bool,
    snapshot: Option<&crate::session::SessionHeaderSaveSnapshot>,
) -> Result<(SessionHeader, Vec<SessionEntry>)> {
    header
        .validate()
        .map_err(|reason| Error::session(format!("Invalid session header: {reason}")))?;
    validate_unique_incoming_entry_ids(entries, "in-memory SQLite session")?;
    validate_sqlite_sequence_range(0, entries.len())?;
    let metrics = session_metrics::global();
    let _save_timer = metrics.start_timer(&metrics.sqlite_save);

    if let Some(parent) = path.parent() {
        let parent_to_check = parent.to_path_buf();
        asupersync::runtime::spawn_blocking(move || {
            crate::session::ensure_session_directory_creation_access(&parent_to_check)
                .map_err(|err| Error::Io(Box::new(err)))
        })
        .await?;
        asupersync::fs::create_dir_all(parent).await?;
    }

    let _lock = crate::session::lock_session_persistence(path)?;
    run_on_sqlite_thread(|| {
        let conn = open_sqlite_connection_read_write(path)?;
        map_sqlite_result(conn.execute_raw(INIT_SQL))?;
        ensure_private_sqlite_permissions(path)?;
        map_sqlite_result(conn.execute_raw("BEGIN IMMEDIATE"))?;

        // Serialize header + entries and track serialization time + bytes.
        let save_result = (|| -> Result<(SessionHeader, Vec<SessionEntry>)> {
            let serialize_timer = metrics.start_timer(&metrics.sqlite_serialize);
            let stored_header = read_stored_header(&conn)?;
            let reconciled = reconcile_entries(read_stored_entries(&conn)?, entries)?;
            crate::session::validate_session_entry_graph(&reconciled.entries)?;
            let mut header_to_write = match stored_header {
                Some(stored_header) => crate::session::reconcile_session_header(
                    &stored_header,
                    header,
                    header_dirty,
                    snapshot,
                    &reconciled.entries,
                )?,
                None => header.clone(),
            };
            crate::session::reconcile_saved_session_leaf(
                &mut header_to_write,
                &reconciled.entries,
                snapshot,
            )?;
            let header_json = serde_json::to_string(&header_to_write)?;
            validate_sqlite_json_for_write("session header", &header_json)?;
            validate_sqlite_sequence_range(0, reconciled.entries.len())?;
            let mut total_json_bytes = u64::try_from(header_json.len())
                .map_err(|_| Error::session("SQLite header JSON length exceeds u64"))?;
            for entry in &reconciled.entries {
                total_json_bytes = total_json_bytes
                    .checked_add(
                        u64::try_from(entry_io::serialized_len(entry)?)
                            .map_err(|_| Error::session("SQLite entry JSON length exceeds u64"))?,
                    )
                    .ok_or_else(|| Error::session("SQLite serialized byte count overflow"))?;
            }
            serialize_timer.finish();
            metrics.record_bytes(&metrics.sqlite_bytes, total_json_bytes);

            let (existing, appended) = reconciled.entries.split_at(reconciled.appended_start);
            checkpoint_existing_entries(&conn, existing)?;
            map_sqlite_result(conn.execute_sync("DELETE FROM pi_session_header", &[]))?;
            map_sqlite_result(conn.execute_sync("DELETE FROM pi_session_meta", &[]))?;

            map_sqlite_result(conn.execute_sync(
                "INSERT INTO pi_session_header (id,json) VALUES (?1,?2)",
                &[
                    SqliteValue::from(header_to_write.id.clone()),
                    SqliteValue::from(header_json),
                ],
            ))?;
            insert_entry_jsons(
                &conn,
                appended.iter().map(entry_io::encode_entry),
                existing.len(),
            )?;
            write_session_meta(&conn, &reconciled.entries)?;
            #[cfg(feature = "internal-persistence-fault-injection")]
            crate::session::persistence_test_failpoint(
                "sqlite_rewrite_after_mutation_before_commit",
                Some(&format!("entries_after={}", reconciled.entries.len())),
            )?;

            Ok((header_to_write, reconciled.entries))
        })();

        match save_result {
            Ok((saved_header, saved_entries)) => {
                map_sqlite_result(conn.execute_raw("COMMIT"))?;
                crate::session::persistence_test_failpoint(
                    "sqlite_rewrite_after_commit",
                    Some("commit_completed=true"),
                )?;
                map_sqlite_result(conn.close())?;
                ensure_private_sqlite_permissions(path)?;
                Ok((saved_header, saved_entries))
            }
            Err(err) => {
                rollback_quietly(&conn);
                drop(conn);
                Err(err)
            }
        }
    })
}

/// Incrementally append new entries to an existing SQLite session database.
///
/// Only the entries in `new_entries` (starting at 1-based sequence `start_seq`)
/// are inserted. The header row is left unchanged, while the `message_count`
/// and `name` meta rows are upserted to reflect the current totals.
///
/// A full save also reconciles the header and upgrades legacy entry rows.
#[allow(
    clippy::unused_async,
    reason = "session storage keeps an async backend contract"
)]
pub async fn append_entries(
    path: &Path,
    expected_session_id: &str,
    new_entries: &[SessionEntry],
    start_seq: usize,
) -> Result<(SessionHeader, Vec<SessionEntry>)> {
    validate_unique_incoming_entry_ids(new_entries, "incremental SQLite session append")?;
    validate_sqlite_sequence_range(start_seq, new_entries.len())?;
    let metrics = session_metrics::global();
    let _timer = metrics.start_timer(&metrics.sqlite_append);

    let _lock = crate::session::lock_session_persistence(path)?;
    run_on_sqlite_thread(|| {
        let conn = open_sqlite_connection_read_write(path)?;

        // Ensure WAL mode is active and tables exist (especially pi_session_meta for old DBs).
        map_sqlite_result(conn.execute_raw(INIT_SQL))?;
        ensure_private_sqlite_permissions(path)?;
        map_sqlite_result(conn.execute_raw("BEGIN IMMEDIATE"))?;

        let append_result = (|| -> Result<(SessionHeader, Vec<SessionEntry>)> {
            let serialize_timer = metrics.start_timer(&metrics.sqlite_serialize);
            let stored_header = read_stored_header(&conn)?
                .ok_or_else(|| Error::session("SQLite session missing header row"))?;
            if stored_header.id != expected_session_id {
                return Err(Error::session(
                    "SQLite session header ID does not match the in-memory session ID",
                ));
            }
            let stored_entries = read_stored_entries(&conn)?;
            let existing_entry_count = stored_entries.len();
            if start_seq > existing_entry_count {
                return Err(Error::session(format!(
                    "SQLite append snapshot is ahead of persisted state: start={start_seq} persisted={existing_entry_count}"
                )));
            }
            let reconciled = reconcile_entries(stored_entries, new_entries)?;
            crate::session::validate_session_entry_graph(&reconciled.entries)?;
            let appended = &reconciled.entries[reconciled.appended_start..];
            validate_sqlite_sequence_range(existing_entry_count, appended.len())?;
            let mut total_json_bytes = 0u64;
            for (index, entry) in reconciled.entries.iter().enumerate() {
                let bytes = u64::try_from(entry_io::serialized_len(entry)?)
                    .map_err(|_| Error::session("SQLite entry JSON length exceeds u64"))?;
                if index >= reconciled.appended_start {
                    total_json_bytes = total_json_bytes
                        .checked_add(bytes)
                        .ok_or_else(|| Error::session("SQLite serialized byte count overflow"))?;
                }
            }
            serialize_timer.finish();
            metrics.record_bytes(&metrics.sqlite_bytes, total_json_bytes);

            insert_entry_jsons(
                &conn,
                appended.iter().map(entry_io::encode_entry),
                existing_entry_count,
            )?;
            write_session_meta(&conn, &reconciled.entries)?;
            #[cfg(feature = "internal-persistence-fault-injection")]
            {
                let mutated_entry_count = read_stored_entries(&conn)?.len();
                let mut mutated_message_count = None;
                for row in query_session_meta_rows(&conn)? {
                    if row_get_string(&row, 0, "key")? == "message_count" {
                        let raw_count = row_get_string(&row, 1, "value")?;
                        mutated_message_count = Some(raw_count.parse::<u64>().map_err(|err| {
                            Error::session(format!(
                                "SQLite session message_count is not a valid u64: {err}"
                            ))
                        })?);
                        break;
                    }
                }
                let mutated_message_count = mutated_message_count.ok_or_else(|| {
                    Error::session(
                        "SQLite session missing message_count after transactional mutation",
                    )
                })?;
                let mutation_witness = format!(
                    "entries_before={existing_entry_count};entries_after={mutated_entry_count};message_count={mutated_message_count}"
                );
                crate::session::persistence_test_failpoint(
                    "sqlite_after_mutation_before_commit",
                    Some(&mutation_witness),
                )?;
            }

            Ok((stored_header, reconciled.entries))
        })();

        match append_result {
            Ok((saved_header, saved_entries)) => {
                map_sqlite_result(conn.execute_raw("COMMIT"))?;
                crate::session::persistence_test_failpoint(
                    "sqlite_after_commit",
                    Some("commit_completed=true"),
                )?;
                map_sqlite_result(conn.close())?;
                ensure_private_sqlite_permissions(path)?;
                Ok((saved_header, saved_entries))
            }
            Err(err) => {
                rollback_quietly(&conn);
                drop(conn);
                Err(err)
            }
        }
    })
}
