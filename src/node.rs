//! The daemon: listener, dialer, discovery, peer connections, index exchange, folder tasks and
//! pairing sessions. File transfer and conflict handling are in `sync`.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use tokio::{
    net::{
        TcpListener, TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::{Notify, mpsc, oneshot, watch},
};
use tracing::{debug, info, warn};

use crate::{
    bucket::TokenBucket,
    chunker,
    config::{Config, DiscoveryMode, Home},
    db::{self, Db, FolderRow, HistoryEvent, PeerRow},
    discovery::{self, Beacon, NearbyTable, Transport},
    ids::{DeviceId, Identity, PublicKey, ShortId, short_tag},
    noise::{self, Established, Receiver, Sender},
    pairing::{self, Invitation, PairError},
    pathsafe,
    proto::{self, FileEntry, FolderAnnounce, MAX_ENTRIES_PER_UPDATE, Message},
    scan,
    util::{now_ms, random_u64},
};

/// Time allowed for a handshake and the first message.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Time allowed for a chunk request to be answered (generous for slow, limited links).
pub const CHUNK_TIMEOUT: Duration = Duration::from_secs(120);
/// Chunk requests a peer may have outstanding with us before we answer "missing".
pub const MAX_SERVING: usize = 256;
/// Unauthenticated connections handled at once.
pub const MAX_HANDSHAKES: usize = 16;
/// A connection sends a `Ping` when it has sent nothing else for this long...
pub const PING_EVERY: Duration = Duration::from_secs(30);
/// ...and is closed when nothing at all arrived for this long (a peer that vanished without closing).
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(100);
/// A folder is scanned in full at least this often...
pub const FULL_SCAN_MIN: Duration = Duration::from_secs(30);
/// ...and, while its file watcher works, at most this rarely: twenty times as long as the last full
/// scan took, between the two.
pub const FULL_SCAN_MAX: Duration = Duration::from_secs(600);
/// More changed paths than this between two scans are scanned as a whole folder.
pub const MAX_DIRTY_PATHS: usize = 4096;

/// What the file watcher reported since the last scan.
#[derive(Debug, Default)]
pub struct Dirty {
    /// Relative paths of the changed entries (files or directories).
    pub paths: BTreeSet<String>,
    /// Scan the whole folder: the watcher lost events, a name could not be mapped, too many paths, or
    /// the folder was just added.
    pub full: bool,
}

/// Runs blocking work (index queries and writes, file system calls) on tokio's blocking pool, so the
/// async workers keep serving connections and the API while it waits for the index or the disk.
pub async fn blocking<T, F>(inner: &Arc<Inner>, f: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(&Arc<Inner>) -> Result<T> + Send + 'static,
{
    let inner = inner.clone();
    tokio::task::spawn_blocking(move || f(&inner))
        .await
        .map_err(|e| anyhow!("index task failed: {e}"))?
}

/// A folder's live state.
pub struct FolderRt {
    pub row: FolderRow,
    pub root: PathBuf,
    /// Serialises scanning and applying changes to the folder.
    pub lock: tokio::sync::Mutex<()>,
    pub wake_puller: Notify,
    /// Set when a paired device connects: what failed while it was away (its files could not be
    /// fetched) is tried again at once instead of after each path's retry delay.
    pub retry_now: AtomicBool,
    pub scan_requested: Notify,
    /// Current highest local sequence number; index pushers wait on it.
    pub changed: watch::Sender<u64>,
    /// (files, bytes) still needed from peers, refreshed by the puller.
    pub need: Mutex<(u64, u64)>,
    pub last_error: Mutex<Option<String>>,
    /// Whole-folder scans finished since the device started (shown in the API; tests count them).
    pub scans: AtomicU64,
    /// Scans of only some paths (what the watcher reported, or one file the puller looked at again).
    pub path_scans: AtomicU64,
    /// Paths a peer offers that wait on something other than a transfer, with the reason: a name that
    /// differs only in case from one here (a decision), or a link in the way. Not counted as needed.
    pub blocked: Mutex<std::collections::BTreeMap<String, String>>,
    /// Changes the file watcher reported, scanned by path at the next scan.
    pub dirty: Mutex<Dirty>,
    /// The file watcher is running for this folder.
    pub watching: AtomicBool,
}

/// One authenticated connection to a paired device.
pub struct PeerConn {
    pub conn_id: u64,
    pub device_id: DeviceId,
    pub remote_addr: SocketAddr,
    /// The device that opened the TCP connection; decides which of two simultaneous connections stays.
    pub dialer: DeviceId,
    pub connected_ms: i64,
    pub out: mpsc::Sender<Message>,
    pub pending: Mutex<HashMap<u32, oneshot::Sender<Option<Vec<u8>>>>>,
    pub next_req: AtomicU32,
    pub bucket: Arc<TokenBucket>,
    pub closed: watch::Sender<bool>,
    pub bytes_out: Arc<AtomicU64>,
    pub bytes_in: AtomicU64,
    pub serving: AtomicUsize,
    /// Folders this connection already asked the peer's index of.
    pub requested: Mutex<HashSet<String>>,
    /// The folders the peer announced in its latest Hello; looked at again when a folder is added here.
    pub announced: Mutex<Vec<FolderAnnounce>>,
    /// When a chunk of each folder was last sent to this peer (for the UI's map).
    pub sent_folders: Mutex<HashMap<String, Instant>>,
    /// Index entries skipped on this connection for names an earlier version accepted; the first such
    /// update is written to the history, later ones only to the debug log.
    pub skipped_entries: AtomicU64,
}

#[derive(Debug, thiserror::Error)]
pub enum ChunkError {
    #[error("peer does not have the chunk")]
    Missing,
    #[error("connection closed")]
    Closed,
    #[error("timed out")]
    Timeout,
}

impl PeerConn {
    pub fn close(&self) {
        let _ = self.closed.send(true);
    }

    pub fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    /// Queues a message that must not be lost, without blocking the caller. `try_send` drops the
    /// message when the queue is full, which it stays while a limited link carries chunks; a dropped
    /// `IndexRequest` left a folder unsynced until the connection was replaced. If the connection
    /// closes first the message is discarded with it.
    pub fn send_later(&self, msg: Message) {
        let out = self.out.clone();
        tokio::spawn(async move {
            let _ = out.send(msg).await;
        });
    }

    /// Asks the peer for a chunk and waits for the answer.
    pub async fn request_chunk(&self, folder: &str, hash: [u8; 32], len: u32) -> Result<Vec<u8>, ChunkError> {
        let id = self.next_req.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().expect("pending lock").insert(id, tx);
        let msg = Message::ChunkRequest {
            id,
            folder: folder.to_string(),
            hash,
            len,
        };
        if self.out.send(msg).await.is_err() {
            self.pending.lock().expect("pending lock").remove(&id);
            return Err(ChunkError::Closed);
        }
        match tokio::time::timeout(CHUNK_TIMEOUT, rx).await {
            Ok(Ok(Some(data))) => Ok(data),
            Ok(Ok(None)) => Err(ChunkError::Missing),
            Ok(Err(_)) => Err(ChunkError::Closed),
            Err(_) => {
                self.pending.lock().expect("pending lock").remove(&id);
                Err(ChunkError::Timeout)
            }
        }
    }
}

/// A transfer in progress, for the UI.
#[derive(Clone, Debug, Serialize)]
pub struct TransferProgress {
    pub folder: String,
    pub path: String,
    pub peer_id: Option<String>,
    pub peer_name: Option<String>,
    pub size: u64,
    pub done: u64,
    pub fetched: u64,
    pub reused: u64,
    pub resumed: u64,
    pub started_ms: i64,
}

/// Upload and download rates of one peer, sampled twice a second.
#[derive(Clone, Debug, Default, Serialize)]
pub struct RateHistory {
    /// (time ms, upload bytes/s, download bytes/s)
    pub samples: std::collections::VecDeque<(i64, f64, f64)>,
    /// Bytes sent and received over this peer's connections that have ended; the live connection's
    /// own counters are added when the totals are read.
    pub closed_out: u64,
    pub closed_in: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PairPhase {
    Connecting,
    Verifying,
    AwaitingDecision,
    Paired,
    Rejected,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PairRole {
    Inviter,
    Joiner,
}

#[derive(Debug, Serialize)]
pub struct PairSession {
    pub id: u64,
    pub role: PairRole,
    pub phase: PairPhase,
    pub sas: Option<String>,
    pub peer_name: Option<String>,
    pub peer_id: Option<String>,
    pub address: Option<String>,
    pub error: Option<String>,
    pub local_decision: Option<bool>,
    pub started_ms: i64,
    #[serde(skip)]
    pub decision_tx: Option<oneshot::Sender<bool>>,
}

#[derive(Default)]
pub struct PairingState {
    pub invitation: Option<Invitation>,
    pub sessions: Vec<PairSession>,
    pub next_id: u64,
}

/// Shared state of a running device.
pub struct Inner {
    pub home: Home,
    pub config: Config,
    pub identity: Identity,
    pub device_id: DeviceId,
    pub short_id: ShortId,
    pub name: String,
    pub db: Db,
    pub token: String,
    pub sync_addr: SocketAddr,
    pub folders: RwLock<HashMap<String, Arc<FolderRt>>>,
    pub conns: Mutex<HashMap<DeviceId, Arc<PeerConn>>>,
    pub pairing: Mutex<PairingState>,
    pub nearby: Mutex<NearbyTable>,
    pub default_limit: AtomicU64,
    pub transfers: Mutex<HashMap<(String, String), TransferProgress>>,
    pub rates: Mutex<HashMap<DeviceId, RateHistory>>,
    pub shutdown: watch::Sender<bool>,
    pub started: Instant,
    next_conn: AtomicU64,
    handshakes: AtomicUsize,
    dialing: Mutex<HashMap<DeviceId, (Instant, u32)>>,
}

/// Creates a device home: identity, configuration, API token and an empty index.
pub fn init_home(home: &Home, config: &Config) -> Result<DeviceId> {
    config.validate()?;
    std::fs::create_dir_all(&home.dir).with_context(|| format!("creating {}", home.dir.display()))?;
    if home.config_path().exists() || home.identity_path().exists() {
        bail!("{} is already initialised", home.dir.display());
    }
    let identity = Identity::generate()?;
    identity.save_new(&home.identity_path())?;
    home.save_config(config)?;
    std::fs::write(home.token_path(), crate::util::hex(&crate::util::random_bytes::<24>()))?;
    Db::open(&home.db_path())?;
    Ok(identity.device_id())
}

impl Inner {
    pub fn history(&self, ev: HistoryEvent) {
        let ev = HistoryEvent {
            at_ms: if ev.at_ms == 0 { now_ms() } else { ev.at_ms },
            ..ev
        };
        if let Err(e) = self.db.add_history(&ev) {
            warn!("history write failed: {e:#}");
        }
    }

    pub fn folder(&self, id: &str) -> Option<Arc<FolderRt>> {
        self.folders.read().expect("folders lock").get(id).cloned()
    }

    pub fn folder_list(&self) -> Vec<Arc<FolderRt>> {
        let mut v: Vec<_> = self.folders.read().expect("folders lock").values().cloned().collect();
        v.sort_by(|a, b| a.row.folder_id.cmp(&b.row.folder_id));
        v
    }

    pub fn conn(&self, id: &DeviceId) -> Option<Arc<PeerConn>> {
        self.conns.lock().expect("conns lock").get(id).cloned()
    }

    /// Name of a device from its short id: this device, a paired one, or its seven-character tag.
    pub fn label(&self, short: ShortId) -> String {
        if short == self.short_id {
            return self.name.clone();
        }
        self.db
            .peers()
            .ok()
            .and_then(|ps| {
                ps.into_iter()
                    .find(|p| p.public_key.short_id() == short)
                    .map(|p| p.name)
            })
            .unwrap_or_else(|| short_tag(short))
    }

    /// The name of the device with this seven-character tag (as found in conflict copy names).
    pub fn label_for_tag(&self, tag: &str) -> String {
        if short_tag(self.short_id) == tag {
            return self.name.clone();
        }
        self.db
            .peers()
            .ok()
            .and_then(|ps| {
                ps.into_iter()
                    .find(|p| short_tag(p.public_key.short_id()) == tag)
                    .map(|p| p.name)
            })
            .unwrap_or_else(|| tag.to_string())
    }

    pub fn peer_name(&self, id: &DeviceId) -> String {
        self.db
            .peer(id)
            .ok()
            .flatten()
            .map(|p| p.name)
            .unwrap_or_else(|| id.tag().to_string())
    }

    fn effective_limit(&self, peer: &PeerRow) -> u64 {
        peer.limit_bps
            .unwrap_or_else(|| self.default_limit.load(Ordering::Relaxed))
    }

    /// Applies limits to live connections after a change.
    pub fn refresh_limits(&self) {
        let peers = self.db.peers().unwrap_or_default();
        for p in peers {
            if let Some(c) = self.conn(&p.device_id) {
                c.bucket.set_rate(self.effective_limit(&p));
            }
        }
    }

    fn announcements(&self, peer: &DeviceId) -> Vec<FolderAnnounce> {
        self.folder_list()
            .into_iter()
            .filter(|f| self.db.shared_with(&f.row.folder_id, peer).unwrap_or(false))
            .map(|f| FolderAnnounce {
                folder: f.row.folder_id.clone(),
                index_id: f.row.index_id,
                max_sequence: *f.changed.borrow(),
            })
            .collect()
    }

    fn hello(&self, peer: &DeviceId) -> Message {
        Message::Hello {
            name: self.name.clone(),
            listen_port: Some(self.sync_addr.port()),
            folders: self.announcements(peer),
        }
    }

    pub fn is_shutting_down(&self) -> bool {
        *self.shutdown.borrow()
    }
}

/// A running device.
pub struct Node {
    pub inner: Arc<Inner>,
}

impl Node {
    /// Loads a home directory, binds the sync listener and starts every background task. The HTTP API
    /// is started separately (`api::serve`).
    pub async fn start(home: Home) -> Result<Node> {
        let config = home.load_config()?;
        let identity = Identity::load(&home.identity_path())?;
        let db = Db::open(&home.db_path())?;
        let token = home.load_token()?;
        if token.len() < 32 {
            bail!("{} is too short to be an API token", home.token_path().display());
        }
        let listener = TcpListener::bind(config.listen).await.with_context(|| {
            format!(
                "binding the sync listener on {} (is another device running?)",
                config.listen
            )
        })?;
        let sync_addr = listener.local_addr()?;
        let (shutdown, _) = watch::channel(false);
        let inner = Arc::new(Inner {
            device_id: identity.device_id(),
            short_id: identity.short_id(),
            name: config.name.clone(),
            default_limit: AtomicU64::new(config.limits.upload_bytes_per_sec),
            home,
            config,
            identity,
            db,
            token,
            sync_addr,
            folders: RwLock::new(HashMap::new()),
            conns: Mutex::new(HashMap::new()),
            pairing: Mutex::new(PairingState::default()),
            nearby: Mutex::new(NearbyTable::new(15_000)),
            transfers: Mutex::new(HashMap::new()),
            rates: Mutex::new(HashMap::new()),
            shutdown,
            started: Instant::now(),
            next_conn: AtomicU64::new(1),
            handshakes: AtomicUsize::new(0),
            dialing: Mutex::new(HashMap::new()),
        });
        for row in inner.db.folders()? {
            start_folder(&inner, row)?;
        }
        tokio::spawn(accept_loop(inner.clone(), listener));
        tokio::spawn(dial_loop(inner.clone()));
        tokio::spawn(rate_sampler(inner.clone()));
        if inner.config.discovery.mode != DiscoveryMode::Off {
            let transport = match inner.config.discovery.mode {
                DiscoveryMode::Loopback => {
                    Transport::loopback(inner.config.discovery.port, &inner.config.discovery.ports).await
                }
                DiscoveryMode::Lan => Transport::lan(inner.config.discovery.port).await,
                DiscoveryMode::Off => unreachable!(),
            }
            .with_context(|| format!("binding the discovery port {}", inner.config.discovery.port))?;
            tokio::spawn(discovery_loop(inner.clone(), transport));
        }
        info!(device = %inner.device_id, sync = %inner.sync_addr, "device started");
        Ok(Node { inner })
    }

    /// Waits until shutdown is requested.
    pub async fn wait(&self) {
        let mut rx = self.inner.shutdown.subscribe();
        while !*rx.borrow() {
            if rx.changed().await.is_err() {
                break;
            }
        }
    }
}

// ---- folders -----------------------------------------------------------------------------------

/// Registers a folder and starts its watcher, scanner and puller.
pub fn start_folder(inner: &Arc<Inner>, row: FolderRow) -> Result<Arc<FolderRt>> {
    let (changed, _) = watch::channel(row.sequence);
    let rt = Arc::new(FolderRt {
        root: PathBuf::from(&row.path),
        row,
        lock: tokio::sync::Mutex::new(()),
        wake_puller: Notify::new(),
        retry_now: AtomicBool::new(false),
        scan_requested: Notify::new(),
        changed,
        need: Mutex::new((0, 0)),
        last_error: Mutex::new(None),
        scans: AtomicU64::new(0),
        path_scans: AtomicU64::new(0),
        blocked: Mutex::new(Default::default()),
        dirty: Mutex::new(Dirty {
            full: true,
            ..Default::default()
        }),
        watching: AtomicBool::new(false),
    });
    inner
        .folders
        .write()
        .expect("folders lock")
        .insert(rt.row.folder_id.clone(), rt.clone());
    tokio::spawn(scan_loop(inner.clone(), rt.clone()));
    tokio::spawn(crate::sync::puller_loop(inner.clone(), rt.clone()));
    tokio::spawn(watch_loop(inner.clone(), rt.clone()));
    rt.scan_requested.notify_one();
    Ok(rt)
}

/// Adds a new shared folder (from the API).
pub fn add_folder(inner: &Arc<Inner>, path: &Path, folder_id: &str, peers: &[DeviceId]) -> Result<FolderRow> {
    if !proto::valid_folder_id(folder_id) {
        bail!("folder id must be 1-64 of a-z, 0-9, '-', '_' or '.', starting with a letter or digit");
    }
    let path = std::fs::canonicalize(path).with_context(|| format!("folder {} not found", path.display()))?;
    if !path.is_dir() {
        bail!("{} is not a directory", path.display());
    }
    let home = std::fs::canonicalize(&inner.home.dir).unwrap_or_else(|_| inner.home.dir.clone());
    if path.starts_with(&home) || home.starts_with(&path) {
        bail!(
            "a shared folder cannot contain, or be inside, the device's home directory {}",
            home.display()
        );
    }
    for f in inner.folder_list() {
        let other = std::fs::canonicalize(&f.root).unwrap_or_else(|_| f.root.clone());
        if f.row.folder_id == folder_id {
            bail!("folder id {folder_id} is already in use");
        }
        if path.starts_with(&other) || other.starts_with(&path) {
            bail!("{} overlaps the shared folder {}", path.display(), f.row.folder_id);
        }
    }
    for p in peers {
        if inner.db.peer(p)?.is_none() {
            bail!("device {p} is not paired");
        }
    }
    let row = FolderRow {
        folder_id: folder_id.to_string(),
        path: path.to_string_lossy().trim_start_matches(r"\\?\").to_string(),
        index_id: random_u64() >> 1,
        sequence: 0,
        added_ms: now_ms(),
    };
    inner.db.add_folder(&row, peers)?;
    inner.history(HistoryEvent {
        kind: "folder-added".into(),
        folder: Some(row.folder_id.clone()),
        device_id: Some(inner.device_id.to_string()),
        device_name: Some(inner.name.clone()),
        detail: Some(row.path.clone()),
        ..Default::default()
    });
    start_folder(inner, row.clone())?;
    // Tell connected peers about the new folder.
    let conns: Vec<_> = inner.conns.lock().expect("conns lock").values().cloned().collect();
    for c in conns {
        c.send_later(inner.hello(&c.device_id));
        // The peer may have announced this folder before it existed here.
        let announced = c.announced.lock().expect("announced lock").clone();
        handle_hello(inner, &c, &announced);
    }
    Ok(row)
}

/// Scans a folder when its watcher reports changes (only the reported paths) and, as a safety net for
/// anything the watcher missed, in full every so often. Before, every report scanned the whole
/// folder: a device receiving files rescanned all of them after each batch it wrote, so a first sync
/// slowed down as the folder grew (`docs/MEASUREMENTS.md`).
async fn scan_loop(inner: Arc<Inner>, folder: Arc<FolderRt>) {
    let mut shutdown = inner.shutdown.subscribe();
    let mut every = FULL_SCAN_MIN;
    let mut last_full = Instant::now();
    loop {
        let wait = every.saturating_sub(last_full.elapsed());
        tokio::select! {
            _ = folder.scan_requested.notified() => {}
            _ = tokio::time::sleep(wait) => {}
            _ = shutdown.changed() => return,
        }
        // Let a burst of file events settle.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let dirty = std::mem::take(&mut *folder.dirty.lock().expect("dirty lock"));
        let result = if dirty.full || last_full.elapsed() >= every {
            let r = run_scan(&inner, &folder).await;
            last_full = Instant::now();
            every = match &r {
                Ok(o) if folder.watching.load(Ordering::Relaxed) => {
                    let took = o.times.load + o.times.walk + o.times.hash + o.times.write;
                    (took * 20).clamp(FULL_SCAN_MIN, FULL_SCAN_MAX)
                }
                _ => FULL_SCAN_MIN,
            };
            r
        } else if !dirty.paths.is_empty() {
            let _guard = folder.lock.lock().await;
            scan_with(&inner, &folder, Some(dirty.paths)).await
        } else {
            continue;
        };
        if let Err(e) = result {
            warn!(folder = %folder.row.folder_id, "scan failed: {e:#}");
            *folder.last_error.lock().expect("error lock") = Some(format!("{e:#}"));
        }
    }
}

/// Scans a folder now (taking the folder lock).
pub async fn run_scan(inner: &Arc<Inner>, folder: &Arc<FolderRt>) -> Result<scan::ScanOutcome> {
    let _guard = folder.lock.lock().await;
    scan_locked(inner, folder).await
}

/// Scans a whole folder; the caller holds the folder lock.
pub async fn scan_locked(inner: &Arc<Inner>, folder: &Arc<FolderRt>) -> Result<scan::ScanOutcome> {
    scan_with(inner, folder, None).await
}

/// Scans only `paths` (relative files or directories) of a folder; the caller holds the folder lock.
pub async fn scan_paths_locked(
    inner: &Arc<Inner>,
    folder: &Arc<FolderRt>,
    paths: BTreeSet<String>,
) -> Result<scan::ScanOutcome> {
    scan_with(inner, folder, Some(paths)).await
}

/// Scans a whole folder, or only `paths` (relative files or directories) in it; the caller holds the
/// folder lock.
async fn scan_with(
    inner: &Arc<Inner>,
    folder: &Arc<FolderRt>,
    paths: Option<BTreeSet<String>>,
) -> Result<scan::ScanOutcome> {
    let folder_id = folder.row.folder_id.clone();
    let started = Instant::now();
    let count = paths.as_ref().map(|p| p.len());
    let outcome = blocking(inner, move |inner| {
        let row = inner
            .db
            .folder(&folder_id)?
            .ok_or_else(|| anyhow!("folder {folder_id} vanished"))?;
        let me = (inner.short_id, inner.name.as_str(), inner.device_id.as_str());
        let outcome = match &paths {
            None => scan::scan(&inner.db, &row, me.0, me.1, me.2, now_ms())?,
            Some(p) => scan::scan_paths(&inner.db, &row, p, me.0, me.1, me.2, now_ms())?,
        };
        let deleted: Vec<&str> = outcome
            .changes
            .iter()
            .filter(|c| c.kind == scan::ChangeKind::Deleted)
            .map(|c| c.path.as_str())
            .collect();
        if !deleted.is_empty() {
            let now = now_ms();
            inner.db.write(|tx| {
                for p in &deleted {
                    db::resolve_conflicts(tx, &folder_id, p, "conflict copy deleted", now)?;
                }
                Ok(())
            })?;
        }
        Ok(outcome)
    })
    .await?;
    match count {
        None => folder.scans.fetch_add(1, Ordering::Relaxed),
        Some(_) => folder.path_scans.fetch_add(1, Ordering::Relaxed),
    };
    debug!(
        folder = %folder.row.folder_id,
        full = count.is_none(),
        paths = count.unwrap_or(0),
        changes = outcome.changes.len(),
        unchanged = outcome.unchanged,
        ms = started.elapsed().as_millis() as u64,
        load_ms = outcome.times.load.as_millis() as u64,
        walk_ms = outcome.times.walk.as_millis() as u64,
        hash_ms = outcome.times.hash.as_millis() as u64,
        write_ms = outcome.times.write.as_millis() as u64,
        "scan finished"
    );
    *folder.last_error.lock().expect("error lock") = None;
    if !outcome.changes.is_empty() {
        info!(folder = %folder.row.folder_id, changes = outcome.changes.len(), "local changes indexed");
        notify_changed(inner, folder);
    }
    Ok(outcome)
}

/// Publishes the folder's new sequence number to index pushers and wakes the puller.
pub fn notify_changed(inner: &Inner, folder: &FolderRt) {
    if let Ok(seq) = inner.db.max_sequence(&folder.row.folder_id) {
        folder.changed.send_replace(seq);
    }
    folder.wake_puller.notify_one();
}

/// Adds what the watcher reported to the folder's dirty set: `None` means scan everything.
fn note_changes(folder: &FolderRt, reported: Option<Vec<PathBuf>>) {
    let mut d = folder.dirty.lock().expect("dirty lock");
    match reported {
        None => d.full = true,
        Some(paths) => {
            for p in paths {
                match pathsafe::from_local(&folder.root, &p) {
                    Some(rel) => {
                        d.paths.insert(rel);
                    }
                    // The folder itself, or a name that cannot be synced: look at everything.
                    None => d.full = true,
                }
            }
        }
    }
    if d.full || d.paths.len() > MAX_DIRTY_PATHS {
        d.full = true;
        d.paths.clear();
    }
}

async fn watch_loop(inner: Arc<Inner>, folder: Arc<FolderRt>) {
    use notify::Watcher;
    let (tx, mut rx) = mpsc::unbounded_channel::<Option<Vec<PathBuf>>>();
    let temp = folder.root.join(pathsafe::TEMP_DIR);
    let mut watcher = match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        let reported = match res {
            // The watcher lost events (its buffer overflowed): everything is scanned.
            Ok(ev) if ev.need_rescan() => None,
            Ok(ev) => {
                use notify::event::{EventKind, ModifyKind};
                // A folder is reported as modified when something in it changes; that change is
                // reported on its own, so the folder is not listed again (on Windows each new file
                // made its whole directory be listed).
                let touched = matches!(
                    ev.kind,
                    EventKind::Modify(ModifyKind::Any | ModifyKind::Data(_) | ModifyKind::Metadata(_))
                );
                let paths: Vec<PathBuf> = ev
                    .paths
                    .into_iter()
                    .filter(|p| !p.starts_with(&temp))
                    .filter(|p| !(touched && std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())))
                    .collect();
                if paths.is_empty() {
                    return;
                }
                Some(paths)
            }
            Err(_) => None,
        };
        let _ = tx.send(reported);
    }) {
        Ok(w) => w,
        Err(e) => {
            warn!("file watcher unavailable, relying on periodic scans: {e}");
            return;
        }
    };
    if let Err(e) = watcher.watch(&folder.root, notify::RecursiveMode::Recursive) {
        warn!(folder = %folder.row.folder_id, "cannot watch {}: {e}; relying on periodic scans", folder.root.display());
        return;
    }
    folder.watching.store(true, Ordering::Relaxed);
    let mut shutdown = inner.shutdown.subscribe();
    loop {
        tokio::select! {
            ev = rx.recv() => {
                let Some(reported) = ev else {
                    folder.watching.store(false, Ordering::Relaxed);
                    return;
                };
                note_changes(&folder, reported);
                folder.scan_requested.notify_one();
            }
            _ = shutdown.changed() => return,
        }
    }
}

// ---- connections -------------------------------------------------------------------------------

async fn accept_loop(inner: Arc<Inner>, listener: TcpListener) {
    let mut shutdown = inner.shutdown.subscribe();
    loop {
        let (stream, addr) = tokio::select! {
            r = listener.accept() => match r {
                Ok(x) => x,
                Err(e) => { warn!("accept failed: {e}"); tokio::time::sleep(Duration::from_millis(200)).await; continue; }
            },
            _ = shutdown.changed() => return,
        };
        if inner.handshakes.load(Ordering::Relaxed) >= MAX_HANDSHAKES {
            debug!(%addr, "too many handshakes in progress; dropping connection");
            continue;
        }
        let _ = stream.set_nodelay(true);
        let inner = inner.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_incoming(inner, stream, addr).await {
                debug!(%addr, "incoming connection ended: {e:#}");
            }
        });
    }
}

struct HandshakeGuard<'a>(&'a AtomicUsize);
impl Drop for HandshakeGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

async fn handle_incoming(inner: Arc<Inner>, stream: TcpStream, addr: SocketAddr) -> Result<()> {
    let (mut rd, mut wr) = stream.into_split();
    inner.handshakes.fetch_add(1, Ordering::Relaxed);
    let guard = HandshakeGuard(&inner.handshakes);
    let est = tokio::time::timeout(HANDSHAKE_TIMEOUT, noise::respond(&mut rd, &mut wr, &inner.identity))
        .await
        .map_err(|_| anyhow!("handshake timed out"))??;
    let mut rx = est.receiver(rd);
    let mut tx = est.sender(wr);
    let first = tokio::time::timeout(HANDSHAKE_TIMEOUT, rx.recv())
        .await
        .map_err(|_| anyhow!("no first message"))??;
    drop(guard);
    let remote_id = est.remote.device_id();
    let remote_key = est.remote;
    let peer = blocking(&inner, move |i| {
        Ok(i.db.peers()?.into_iter().find(|p| p.public_key == remote_key))
    })
    .await?;
    match (peer, first) {
        (
            Some(peer),
            Message::Hello {
                name,
                listen_port,
                folders,
            },
        ) => run_peer(inner, peer, rx, tx, addr, false, Some((name, listen_port, folders))).await,
        (Some(_), _) => {
            let _ = tx
                .send(
                    &Message::PairFailed {
                        reason: "already paired".into(),
                    },
                    None,
                )
                .await;
            Err(anyhow!("paired device {remote_id} sent an unexpected first message"))
        }
        (None, Message::PairHello { name, listen_port }) => {
            inviter_session(inner, est, rx, tx, addr, name, listen_port).await
        }
        (None, _) => {
            info!(%addr, device = %remote_id, "refused a connection from an unpaired device");
            Err(anyhow!("unpaired device {remote_id} refused"))
        }
    }
}

async fn dial_loop(inner: Arc<Inner>) {
    let mut shutdown = inner.shutdown.subscribe();
    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(700)) => {}
            _ = shutdown.changed() => return,
        }
        let peers = match blocking(&inner, |i| i.db.peers()).await {
            Ok(p) => p,
            Err(e) => {
                warn!("reading peers: {e:#}");
                continue;
            }
        };
        for peer in peers {
            if inner.conn(&peer.device_id).is_some() {
                continue;
            }
            let mut candidates: Vec<SocketAddr> = Vec::new();
            if let Some(n) = inner.nearby.lock().expect("nearby lock").get(&peer.device_id) {
                candidates.push(n.addr);
            }
            if let Some(a) = peer.address.as_deref().and_then(|a| a.parse().ok())
                && !candidates.contains(&a)
            {
                candidates.push(a);
            }
            if candidates.is_empty() {
                continue;
            }
            {
                let mut dialing = inner.dialing.lock().expect("dialing lock");
                let now = Instant::now();
                match dialing.get(&peer.device_id) {
                    Some((next, _)) if *next > now => continue,
                    _ => {}
                }
                let attempts = dialing.get(&peer.device_id).map(|x| x.1).unwrap_or(0);
                let delay = Duration::from_millis((500u64 << attempts.min(6)).min(30_000));
                dialing.insert(peer.device_id.clone(), (now + delay, attempts + 1));
            }
            let inner = inner.clone();
            tokio::spawn(async move {
                for addr in candidates {
                    match dial(inner.clone(), peer.clone(), addr).await {
                        Ok(()) => return,
                        Err(e) => debug!(peer = %peer.device_id, %addr, "dial failed: {e:#}"),
                    }
                }
            });
        }
    }
}

async fn dial(inner: Arc<Inner>, peer: PeerRow, addr: SocketAddr) -> Result<()> {
    let stream = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr))
        .await
        .map_err(|_| anyhow!("connect timed out"))??;
    let _ = stream.set_nodelay(true);
    let (mut rd, mut wr) = stream.into_split();
    let est = tokio::time::timeout(HANDSHAKE_TIMEOUT, noise::initiate(&mut rd, &mut wr, &inner.identity))
        .await
        .map_err(|_| anyhow!("handshake timed out"))??;
    if est.remote != peer.public_key {
        bail!(
            "{addr} answered with another device's key ({}); not {}",
            est.remote.device_id(),
            peer.device_id
        );
    }
    let rx = est.receiver(rd);
    let tx = est.sender(wr);
    inner.dialing.lock().expect("dialing lock").remove(&peer.device_id);
    run_peer(inner, peer, rx, tx, addr, true, None).await
}

#[allow(clippy::too_many_arguments)]
async fn run_peer(
    inner: Arc<Inner>,
    peer: PeerRow,
    mut rx: Receiver<OwnedReadHalf>,
    mut tx: Sender<OwnedWriteHalf>,
    addr: SocketAddr,
    dialed: bool,
    their_hello: Option<(String, Option<u16>, Vec<FolderAnnounce>)>,
) -> Result<()> {
    // Exchange Hello messages: the dialer speaks first.
    let hello = match their_hello {
        Some(h) => {
            tx.send(&inner.hello(&peer.device_id), None).await?;
            h
        }
        None => {
            tx.send(&inner.hello(&peer.device_id), None).await?;
            match tokio::time::timeout(HANDSHAKE_TIMEOUT, rx.recv())
                .await
                .map_err(|_| anyhow!("no Hello"))??
            {
                Message::Hello {
                    name,
                    listen_port,
                    folders,
                } => (name, listen_port, folders),
                other => bail!("expected Hello, got {}", other.kind()),
            }
        }
    };
    let (out_tx, out_rx) = mpsc::channel::<Message>(64);
    let (closed, _) = watch::channel(false);
    let conn = Arc::new(PeerConn {
        conn_id: inner.next_conn.fetch_add(1, Ordering::Relaxed),
        device_id: peer.device_id.clone(),
        remote_addr: addr,
        dialer: if dialed {
            inner.device_id.clone()
        } else {
            peer.device_id.clone()
        },
        connected_ms: now_ms(),
        out: out_tx,
        pending: Mutex::new(HashMap::new()),
        next_req: AtomicU32::new(1),
        bucket: Arc::new(TokenBucket::new(inner.effective_limit(&peer))),
        closed,
        bytes_out: Arc::new(AtomicU64::new(0)),
        bytes_in: AtomicU64::new(0),
        serving: AtomicUsize::new(0),
        requested: Mutex::new(HashSet::new()),
        announced: Mutex::new(Vec::new()),
        sent_folders: Mutex::new(HashMap::new()),
        skipped_entries: AtomicU64::new(0),
    });
    // Two simultaneous connections: both devices keep the one dialled by the smaller device id.
    {
        let mut conns = inner.conns.lock().expect("conns lock");
        if let Some(existing) = conns.get(&peer.device_id) {
            if existing.is_closed() || conn.dialer < existing.dialer {
                existing.close();
            } else {
                debug!(peer = %peer.device_id, "duplicate connection dropped");
                return Ok(());
            }
        }
        conns.insert(peer.device_id.clone(), conn.clone());
    }
    info!(peer = %peer.device_id, name = %peer.name, %addr, dialed, "connected");
    // Files that could not be fetched while this device was away are tried again now; before, the
    // puller waited out each path's retry delay (8.0 s from a sender's crash to the finished file in
    // the review's test, for a transfer that takes under 3 s).
    for f in inner.folder_list() {
        f.retry_now.store(true, Ordering::Relaxed);
        f.wake_puller.notify_one();
    }
    {
        // Remember where the peer listens (its source IP with the port it announced).
        let listen = hello.1.map(|port| SocketAddr::new(addr.ip(), port).to_string());
        let peer = peer.clone();
        let _ = blocking(&inner, move |i| {
            if let Some(a) = listen.filter(|a| peer.address.as_deref() != Some(a.as_str())) {
                let _ = i.db.set_peer_address(&peer.device_id, &a);
            }
            i.history(HistoryEvent {
                kind: "peer-connected".into(),
                device_id: Some(peer.device_id.to_string()),
                device_name: Some(peer.name.clone()),
                detail: Some(addr.to_string()),
                ..Default::default()
            });
            Ok(())
        })
        .await;
    }

    let writer = tokio::spawn(writer_task(conn.clone(), tx, out_rx));
    let (index_tx, index_rx) = mpsc::channel::<IndexWork>(16);
    let indexer = tokio::spawn(index_task(inner.clone(), conn.clone(), index_rx));
    let _ = index_tx.send(IndexWork::Hello(hello.2)).await;
    let result = reader_loop(&inner, &conn, &mut rx, &index_tx).await;

    conn.close();
    writer.abort();
    indexer.abort();
    conn.pending.lock().expect("pending lock").clear();
    {
        let mut conns = inner.conns.lock().expect("conns lock");
        if conns.get(&peer.device_id).is_some_and(|c| c.conn_id == conn.conn_id) {
            conns.remove(&peer.device_id);
        }
    }
    {
        // After the connection left the map, so its bytes are never counted twice.
        let mut rates = inner.rates.lock().expect("rates lock");
        let entry = rates.entry(peer.device_id.clone()).or_default();
        entry.closed_out += conn.bytes_out.load(Ordering::Relaxed);
        entry.closed_in += conn.bytes_in.load(Ordering::Relaxed);
    }
    for f in inner.folder_list() {
        f.wake_puller.notify_one();
    }
    let reason = match &result {
        Ok(()) => "closed".to_string(),
        Err(e) => format!("{e:#}"),
    };
    info!(peer = %peer.device_id, %reason, "disconnected");
    if !inner.is_shutting_down() {
        let _ = blocking(&inner, move |i| {
            i.history(HistoryEvent {
                kind: "peer-disconnected".into(),
                device_id: Some(peer.device_id.to_string()),
                device_name: Some(peer.name.clone()),
                detail: Some(reason),
                ..Default::default()
            });
            Ok(())
        })
        .await;
    }
    result
}

/// Index work a connection's reader hands on, kept in the order it arrived.
enum IndexWork {
    Hello(Vec<FolderAnnounce>),
    Update {
        folder: String,
        index_id: u64,
        max_sequence: u64,
        entries: Vec<FileEntry>,
    },
}

/// Handles a connection's Hello messages and stores its index updates, one at a time and in order, on
/// the blocking pool. Before, the reader stored each update itself, so while another write held the
/// index (indexing a large folder took seconds) it stopped reading the connection, chunk answers
/// included. A refused entry closes the connection, as before.
async fn index_task(inner: Arc<Inner>, conn: Arc<PeerConn>, mut rx: mpsc::Receiver<IndexWork>) {
    while let Some(work) = rx.recv().await {
        let c = conn.clone();
        let done = blocking(&inner, move |i| match work {
            IndexWork::Hello(folders) => {
                handle_hello(i, &c, &folders);
                Ok(())
            }
            IndexWork::Update {
                folder,
                index_id,
                max_sequence,
                entries,
            } => handle_index_update(i, &c, &folder, index_id, max_sequence, entries),
        })
        .await;
        if let Err(e) = done {
            info!(peer = %conn.device_id, "closing the connection: {e:#}");
            conn.close();
            return;
        }
    }
}

async fn writer_task(conn: Arc<PeerConn>, mut tx: Sender<OwnedWriteHalf>, mut out: mpsc::Receiver<Message>) {
    let mut closed = conn.closed.subscribe();
    loop {
        let msg = tokio::select! {
            m = out.recv() => match m { Some(m) => m, None => break },
            _ = closed.changed() => break,
            _ = tokio::time::sleep(PING_EVERY) => Message::Ping,
        };
        match tx.send(&msg, Some(&conn.bucket)).await {
            Ok(n) => {
                conn.bytes_out.fetch_add(n, Ordering::Relaxed);
            }
            Err(e) => {
                debug!(peer = %conn.device_id, "write failed: {e}");
                break;
            }
        }
    }
    conn.close();
}

async fn reader_loop(
    inner: &Arc<Inner>,
    conn: &Arc<PeerConn>,
    rx: &mut Receiver<OwnedReadHalf>,
    index: &mpsc::Sender<IndexWork>,
) -> Result<()> {
    let mut closed = conn.closed.subscribe();
    let mut shutdown = inner.shutdown.subscribe();
    loop {
        let before = rx.wire_bytes;
        let msg = tokio::select! {
            m = rx.recv() => match m {
                Ok(m) => m,
                Err(noise::NoiseError::Closed) => return Ok(()),
                Err(e) => return Err(e.into()),
            },
            _ = closed.changed() => return Ok(()),
            _ = shutdown.changed() => return Ok(()),
            _ = tokio::time::sleep(IDLE_TIMEOUT) => bail!("nothing received for {} s", IDLE_TIMEOUT.as_secs()),
        };
        conn.bytes_in.fetch_add(rx.wire_bytes - before, Ordering::Relaxed);
        match msg {
            Message::Hello { folders, .. } => {
                if index.send(IndexWork::Hello(folders)).await.is_err() {
                    return Ok(());
                }
            }
            Message::IndexRequest { folder, since } => {
                tokio::spawn(push_index(inner.clone(), conn.clone(), folder, since));
            }
            Message::IndexUpdate {
                folder,
                index_id,
                max_sequence,
                entries,
            } => {
                let work = IndexWork::Update {
                    folder,
                    index_id,
                    max_sequence,
                    entries,
                };
                if index.send(work).await.is_err() {
                    return Ok(());
                }
            }
            Message::ChunkRequest { id, folder, hash, len } => {
                if conn.serving.load(Ordering::Relaxed) >= MAX_SERVING {
                    let _ = conn.out.try_send(Message::ChunkMissing { id });
                } else {
                    conn.serving.fetch_add(1, Ordering::Relaxed);
                    tokio::spawn(serve_chunk(inner.clone(), conn.clone(), id, folder, hash, len));
                }
            }
            Message::ChunkData { id, data } => {
                if let Some(tx) = conn.pending.lock().expect("pending lock").remove(&id) {
                    let _ = tx.send(Some(data));
                }
            }
            Message::ChunkMissing { id } => {
                if let Some(tx) = conn.pending.lock().expect("pending lock").remove(&id) {
                    let _ = tx.send(None);
                }
            }
            Message::Ping => {
                let _ = conn.out.try_send(Message::Pong);
            }
            Message::Pong => {}
            other => bail!("unexpected {} on a sync connection", other.kind()),
        }
    }
}

fn handle_hello(inner: &Arc<Inner>, conn: &Arc<PeerConn>, folders: &[FolderAnnounce]) {
    *conn.announced.lock().expect("announced lock") = folders.to_vec();
    for a in folders {
        if !proto::valid_folder_id(&a.folder) || inner.folder(&a.folder).is_none() {
            continue;
        }
        if !inner.db.shared_with(&a.folder, &conn.device_id).unwrap_or(false) {
            continue;
        }
        if !conn.requested.lock().expect("requested lock").insert(a.folder.clone()) {
            continue;
        }
        let since = match inner.db.peer_index_state(&conn.device_id, &a.folder) {
            Ok(Some((index_id, max_seq))) if index_id == a.index_id && a.max_sequence >= max_seq => max_seq,
            Ok(_) => {
                if let Err(e) = inner.db.reset_remote(&conn.device_id, &a.folder, a.index_id) {
                    warn!("resetting the remote index: {e:#}");
                }
                0
            }
            Err(e) => {
                warn!("reading the remote index state: {e:#}");
                continue;
            }
        };
        conn.send_later(Message::IndexRequest {
            folder: a.folder.clone(),
            since,
        });
    }
}

/// Validates one entry a peer announced. This is where a hostile path or chunk list is refused.
pub fn validate_entry(e: &FileEntry) -> Result<(), String> {
    pathsafe::validate(&e.path).map_err(|err| format!("{:?}: {err}", e.path))?;
    if e.version.is_empty() {
        return Err(format!("{:?}: empty version", e.path));
    }
    if e.deleted {
        if e.hash.is_some() || !e.chunks.is_empty() {
            return Err(format!("{:?}: deletion with content", e.path));
        }
    } else if e.hash.is_none() || !chunker::chunks_consistent(e.size, &e.chunks) {
        return Err(format!("{:?}: chunk list does not describe {} bytes", e.path, e.size));
    }
    Ok(())
}

fn handle_index_update(
    inner: &Arc<Inner>,
    conn: &Arc<PeerConn>,
    folder: &str,
    index_id: u64,
    max_sequence: u64,
    entries: Vec<FileEntry>,
) -> Result<()> {
    if !inner.db.shared_with(folder, &conn.device_id)? {
        debug!(peer = %conn.device_id, %folder, "index update for a folder not shared with it");
        return Ok(());
    }
    if entries.len() > MAX_ENTRIES_PER_UPDATE {
        bail!("index update with {} entries", entries.len());
    }
    let mut skipped: Vec<String> = Vec::new();
    let mut kept = Vec::with_capacity(entries.len());
    for e in entries {
        match validate_entry(&e) {
            Ok(()) => kept.push(e),
            // A name an earlier version accepted (C1 controls, direction-changing characters), which
            // an honest device of that version still announces: the entry is left out and the rest
            // of the update is stored. Closing the connection, as for any other refused entry, would
            // stop all syncing with that device because of one file.
            Err(why) if pathsafe::refused_only_by_newer_rules(&e.path) => {
                debug!(peer = %conn.device_id, %folder, "skipped an index entry: {why}");
                skipped.push(why);
            }
            Err(why) => {
                inner.history(HistoryEvent {
                    kind: "index-refused".into(),
                    folder: Some(folder.to_string()),
                    device_id: Some(conn.device_id.to_string()),
                    device_name: Some(inner.peer_name(&conn.device_id)),
                    detail: Some(why.clone()),
                    ..Default::default()
                });
                bail!("refused index entry from {}: {why}", conn.device_id);
            }
        }
    }
    if !skipped.is_empty() && conn.skipped_entries.fetch_add(skipped.len() as u64, Ordering::Relaxed) == 0 {
        inner.history(HistoryEvent {
            kind: "index-refused".into(),
            folder: Some(folder.to_string()),
            device_id: Some(conn.device_id.to_string()),
            device_name: Some(inner.peer_name(&conn.device_id)),
            detail: Some(format!(
                "{}; not synced (earlier versions accepted this name, this one refuses it); {} such entr{} in \
                 this update, the rest is synced",
                skipped[0],
                skipped.len(),
                if skipped.len() == 1 { "y" } else { "ies" }
            )),
            ..Default::default()
        });
    }
    inner
        .db
        .store_remote_entries(&conn.device_id, folder, index_id, max_sequence, &kept)?;
    if let Some(rt) = inner.folder(folder) {
        rt.wake_puller.notify_one();
    }
    Ok(())
}

async fn push_index(inner: Arc<Inner>, conn: Arc<PeerConn>, folder_id: String, since: u64) {
    let (dev, fid) = (conn.device_id.clone(), folder_id.clone());
    if !blocking(&inner, move |i| i.db.shared_with(&fid, &dev))
        .await
        .unwrap_or(false)
    {
        debug!(peer = %conn.device_id, folder = %folder_id, "index request for a folder not shared with it");
        return;
    }
    let Some(folder) = inner.folder(&folder_id) else { return };
    let mut changed = folder.changed.subscribe();
    let mut closed = conn.closed.subscribe();
    let mut sent = since;
    let mut first = true;
    loop {
        // Read with the peer's own versions left out (echoes of what it sent), off the async workers.
        let (dev, fid) = (conn.device_id.clone(), folder_id.clone());
        let (entries, reached) = match blocking(&inner, move |i| i.db.entries_for_peer(&dev, &fid, sent, 500)).await {
            Ok(x) => x,
            Err(e) => {
                warn!("reading the index: {e:#}");
                return;
            }
        };
        if reached == sent {
            if first {
                let max = *folder.changed.borrow();
                let msg = Message::IndexUpdate {
                    folder: folder.row.folder_id.clone(),
                    index_id: folder.row.index_id,
                    max_sequence: max.max(sent),
                    entries: Vec::new(),
                };
                if conn.out.send(msg).await.is_err() {
                    return;
                }
                first = false;
            }
            tokio::select! {
                r = changed.changed() => if r.is_err() { return },
                _ = closed.changed() => return,
            }
            continue;
        }
        first = false;
        sent = reached;
        let msg = Message::IndexUpdate {
            folder: folder.row.folder_id.clone(),
            index_id: folder.row.index_id,
            max_sequence: sent,
            entries,
        };
        if conn.out.send(msg).await.is_err() {
            return;
        }
    }
}

async fn serve_chunk(inner: Arc<Inner>, conn: Arc<PeerConn>, id: u32, folder: String, hash: [u8; 32], len: u32) {
    let dev = conn.device_id.clone();
    let data = blocking(&inner, move |i| {
        if !i.db.shared_with(&folder, &dev)? {
            return Ok(None);
        }
        Ok(i.folder(&folder)
            .and_then(|rt| crate::sync::read_local_chunk_now(i, &rt, &hash, len))
            .map(|d| (d, folder)))
    })
    .await
    .ok()
    .flatten();
    let msg = match data {
        Some((data, folder)) => {
            conn.sent_folders
                .lock()
                .expect("sent lock")
                .insert(folder, Instant::now());
            Message::ChunkData { id, data }
        }
        None => Message::ChunkMissing { id },
    };
    let _ = conn.out.send(msg).await;
    conn.serving.fetch_sub(1, Ordering::Relaxed);
}

// ---- discovery and rates -----------------------------------------------------------------------

async fn discovery_loop(inner: Arc<Inner>, transport: Transport) {
    let mut shutdown = inner.shutdown.subscribe();
    let mut tick = tokio::time::interval(Duration::from_secs(inner.config.discovery.interval_secs));
    let mut buf = vec![0u8; discovery::MAX_BEACON + 1];
    loop {
        tokio::select! {
            _ = tick.tick() => {
                let pairing_open = {
                    let p = inner.pairing.lock().expect("pairing lock");
                    p.invitation.as_ref().is_some_and(|i| i.is_open(now_ms()))
                };
                let b = Beacon {
                    device_id: inner.device_id.to_string(),
                    name: inner.name.clone(),
                    port: inner.sync_addr.port(),
                    pairing_open,
                };
                if let Err(e) = transport.send(&discovery::encode(&b)).await {
                    debug!("beacon send failed: {e}");
                }
                inner.nearby.lock().expect("nearby lock").expire(now_ms());
            }
            r = transport.recv(&mut buf) => match r {
                Ok((n, from)) => {
                    if let Some(b) = discovery::decode(&buf[..n]) {
                        inner.nearby.lock().expect("nearby lock").observe(&b, from, now_ms(), &inner.device_id);
                    }
                }
                // Windows reports an earlier beacon to a port where no device listens as a reset
                // on the next receive; the socket stays usable.
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
                Err(e) => {
                    debug!("beacon receive failed: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            },
            _ = shutdown.changed() => return,
        }
    }
}

async fn rate_sampler(inner: Arc<Inner>) {
    let mut last: HashMap<u64, (u64, u64, Instant)> = HashMap::new();
    let mut shutdown = inner.shutdown.subscribe();
    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            _ = shutdown.changed() => return,
        }
        let conns: Vec<Arc<PeerConn>> = inner.conns.lock().expect("conns lock").values().cloned().collect();
        let now = Instant::now();
        let ms = now_ms();
        let mut rates = inner.rates.lock().expect("rates lock");
        let mut live = HashSet::new();
        for c in conns {
            live.insert(c.conn_id);
            let out = c.bytes_out.load(Ordering::Relaxed);
            let inn = c.bytes_in.load(Ordering::Relaxed);
            let (lo, li, lt) = last.get(&c.conn_id).copied().unwrap_or((out, inn, now));
            let dt = now.duration_since(lt).as_secs_f64();
            let entry = rates.entry(c.device_id.clone()).or_default();
            if dt > 0.0 {
                entry
                    .samples
                    .push_back((ms, (out - lo) as f64 / dt, (inn - li) as f64 / dt));
                while entry.samples.len() > 240 {
                    entry.samples.pop_front();
                }
            }
            last.insert(c.conn_id, (out, inn, now));
        }
        last.retain(|k, _| live.contains(k));
    }
}

// ---- pairing -----------------------------------------------------------------------------------

fn new_session(inner: &Inner, role: PairRole, address: Option<String>) -> u64 {
    let mut p = inner.pairing.lock().expect("pairing lock");
    p.next_id += 1;
    let id = p.next_id;
    p.sessions.push(PairSession {
        id,
        role,
        phase: PairPhase::Connecting,
        sas: None,
        peer_name: None,
        peer_id: None,
        address,
        error: None,
        local_decision: None,
        started_ms: now_ms(),
        decision_tx: None,
    });
    // Keep the list short.
    if p.sessions.len() > 20 {
        p.sessions.remove(0);
    }
    id
}

fn update_session(inner: &Inner, id: u64, f: impl FnOnce(&mut PairSession)) {
    let mut p = inner.pairing.lock().expect("pairing lock");
    if let Some(s) = p.sessions.iter_mut().find(|s| s.id == id) {
        f(s);
    }
}

/// Opens a new invitation (replacing any previous one) and returns it.
pub fn open_invitation(inner: &Inner) -> Invitation {
    let inv = Invitation::new(now_ms());
    inner.pairing.lock().expect("pairing lock").invitation = Some(inv.clone());
    inner.history(HistoryEvent {
        kind: "invitation-opened".into(),
        device_id: Some(inner.device_id.to_string()),
        device_name: Some(inner.name.clone()),
        detail: Some(format!(
            "valid {} minutes, {} attempts",
            pairing::INVITE_TTL_MS / 60_000,
            pairing::INVITE_ATTEMPTS
        )),
        ..Default::default()
    });
    inv
}

pub fn close_invitation(inner: &Inner) {
    inner.pairing.lock().expect("pairing lock").invitation = None;
}

/// Records the local person's decision for a session waiting on it.
pub fn decide(inner: &Inner, session: u64, accept: bool) -> Result<()> {
    let mut p = inner.pairing.lock().expect("pairing lock");
    let s = p
        .sessions
        .iter_mut()
        .find(|s| s.id == session)
        .ok_or_else(|| anyhow!("no pairing session {session}"))?;
    if s.phase != PairPhase::AwaitingDecision {
        bail!("pairing session {session} is not waiting for a decision");
    }
    let tx = s.decision_tx.take().ok_or_else(|| anyhow!("decision already given"))?;
    s.local_decision = Some(accept);
    let _ = tx.send(accept);
    Ok(())
}

/// Phase of the decision exchange shared by both roles; stores the peer on success.
async fn finish_pairing(
    inner: &Arc<Inner>,
    session: u64,
    rx: &mut Receiver<OwnedReadHalf>,
    tx: &mut Sender<OwnedWriteHalf>,
    remote: PublicKey,
    verified: pairing::Verified,
    address: Option<String>,
) -> Result<bool> {
    let (dtx, drx) = oneshot::channel();
    let peer_id = remote.device_id();
    update_session(inner, session, |s| {
        s.phase = PairPhase::AwaitingDecision;
        s.sas = Some(verified.sas.clone());
        s.peer_name = Some(verified.peer_name.clone());
        s.peer_id = Some(peer_id.to_string());
        s.decision_tx = Some(dtx);
    });
    let accepted = pairing::exchange_decisions(rx, tx, drx, Duration::from_secs(600)).await;
    match accepted {
        Ok(true) => {
            let row = PeerRow {
                device_id: peer_id.clone(),
                public_key: remote,
                name: verified.peer_name.clone(),
                address,
                paired_ms: now_ms(),
                sas: verified.sas.clone(),
                limit_bps: None,
            };
            blocking(inner, move |i| {
                i.db.add_peer(&row)?;
                i.history(HistoryEvent {
                    kind: "paired".into(),
                    device_id: Some(row.device_id.to_string()),
                    device_name: Some(row.name.clone()),
                    detail: Some(format!("SAS {} confirmed on both devices", row.sas)),
                    ..Default::default()
                });
                Ok(())
            })
            .await?;
            update_session(inner, session, |s| s.phase = PairPhase::Paired);
            Ok(true)
        }
        Ok(false) => {
            update_session(inner, session, |s| s.phase = PairPhase::Rejected);
            let ev = HistoryEvent {
                kind: "pairing-rejected".into(),
                device_id: Some(peer_id.to_string()),
                device_name: Some(verified.peer_name.clone()),
                detail: Some(format!("SAS {} was not confirmed on both devices", verified.sas)),
                ..Default::default()
            };
            let _ = blocking(inner, move |i| {
                i.history(ev);
                Ok(())
            })
            .await;
            Ok(false)
        }
        Err(e) => Err(e.into()),
    }
}

async fn inviter_session(
    inner: Arc<Inner>,
    est: Established,
    mut rx: Receiver<OwnedReadHalf>,
    mut tx: Sender<OwnedWriteHalf>,
    addr: SocketAddr,
    peer_name: String,
    listen_port: Option<u16>,
) -> Result<()> {
    let code = {
        let mut p = inner.pairing.lock().expect("pairing lock");
        let now = now_ms();
        match p.invitation.as_mut() {
            Some(inv) => inv.take_attempt(now).then(|| inv.code.clone()),
            None => None,
        }
    };
    let Some(code) = code else {
        let _ = tx
            .send(
                &Message::PairFailed {
                    reason: "no open invitation".into(),
                },
                None,
            )
            .await;
        bail!("pairing request from {addr} without an open invitation");
    };
    let session = new_session(&inner, PairRole::Inviter, Some(addr.to_string()));
    update_session(&inner, session, |s| {
        s.phase = PairPhase::Verifying;
        s.peer_name = Some(proto::clean_name(&peer_name));
        s.peer_id = Some(est.remote.device_id().to_string());
    });
    let verified = pairing::run_inviter(
        &mut rx,
        &mut tx,
        &est,
        inner.identity.public(),
        &inner.name,
        &code,
        &peer_name,
        listen_port,
    )
    .await;
    let verified = match verified {
        Ok(v) => v,
        Err(e) => {
            let exhausted = {
                let mut p = inner.pairing.lock().expect("pairing lock");
                let exhausted = p.invitation.as_ref().is_some_and(|i| !i.is_open(now_ms()));
                if exhausted {
                    p.invitation = None;
                }
                exhausted
            };
            update_session(&inner, session, |s| {
                s.phase = PairPhase::Failed;
                s.error = Some(e.to_string());
            });
            let ev = HistoryEvent {
                kind: "pairing-failed".into(),
                device_id: Some(est.remote.device_id().to_string()),
                device_name: Some(proto::clean_name(&peer_name)),
                detail: Some(if exhausted {
                    format!("{e}; invitation closed after too many attempts")
                } else {
                    e.to_string()
                }),
                ..Default::default()
            };
            let _ = blocking(&inner, move |i| {
                i.history(ev);
                Ok(())
            })
            .await;
            return Err(e.into());
        }
    };
    let address = verified
        .peer_listen_port
        .map(|p| SocketAddr::new(addr.ip(), p).to_string());
    let remote = est.remote;
    match finish_pairing(&inner, session, &mut rx, &mut tx, remote, verified, address).await {
        Ok(true) => {
            close_invitation(&inner);
            Ok(())
        }
        Ok(false) => Ok(()),
        Err(e) => {
            update_session(&inner, session, |s| {
                s.phase = PairPhase::Failed;
                s.error = Some(format!("{e:#}"));
            });
            Err(e)
        }
    }
}

/// Starts pairing with the device listening at `addr`, using the code shown on that device.
/// Returns the session id; progress is visible in the pairing state.
pub fn join(inner: &Arc<Inner>, code: String, addr: SocketAddr) -> u64 {
    let session = new_session(inner, PairRole::Joiner, Some(addr.to_string()));
    let inner = inner.clone();
    tokio::spawn(async move {
        if let Err(e) = joiner_session(&inner, session, &code, addr).await {
            update_session(&inner, session, |s| {
                if s.phase != PairPhase::Paired && s.phase != PairPhase::Rejected {
                    s.phase = PairPhase::Failed;
                    s.error = Some(format!("{e:#}"));
                }
            });
            let detail = format!("joining {addr}: {e:#}");
            let _ = blocking(&inner, move |i| {
                i.history(HistoryEvent {
                    kind: "pairing-failed".into(),
                    detail: Some(detail),
                    ..Default::default()
                });
                Ok(())
            })
            .await;
        }
    });
    session
}

async fn joiner_session(inner: &Arc<Inner>, session: u64, code: &str, addr: SocketAddr) -> Result<()> {
    let stream = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr))
        .await
        .map_err(|_| anyhow!("connecting to {addr} timed out"))??;
    let (mut rd, mut wr) = stream.into_split();
    let est = tokio::time::timeout(HANDSHAKE_TIMEOUT, noise::initiate(&mut rd, &mut wr, &inner.identity))
        .await
        .map_err(|_| anyhow!("handshake timed out"))??;
    if est.remote == inner.identity.public() {
        bail!("{addr} is this device");
    }
    let remote_key = est.remote;
    if blocking(inner, move |i| {
        Ok(i.db.peers()?.iter().any(|p| p.public_key == remote_key))
    })
    .await?
    {
        bail!("the device at {addr} is already paired");
    }
    let mut rx = est.receiver(rd);
    let mut tx = est.sender(wr);
    update_session(inner, session, |s| {
        s.phase = PairPhase::Verifying;
        s.peer_id = Some(est.remote.device_id().to_string());
    });
    let verified = pairing::run_joiner(
        &mut rx,
        &mut tx,
        &est,
        inner.identity.public(),
        &inner.name,
        Some(inner.sync_addr.port()),
        code,
    )
    .await
    .map_err(|e| match e {
        PairError::Remote(r) => anyhow!("the other device refused: {r}"),
        other => anyhow!(other),
    })?;
    finish_pairing(
        inner,
        session,
        &mut rx,
        &mut tx,
        est.remote,
        verified,
        Some(addr.to_string()),
    )
    .await?;
    Ok(())
}
