//! Folder scan: turns what is on disk into index versions.
//!
//! A file whose size and modification time match the index is skipped without reading it. Any other
//! file is chunked and hashed; a new hash is a new version (`vv[me] += 1`). Indexed files that are gone
//! become tombstones. Created and modified files get sequence numbers before the deletions of the same
//! scan, so peers see "new file" before "old file deleted" and a rename reuses local chunks.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use anyhow::{Result, bail};
use serde::Serialize;

use crate::{
    chunker,
    db::{self, Db, FileRow, FolderRow, HistoryEvent},
    ids::ShortId,
    pathsafe::{self, TEMP_DIR},
    proto::FileEntry,
    util::now_secs,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
    Created,
    Modified,
    Deleted,
}

#[derive(Clone, Debug, Serialize)]
pub struct Change {
    pub path: String,
    pub kind: ChangeKind,
    pub size: u64,
}

#[derive(Debug, Default, Serialize)]
pub struct ScanOutcome {
    pub changes: Vec<Change>,
    pub unchanged: usize,
    /// Unchanged files whose size or time on disk changed (their record was updated, not their version).
    pub touched: usize,
    /// Files that could not be indexed this time, with the reason (unsupported name, busy, unreadable).
    pub skipped: Vec<(String, String)>,
}

/// Size and modification time (ns since the Unix epoch) of a file.
pub fn stat(path: &Path) -> std::io::Result<(u64, i64)> {
    let m = fs::metadata(path)?;
    let mtime = m
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    Ok((m.len(), mtime))
}

struct Walk {
    files: Vec<(String, PathBuf, u64, i64)>,
    skipped: Vec<(String, String)>,
    /// Relative directories that could not be read: files below them are not treated as deleted.
    unreadable: Vec<String>,
}

fn walk(root: &Path) -> Walk {
    let mut out = Walk {
        files: Vec::new(),
        skipped: Vec::new(),
        unreadable: Vec::new(),
    };
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rel_dir = pathsafe::from_local(root, &dir).unwrap_or_default();
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) => {
                out.unreadable.push(rel_dir.clone());
                out.skipped.push((rel_dir, format!("directory unreadable: {e}")));
                continue;
            }
        };
        let mut sorted: Vec<_> = entries.filter_map(|e| e.ok()).collect();
        sorted.sort_by_key(|e| e.file_name());
        for entry in sorted {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if dir == root && entry.file_name().to_string_lossy().eq_ignore_ascii_case(TEMP_DIR) {
                continue;
            }
            if ft.is_symlink() {
                out.skipped
                    .push((path.display().to_string(), "symbolic links are not synced".into()));
                continue;
            }
            if ft.is_dir() {
                stack.push(path);
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            let Some(rel) = pathsafe::from_local(root, &path) else {
                out.skipped.push((
                    path.display().to_string(),
                    "name cannot be synced to other systems".into(),
                ));
                continue;
            };
            match stat(&path) {
                Ok((size, mtime)) => out.files.push((rel, path, size, mtime)),
                Err(e) => out.skipped.push((rel, format!("unreadable: {e}"))),
            }
        }
    }
    out
}

/// Scans one folder and writes every change to the index in one transaction.
pub fn scan(db: &Db, folder: &FolderRow, me: ShortId, me_name: &str, me_id: &str, now_ms: i64) -> Result<ScanOutcome> {
    let root = Path::new(&folder.path);
    if !root.is_dir() {
        bail!(
            "folder {} is missing or not a directory: {}; nothing was marked deleted",
            folder.folder_id,
            folder.path
        );
    }
    let first_scan = folder.sequence == 0;
    let existing: HashMap<String, FileRow> = db
        .files(&folder.folder_id)?
        .into_iter()
        .map(|r| (r.entry.path.clone(), r))
        .collect();
    let walked = walk(root);
    let mut outcome = ScanOutcome {
        skipped: walked.skipped,
        ..Default::default()
    };
    let mut seen = HashSet::new();
    // (new entry, local size and modification time if the file exists, kind of change)
    #[allow(clippy::type_complexity)]
    let mut updates: Vec<(FileEntry, Option<(u64, i64)>, ChangeKind)> = Vec::new();
    let mut touches: Vec<(String, u64, i64)> = Vec::new();

    for (rel, full, size, mtime) in walked.files {
        seen.insert(rel.clone());
        let old = existing.get(&rel);
        if let Some(o) = old
            && !o.entry.deleted
            && o.local_size == Some(size)
            && o.local_mtime == Some(mtime)
        {
            outcome.unchanged += 1;
            continue;
        }
        let manifest = match chunker::chunk_file(&full) {
            Ok(m) => m,
            Err(e) => {
                outcome.skipped.push((rel, format!("unreadable: {e}")));
                continue;
            }
        };
        // The file changed while it was being read: leave it for the next scan.
        match stat(&full) {
            Ok((s, m)) if s == size && m == mtime && manifest.size == size => {}
            _ => {
                outcome.skipped.push((rel, "changed while being read".into()));
                continue;
            }
        }
        if let Some(o) = old
            && !o.entry.deleted
            && o.entry.hash == Some(manifest.hash)
        {
            touches.push((rel, size, mtime));
            outcome.unchanged += 1;
            continue;
        }
        let mut version = old.map(|o| o.entry.version.clone()).unwrap_or_default();
        version.increment(me, now_secs());
        let kind = match old {
            Some(o) if !o.entry.deleted => ChangeKind::Modified,
            _ => ChangeKind::Created,
        };
        let entry = FileEntry {
            path: rel,
            sequence: 0,
            version,
            deleted: false,
            size,
            hash: Some(manifest.hash),
            chunks: manifest.chunks,
            modified_ms: mtime / 1_000_000,
            modified_by: me,
        };
        updates.push((entry, Some((size, mtime)), kind));
    }

    for (path, row) in &existing {
        if row.entry.deleted || seen.contains(path) {
            continue;
        }
        let under_unreadable = walked
            .unreadable
            .iter()
            .any(|d| d.is_empty() || path.starts_with(&format!("{d}/")));
        if under_unreadable {
            continue;
        }
        let mut version = row.entry.version.clone();
        version.increment(me, now_secs());
        let entry = FileEntry {
            path: path.clone(),
            sequence: 0,
            version,
            deleted: true,
            size: 0,
            hash: None,
            chunks: Vec::new(),
            modified_ms: now_ms,
            modified_by: me,
        };
        updates.push((entry, None, ChangeKind::Deleted));
    }

    outcome.touched = touches.len();
    if updates.is_empty() && touches.is_empty() {
        return Ok(outcome);
    }
    let folder_id = folder.folder_id.clone();
    let total_bytes: u64 = updates.iter().map(|u| u.0.size).sum();
    let count = updates.len();
    db.write(|tx| {
        for (path, size, mtime) in &touches {
            db::touch_file(tx, &folder_id, path, *size, *mtime)?;
        }
        for (entry, local, kind) in &updates {
            db::put_file(tx, &folder_id, entry, *local)?;
            if !first_scan {
                db::insert_history(
                    tx,
                    &HistoryEvent {
                        at_ms: now_ms,
                        kind: format!(
                            "local-{}",
                            match kind {
                                ChangeKind::Created => "create",
                                ChangeKind::Modified => "modify",
                                ChangeKind::Deleted => "delete",
                            }
                        ),
                        folder: Some(folder_id.clone()),
                        path: Some(entry.path.clone()),
                        device_id: Some(me_id.to_string()),
                        device_name: Some(me_name.to_string()),
                        detail: (!entry.deleted).then(|| crate::util::format_bytes(entry.size)),
                        ..Default::default()
                    },
                )?;
            }
        }
        if first_scan && count > 0 {
            db::insert_history(
                tx,
                &HistoryEvent {
                    at_ms: now_ms,
                    kind: "folder-indexed".into(),
                    folder: Some(folder_id.clone()),
                    device_id: Some(me_id.to_string()),
                    device_name: Some(me_name.to_string()),
                    detail: Some(format!("{count} files, {}", crate::util::format_bytes(total_bytes))),
                    ..Default::default()
                },
            )?;
        }
        Ok(())
    })?;
    outcome.changes = updates
        .into_iter()
        .map(|(e, _, kind)| Change {
            path: e.path,
            kind,
            size: e.size,
        })
        .collect();
    Ok(outcome)
}
