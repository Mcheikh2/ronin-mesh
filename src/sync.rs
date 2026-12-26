//! The puller: decides what each folder needs from its peers and applies it.
//!
//! For every path, the newest version announced by any peer is compared with the local one: older or
//! equal is ignored, newer is applied, concurrent goes through the conflict rules (`conflict`).
//! Downloads copy every chunk already present in the folder and request only the others; verified
//! chunks are acknowledged in the index in batches, so an interrupted download resumes where the last
//! acknowledgement left it.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use tokio::{sync::mpsc, task::JoinSet};
use tracing::{debug, info, warn};

use crate::{
    chunker::{self, hash_bytes},
    conflict::{self, Outcome, Side},
    db::{self, FileRow, HistoryEvent},
    ids::DeviceId,
    node::{ChunkError, FolderRt, Inner, PeerConn, TransferProgress, blocking, notify_changed, scan_paths_locked},
    pathsafe::{self, CaseClash, TEMP_DIR},
    proto::FileEntry,
    scan,
    util::{format_bytes, hex, now_ms, now_secs},
    vv::{Order, VersionVector},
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

/// Reads a chunk from the folder's current files by hash, verifying it (index and disk: call it off
/// the async workers). Used to serve peers and to reuse local data in downloads.
pub fn read_local_chunk_now(inner: &Inner, folder: &FolderRt, hash: &[u8; 32], len: u32) -> Option<Vec<u8>> {
    let locations = inner.db.find_chunk(&folder.row.folder_id, hash).ok()?;
    for (path, offset, l) in locations {
        if l != len {
            continue;
        }
        let Ok(full) = pathsafe::to_local(&folder.root, &path) else {
            continue;
        };
        let Ok(f) = File::open(&full) else { continue };
        let mut buf = vec![0u8; len as usize];
        if read_exact_at(&f, &mut buf, offset).is_ok() && hash_bytes(&buf) == *hash {
            return Some(buf);
        }
    }
    None
}

/// Runs the puller's index and file system work in place, with the async worker handing its other
/// tasks to another thread meanwhile (`tokio::task::block_in_place`; the daemon's runtime has
/// several workers). Work that answers requests goes to the blocking pool instead (`node::blocking`).
fn off_worker<T>(f: impl FnOnce() -> T) -> T {
    tokio::task::block_in_place(f)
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

/// What handling one need did.
#[derive(Debug)]
enum Step {
    /// The local index changed.
    Changed,
    /// Nothing changed now; the need is looked at again in a later round.
    Unchanged,
    /// Waits for the person; the reason is listed with the folder.
    Blocked(String),
}

impl From<bool> for Step {
    fn from(changed: bool) -> Step {
        if changed { Step::Changed } else { Step::Unchanged }
    }
}

/// What a pull round knows about all of its needs while it handles one of them.
struct Round {
    /// The round's deletions, by path: a new name that differs from one of them only in letter case
    /// is a rename on a file system that treats the two names as one.
    deletions: HashMap<String, Need>,
}

fn compute_needs(inner: &Inner, folder: &FolderRt) -> Result<Vec<Need>> {
    let started = Instant::now();
    let fid = &folder.row.folder_id;
    // Only the paths where a peer's version differs from the local one (`Db::need_candidates`).
    let (local, remote) = inner.db.need_candidates(fid)?;
    let remote_count = remote.len();
    let mut by_path: BTreeMap<String, Vec<(DeviceId, FileEntry)>> = BTreeMap::new();
    for (dev, e) in remote {
        by_path.entry(e.path.clone()).or_default().push((dev, e));
    }
    let paths = by_path.len();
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
    debug!(
        folder = %fid,
        paths,
        remote = remote_count,
        needs = needs.len(),
        ms = started.elapsed().as_millis() as u64,
        "needs computed"
    );
    Ok(needs)
}

/// Needs handled at once in a pull round: their downloads run side by side, and their index and file
/// steps take the folder lock one at a time. Before, a round handled one need after another.
pub const PARALLEL_NEEDS: usize = 8;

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
            if folder.retry_now.swap(false, std::sync::atomic::Ordering::Relaxed) {
                // A device connected: what failed while it was away is tried again now.
                backoff.clear();
            }
            let f = folder.clone();
            let needs = match blocking(&inner, move |i| {
                let needs = compute_needs(i, &f)?;
                cleanup_stale_transfers(i, &f, &needs);
                Ok(needs)
            })
            .await
            {
                Ok(n) => n,
                Err(e) => {
                    warn!(folder = %folder.row.folder_id, "computing needs: {e:#}");
                    break;
                }
            };
            let wanted: HashMap<String, (bool, u64)> = needs
                .iter()
                .map(|n| (n.remote.path.clone(), (n.remote.deleted, n.remote.size)))
                .collect();
            folder
                .blocked
                .lock()
                .expect("blocked lock")
                .retain(|p, _| wanted.contains_key(p));
            set_need_counts(&folder, &wanted, &HashSet::new());
            let round = Arc::new(Round {
                deletions: needs
                    .iter()
                    .filter(|n| n.remote.deleted)
                    .map(|n| (n.remote.path.clone(), n.clone()))
                    .collect(),
            });
            let mut tally = Tally::default();
            let round_started = Instant::now();
            let round_needs = needs.len();
            // Files to fetch first, several at a time; deletions after all of them, one at a time (a
            // rename's new name reuses the old file's chunks before the old file is deleted).
            let (fetches, deletions): (Vec<Need>, Vec<Need>) = needs.into_iter().partition(|n| !n.remote.deleted);
            for (batch, at_once) in [(fetches, PARALLEL_NEEDS), (deletions, 1)] {
                if !run_needs(&inner, &folder, &round, batch, at_once, &mut backoff, &mut tally).await {
                    return;
                }
            }
            set_need_counts(&folder, &wanted, &tally.changed);
            let progressed = tally.progressed;
            let f = folder.clone();
            let closed = blocking(&inner, move |i| close_case_conflicts(i, &f, &wanted, &tally.looked_at)).await;
            if let Err(e) = closed {
                warn!(folder = %folder.row.folder_id, "closing name conflicts: {e:#}");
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

/// What a round's needs did.
#[derive(Default)]
struct Tally {
    progressed: bool,
    /// Paths handled without an error...
    looked_at: HashSet<String>,
    /// ...and those of them that changed the index.
    changed: HashSet<String>,
}

/// What two needs handled at once may not share: a name, ignoring letter case (a file system may treat
/// the two as one), and content (a transfer's partial file and record belong to its hash).
fn busy_keys(need: &Need) -> Vec<String> {
    let mut keys = vec![format!("name:{}", need.remote.path.to_lowercase())];
    if let Some(h) = need.remote.hash {
        keys.push(format!("hash:{}", hex(&h)));
    }
    keys
}

/// Handles `needs`, at most `at_once` at a time. False when the device is shutting down.
async fn run_needs(
    inner: &Arc<Inner>,
    folder: &Arc<FolderRt>,
    round: &Arc<Round>,
    needs: Vec<Need>,
    at_once: usize,
    backoff: &mut HashMap<String, (Instant, u32)>,
    tally: &mut Tally,
) -> bool {
    let mut queue: VecDeque<Need> = needs.into();
    // Needs waiting for one with the same name or content to finish, by key.
    let mut parked: HashMap<String, VecDeque<Need>> = HashMap::new();
    let mut busy: HashSet<String> = HashSet::new();
    let mut running: JoinSet<(String, Result<Step>)> = JoinSet::new();
    let mut keys_of: HashMap<tokio::task::Id, Vec<String>> = HashMap::new();
    loop {
        while running.len() < at_once {
            let Some(need) = queue.pop_front() else { break };
            let path = need.remote.path.clone();
            if backoff.get(&path).is_some_and(|(until, _)| *until > Instant::now()) {
                continue;
            }
            let keys = busy_keys(&need);
            if let Some(k) = keys.iter().find(|k| busy.contains(*k)) {
                parked.entry(k.clone()).or_default().push_back(need);
                continue;
            }
            busy.extend(keys.iter().cloned());
            let (inner, folder, round) = (inner.clone(), folder.clone(), round.clone());
            let task = running.spawn(async move {
                let step = process(&inner, &folder, need, &round).await;
                (path, step)
            });
            keys_of.insert(task.id(), keys);
        }
        if running.is_empty() {
            if parked.is_empty() {
                return true;
            }
            // Nothing runs, so nothing is busy: what waited may start.
            queue.extend(parked.drain().flat_map(|(_, q)| q));
            continue;
        }
        let Some(joined) = running.join_next_with_id().await else {
            return true;
        };
        let (id, outcome) = match joined {
            Ok((id, out)) => (id, Some(out)),
            Err(e) => {
                warn!(folder = %folder.row.folder_id, "a pull task failed: {e}");
                (e.id(), None)
            }
        };
        for k in keys_of.remove(&id).unwrap_or_default() {
            busy.remove(&k);
            if let Some(q) = parked.get_mut(&k) {
                if let Some(n) = q.pop_front() {
                    queue.push_front(n);
                }
                if q.is_empty() {
                    parked.remove(&k);
                }
            }
        }
        if inner.is_shutting_down() {
            running.abort_all();
            return false;
        }
        if let Some((path, step)) = outcome {
            note_step(folder, backoff, tally, path, step);
        }
    }
}

/// Records what handling one need did.
fn note_step(
    folder: &FolderRt,
    backoff: &mut HashMap<String, (Instant, u32)>,
    tally: &mut Tally,
    path: String,
    step: Result<Step>,
) {
    match step {
        Ok(step) => {
            backoff.remove(&path);
            let mut blocked = folder.blocked.lock().expect("blocked lock");
            match step {
                Step::Blocked(why) => {
                    blocked.insert(path, why);
                    return;
                }
                Step::Changed => {
                    tally.progressed = true;
                    tally.changed.insert(path.clone());
                }
                Step::Unchanged => {}
            }
            blocked.remove(&path);
            tally.looked_at.insert(path);
        }
        Err(e) => {
            let failures = backoff.get(&path).map(|b| b.1).unwrap_or(0) + 1;
            let delay = Duration::from_secs((1u64 << failures.min(6)).min(60));
            backoff.insert(path.clone(), (Instant::now() + delay, failures));
            debug!(folder = %folder.row.folder_id, %path, "will retry in {delay:?}: {e:#}");
            if e.downcast_ref::<pathsafe::PathError>() == Some(&pathsafe::PathError::Link) {
                // Nothing is written through a link: the file is listed as blocked, not as one still
                // being received.
                folder
                    .blocked
                    .lock()
                    .expect("blocked lock")
                    .insert(path.clone(), format!("{e}"));
            }
            *folder.last_error.lock().expect("error lock") = Some(format!("{path}: {e:#}"));
        }
    }
}

/// Files and bytes still to receive: wanted, not deletions, not applied in this round, not blocked.
fn set_need_counts(folder: &FolderRt, wanted: &HashMap<String, (bool, u64)>, applied: &HashSet<String>) {
    let blocked = folder.blocked.lock().expect("blocked lock");
    let (mut files, mut bytes) = (0u64, 0u64);
    for (path, (deleted, size)) in wanted {
        if !deleted && !applied.contains(path) && !blocked.contains_key(path) {
            files += 1;
            bytes += size;
        }
    }
    *folder.need.lock().expect("need lock") = (files, bytes);
}

/// Closes this folder's name conflicts (kind `case`) that no longer stand: no peer offers the name
/// any more, or it was handled in this round without clashing.
fn close_case_conflicts(
    inner: &Inner,
    folder: &FolderRt,
    wanted: &HashMap<String, (bool, u64)>,
    looked_at: &HashSet<String>,
) -> Result<()> {
    let fid = &folder.row.folder_id;
    for c in inner.db.conflicts(false)? {
        if c.kind != "case" || &c.folder != fid {
            continue;
        }
        if wanted.contains_key(&c.copy_path) && !looked_at.contains(&c.copy_path) {
            continue;
        }
        let now = now_ms();
        let text = format!("{} and {} no longer clash here; nothing to decide", c.copy_path, c.path);
        inner.db.write(|tx| {
            if db::resolve_conflict(tx, c.id, &text, now)? {
                db::insert_history(
                    tx,
                    &HistoryEvent {
                        at_ms: now,
                        kind: "conflict-resolved".into(),
                        folder: Some(fid.clone()),
                        path: Some(c.copy_path.clone()),
                        detail: Some(text.clone()),
                        ..Default::default()
                    },
                )?;
            }
            Ok(())
        })?;
    }
    Ok(())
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

/// True when the disk agrees with the local index about `rel`. Where the index has no file, the disk
/// agrees when no entry has exactly this name: a name that differs only in letter case is another
/// file to this check (`pathsafe::case_clash` deals with it), so a deletion is not held up by it.
fn disk_matches(folder: &FolderRt, rel: &str, full: &Path, local: Option<&FileRow>) -> Result<bool> {
    if full.is_dir() && pathsafe::case_clash(&folder.root, rel).is_none() {
        bail!("a directory is in the way at {}", full.display());
    }
    Ok(match local {
        Some(r) if !r.entry.deleted => match scan::stat(full) {
            Ok((size, mtime)) => Some(size) == r.local_size && Some(mtime) == r.local_mtime,
            Err(_) => false,
        },
        _ => !full.exists() || pathsafe::case_clash(&folder.root, rel).is_some(),
    })
}

/// True when a new file may be moved to `rel`: nothing at all is there, not even a name the file
/// system treats as the same, and no folder above it is spelt differently. Checked under the folder
/// lock right before the move, so a clashing name that appeared during a download is never replaced.
fn free_here(folder: &FolderRt, rel: &str, full: &Path) -> bool {
    fs::symlink_metadata(full).is_err() && pathsafe::case_clash(&folder.root, rel).is_none()
}

/// Sets a file's modification time (milliseconds since the Unix epoch).
fn set_modified(path: &Path, modified_ms: i64) -> io::Result<()> {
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
        .open(path)?
        .set_times(fs::FileTimes::new().set_modified(when))
}

fn side(e: &FileEntry) -> Side {
    Side {
        deleted: e.deleted,
        hash: e.hash,
        modified_ms: e.modified_ms,
        modified_by: e.modified_by,
    }
}

/// Handles one need.
async fn process(inner: &Arc<Inner>, folder: &Arc<FolderRt>, need: Need, round: &Round) -> Result<Step> {
    let fid = folder.row.folder_id.clone();
    let path = need.remote.path.clone();
    /// What the index and the disk say before anything is done.
    enum Seen {
        Clash(CaseClash),
        Differs,
        Agrees(Option<FileRow>),
    }
    let guard = folder.lock.lock().await;
    let (full, seen) = off_worker(|| -> Result<(PathBuf, Seen)> {
        // The pull loop puts the path in front of the error.
        let full = local_path(folder, &path)?;
        let local = inner.db.file(&fid, &path)?;
        let live_here = local.as_ref().is_some_and(|l| !l.entry.deleted);
        if !need.remote.deleted
            && !live_here
            && let Some(clash) = pathsafe::case_clash(&folder.root, &path)
        {
            return Ok((full, Seen::Clash(clash)));
        }
        let seen = if disk_matches(folder, &path, &full, local.as_ref())? {
            Seen::Agrees(local)
        } else {
            Seen::Differs
        };
        Ok((full, seen))
    })?;
    let local = match seen {
        Seen::Clash(clash) => {
            drop(guard);
            return handle_clash(inner, folder, need, clash, round).await;
        }
        Seen::Differs => {
            // The disk changed since the last scan: index this path first, then decide again. A scan
            // that finds nothing new would only be repeated (it was, up to 50 times every 5 seconds,
            // for a name that differed only in case): the need waits for its retry delay instead, with
            // the reason shown on the folder.
            let outcome = scan_paths_locked(inner, folder, BTreeSet::from([path.clone()])).await?;
            if outcome.changes.is_empty() && outcome.touched == 0 {
                bail!("the file on disk does not match the index and a rescan found nothing new");
            }
            return Ok(Step::Changed);
        }
        Seen::Agrees(local) => local,
    };
    drop(guard);
    let order = match &local {
        None => Order::Newer,
        Some(l) => need.remote.version.compare(&l.entry.version),
    };
    match order {
        Order::Equal | Order::Older => Ok(Step::Unchanged),
        Order::Newer => apply(inner, folder, &full, local, &need, None).await.map(Step::from),
        Order::Concurrent => {
            let l = local.expect("concurrent implies a local version");
            resolve(inner, folder, &full, l, &need).await.map(Step::from)
        }
    }
}

/// `rel` with its clashing part spelt as on this disk.
fn local_spelling(clash: &CaseClash, rel: &str) -> String {
    let rest: Vec<&str> = rel.split('/').skip(clash.component + 1).collect();
    if rest.is_empty() {
        clash.on_disk.clone()
    } else {
        format!("{}/{}", clash.on_disk, rest.join("/"))
    }
}

/// A peer offers a name that this file system treats as the same as one already here (they differ
/// in letter case). A rename that only changes case is applied as a rename; anything else becomes a
/// conflict of kind `case` that waits for the person, without rescanning the folder meanwhile.
async fn handle_clash(
    inner: &Arc<Inner>,
    folder: &Arc<FolderRt>,
    need: Need,
    clash: CaseClash,
    round: &Round,
) -> Result<Step> {
    let fid = folder.row.folder_id.clone();
    let r = &need.remote;
    let file_level = clash.is_file(&r.path);
    if file_level && let Some(deletion) = round.deletions.get(&clash.on_disk) {
        let old = off_worker(|| inner.db.file(&fid, &clash.on_disk))?.filter(|f| !f.entry.deleted);
        if let Some(old) = old
            && deletion.remote.version.compare(&old.entry.version) == Order::Newer
        {
            return case_rename(inner, folder, &need, old, deletion).await;
        }
    }
    let here = local_spelling(&clash, &r.path);
    let conflict = off_worker(|| -> Result<db::ConflictRow> {
        match inner.db.open_conflict(&fid, &r.path)? {
            Some(c) => Ok(c),
            None => record_case_conflict(inner, &fid, r, &here),
        }
    })?;
    match conflict.choice.as_deref() {
        Some("keep-copy") if file_level => case_take_theirs(inner, folder, &need, &conflict).await,
        Some("keep-both") => case_keep_both(inner, folder, &need, &conflict, &here, file_level).await,
        _ => Ok(Step::Blocked(format!(
            "{} differs from {} here only in letter case; waiting for a decision",
            r.path, clash.on_disk
        ))),
    }
}

fn record_case_conflict(inner: &Inner, fid: &str, r: &FileEntry, here: &str) -> Result<db::ConflictRow> {
    let (kept_by, kept_ms) = match inner.db.file(fid, here)?.filter(|f| !f.entry.deleted) {
        Some(l) => (inner.label(l.entry.modified_by), l.entry.modified_ms),
        None => (inner.name.clone(), 0),
    };
    let copy_by = inner.label(r.modified_by);
    let now = now_ms();
    inner.db.write(|tx| {
        if db::insert_conflict(
            tx,
            "case",
            fid,
            here,
            &r.path,
            &kept_by,
            kept_ms,
            &copy_by,
            r.modified_ms,
            now,
        )? {
            db::insert_history(
                tx,
                &HistoryEvent {
                    at_ms: now,
                    kind: "case-conflict".into(),
                    folder: Some(fid.to_string()),
                    path: Some(r.path.clone()),
                    device_name: Some(copy_by.clone()),
                    detail: Some(format!(
                        "{copy_by} has {} and this device has {here}: the names differ only in letter case and this \
                         file system keeps one of them; choose which to keep",
                        r.path
                    )),
                    ..Default::default()
                },
            )?;
        }
        Ok(())
    })?;
    inner
        .db
        .open_conflict(fid, &r.path)?
        .ok_or_else(|| anyhow!("the conflict for {} was not recorded", r.path))
}

/// A deletion of `e` made on this device.
fn tombstone(inner: &Inner, path: &str, version: &VersionVector) -> FileEntry {
    let mut version = version.clone();
    version.increment(inner.short_id, now_secs());
    FileEntry {
        path: path.to_string(),
        sequence: 0,
        version,
        deleted: true,
        size: 0,
        hash: None,
        chunks: Vec::new(),
        modified_ms: now_ms(),
        modified_by: inner.short_id,
    }
}

/// A rename that only changes letter case (`Plan.md` to `plan.md`), on a file system where both names
/// are one file: renamed in place, content reused, both index entries written together. Before, the
/// old name was deleted first and the content fetched again.
async fn case_rename(
    inner: &Arc<Inner>,
    folder: &Arc<FolderRt>,
    need: &Need,
    old: FileRow,
    deletion: &Need,
) -> Result<Step> {
    let fid = folder.row.folder_id.clone();
    let r = &need.remote;
    let old_rel = old.entry.path.clone();
    let old_full = local_path(folder, &old_rel).map_err(|e| anyhow!("{old_rel}: {e}"))?;
    let new_full = local_path(folder, &r.path)?;
    let fetched = if r.hash.is_some() && r.hash == old.entry.hash {
        None
    } else {
        Some(download(inner, folder, r, &need.sources).await?)
    };
    let _g = folder.lock.lock().await;
    off_worker(|| -> Result<Step> {
        if inner.db.file(&fid, &old_rel)?.as_ref() != Some(&old)
            || !disk_matches(folder, &old_rel, &old_full, Some(&old))?
        {
            return Ok(Step::Unchanged);
        }
        let stat = match &fetched {
            None => {
                fs::rename(&old_full, &new_full).with_context(|| format!("renaming {old_rel} to {}", r.path))?;
                set_modified(&new_full, r.modified_ms)?;
                scan::stat(&new_full)?
            }
            Some(f) => {
                fs::remove_file(&old_full).with_context(|| format!("replacing {old_rel}"))?;
                finalize(&f.temp, &new_full, r.modified_ms)?
            }
        };
        let (dev_id, dev_name) = source_label(inner, need, fetched.as_ref().and_then(|f| f.source.as_ref()));
        let maker = inner.label(r.modified_by);
        let (sent, reused, resumed) = fetched
            .as_ref()
            .map(|f| (f.fetched, f.reused, f.resumed))
            .unwrap_or((0, r.size, 0));
        let now = now_ms();
        inner.db.write(|tx| {
            db::put_file(tx, &fid, r, Some(stat))?;
            db::put_file(tx, &fid, &deletion.remote, None)?;
            if fetched.is_some()
                && let Some(h) = r.hash
            {
                db::finish_transfer(tx, &fid, &h)?;
            }
            db::insert_history(
                tx,
                &HistoryEvent {
                    at_ms: now,
                    kind: "remote-create".into(),
                    folder: Some(fid.clone()),
                    path: Some(r.path.clone()),
                    device_id: dev_id,
                    device_name: Some(dev_name.clone()),
                    bytes_fetched: Some(sent),
                    bytes_reused: Some(reused),
                    bytes_resumed: Some(resumed),
                    detail: Some(format!(
                        "renamed from {old_rel} (only the letter case changed); {} transferred{}",
                        format_bytes(sent),
                        if maker != dev_name {
                            format!("; changed on {maker}")
                        } else {
                            String::new()
                        }
                    )),
                    ..Default::default()
                },
            )?;
            Ok(())
        })?;
        info!(folder = %fid, from = %old_rel, to = %r.path, fetched = sent, "applied a rename that only changes case");
        notify_changed(inner, folder);
        Ok(Step::Changed)
    })
}

/// The person chose the other device's name (`keep-copy` on a name conflict): the file here is
/// replaced by theirs under their spelling, and the old spelling is deleted on every device.
async fn case_take_theirs(
    inner: &Arc<Inner>,
    folder: &Arc<FolderRt>,
    need: &Need,
    c: &db::ConflictRow,
) -> Result<Step> {
    let fid = folder.row.folder_id.clone();
    let r = &need.remote;
    let old_full = local_path(folder, &c.path).map_err(|e| anyhow!("{}: {e}", c.path))?;
    let new_full = local_path(folder, &r.path)?;
    let fetched = download(inner, folder, r, &need.sources).await?;
    let _g = folder.lock.lock().await;
    off_worker(|| -> Result<Step> {
        let Some(old) = inner.db.file(&fid, &c.path)?.filter(|f| !f.entry.deleted) else {
            return Ok(Step::Unchanged);
        };
        if !disk_matches(folder, &c.path, &old_full, Some(&old))? {
            return Ok(Step::Unchanged);
        }
        // Moved aside first, so that a failure can put it back.
        let aside = folder
            .root
            .join(TEMP_DIR)
            .join(format!("{}.aside", hex(&crate::util::random_bytes::<8>())));
        fs::rename(&old_full, &aside).with_context(|| format!("moving {} aside", c.path))?;
        let stat = match finalize(&fetched.temp, &new_full, r.modified_ms) {
            Ok(s) => s,
            Err(e) => {
                let _ = fs::rename(&aside, &old_full);
                return Err(e.into());
            }
        };
        let _ = fs::remove_file(&aside);
        let gone = tombstone(inner, &old.entry.path, &old.entry.version);
        let now = now_ms();
        let text = format!(
            "replaced {} with {} from {}; {} is deleted on every device",
            c.path, r.path, c.copy_by, c.path
        );
        let hash = r.hash.context("a deletion has no content")?;
        inner.db.write(|tx| {
            db::put_file(tx, &fid, r, Some(stat))?;
            db::put_file(tx, &fid, &gone, None)?;
            db::finish_transfer(tx, &fid, &hash)?;
            db::resolve_conflict(tx, c.id, &text, now)?;
            db::insert_history(
                tx,
                &HistoryEvent {
                    at_ms: now,
                    kind: "conflict-resolved".into(),
                    folder: Some(fid.clone()),
                    path: Some(r.path.clone()),
                    device_id: Some(inner.device_id.to_string()),
                    device_name: Some(inner.name.clone()),
                    bytes_fetched: Some(fetched.fetched),
                    bytes_reused: Some(fetched.reused),
                    bytes_resumed: Some(fetched.resumed),
                    detail: Some(text.clone()),
                    ..Default::default()
                },
            )?;
            Ok(())
        })?;
        notify_changed(inner, folder);
        Ok(Step::Changed)
    })
}

/// The person chose to keep both: the other device's file is kept here under a name that does not
/// clash (its own name inside the folder as spelt here, or `name.case-conflict-DEVICE.ext`), and its
/// clashing name is deleted on every device, which moves the file to the new name everywhere.
async fn case_keep_both(
    inner: &Arc<Inner>,
    folder: &Arc<FolderRt>,
    need: &Need,
    c: &db::ConflictRow,
    here: &str,
    file_level: bool,
) -> Result<Step> {
    let fid = folder.row.folder_id.clone();
    let r = &need.remote;
    let fetched = download(inner, folder, r, &need.sources).await?;
    let _g = folder.lock.lock().await;
    off_worker(|| -> Result<Step> {
        let free = |rel: &str| {
            pathsafe::to_local(&folder.root, rel)
                .map(|p| free_here(folder, rel, &p))
                .unwrap_or(false)
        };
        let target = if !file_level && free(here) {
            here.to_string()
        } else {
            let base = if file_level { r.path.as_str() } else { here };
            free_copy_name(folder, &conflict::case_copy_name(base, r.modified_by))
        };
        let target_full = local_path(folder, &target).map_err(|e| anyhow!("{target}: {e}"))?;
        if !free_here(folder, &target, &target_full) {
            return Ok(Step::Unchanged);
        }
        let stat = finalize(&fetched.temp, &target_full, r.modified_ms)?;
        let kept = new_local_entry(inner, &fid, &target, r)?;
        let merged = inner
            .db
            .remote_versions(&fid, &r.path)?
            .iter()
            .fold(VersionVector::new(), |a, v| a.merge(v));
        let gone = tombstone(inner, &r.path, &merged);
        let now = now_ms();
        let text = format!(
            "kept both: {} from {} is now {target}, next to {}",
            r.path, c.copy_by, c.path
        );
        let hash = r.hash.context("a deletion has no content")?;
        inner.db.write(|tx| {
            db::put_file(tx, &fid, &kept, Some(stat))?;
            db::put_file(tx, &fid, &gone, None)?;
            db::finish_transfer(tx, &fid, &hash)?;
            db::resolve_conflict(tx, c.id, &text, now)?;
            db::insert_history(
                tx,
                &HistoryEvent {
                    at_ms: now,
                    kind: "conflict-resolved".into(),
                    folder: Some(fid.clone()),
                    path: Some(target.clone()),
                    device_id: Some(inner.device_id.to_string()),
                    device_name: Some(inner.name.clone()),
                    bytes_fetched: Some(fetched.fetched),
                    bytes_reused: Some(fetched.reused),
                    bytes_resumed: Some(fetched.resumed),
                    detail: Some(text.clone()),
                    ..Default::default()
                },
            )?;
            Ok(())
        })?;
        notify_changed(inner, folder);
        Ok(Step::Changed)
    })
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
        return off_worker(|| -> Result<bool> {
            if !disk_matches(folder, &entry.path, full, local.as_ref())? {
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
            notify_changed(inner, folder);
            Ok(true)
        });
    }

    let fetched = download(inner, folder, &entry, &need.sources).await?;
    let _g = folder.lock.lock().await;
    off_worker(|| -> Result<bool> {
        if !disk_matches(folder, &entry.path, full, local.as_ref())?
            || (!had_file && !free_here(folder, &entry.path, full))
        {
            // Changed locally during the download, or a name that clashes appeared: keep the partial
            // transfer and decide again.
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
        info!(folder = %fid, path = %entry.path, fetched = fetched.fetched, reused = fetched.reused, resumed = fetched.resumed, "applied remote version");
        if !had_file
            && conflict::is_copy(&entry.path)
            && let Err(e) = note_received_copy(inner, &fid, &entry)
        {
            warn!(folder = %fid, path = %entry.path, "listing a received conflict copy: {e:#}");
        }
        notify_changed(inner, folder);
        Ok(true)
    })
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
        if db::insert_conflict(
            tx,
            "edit",
            fid,
            &original,
            &copy.path,
            &kept_by,
            kept_ms,
            &copy_by,
            copy.modified_ms,
            now,
        )? {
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
        if r.kind == "case" {
            // The other name is not on this device; the conflict stays open while a peer offers it.
            r.current_exists = current.is_some();
            r.copy_exists = r.resolved_ms.is_none();
            if r.resolved_ms.is_none()
                && let Some(f) = current
            {
                r.kept_by = inner.label(f.entry.modified_by);
                r.kept_ms = f.entry.modified_ms;
            }
            continue;
        }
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
            off_worker(|| -> Result<bool> {
                if !disk_matches(folder, &l.path, full, Some(&local))? {
                    return Ok(false);
                }
                let entry = FileEntry { version: merged, ..l };
                inner
                    .db
                    .write(|tx| db::put_file(tx, &fid, &entry, if entry.deleted { None } else { local_stat }))?;
                notify_changed(inner, folder);
                Ok(true)
            })
        }
        Outcome::LocalWins { copy_remote: false } => {
            let _g = folder.lock.lock().await;
            off_worker(|| -> Result<bool> {
                if !disk_matches(folder, &l.path, full, Some(&local))? {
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
                notify_changed(inner, folder);
                Ok(true)
            })
        }
        Outcome::RemoteWins { copy_local: false } => {
            let applied = apply(inner, folder, full, Some(local), need, Some(merged)).await?;
            if applied {
                off_worker(|| {
                    inner.history(HistoryEvent {
                        kind: "conflict-auto".into(),
                        folder: Some(fid.clone()),
                        path: Some(r.path.clone()),
                        device_name: Some(inner.label(r.modified_by)),
                        detail: Some("the edit from the other device beat the deletion made here".into()),
                        ..Default::default()
                    })
                });
            }
            Ok(applied)
        }
        Outcome::LocalWins { copy_remote: true } => {
            // Keep ours under the name; the remote version becomes the conflict copy.
            let fetched = download(inner, folder, r, &need.sources).await?;
            let _g = folder.lock.lock().await;
            off_worker(|| -> Result<bool> {
                if !disk_matches(folder, &l.path, full, Some(&local))? {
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
                notify_changed(inner, folder);
                Ok(true)
            })
        }
        Outcome::RemoteWins { copy_local: true } => {
            // The remote version takes the name; ours is renamed to the conflict copy.
            let fetched = download(inner, folder, r, &need.sources).await?;
            let _g = folder.lock.lock().await;
            off_worker(|| -> Result<bool> {
                if !disk_matches(folder, &l.path, full, Some(&local))? {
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
                notify_changed(inner, folder);
                Ok(true)
            })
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
        if !db::insert_conflict(
            tx,
            "edit",
            fid,
            &kept.path,
            &copy.path,
            &kept_by,
            winner.modified_ms,
            &copy_by,
            loser.modified_ms,
            now,
        )? {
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
    set_modified(temp, modified_ms)?;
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

/// What `prepare_download` found before any chunk is requested.
struct Prepared {
    file: Arc<File>,
    /// Chunk positions still missing, by content.
    groups: HashMap<[u8; 32], Vec<usize>>,
    resumed: u64,
    reused: u64,
}

/// Opens the partial file, verifies the chunks an earlier run acknowledged, and copies the chunks found
/// in the partial file itself or in the folder's files. Blocking: index and disk.
fn prepare_download(
    inner: &Inner,
    folder: &FolderRt,
    target: &FileEntry,
    temp: &Path,
    offsets: &[u64],
    key: &(String, String),
    conns: &[Arc<PeerConn>],
) -> Result<Prepared> {
    let fid = &folder.row.folder_id;
    let hash = target.hash.context("a deletion has no content")?;
    let n = target.chunks.len();
    fs::create_dir_all(folder.root.join(TEMP_DIR))?;
    let acked = inner.db.open_transfer(fid, &target.path, &hash, n as u32, now_ms())?;
    let file = Arc::new(
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(temp)?,
    );
    if file.metadata()?.len() != target.size {
        file.set_len(target.size)?;
    }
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
    let update = |f: &dyn Fn(&mut TransferProgress)| {
        if let Some(p) = inner.transfers.lock().expect("transfers lock").get_mut(key) {
            f(p);
        }
    };
    let mut done = vec![false; n];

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
        inner.db.unack_chunks(fid, &hash, &bad)?;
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
            None => read_local_chunk_now(inner, folder, &h, len),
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
        file.sync_data()?;
        inner.db.ack_chunks(fid, &hash, &acks)?;
    }
    update(&|p| {
        p.reused = reused;
        p.done = resumed + reused;
    });
    Ok(Prepared {
        file,
        groups,
        resumed,
        reused,
    })
}

/// Chunks the request loop hands to the writer of one download.
enum ToWriter {
    /// A verified chunk and where it goes: (chunk index, offset) for each position with this content.
    Chunk { data: Vec<u8>, at: Vec<(u32, u64)> },
    /// Every chunk arrived: make the file durable; no acknowledgement is needed any more.
    Complete,
}

/// Chunks queued for the writer at most; the request loop waits when the writer is this far behind.
const WRITER_QUEUE: usize = 64;

/// What one download's writer did (for the debug log).
#[derive(Default)]
struct WriterStats {
    flushes: u32,
    total: Duration,
    max: Duration,
}

/// Starts the writer of one download on the blocking pool: it writes received chunks into the
/// partial file and, every ACK_EVERY_CHUNKS chunks or ACK_EVERY, makes them durable and records them
/// in the index (the acknowledgement an interrupted transfer resumes from). Before, the request loop
/// did this itself and requested nothing new while a flush waited for the disk or for another write
/// in the index. If the channel closes without `Complete` (the transfer stopped part-way), every
/// chunk written is acknowledged.
fn spawn_writer(
    inner: Arc<Inner>,
    file: Arc<File>,
    fid: String,
    hash: [u8; 32],
) -> (mpsc::Sender<ToWriter>, tokio::task::JoinHandle<Result<WriterStats>>) {
    let (tx, mut rx) = mpsc::channel::<ToWriter>(WRITER_QUEUE);
    let task = tokio::task::spawn_blocking(move || -> Result<WriterStats> {
        let mut stats = WriterStats::default();
        let mut acks: Vec<u32> = Vec::new();
        let mut last = Instant::now();
        loop {
            match rx.blocking_recv() {
                Some(ToWriter::Chunk { data, at }) => {
                    for (i, offset) in at {
                        write_all_at(&file, &data, offset)?;
                        acks.push(i);
                    }
                    if acks.len() >= ACK_EVERY_CHUNKS || last.elapsed() >= ACK_EVERY {
                        flush_acks(&inner, &file, &fid, &hash, &mut acks, &mut stats)?;
                        last = Instant::now();
                    }
                }
                Some(ToWriter::Complete) => {
                    file.sync_data()?;
                    return Ok(stats);
                }
                None => {
                    flush_acks(&inner, &file, &fid, &hash, &mut acks, &mut stats)?;
                    return Ok(stats);
                }
            }
        }
    });
    (tx, task)
}

fn flush_acks(
    inner: &Inner,
    file: &File,
    fid: &str,
    hash: &[u8; 32],
    acks: &mut Vec<u32>,
    stats: &mut WriterStats,
) -> Result<()> {
    if acks.is_empty() {
        return Ok(());
    }
    let started = Instant::now();
    file.sync_data()?;
    inner.db.ack_chunks(fid, hash, acks)?;
    let took = started.elapsed();
    stats.flushes += 1;
    stats.total += took;
    stats.max = stats.max.max(took);
    acks.clear();
    Ok(())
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
    let temp = temp_path(folder, &hash);
    let offsets = chunker::offsets(&target.chunks);
    let conns: Vec<Arc<PeerConn>> = sources.iter().filter_map(|d| inner.conn(d)).collect();
    let key = (fid.clone(), target.path.clone());
    let _progress = ProgressGuard {
        inner,
        key: key.clone(),
    };
    // 1 and 2: the partial file, what an earlier run acknowledged, chunks found locally.
    let Prepared {
        file,
        groups,
        resumed,
        reused,
    } = off_worker(|| prepare_download(inner, folder, target, &temp, &offsets, &key, &conns))?;
    let update = |f: &dyn Fn(&mut TransferProgress)| {
        if let Some(p) = inner.transfers.lock().expect("transfers lock").get_mut(&key) {
            f(p);
        }
    };

    // 3. The rest from peers, WINDOW requests in flight; the writer stores what arrives.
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
        let (writer, written) = spawn_writer(inner.clone(), file.clone(), fid.clone(), hash);
        // Time the request loop waited for the writer (it only waits when the queue is full).
        let mut waited = Duration::ZERO;
        let loop_started = Instant::now();
        let received: Result<()> = loop {
            while set.len() < WINDOW {
                let Some(h) = queue.pop_front() else { break };
                let len = target.chunks[groups[&h][0]].len;
                let conns = conns.clone();
                let folder_id = fid.clone();
                set.spawn(async move { fetch_from(conns, folder_id, h, len).await.map(|(d, from)| (h, d, from)) });
            }
            let Some(joined) = set.join_next().await else {
                break Ok(());
            };
            let (h, data, from) = match joined.map_err(|e| anyhow!("chunk task failed: {e}")).and_then(|r| r) {
                Ok(x) => x,
                Err(e) => break Err(e),
            };
            let len = target.chunks[groups[&h][0]].len;
            if data.len() != len as usize || hash_bytes(&data) != h {
                break Err(anyhow!("{from} sent a chunk that does not match its hash; refused"));
            }
            source.get_or_insert(from);
            fetched += data.len() as u64;
            let at: Vec<(u32, u64)> = groups[&h].iter().map(|&i| (i as u32, offsets[i])).collect();
            done_bytes += len as u64 * at.len() as u64;
            update(&|p| {
                p.fetched = fetched;
                p.done = done_bytes;
            });
            let t = Instant::now();
            let handed = writer.send(ToWriter::Chunk { data, at }).await;
            waited += t.elapsed();
            if handed.is_err() {
                // The writer stopped; its error is returned below.
                break Ok(());
            }
        };
        set.abort_all();
        if received.is_ok() {
            let _ = writer.send(ToWriter::Complete).await;
        }
        drop(writer);
        let stats = written.await.map_err(|e| anyhow!("chunk writer failed: {e}"))??;
        debug!(
            path = %target.path,
            fetched,
            ms = loop_started.elapsed().as_millis() as u64,
            waited_ms = waited.as_millis() as u64,
            flushes = stats.flushes,
            flush_ms = stats.total.as_millis() as u64,
            flush_max_ms = stats.max.as_millis() as u64,
            "chunks fetched"
        );
        received?;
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
        off_worker(|| {
            let _ = fs::remove_file(&temp);
            inner.db.write(|tx| db::finish_transfer(tx, &fid, &hash))
        })?;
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
    let c = off_worker(|| inner.db.conflict(id))?.ok_or_else(|| anyhow!("no conflict {id}"))?;
    if c.resolved_ms.is_some() {
        bail!(
            "conflict {id} is already resolved ({})",
            c.resolution.unwrap_or_default()
        );
    }
    let folder = inner
        .folder(&c.folder)
        .ok_or_else(|| anyhow!("folder {} is not shared here", c.folder))?;
    if c.kind == "case" {
        return resolve_case_choice(inner, &folder, &c, choice).await;
    }
    let _g = folder.lock.lock().await;
    let text = off_worker(|| -> Result<String> {
        let p = local_path(&folder, &c.path).map_err(|e| anyhow!("{}: {e}", c.path))?;
        let copy = local_path(&folder, &c.copy_path).map_err(|e| anyhow!("{}: {e}", c.copy_path))?;
        Ok(match choice {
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
        })
    })?;
    // Only the two names changed.
    scan_paths_locked(inner, &folder, BTreeSet::from([c.path.clone(), c.copy_path.clone()])).await?;
    let now = now_ms();
    off_worker(|| {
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
        })
    })?;
    Ok(())
}

fn parent_of(rel: &str) -> &str {
    rel.rsplit_once('/').map(|x| x.0).unwrap_or("")
}

/// A choice for a name conflict (kind `case`): `path` is the name here, `copy_path` the other
/// device's name that this file system cannot hold next to it.
async fn resolve_case_choice(
    inner: &Arc<Inner>,
    folder: &Arc<FolderRt>,
    c: &db::ConflictRow,
    choice: Choice,
) -> Result<()> {
    let fid = folder.row.folder_id.clone();
    let file_level = parent_of(&c.path) == parent_of(&c.copy_path);
    match choice {
        Choice::KeepCurrent => {
            // Their name is deleted on every device; nothing changes here.
            let _g = folder.lock.lock().await;
            off_worker(|| -> Result<()> {
                let mut merged = inner
                    .db
                    .remote_versions(&fid, &c.copy_path)?
                    .iter()
                    .fold(VersionVector::new(), |a, v| a.merge(v));
                if let Some(l) = inner.db.file(&fid, &c.copy_path)? {
                    merged = merged.merge(&l.entry.version);
                }
                let gone = tombstone(inner, &c.copy_path, &merged);
                let now = now_ms();
                let text = format!("kept {}; {} is deleted on the other devices", c.path, c.copy_path);
                inner.db.write(|tx| {
                    db::put_file(tx, &fid, &gone, None)?;
                    if db::resolve_conflict(tx, c.id, &text, now)? {
                        db::insert_history(
                            tx,
                            &HistoryEvent {
                                at_ms: now,
                                kind: "conflict-resolved".into(),
                                folder: Some(fid.clone()),
                                path: Some(c.path.clone()),
                                device_id: Some(inner.device_id.to_string()),
                                device_name: Some(inner.name.clone()),
                                detail: Some(text.clone()),
                                ..Default::default()
                            },
                        )?;
                    }
                    Ok(())
                })?;
                notify_changed(inner, folder);
                Ok(())
            })?;
        }
        Choice::KeepCopy if !file_level => bail!(
            "{} is in a folder spelt {} on this device; keep both (their file moves into the folder as spelt \
             here) or keep the current one, or rename the folder on this device to take their spelling",
            c.copy_path,
            parent_of(&c.path)
        ),
        Choice::KeepCopy | Choice::KeepBoth => {
            let name = if choice == Choice::KeepCopy {
                "keep-copy"
            } else {
                "keep-both"
            };
            // Carried out by the puller once the other file's content is here.
            off_worker(|| inner.db.write(|tx| db::set_conflict_choice(tx, c.id, name)))?;
            folder.wake_puller.notify_one();
        }
    }
    Ok(())
}
