//! Local HTTP API and the embedded web UI.
//!
//! Boundaries, each tested in `tests/api_boundaries.rs`:
//! * listens on a loopback address only (enforced by `Config::validate`);
//! * every `/api/*` request needs `Authorization: Bearer <token>` (compared in constant time);
//! * a `Host` header other than this loopback address and port is refused (DNS rebinding);
//! * a state-changing request with an `Origin` other than this UI is refused (cross-site requests);
//! * responses carry a strict Content-Security-Policy and are not cached.

use std::{net::SocketAddr, path::PathBuf, sync::Arc};

use anyhow::Result;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;

use crate::{
    db::{ConflictRow, FolderRow, HistoryEvent},
    ids::DeviceId,
    node::{self, Inner},
    pairing,
    sync::{self, Choice},
    util::now_ms,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceView {
    pub id: String,
    pub grouped_id: String,
    pub name: String,
    pub listen: String,
    pub ui: String,
    pub version: String,
    pub uptime_s: u64,
    pub discovery: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerView {
    pub id: String,
    pub name: String,
    pub connected: bool,
    pub address: Option<String>,
    pub paired_ms: i64,
    pub sas: String,
    pub limit_bps: Option<u64>,
    pub effective_limit_bps: u64,
    pub rate_out_bps: f64,
    pub rate_in_bps: f64,
    pub bytes_out: u64,
    pub bytes_in: u64,
    /// (time ms, upload bytes/s, download bytes/s), newest last.
    pub samples: Vec<(i64, f64, f64)>,
    /// Folders this device shares with the peer and the peer announced on the current connection.
    pub syncing: Vec<String>,
    /// Folders this device offers to the peer (whether or not the peer has added them).
    pub offered: Vec<String>,
    /// Folders whose chunks were sent to the peer in the last three seconds.
    pub sending: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderView {
    pub id: String,
    pub path: String,
    pub files: u64,
    pub bytes: u64,
    pub sequence: u64,
    /// Devices the folder is limited to; empty means every paired device.
    pub peers: Vec<String>,
    pub need_files: u64,
    pub need_bytes: u64,
    pub error: Option<String>,
    /// Whole-folder scans finished since the device started.
    #[serde(default)]
    pub scans: u64,
    /// Scans of only the paths the file watcher reported, or of one file looked at again.
    #[serde(default)]
    pub path_scans: u64,
    /// Files a peer offers that are not being received: they wait for a decision (a name that differs
    /// only in letter case) or cannot be written (a link in the way). Not part of `need_files`.
    #[serde(default)]
    pub blocked_files: u64,
    /// Up to 20 of them, with the reason.
    #[serde(default)]
    pub blocked: Vec<BlockedView>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockedView {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferView {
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NearbyView {
    pub id: String,
    pub name: String,
    pub address: String,
    pub pairing_open: bool,
    pub paired: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvitationView {
    pub code: String,
    pub formatted: String,
    pub expires_ms: i64,
    pub attempts_left: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionView {
    pub id: u64,
    pub role: String,
    pub phase: String,
    pub sas: Option<String>,
    pub peer_name: Option<String>,
    pub peer_id: Option<String>,
    pub address: Option<String>,
    pub error: Option<String>,
    pub local_decision: Option<bool>,
    pub started_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairingView {
    pub invitation: Option<InvitationView>,
    pub sessions: Vec<SessionView>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateView {
    pub device: DeviceView,
    pub peers: Vec<PeerView>,
    pub folders: Vec<FolderView>,
    pub transfers: Vec<TransferView>,
    pub conflicts_open: usize,
    pub nearby: Vec<NearbyView>,
    pub pairing: PairingView,
    pub default_limit_bps: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinRequest {
    pub code: String,
    /// `host:port` of the other device's sync listener.
    pub address: Option<String>,
    /// Or a device seen by discovery.
    pub device_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinResponse {
    pub session: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionRequest {
    pub accept: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddFolderRequest {
    pub path: String,
    pub id: String,
    #[serde(default)]
    pub peers: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LimitRequest {
    /// Bytes per second; 0 is unlimited.
    pub bytes_per_sec: u64,
    /// A paired device; absent sets the default for every device without its own limit.
    pub peer: Option<String>,
    /// With `peer`: drop the device's own limit and use the default.
    #[serde(default)]
    pub use_default: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolveRequest {
    pub choice: Choice,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RescanRequest {
    pub folder: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RescanResponse {
    pub changes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ack {
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiErrorBody {
    pub error: String,
}

pub struct ApiError(StatusCode, String);

impl ApiError {
    fn bad(msg: impl Into<String>) -> Self {
        ApiError(StatusCode::BAD_REQUEST, msg.into())
    }
    fn not_found(msg: impl Into<String>) -> Self {
        ApiError(StatusCode::NOT_FOUND, msg.into())
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError(StatusCode::BAD_REQUEST, format!("{e:#}"))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(ApiErrorBody { error: self.1 })).into_response()
    }
}

type ApiResult<T> = std::result::Result<Json<T>, ApiError>;

fn parse<T: DeserializeOwned>(body: &Bytes) -> std::result::Result<T, ApiError> {
    serde_json::from_slice(body).map_err(|e| ApiError::bad(format!("invalid request body: {e}")))
}

fn ok() -> ApiResult<Ack> {
    Ok(Json(Ack { ok: true }))
}

struct ApiState {
    inner: Arc<Inner>,
    hosts: Vec<String>,
    origins: Vec<String>,
}

pub fn state_view(inner: &Inner) -> StateView {
    let peers_rows = inner.db.peers().unwrap_or_default();
    let rates = inner.rates.lock().expect("rates lock").clone();
    let default_limit = inner.default_limit.load(std::sync::atomic::Ordering::Relaxed);
    let peers = peers_rows
        .iter()
        .map(|p| {
            let conn = inner.conn(&p.device_id);
            let r = rates.get(&p.device_id).cloned().unwrap_or_default();
            let last = r.samples.back().copied();
            let connected = conn.as_ref().is_some_and(|c| !c.is_closed());
            let offered: Vec<String> = inner
                .folder_list()
                .iter()
                .filter(|f| inner.db.shared_with(&f.row.folder_id, &p.device_id).unwrap_or(false))
                .map(|f| f.row.folder_id.clone())
                .collect();
            let syncing: Vec<String> = match conn.as_ref().filter(|_| connected) {
                Some(c) => {
                    let announced = c.announced.lock().expect("announced lock");
                    offered
                        .iter()
                        .filter(|f| announced.iter().any(|a| &a.folder == *f))
                        .cloned()
                        .collect()
                }
                None => Vec::new(),
            };
            let sending: Vec<String> = match conn.as_ref().filter(|_| connected) {
                Some(c) => {
                    let recent = std::time::Instant::now() - std::time::Duration::from_secs(3);
                    let mut v: Vec<String> = c
                        .sent_folders
                        .lock()
                        .expect("sent lock")
                        .iter()
                        .filter(|(_, t)| **t > recent)
                        .map(|(f, _)| f.clone())
                        .collect();
                    v.sort();
                    v
                }
                None => Vec::new(),
            };
            PeerView {
                id: p.device_id.to_string(),
                name: p.name.clone(),
                connected,
                address: p.address.clone(),
                paired_ms: p.paired_ms,
                sas: p.sas.clone(),
                limit_bps: p.limit_bps,
                effective_limit_bps: p.limit_bps.unwrap_or(default_limit),
                rate_out_bps: if connected {
                    last.map(|s| s.1).unwrap_or(0.0)
                } else {
                    0.0
                },
                rate_in_bps: if connected {
                    last.map(|s| s.2).unwrap_or(0.0)
                } else {
                    0.0
                },
                bytes_out: r.closed_out
                    + conn
                        .as_ref()
                        .map(|c| c.bytes_out.load(std::sync::atomic::Ordering::Relaxed))
                        .unwrap_or(0),
                bytes_in: r.closed_in
                    + conn
                        .as_ref()
                        .map(|c| c.bytes_in.load(std::sync::atomic::Ordering::Relaxed))
                        .unwrap_or(0),
                samples: r.samples.iter().copied().collect(),
                syncing,
                offered,
                sending,
            }
        })
        .collect();
    let folders = inner
        .folder_list()
        .iter()
        .map(|f| {
            let (files, bytes) = inner.db.folder_totals(&f.row.folder_id).unwrap_or((0, 0));
            let (need_files, need_bytes) = *f.need.lock().expect("need lock");
            let blocked = f.blocked.lock().expect("blocked lock").clone();
            FolderView {
                id: f.row.folder_id.clone(),
                path: f.row.path.clone(),
                files,
                bytes,
                sequence: *f.changed.borrow(),
                peers: inner
                    .db
                    .folder_peers(&f.row.folder_id)
                    .unwrap_or_default()
                    .iter()
                    .map(|d| d.to_string())
                    .collect(),
                need_files,
                need_bytes,
                error: f.last_error.lock().expect("error lock").clone(),
                scans: f.scans.load(std::sync::atomic::Ordering::Relaxed),
                path_scans: f.path_scans.load(std::sync::atomic::Ordering::Relaxed),
                blocked_files: blocked.len() as u64,
                blocked: blocked
                    .iter()
                    .take(20)
                    .map(|(path, reason)| BlockedView {
                        path: path.clone(),
                        reason: reason.clone(),
                    })
                    .collect(),
            }
        })
        .collect();
    let mut transfers: Vec<TransferView> = inner
        .transfers
        .lock()
        .expect("transfers lock")
        .values()
        .map(|t| TransferView {
            folder: t.folder.clone(),
            path: t.path.clone(),
            peer_id: t.peer_id.clone(),
            peer_name: t.peer_name.clone(),
            size: t.size,
            done: t.done,
            fetched: t.fetched,
            reused: t.reused,
            resumed: t.resumed,
            started_ms: t.started_ms,
        })
        .collect();
    transfers.sort_by_key(|a| a.started_ms);
    let nearby = inner
        .nearby
        .lock()
        .expect("nearby lock")
        .list()
        .into_iter()
        .map(|n| NearbyView {
            paired: peers_rows.iter().any(|p| p.device_id == n.device_id),
            id: n.device_id.to_string(),
            name: n.name,
            address: n.addr.to_string(),
            pairing_open: n.pairing_open,
        })
        .collect();
    StateView {
        device: DeviceView {
            id: inner.device_id.to_string(),
            grouped_id: inner.device_id.grouped(),
            name: inner.name.clone(),
            listen: inner.sync_addr.to_string(),
            ui: inner.config.ui.to_string(),
            version: crate::version().to_string(),
            uptime_s: inner.started.elapsed().as_secs(),
            discovery: format!("{:?}", inner.config.discovery.mode).to_lowercase(),
        },
        peers,
        folders,
        transfers,
        conflicts_open: inner.db.conflicts(false).map(|c| c.len()).unwrap_or(0),
        nearby,
        pairing: pairing_view(inner),
        default_limit_bps: default_limit,
    }
}

fn pairing_view(inner: &Inner) -> PairingView {
    let p = inner.pairing.lock().expect("pairing lock");
    let now = now_ms();
    PairingView {
        invitation: p
            .invitation
            .as_ref()
            .filter(|i| i.is_open(now))
            .map(|i| InvitationView {
                code: i.code.clone(),
                formatted: pairing::format_code(&i.code),
                expires_ms: i.expires_ms,
                attempts_left: i.attempts_left,
            }),
        sessions: p
            .sessions
            .iter()
            .rev()
            .map(|s| SessionView {
                id: s.id,
                role: serde_json::to_value(s.role)
                    .ok()
                    .and_then(|v| v.as_str().map(String::from))
                    .unwrap_or_default(),
                phase: serde_json::to_value(s.phase)
                    .ok()
                    .and_then(|v| v.as_str().map(String::from))
                    .unwrap_or_default(),
                sas: s.sas.clone(),
                peer_name: s.peer_name.clone(),
                peer_id: s.peer_id.clone(),
                address: s.address.clone(),
                error: s.error.clone(),
                local_decision: s.local_decision,
                started_ms: s.started_ms,
            })
            .collect(),
    }
}

// Handlers that read or write the index do it through `node::blocking`, on the blocking pool: a
// slow query or a write waiting for its turn no longer holds up a runtime worker (and with it the
// connections and transfers scheduled there).

async fn get_state(State(st): State<Arc<ApiState>>) -> ApiResult<StateView> {
    Ok(Json(node::blocking(&st.inner, |inner| Ok(state_view(inner))).await?))
}

#[derive(Deserialize)]
struct HistoryQuery {
    limit: Option<usize>,
    folder: Option<String>,
}

async fn get_history(State(st): State<Arc<ApiState>>, Query(q): Query<HistoryQuery>) -> ApiResult<Vec<HistoryEvent>> {
    let limit = q.limit.unwrap_or(200).clamp(1, 5000);
    let folder = q.folder;
    Ok(Json(
        node::blocking(&st.inner, move |inner| inner.db.history(limit, folder.as_deref())).await?,
    ))
}

#[derive(Deserialize)]
struct ConflictQuery {
    all: Option<bool>,
}

async fn get_conflicts(State(st): State<Arc<ApiState>>, Query(q): Query<ConflictQuery>) -> ApiResult<Vec<ConflictRow>> {
    let all = q.all.unwrap_or(false);
    Ok(Json(
        node::blocking(&st.inner, move |inner| sync::conflict_list(inner, all)).await?,
    ))
}

async fn post_resolve(State(st): State<Arc<ApiState>>, Path(id): Path<String>, body: Bytes) -> ApiResult<Ack> {
    let id: i64 = id.parse().map_err(|_| ApiError::bad("conflict id must be a number"))?;
    let req: ResolveRequest = parse(&body)?;
    if node::blocking(&st.inner, move |inner| inner.db.conflict(id))
        .await?
        .is_none()
    {
        return Err(ApiError::not_found(format!("no conflict {id}")));
    }
    sync::resolve_choice(&st.inner, id, req.choice).await?;
    ok()
}

async fn post_invite(State(st): State<Arc<ApiState>>) -> ApiResult<InvitationView> {
    let i = node::blocking(&st.inner, |inner| Ok(node::open_invitation(inner))).await?;
    Ok(Json(InvitationView {
        formatted: pairing::format_code(&i.code),
        code: i.code,
        expires_ms: i.expires_ms,
        attempts_left: i.attempts_left,
    }))
}

async fn post_invite_close(State(st): State<Arc<ApiState>>) -> ApiResult<Ack> {
    node::close_invitation(&st.inner);
    ok()
}

async fn get_pair(State(st): State<Arc<ApiState>>) -> ApiResult<PairingView> {
    Ok(Json(pairing_view(&st.inner)))
}

async fn post_join(State(st): State<Arc<ApiState>>, body: Bytes) -> ApiResult<JoinResponse> {
    let req: JoinRequest = parse(&body)?;
    let code = pairing::normalize_code(&req.code).ok_or_else(|| ApiError::bad("the code must be 8 digits"))?;
    let addr: SocketAddr = match (&req.address, &req.device_id) {
        (Some(a), _) => a
            .trim()
            .parse()
            .map_err(|_| ApiError::bad("address must be host:port, for example 127.0.0.1:47224"))?,
        (None, Some(d)) => {
            let id = DeviceId::parse(d).ok_or_else(|| ApiError::bad("invalid device id"))?;
            st.inner
                .nearby
                .lock()
                .expect("nearby lock")
                .get(&id)
                .map(|n| n.addr)
                .ok_or_else(|| ApiError::not_found("that device is not visible on the network now"))?
        }
        (None, None) => return Err(ApiError::bad("give the other device's address or device id")),
    };
    let session = node::join(&st.inner, code, addr);
    Ok(Json(JoinResponse { session }))
}

async fn post_decision(State(st): State<Arc<ApiState>>, Path(id): Path<String>, body: Bytes) -> ApiResult<Ack> {
    let id: u64 = id.parse().map_err(|_| ApiError::bad("session id must be a number"))?;
    let req: DecisionRequest = parse(&body)?;
    node::decide(&st.inner, id, req.accept)?;
    ok()
}

async fn post_folder(State(st): State<Arc<ApiState>>, body: Bytes) -> ApiResult<FolderRow> {
    let req: AddFolderRequest = parse(&body)?;
    let mut peers = Vec::new();
    for p in &req.peers {
        peers.push(DeviceId::parse(p).ok_or_else(|| ApiError::bad(format!("invalid device id {p}")))?);
    }
    let path = PathBuf::from(&req.path);
    let id = req.id;
    let row = node::blocking(&st.inner, move |inner| node::add_folder(inner, &path, &id, &peers)).await?;
    Ok(Json(row))
}

async fn post_limit(State(st): State<Arc<ApiState>>, body: Bytes) -> ApiResult<Ack> {
    let req: LimitRequest = parse(&body)?;
    let peer = match &req.peer {
        None => None,
        Some(p) => Some(DeviceId::parse(p).ok_or_else(|| ApiError::bad("invalid device id"))?),
    };
    let (bytes_per_sec, use_default) = (req.bytes_per_sec, req.use_default);
    // `Err(device)` when the device is not paired.
    let done = node::blocking(&st.inner, move |inner| {
        let detail = match peer {
            None => {
                // Written to config.toml too (atomically), so the default survives a restart the way
                // per-device limits, kept in the index, already did.
                let mut cfg = inner.home.load_config()?;
                cfg.limits.upload_bytes_per_sec = bytes_per_sec;
                inner.home.save_config(&cfg)?;
                inner
                    .default_limit
                    .store(bytes_per_sec, std::sync::atomic::Ordering::Relaxed);
                format!("default upload limit per device: {}", describe_rate(bytes_per_sec))
            }
            Some(id) => {
                let limit = if use_default { None } else { Some(bytes_per_sec) };
                if !inner.db.set_peer_limit(&id, limit)? {
                    return Ok(Err(id));
                }
                format!(
                    "upload limit to {}: {}",
                    inner.peer_name(&id),
                    limit.map(describe_rate).unwrap_or_else(|| "the default".into())
                )
            }
        };
        inner.refresh_limits();
        inner.history(HistoryEvent {
            kind: "limit-changed".into(),
            device_id: Some(inner.device_id.to_string()),
            device_name: Some(inner.name.clone()),
            detail: Some(detail),
            ..Default::default()
        });
        Ok(Ok(()))
    })
    .await?;
    if let Err(id) = done {
        return Err(ApiError::not_found(format!("device {id} is not paired")));
    }
    ok()
}

fn describe_rate(bps: u64) -> String {
    if bps == 0 {
        "unlimited".into()
    } else {
        format!("{}/s", crate::util::format_bytes(bps))
    }
}

async fn post_rescan(State(st): State<Arc<ApiState>>, body: Bytes) -> ApiResult<RescanResponse> {
    let req: RescanRequest = if body.is_empty() {
        RescanRequest { folder: None }
    } else {
        parse(&body)?
    };
    let mut changes = 0;
    for f in st.inner.folder_list() {
        if req.folder.as_deref().is_some_and(|id| id != f.row.folder_id) {
            continue;
        }
        changes += node::run_scan(&st.inner, &f).await?.changes.len();
    }
    Ok(Json(RescanResponse { changes }))
}

async fn post_shutdown(State(st): State<Arc<ApiState>>) -> ApiResult<Ack> {
    let _ = st.inner.shutdown.send(true);
    ok()
}

const INDEX_HTML: &str = include_str!("../ui/index.html");
const APP_JS: &str = include_str!("../ui/app.js");
const STYLE_CSS: &str = include_str!("../ui/style.css");
const FONT_REGULAR: &[u8] = include_bytes!("../ui/fonts/PublicSans-Regular.woff2");
const FONT_SEMIBOLD: &[u8] = include_bytes!("../ui/fonts/PublicSans-SemiBold.woff2");
const FONT_BOLD: &[u8] = include_bytes!("../ui/fonts/PublicSans-Bold.woff2");

async fn index() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], INDEX_HTML)
}
async fn app_js() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "text/javascript; charset=utf-8")], APP_JS)
}
async fn style_css() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], STYLE_CSS)
}
async fn font(Path(name): Path<String>) -> Response {
    let data = match name.as_str() {
        "PublicSans-Regular.woff2" => FONT_REGULAR,
        "PublicSans-SemiBold.woff2" => FONT_SEMIBOLD,
        "PublicSans-Bold.woff2" => FONT_BOLD,
        _ => return ApiError::not_found("no such font").into_response(),
    };
    ([(header::CONTENT_TYPE, "font/woff2")], data).into_response()
}

async fn guard(State(st): State<Arc<ApiState>>, req: Request, next: Next) -> Response {
    let headers = req.headers();
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("");
    if !st.hosts.iter().any(|h| h.eq_ignore_ascii_case(host)) {
        return ApiError(StatusCode::FORBIDDEN, "host not allowed".into()).into_response();
    }
    let changes_state = !matches!(*req.method(), Method::GET | Method::HEAD);
    if changes_state && let Some(origin) = headers.get(header::ORIGIN) {
        let origin = origin.to_str().unwrap_or("");
        if !st.origins.iter().any(|o| o.eq_ignore_ascii_case(origin)) {
            return ApiError(StatusCode::FORBIDDEN, "cross-origin request refused".into()).into_response();
        }
    }
    if req.uri().path().starts_with("/api/") {
        let presented = headers
            .get(header::AUTHORIZATION)
            .and_then(|h| h.to_str().ok())
            .and_then(|h| h.strip_prefix("Bearer "))
            .unwrap_or("");
        let good: bool = presented.as_bytes().ct_eq(st.inner.token.as_bytes()).into();
        if !good {
            return ApiError(StatusCode::UNAUTHORIZED, "missing or wrong API token".into()).into_response();
        }
    }
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; script-src 'self'; style-src 'self'; font-src 'self'; img-src 'self' data:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ),
    );
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

pub fn router(inner: Arc<Inner>, port: u16) -> Router {
    let hosts = vec![
        format!("127.0.0.1:{port}"),
        format!("localhost:{port}"),
        format!("[::1]:{port}"),
    ];
    let origins = hosts.iter().map(|h| format!("http://{h}")).collect();
    let st = Arc::new(ApiState { inner, hosts, origins });
    Router::new()
        .route("/", get(index))
        .route("/app.js", get(app_js))
        .route("/style.css", get(style_css))
        .route("/fonts/{name}", get(font))
        .route("/api/state", get(get_state))
        .route("/api/history", get(get_history))
        .route("/api/conflicts", get(get_conflicts))
        .route("/api/conflicts/{id}/resolve", post(post_resolve))
        .route("/api/pair", get(get_pair))
        .route("/api/pair/invite", post(post_invite))
        .route("/api/pair/invite/close", post(post_invite_close))
        .route("/api/pair/join", post(post_join))
        .route("/api/pair/{id}/decision", post(post_decision))
        .route("/api/folders", post(post_folder))
        .route("/api/limit", post(post_limit))
        .route("/api/rescan", post(post_rescan))
        .route("/api/shutdown", post(post_shutdown))
        .fallback(|| async { ApiError::not_found("not found") })
        .layer(middleware::from_fn_with_state(st.clone(), guard))
        .with_state(st)
}

/// Binds the UI address from the configuration and serves until shutdown.
pub async fn bind(inner: &Inner) -> Result<TcpListener> {
    let addr = inner.config.ui;
    if !addr.ip().is_loopback() {
        anyhow::bail!("the API only listens on loopback addresses, not {addr}");
    }
    TcpListener::bind(addr)
        .await
        .map_err(|e| anyhow::anyhow!("binding the web UI on {addr}: {e}"))
}

pub async fn serve(inner: Arc<Inner>, listener: TcpListener) -> Result<()> {
    let port = listener.local_addr()?.port();
    let mut shutdown = inner.shutdown.subscribe();
    let app = router(inner, port);
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            while !*shutdown.borrow() {
                if shutdown.changed().await.is_err() {
                    break;
                }
            }
        })
        .await?;
    Ok(())
}
