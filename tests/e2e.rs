//! End-to-end tests with real daemons on 127.0.0.1: two and three devices, create, modify, rename,
//! delete, conflicts, resumption after a kill, bandwidth limits, discovery, and recovery from a
//! missing folder. Each test starts its own processes and kills them when it ends.
//!
//! Measured numbers are printed as `MEASURE ...` lines and appended to `.scratch/e2e/measurements.txt`.

mod common;

use std::{fs, time::Duration, time::Instant};

use common::*;
use ronin_mesh::api::{Ack, JoinRequest, JoinResponse, PairingView};
use serde_json::json;

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;

fn mtime_ms(p: &std::path::Path) -> i64 {
    let m = fs::metadata(p).unwrap().modified().unwrap();
    m.duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64
}

fn two(name: &str) -> (Node, Node) {
    let dir = scratch(name);
    let mut a = Node::init(&dir, 0, "alpha", &[]);
    let mut b = Node::init(&dir, 1, "bravo", &[]);
    a.start();
    b.start();
    pair(&a, &b);
    (a, b)
}

#[test]
fn two_devices_create_modify_rename_delete() {
    let _p = ports_lock();
    let (mut a, mut b) = two("create-modify-rename-delete");
    let big = pseudo_random(4 * MIB as usize, 1);
    a.write("notes/todo.txt", b"buy milk\n");
    a.write("photos/raw.bin", &big);
    a.write("empty.txt", b"");
    a.add_folder("docs");
    b.add_folder("docs");

    // Create.
    wait_until("bravo receives the three files", Duration::from_secs(60), || {
        b.read("photos/raw.bin").as_deref() == Some(&big[..])
            && b.read("notes/todo.txt").as_deref() == Some(b"buy milk\n")
            && b.read("empty.txt").as_deref() == Some(b"")
    });
    let ev = b
        .event("remote-create", "photos/raw.bin")
        .expect("history of the create");
    assert_eq!(ev.bytes_fetched, Some(big.len() as u64));
    assert_eq!(
        mtime_ms(&a.path("photos/raw.bin")),
        mtime_ms(&b.path("photos/raw.bin")),
        "modification time kept"
    );

    // Modify: 100 bytes inserted in the middle of the 4 MiB file.
    let mut edited = big.clone();
    edited.splice(2_000_000..2_000_000, b"ronin".repeat(20));
    a.write("photos/raw.bin", &edited);
    wait_until("bravo receives the edit", Duration::from_secs(60), || {
        b.read("photos/raw.bin").as_deref() == Some(&edited[..])
    });
    let ev = b.event("remote-modify", "photos/raw.bin").expect("history of the edit");
    let sent = ev.bytes_fetched.unwrap();
    record(&format!(
        "edit: 100 bytes inserted into a {} byte file: {} bytes sent, {} bytes reused",
        edited.len(),
        sent,
        ev.bytes_reused.unwrap_or(0)
    ));
    assert!(
        sent <= 2 * 64 * KIB + 100,
        "an insertion should cost at most two chunks, sent {sent}"
    );
    assert_eq!(sent + ev.bytes_reused.unwrap_or(0), edited.len() as u64);

    // Rename: no content is sent.
    fs::rename(a.path("notes/todo.txt"), a.path("notes/done.txt")).unwrap();
    wait_until("bravo applies the rename", Duration::from_secs(30), || {
        b.read("notes/done.txt").as_deref() == Some(b"buy milk\n") && !b.path("notes/todo.txt").exists()
    });
    let ev = b.event("remote-create", "notes/done.txt").unwrap();
    assert_eq!(ev.bytes_fetched, Some(0), "a renamed file is rebuilt from local chunks");
    record("rename: 0 bytes sent for a renamed file");

    // Delete.
    fs::remove_file(a.path("photos/raw.bin")).unwrap();
    wait_until("bravo deletes the file", Duration::from_secs(30), || {
        !b.path("photos/raw.bin").exists()
    });
    assert!(b.event("remote-delete", "photos/raw.bin").is_some());

    // And the other way round.
    b.write("notes/done.txt", b"bought milk\n");
    wait_until("alpha receives bravo's edit", Duration::from_secs(30), || {
        a.read("notes/done.txt").as_deref() == Some(b"bought milk\n")
    });
    assert_eq!(a.files(), b.files());
    assert_eq!(a.files(), vec!["empty.txt".to_string(), "notes/done.txt".to_string()]);
    a.stop();
    b.stop();
}

/// Takes `path` to a conflict: bravo is stopped, both edit, bravo edits later, bravo restarts.
/// Returns (alpha's text, bravo's text) after checking both devices list the conflict.
fn make_conflict(a: &mut Node, b: &mut Node, path: &str, round: u32) -> (String, String) {
    a.write(path, format!("base {round}\n").as_bytes());
    wait_until("bravo has the base version", Duration::from_secs(30), || {
        b.read(path) == Some(format!("base {round}\n").into_bytes())
    });
    b.stop();
    let ta = format!("alpha's version {round}\n");
    let tb = format!("bravo's version {round}, written offline\n");
    let last = a.history().first().map(|e| e.id).unwrap_or(0);
    a.write(path, ta.as_bytes());
    wait_until("alpha indexes its edit", Duration::from_secs(30), || {
        a.history()
            .iter()
            .any(|e| e.id > last && e.kind == "local-modify" && e.path.as_deref() == Some(path))
    });
    std::thread::sleep(Duration::from_millis(1100));
    b.write(path, tb.as_bytes());
    b.start();
    wait_until("both devices hold both versions", Duration::from_secs(60), || {
        let ok = |n: &Node| {
            let files = n.files();
            n.read(path) == Some(tb.clone().into_bytes())
                && files
                    .iter()
                    .any(|f| f.contains(".sync-conflict-") && n.read(f) == Some(ta.clone().into_bytes()))
        };
        ok(a) && ok(b)
    });
    wait_until("both devices list the conflict", Duration::from_secs(30), || {
        a.conflicts(false).iter().any(|c| c.path == path) && b.conflicts(false).iter().any(|c| c.path == path)
    });
    (ta, tb)
}

#[test]
fn concurrent_edits_keep_both_versions_and_resolve_everywhere() {
    let _p = ports_lock();
    let (mut a, mut b) = two("conflicts");
    a.add_folder("docs");
    b.add_folder("docs");

    // Round 1: bravo's later edit keeps the name; alpha's is kept as a copy named after alpha.
    let (ta, _tb) = make_conflict(&mut a, &mut b, "plan.txt", 1);
    let alpha_tag = &a.device_id()[..7];
    let copy = a.files().into_iter().find(|f| f.contains(".sync-conflict-")).unwrap();
    assert!(
        copy.starts_with("plan.sync-conflict-") && copy.ends_with(&format!("-{alpha_tag}.txt")),
        "{copy}"
    );
    assert_eq!(a.files(), b.files(), "both devices chose the same copy name");
    let k = a.conflicts(false).into_iter().find(|c| c.path == "plan.txt").unwrap();
    assert_eq!(k.copy_by, "alpha");
    assert_eq!(k.kept_by, "bravo");

    // Resolve on alpha with "keep the copy": alpha's text returns under the name, on both devices.
    let _: Ack = a
        .client()
        .post(
            &format!("/api/conflicts/{}/resolve", k.id),
            &json!({ "choice": "keep-copy" }),
        )
        .unwrap();
    wait_until(
        "both devices have alpha's text and no copy",
        Duration::from_secs(30),
        || {
            let ok = |n: &Node| {
                n.read("plan.txt") == Some(ta.clone().into_bytes()) && n.files() == vec!["plan.txt".to_string()]
            };
            ok(&a) && ok(&b)
        },
    );
    wait_until("bravo's conflict closes by itself", Duration::from_secs(30), || {
        b.conflicts(false).is_empty()
    });
    assert!(a.conflicts(false).is_empty());

    // Round 2: keep both: the copy stays as an ordinary file.
    make_conflict(&mut a, &mut b, "plan.txt", 2);
    let k = b.conflicts(false).into_iter().next().unwrap();
    let _: Ack = b
        .client()
        .post(
            &format!("/api/conflicts/{}/resolve", k.id),
            &json!({ "choice": "keep-both" }),
        )
        .unwrap();
    assert!(b.conflicts(false).is_empty());
    assert_eq!(b.conflicts(true).iter().filter(|c| c.resolution.is_some()).count(), 2);
    assert_eq!(a.files(), b.files());
    assert_eq!(a.files().len(), 2);

    // Round 3: keep the current version: the copy is deleted everywhere.
    fs::remove_file(a.path(&k.copy_path)).unwrap();
    wait_until("copy gone on bravo", Duration::from_secs(30), || {
        !b.path(&k.copy_path).exists()
    });
    let (_, tb) = make_conflict(&mut a, &mut b, "plan.txt", 3);
    let k = a.conflicts(false).into_iter().next().unwrap();
    let _: Ack = a
        .client()
        .post(
            &format!("/api/conflicts/{}/resolve", k.id),
            &json!({ "choice": "keep-current" }),
        )
        .unwrap();
    wait_until(
        "only the current version remains on both",
        Duration::from_secs(30),
        || {
            let ok = |n: &Node| {
                n.read("plan.txt") == Some(tb.clone().into_bytes()) && n.files() == vec!["plan.txt".to_string()]
            };
            ok(&a) && ok(&b)
        },
    );
    a.stop();
    b.stop();
}

#[test]
fn an_edit_beats_a_concurrent_deletion() {
    let _p = ports_lock();
    let (mut a, mut b) = two("edit-beats-delete");
    a.add_folder("docs");
    b.add_folder("docs");
    a.write("keep.txt", b"first\n");
    wait_until("bravo has the file", Duration::from_secs(30), || {
        b.read("keep.txt").is_some()
    });
    b.stop();
    fs::remove_file(a.path("keep.txt")).unwrap();
    wait_until("alpha indexes the deletion", Duration::from_secs(30), || {
        a.event("local-delete", "keep.txt").is_some()
    });
    b.write("keep.txt", b"edited while alpha deleted it\n");
    b.start();
    wait_until("the edit comes back to alpha", Duration::from_secs(60), || {
        a.read("keep.txt").as_deref() == Some(b"edited while alpha deleted it\n")
    });
    assert_eq!(
        a.files(),
        vec!["keep.txt".to_string()],
        "no conflict copy for a deletion"
    );
    assert_eq!(b.files(), vec!["keep.txt".to_string()]);
    a.stop();
    b.stop();
}

#[test]
fn a_transfer_resumes_after_the_receiver_is_killed() {
    let _p = ports_lock();
    let (mut a, mut b) = two("resume");
    let size = 48 * MIB as usize;
    let data = pseudo_random(size, 7);
    a.write("video.bin", &data);
    // Slow alpha's upload so the kill lands mid-transfer.
    a.set_limit(8 * MIB, None);
    a.add_folder("media");
    b.add_folder("media");
    let mut fetched_before = 0;
    wait_until("bravo is a third of the way through", Duration::from_secs(60), || {
        let s = b.state();
        if let Some(t) = s.transfers.iter().find(|t| t.path == "video.bin") {
            fetched_before = t.fetched;
            t.done * 3 >= t.size
        } else {
            false
        }
    });
    b.kill();
    let killed_at = Instant::now();
    // Alpha's count of bytes sent to bravo (wire bytes, including protocol overhead): an upper bound
    // on what bravo received before it died.
    std::thread::sleep(Duration::from_millis(1200));
    let sent_upper = a
        .state()
        .peers
        .iter()
        .find(|p| p.name == "bravo")
        .map(|p| p.bytes_out)
        .unwrap();
    a.set_limit(0, None);
    b.start();
    wait_until("bravo finishes the file", Duration::from_secs(120), || {
        b.read("video.bin").as_deref() == Some(&data[..])
    });
    let ev = b.event("remote-create", "video.bin").expect("history of the transfer");
    let fetched_after = ev.bytes_fetched.unwrap();
    let resumed = ev.bytes_resumed.unwrap_or(0);
    let reused = ev.bytes_reused.unwrap_or(0);
    assert_eq!(fetched_after + resumed + reused, size as u64);
    assert!(resumed > 0, "the partial file was used");
    assert!(
        resumed + 4 * MIB >= fetched_before,
        "at most a few MiB were lost: resumed {resumed}, had {fetched_before}"
    );
    let resent_low = (fetched_before + fetched_after).saturating_sub(size as u64);
    let resent_high = (sent_upper + fetched_after).saturating_sub(size as u64);
    assert!(
        resent_low <= resent_high,
        "alpha's byte count ({sent_upper}) is below what bravo had received"
    );
    record(&format!(
        "resume: {size} byte file, receiver killed after {fetched_before} bytes (sampled); after restart {resumed} bytes \
         resumed from the partial file and {fetched_after} bytes fetched; bytes sent twice between {resent_low} and \
         {resent_high} (upper bound includes protocol overhead); restart to finish {:.1} s",
        killed_at.elapsed().as_secs_f64()
    ));
    assert!(
        b.history()
            .iter()
            .any(|e| e.kind == "transfer-resumed" && e.path.as_deref() == Some("video.bin"))
    );
    a.stop();
    b.stop();
}

/// The other half of resumption: the sending device dies mid-transfer while the receiver keeps
/// running, then comes back. Also checks that a default upload limit set through the API survives the
/// sender's restart (it used to live only in memory).
#[test]
fn a_transfer_resumes_after_the_sender_is_killed() {
    let _p = ports_lock();
    let (mut a, mut b) = two("resume-sender");
    let size = 48 * MIB as usize;
    let data = pseudo_random(size, 13);
    a.write("video.bin", &data);
    a.set_limit(8 * MIB, None);
    a.add_folder("media");
    b.add_folder("media");
    let mut fetched_before = 0;
    wait_until("bravo is a third of the way through", Duration::from_secs(60), || {
        let s = b.state();
        if let Some(t) = s.transfers.iter().find(|t| t.path == "video.bin") {
            fetched_before = t.fetched;
            t.done * 3 >= t.size
        } else {
            false
        }
    });
    a.kill();
    let killed_at = Instant::now();
    std::thread::sleep(Duration::from_millis(1500));
    assert!(b.read("video.bin").is_none(), "nothing half-written reaches the folder");
    // Away long enough for bravo to try twice and fail (its retry delay grows 2 s, then 4 s).
    std::thread::sleep(Duration::from_millis(5000));
    a.start();
    assert_eq!(
        a.state().default_limit_bps,
        8 * MIB,
        "the default limit set through the API survives a restart"
    );
    a.set_limit(0, None);
    wait_until("bravo sees alpha again", Duration::from_secs(30), || b.connected_to(&a));
    let reconnected_at = Instant::now();
    // Bravo takes the transfer up again as soon as alpha is back; before, it first waited out the
    // retry delay of its failed attempts (2 s, then 4 s).
    wait_until("bravo resumes the transfer", Duration::from_secs(60), || {
        b.read("video.bin").is_some() || b.state().transfers.iter().any(|t| t.path == "video.bin")
    });
    let resumed_after = reconnected_at.elapsed();
    // The file is moved into place just before its index record and history line are written.
    wait_until("bravo finishes the file", Duration::from_secs(120), || {
        b.read("video.bin").as_deref() == Some(&data[..]) && b.event("remote-create", "video.bin").is_some()
    });
    let catch_up = reconnected_at.elapsed();
    let ev = b.event("remote-create", "video.bin").expect("history of the transfer");
    let fetched_after = ev.bytes_fetched.unwrap();
    let resumed = ev.bytes_resumed.unwrap_or(0);
    let reused = ev.bytes_reused.unwrap_or(0);
    assert_eq!(fetched_after + resumed + reused, size as u64);
    assert!(resumed > 0, "the partial file was used");
    assert!(
        resumed + 4 * MIB >= fetched_before,
        "at most a few MiB were lost: resumed {resumed}, had {fetched_before}"
    );
    record(&format!(
        "resume (sender killed): {size} byte file, sender killed after bravo had {fetched_before} bytes (sampled); \
         after the sender restarted {resumed} bytes were kept from the partial file and {fetched_after} bytes \
         fetched; kill to finish {:.1} s (restart 6.5 s after the kill); from reconnection, transfer resumed \
         after {:.2} s and file finished after {:.2} s",
        killed_at.elapsed().as_secs_f64(),
        resumed_after.as_secs_f64(),
        catch_up.as_secs_f64()
    ));
    assert!(
        resumed_after < Duration::from_secs(2),
        "bravo took the transfer up again only {resumed_after:?} after alpha was back: it waited out its \
         retry delay"
    );
    a.stop();
    b.stop();
}

#[test]
fn the_upload_limit_holds() {
    let _p = ports_lock();
    let (mut a, mut b) = two("bandwidth");
    let size = 12 * MIB as usize;
    let data = pseudo_random(size, 11);
    a.write("archive.bin", &data);
    let limit = 2 * MIB;
    let b_id = b.device_id();
    a.set_limit(limit, Some(&b_id));
    a.add_folder("backup");
    b.add_folder("backup");
    let mut started = None;
    wait_until("bravo receives the file", Duration::from_secs(90), || {
        if started.is_none()
            && let Some(t) = b.state().transfers.iter().find(|t| t.path == "archive.bin")
        {
            started = Some(t.started_ms);
        }
        b.read("archive.bin").as_deref() == Some(&data[..])
    });
    let ev = b.event("remote-create", "archive.bin").unwrap();
    let started = started.expect("the transfer was seen in progress");
    let secs = (ev.at_ms - started) as f64 / 1000.0;
    let achieved = size as f64 / secs;
    // Alpha's own upload samples (every 0.5 s) while it was sending.
    let peer = a.state().peers.into_iter().find(|p| p.id == b_id).unwrap();
    let busy: Vec<f64> = peer
        .samples
        .iter()
        .map(|s| s.1)
        .filter(|r| *r > 64.0 * 1024.0)
        .collect();
    let mean_sample = busy.iter().sum::<f64>() / busy.len().max(1) as f64;
    let peak_sample = busy.iter().cloned().fold(0.0, f64::max);
    record(&format!(
        "bandwidth: limit {limit} B/s, {size} bytes in {secs:.2} s = {achieved:.0} B/s ({:.1}% of the limit); \
         sender samples mean {mean_sample:.0} B/s, peak {peak_sample:.0} B/s over {} samples",
        achieved * 100.0 / limit as f64,
        busy.len()
    ));
    assert!(
        achieved <= limit as f64 * 1.10,
        "faster than the limit: {achieved:.0} B/s"
    );
    // The limiter's promise is the upper bound. The lower bound only catches a limiter that throttles
    // far too hard (a unit error halves the rate or worse); it is loose because a busy machine can starve
    // the transfer on its own: one run in a fresh clone, right after a full build, reached 66.7 %.
    assert!(achieved >= limit as f64 * 0.5, "far below the limit: {achieved:.0} B/s");
    a.stop();
    b.stop();
}

#[test]
fn three_devices_keep_syncing_when_one_is_gone() {
    let _p = ports_lock();
    let dir = scratch("three-devices");
    let mut a = Node::init(&dir, 0, "alpha", &[]);
    let mut b = Node::init(&dir, 1, "bravo", &[]);
    let mut c = Node::init(&dir, 2, "charlie", &[]);
    a.start();
    b.start();
    c.start();
    pair(&a, &b);
    pair(&a, &c);
    pair(&b, &c);
    for n in [&a, &b, &c] {
        n.add_folder("team");
    }
    c.write("from-charlie.md", b"# hello from charlie\n");
    wait_until("alpha and bravo get charlie's file", Duration::from_secs(30), || {
        a.read("from-charlie.md").is_some() && b.read("from-charlie.md").is_some()
    });
    // Alpha goes away; bravo and charlie still sync directly.
    a.kill();
    b.write("from-bravo.md", b"# bravo, while alpha is off\n");
    wait_until(
        "charlie gets bravo's file without alpha",
        Duration::from_secs(30),
        || c.read("from-bravo.md").is_some(),
    );
    // Alpha returns and catches up.
    a.start();
    wait_until("alpha catches up", Duration::from_secs(60), || {
        a.read("from-bravo.md").is_some()
    });
    // A deletion on charlie reaches everyone.
    fs::remove_file(c.path("from-charlie.md")).unwrap();
    wait_until("the deletion reaches alpha and bravo", Duration::from_secs(30), || {
        !a.path("from-charlie.md").exists() && !b.path("from-charlie.md").exists()
    });
    assert_eq!(a.files(), vec!["from-bravo.md".to_string()]);
    assert_eq!(a.files(), b.files());
    assert_eq!(b.files(), c.files());
    for n in [&a, &b, &c] {
        assert_eq!(n.state().peers.len(), 2);
    }
    a.stop();
    b.stop();
    c.stop();
}

#[test]
fn loopback_discovery_finds_devices_and_pairs_by_device_id() {
    let _p = ports_lock();
    let dir = scratch("discovery");
    let mut a = Node::init(&dir, 0, "alpha", &[]);
    let mut b = Node::init(&dir, 1, "bravo", &[]);
    let mut c = Node::init(&dir, 2, "charlie", &["--discovery", "off"]);
    a.start();
    b.start();
    c.start();
    let (a_id, b_id) = (a.device_id(), b.device_id());
    wait_until("alpha and bravo see each other", Duration::from_secs(15), || {
        a.state().nearby.iter().any(|n| n.id == b_id) && b.state().nearby.iter().any(|n| n.id == a_id)
    });
    let seen = b.state().nearby.into_iter().find(|n| n.id == a_id).unwrap();
    assert_eq!(seen.address, a.sync_addr());
    assert!(!seen.pairing_open);
    // Charlie has discovery off: nobody sees it, it sees nobody.
    std::thread::sleep(Duration::from_millis(2500));
    assert!(c.state().nearby.is_empty());
    assert!(!a.state().nearby.iter().any(|n| n.name == "charlie"));
    // An open invitation shows in the beacons.
    let inv: ronin_mesh::api::InvitationView = a.client().post("/api/pair/invite", &json!({})).unwrap();
    wait_until("bravo sees that alpha is inviting", Duration::from_secs(10), || {
        b.state().nearby.iter().any(|n| n.id == a_id && n.pairing_open)
    });
    // Join by device id: the address comes from discovery.
    let j: JoinResponse = b
        .client()
        .post(
            "/api/pair/join",
            &JoinRequest {
                code: inv.code.clone(),
                address: None,
                device_id: Some(a_id.clone()),
            },
        )
        .unwrap();
    let mut a_session = 0;
    wait_until("both show the string", Duration::from_secs(15), || {
        let va: PairingView = a.client().get("/api/pair").unwrap();
        let vb: PairingView = b.client().get("/api/pair").unwrap();
        match (
            va.sessions.iter().find(|s| s.phase == "awaiting-decision"),
            vb.sessions
                .iter()
                .find(|s| s.id == j.session && s.phase == "awaiting-decision"),
        ) {
            (Some(x), Some(y)) => {
                assert_eq!(x.sas, y.sas);
                a_session = x.id;
                true
            }
            _ => false,
        }
    });
    let _: Ack = a
        .client()
        .post(&format!("/api/pair/{a_session}/decision"), &json!({ "accept": true }))
        .unwrap();
    let _: Ack = b
        .client()
        .post(&format!("/api/pair/{}/decision", j.session), &json!({ "accept": true }))
        .unwrap();
    wait_until("connected", Duration::from_secs(20), || {
        a.connected_to(&b) && b.connected_to(&a)
    });
    // Charlie cannot join by device id: it has no discovery.
    let err = c
        .client()
        .post::<_, JoinResponse>(
            "/api/pair/join",
            &JoinRequest {
                code: "12345678".into(),
                address: None,
                device_id: Some(a_id),
            },
        )
        .unwrap_err();
    assert!(err.to_string().contains("not visible"), "{err}");
    a.stop();
    b.stop();
    c.stop();
}

#[test]
fn a_missing_folder_is_reported_and_never_turns_into_deletions() {
    let _p = ports_lock();
    let (mut a, mut b) = two("missing-folder");
    a.write("one.txt", b"1\n");
    a.write("sub/two.txt", b"2\n");
    a.add_folder("docs");
    b.add_folder("docs");
    wait_until("bravo has both files", Duration::from_secs(30), || b.files().len() == 2);
    // The folder disappears on alpha (an unplugged drive, say).
    let moved = a.data.with_extension("moved");
    fs::rename(&a.data, &moved).unwrap();
    let _: serde_json::Value = a.client().post("/api/rescan", &json!({})).unwrap_or(json!(null));
    wait_until("alpha reports the problem", Duration::from_secs(30), || {
        a.state().folders.iter().any(|f| f.id == "docs" && f.error.is_some())
    });
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(b.files().len(), 2, "bravo keeps its files: nothing was deleted");
    assert!(a.history().iter().all(|e| e.kind != "local-delete"));
    // The folder comes back: the error clears and syncing goes on.
    fs::rename(&moved, &a.data).unwrap();
    a.write("three.txt", b"3\n");
    let _: serde_json::Value = a.client().post("/api/rescan", &json!({})).unwrap();
    wait_until("bravo gets the new file", Duration::from_secs(30), || {
        b.read("three.txt").is_some()
    });
    wait_until("the error clears", Duration::from_secs(30), || {
        a.state().folders.iter().any(|f| f.id == "docs" && f.error.is_none())
    });
    a.stop();
    b.stop();
}

/// Throughput, memory and start-up time. Slow in a debug build; run with
/// `cargo test --release --test e2e -- --include-ignored`.
#[test]
#[ignore]
fn measure_throughput_memory_and_startup() {
    let _p = ports_lock();
    let (mut a, mut b) = two("measure");
    record(&format!(
        "startup: alpha ready in {:?} ms, bravo ready in {:?} ms",
        a.ready_ms, b.ready_ms
    ));
    let idle_a = peak_memory(a.pid());
    // Many small files: indexing and sync of 1000 files of 4 KiB.
    for i in 0..1000 {
        a.write(
            &format!("small/{:03}/{i:04}.txt", i / 100),
            &pseudo_random(4096, 1000 + i as u64),
        );
    }
    let size = 256 * MIB as usize;
    let data = pseudo_random(size, 99);
    a.write("large.bin", &data);
    drop(data);
    let t0 = Instant::now();
    a.add_folder("bench");
    wait_until("alpha indexes 1001 files", Duration::from_secs(300), || {
        a.history().iter().any(|e| e.kind == "folder-indexed")
    });
    let index_secs = t0.elapsed().as_secs_f64();
    record(&format!(
        "index: 1000 files of 4 KiB + one 256 MiB file hashed and chunked in {index_secs:.2} s"
    ));
    let t1 = Instant::now();
    b.add_folder("bench");
    let mut seen_large = None;
    wait_until("bravo has everything", Duration::from_secs(600), || {
        if seen_large.is_none()
            && let Some(t) = b.state().transfers.iter().find(|t| t.path == "large.bin")
        {
            seen_large = Some(t.started_ms);
        }
        b.in_sync("bench") && b.files().len() == 1001
    });
    let total_secs = t1.elapsed().as_secs_f64();
    let ev = b.event("remote-create", "large.bin").unwrap();
    let large_secs = seen_large.map(|s| (ev.at_ms - s) as f64 / 1000.0);
    let total_bytes = size as u64 + 1000 * 4096;
    record(&format!(
        "throughput: {} bytes in 1001 files synced in {total_secs:.2} s = {:.1} MiB/s overall; large file alone {}",
        total_bytes,
        total_bytes as f64 / total_secs / MIB as f64,
        large_secs
            .map(|s| format!("{:.2} s = {:.1} MiB/s", s, size as f64 / s / MIB as f64))
            .unwrap_or_else(|| "not seen".into())
    ));
    assert_eq!(fs::metadata(b.path("large.bin")).unwrap().len(), size as u64);
    record(&format!(
        "memory: peak working set alpha (sender) {} bytes, bravo (receiver) {} bytes; alpha after start {} bytes",
        peak_memory(a.pid())
            .map(|v| v.to_string())
            .unwrap_or_else(|| "not measured".into()),
        peak_memory(b.pid())
            .map(|v| v.to_string())
            .unwrap_or_else(|| "not measured".into()),
        idle_a.map(|v| v.to_string()).unwrap_or_else(|| "not measured".into()),
    ));
    a.stop();
    b.stop();
}

/// A rename that only changes letter case (`Plan.md` to `plan.md`). On Windows both names are one
/// file: the receiver used to delete `Plan.md` first and fetch the whole content again for `plan.md`.
/// Now it renames the file in place and nothing is sent.
#[test]
fn a_rename_that_only_changes_case_sends_no_content() {
    let _p = ports_lock();
    let (mut a, mut b) = two("case-rename");
    let content = pseudo_random(300 * KIB as usize, 21);
    a.write("Plan.md", &content);
    a.add_folder("docs");
    b.add_folder("docs");
    wait_until("bravo has Plan.md", Duration::from_secs(30), || {
        b.files() == vec!["Plan.md".to_string()] && b.read("Plan.md").as_deref() == Some(&content[..])
    });
    fs::rename(a.path("Plan.md"), a.path("plan.md")).unwrap();
    wait_until("bravo has plan.md, spelt that way", Duration::from_secs(30), || {
        b.files() == vec!["plan.md".to_string()]
    });
    assert_eq!(b.read("plan.md").as_deref(), Some(&content[..]));
    let ev = b.event("remote-create", "plan.md").expect("history of the rename");
    record(&format!(
        "rename that only changes case: {} of {} bytes sent ({:?})",
        ev.bytes_fetched.unwrap_or(0),
        content.len(),
        ev.detail
    ));
    assert_eq!(ev.bytes_fetched, Some(0), "the content was sent again");
    assert!(a.conflicts(false).is_empty() && b.conflicts(false).is_empty());
    assert_eq!(a.files(), vec!["plan.md".to_string()]);
    a.stop();
    b.stop();
}

/// A device that receives files looks at each file that arrives, not at its whole folder after every
/// batch. Before 0.2.0 it rescanned everything each time, so a first sync slowed down as the folder
/// grew (`docs/MEASUREMENTS.md`, large folders).
#[test]
fn receiving_files_does_not_rescan_the_whole_folder() {
    let _p = ports_lock();
    let (mut a, mut b) = two("receive-scans");
    const N: usize = 2000;
    for i in 0..N {
        let body = format!("file {i}\n").repeat(1 + i % 7);
        a.write(&format!("d{:02}/f{i:05}.txt", i % 40), body.as_bytes());
    }
    a.add_folder("docs");
    let folder = |n: &Node| n.state().folders.into_iter().find(|f| f.id == "docs");
    wait_until("alpha indexed its files", Duration::from_secs(120), || {
        folder(&a).is_some_and(|f| f.files == N as u64)
    });
    b.add_folder("docs");
    let started = Instant::now();
    wait_until("bravo has every file", Duration::from_secs(600), || {
        folder(&b).is_some_and(|f| f.files == N as u64 && f.need_files == 0)
    });
    let took = started.elapsed().as_secs_f64();
    let f = folder(&b).unwrap();
    record(&format!(
        "receiving {N} small files took {took:.1} s; meanwhile bravo scanned its whole folder {} times and \
         single paths {} times",
        f.scans, f.path_scans
    ));
    assert_eq!(b.files().len(), N);
    assert!(
        f.scans <= 5,
        "bravo scanned its whole folder {} times while receiving {N} files",
        f.scans
    );
    a.stop();
    b.stop();
}
