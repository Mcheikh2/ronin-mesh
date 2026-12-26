//! Folder scan: turns what is on disk into index versions.
//!
//! A file whose size and modification time match the index is skipped without reading it. Any other
//! file is chunked and hashed; a new hash is a new version (`vv[me] += 1`). Indexed files that are gone
//! become tombstones. Created and modified files get sequence numbers before the deletions of the same
//! scan, so peers see "new file" before "old file deleted" and a rename reuses local chunks.
//!
//! `scan` looks at the whole folder; `scan_paths` only at the paths the file watcher reported, with
//! the same rules, so a change costs work in proportion to what changed rather than to the folder.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs::{self, Metadata},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant, UNIX_EPOCH},
};

use anyhow::{Result, bail};
use serde::Serialize;

use crate::{
    chunker::{self, FileManifest},
    db::{self, Db, FileRow, FolderRow, HistoryEvent},
    ids::ShortId,
    pathsafe::{self, TEMP_DIR},
    proto::FileEntry,
    util::now_secs,
};

/// Files hashed at once when a scan finds several new or changed files.
pub const HASH_THREADS: usize = 4;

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
    /// Where the time went (for the debug log and the large-folder profile).
    #[serde(skip)]
    pub times: ScanTimes,
}

/// Time spent in each part of a scan.
#[derive(Clone, Copy, Debug, Default)]
pub struct ScanTimes {
    /// Reading the folder's index.
    pub load: Duration,
    /// Listing the folder and reading each file's size and time.
    pub walk: Duration,
    /// Chunking and hashing new and changed files.
    pub hash: Duration,
    /// Writing the changes to the index.
    pub write: Duration,
}

fn size_and_mtime(m: &Metadata) -> std::io::Result<(u64, i64)> {
    let mtime = m
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    Ok((m.len(), mtime))
}

/// Size and modification time (ns since the Unix epoch) of a file.
pub fn stat(path: &Path) -> std::io::Result<(u64, i64)> {
    size_and_mtime(&fs::metadata(path)?)
}

#[derive(Default)]
struct Walk {
    /// (relative path, full path, size, modification time) of every file found.
    files: Vec<(String, PathBuf, u64, i64)>,
    skipped: Vec<(String, String)>,
    /// Relative paths that could not be read: what the index has at or below them is not treated as
    /// deleted.
    unreadable: Vec<String>,
}

/// Lists the files below `start` (the folder root or a directory in it). Sizes and times come with the
/// directory listing: on Windows that needs no extra call per file (`fs::metadata` opened every file,
/// which was nearly all of an unchanged scan's time); a file whose listed values differ from the
/// index is looked at again with `stat` before it is read.
fn walk(root: &Path, start: &Path, out: &mut Walk) {
    let mut stack = vec![start.to_path_buf()];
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
                // What the index has at or below a link stays as it was: a synced folder replaced by
                // a link or a junction is not taken for deleted files (whose deletion would reach
                // every other device).
                if let Some(rel) = pathsafe::from_local(root, &path) {
                    out.unreadable.push(rel);
                }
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
                let raw = pathsafe::relative(root, &path);
                let why = match raw.as_deref().map(pathsafe::validate) {
                    Some(Err(e)) => format!("name cannot be synced: {e}"),
                    _ => "name cannot be synced to other systems".into(),
                };
                out.skipped.push((path.display().to_string(), why));
                // A file indexed under older rules whose name is refused now (C1 controls since
                // 0.1.1, direction-changing characters since 0.2.0) stays in the index as it was:
                // taken for deleted, it would be deleted on every device that still accepts it.
                if let Some(raw) = raw {
                    out.unreadable.push(raw);
                }
                continue;
            };
            match entry.metadata().and_then(|m| size_and_mtime(&m)) {
                Ok((size, mtime)) => out.files.push((rel, path, size, mtime)),
                Err(e) => out.skipped.push((rel, format!("unreadable: {e}"))),
            }
        }
    }
}

fn check_root(folder: &FolderRow) -> Result<&Path> {
    let root = Path::new(&folder.path);
    if !root.is_dir() {
        bail!(
            "folder {} is missing or not a directory: {}; nothing was marked deleted",
            folder.folder_id,
            folder.path
        );
    }
    Ok(root)
}

/// Who scans: the device's short id, name and id (for versions and history).
struct Me<'a> {
    short: ShortId,
    name: &'a str,
    id: &'a str,
}

/// Scans one folder and writes every change to the index in one transaction.
pub fn scan(db: &Db, folder: &FolderRow, me: ShortId, me_name: &str, me_id: &str, now_ms: i64) -> Result<ScanOutcome> {
    let root = check_root(folder)?;
    let mut times = ScanTimes::default();
    let started = Instant::now();
    let existing: HashMap<String, FileRow> = db
        .files(&folder.folder_id)?
        .into_iter()
        .map(|r| (r.entry.path.clone(), r))
        .collect();
    times.load = started.elapsed();
    let started = Instant::now();
    let mut walked = Walk::default();
    walk(root, root, &mut walked);
    times.walk = started.elapsed();
    let me = Me {
        short: me,
        name: me_name,
        id: me_id,
    };
    index(db, folder, existing, walked, times, &me, now_ms)
}

/// Scans only `paths` of a folder (relative files, or directories with everything below them), as the
/// file watcher reported them. A path comes out as the whole-folder scan would see it: a directory is
/// listed, a name spelt otherwise on disk (a rename that only changed letter case) or reached through a
/// link counts as gone, and the index entries at and below each path that are gone become tombstones.
pub fn scan_paths(
    db: &Db,
    folder: &FolderRow,
    paths: &BTreeSet<String>,
    me: ShortId,
    me_name: &str,
    me_id: &str,
    now_ms: i64,
) -> Result<ScanOutcome> {
    let root = check_root(folder)?;
    let mut times = ScanTimes::default();
    let started = Instant::now();
    let mut walked = Walk::default();
    let mut looked_at = Vec::new();
    // A path inside a folder that is also listed is covered by that folder's listing.
    let covered = |rel: &str| rel.match_indices('/').any(|(i, _)| paths.contains(&rel[..i]));
    let mut queue: Vec<String> = paths.iter().filter(|p| !covered(p)).rev().cloned().collect();
    let mut queued: HashSet<String> = paths.iter().cloned().collect();
    while let Some(rel) = queue.pop() {
        let rel = &rel;
        let in_temp = rel
            .split('/')
            .next()
            .is_some_and(|first| first.eq_ignore_ascii_case(TEMP_DIR));
        if in_temp || pathsafe::validate(rel).is_err() {
            continue;
        }
        let Ok(full) = pathsafe::to_local(root, rel) else {
            continue;
        };
        looked_at.push(rel.clone());
        // A link, or below one: links are not synced, and what the index has there stays as it was,
        // as in a full scan. Checked before the spelling: a link would show its target's names.
        if pathsafe::check_no_links(root, rel).is_err() {
            walked
                .skipped
                .push((full.display().to_string(), "symbolic links are not synced".into()));
            walked.unreadable.push(rel.clone());
            continue;
        }
        // Spelt otherwise on disk (letter case, or an 8.3 short name in the watcher's report): this
        // spelling is gone, and the one on disk is looked at instead.
        if let Some(clash) = pathsafe::case_clash(root, rel) {
            if queued.insert(clash.on_disk.clone()) {
                queue.push(clash.on_disk);
            }
            continue;
        }
        match fs::symlink_metadata(&full) {
            Ok(m) if m.file_type().is_symlink() => {
                walked
                    .skipped
                    .push((full.display().to_string(), "symbolic links are not synced".into()));
                walked.unreadable.push(rel.clone());
            }
            Ok(m) if m.is_dir() => walk(root, &full, &mut walked),
            Ok(m) if m.is_file() => match stat(&full) {
                Ok((size, mtime)) => walked.files.push((rel.clone(), full, size, mtime)),
                Err(e) => {
                    walked.unreadable.push(rel.clone());
                    walked.skipped.push((rel.clone(), format!("unreadable: {e}")));
                }
            },
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                walked.unreadable.push(rel.clone());
                walked.skipped.push((rel.clone(), format!("unreadable: {e}")));
            }
        }
    }
    times.walk = started.elapsed();
    let started = Instant::now();
    let existing: HashMap<String, FileRow> = db
        .files_at(&folder.folder_id, &looked_at, &looked_at)?
        .into_iter()
        .map(|r| (r.entry.path.clone(), r))
        .collect();
    times.load = started.elapsed();
    let me = Me {
        short: me,
        name: me_name,
        id: me_id,
    };
    index(db, folder, existing, walked, times, &me, now_ms)
}

/// Chunks and hashes files on a few threads; results in the order given.
/// A file's chunks and hash, and its size and time read again afterwards.
type Hashed = (std::io::Result<FileManifest>, std::io::Result<(u64, i64)>);

fn hash_files(files: &[&Path]) -> Vec<Hashed> {
    let one = |p: &Path| {
        let manifest = chunker::chunk_file(p);
        // Read again after hashing: a file that changed meanwhile is left for the next scan.
        (manifest, stat(p))
    };
    let threads = HASH_THREADS.min(files.len());
    if threads <= 1 {
        return files.iter().map(|&p| one(p)).collect();
    }
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<_>>> = Mutex::new((0..files.len()).map(|_| None).collect());
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&p) = files.get(i) else { break };
                    let r = one(p);
                    results.lock().expect("hash results")[i] = Some(r);
                }
            });
        }
    });
    results
        .into_inner()
        .expect("hash results")
        .into_iter()
        .map(|r| r.expect("every file was hashed"))
        .collect()
}

/// Compares what was found on disk with the index entries that cover it and writes the changes.
fn index(
    db: &Db,
    folder: &FolderRow,
    existing: HashMap<String, FileRow>,
    walked: Walk,
    mut times: ScanTimes,
    me: &Me<'_>,
    now_ms: i64,
) -> Result<ScanOutcome> {
    let first_scan = folder.sequence == 0;
    let mut outcome = ScanOutcome {
        skipped: walked.skipped,
        ..Default::default()
    };
    let mut seen = HashSet::new();
    // (new entry, local size and modification time if the file exists, kind of change)
    #[allow(clippy::type_complexity)]
    let mut updates: Vec<(FileEntry, Option<(u64, i64)>, ChangeKind)> = Vec::new();
    let mut touches: Vec<(String, u64, i64)> = Vec::new();

    // Files whose size or time differs from the index, looked at again with `stat` (the listing's
    // values can lag behind on Windows) and then hashed.
    let mut changed: Vec<(String, PathBuf, u64, i64)> = Vec::new();
    for (rel, full, size, mtime) in walked.files {
        if !seen.insert(rel.clone()) {
            // Found twice (a file and its folder were both looked at): one version, not two.
            continue;
        }
        let same = |o: &FileRow, size: u64, mtime: i64| {
            !o.entry.deleted && o.local_size == Some(size) && o.local_mtime == Some(mtime)
        };
        let old = existing.get(&rel);
        if old.is_some_and(|o| same(o, size, mtime)) {
            outcome.unchanged += 1;
            continue;
        }
        let (size, mtime) = match stat(&full) {
            Ok(s) => s,
            Err(e) => {
                outcome.skipped.push((rel, format!("unreadable: {e}")));
                continue;
            }
        };
        if old.is_some_and(|o| same(o, size, mtime)) {
            outcome.unchanged += 1;
            continue;
        }
        changed.push((rel, full, size, mtime));
    }

    let hashing = Instant::now();
    let paths: Vec<&Path> = changed.iter().map(|c| c.1.as_path()).collect();
    let hashed = hash_files(&paths);
    times.hash = hashing.elapsed();
    for ((rel, _full, size, mtime), (manifest, again)) in changed.into_iter().zip(hashed) {
        let old = existing.get(&rel);
        let manifest = match manifest {
            Ok(m) => m,
            Err(e) => {
                outcome.skipped.push((rel, format!("unreadable: {e}")));
                continue;
            }
        };
        // The file changed while it was being read: leave it for the next scan.
        match again {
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
        version.increment(me.short, now_secs());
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
            modified_by: me.short,
        };
        updates.push((entry, Some((size, mtime)), kind));
    }

    // What the index has at or below an unreadable path (a directory that could not be listed, a link,
    // a name no longer accepted) stays as it was. Looked up by each entry's own path and the folders
    // above it, so many such paths do not make the comparison quadratic.
    let unreadable: HashSet<&str> = walked.unreadable.iter().map(String::as_str).collect();
    let kept = |path: &str| {
        unreadable.contains("")
            || unreadable.contains(path)
            || path.match_indices('/').any(|(i, _)| unreadable.contains(&path[..i]))
    };
    let mut gone: Vec<&String> = existing
        .iter()
        .filter(|(path, row)| !row.entry.deleted && !seen.contains(*path) && !kept(path))
        .map(|(path, _)| path)
        .collect();
    gone.sort();
    for path in gone {
        let row = &existing[path];
        let mut version = row.entry.version.clone();
        version.increment(me.short, now_secs());
        let entry = FileEntry {
            path: path.clone(),
            sequence: 0,
            version,
            deleted: true,
            size: 0,
            hash: None,
            chunks: Vec::new(),
            modified_ms: now_ms,
            modified_by: me.short,
        };
        updates.push((entry, None, ChangeKind::Deleted));
    }

    outcome.touched = touches.len();
    outcome.times = times;
    if updates.is_empty() && touches.is_empty() {
        return Ok(outcome);
    }
    let started = Instant::now();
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
                        device_id: Some(me.id.to_string()),
                        device_name: Some(me.name.to_string()),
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
                    device_id: Some(me.id.to_string()),
                    device_name: Some(me.name.to_string()),
                    detail: Some(format!("{count} files, {}", crate::util::format_bytes(total_bytes))),
                    ..Default::default()
                },
            )?;
        }
        Ok(())
    })?;
    outcome.times.write = started.elapsed();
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    struct Setup {
        db: Db,
        data: PathBuf,
    }

    impl Setup {
        fn new(name: &str) -> Setup {
            let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(".scratch")
                .join("unit")
                .join(format!("scan-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            let data = dir.join("data");
            fs::create_dir_all(&data).unwrap();
            let db = Db::open(&dir.join("mesh.db")).unwrap();
            let row = FolderRow {
                folder_id: "f".into(),
                path: data.to_string_lossy().into_owned(),
                index_id: 1,
                sequence: 0,
                added_ms: 0,
            };
            db.add_folder(&row, &[]).unwrap();
            Setup { db, data }
        }

        fn write(&self, rel: &str, bytes: &[u8]) {
            let p = self.data.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, bytes).unwrap();
        }

        fn row(&self) -> FolderRow {
            self.db.folder("f").unwrap().unwrap()
        }

        fn full(&self) -> ScanOutcome {
            scan(&self.db, &self.row(), 1, "me", "id", 0).unwrap()
        }

        fn some(&self, paths: &[&str]) -> ScanOutcome {
            let paths: BTreeSet<String> = paths.iter().map(|p| p.to_string()).collect();
            scan_paths(&self.db, &self.row(), &paths, 1, "me", "id", 0).unwrap()
        }

        /// path -> (deleted, hash) for every entry of the index.
        fn index(&self) -> BTreeMap<String, (bool, Option<[u8; 32]>)> {
            self.db
                .files("f")
                .unwrap()
                .into_iter()
                .map(|r| (r.entry.path.clone(), (r.entry.deleted, r.entry.hash)))
                .collect()
        }
    }

    fn fill(s: &Setup) {
        s.write("a.txt", b"first version of a");
        s.write("b.txt", b"b, to be deleted");
        s.write("same.txt", b"written again with the same bytes");
        s.write("keep.txt", b"never touched");
        s.write("Case.txt", b"renamed to lower case");
        s.write("old/x.txt", b"in a folder that goes away");
        s.write("old/y/z.txt", b"deeper in that folder");
    }

    fn change(s: &Setup) {
        s.write("a.txt", b"second, longer version of a");
        fs::remove_file(s.data.join("b.txt")).unwrap();
        s.write("same.txt", b"written again with the same bytes");
        fs::rename(s.data.join("Case.txt"), s.data.join("case.txt")).unwrap();
        fs::remove_dir_all(s.data.join("old")).unwrap();
        s.write("new/c.txt", b"a new file in a new folder");
    }

    /// What the watcher would report for `change`.
    const REPORTED: &[&str] = &["a.txt", "b.txt", "same.txt", "Case.txt", "case.txt", "old", "new"];

    #[test]
    fn a_scan_of_the_reported_paths_indexes_what_a_full_scan_does() {
        let whole = Setup::new("whole");
        let some = Setup::new("some");
        for s in [&whole, &some] {
            fill(s);
            assert_eq!(s.full().changes.len(), 7);
            change(s);
        }
        let by_full = whole.full();
        let by_paths = some.some(REPORTED);
        assert_eq!(whole.index(), some.index());
        let kinds = |o: &ScanOutcome| {
            let mut v: Vec<(String, ChangeKind)> = o.changes.iter().map(|c| (c.path.clone(), c.kind)).collect();
            v.sort_by(|a, b| a.0.cmp(&b.0));
            v
        };
        assert_eq!(kinds(&by_full), kinds(&by_paths));
        assert_eq!(by_full.touched, 1);
        assert_eq!(by_paths.touched, 1);
        let index = some.index();
        assert!(!index["a.txt"].0);
        assert!(index["b.txt"].0);
        assert!(index["old/x.txt"].0);
        assert!(index["old/y/z.txt"].0);
        assert!(!index["new/c.txt"].0);
        assert!(!index["case.txt"].0);
        if index.contains_key("Case.txt") {
            // A file system that ignores case: the old spelling is gone.
            assert!(index["Case.txt"].0);
        }
        // Scanning the same paths again finds nothing new.
        assert!(some.some(REPORTED).changes.is_empty());
    }

    #[test]
    fn a_scan_of_some_paths_leaves_the_others_to_the_next_full_scan() {
        let s = Setup::new("others");
        fill(&s);
        s.full();
        s.write("keep.txt", b"changed without being reported");
        s.write("a.txt", b"changed and reported");
        let o = s.some(&["a.txt"]);
        assert_eq!(o.changes.len(), 1);
        assert_eq!(o.changes[0].path, "a.txt");
        let o = s.full();
        assert_eq!(o.changes.len(), 1);
        assert_eq!(o.changes[0].path, "keep.txt");
    }

    #[test]
    fn files_hashed_on_several_threads_keep_their_own_hash() {
        let s = Setup::new("threads");
        for i in 0..60 {
            let body: Vec<u8> = (0..(i * 997 + 13)).map(|b| (b * 31 + i) as u8).collect();
            s.write(&format!("d{}/f{i:03}.bin", i % 4), &body);
        }
        let o = s.full();
        assert_eq!(o.changes.len(), 60);
        for (path, (deleted, hash)) in s.index() {
            assert!(!deleted);
            let manifest = chunker::chunk_file(&s.data.join(&path)).unwrap();
            assert_eq!(hash, Some(manifest.hash), "{path}");
        }
    }

    #[test]
    fn a_new_folder_reported_with_its_files_gives_one_version_per_file() {
        let s = Setup::new("folder-and-files");
        s.full();
        s.write("photos/a.jpg", b"first picture");
        s.write("photos/b.jpg", b"second picture");
        let o = s.some(&["photos", "photos/a.jpg", "photos/b.jpg"]);
        let mut paths: Vec<&str> = o.changes.iter().map(|c| c.path.as_str()).collect();
        paths.sort();
        assert_eq!(paths, ["photos/a.jpg", "photos/b.jpg"]);
        assert_eq!(s.db.max_sequence("f").unwrap(), 2, "one sequence number per file");
    }

    /// A directory link at `link` pointing to `target`: a junction on Windows (no administrator
    /// rights needed), a symbolic link elsewhere.
    fn dir_link(link: &Path, target: &Path) {
        #[cfg(windows)]
        {
            let out = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "mklink /J failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    /// A synced folder replaced by a link (a junction on Windows) keeps its files in the index: links
    /// are not synced, and their deletion would have reached every other device.
    #[test]
    fn a_folder_replaced_by_a_link_is_not_taken_for_deleted_files() {
        let s = Setup::new("link");
        s.write("docs/a.txt", b"synced before");
        s.write("keep.txt", b"k");
        s.full();
        fs::remove_dir_all(s.data.join("docs")).unwrap();
        let elsewhere = s.data.parent().unwrap().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join("b.txt"), b"not part of the folder").unwrap();
        dir_link(&s.data.join("docs"), &elsewhere);
        for (what, o) in [
            ("docs/a.txt", s.some(&["docs/a.txt"])),
            ("docs", s.some(&["docs"])),
            ("whole folder", s.full()),
        ] {
            assert!(o.changes.is_empty(), "{what}: {:?}", o.changes);
            assert!(
                o.skipped.iter().any(|(_, why)| why.contains("link")),
                "{what}: {:?}",
                o.skipped
            );
        }
        let index = s.index();
        assert!(!index["docs/a.txt"].0, "docs/a.txt was marked deleted");
        assert!(!index.contains_key("docs/b.txt"), "a file behind the link was indexed");
        // Removing the link leaves the folder gone: now its files are deleted.
        fs::remove_dir(s.data.join("docs")).unwrap();
        let o = s.full();
        assert_eq!(o.changes.len(), 1);
        assert!(s.index()["docs/a.txt"].0);
    }

    /// A file indexed under older rules whose name this version refuses (a direction-changing
    /// character, refused since 0.2.0; C1 controls since 0.1.1) stays in the index as it was. Taken for
    /// deleted, its deletion would have reached every device that still accepts the name. Once the
    /// person renames the file, the old name is deleted and the new one synced as usual.
    #[test]
    fn a_name_refused_since_it_was_indexed_is_not_taken_for_a_deleted_file() {
        let s = Setup::new("refused-name");
        let name = "invoice\u{202E}fdp.exe";
        s.write(name, b"indexed by 0.1.1");
        s.write("keep.txt", b"k");
        s.full();
        // The record 0.1.1 wrote for it (this version's scan does not index the name).
        let full = s.data.join(name);
        let (size, mtime) = stat(&full).unwrap();
        let m = chunker::chunk_file(&full).unwrap();
        let mut version = crate::vv::VersionVector::new();
        version.increment(1, 1);
        let entry = FileEntry {
            path: name.into(),
            sequence: 0,
            version,
            deleted: false,
            size,
            hash: Some(m.hash),
            chunks: m.chunks,
            modified_ms: mtime / 1_000_000,
            modified_by: 1,
        };
        s.db.write(|tx| db::put_file(tx, "f", &entry, Some((size, mtime))))
            .unwrap();
        for (what, o) in [("whole folder", s.full()), ("by path", s.some(&[name]))] {
            assert!(o.changes.is_empty(), "{what}: {:?}", o.changes);
        }
        let o = s.full();
        assert!(
            o.skipped.iter().any(|(_, why)| why.contains("direction-changing")),
            "{:?}",
            o.skipped
        );
        assert!(!s.index()[name].0, "the file was marked deleted");
        fs::rename(&full, s.data.join("invoice.pdf")).unwrap();
        let o = s.full();
        let mut kinds: Vec<(String, ChangeKind)> = o.changes.iter().map(|c| (c.path.clone(), c.kind)).collect();
        kinds.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            kinds,
            [
                ("invoice.pdf".to_string(), ChangeKind::Created),
                (name.to_string(), ChangeKind::Deleted)
            ]
        );
    }

    #[test]
    fn paths_in_the_temp_folder_or_not_valid_are_ignored() {
        let s = Setup::new("ignored");
        s.write(&format!("{TEMP_DIR}/part"), b"a download in progress");
        s.write("ok.txt", b"ok");
        let o = s.some(&[&format!("{TEMP_DIR}/part"), "../outside.txt", "", "ok.txt"]);
        assert_eq!(o.changes.len(), 1);
        assert_eq!(o.changes[0].path, "ok.txt");
    }
}
