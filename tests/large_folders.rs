//! Large folders, measured: a folder of 10,000 or 100,000 small files (1 to 4 KiB, 1,000 per
//! directory) plus three files of 128 MiB is indexed by one device and synced to a second one. Ignored
//! by default (they take minutes); run one with
//!
//! ```text
//! cargo test --release --test large_folders -- --ignored --nocapture large_folder_10k
//! ```
//!
//! What is recorded (`MEASURE` lines, also appended to `.scratch/e2e/measurements.txt`):
//! * indexing time on the first device, and how long its API took to answer meanwhile;
//! * the first sync: time, files per second, and the API answer times of both devices during it;
//! * a round with no change: CPU time both daemons use in 30 idle seconds, and a full rescan;
//! * one changed file: time until the second device has it;
//! * peak memory of both daemons.
//!
//! The generated source folder is kept in `.scratch/large/` between runs (writing 100,000 files takes
//! a while); the receiving side starts empty every time. `RONIN_MESH_BIN` runs another build of the
//! daemon on the same workload (how the 0.1.1 figures were taken); `LARGE_FOLDER_TIMEOUT_S` caps the
//! first sync (the run then records how far it got and skips the later steps).

mod common;

use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use common::*;
use ronin_mesh::{
    api::{RescanResponse, StateView},
    db::HistoryEvent,
};
use serde_json::json;

const LARGE_FILES: usize = 3;
const LARGE_SIZE: usize = 128 * 1024 * 1024;

fn small_path(i: usize) -> String {
    format!("d{:03}/f{i:06}.txt", i / 1000)
}

fn small_size(i: usize) -> usize {
    1024 + (i * 7919) % 3072
}

fn large_path(k: usize) -> String {
    format!("large/big-{k}.bin")
}

/// The source folder for `n` small files, generated once.
fn source(n: usize) -> PathBuf {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join(".scratch").join("large");
    let dir = base.join(format!("data-{n}"));
    let marker = base.join(format!("data-{n}.complete"));
    if marker.exists() {
        return dir;
    }
    if dir.exists() {
        fs::remove_dir_all(&dir).unwrap();
    }
    let t = Instant::now();
    for i in 0..n {
        let p = dir.join(small_path(i));
        if i % 1000 == 0 {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
        }
        fs::write(&p, pseudo_random(small_size(i), i as u64 + 1)).unwrap();
    }
    fs::create_dir_all(dir.join("large")).unwrap();
    for k in 0..LARGE_FILES {
        fs::write(
            dir.join(large_path(k)),
            pseudo_random(LARGE_SIZE, 10_000_000 + k as u64),
        )
        .unwrap();
    }
    fs::write(&marker, format!("{n}")).unwrap();
    println!(
        "generated {n} small files and {LARGE_FILES} large ones in {:.1} s",
        t.elapsed().as_secs_f64()
    );
    dir
}

/// Answer times of one API endpoint, in milliseconds.
#[derive(Default)]
struct Latency(Vec<f64>);

impl Latency {
    fn time<T>(&mut self, f: impl FnOnce() -> T) -> T {
        let t = Instant::now();
        let out = f();
        self.0.push(t.elapsed().as_secs_f64() * 1000.0);
        out
    }

    fn summary(&self) -> String {
        if self.0.is_empty() {
            return "no samples".into();
        }
        let mut v = self.0.clone();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let at = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
        format!(
            "{} samples, median {:.1} ms, p99 {:.1} ms, max {:.1} ms, {} over 1 s",
            v.len(),
            at(0.5),
            at(0.99),
            v[v.len() - 1],
            v.iter().filter(|x| **x > 1000.0).count()
        )
    }
}

/// Total CPU time of a process in milliseconds (Windows: PowerShell; elsewhere /proc).
fn cpu_ms(pid: u32) -> Option<f64> {
    if cfg!(windows) {
        let out = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!("(Get-Process -Id {pid}).TotalProcessorTime.TotalMilliseconds"),
            ])
            .output()
            .ok()?;
        String::from_utf8_lossy(&out.stdout).trim().parse().ok()
    } else {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let f: Vec<&str> = stat.rsplit(')').next()?.split_whitespace().collect();
        let ticks: f64 = f.get(11)?.parse::<f64>().ok()? + f.get(12)?.parse::<f64>().ok()?;
        Some(ticks * 10.0)
    }
}

fn folder<'a>(s: &'a StateView, id: &str) -> Option<&'a ronin_mesh::api::FolderView> {
    s.folders.iter().find(|f| f.id == id)
}

fn label() -> String {
    match std::env::var("RONIN_MESH_BIN") {
        Ok(p) => format!("[{}]", p),
        Err(_) => format!("[this build, {}]", env!("CARGO_PKG_VERSION")),
    }
}

fn run(n: usize, default_timeout_s: u64) {
    let _p = ports_lock();
    let timeout = Duration::from_secs(
        std::env::var("LARGE_FOLDER_TIMEOUT_S")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default_timeout_s),
    );
    let src = source(n);
    let total = n + LARGE_FILES;
    let total_bytes: u64 = (0..n).map(|i| small_size(i) as u64).sum::<u64>() + (LARGE_FILES * LARGE_SIZE) as u64;
    let tag = format!("large {n} {}", label());
    let dir = scratch(&format!("large-{n}"));
    let mut a = Node::init(&dir, 0, "alpha", &["--discovery", "off"]);
    a.data = src.clone();
    let mut b = Node::init(&dir, 1, "bravo", &["--discovery", "off"]);
    a.start();
    b.start();
    pair(&a, &b);
    let (ca, cb) = (a.client(), b.client());

    // 1. Index on alpha, with alpha's API polled meanwhile.
    let mut lat_index = Latency::default();
    let t0 = Instant::now();
    a.add_folder("big");
    loop {
        let h: Vec<HistoryEvent> = lat_index.time(|| ca.get("/api/history?limit=20").unwrap());
        if h.iter().any(|e| e.kind == "folder-indexed") {
            break;
        }
        let _: StateView = lat_index.time(|| ca.get("/api/state").unwrap());
        assert!(
            t0.elapsed() < Duration::from_secs(1800),
            "indexing took over 30 minutes"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let index_s = t0.elapsed().as_secs_f64();
    record(&format!(
        "{tag}: index {total} files ({total_bytes} bytes) in {index_s:.1} s; alpha's API meanwhile: {}",
        lat_index.summary()
    ));

    // 2. First sync to bravo, both APIs polled meanwhile.
    let (mut lat_a, mut lat_b) = (Latency::default(), Latency::default());
    let t1 = Instant::now();
    b.add_folder("big");
    let mut last_progress = Instant::now();
    let (finished, have) = loop {
        let sb: StateView = lat_b.time(|| cb.get("/api/state").unwrap());
        let _: StateView = lat_a.time(|| ca.get("/api/state").unwrap());
        let f = folder(&sb, "big").unwrap();
        if f.files == total as u64 && f.need_files == 0 {
            break (true, f.files);
        }
        if t1.elapsed() > timeout {
            break (false, f.files);
        }
        if last_progress.elapsed() > Duration::from_secs(60) {
            println!(
                "{tag}: {:.0} s: bravo has {} of {total} files, needs {}",
                t1.elapsed().as_secs_f64(),
                f.files,
                f.need_files
            );
            last_progress = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    let sync_s = t1.elapsed().as_secs_f64();
    if finished {
        record(&format!(
            "{tag}: first sync of {total} files, {total_bytes} bytes in {sync_s:.1} s = {:.0} files/s, {:.1} MiB/s",
            total as f64 / sync_s,
            total_bytes as f64 / sync_s / 1048576.0
        ));
    } else {
        record(&format!(
            "{tag}: first sync did NOT finish within {:.0} s: bravo had {have} of {total} files ({:.0} files/s so far)",
            sync_s,
            have as f64 / sync_s
        ));
    }
    record(&format!("{tag}: during the sync, bravo's API: {}", lat_b.summary()));
    record(&format!("{tag}: during the sync, alpha's API: {}", lat_a.summary()));

    if finished {
        // Spot checks of content.
        for i in (0..n).step_by((n / 200).max(1)) {
            assert_eq!(
                b.read(&small_path(i)),
                Some(pseudo_random(small_size(i), i as u64 + 1)),
                "{}",
                small_path(i)
            );
        }
        for k in 0..LARGE_FILES {
            assert_eq!(fs::metadata(b.path(&large_path(k))).unwrap().len(), LARGE_SIZE as u64);
        }

        // 3. Nothing changes: CPU used by both daemons in 30 idle seconds (after 10 s to settle).
        std::thread::sleep(Duration::from_secs(10));
        let (a0, b0) = (cpu_ms(a.pid()), cpu_ms(b.pid()));
        let scans0 = (
            folder(&a.state(), "big").unwrap().scans,
            folder(&b.state(), "big").unwrap().scans,
        );
        std::thread::sleep(Duration::from_secs(30));
        let (a1, b1) = (cpu_ms(a.pid()), cpu_ms(b.pid()));
        let scans1 = (
            folder(&a.state(), "big").unwrap().scans,
            folder(&b.state(), "big").unwrap().scans,
        );
        let fmt = |x: Option<f64>, y: Option<f64>| match (x, y) {
            (Some(x), Some(y)) => format!("{:.0} ms ({:.1} % of one core)", y - x, (y - x) / 300.0),
            _ => "not measured".into(),
        };
        record(&format!(
            "{tag}: 30 idle seconds: CPU alpha {}, bravo {}; scans in that time: alpha {}, bravo {}",
            fmt(a0, a1),
            fmt(b0, b1),
            scans1.0.saturating_sub(scans0.0),
            scans1.1.saturating_sub(scans0.1)
        ));

        // A full rescan of the unchanged folder, asked through the API.
        let t = Instant::now();
        let r: RescanResponse = ca.post("/api/rescan", &json!({ "folder": "big" })).unwrap();
        record(&format!(
            "{tag}: full rescan of the unchanged folder on alpha: {:.2} s, {} changes",
            t.elapsed().as_secs_f64(),
            r.changes
        ));

        // 4. One file changes.
        let changed = small_path(n / 2);
        let content = pseudo_random(2048, 424242);
        let t = Instant::now();
        a.write(&changed, &content);
        wait_until("bravo has the changed file", Duration::from_secs(600), || {
            b.read(&changed).as_deref() == Some(&content[..])
        });
        record(&format!(
            "{tag}: one changed file reached bravo in {:.2} s",
            t.elapsed().as_secs_f64()
        ));
        // Put the original back: the source folder is reused by the next run.
        a.write(&changed, &pseudo_random(small_size(n / 2), (n / 2) as u64 + 1));
    }
    record(&format!(
        "{tag}: peak working set alpha {} bytes, bravo {} bytes",
        peak_memory(a.pid())
            .map(|v| v.to_string())
            .unwrap_or_else(|| "not measured".into()),
        peak_memory(b.pid())
            .map(|v| v.to_string())
            .unwrap_or_else(|| "not measured".into())
    ));
    a.stop();
    b.stop();
    // The daemons' logs (with their timing lines) are kept in `.scratch/large/logs/`; the source
    // folder stays for the next run; the rest of this run's scratch goes.
    let logs = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(".scratch")
        .join("large")
        .join("logs")
        .join(format!("{n}-{}", ronin_mesh::util::now_ms()));
    fs::create_dir_all(&logs).unwrap();
    for name in ["alpha.log", "bravo.log"] {
        let _ = fs::copy(dir.join(name), logs.join(name));
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
#[ignore]
fn large_folder_10k() {
    run(10_000, 1200);
}

#[test]
#[ignore]
fn large_folder_100k() {
    run(100_000, 1800);
}

/// Seconds, for the profile lines.
fn secs(d: Duration) -> String {
    format!("{:.2} s", d.as_secs_f64())
}

/// The parts of a large folder's work measured in-process (no daemons, no ports): the first scan,
/// unchanged scans, storing a peer's index of the folder, and what one round of the puller reads
/// (0.1.1: every local and every remote entry; since 0.2.0: only the paths whose versions differ).
/// `LARGE_PROFILE_N` picks the folder (default 100,000).
#[test]
#[ignore]
fn profile_large_folder() {
    use ronin_mesh::{
        db::{Db, FolderRow},
        ids::Identity,
        scan,
    };
    let n: usize = std::env::var("LARGE_PROFILE_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100_000);
    let src = source(n);
    let tag = format!("profile {n} [this build, {}]", env!("CARGO_PKG_VERSION"));
    let dir = scratch(&format!("profile-{n}"));
    let db = Db::open(&dir.join("mesh.db")).unwrap();
    db.add_folder(
        &FolderRow {
            folder_id: "big".into(),
            path: src.to_string_lossy().into_owned(),
            index_id: 1,
            sequence: 0,
            added_ms: 0,
        },
        &[],
    )
    .unwrap();
    for label in ["first scan", "unchanged scan", "unchanged scan again"] {
        let row = db.folder("big").unwrap().unwrap();
        let t = Instant::now();
        let o = scan::scan(&db, &row, 1, "alpha", "alpha-id", ronin_mesh::util::now_ms()).unwrap();
        record(&format!(
            "{tag}: {label}: {} in all; reading the index {}, listing the folder {}, hashing {}, writing the index {}; {} changes, {} unchanged",
            secs(t.elapsed()),
            secs(o.times.load),
            secs(o.times.walk),
            secs(o.times.hash),
            secs(o.times.write),
            o.changes.len(),
            o.unchanged
        ));
    }
    // A peer's index of the same folder, stored the way index updates arrive (1,000 entries each).
    let peer = Identity::generate().unwrap().device_id();
    let t = Instant::now();
    let (mut since, mut batches) = (0u64, 0usize);
    loop {
        let batch = db.entries_since("big", since, 1000).unwrap();
        let Some(last) = batch.last() else { break };
        since = last.sequence;
        db.store_remote_entries(&peer, "big", 1, since, &batch).unwrap();
        batches += 1;
    }
    record(&format!(
        "{tag}: storing a peer's index of the folder ({batches} updates): {}",
        secs(t.elapsed())
    ));
    // What a round of the puller of 0.1.1 read before it compared anything: every local and every
    // remote entry (kept for comparison with that release's profile).
    let t = Instant::now();
    let local = db.files("big").unwrap().len();
    let t_local = t.elapsed();
    let t = Instant::now();
    let remote = db.remote_entries("big").unwrap().len();
    let t_remote = t.elapsed();
    let t = Instant::now();
    let totals = db.folder_totals("big").unwrap();
    let t_totals = t.elapsed();
    record(&format!(
        "{tag}: one pull round reads {local} local entries in {} and {remote} remote entries in {}; the folder totals of one /api/state take {} ({} files)",
        secs(t_local),
        secs(t_remote),
        secs(t_totals),
        totals.0
    ));
    // What a round of the puller reads since 0.2.0 when nothing differs: only the paths where the
    // peer's version is not the local one (none here), found by one query.
    for label in ["first", "second"] {
        let t = Instant::now();
        let (local, remote) = db.need_candidates("big").unwrap();
        record(&format!(
            "{tag}: a pull round of this build with nothing to fetch ({label}): {} local and {} remote candidates in {}",
            local.len(),
            remote.len(),
            secs(t.elapsed())
        ));
    }
    drop(db);
    let _ = fs::remove_dir_all(&dir);
}
