//! `ronin-mesh`: the daemon and the command-line client.

use std::{
    io::{BufRead, Write},
    net::SocketAddr,
    path::PathBuf,
    process::ExitCode,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand, ValueEnum};
use ronin_mesh::{
    api::{self, Ack, AddFolderRequest, DecisionRequest, JoinRequest, JoinResponse, LimitRequest, PairingView, RescanRequest, RescanResponse, ResolveRequest, SessionView, StateView},
    client::Client,
    config::{Config, DEFAULT_DISCOVERY_PORT, DEFAULT_DISCOVERY_PORTS, DEFAULT_LISTEN, DEFAULT_UI, DiscoveryConfig, DiscoveryMode, Home, LimitsConfig},
    db::{ConflictRow, FolderRow, HistoryEvent},
    node::{Node, init_home},
    sync::Choice,
    util::{format_bytes, format_utc, parse_bytes},
};

#[derive(Parser)]
#[command(name = "ronin-mesh", version, about = "Peer-to-peer folder sync between your own devices.")]
struct Cli {
    /// Device home directory (default: RONIN_MESH_HOME, else the platform's local data folder).
    #[arg(long, global = true)]
    home: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create a device: identity key, configuration, API token and an empty index.
    Init {
        #[arg(long)]
        name: String,
        /// Sync listener address. Loopback by default; other machines need a LAN address here.
        #[arg(long, default_value = DEFAULT_LISTEN)]
        listen: SocketAddr,
        /// Web UI and API address (loopback only).
        #[arg(long, default_value = DEFAULT_UI)]
        ui: SocketAddr,
        #[arg(long, value_enum, default_value = "loopback")]
        discovery: DiscoveryMode,
        /// This device's UDP beacon port.
        #[arg(long, default_value_t = DEFAULT_DISCOVERY_PORT)]
        discovery_port: u16,
        /// Loopback discovery: beacon ports of the devices on this machine, comma-separated.
        #[arg(long, value_delimiter = ',', default_values_t = DEFAULT_DISCOVERY_PORTS)]
        discovery_ports: Vec<u16>,
        /// Default upload limit per device, e.g. 2MiB (0 = unlimited).
        #[arg(long, default_value = "0")]
        limit: String,
    },
    /// Run the device in the foreground until `stop` or Ctrl+C.
    Daemon,
    /// Show this device, its paired devices, folders and transfers.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Pair with another device (short code + short authentication string).
    Pair {
        #[command(subcommand)]
        cmd: PairCmd,
    },
    /// Share a folder under a folder id; other devices add their own folder with the same id.
    AddFolder {
        path: PathBuf,
        #[arg(long)]
        id: String,
        /// Limit the folder to these paired devices (default: every paired device).
        #[arg(long = "peer")]
        peers: Vec<String>,
    },
    /// Show the synchronisation history, newest first.
    History {
        #[arg(long, default_value_t = 30)]
        limit: usize,
        #[arg(long)]
        folder: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// List conflicts (open ones unless --all).
    Conflicts {
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Resolve a conflict.
    Resolve {
        id: i64,
        #[arg(value_enum)]
        choice: ChoiceArg,
    },
    /// Set the upload limit (e.g. 512KiB, 2MiB, 0 for unlimited), per device or as the default.
    Limit {
        rate: String,
        /// A paired device id; without it the default for every device is set.
        #[arg(long)]
        peer: Option<String>,
        /// With --peer: drop the device's own limit and use the default.
        #[arg(long)]
        use_default: bool,
    },
    /// Scan folders for changes now.
    Rescan {
        #[arg(long)]
        folder: Option<String>,
    },
    /// Print the web UI address with its access token.
    UiUrl,
    /// Stop the running device.
    Stop,
}

#[derive(Subcommand)]
enum PairCmd {
    /// Open an invitation, show its code, then compare the authentication string when a device joins.
    Invite {
        /// Accept only if the authentication string equals this value (for scripts); otherwise you are asked.
        #[arg(long)]
        accept: Option<String>,
        /// Print the code and return without waiting.
        #[arg(long)]
        no_wait: bool,
        #[arg(long, default_value_t = 600)]
        timeout: u64,
    },
    /// Join another device's invitation with the code it shows.
    Join {
        code: String,
        /// The other device's sync address, host:port.
        #[arg(long)]
        addr: Option<String>,
        /// Or the other device's id, if it is visible through discovery.
        #[arg(long)]
        device: Option<String>,
        #[arg(long)]
        accept: Option<String>,
        #[arg(long, default_value_t = 600)]
        timeout: u64,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum ChoiceArg {
    KeepCurrent,
    KeepCopy,
    KeepBoth,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(1)
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    let home = Home::resolve(cli.home.as_deref())?;
    match cli.cmd {
        Cmd::Init { name, listen, ui, discovery, discovery_port, discovery_ports, limit } => {
            let upload = parse_bytes(&limit).ok_or_else(|| anyhow!("cannot read the limit {limit:?}"))?;
            let cfg = Config {
                name,
                listen,
                ui,
                discovery: DiscoveryConfig { mode: discovery, port: discovery_port, ports: discovery_ports, interval_secs: 2 },
                limits: LimitsConfig { upload_bytes_per_sec: upload },
            };
            let id = init_home(&home, &cfg)?;
            println!("Created device {} ({})", cfg.name, id.grouped());
            println!("  home       {}", home.dir.display());
            println!("  sync       {}", cfg.listen);
            println!("  web UI     http://{}", cfg.ui);
            println!("  discovery  {:?}", cfg.discovery.mode);
            println!("Start it with: ronin-mesh --home \"{}\" daemon", home.dir.display());
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Daemon => daemon(home),
        Cmd::Status { json } => {
            let c = Client::from_home(&home)?;
            let s: StateView = c.get("/api/state")?;
            if json {
                println!("{}", serde_json::to_string_pretty(&s)?);
            } else {
                print_status(&s);
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Pair { cmd } => pair(&home, cmd),
        Cmd::AddFolder { path, id, peers } => {
            let c = Client::from_home(&home)?;
            let path = std::path::absolute(&path).unwrap_or(path);
            let row: FolderRow =
                c.post("/api/folders", &AddFolderRequest { path: path.to_string_lossy().into_owned(), id, peers })?;
            println!("Sharing {} as folder \"{}\"", row.path, row.folder_id);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::History { limit, folder, json } => {
            let c = Client::from_home(&home)?;
            let mut q = format!("/api/history?limit={limit}");
            if let Some(f) = folder {
                q.push_str(&format!("&folder={f}"));
            }
            let events: Vec<HistoryEvent> = c.get(&q)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&events)?);
            } else {
                for e in events {
                    print_event(&e);
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Conflicts { all, json } => {
            let c = Client::from_home(&home)?;
            let list: Vec<ConflictRow> = c.get(&format!("/api/conflicts?all={all}"))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&list)?);
            } else if list.is_empty() {
                println!("No {}conflicts.", if all { "" } else { "open " });
            } else {
                for k in list {
                    println!("#{}  {}  {}", k.id, k.folder, k.path);
                    println!("     kept:  {} (edited on {} at {} UTC)", k.path, k.kept_by, format_utc(k.kept_ms));
                    println!("     copy:  {} (edited on {} at {} UTC)", k.copy_path, k.copy_by, format_utc(k.copy_ms));
                    match k.resolution {
                        Some(r) => println!("     resolved: {r}"),
                        None => println!("     resolve with: ronin-mesh resolve {} keep-current|keep-copy|keep-both", k.id),
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Resolve { id, choice } => {
            let c = Client::from_home(&home)?;
            let choice = match choice {
                ChoiceArg::KeepCurrent => Choice::KeepCurrent,
                ChoiceArg::KeepCopy => Choice::KeepCopy,
                ChoiceArg::KeepBoth => Choice::KeepBoth,
            };
            let _: Ack = c.post(&format!("/api/conflicts/{id}/resolve"), &ResolveRequest { choice })?;
            println!("Conflict #{id} resolved.");
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Limit { rate, peer, use_default } => {
            let c = Client::from_home(&home)?;
            let bps = parse_bytes(&rate).ok_or_else(|| anyhow!("cannot read the rate {rate:?}; try 512KiB or 2MiB"))?;
            let _: Ack = c.post("/api/limit", &LimitRequest { bytes_per_sec: bps, peer: peer.clone(), use_default })?;
            let what = if bps == 0 { "unlimited".to_string() } else { format!("{}/s", format_bytes(bps)) };
            match peer {
                Some(p) if use_default => println!("Device {p} now uses the default limit."),
                Some(p) => println!("Upload limit to {p}: {what}"),
                None => println!("Default upload limit per device: {what}"),
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Rescan { folder } => {
            let c = Client::from_home(&home)?;
            let r: RescanResponse = c.post("/api/rescan", &RescanRequest { folder })?;
            println!("{} change(s) indexed.", r.changes);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::UiUrl => {
            println!("{}", Client::from_home(&home)?.ui_url());
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Stop => {
            let _: Ack = Client::from_home(&home)?.post("/api/shutdown", &serde_json::json!({}))?;
            println!("Stopping.");
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn daemon(home: Home) -> Result<ExitCode> {
    let filter = tracing_subscriber::EnvFilter::try_from_env("RONIN_MESH_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).with_ansi(false).init();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build()?;
    rt.block_on(async move {
        let started = Instant::now();
        let node = Node::start(home).await?;
        let listener = api::bind(&node.inner).await?;
        let ui = listener.local_addr()?;
        println!(
            "ronin-mesh {}: {} ({}) ready in {} ms; sync {}, web UI http://{} (ronin-mesh ui-url prints the address with its token)",
            ronin_mesh::version(),
            node.inner.name,
            node.inner.device_id.grouped(),
            started.elapsed().as_millis(),
            node.inner.sync_addr,
            ui
        );
        std::io::stdout().flush().ok();
        let server = tokio::spawn(api::serve(node.inner.clone(), listener));
        tokio::select! {
            _ = node.wait() => {}
            _ = tokio::signal::ctrl_c() => { let _ = node.inner.shutdown.send(true); }
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
        println!("ronin-mesh: stopped");
        Ok::<_, anyhow::Error>(())
    })?;
    rt.shutdown_timeout(Duration::from_secs(2));
    Ok(ExitCode::SUCCESS)
}

fn rate(bps: f64) -> String {
    format!("{}/s", format_bytes(bps.max(0.0) as u64))
}

fn print_status(s: &StateView) {
    let d = &s.device;
    println!("Ronin Mesh {} | {} | {}", d.version, d.name, d.grouped_id);
    println!("  sync {}  web UI http://{}  discovery {}  up {} s", d.listen, d.ui, d.discovery, d.uptime_s);
    println!("Devices");
    if s.peers.is_empty() {
        println!("  none paired yet (ronin-mesh pair invite)");
    }
    for p in &s.peers {
        let limit = if p.effective_limit_bps == 0 { "no limit".into() } else { format!("limit {}", rate(p.effective_limit_bps as f64)) };
        println!(
            "  {:<12} {:<9} {:<21} up {:>11}  down {:>11}  {}",
            p.name,
            if p.connected { "online" } else { "offline" },
            p.address.clone().unwrap_or_else(|| "-".into()),
            rate(p.rate_out_bps),
            rate(p.rate_in_bps),
            limit
        );
    }
    println!("Folders");
    if s.folders.is_empty() {
        println!("  none shared yet (ronin-mesh add-folder <path> --id <name>)");
    }
    for f in &s.folders {
        let state = if f.need_files > 0 {
            format!("needs {} file(s), {}", f.need_files, format_bytes(f.need_bytes))
        } else {
            "in sync".into()
        };
        println!("  {:<12} {} files, {:<10} {}  {}", f.id, f.files, format_bytes(f.bytes), state, f.path);
        if let Some(e) = &f.error {
            println!("               last problem: {e}");
        }
    }
    if !s.transfers.is_empty() {
        println!("Transfers");
        for t in &s.transfers {
            let pct = if t.size == 0 { 100.0 } else { t.done as f64 * 100.0 / t.size as f64 };
            println!(
                "  {}/{} from {}  {:.0}%  sent {}, reused {}, resumed {}",
                t.folder,
                t.path,
                t.peer_name.clone().unwrap_or_else(|| "-".into()),
                pct,
                format_bytes(t.fetched),
                format_bytes(t.reused),
                format_bytes(t.resumed)
            );
        }
    }
    if s.conflicts_open > 0 {
        println!("Conflicts: {} open (ronin-mesh conflicts)", s.conflicts_open);
    }
}

fn print_event(e: &HistoryEvent) {
    let place = match (&e.folder, &e.path) {
        (Some(f), Some(p)) => format!("{f}/{p}"),
        (Some(f), None) => f.clone(),
        _ => String::new(),
    };
    let who = e.device_name.clone().unwrap_or_default();
    println!(
        "{}  {:<17} {:<34} {:<10} {}",
        format_utc(e.at_ms),
        e.kind,
        place,
        who,
        e.detail.clone().unwrap_or_default()
    );
}

fn find_session(v: &PairingView, id: u64) -> Option<&SessionView> {
    v.sessions.iter().find(|s| s.id == id)
}

/// Waits for the session to need a decision, asks for it (or compares with `accept`), then waits for
/// the result. Returns the exit code.
fn confirm_session(c: &Client, id: u64, accept: Option<String>, timeout: Duration) -> Result<ExitCode> {
    let deadline = Instant::now() + timeout;
    let mut asked = false;
    loop {
        if Instant::now() > deadline {
            bail!("pairing did not finish within {} s", timeout.as_secs());
        }
        let v: PairingView = c.get("/api/pair")?;
        let s = find_session(&v, id).ok_or_else(|| anyhow!("pairing session {id} disappeared"))?;
        match s.phase.as_str() {
            "awaiting-decision" if !asked => {
                asked = true;
                let sas = s.sas.clone().unwrap_or_default();
                let peer = s.peer_name.clone().unwrap_or_else(|| "the other device".into());
                println!();
                println!("  Authentication string:  {sas}");
                println!("  Compare it with the one {peer} shows.");
                let yes = match &accept {
                    Some(expected) => {
                        let a: String = expected.chars().filter(|c| c.is_ascii_digit()).collect();
                        let b: String = sas.chars().filter(|c| c.is_ascii_digit()).collect();
                        if a != b {
                            eprintln!("  The strings differ ({expected} expected): refusing to pair.");
                        }
                        a == b
                    }
                    None => {
                        print!("  Same digits on both devices? Type yes to pair: ");
                        std::io::stdout().flush().ok();
                        let mut line = String::new();
                        std::io::stdin().lock().read_line(&mut line)?;
                        matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
                    }
                };
                let _: Ack = c.post(&format!("/api/pair/{id}/decision"), &DecisionRequest { accept: yes })?;
                if !yes {
                    println!("Pairing refused.");
                    return Ok(ExitCode::from(3));
                }
                println!("  Waiting for the other device to confirm...");
            }
            "paired" => {
                println!(
                    "Paired with {} ({}).",
                    s.peer_name.clone().unwrap_or_default(),
                    s.peer_id.clone().unwrap_or_default()
                );
                return Ok(ExitCode::SUCCESS);
            }
            "rejected" => {
                println!("The pairing was not confirmed on both devices.");
                return Ok(ExitCode::from(3));
            }
            "failed" => bail!("pairing failed: {}", s.error.clone().unwrap_or_default()),
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn pair(home: &Home, cmd: PairCmd) -> Result<ExitCode> {
    let c = Client::from_home(home)?;
    match cmd {
        PairCmd::Invite { accept, no_wait, timeout } => {
            let before: PairingView = c.get("/api/pair")?;
            let known: Vec<u64> = before.sessions.iter().map(|s| s.id).collect();
            let inv: api::InvitationView = c.post("/api/pair/invite", &serde_json::json!({}))?;
            let state: StateView = c.get("/api/state")?;
            println!("Pairing code:  {}   (valid 10 minutes, {} attempts)", inv.formatted, inv.attempts_left);
            println!("On the other device run:");
            println!("  ronin-mesh pair join {} --addr {}", inv.formatted, state.device.listen);
            if no_wait {
                return Ok(ExitCode::SUCCESS);
            }
            println!("Waiting for the other device...");
            let deadline = Instant::now() + Duration::from_secs(timeout);
            let id = loop {
                if Instant::now() > deadline {
                    bail!("no device joined within {timeout} s");
                }
                let v: PairingView = c.get("/api/pair")?;
                if let Some(s) = v.sessions.iter().find(|s| s.role == "inviter" && !known.contains(&s.id)) {
                    break s.id;
                }
                std::thread::sleep(Duration::from_millis(250));
            };
            confirm_session(&c, id, accept, Duration::from_secs(timeout))
        }
        PairCmd::Join { code, addr, device, accept, timeout } => {
            let r: JoinResponse = c
                .post("/api/pair/join", &JoinRequest { code, address: addr, device_id: device })
                .context("starting to pair")?;
            confirm_session(&c, r.session, accept, Duration::from_secs(timeout))
        }
    }
}
