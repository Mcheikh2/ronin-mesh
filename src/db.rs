//! The SQLite index: paired devices, folders, the local and remote file indexes, chunk locations,
//! resumable transfers, history and conflicts. All SQL lives here.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Condvar, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::{
    chunker::ChunkRef,
    ids::{DeviceId, PublicKey},
    proto::FileEntry,
    vv::VersionVector,
};

/// Index format. 2 added `conflicts.kind` and `conflicts.choice` (names that differ only in case);
/// an index in format 1 is upgraded in place when it is opened.
const SCHEMA_VERSION: i64 = 2;

const MIGRATE_1_TO_2: &str = "
ALTER TABLE conflicts ADD COLUMN kind TEXT NOT NULL DEFAULT 'edit';
ALTER TABLE conflicts ADD COLUMN choice TEXT;
";

const SCHEMA: &str = r#"
CREATE TABLE peers (
  device_id   TEXT PRIMARY KEY,
  public_key  BLOB NOT NULL UNIQUE,
  name        TEXT NOT NULL,
  address     TEXT,
  paired_ms   INTEGER NOT NULL,
  sas         TEXT NOT NULL,
  limit_bps   INTEGER
);
CREATE TABLE folders (
  folder_id   TEXT PRIMARY KEY,
  path        TEXT NOT NULL UNIQUE,
  index_id    INTEGER NOT NULL,
  sequence    INTEGER NOT NULL DEFAULT 0,
  added_ms    INTEGER NOT NULL
);
CREATE TABLE folder_peers (
  folder_id   TEXT NOT NULL,
  device_id   TEXT NOT NULL,
  PRIMARY KEY (folder_id, device_id)
);
CREATE TABLE files (
  folder_id   TEXT NOT NULL,
  path        TEXT NOT NULL,
  sequence    INTEGER NOT NULL,
  version     BLOB NOT NULL,
  deleted     INTEGER NOT NULL,
  size        INTEGER NOT NULL,
  hash        BLOB,
  chunks      BLOB NOT NULL,
  modified_ms INTEGER NOT NULL,
  modified_by INTEGER NOT NULL,
  local_size  INTEGER,
  local_mtime INTEGER,
  PRIMARY KEY (folder_id, path)
);
CREATE INDEX files_by_sequence ON files (folder_id, sequence);
CREATE TABLE chunks (
  folder_id   TEXT NOT NULL,
  hash        BLOB NOT NULL,
  path        TEXT NOT NULL,
  offset      INTEGER NOT NULL,
  len         INTEGER NOT NULL
);
CREATE INDEX chunks_by_hash ON chunks (folder_id, hash);
CREATE INDEX chunks_by_path ON chunks (folder_id, path);
CREATE TABLE remote_files (
  device_id   TEXT NOT NULL,
  folder_id   TEXT NOT NULL,
  path        TEXT NOT NULL,
  sequence    INTEGER NOT NULL,
  version     BLOB NOT NULL,
  deleted     INTEGER NOT NULL,
  size        INTEGER NOT NULL,
  hash        BLOB,
  chunks      BLOB NOT NULL,
  modified_ms INTEGER NOT NULL,
  modified_by INTEGER NOT NULL,
  PRIMARY KEY (device_id, folder_id, path)
);
CREATE INDEX remote_by_folder ON remote_files (folder_id, path);
CREATE TABLE peer_index_state (
  device_id    TEXT NOT NULL,
  folder_id    TEXT NOT NULL,
  index_id     INTEGER NOT NULL,
  max_sequence INTEGER NOT NULL,
  PRIMARY KEY (device_id, folder_id)
);
CREATE TABLE transfers (
  folder_id     TEXT NOT NULL,
  target_hash   BLOB NOT NULL,
  path          TEXT NOT NULL,
  total_chunks  INTEGER NOT NULL,
  started_ms    INTEGER NOT NULL,
  PRIMARY KEY (folder_id, target_hash)
);
CREATE TABLE transfer_chunks (
  folder_id     TEXT NOT NULL,
  target_hash   BLOB NOT NULL,
  chunk_index   INTEGER NOT NULL,
  PRIMARY KEY (folder_id, target_hash, chunk_index)
);
CREATE TABLE history (
  id            INTEGER PRIMARY KEY AUTOINCREMENT,
  at_ms         INTEGER NOT NULL,
  kind          TEXT NOT NULL,
  folder_id     TEXT,
  path          TEXT,
  device_id     TEXT,
  device_name   TEXT,
  bytes_fetched INTEGER,
  bytes_reused  INTEGER,
  bytes_resumed INTEGER,
  detail        TEXT
);
CREATE INDEX history_by_time ON history (at_ms);
CREATE TABLE conflicts (
  id            INTEGER PRIMARY KEY AUTOINCREMENT,
  folder_id     TEXT NOT NULL,
  path          TEXT NOT NULL,
  copy_path     TEXT NOT NULL,
  kept_by       TEXT NOT NULL,
  kept_ms       INTEGER NOT NULL,
  copy_by       TEXT NOT NULL,
  copy_ms       INTEGER NOT NULL,
  detected_ms   INTEGER NOT NULL,
  resolved_ms   INTEGER,
  resolution    TEXT,
  kind          TEXT NOT NULL DEFAULT 'edit',
  choice        TEXT,
  UNIQUE (folder_id, copy_path)
);
"#;

/// A paired device.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerRow {
    pub device_id: DeviceId,
    pub public_key: PublicKey,
    pub name: String,
    pub address: Option<String>,
    pub paired_ms: i64,
    pub sas: String,
    /// Upload limit towards this peer; `None` uses the global default.
    pub limit_bps: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FolderRow {
    pub folder_id: String,
    pub path: String,
    pub index_id: u64,
    pub sequence: u64,
    pub added_ms: i64,
}

/// A local index record: the entry plus what the scanner last saw on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRow {
    pub entry: FileEntry,
    pub local_size: Option<u64>,
    pub local_mtime: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryEvent {
    pub id: i64,
    pub at_ms: i64,
    pub kind: String,
    pub folder: Option<String>,
    pub path: Option<String>,
    pub device_id: Option<String>,
    pub device_name: Option<String>,
    pub bytes_fetched: Option<u64>,
    /// Bytes found in the local index (same folder) instead of being sent.
    pub bytes_reused: Option<u64>,
    /// Bytes already verified in the partial file of an interrupted transfer.
    pub bytes_resumed: Option<u64>,
    pub detail: Option<String>,
}

fn edit_kind() -> String {
    "edit".into()
}

/// A conflict the person can resolve.
///
/// * kind `edit`: two devices changed `path` at the same time; one version keeps the name, the other
///   is kept as the conflict copy `copy_path`.
/// * kind `case`: a peer offers `copy_path`, a name this file system treats as the same as `path`
///   (they differ only in letter case, in the file name or in a folder above it). Only one can exist
///   here, so `copy_path` is not taken until the person chooses; nothing is rescanned meanwhile.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConflictRow {
    pub id: i64,
    pub folder: String,
    pub path: String,
    pub copy_path: String,
    pub kept_by: String,
    pub kept_ms: i64,
    pub copy_by: String,
    pub copy_ms: i64,
    pub detected_ms: i64,
    pub resolved_ms: Option<i64>,
    pub resolution: Option<String>,
    /// Filled by `sync::conflict_list`: whether a file is at the original name now.
    #[serde(default)]
    pub current_exists: bool,
    /// Filled by `sync::conflict_list`: whether the conflict copy is still on disk (for `case`:
    /// whether a peer still offers it).
    #[serde(default)]
    pub copy_exists: bool,
    #[serde(default = "edit_kind")]
    pub kind: String,
    /// A choice made for a `case` conflict that waits for the other name's content to arrive.
    #[serde(default)]
    pub choice: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TransferRow {
    pub folder: String,
    pub target_hash: [u8; 32],
    pub path: String,
    pub total_chunks: u32,
    pub started_ms: i64,
}

/// Read connections open at most at once.
pub const READERS: usize = 6;

/// The index. One connection writes; reads use a small pool of other connections. In WAL mode a
/// reader sees the last committed state and never waits for the writer, so a long write (indexing a
/// large folder) no longer holds up the API, chunk serving or the puller's reads, as it did when
/// every query shared one connection behind one lock.
pub struct Db {
    path: PathBuf,
    writer: Mutex<Connection>,
    readers: Mutex<Readers>,
    reader_free: Condvar,
}

#[derive(Default)]
struct Readers {
    idle: Vec<Connection>,
    open: usize,
}

/// A read connection on loan; given back to the pool when dropped.
struct Lease<'a> {
    db: &'a Db,
    conn: Option<Connection>,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let Some(conn) = self.conn.take() else { return };
        let mut r = self.db.readers.lock().unwrap_or_else(|p| p.into_inner());
        if std::thread::panicking() {
            // Do not reuse a connection a panic may have left inside a statement.
            r.open -= 1;
        } else {
            r.idle.push(conn);
        }
        drop(r);
        self.db.reader_free.notify_one();
    }
}

fn open_reader(path: &Path) -> rusqlite::Result<Connection> {
    let c = Connection::open(path)?;
    c.busy_timeout(Duration::from_secs(10))?;
    c.pragma_update(None, "query_only", true)?;
    Ok(c)
}

fn chunks_to_blob(chunks: &[ChunkRef]) -> Vec<u8> {
    postcard::to_stdvec(chunks).expect("chunk lists always serialise")
}

fn chunks_from_blob(b: &[u8]) -> rusqlite::Result<Vec<ChunkRef>> {
    postcard::from_bytes(b).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
}

fn vv_from_blob(b: &[u8]) -> rusqlite::Result<VersionVector> {
    VersionVector::from_bytes(b).ok_or_else(|| rusqlite::Error::ToSqlConversionFailure("bad version vector".into()))
}

fn hash_from_blob(b: Option<Vec<u8>>) -> Option<[u8; 32]> {
    b.and_then(|v| v.try_into().ok())
}

/// Columns: path, sequence, version, deleted, size, hash, chunks, modified_ms, modified_by.
fn entry_from_row(r: &rusqlite::Row<'_>, at: usize) -> rusqlite::Result<FileEntry> {
    Ok(FileEntry {
        path: r.get(at)?,
        sequence: r.get::<_, i64>(at + 1)? as u64,
        version: vv_from_blob(&r.get::<_, Vec<u8>>(at + 2)?)?,
        deleted: r.get::<_, i64>(at + 3)? != 0,
        size: r.get::<_, i64>(at + 4)? as u64,
        hash: hash_from_blob(r.get(at + 5)?),
        chunks: chunks_from_blob(&r.get::<_, Vec<u8>>(at + 6)?)?,
        modified_ms: r.get(at + 7)?,
        modified_by: r.get::<_, i64>(at + 8)? as u64,
    })
}

const ENTRY_COLS: &str = "path, sequence, version, deleted, size, hash, chunks, modified_ms, modified_by";

fn peer_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PeerRow> {
    let id: String = r.get(0)?;
    let key: Vec<u8> = r.get(1)?;
    Ok(PeerRow {
        device_id: DeviceId::parse(&id).ok_or_else(|| rusqlite::Error::InvalidColumnName("device_id".into()))?,
        public_key: PublicKey::from_slice(&key)
            .ok_or_else(|| rusqlite::Error::InvalidColumnName("public_key".into()))?,
        name: r.get(2)?,
        address: r.get(3)?,
        paired_ms: r.get(4)?,
        sas: r.get(5)?,
        limit_bps: r.get::<_, Option<i64>>(6)?.map(|v| v as u64),
    })
}

const PEER_COLS: &str = "device_id, public_key, name, address, paired_ms, sas, limit_bps";

fn folder_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<FolderRow> {
    Ok(FolderRow {
        folder_id: r.get(0)?,
        path: r.get(1)?,
        index_id: r.get::<_, i64>(2)? as u64,
        sequence: r.get::<_, i64>(3)? as u64,
        added_ms: r.get(4)?,
    })
}

const FOLDER_COLS: &str = "folder_id, path, index_id, sequence, added_ms";

fn history_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<HistoryEvent> {
    Ok(HistoryEvent {
        id: r.get(0)?,
        at_ms: r.get(1)?,
        kind: r.get(2)?,
        folder: r.get(3)?,
        path: r.get(4)?,
        device_id: r.get(5)?,
        device_name: r.get(6)?,
        bytes_fetched: r.get::<_, Option<i64>>(7)?.map(|v| v as u64),
        bytes_reused: r.get::<_, Option<i64>>(8)?.map(|v| v as u64),
        bytes_resumed: r.get::<_, Option<i64>>(9)?.map(|v| v as u64),
        detail: r.get(10)?,
    })
}

fn conflict_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ConflictRow> {
    Ok(ConflictRow {
        id: r.get(0)?,
        folder: r.get(1)?,
        path: r.get(2)?,
        copy_path: r.get(3)?,
        kept_by: r.get(4)?,
        kept_ms: r.get(5)?,
        copy_by: r.get(6)?,
        copy_ms: r.get(7)?,
        detected_ms: r.get(8)?,
        resolved_ms: r.get(9)?,
        resolution: r.get(10)?,
        current_exists: true,
        copy_exists: true,
        kind: r.get(11)?,
        choice: r.get(12)?,
    })
}

const CONFLICT_COLS: &str = "id, folder_id, path, copy_path, kept_by, kept_ms, copy_by, copy_ms, detected_ms, resolved_ms, resolution, kind, choice";

impl Db {
    pub fn open(path: &Path) -> Result<Db> {
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        match version {
            0 => {
                let tables: i64 =
                    conn.query_row("SELECT count(*) FROM sqlite_master WHERE type = 'table'", [], |r| {
                        r.get(0)
                    })?;
                if tables != 0 {
                    anyhow::bail!("{} is not a Ronin Mesh index; refusing to change it", path.display());
                }
                conn.execute_batch(&format!(
                    "BEGIN; {SCHEMA} PRAGMA user_version = {SCHEMA_VERSION}; COMMIT;"
                ))?;
            }
            1 => {
                conn.execute_batch(&format!(
                    "BEGIN; {MIGRATE_1_TO_2} PRAGMA user_version = {SCHEMA_VERSION}; COMMIT;"
                ))
                .with_context(|| format!("upgrading the index {} to format {SCHEMA_VERSION}", path.display()))?;
            }
            SCHEMA_VERSION => {}
            v => anyhow::bail!(
                "{} has index format {v}, this build reads {SCHEMA_VERSION}",
                path.display()
            ),
        }
        Ok(Db {
            path: path.to_path_buf(),
            writer: Mutex::new(conn),
            readers: Mutex::new(Readers::default()),
            reader_free: Condvar::new(),
        })
    }

    fn lease(&self) -> Result<Lease<'_>> {
        let mut r = self.readers.lock().map_err(|_| anyhow!("index lock poisoned"))?;
        loop {
            if let Some(conn) = r.idle.pop() {
                return Ok(Lease {
                    db: self,
                    conn: Some(conn),
                });
            }
            if r.open < READERS {
                r.open += 1;
                drop(r);
                return match open_reader(&self.path) {
                    Ok(conn) => Ok(Lease {
                        db: self,
                        conn: Some(conn),
                    }),
                    Err(e) => {
                        self.readers.lock().map_err(|_| anyhow!("index lock poisoned"))?.open -= 1;
                        self.reader_free.notify_one();
                        Err(anyhow!(e).context(format!("opening {} to read", self.path.display())))
                    }
                };
            }
            r = self.reader_free.wait(r).map_err(|_| anyhow!("index lock poisoned"))?;
        }
    }

    /// Runs read queries on a read connection: it sees the last committed state and does not wait
    /// for a write in progress.
    pub fn read<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T> {
        let lease = self.lease()?;
        Ok(f(lease.conn.as_ref().expect("a lease holds a connection"))?)
    }

    /// Runs `f` in one transaction; nothing is written if it fails.
    pub fn write<T>(&self, f: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<T>) -> Result<T> {
        let mut conn = self.writer.lock().map_err(|_| anyhow!("index lock poisoned"))?;
        let tx = conn.transaction()?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    // ---- peers -------------------------------------------------------------------------------

    pub fn add_peer(&self, p: &PeerRow) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                &format!("INSERT OR REPLACE INTO peers ({PEER_COLS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"),
                params![
                    p.device_id.as_str(),
                    p.public_key.0.as_slice(),
                    p.name,
                    p.address,
                    p.paired_ms,
                    p.sas,
                    p.limit_bps.map(|v| v as i64)
                ],
            )?;
            Ok(())
        })
    }

    pub fn peers(&self) -> Result<Vec<PeerRow>> {
        self.read(|c| {
            let mut st = c.prepare(&format!("SELECT {PEER_COLS} FROM peers ORDER BY name, device_id"))?;
            st.query_map([], peer_from_row)?.collect()
        })
    }

    pub fn peer(&self, id: &DeviceId) -> Result<Option<PeerRow>> {
        self.read(|c| {
            c.query_row(
                &format!("SELECT {PEER_COLS} FROM peers WHERE device_id = ?1"),
                [id.as_str()],
                peer_from_row,
            )
            .optional()
        })
    }

    pub fn set_peer_address(&self, id: &DeviceId, addr: &str) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "UPDATE peers SET address = ?2 WHERE device_id = ?1",
                params![id.as_str(), addr],
            )
        })?;
        Ok(())
    }

    pub fn set_peer_limit(&self, id: &DeviceId, limit: Option<u64>) -> Result<bool> {
        let n = self.write(|tx| {
            tx.execute(
                "UPDATE peers SET limit_bps = ?2 WHERE device_id = ?1",
                params![id.as_str(), limit.map(|v| v as i64)],
            )
        })?;
        Ok(n == 1)
    }

    // ---- folders -----------------------------------------------------------------------------

    pub fn add_folder(&self, f: &FolderRow, peers: &[DeviceId]) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                &format!("INSERT INTO folders ({FOLDER_COLS}) VALUES (?1, ?2, ?3, ?4, ?5)"),
                params![f.folder_id, f.path, f.index_id as i64, f.sequence as i64, f.added_ms],
            )?;
            for p in peers {
                tx.execute(
                    "INSERT OR IGNORE INTO folder_peers VALUES (?1, ?2)",
                    params![f.folder_id, p.as_str()],
                )?;
            }
            Ok(())
        })
    }

    pub fn folders(&self) -> Result<Vec<FolderRow>> {
        self.read(|c| {
            let mut st = c.prepare(&format!("SELECT {FOLDER_COLS} FROM folders ORDER BY folder_id"))?;
            st.query_map([], folder_from_row)?.collect()
        })
    }

    pub fn folder(&self, id: &str) -> Result<Option<FolderRow>> {
        self.read(|c| {
            c.query_row(
                &format!("SELECT {FOLDER_COLS} FROM folders WHERE folder_id = ?1"),
                [id],
                folder_from_row,
            )
            .optional()
        })
    }

    /// Devices a folder is limited to; empty means every paired device.
    pub fn folder_peers(&self, folder: &str) -> Result<Vec<DeviceId>> {
        self.read(|c| {
            let mut st = c.prepare("SELECT device_id FROM folder_peers WHERE folder_id = ?1 ORDER BY device_id")?;
            let ids: Vec<String> = st.query_map([folder], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            Ok(ids.iter().filter_map(|s| DeviceId::parse(s)).collect())
        })
    }

    /// True when `folder` exists here and is shared with the paired device `peer`.
    pub fn shared_with(&self, folder: &str, peer: &DeviceId) -> Result<bool> {
        self.read(|c| {
            let exists: bool = c.query_row("SELECT count(*) FROM folders WHERE folder_id = ?1", [folder], |r| {
                r.get::<_, i64>(0)
            })? > 0;
            if !exists {
                return Ok(false);
            }
            let paired: bool = c.query_row(
                "SELECT count(*) FROM peers WHERE device_id = ?1",
                [peer.as_str()],
                |r| r.get::<_, i64>(0),
            )? > 0;
            if !paired {
                return Ok(false);
            }
            let limited: i64 = c.query_row(
                "SELECT count(*) FROM folder_peers WHERE folder_id = ?1",
                [folder],
                |r| r.get(0),
            )?;
            if limited == 0 {
                return Ok(true);
            }
            let listed: i64 = c.query_row(
                "SELECT count(*) FROM folder_peers WHERE folder_id = ?1 AND device_id = ?2",
                params![folder, peer.as_str()],
                |r| r.get(0),
            )?;
            Ok(listed > 0)
        })
    }

    // ---- local index -------------------------------------------------------------------------

    pub fn file(&self, folder: &str, path: &str) -> Result<Option<FileRow>> {
        self.read(|c| file_row(c, folder, path))
    }

    pub fn files(&self, folder: &str) -> Result<Vec<FileRow>> {
        self.read(|c| {
            let mut st = c.prepare(&format!(
                "SELECT {ENTRY_COLS}, local_size, local_mtime FROM files WHERE folder_id = ?1 ORDER BY path"
            ))?;
            st.query_map([folder], |r| {
                Ok(FileRow {
                    entry: entry_from_row(r, 0)?,
                    local_size: r.get::<_, Option<i64>>(9)?.map(|v| v as u64),
                    local_mtime: r.get(10)?,
                })
            })?
            .collect()
        })
    }

    /// Entries changed after `since`, oldest first.
    pub fn entries_since(&self, folder: &str, since: u64, limit: usize) -> Result<Vec<FileEntry>> {
        self.read(|c| {
            let mut st = c.prepare(&format!(
                "SELECT {ENTRY_COLS} FROM files WHERE folder_id = ?1 AND sequence > ?2 ORDER BY sequence LIMIT ?3"
            ))?;
            st.query_map(params![folder, since as i64, limit as i64], |r| entry_from_row(r, 0))?
                .collect()
        })
    }

    /// Up to `limit` entries changed after `since` (oldest first) without those the peer announced
    /// itself in exactly that version (echoes of what it sent), and the sequence number reached.
    pub fn entries_for_peer(
        &self,
        peer: &DeviceId,
        folder: &str,
        since: u64,
        limit: usize,
    ) -> Result<(Vec<FileEntry>, u64)> {
        self.read(|c| {
            let mut st = c.prepare_cached(&format!(
                "SELECT {ENTRY_COLS} FROM files WHERE folder_id = ?1 AND sequence > ?2 ORDER BY sequence LIMIT ?3"
            ))?;
            let entries: Vec<FileEntry> = st
                .query_map(params![folder, since as i64, limit as i64], |r| entry_from_row(r, 0))?
                .collect::<rusqlite::Result<_>>()?;
            let reached = entries.last().map(|e| e.sequence).unwrap_or(since);
            let mut theirs = c.prepare_cached(
                "SELECT version FROM remote_files WHERE device_id = ?1 AND folder_id = ?2 AND path = ?3",
            )?;
            let mut out = Vec::with_capacity(entries.len());
            for e in entries {
                let blob: Option<Vec<u8>> = theirs
                    .query_row(params![peer.as_str(), folder, e.path], |r| r.get(0))
                    .optional()?;
                if blob.and_then(|b| VersionVector::from_bytes(&b)).as_ref() != Some(&e.version) {
                    out.push(e);
                }
            }
            Ok((out, reached))
        })
    }

    pub fn max_sequence(&self, folder: &str) -> Result<u64> {
        self.read(|c| {
            c.query_row("SELECT sequence FROM folders WHERE folder_id = ?1", [folder], |r| {
                r.get::<_, i64>(0)
            })
            .map(|v| v as u64)
        })
    }

    /// Where chunks with this hash can be read locally (current files of the same folder).
    pub fn find_chunk(&self, folder: &str, hash: &[u8; 32]) -> Result<Vec<(String, u64, u32)>> {
        self.read(|c| {
            let mut st =
                c.prepare("SELECT path, offset, len FROM chunks WHERE folder_id = ?1 AND hash = ?2 LIMIT 8")?;
            st.query_map(params![folder, hash.as_slice()], |r| {
                Ok((r.get(0)?, r.get::<_, i64>(1)? as u64, r.get::<_, i64>(2)? as u32))
            })?
            .collect()
        })
    }

    /// (files, bytes) of the current, non-deleted local files.
    pub fn folder_totals(&self, folder: &str) -> Result<(u64, u64)> {
        self.read(|c| {
            c.query_row(
                "SELECT count(*), coalesce(sum(size), 0) FROM files WHERE folder_id = ?1 AND deleted = 0",
                [folder],
                |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
            )
        })
    }

    // ---- remote index ------------------------------------------------------------------------

    pub fn peer_index_state(&self, peer: &DeviceId, folder: &str) -> Result<Option<(u64, u64)>> {
        self.read(|c| {
            c.query_row(
                "SELECT index_id, max_sequence FROM peer_index_state WHERE device_id = ?1 AND folder_id = ?2",
                params![peer.as_str(), folder],
                |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
            )
            .optional()
        })
    }

    /// Forgets a peer's index of a folder (it rebuilt its index): its entries will be sent again.
    pub fn reset_remote(&self, peer: &DeviceId, folder: &str, index_id: u64) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "DELETE FROM remote_files WHERE device_id = ?1 AND folder_id = ?2",
                params![peer.as_str(), folder],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO peer_index_state VALUES (?1, ?2, ?3, 0)",
                params![peer.as_str(), folder, index_id as i64],
            )?;
            Ok(())
        })
    }

    pub fn store_remote_entries(
        &self,
        peer: &DeviceId,
        folder: &str,
        index_id: u64,
        max_sequence: u64,
        entries: &[FileEntry],
    ) -> Result<()> {
        self.write(|tx| {
            {
                let mut st = tx.prepare_cached(&format!(
                    "INSERT OR REPLACE INTO remote_files (device_id, folder_id, {ENTRY_COLS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)"
                ))?;
                for e in entries {
                    st.execute(params![
                        peer.as_str(),
                        folder,
                        e.path,
                        e.sequence as i64,
                        e.version.to_bytes(),
                        e.deleted as i64,
                        e.size as i64,
                        e.hash.map(|h| h.to_vec()),
                        chunks_to_blob(&e.chunks),
                        e.modified_ms,
                        e.modified_by as i64
                    ])?;
                }
            }
            tx.execute(
                "INSERT INTO peer_index_state VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (device_id, folder_id) DO UPDATE SET index_id = ?3, max_sequence = max(max_sequence, ?4)",
                params![peer.as_str(), folder, index_id as i64, max_sequence as i64],
            )?;
            Ok(())
        })
    }

    /// What the puller looks at in one round: every path where some peer announced a version that
    /// differs from the local one, with the local record and every peer's entry for it. The join runs
    /// inside SQLite, so a folder in sync costs one pass over its rows and nothing is copied out; before,
    /// every local and remote entry was read and decoded on every round.
    #[allow(clippy::type_complexity)]
    pub fn need_candidates(&self, folder: &str) -> Result<(HashMap<String, FileRow>, Vec<(DeviceId, FileEntry)>)> {
        self.read(|c| {
            let mut st = c.prepare_cached(
                "SELECT DISTINCT r.path FROM remote_files r
                 LEFT JOIN files f ON f.folder_id = r.folder_id AND f.path = r.path
                 WHERE r.folder_id = ?1 AND (f.version IS NULL OR f.version <> r.version)
                 ORDER BY r.path",
            )?;
            let paths: Vec<String> = st.query_map([folder], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            let mut local = HashMap::new();
            let mut remote = Vec::new();
            let mut by_path = c.prepare_cached(&format!(
                "SELECT device_id, {ENTRY_COLS} FROM remote_files WHERE folder_id = ?1 AND path = ?2 ORDER BY device_id"
            ))?;
            for p in paths {
                if let Some(row) = file_row(c, folder, &p)? {
                    local.insert(p.clone(), row);
                }
                let rows = by_path.query_map(params![folder, p], |r| {
                    Ok((r.get::<_, String>(0)?, entry_from_row(r, 1)?))
                })?;
                for row in rows {
                    let (id, e) = row?;
                    if let Some(id) = DeviceId::parse(&id) {
                        remote.push((id, e));
                    }
                }
            }
            Ok((local, remote))
        })
    }

    /// Local records of these exact paths and of everything below these directories.
    pub fn files_at(&self, folder: &str, exact: &[String], dirs: &[String]) -> Result<Vec<FileRow>> {
        self.read(|c| {
            let mut out = Vec::new();
            for p in exact {
                if let Some(r) = file_row(c, folder, p)? {
                    out.push(r);
                }
            }
            let mut st = c.prepare_cached(&format!(
                "SELECT {ENTRY_COLS}, local_size, local_mtime FROM files
                 WHERE folder_id = ?1 AND path >= ?2 AND path < ?3 ORDER BY path"
            ))?;
            for d in dirs {
                // Every path that starts with "d/": from "d/" up to, not including, "d0" ('0' is the
                // character after '/').
                let low = format!("{d}/");
                let high = format!("{d}0");
                let rows = st.query_map(params![folder, low, high], |r| {
                    Ok(FileRow {
                        entry: entry_from_row(r, 0)?,
                        local_size: r.get::<_, Option<i64>>(9)?.map(|v| v as u64),
                        local_mtime: r.get(10)?,
                    })
                })?;
                for r in rows {
                    out.push(r?);
                }
            }
            Ok(out)
        })
    }

    /// Every entry peers announced for a folder, ordered by path.
    pub fn remote_entries(&self, folder: &str) -> Result<Vec<(DeviceId, FileEntry)>> {
        self.read(|c| {
            let mut st = c.prepare(&format!(
                "SELECT device_id, {ENTRY_COLS} FROM remote_files WHERE folder_id = ?1 ORDER BY path, device_id"
            ))?;
            let rows = st.query_map([folder], |r| Ok((r.get::<_, String>(0)?, entry_from_row(r, 1)?)))?;
            let mut out = Vec::new();
            for row in rows {
                let (id, e) = row?;
                if let Some(id) = DeviceId::parse(&id) {
                    out.push((id, e));
                }
            }
            Ok(out)
        })
    }

    pub fn remote_version(&self, peer: &DeviceId, folder: &str, path: &str) -> Result<Option<VersionVector>> {
        self.read(|c| {
            let blob: Option<Vec<u8>> = c
                .query_row(
                    "SELECT version FROM remote_files WHERE device_id = ?1 AND folder_id = ?2 AND path = ?3",
                    params![peer.as_str(), folder, path],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(blob.and_then(|b| VersionVector::from_bytes(&b)))
        })
    }

    // ---- transfers ---------------------------------------------------------------------------

    /// Returns the transfer for this target (creating it) and the chunk indexes already acknowledged.
    pub fn open_transfer(&self, folder: &str, path: &str, target: &[u8; 32], total: u32, now: i64) -> Result<Vec<u32>> {
        self.write(|tx| {
            tx.execute(
                "INSERT OR IGNORE INTO transfers VALUES (?1, ?2, ?3, ?4, ?5)",
                params![folder, target.as_slice(), path, total as i64, now],
            )?;
            let mut st = tx.prepare(
                "SELECT chunk_index FROM transfer_chunks WHERE folder_id = ?1 AND target_hash = ?2 ORDER BY chunk_index",
            )?;
            st.query_map(params![folder, target.as_slice()], |r| r.get::<_, i64>(0).map(|v| v as u32))?.collect()
        })
    }

    /// Records chunks as durably written: the chunk-level acknowledgement.
    pub fn ack_chunks(&self, folder: &str, target: &[u8; 32], indexes: &[u32]) -> Result<()> {
        self.write(|tx| {
            let mut st = tx.prepare_cached("INSERT OR IGNORE INTO transfer_chunks VALUES (?1, ?2, ?3)")?;
            for i in indexes {
                st.execute(params![folder, target.as_slice(), *i as i64])?;
            }
            Ok(())
        })
    }

    pub fn unack_chunks(&self, folder: &str, target: &[u8; 32], indexes: &[u32]) -> Result<()> {
        self.write(|tx| {
            let mut st = tx.prepare_cached(
                "DELETE FROM transfer_chunks WHERE folder_id = ?1 AND target_hash = ?2 AND chunk_index = ?3",
            )?;
            for i in indexes {
                st.execute(params![folder, target.as_slice(), *i as i64])?;
            }
            Ok(())
        })
    }

    pub fn transfers(&self) -> Result<Vec<TransferRow>> {
        self.read(|c| {
            let mut st = c.prepare("SELECT folder_id, target_hash, path, total_chunks, started_ms FROM transfers")?;
            st.query_map([], |r| {
                Ok(TransferRow {
                    folder: r.get(0)?,
                    target_hash: hash_from_blob(r.get(1)?).unwrap_or([0; 32]),
                    path: r.get(2)?,
                    total_chunks: r.get::<_, i64>(3)? as u32,
                    started_ms: r.get(4)?,
                })
            })?
            .collect()
        })
    }

    // ---- history and conflicts ---------------------------------------------------------------

    pub fn history(&self, limit: usize, folder: Option<&str>) -> Result<Vec<HistoryEvent>> {
        self.read(|c| {
            let mut st = c.prepare(
                "SELECT id, at_ms, kind, folder_id, path, device_id, device_name, bytes_fetched, bytes_reused, bytes_resumed, detail
                 FROM history WHERE (?1 IS NULL OR folder_id = ?1) ORDER BY id DESC LIMIT ?2",
            )?;
            st.query_map(params![folder, limit as i64], history_from_row)?.collect()
        })
    }

    pub fn add_history(&self, ev: &HistoryEvent) -> Result<i64> {
        self.write(|tx| insert_history(tx, ev))
    }

    pub fn conflicts(&self, include_resolved: bool) -> Result<Vec<ConflictRow>> {
        self.read(|c| {
            let mut st = c.prepare(&format!(
                "SELECT {CONFLICT_COLS} FROM conflicts WHERE (?1 OR resolved_ms IS NULL) ORDER BY id DESC"
            ))?;
            st.query_map([include_resolved], conflict_from_row)?.collect()
        })
    }

    /// The open conflict of a folder for `copy_path`, if any.
    pub fn open_conflict(&self, folder: &str, copy_path: &str) -> Result<Option<ConflictRow>> {
        self.read(|c| {
            c.query_row(
                &format!(
                    "SELECT {CONFLICT_COLS} FROM conflicts WHERE folder_id = ?1 AND copy_path = ?2 AND resolved_ms IS NULL"
                ),
                params![folder, copy_path],
                conflict_from_row,
            )
            .optional()
        })
    }

    /// Versions every peer announced for one path.
    pub fn remote_versions(&self, folder: &str, path: &str) -> Result<Vec<VersionVector>> {
        self.read(|c| {
            let mut st = c.prepare_cached("SELECT version FROM remote_files WHERE folder_id = ?1 AND path = ?2")?;
            let blobs: Vec<Vec<u8>> = st
                .query_map(params![folder, path], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(blobs.iter().filter_map(|b| VersionVector::from_bytes(b)).collect())
        })
    }

    pub fn conflict(&self, id: i64) -> Result<Option<ConflictRow>> {
        self.read(|c| {
            c.query_row(
                &format!("SELECT {CONFLICT_COLS} FROM conflicts WHERE id = ?1"),
                [id],
                conflict_from_row,
            )
            .optional()
        })
    }
}

/// Local index record for one path.
pub fn file_row(c: &Connection, folder: &str, path: &str) -> rusqlite::Result<Option<FileRow>> {
    let mut st = c.prepare_cached(&format!(
        "SELECT {ENTRY_COLS}, local_size, local_mtime FROM files WHERE folder_id = ?1 AND path = ?2"
    ))?;
    st.query_row(params![folder, path], |r| {
        Ok(FileRow {
            entry: entry_from_row(r, 0)?,
            local_size: r.get::<_, Option<i64>>(9)?.map(|v| v as u64),
            local_mtime: r.get(10)?,
        })
    })
    .optional()
}

/// Takes the folder's next local sequence number.
pub fn next_sequence(tx: &Transaction<'_>, folder: &str) -> rusqlite::Result<u64> {
    tx.prepare_cached("UPDATE folders SET sequence = sequence + 1 WHERE folder_id = ?1 RETURNING sequence")?
        .query_row([folder], |r| r.get::<_, i64>(0))
        .map(|v| v as u64)
}

/// Writes a local index record (with a fresh sequence number) and replaces the chunk locations of its
/// path. `local` is (size, mtime) of the file on disk, or `None` for a deletion.
pub fn put_file(
    tx: &Transaction<'_>,
    folder: &str,
    entry: &FileEntry,
    local: Option<(u64, i64)>,
) -> rusqlite::Result<u64> {
    let seq = next_sequence(tx, folder)?;
    tx.prepare_cached(&format!(
        "INSERT OR REPLACE INTO files (folder_id, {ENTRY_COLS}, local_size, local_mtime)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)"
    ))?
    .execute(params![
        folder,
        entry.path,
        seq as i64,
        entry.version.to_bytes(),
        entry.deleted as i64,
        entry.size as i64,
        entry.hash.map(|h| h.to_vec()),
        chunks_to_blob(&entry.chunks),
        entry.modified_ms,
        entry.modified_by as i64,
        local.map(|l| l.0 as i64),
        local.map(|l| l.1)
    ])?;
    tx.prepare_cached("DELETE FROM chunks WHERE folder_id = ?1 AND path = ?2")?
        .execute(params![folder, entry.path])?;
    if !entry.deleted {
        let mut st = tx.prepare_cached("INSERT INTO chunks VALUES (?1, ?2, ?3, ?4, ?5)")?;
        let mut offset = 0i64;
        for c in &entry.chunks {
            st.execute(params![folder, c.hash.as_slice(), entry.path, offset, c.len as i64])?;
            offset += c.len as i64;
        }
    }
    Ok(seq)
}

/// Updates what the scanner saw on disk for an unchanged file (same content, new timestamp).
pub fn touch_file(tx: &Transaction<'_>, folder: &str, path: &str, size: u64, mtime: i64) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE files SET local_size = ?3, local_mtime = ?4 WHERE folder_id = ?1 AND path = ?2",
        params![folder, path, size as i64, mtime],
    )?;
    Ok(())
}

pub fn insert_history(tx: &Transaction<'_>, ev: &HistoryEvent) -> rusqlite::Result<i64> {
    tx.execute(
        "INSERT INTO history (at_ms, kind, folder_id, path, device_id, device_name, bytes_fetched, bytes_reused, bytes_resumed, detail)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            ev.at_ms,
            ev.kind,
            ev.folder,
            ev.path,
            ev.device_id,
            ev.device_name,
            ev.bytes_fetched.map(|v| v as i64),
            ev.bytes_reused.map(|v| v as i64),
            ev.bytes_resumed.map(|v| v as i64),
            ev.detail
        ],
    )?;
    Ok(tx.last_insert_rowid())
}

pub fn finish_transfer(tx: &Transaction<'_>, folder: &str, target: &[u8; 32]) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM transfer_chunks WHERE folder_id = ?1 AND target_hash = ?2",
        params![folder, target.as_slice()],
    )?;
    tx.execute(
        "DELETE FROM transfers WHERE folder_id = ?1 AND target_hash = ?2",
        params![folder, target.as_slice()],
    )?;
    Ok(())
}

/// Records a conflict, or reopens a resolved one of the same copy. False when it is already open.
#[allow(clippy::too_many_arguments)]
pub fn insert_conflict(
    tx: &Transaction<'_>,
    kind: &str,
    folder: &str,
    path: &str,
    copy_path: &str,
    kept_by: &str,
    kept_ms: i64,
    copy_by: &str,
    copy_ms: i64,
    now: i64,
) -> rusqlite::Result<bool> {
    let n = tx.execute(
        "INSERT INTO conflicts (folder_id, path, copy_path, kept_by, kept_ms, copy_by, copy_ms, detected_ms, kind)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT (folder_id, copy_path) DO UPDATE SET
           path = excluded.path, kept_by = excluded.kept_by, kept_ms = excluded.kept_ms,
           copy_by = excluded.copy_by, copy_ms = excluded.copy_ms, detected_ms = excluded.detected_ms,
           kind = excluded.kind, choice = NULL, resolved_ms = NULL, resolution = NULL
         WHERE conflicts.resolved_ms IS NOT NULL",
        params![folder, path, copy_path, kept_by, kept_ms, copy_by, copy_ms, now, kind],
    )?;
    Ok(n > 0)
}

/// Marks one conflict resolved; false when it was not open.
pub fn resolve_conflict(tx: &Transaction<'_>, id: i64, resolution: &str, now: i64) -> rusqlite::Result<bool> {
    Ok(tx.execute(
        "UPDATE conflicts SET resolved_ms = ?2, resolution = ?3 WHERE id = ?1 AND resolved_ms IS NULL",
        params![id, now, resolution],
    )? > 0)
}

/// Remembers a choice for an open conflict that is carried out by the puller.
pub fn set_conflict_choice(tx: &Transaction<'_>, id: i64, choice: &str) -> rusqlite::Result<bool> {
    Ok(tx.execute(
        "UPDATE conflicts SET choice = ?2 WHERE id = ?1 AND resolved_ms IS NULL",
        params![id, choice],
    )? > 0)
}

/// Marks open conflicts resolved. With `copy_path`, only the conflict of that copy.
pub fn resolve_conflicts(
    tx: &Transaction<'_>,
    folder: &str,
    copy_path: &str,
    resolution: &str,
    now: i64,
) -> rusqlite::Result<usize> {
    tx.execute(
        "UPDATE conflicts SET resolved_ms = ?4, resolution = ?3
         WHERE folder_id = ?1 AND copy_path = ?2 AND resolved_ms IS NULL",
        params![folder, copy_path, resolution, now],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(name: &str) -> (Db, std::path::PathBuf) {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".scratch")
            .join("unit")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        (Db::open(&dir.join("mesh.db")).unwrap(), dir)
    }

    fn entry(path: &str, by: u64) -> FileEntry {
        let mut v = VersionVector::new();
        v.increment(by, 0);
        FileEntry {
            path: path.into(),
            sequence: 0,
            version: v,
            deleted: false,
            size: 10,
            hash: Some([1; 32]),
            chunks: vec![ChunkRef { hash: [2; 32], len: 4 }, ChunkRef { hash: [3; 32], len: 6 }],
            modified_ms: 5,
            modified_by: by,
        }
    }

    #[test]
    fn files_sequences_and_chunk_locations() {
        let (db, dir) = temp_db("files");
        db.add_folder(
            &FolderRow {
                folder_id: "f".into(),
                path: "x".into(),
                index_id: 1,
                sequence: 0,
                added_ms: 0,
            },
            &[],
        )
        .unwrap();
        db.write(|tx| put_file(tx, "f", &entry("a.txt", 1), Some((10, 99))))
            .unwrap();
        db.write(|tx| put_file(tx, "f", &entry("b.txt", 1), Some((10, 99))))
            .unwrap();
        assert_eq!(db.max_sequence("f").unwrap(), 2);
        let since = db.entries_since("f", 1, 10).unwrap();
        assert_eq!(since.len(), 1);
        assert_eq!(since[0].path, "b.txt");
        assert_eq!(db.find_chunk("f", &[3; 32]).unwrap().len(), 2);
        assert_eq!(
            db.find_chunk("f", &[3; 32]).unwrap()[0].1,
            4,
            "offset of the second chunk"
        );
        let mut del = entry("a.txt", 1);
        del.deleted = true;
        del.chunks.clear();
        del.hash = None;
        db.write(|tx| put_file(tx, "f", &del, None)).unwrap();
        assert_eq!(
            db.find_chunk("f", &[3; 32]).unwrap().len(),
            1,
            "deleted file no longer offers chunks"
        );
        assert_eq!(db.folder_totals("f").unwrap(), (1, 10));
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn refuses_foreign_sqlite_files() {
        let (_db, dir) = temp_db("foreign");
        let other = dir.join("other.db");
        let c = Connection::open(&other).unwrap();
        c.execute_batch("CREATE TABLE t (x); INSERT INTO t VALUES (1);")
            .unwrap();
        drop(c);
        assert!(Db::open(&other).is_err());
        let c = Connection::open(&other).unwrap();
        let n: i64 = c.query_row("SELECT count(*) FROM t", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "left untouched");
    }

    #[test]
    fn an_index_in_the_first_format_is_upgraded_in_place() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".scratch")
            .join("unit")
            .join(format!("upgrade-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mesh.db");
        // Format 1, as 0.1.x wrote it: the same tables without the two new conflict columns.
        let v1 = SCHEMA
            .replace("  kind          TEXT NOT NULL DEFAULT 'edit',\n", "")
            .replace("  choice        TEXT,\n", "");
        assert!(!v1.contains("choice"), "the test builds the old schema");
        let c = Connection::open(&path).unwrap();
        c.execute_batch(&format!("BEGIN; {v1} PRAGMA user_version = 1; COMMIT;"))
            .unwrap();
        c.execute(
            "INSERT INTO conflicts (folder_id, path, copy_path, kept_by, kept_ms, copy_by, copy_ms, detected_ms)
             VALUES ('f', 'a.txt', 'a.sync-conflict-x.txt', 'alpha', 1, 'bravo', 2, 3)",
            [],
        )
        .unwrap();
        drop(c);
        let db = Db::open(&path).unwrap();
        let rows = db.conflicts(true).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, "edit", "earlier conflicts are edit conflicts");
        assert_eq!(rows[0].choice, None);
        let version: i64 = db
            .read(|c| c.pragma_query_value(None, "user_version", |r| r.get(0)))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        drop(db);
        // Opening again changes nothing.
        assert_eq!(Db::open(&path).unwrap().conflicts(true).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn reads_do_not_wait_for_a_long_write() {
        let (db, dir) = temp_db("readers");
        db.add_folder(
            &FolderRow {
                folder_id: "f".into(),
                path: "x".into(),
                index_id: 1,
                sequence: 0,
                added_ms: 0,
            },
            &[],
        )
        .unwrap();
        db.write(|tx| put_file(tx, "f", &entry("a.txt", 1), Some((10, 99))))
            .unwrap();
        let db = std::sync::Arc::new(db);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let writer = {
            let db = db.clone();
            std::thread::spawn(move || {
                db.write(|tx| {
                    put_file(tx, "f", &entry("b.txt", 1), Some((10, 99)))?;
                    started_tx.send(()).unwrap();
                    // A long write, like the first index of a large folder.
                    std::thread::sleep(Duration::from_millis(800));
                    Ok(())
                })
                .unwrap();
            })
        };
        started_rx.recv().unwrap();
        let t = std::time::Instant::now();
        let rows = db.files("f").unwrap();
        let waited = t.elapsed();
        assert!(
            waited < Duration::from_millis(300),
            "a read waited {waited:?} for a write in progress"
        );
        assert_eq!(rows.len(), 1, "a read sees the state before the write commits");
        writer.join().unwrap();
        assert_eq!(db.files("f").unwrap().len(), 2, "and the write afterwards");
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn transfers_remember_acknowledged_chunks() {
        let (db, dir) = temp_db("transfers");
        let t = [7u8; 32];
        assert!(db.open_transfer("f", "big.bin", &t, 10, 0).unwrap().is_empty());
        db.ack_chunks("f", &t, &[0, 1, 5]).unwrap();
        db.unack_chunks("f", &t, &[1]).unwrap();
        assert_eq!(db.open_transfer("f", "big.bin", &t, 10, 0).unwrap(), vec![0, 5]);
        db.write(|tx| finish_transfer(tx, "f", &t)).unwrap();
        assert!(db.transfers().unwrap().is_empty());
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }
}
