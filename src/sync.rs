//! The puller: decides what each folder needs from its peers and applies it.
//!
//! For every path, the newest version announced by any peer is compared with the local one: older or
//! equal is ignored, newer is applied, concurrent goes through the conflict rules (`conflict`).
//! Downloads copy every chunk already present in the folder and request only the others; verified
//! chunks are acknowledged in the index in batches, so an interrupted download resumes where the last
//! acknowledgement left it.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use crate::{
    chunker::{self, hash_bytes},
    conflict::{self, Outcome, Side},
    db::{self, FileRow, HistoryEvent},
    ids::DeviceId,
    node::{ChunkError, FolderRt, Inner, PeerConn, TransferProgress, notify_changed, scan_locked},
    pathsafe::{self, TEMP_DIR},
    proto::FileEntry,
    scan,
    util::{format_bytes, hex, now_ms, now_secs},
    vv::Order,
};

/// Chunk requests kept in flight per download.
pub const WINDOW: usize = 16;
/// Acknowledge (flush and record) after this many chunks ...
pub const ACK_EVERY_CHUNKS: usize = 64;
/// ... or after this long, whichever comes first.
pub const ACK_EVERY: Duration = Duration::from_millis(250);

#[cfg(windows)]
fn read_exact_at(f: &File, buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut done = 0;
    while done < buf.len() {
        let n = f.seek_read(&mut buf[done..], offset)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        done += n;
        offset += n as u64;
    }
    Ok(())
}

#[cfg(windows)]
fn write_all_at(f: &File, buf: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut done = 0;
    while done < buf.len() {
        let n = f.seek_write(&buf[done..], offset)?;
        done += n;
        offset += n as u64;
    }
    Ok(())
}

#[cfg(unix)]
fn read_exact_at(f: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(f, buf, offset)
}

#[cfg(unix)]
fn write_all_at(f: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(f, buf, offset)
}

/// Reads a chunk from the folder's current files by hash, verifying it. Used to serve peers and to
/// reuse local data in downloads.
pub async fn read_local_chunk(inner: &Inner, folder: &FolderRt, hash: &[u8; 32], len: u32) -> Option<Vec<u8>> {
    let locations = inner.db.find_chunk(&folder.row.folder_id, hash).ok()?;
    let root = folder.root.clone();
    let hash = *hash;
    tokio::task::spawn_blocking(move || {
        for (path, offset, l) in locations {
            if l != len {
                continue;
            }
            let Ok(full) = pathsafe::to_local(&root, &path) else {
                continue;
            };
            let Ok(f) = File::open(&full) else { continue };
            let mut buf = vec![0u8; len as usize];
            if read_exact_at(&f, &mut buf, offset).is_ok() && hash_bytes(&buf) == hash {
                return Some(buf);
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
}

/// One path that needs work.
#[derive(Clone, Debug)]
struct Need {
    remote: FileEntry,
    /// Devices that announced exactly this content.
    sources: Vec<DeviceId>,
}

fn rank(a: &FileEntry, b: &FileEntry) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    match a.version.compare(&b.version) {
        Order::Newer => Greater,
        Order::Older => Less,
        _ => {
            (!a.deleted, a.modified_ms, a.modified_by, a.hash).cmp(&(!b.deleted, b.modified_ms, b.modified_by, b.hash))
        }
    }
}

fn compute_needs(inner: &Inner, folder: &FolderRt) -> Result<Vec<Need>> {
    let started = Instant::now();
    let fid = &folder.row.folder_id;
    let local: HashMap<String, FileRow> = inner
        .db
        .files(fid)?
        .into_iter()
        .map(|r| (r.entry.path.clone(), r))
        .collect();
    let mut by_path: BTreeMap<String, Vec<(DeviceId, FileEntry)>> = BTreeMap::new();
    let mut remote_count = 0usize;
    for (dev, e) in inner.db.remote_entries(fid)? {
        remote_count += 1;
        by_path.entry(e.path.clone()).or_default().push((dev, e));
    }
    let mut needs = Vec::new();
    for (path, candidates) in by_path {
        let l = local.get(&path).map(|r| &r.entry);
        let best = candidates
            .iter()
            .filter(|(_, r)| match l {
                None => true,
                Some(l) => matches!(r.version.compare(&l.version), Order::Newer | Order::Concurrent),
            })
            .max_by(|a, b| rank(&a.1, &b.1));
        let Some((_, best)) = best else { continue };
        let sources = candidates
            .iter()
            .filter(|(_, r)| !r.deleted && r.hash == best.hash && r.hash.is_some())
            .map(|(d, _)| d.clone())
            .collect();
        needs.push(Need {
            remote: best.clone(),
            sources,
        });
    }
    // Files to fetch first, deletions last: a rename then reuses the old file's chunks.
    needs.sort_by(|a, b| {
        a.remote
            .deleted
            .cmp(&b.remote.deleted)
            .then(a.remote.path.cmp(&b.remote.path))
    });
    let files = needs.iter().filter(|n| !n.remote.deleted).count() as u64;
    let bytes = needs.iter().filter(|n| !n.remote.deleted).map(|n| n.remote.size).sum();
    *folder.need.lock().expect("need lock") = (files, bytes);
    debug!(
        folder = %fid,
        local = local.len(),
        remote = remote_count,
        needs = needs.len(),
        ms = started.elapsed().as_millis() as u64,
        "needs computed"
    );
    Ok(needs)
}

/// Runs for the life of the folder.
pub async fn puller_loop(inner: Arc<Inner>, folder: Arc<FolderRt>) {
    let mut shutdown = inner.shutdown.subscribe();
    let mut backoff: HashMap<String, (Instant, u32)> = HashMap::new();
    loop {
        tokio::select! {
            _ = folder.wake_puller.notified() => {}
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
            _ = shutdown.changed() => return,
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        for _round in 0..50 {
            let needs = match compute_needs(&inner, &folder) {
                Ok(n) => n,
                Err(e) => {
                    warn!(folder = %folder.row.folder_id, "computing needs: {e:#}");
                    break;
                }
            };
            cleanup_stale_transfers(&inner, &folder, &needs);
            let mut progressed = false;
            let round_started = Instant::now();
            let round_needs = needs.len();
            for need in needs {
                if inner.is_shutting_down() {
                    return;
                }
                let path = need.remote.path.clone();
                if backoff.get(&path).is_some_and(|(until, _)| *until > Instant::now()) {
                    continue;
                }
                match process(&inner, &folder, need).await {
                    Ok(changed) => {
                        backoff.remove(&path);
                        progressed |= changed;
                    }
                    Err(e) => {
                        let failures = backoff.get(&path).map(|b| b.1).unwrap_or(0) + 1;
                        let delay = Duration::from_secs((1u64 << failures.min(6)).min(60));
                        backoff.insert(path.clone(), (Instant::now() + delay, failures));
                        debug!(folder = %folder.row.folder_id, %path, "will retry in {delay:?}: {e:#}");
                        *folder.last_error.lock().expect("error lock") = Some(format!("{path}: {e:#}"));
                    }
                }
            }
            if round_needs > 0 {
                debug!(
                    folder = %folder.row.folder_id,
                    needs = round_needs,
                    ms = round_started.elapsed().as_millis() as u64,
                    "pull round finished"
                );
            }
            if !progressed {
                break;
            }
        }
    }
}

fn cleanup_stale_transfers(inner: &Inner, folder: &FolderRt, needs: &[Need]) {
    let Ok(transfers) = inner.db.transfers() else { return };
    for t in transfers.into_iter().filter(|t| t.folder == folder.row.folder_id) {
        if needs.iter().any(|n| n.remote.hash == Some(t.target_hash)) {
            continue;
        }
        let _ = fs::remove_file(temp_path(folder, &t.target_hash));
        let _ = inner.db.write(|tx| db::finish_transfer(tx, &t.folder, &t.target_hash));
    }
}

/// Where a relative path lives on disk, refused when the path is invalid or passes through a symbolic
/// link or junction inside the folder (a write would land outside it). Used before anything is written,
/// renamed or deleted. The error does not repeat the path: callers name it.
fn local_path(folder: &FolderRt, rel: &str) -> Result<PathBuf, pathsafe::PathError> {
    pathsafe::check_no_links(&folder.root, rel)?;
    pathsafe::to_local(&folder.root, rel)
}

fn temp_path(folder: &FolderRt, hash: &[u8; 32]) -> PathBuf {
    folder.root.join(TEMP_DIR).join(format!("{}.part", hex(&hash[..16])))
}

/// True when the file on disk is what the local index says (or absent when nothing is indexed).
fn disk_matches(full: &Path, local: Option<&FileRow>) -> Result<bool> {
    if full.is_dir() {
        bail!("a directory is in the way at {}", full.display());
    }
    Ok(match local {
        Some(r) if !r.entry.deleted => match scan::stat(full) {
            Ok((size, mtime)) => Some(size) == r.local_size && Some(mtime) == r.local_mtime,
            Err(_) => false,
        },
        _ => !full.exists(),
    })
}

fn side(e: &FileEntry) -> Side {
    Side {
        deleted: e.deleted,
        hash: e.hash,
        modified_ms: e.modified_ms,
        modified_by: e.modified_by,
    }
}

/// Handles one need. Returns true when the local index changed.
async fn process(inner: &Arc<Inner>, folder: &Arc<FolderRt>, need: Need) -> Result<bool> {
    let fid = folder.row.folder_id.clone();
    let path = need.remote.path.clone();
    // The pull loop puts the path in front of the error.
    let full = local_path(folder, &path)?;
    let local = {
        let _g = folder.lock.lock().await;
        let local = inner.db.file(&fid, &path)?;
        if !disk_matches(&full, local.as_ref())? {
            // The disk changed since the last scan: index it first, then decide again.
            scan_locked(inner, folder).await?;
            return Ok(true);
        }
        local
    };
    let order = match &local {
        None => Order::Newer,
        Some(l) => need.remote.version.compare(&l.entry.version),
    };
    match order {
        Order::Equal | Order::Older => Ok(false),
        Order::Newer => apply(inner, folder, &full, local, &need, None).await,
        Order::Concurrent => {
            let l = local.expect("concurrent implies a local version");
            resolve(inner, folder, &full, l, &need).await
        }
    }
}

fn source_label(inner: &Inner, need: &Need, fetched_from: Option<&DeviceId>) -> (Option<String>, String) {
    let maker = inner.label(need.remote.modified_by);
    match fetched_from {
        Some(d) => (Some(d.to_string()), inner.peer_name(d)),
        None => (None, maker),
    }
}

/// Applies a remote version that is newer than the local one. `merged` replaces the stored version
/// (used when a conflict was decided for the remote side).
async fn apply(
    inner: &Arc<Inner>,
    folder: &Arc<FolderRt>,
    full: &Path,
    local: Option<FileRow>,
    need: &Need,
    merged: Option<crate::vv::VersionVector>,
) -> Result<bool> {
    let fid = folder.row.folder_id.clone();
    let mut entry = need.remote.clone();
    if let Some(v) = merged {
        entry.version = v;
    }
    let had_file = local.as_ref().is_some_and(|l| !l.entry.deleted);
    if entry.deleted {
        let _g = folder.lock.lock().await;
        if !disk_matches(full, local.as_ref())? {
            return Ok(false);
        }
        if had_file {
            match fs::remove_file(full) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("deleting {}", full.display())),
            }
            prune_empty_dirs(&folder.root, full);
        }
        let now = now_ms();
        let (dev_id, _) = source_label(inner, need, need.sources.first());
        let maker = inner.label(entry.modified_by);
        inner.db.write(|tx| {
            db::put_file(tx, &fid, &entry, None)?;
            db::resolve_conflicts(tx, &fid, &entry.path, &format!("conflict copy deleted on {maker}"), now)?;
            if had_file {
                db::insert_history(
                    tx,
                    &HistoryEvent {
                        at_ms: now,
                        kind: "remote-delete".into(),
                        folder: Some(fid.clone()),
                        path: Some(entry.path.clone()),
                        device_id: dev_id,
                        device_name: Some(maker.clone()),
                        detail: Some(format!("deleted on {maker}")),
                        ..Default::default()
                    },
                )?;
            }
            Ok(())
        })?;
        drop(_g);
        notify_changed(inner, folder);
        return Ok(true);
    }

    let fetched = download(inner, folder, &entry, &need.sources).await?;
    let _g = folder.lock.lock().await;
    if !disk_matches(full, local.as_ref())? {
        // Changed locally during the download: keep the partial transfer and decide again.
        return Ok(false);
    }
    let local_stat = finalize(&fetched.temp, full, entry.modified_ms)?;
    let now = now_ms();
    let maker = inner.label(entry.modified_by);
    let (dev_id, dev_name) = source_label(inner, need, fetched.source.as_ref());
    let hash = entry.hash.expect("not a deletion");
    inner.db.write(|tx| {
        db::put_file(tx, &fid, &entry, Some(local_stat))?;
        db::finish_transfer(tx, &fid, &hash)?;
        db::insert_history(
            tx,
            &HistoryEvent {
                at_ms: now,
                kind: if had_file {
                    "remote-modify".into()
                } else {
                    "remote-create".into()
                },
                folder: Some(fid.clone()),
                path: Some(entry.path.clone()),
                device_id: dev_id,
                device_name: Some(dev_name.clone()),
                bytes_fetched: Some(fetched.fetched),
                bytes_reused: Some(fetched.reused),
                bytes_resumed: Some(fetched.resumed),
                detail: Some(transfer_detail(&maker, &dev_name, entry.size, &fetched)),
                ..Default::default()
            },
        )?;
        Ok(())
    })?;
    drop(_g);
    info!(folder = %fid, path = %entry.path, fetched = fetched.fetched, reused = fetched.reused, resumed = fetched.resumed, "applied remote version");
    if !had_file
        && conflict::is_copy(&entry.path)
        && let Err(e) = note_received_copy(inner, &fid, &entry)
    {
        warn!(folder = %fid, path = %entry.path, "listing a received conflict copy: {e:#}");
    }
    notify_changed(inner, folder);
    Ok(true)
}

/// A conflict copy made on another device: list the conflict here too, so every device shows it.
fn note_received_copy(inner: &Inner, fid: &str, copy: &FileEntry) -> Result<()> {
    let Some((original, tag)) = conflict::parse_copy(&copy.path) else {
        return Ok(());
    };
    // The original may arrive after its copy; `conflict_list` fills its details in when shown.
    let (kept_by, kept_ms) = match inner.db.file(fid, &original)?.filter(|f| !f.entry.deleted) {
        Some(orig) => (inner.label(orig.entry.modified_by), orig.entry.modified_ms),
        None => (String::new(), 0),
    };
    let copy_by = inner.label_for_tag(&tag);
    let now = now_ms();
    inner.db.write(|tx| {
        if db::insert_conflict(tx, fid, &original, &copy.path, &kept_by, kept_ms, &copy_by, copy.modified_ms, now)? {
            db::insert_history(
                tx,
                &HistoryEvent {
                    at_ms: now,
                    kind: "conflict".into(),
                    folder: Some(fid.to_string()),
                    path: Some(original.clone()),
                    device_name: Some(copy_by.clone()),
                    detail: Some(format!(
                        "{original} was edited on {copy_by} and on another device at the same time; {copy_by}'s version is kept as {}",
                        copy.path
                    )),
                    ..Default::default()
                },
            )?;
        }
        Ok(())
    })
}

/// Open and (with `all`) resolved conflicts. For open ones the details of both versions are read
/// from the index, so they describe the files as they are now.
pub fn conflict_list(inner: &Inner, all: bool) -> Result<Vec<db::ConflictRow>> {
    let mut rows = inner.db.conflicts(all)?;
    for r in rows.iter_mut() {
        let current = inner.db.file(&r.folder, &r.path)?.filter(|f| !f.entry.deleted);
        let copy = inner.db.file(&r.folder, &r.copy_path)?.filter(|f| !f.entry.deleted);
        r.current_exists = current.is_some();
        r.copy_exists = copy.is_some();
        if r.resolved_ms.is_some() {
            continue;
        }
        if let Some(f) = current {
            r.kept_by = inner.label(f.entry.modified_by);
            r.kept_ms = f.entry.modified_ms;
        }
        if let Some(c) = copy {
            r.copy_ms = c.entry.modified_ms;
        }
    }
    Ok(rows)
}

fn transfer_detail(maker: &str, source: &str, size: u64, f: &Fetched) -> String {
    let mut s = format!(
        "{} file; {} transferred, {} reused",
        format_bytes(size),
        format_bytes(f.fetched),
        format_bytes(f.reused)
    );
    if f.resumed > 0 {
        s.push_str(&format!(
            ", {} already on disk from an interrupted transfer",
            format_bytes(f.resumed)
        ));
    }
    if maker != source {
        s.push_str(&format!("; changed on {maker}"));
    }
    s
}

/// Concurrent local and remote versions.
async fn resolve(inner: &Arc<Inner>, folder: &Arc<FolderRt>, full: &Path, local: FileRow, need: &Need) -> Result<bool> {
    let fid = folder.row.folder_id.clone();
    let l = local.entry.clone();
    let r = &need.remote;
    let merged = l.version.merge(&r.version);
    let local_stat = local.local_size.zip(local.local_mtime);
    match conflict::decide(&side(&l), &side(r)) {
        Outcome::Merge => {
            let _g = folder.lock.lock().await;
            if !disk_matches(full, Some(&local))? {
                return Ok(false);
            }
            let entry = FileEntry { version: merged, ..l };
            inner
                .db
                .write(|tx| db::put_file(tx, &fid, &entry, if entry.deleted { None } else { local_stat }))?;
            drop(_g);
            notify_changed(inner, folder);
            Ok(true)
        }
        Outcome::LocalWins { copy_remote: false } => {
            let _g = folder.lock.lock().await;
            if !disk_matches(full, Some(&local))? {
                return Ok(false);
            }
            let entry = FileEntry { version: merged, ..l };
            let maker = inner.label(r.modified_by);
            inner.db.write(|tx| {
                db::put_file(tx, &fid, &entry, local_stat)?;
                db::insert_history(
                    tx,
                    &HistoryEvent {
                        at_ms: now_ms(),
                        kind: "conflict-auto".into(),
                        folder: Some(fid.clone()),
                        path: Some(entry.path.clone()),
                        device_name: Some(maker.clone()),
                        detail: Some(format!(
                            "kept the edit made here; the deletion on {maker} lost (an edit beats a deletion)"
                        )),
                        ..Default::default()
                    },
                )?;
                Ok(())
            })?;
            drop(_g);
            notify_changed(inner, folder);
            Ok(true)
        }
        Outcome::RemoteWins { copy_local: false } => {
            let applied = apply(inner, folder, full, Some(local), need, Some(merged)).await?;
            if applied {
                inner.history(HistoryEvent {
                    kind: "conflict-auto".into(),
                    folder: Some(fid.clone()),
                    path: Some(r.path.clone()),
                    device_name: Some(inner.label(r.modified_by)),
                    detail: Some("the edit from the other device beat the deletion made here".into()),
                    ..Default::default()
                });
            }
            Ok(applied)
        }
        Outcome::LocalWins { copy_remote: true } => {
            // Keep ours under the name; the remote version becomes the conflict copy.
            let fetched = download(inner, folder, r, &need.sources).await?;
            let _g = folder.lock.lock().await;
            if !disk_matches(full, Some(&local))? {
                return Ok(false);
            }
            let copy_rel = free_copy_name(folder, &conflict::copy_name(&r.path, r.modified_ms, r.modified_by));
            let copy_full = local_path(folder, &copy_rel).map_err(|e| anyhow!("{copy_rel}: {e}"))?;
            let copy_stat = finalize(&fetched.temp, &copy_full, r.modified_ms)?;
            let copy_entry = new_local_entry(inner, &fid, &copy_rel, r)?;
            let entry = FileEntry {
                version: merged,
                ..l.clone()
            };
            record_conflict(
                inner,
                &fid,
                &entry,
                local_stat,
                &copy_entry,
                copy_stat,
                r.hash,
                (&l, r),
                &fetched,
            )?;
            drop(_g);
            notify_changed(inner, folder);
            Ok(true)
        }
        Outcome::RemoteWins { copy_local: true } => {
            // The remote version takes the name; ours is renamed to the conflict copy.
            let fetched = download(inner, folder, r, &need.sources).await?;
            let _g = folder.lock.lock().await;
            if !disk_matches(full, Some(&local))? {
                return Ok(false);
            }
            let copy_rel = free_copy_name(folder, &conflict::copy_name(&l.path, l.modified_ms, l.modified_by));
            let copy_full = local_path(folder, &copy_rel).map_err(|e| anyhow!("{copy_rel}: {e}"))?;
            if let Some(parent) = copy_full.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::rename(full, &copy_full).with_context(|| format!("keeping {} as {copy_rel}", l.path))?;
            let copy_stat = scan::stat(&copy_full)?;
            let new_stat = match finalize(&fetched.temp, full, r.modified_ms) {
                Ok(s) => s,
                Err(e) => {
                    // Put our version back under its name before giving up.
                    let _ = fs::rename(&copy_full, full);
                    return Err(e.into());
                }
            };
            let copy_entry = new_local_entry(inner, &fid, &copy_rel, &l)?;
            let entry = FileEntry {
                version: merged,
                ..r.clone()
            };
            record_conflict(
                inner,
                &fid,
                &entry,
                Some(new_stat),
                &copy_entry,
                copy_stat,
                r.hash,
                (r, &l),
                &fetched,
            )?;
            drop(_g);
            notify_changed(inner, folder);
            Ok(true)
        }
    }
}

/// A new local index entry for a conflict copy holding `content`'s data.
fn new_local_entry(inner: &Inner, fid: &str, rel: &str, content: &FileEntry) -> Result<FileEntry> {
    let mut version = inner.db.file(fid, rel)?.map(|r| r.entry.version).unwrap_or_default();
    version.increment(inner.short_id, now_secs());
    Ok(FileEntry {
        path: rel.to_string(),
        sequence: 0,
        version,
        deleted: false,
        size: content.size,
        hash: content.hash,
        chunks: content.chunks.clone(),
        modified_ms: content.modified_ms,
        modified_by: inner.short_id,
    })
}

#[allow(clippy::too_many_arguments)]
fn record_conflict(
    inner: &Inner,
    fid: &str,
    kept: &FileEntry,
    kept_stat: Option<(u64, i64)>,
    copy: &FileEntry,
    copy_stat: (u64, i64),
    target_hash: Option<[u8; 32]>,
    (winner, loser): (&FileEntry, &FileEntry),
    fetched: &Fetched,
) -> Result<()> {
    let now = now_ms();
    let kept_by = inner.label(winner.modified_by);
    let copy_by = inner.label(loser.modified_by);
    inner.db.write(|tx| {
        db::put_file(tx, fid, kept, kept_stat)?;
        db::put_file(tx, fid, copy, Some(copy_stat))?;
        if let Some(h) = target_hash {
            db::finish_transfer(tx, fid, &h)?;
        }
        if !db::insert_conflict(tx, fid, &kept.path, &copy.path, &kept_by, winner.modified_ms, &copy_by, loser.modified_ms, now)? {
            return Ok(());
        }
        db::insert_history(
            tx,
            &HistoryEvent {
                at_ms: now,
                kind: "conflict".into(),
                folder: Some(fid.to_string()),
                path: Some(kept.path.clone()),
                device_name: Some(copy_by.clone()),
                bytes_fetched: Some(fetched.fetched),
                bytes_reused: Some(fetched.reused),
                bytes_resumed: Some(fetched.resumed),
                detail: Some(format!(
                    "edited on {kept_by} and on {copy_by} at the same time; {kept_by}'s version keeps the name, {copy_by}'s is kept as {}",
                    copy.path
                )),
                ..Default::default()
            },
        )?;
        Ok(())
    })?;
    Ok(())
}

/// The deterministic conflict-copy name, or a numbered variant if a different file already has it.
fn free_copy_name(folder: &FolderRt, name: &str) -> String {
    let mut candidate = name.to_string();
    let mut n = 2;
    while pathsafe::to_local(&folder.root, &candidate)
        .map(|p| p.exists())
        .unwrap_or(false)
    {
        candidate = match name.rfind('.') {
            Some(i) if i > name.rfind('/').map(|j| j + 1).unwrap_or(0) => format!("{}-{n}{}", &name[..i], &name[i..]),
            _ => format!("{name}-{n}"),
        };
        n += 1;
    }
    candidate
}

fn prune_empty_dirs(root: &Path, file: &Path) {
    let mut dir = file.parent();
    while let Some(d) = dir {
        if d == root || !d.starts_with(root) || fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
}

/// Moves a finished download into place with the version's modification time.
fn finalize(temp: &Path, dest: &Path, modified_ms: i64) -> io::Result<(u64, i64)> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let epoch = std::time::SystemTime::UNIX_EPOCH;
    let when = if modified_ms >= 0 {
        epoch + Duration::from_millis(modified_ms as u64)
    } else {
        epoch
            .checked_sub(Duration::from_millis(modified_ms.unsigned_abs()))
            .unwrap_or(epoch)
    };
    OpenOptions::new()
        .write(true)
        .open(temp)?
        .set_times(fs::FileTimes::new().set_modified(when))?;
    fs::rename(temp, dest)?;
    scan::stat(dest)
}

/// What a download did.
pub struct Fetched {
    pub temp: PathBuf,
    /// Chunk bytes received from peers in this run.
    pub fetched: u64,
    /// Bytes copied from files already in the folder.
    pub reused: u64,
    /// Bytes found verified in the partial file of an earlier, interrupted run.
    pub resumed: u64,
    pub source: Option<DeviceId>,
}

struct ProgressGuard<'a> {
    inner: &'a Inner,
    key: (String, String),
}

impl Drop for ProgressGuard<'_> {
    fn drop(&mut self) {
        self.inner.transfers.lock().expect("transfers lock").remove(&self.key);
    }
}

async fn fetch_from(
    conns: Vec<Arc<PeerConn>>,
    folder: String,
    hash: [u8; 32],
    len: u32,
) -> Result<(Vec<u8>, DeviceId)> {
    let mut last = anyhow!("no connected device has this content");
    for c in conns {
        if c.is_closed() {
            continue;
        }
        match c.request_chunk(&folder, hash, len).await {
            Ok(d) => return Ok((d, c.device_id.clone())),
            Err(ChunkError::Missing) => last = anyhow!("{} no longer has the chunk", c.device_id),
            Err(e) => last = anyhow!("{}: {e}", c.device_id),
        }
    }
    Err(last)
}

/// Assembles `target` in the folder's transfer directory and verifies it.
async fn download(
    inner: &Arc<Inner>,
    folder: &Arc<FolderRt>,
    target: &FileEntry,
    sources: &[DeviceId],
) -> Result<Fetched> {
    let fid = folder.row.folder_id.clone();
    let hash = target.hash.context("a deletion has no content")?;
    fs::create_dir_all(folder.root.join(TEMP_DIR))?;
    let temp = temp_path(folder, &hash);
    let n = target.chunks.len();
    let acked = inner.db.open_transfer(&fid, &target.path, &hash, n as u32, now_ms())?;
    let file = Arc::new(
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&temp)?,
    );
    if file.metadata()?.len() != target.size {
        file.set_len(target.size)?;
    }
    let offsets = chunker::offsets(&target.chunks);
    let mut done = vec![false; n];
    let conns: Vec<Arc<PeerConn>> = sources.iter().filter_map(|d| inner.conn(d)).collect();
    let key = (fid.clone(), target.path.clone());
    inner.transfers.lock().expect("transfers lock").insert(
        key.clone(),
        TransferProgress {
            folder: fid.clone(),
            path: target.path.clone(),
            peer_id: conns.first().map(|c| c.device_id.to_string()),
            peer_name: conns.first().map(|c| inner.peer_name(&c.device_id)),
            size: target.size,
            done: 0,
            fetched: 0,
            reused: 0,
            resumed: 0,
            started_ms: now_ms(),
        },
    );
    let _progress = ProgressGuard {
        inner,
        key: key.clone(),
    };
    let update = |f: &dyn Fn(&mut TransferProgress)| {
        if let Some(p) = inner.transfers.lock().expect("transfers lock").get_mut(&key) {
            f(p);
        }
    };

    // 1. Chunks acknowledged by an earlier run: verify them in the partial file.
    let mut resumed = 0u64;
    let mut bad = Vec::new();
    for i in acked {
        let i = i as usize;
        if i >= n {
            bad.push(i as u32);
            continue;
        }
        let c = target.chunks[i];
        let mut buf = vec![0u8; c.len as usize];
        if read_exact_at(&file, &mut buf, offsets[i]).is_ok() && hash_bytes(&buf) == c.hash {
            done[i] = true;
            resumed += c.len as u64;
        } else {
            bad.push(i as u32);
        }
    }
    if !bad.is_empty() {
        inner.db.unack_chunks(&fid, &hash, &bad)?;
    }
    if resumed > 0 {
        update(&|p| {
            p.resumed = resumed;
            p.done = resumed;
        });
        inner.history(HistoryEvent {
            kind: "transfer-resumed".into(),
            folder: Some(fid.clone()),
            path: Some(target.path.clone()),
            bytes_resumed: Some(resumed),
            detail: Some(format!(
                "{} of {} verified in the partial file; requesting only the rest",
                format_bytes(resumed),
                format_bytes(target.size)
            )),
            ..Default::default()
        });
    }

    // Positions still missing, grouped by content.
    let mut groups: HashMap<[u8; 32], Vec<usize>> = HashMap::new();
    let mut done_at: HashMap<[u8; 32], u64> = HashMap::new();
    for (i, c) in target.chunks.iter().enumerate() {
        if done[i] {
            done_at.entry(c.hash).or_insert(offsets[i]);
        } else {
            groups.entry(c.hash).or_default().push(i);
        }
    }

    // 2. Chunks available locally: in the partial file itself or in the folder's files.
    let mut reused = 0u64;
    let mut acks: Vec<u32> = Vec::new();
    let hashes: Vec<[u8; 32]> = groups.keys().copied().collect();
    for h in hashes {
        let first = groups[&h][0];
        let len = target.chunks[first].len;
        let data = match done_at.get(&h) {
            Some(off) => {
                let mut buf = vec![0u8; len as usize];
                read_exact_at(&file, &mut buf, *off)
                    .ok()
                    .filter(|_| hash_bytes(&buf) == h)
                    .map(|_| buf)
            }
            None => read_local_chunk(inner, folder, &h, len).await,
        };
        if let Some(data) = data {
            for &i in &groups[&h] {
                write_all_at(&file, &data, offsets[i])?;
                done[i] = true;
                reused += len as u64;
                acks.push(i as u32);
            }
            groups.remove(&h);
        }
    }
    if !acks.is_empty() {
        let f = file.clone();
        let db = &inner.db;
        tokio::task::block_in_place(|| -> Result<()> {
            f.sync_data()?;
            db.ack_chunks(&fid, &hash, &acks)
        })?;
        acks.clear();
    }
    update(&|p| {
        p.reused = reused;
        p.done = resumed + reused;
    });

    // 3. The rest from peers, WINDOW requests in flight, acknowledged in batches.
    let mut fetched = 0u64;
    let mut done_bytes = resumed + reused;
    let mut source = None;
    if !groups.is_empty() {
        if conns.is_empty() {
            bail!(
                "no connected device has {} ({} still needed)",
                target.path,
                format_bytes(target.size - done_bytes)
            );
        }
        let mut queue: VecDeque<[u8; 32]> = {
            let mut v: Vec<([u8; 32], usize)> = groups.iter().map(|(h, idx)| (*h, idx[0])).collect();
            v.sort_by_key(|x| x.1);
            v.into_iter().map(|x| x.0).collect()
        };
        // Each task answers (chunk hash, data, device that sent it).
        #[allow(clippy::type_complexity)]
        let mut set: JoinSet<Result<([u8; 32], Vec<u8>, DeviceId)>> = JoinSet::new();
        let mut last_ack = Instant::now();
        let mut stats = FlushStats::default();
        let loop_started = Instant::now();
        loop {
            while set.len() < WINDOW {
                let Some(h) = queue.pop_front() else { break };
                let len = target.chunks[groups[&h][0]].len;
                let conns = conns.clone();
                let folder_id = fid.clone();
                set.spawn(async move { fetch_from(conns, folder_id, h, len).await.map(|(d, from)| (h, d, from)) });
            }
            let Some(joined) = set.join_next().await else { break };
            let result = joined.map_err(|e| anyhow!("chunk task failed: {e}")).and_then(|r| r);
            let (h, data, from) = match result {
                Ok(x) => x,
                Err(e) => {
                    set.abort_all();
                    flush_acks(inner, &file, &fid, &hash, &mut acks, &mut stats)?;
                    return Err(e);
                }
            };
            let len = target.chunks[groups[&h][0]].len;
            if data.len() != len as usize || hash_bytes(&data) != h {
                set.abort_all();
                flush_acks(inner, &file, &fid, &hash, &mut acks, &mut stats)?;
                bail!("{from} sent a chunk that does not match its hash; refused");
            }
            source.get_or_insert(from);
            fetched += data.len() as u64;
            for &i in &groups[&h] {
                write_all_at(&file, &data, offsets[i])?;
                acks.push(i as u32);
                done_bytes += len as u64;
            }
            update(&|p| {
                p.fetched = fetched;
                p.done = done_bytes;
            });
            if acks.len() >= ACK_EVERY_CHUNKS || last_ack.elapsed() >= ACK_EVERY {
                flush_acks(inner, &file, &fid, &hash, &mut acks, &mut stats)?;
                last_ack = Instant::now();
            }
        }
        flush_acks(inner, &file, &fid, &hash, &mut acks, &mut stats)?;
        debug!(
            path = %target.path,
            fetched,
            ms = loop_started.elapsed().as_millis() as u64,
            flushes = stats.flushes,
            flush_ms = stats.total.as_millis() as u64,
            flush_max_ms = stats.max.as_millis() as u64,
            "chunks fetched"
        );
    }

    // 4. Verify the whole file before it may replace anything.
    let f = file.clone();
    let size = target.size;
    let whole = tokio::task::spawn_blocking(move || -> io::Result<[u8; 32]> {
        let mut hasher = blake3::Hasher::new();
        let mut buf = vec![0u8; 1 << 20];
        let mut at = 0u64;
        while at < size {
            let k = ((size - at) as usize).min(buf.len());
            read_exact_at(&f, &mut buf[..k], at)?;
            hasher.update(&buf[..k]);
            at += k as u64;
        }
        Ok(*hasher.finalize().as_bytes())
    })
    .await??;
    drop(file);
    if whole != hash {
        let _ = fs::remove_file(&temp);
        inner.db.write(|tx| db::finish_transfer(tx, &fid, &hash))?;
        bail!("{} failed verification after assembly; discarded", target.path);
    }
    Ok(Fetched {
        temp,
        fetched,
        reused,
        resumed,
        source,
    })
}

/// Time the request loop spent flushing acknowledgements in one download (for the debug log).
#[derive(Default)]
struct FlushStats {
    flushes: u32,
    total: Duration,
    max: Duration,
}

fn flush_acks(
    inner: &Inner,
    file: &Arc<File>,
    fid: &str,
    hash: &[u8; 32],
    acks: &mut Vec<u32>,
    stats: &mut FlushStats,
) -> Result<()> {
    if acks.is_empty() {
        return Ok(());
    }
    let started = Instant::now();
    tokio::task::block_in_place(|| -> Result<()> {
        file.sync_data()?;
        inner.db.ack_chunks(fid, hash, acks)
    })?;
    let took = started.elapsed();
    stats.flushes += 1;
    stats.total += took;
    stats.max = stats.max.max(took);
    acks.clear();
    Ok(())
}

/// What a person chose for a conflict.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Choice {
    /// Keep the file under the original name; delete the conflict copy.
    KeepCurrent,
    /// Replace the file with the conflict copy.
    KeepCopy,
    /// Keep both files as they are.
    KeepBoth,
}

/// Applies a person's choice for a conflict and records it.
pub async fn resolve_choice(inner: &Arc<Inner>, id: i64, choice: Choice) -> Result<()> {
    let c = inner.db.conflict(id)?.ok_or_else(|| anyhow!("no conflict {id}"))?;
    if c.resolved_ms.is_some() {
        bail!(
            "conflict {id} is already resolved ({})",
            c.resolution.unwrap_or_default()
        );
    }
    let folder = inner
        .folder(&c.folder)
        .ok_or_else(|| anyhow!("folder {} is not shared here", c.folder))?;
    let p = local_path(&folder, &c.path).map_err(|e| anyhow!("{}: {e}", c.path))?;
    let copy = local_path(&folder, &c.copy_path).map_err(|e| anyhow!("{}: {e}", c.copy_path))?;
    let _g = folder.lock.lock().await;
    let text = match choice {
        Choice::KeepCurrent => {
            match fs::remove_file(&copy) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).context("deleting the conflict copy"),
            }
            format!("kept {}; deleted {}", c.path, c.copy_path)
        }
        Choice::KeepCopy => {
            if !copy.exists() {
                bail!("the conflict copy {} no longer exists", c.copy_path);
            }
            fs::rename(&copy, &p).context("replacing the file with the conflict copy")?;
            format!("replaced {} with {}", c.path, c.copy_path)
        }
        Choice::KeepBoth => format!("kept both {} and {}", c.path, c.copy_path),
    };
    scan_locked(inner, &folder).await?;
    let now = now_ms();
    inner.db.write(|tx| {
        tx.execute(
            "UPDATE conflicts SET resolved_ms = ?2, resolution = ?3 WHERE id = ?1",
            rusqlite::params![id, now, text],
        )?;
        db::insert_history(
            tx,
            &HistoryEvent {
                at_ms: now,
                kind: "conflict-resolved".into(),
                folder: Some(c.folder.clone()),
                path: Some(c.path.clone()),
                device_id: Some(inner.device_id.to_string()),
                device_name: Some(inner.name.clone()),
                detail: Some(text.clone()),
                ..Default::default()
            },
        )?;
        Ok(())
    })?;
    Ok(())
}
