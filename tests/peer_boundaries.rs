//! What another device can and cannot do to a running daemon. A fake device written with the
//! library pairs with a real daemon through the real pairing protocol, then misbehaves:
//!
//! * a device that is not paired gets nothing, whatever it sends;
//! * a paired device cannot write outside the shared folder (hostile paths are refused);
//! * a paired device cannot plant content that does not match the announced hashes;
//! * a paired device reads only the folders shared with it, and only chunks of those folders.
// Each test holds the shared port lock (a std mutex) for its whole body on purpose, awaits included:
// it only serialises the tests, nothing else takes it.
#![allow(clippy::await_holding_lock)]

mod common;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use common::*;
use ronin_mesh::{
    api::{Ack, InvitationView, PairingView},
    chunker::{self, ChunkRef},
    ids::{Identity, short_tag},
    noise::{self, Receiver, Sender},
    pairing,
    proto::{FileEntry, FolderAnnounce, Message},
    util::now_ms,
    vv::VersionVector,
};
use serde_json::json;
use tokio::{
    net::{
        TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::oneshot,
};

fn block<T>(f: impl FnOnce() -> T) -> T {
    tokio::task::block_in_place(f)
}

struct Fake {
    id: Identity,
    name: String,
}

type Rx = Receiver<OwnedReadHalf>;
type Tx = Sender<OwnedWriteHalf>;

impl Fake {
    fn new(name: &str) -> Fake {
        Fake {
            id: Identity::generate().unwrap(),
            name: name.into(),
        }
    }

    fn device_id(&self) -> String {
        self.id.device_id().to_string()
    }

    async fn open(&self, node: &Node) -> (Rx, Tx) {
        let stream = TcpStream::connect(node.sync_addr()).await.unwrap();
        let (mut rd, mut wr) = stream.into_split();
        let est = noise::initiate(&mut rd, &mut wr, &self.id).await.unwrap();
        (est.receiver(rd), est.sender(wr))
    }

    /// Pairs with `node` through the real protocol: the node opens an invitation, the fake joins with
    /// the code, the strings are compared, and both accept.
    async fn pair(&self, node: &Node) {
        let inv: InvitationView = block(|| node.client().post("/api/pair/invite", &json!({})).unwrap());
        let stream = TcpStream::connect(node.sync_addr()).await.unwrap();
        let (mut rd, mut wr) = stream.into_split();
        let est = noise::initiate(&mut rd, &mut wr, &self.id).await.unwrap();
        let (mut rx, mut tx) = (est.receiver(rd), est.sender(wr));
        let v = pairing::run_joiner(&mut rx, &mut tx, &est, self.id.public(), &self.name, None, &inv.code)
            .await
            .unwrap();
        let (decide, decision) = oneshot::channel();
        decide.send(true).unwrap();
        let exchange = tokio::spawn(async move {
            pairing::exchange_decisions(&mut rx, &mut tx, decision, Duration::from_secs(20))
                .await
                .unwrap()
        });
        block(|| {
            let c = node.client();
            let mut id = 0;
            wait_until("the node shows the string", Duration::from_secs(10), || {
                let p: PairingView = c.get("/api/pair").unwrap();
                match p
                    .sessions
                    .iter()
                    .find(|s| s.phase == "awaiting-decision" && s.local_decision.is_none())
                {
                    Some(s) => {
                        assert_eq!(s.sas.as_deref(), Some(v.sas.as_str()));
                        id = s.id;
                        true
                    }
                    None => false,
                }
            });
            let _: Ack = c
                .post(&format!("/api/pair/{id}/decision"), &json!({ "accept": true }))
                .unwrap();
        });
        assert!(exchange.await.unwrap(), "both accepted");
    }

    /// Connects as a paired device: sends Hello with `folders`, returns the node's announced folders.
    async fn connect(&self, node: &Node, folders: Vec<FolderAnnounce>) -> (Rx, Tx, Vec<FolderAnnounce>) {
        let (mut rx, mut tx) = self.open(node).await;
        tx.send(
            &Message::Hello {
                name: self.name.clone(),
                listen_port: None,
                folders,
            },
            None,
        )
        .await
        .unwrap();
        let theirs = match tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap()
        {
            Message::Hello { folders, .. } => folders,
            other => panic!("expected Hello, got {other:?}"),
        };
        (rx, tx, theirs)
    }

    fn entry(&self, path: &str, content: &[u8]) -> FileEntry {
        let m = chunker::chunk_bytes(content);
        let mut version = VersionVector::new();
        version.increment(self.id.short_id(), 1);
        FileEntry {
            path: path.into(),
            sequence: 1,
            version,
            deleted: false,
            size: m.size,
            hash: Some(m.hash),
            chunks: m.chunks,
            modified_ms: now_ms(),
            modified_by: self.id.short_id(),
        }
    }
}

/// Reads messages until `pred` matches one (returned) or the connection ends (None) or time runs out.
async fn until(rx: &mut Rx, secs: u64, mut pred: impl FnMut(&Message) -> bool) -> Option<Message> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Ok(m)) if pred(&m) => return Some(m),
            Ok(Ok(_)) => continue,
            Ok(Err(_)) => return None,
            Err(_) => panic!("nothing conclusive within {secs} s"),
        }
    }
}

fn announce(folder: &str) -> FolderAnnounce {
    FolderAnnounce {
        folder: folder.into(),
        index_id: 1,
        max_sequence: 1,
    }
}

fn start(name: &str) -> (std::path::PathBuf, Node) {
    let dir = scratch(name);
    let mut node = Node::init(&dir, 0, "target", &["--discovery", "off"]);
    node.start();
    (dir, node)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unpaired_device_gets_nothing() {
    let _p = ports_lock();
    let (_dir, mut node) = start("unpaired");
    node.write("secret.txt", b"not for strangers\n");
    block(|| node.add_folder("docs"));
    let stranger = Fake::new("stranger");

    // Speaking as if paired: the node closes the connection without a word.
    let (mut rx, mut tx) = stranger.open(&node).await;
    tx.send(
        &Message::Hello {
            name: "stranger".into(),
            listen_port: None,
            folders: vec![announce("docs")],
        },
        None,
    )
    .await
    .unwrap();
    let _ = tx
        .send(
            &Message::IndexRequest {
                folder: "docs".into(),
                since: 0,
            },
            None,
        )
        .await;
    assert!(
        until(&mut rx, 5, |_| true).await.is_none(),
        "a stranger must receive nothing"
    );

    // Asking to pair without an open invitation: refused.
    let (mut rx, mut tx) = stranger.open(&node).await;
    tx.send(
        &Message::PairHello {
            name: "stranger".into(),
            listen_port: None,
        },
        None,
    )
    .await
    .unwrap();
    match until(&mut rx, 5, |_| true).await {
        Some(Message::PairFailed { reason }) => assert!(reason.contains("invitation"), "{reason}"),
        other => panic!("expected PairFailed, got {other:?}"),
    }
    let st = block(|| node.state());
    assert!(st.peers.is_empty());
    node.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hostile_paths_from_a_paired_device_are_refused() {
    let _p = ports_lock();
    let (dir, mut node) = start("hostile-paths");
    node.write("existing.txt", b"original\n");
    block(|| node.add_folder("docs"));
    let mallory = Fake::new("mallory");
    mallory.pair(&node).await;

    let hostile = [
        "../escape.txt",
        "..\\escape.txt",
        "/escape.txt",
        "C:/escape.txt",
        "C:escape.txt",
        "a/../../escape.txt",
        "a/b/../../../escape.txt",
        "CON",
        "aux.txt",
        "nul.tar.gz",
        "a//b.txt",
        "./a.txt",
        "a/./b.txt",
        ".rmesh-tmp/planted.part",
        "a\u{0}b.txt",
        "name.",
        "name ",
        "x:stream",
        "what?.txt",
        "",
    ];
    for path in hostile {
        let (mut rx, mut tx, _) = mallory.connect(&node, vec![announce("docs")]).await;
        let req = until(&mut rx, 5, |m| matches!(m, Message::IndexRequest { .. })).await;
        assert!(req.is_some(), "the node asks for mallory's index");
        let entry = mallory.entry(path, b"pwned\n");
        tx.send(
            &Message::IndexUpdate {
                folder: "docs".into(),
                index_id: 1,
                max_sequence: 1,
                entries: vec![entry],
            },
            None,
        )
        .await
        .unwrap();
        // The node drops the connection.
        assert!(
            until(&mut rx, 5, |m| matches!(m, Message::ChunkRequest { .. }))
                .await
                .is_none(),
            "{path:?} was accepted"
        );
    }
    let refused = block(|| node.history())
        .into_iter()
        .filter(|e| e.kind == "index-refused")
        .count();
    assert_eq!(refused, hostile.len(), "every hostile path is recorded");
    assert!(!dir.join("escape.txt").exists());
    assert!(!dir.join("target-home").join("escape.txt").exists());
    assert_eq!(node.files(), vec!["existing.txt".to_string()]);
    // Entries whose chunk list does not add up are refused too.
    let (mut rx, mut tx, _) = mallory.connect(&node, vec![announce("docs")]).await;
    until(&mut rx, 5, |m| matches!(m, Message::IndexRequest { .. }))
        .await
        .unwrap();
    let mut lying = mallory.entry("liar.txt", b"twelve bytes");
    lying.size = 1 << 40;
    tx.send(
        &Message::IndexUpdate {
            folder: "docs".into(),
            index_id: 1,
            max_sequence: 1,
            entries: vec![lying],
        },
        None,
    )
    .await
    .unwrap();
    assert!(
        until(&mut rx, 5, |m| matches!(m, Message::ChunkRequest { .. }))
            .await
            .is_none()
    );
    node.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forged_chunks_are_refused_and_real_ones_accepted() {
    let _p = ports_lock();
    let (_dir, mut node) = start("forged-chunks");
    block(|| node.add_folder("docs"));
    let mallory = Fake::new("mallory");
    mallory.pair(&node).await;
    let content = pseudo_random(200 * 1024, 5);
    let entry = mallory.entry("gift.bin", &content);
    let pieces: HashMap<[u8; 32], Vec<u8>> = {
        let offs = chunker::offsets(&entry.chunks);
        entry
            .chunks
            .iter()
            .zip(offs)
            .map(|(c, o): (&ChunkRef, u64)| (c.hash, content[o as usize..o as usize + c.len as usize].to_vec()))
            .collect()
    };
    let (mut rx, mut tx, _) = mallory.connect(&node, vec![announce("docs")]).await;
    until(&mut rx, 5, |m| matches!(m, Message::IndexRequest { .. }))
        .await
        .unwrap();
    tx.send(
        &Message::IndexUpdate {
            folder: "docs".into(),
            index_id: 1,
            max_sequence: 1,
            entries: vec![entry.clone()],
        },
        None,
    )
    .await
    .unwrap();
    // First round: answer every chunk request with bytes of the right length but the wrong content.
    let mut forged = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Ok(Message::ChunkRequest { id, len, .. })) => {
                forged += 1;
                tx.send(
                    &Message::ChunkData {
                        id,
                        data: vec![0x41; len as usize],
                    },
                    None,
                )
                .await
                .unwrap();
            }
            Ok(Ok(Message::Ping)) => {
                tx.send(&Message::Pong, None).await.unwrap();
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) => panic!("connection ended: {e}"),
            Err(_) => break,
        }
    }
    assert!(forged > 0, "the node asked for chunks");
    assert!(
        node.read("gift.bin").is_none(),
        "forged content must never reach the folder"
    );
    // Then answer honestly: the node retries and accepts.
    let honest = tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(Message::ChunkRequest { id, hash, .. }) => {
                    let msg = match pieces.get(&hash) {
                        Some(d) => Message::ChunkData { id, data: d.clone() },
                        None => Message::ChunkMissing { id },
                    };
                    if tx.send(&msg, None).await.is_err() {
                        return;
                    }
                }
                Ok(Message::Ping) => {
                    let _ = tx.send(&Message::Pong, None).await;
                }
                Ok(_) => {}
                Err(_) => return,
            }
        }
    });
    block(|| {
        wait_until("the real content arrives", Duration::from_secs(60), || {
            node.read("gift.bin").as_deref() == Some(&content[..])
        })
    });
    honest.abort();
    node.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_device_reads_only_the_folders_shared_with_it() {
    let _p = ports_lock();
    let dir = scratch("shared-only");
    let mut node = Node::init(&dir, 0, "target", &["--discovery", "off"]);
    node.start();
    let mallory = Fake::new("mallory");
    let friend = Fake::new("friend");
    mallory.pair(&node).await;
    friend.pair(&node).await;
    // "public" is shared with every paired device, "private" only with the friend.
    let private_dir = dir.join("private-data");
    std::fs::create_dir_all(&private_dir).unwrap();
    let secret = pseudo_random(50_000, 9);
    std::fs::write(private_dir.join("diary.bin"), &secret).unwrap();
    node.write("hello.txt", b"public\n");
    block(|| {
        node.add_folder("public");
        let _: serde_json::Value = node
            .client()
            .post(
                "/api/folders",
                &json!({ "path": private_dir.to_str().unwrap(), "id": "private", "peers": [friend.device_id()] }),
            )
            .unwrap();
        wait_until("the private folder is indexed", Duration::from_secs(20), || {
            node.state().folders.iter().any(|f| f.id == "private" && f.files == 1)
        });
    });
    let secret_chunk = chunker::chunk_bytes(&secret).chunks[0];

    let (mut rx, mut tx, announced) = mallory
        .connect(&node, vec![announce("public"), announce("private")])
        .await;
    let names: Vec<_> = announced.iter().map(|f| f.folder.as_str()).collect();
    assert_eq!(names, vec!["public"], "mallory is not told about the private folder");
    tx.send(
        &Message::IndexRequest {
            folder: "private".into(),
            since: 0,
        },
        None,
    )
    .await
    .unwrap();
    for (id, folder) in [(1u32, "private"), (2, "public")] {
        tx.send(
            &Message::ChunkRequest {
                id,
                folder: folder.into(),
                hash: secret_chunk.hash,
                len: secret_chunk.len,
            },
            None,
        )
        .await
        .unwrap();
    }
    let mut answers = HashMap::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while let Ok(Ok(m)) = tokio::time::timeout_at(deadline, rx.recv()).await {
        match m {
            Message::IndexUpdate { folder, .. } => assert_ne!(folder, "private", "private index leaked"),
            Message::ChunkData { id, .. } => {
                answers.insert(id, "data");
            }
            Message::ChunkMissing { id } => {
                answers.insert(id, "missing");
            }
            _ => {}
        }
    }
    assert_eq!(
        answers.get(&1),
        Some(&"missing"),
        "private chunk through the private folder"
    );
    assert_eq!(
        answers.get(&2),
        Some(&"missing"),
        "private chunk through the public folder"
    );

    // The friend can read it.
    let (mut rx, mut tx, announced) = friend.connect(&node, vec![announce("private")]).await;
    assert!(announced.iter().any(|f| f.folder == "private"));
    tx.send(
        &Message::ChunkRequest {
            id: 7,
            folder: "private".into(),
            hash: secret_chunk.hash,
            len: secret_chunk.len,
        },
        None,
    )
    .await
    .unwrap();
    match until(&mut rx, 5, |m| {
        matches!(m, Message::ChunkData { id: 7, .. } | Message::ChunkMissing { id: 7 })
    })
    .await
    {
        Some(Message::ChunkData { data, .. }) => assert_eq!(chunker::hash_bytes(&data), secret_chunk.hash),
        other => panic!("the friend should get the chunk, got {other:?}"),
    }
    node.stop();
}

/// A directory link at `link` pointing to `target`: a junction on Windows (no administrator rights
/// needed), a symbolic link elsewhere.
fn dir_link(link: &std::path::Path, target: &std::path::Path) {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_inside_the_folder_does_not_lead_writes_outside() {
    let _p = ports_lock();
    let (dir, mut node) = start("link-escape");
    // The person keeps a link inside the shared folder that points elsewhere on the disk. The scanner
    // skips it; a paired device must not be able to write through it either.
    let outside = dir.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    node.write("existing.txt", b"original\n");
    dir_link(&node.path("link"), &outside);
    block(|| node.add_folder("docs"));
    let mallory = Fake::new("mallory");
    mallory.pair(&node).await;
    let content = b"planted through a link\n".to_vec();
    let entry = mallory.entry("link/planted.txt", &content);
    let (mut rx, mut tx, _) = mallory.connect(&node, vec![announce("docs")]).await;
    until(&mut rx, 5, |m| matches!(m, Message::IndexRequest { .. }))
        .await
        .unwrap();
    tx.send(
        &Message::IndexUpdate {
            folder: "docs".into(),
            index_id: 1,
            max_sequence: 1,
            entries: vec![entry.clone()],
        },
        None,
    )
    .await
    .unwrap();
    // Answer every chunk request honestly: the content is valid, only the place is hostile.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    let mut asked = 0;
    while let Ok(Ok(m)) = tokio::time::timeout_at(deadline, rx.recv()).await {
        match m {
            Message::ChunkRequest { id, hash, .. } => {
                asked += 1;
                let msg = if hash == entry.chunks[0].hash {
                    Message::ChunkData {
                        id,
                        data: content.clone(),
                    }
                } else {
                    Message::ChunkMissing { id }
                };
                tx.send(&msg, None).await.unwrap();
            }
            Message::Ping => {
                tx.send(&Message::Pong, None).await.unwrap();
            }
            _ => {}
        }
    }
    assert!(
        !outside.join("planted.txt").exists(),
        "a paired device wrote outside the shared folder through a link ({asked} chunk requests)"
    );
    let st = block(|| node.state());
    let error = st
        .folders
        .iter()
        .find(|f| f.id == "docs")
        .and_then(|f| f.error.clone())
        .unwrap_or_default();
    assert!(
        error.contains("link"),
        "the refusal is reported on the folder: {error:?}"
    );
    node.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_added_while_a_limited_link_is_busy_still_asks_for_the_index() {
    let _p = ports_lock();
    let (dir, mut node) = start("busy-add");
    node.write("big.bin", &pseudo_random(2 * 1024 * 1024, 3));
    block(|| node.add_folder("docs"));
    let mallory = Fake::new("mallory");
    mallory.pair(&node).await;
    let mallory_id = mallory.device_id();
    // A slow upload limit keeps the node's outgoing queue to mallory full while chunks wait.
    block(|| node.set_limit(64 * 1024, Some(&mallory_id)));
    // Mallory announces "docs" and "photos"; the node has only "docs" so far.
    let (mut rx, mut tx, _) = mallory.connect(&node, vec![announce("docs"), announce("photos")]).await;
    tx.send(
        &Message::IndexRequest {
            folder: "docs".into(),
            since: 0,
        },
        None,
    )
    .await
    .unwrap();
    let chunks = match until(
        &mut rx,
        10,
        |m| matches!(m, Message::IndexUpdate { entries, .. } if !entries.is_empty()),
    )
    .await
    {
        Some(Message::IndexUpdate { entries, .. }) => entries[0].chunks.clone(),
        other => panic!("expected the docs index, got {other:?}"),
    };
    for i in 0..256u32 {
        let c = chunks[i as usize % chunks.len()];
        tx.send(
            &Message::ChunkRequest {
                id: i + 1,
                folder: "docs".into(),
                hash: c.hash,
                len: c.len,
            },
            None,
        )
        .await
        .unwrap();
    }
    let reader = tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
        loop {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Ok(Message::IndexRequest { folder, .. })) if folder == "photos" => return true,
                Ok(Ok(_)) => continue,
                _ => return false,
            }
        }
    });
    tokio::time::sleep(Duration::from_millis(1500)).await;
    // The node adds "photos" while its queue to mallory is full, then the limit is lifted.
    let photos = dir.join("photos-data");
    std::fs::create_dir_all(&photos).unwrap();
    block(|| {
        let _: serde_json::Value = node
            .client()
            .post(
                "/api/folders",
                &json!({ "path": photos.to_str().unwrap(), "id": "photos" }),
            )
            .unwrap();
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    block(|| node.set_limit(0, Some(&mallory_id)));
    assert!(
        reader.await.unwrap(),
        "the node never asked mallory for the index of the folder it added"
    );
    drop(tx);
    node.stop();
}

/// True when the file system under `dir` treats names that differ only in letter case as one name
/// (Windows and macOS by default).
fn ignores_case(dir: &std::path::Path) -> bool {
    let probe = dir.join("CaseProbe.tmp");
    std::fs::write(&probe, b"x").unwrap();
    let same = dir.join("caseprobe.tmp").exists();
    std::fs::remove_file(probe).unwrap();
    same
}

/// Answers the node's chunk requests from `contents` and collects the index entries it announces.
fn serve(
    mut rx: Rx,
    mut tx: Tx,
    contents: &[Vec<u8>],
    seen: Arc<Mutex<Vec<FileEntry>>>,
) -> tokio::task::JoinHandle<()> {
    let mut pieces: HashMap<[u8; 32], Vec<u8>> = HashMap::new();
    for c in contents {
        let m = chunker::chunk_bytes(c);
        for (ch, o) in m.chunks.iter().zip(chunker::offsets(&m.chunks)) {
            pieces.insert(ch.hash, c[o as usize..o as usize + ch.len as usize].to_vec());
        }
    }
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(Message::ChunkRequest { id, hash, .. }) => {
                    let msg = match pieces.get(&hash) {
                        Some(d) => Message::ChunkData { id, data: d.clone() },
                        None => Message::ChunkMissing { id },
                    };
                    if tx.send(&msg, None).await.is_err() {
                        return;
                    }
                }
                Ok(Message::IndexUpdate { entries, .. }) => seen.lock().unwrap().extend(entries),
                Ok(Message::Ping) => {
                    let _ = tx.send(&Message::Pong, None).await;
                }
                Ok(_) => {}
                Err(_) => return,
            }
        }
    })
}

/// A device on a case-sensitive file system (Linux, say) offers `A.txt` and `a.txt`, two files there.
/// On Windows they are one name: the first arrives, the second used to never arrive while every pull
/// round rescanned the whole folder, up to 50 times every 5 seconds. Now each clash is a conflict of
/// kind `case` that waits for the person without rescanning, and the three choices work.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn names_that_differ_only_in_case_become_a_conflict_without_rescans() {
    let _p = ports_lock();
    let (_dir, mut node) = start("case-names");
    node.write("existing.txt", b"here before\n");
    block(|| node.add_folder("docs"));
    let peer = Fake::new("linux-box");
    peer.pair(&node).await;
    let pairs = [("A.txt", "a.txt"), ("B.txt", "b.txt"), ("C.txt", "c.txt")];
    let text = |name: &str| format!("{name} from the peer\n").into_bytes();
    let mut entries = Vec::new();
    let mut contents = Vec::new();
    for (upper, lower) in pairs {
        for name in [upper, lower] {
            entries.push(peer.entry(name, &text(name)));
            contents.push(text(name));
        }
    }
    let (mut rx, mut tx, _) = peer.connect(&node, vec![announce("docs")]).await;
    until(&mut rx, 5, |m| matches!(m, Message::IndexRequest { .. }))
        .await
        .unwrap();
    tx.send(
        &Message::IndexUpdate {
            folder: "docs".into(),
            index_id: 1,
            max_sequence: 1,
            entries,
        },
        None,
    )
    .await
    .unwrap();
    // The peer asks for the node's index too, to see what the node announces after each choice.
    tx.send(
        &Message::IndexRequest {
            folder: "docs".into(),
            since: 0,
        },
        None,
    )
    .await
    .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let server = serve(rx, tx, &contents, seen.clone());

    if !ignores_case(&node.data) {
        // Both names of each pair fit side by side here: everything arrives, nothing to decide.
        block(|| {
            wait_until("all six files arrive", Duration::from_secs(30), || {
                node.files().len() == 7
            });
            assert!(node.conflicts(false).is_empty());
        });
        server.abort();
        node.stop();
        return;
    }

    let docs = |n: &Node| n.state().folders.into_iter().find(|f| f.id == "docs").unwrap();
    block(|| {
        wait_until("the first name of each pair arrives", Duration::from_secs(30), || {
            node.files() == vec!["A.txt", "B.txt", "C.txt", "existing.txt"]
        })
    });
    // Let the puller go through its rounds, then count scans over 12 seconds (two 5-second wake-ups).
    tokio::time::sleep(Duration::from_secs(2)).await;
    let before = block(|| docs(&node).scans);
    tokio::time::sleep(Duration::from_secs(12)).await;
    let scans = block(|| docs(&node).scans) - before;
    record(&format!(
        "case clash: {scans} scans of the folder in 12 s while three names that differ only in case wait"
    ));
    assert!(scans <= 2, "the folder was rescanned {scans} times in 12 s");

    let conflicts = block(|| node.conflicts(false));
    assert_eq!(conflicts.len(), 3, "{conflicts:?}");
    for (upper, lower) in pairs {
        let c = conflicts.iter().find(|c| c.copy_path == lower).unwrap();
        assert_eq!(c.kind, "case");
        assert_eq!(c.path, upper);
        assert_eq!(c.copy_by, "linux-box");
        assert!(c.current_exists);
    }
    let f = block(|| docs(&node));
    assert_eq!(
        f.need_files, 0,
        "names waiting for a decision are not shown as being received"
    );
    assert_eq!(f.blocked_files, 3);
    assert!(
        f.blocked.iter().all(|b| b.reason.contains("letter case")),
        "{:?}",
        f.blocked
    );
    assert!(
        block(|| node.history())
            .iter()
            .any(|e| e.kind == "case-conflict" && e.path.as_deref() == Some("a.txt"))
    );

    // Keep both for a.txt, take the peer's spelling for b.txt, keep the current file for c.txt.
    let id = |p: &str| conflicts.iter().find(|c| c.copy_path == p).unwrap().id;
    block(|| {
        for (p, choice) in [
            ("a.txt", "keep-both"),
            ("b.txt", "keep-copy"),
            ("c.txt", "keep-current"),
        ] {
            let _: Ack = node
                .client()
                .post(
                    &format!("/api/conflicts/{}/resolve", id(p)),
                    &json!({ "choice": choice }),
                )
                .unwrap();
        }
    });
    let both = format!("a.case-conflict-{}.txt", short_tag(peer.id.short_id()));
    let mut expected = vec!["A.txt", both.as_str(), "b.txt", "C.txt", "existing.txt"];
    expected.sort();
    block(|| {
        wait_until("the three choices are carried out", Duration::from_secs(30), || {
            node.files() == expected && node.conflicts(false).is_empty()
        })
    });
    assert_eq!(node.read("A.txt"), Some(text("A.txt")));
    assert_eq!(node.read(&both), Some(text("a.txt")));
    assert_eq!(node.read("b.txt"), Some(text("b.txt")));
    assert_eq!(node.read("C.txt"), Some(text("C.txt")));
    let f = block(|| docs(&node));
    assert_eq!((f.need_files, f.blocked_files), (0, 0));

    // What the node tells the peer: a.txt, B.txt and c.txt are deleted, the kept copy is new.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let ok = {
            let seen = seen.lock().unwrap();
            let deleted = |p: &str| seen.iter().any(|e| e.path == p && e.deleted);
            deleted("a.txt")
                && deleted("B.txt")
                && deleted("c.txt")
                && seen.iter().any(|e| e.path == both && !e.deleted)
                && !seen
                    .iter()
                    .any(|e| e.deleted && ["A.txt", "b.txt", "C.txt"].contains(&e.path.as_str()))
        };
        if ok {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the node did not announce the outcome: {:?}",
            seen.lock()
                .unwrap()
                .iter()
                .map(|e| (e.path.clone(), e.deleted))
                .collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    server.abort();
    node.stop();
}

/// A device running an earlier version can announce names that this version refuses but that version
/// accepted: direction-changing characters (refused since 0.2.0) and C1 controls (since 0.1.1). Those
/// entries are skipped and noted once in the history; the rest of the update syncs over the same
/// connection. Before, such an entry closed the connection like a hostile path, so one such file
/// stopped all syncing with that device (it reconnected and was dropped again).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn names_an_earlier_version_accepted_are_skipped_and_the_rest_syncs() {
    let _p = ports_lock();
    let (_dir, mut node) = start("older-names");
    block(|| node.add_folder("docs"));
    let peer = Fake::new("older-peer");
    peer.pair(&node).await;
    let names = ["invoice\u{202E}fdp.exe", "csi\u{9b}31m.txt", "report.txt"];
    let contents: Vec<Vec<u8>> = names
        .iter()
        .map(|n| format!("{n:?} from a device of an earlier version\n").into_bytes())
        .collect();
    let entries: Vec<FileEntry> = names.iter().zip(&contents).map(|(n, c)| peer.entry(n, c)).collect();
    let (mut rx, mut tx, _) = peer.connect(&node, vec![announce("docs")]).await;
    until(&mut rx, 5, |m| matches!(m, Message::IndexRequest { .. }))
        .await
        .unwrap();
    tx.send(
        &Message::IndexUpdate {
            folder: "docs".into(),
            index_id: 1,
            max_sequence: 1,
            entries,
        },
        None,
    )
    .await
    .unwrap();
    // The fake device cannot be dialled back: report.txt arrives only over this connection.
    let server = serve(rx, tx, &contents, Arc::new(Mutex::new(Vec::new())));
    block(|| {
        wait_until(
            "report.txt arrives over the same connection",
            Duration::from_secs(20),
            || node.read("report.txt").as_deref() == Some(&contents[2][..]),
        );
        std::thread::sleep(Duration::from_secs(1));
        assert_eq!(
            node.files(),
            vec!["report.txt".to_string()],
            "only the accepted name is written"
        );
        assert!(node.in_sync("docs"), "skipped names are not shown as still to receive");
        assert!(
            node.state().peers.iter().any(|p| p.name == "older-peer" && p.connected),
            "the device is still connected"
        );
        let refused: Vec<_> = node
            .history()
            .into_iter()
            .filter(|e| e.kind == "index-refused")
            .collect();
        assert_eq!(refused.len(), 1, "one line for the update: {refused:?}");
        let detail = refused[0].detail.clone().unwrap_or_default();
        assert!(
            detail.contains("not synced") && detail.contains("2 such entries"),
            "{detail}"
        );
    });
    server.abort();
    node.stop();
}

/// Not a check: the scene of `docs/screenshots/08-name-clash.png`. A device on a case-sensitive file
/// system offers `Plan.md` and `plan.md` (two files there), `Budget.xlsx` next to the `budget.xlsx`
/// this device has, and `report.txt`. The page then shows two name clashes and the files waiting. With
/// `RONIN_SHOT_DIR` set, the test writes the device's home folder to `<dir>/home.txt` and keeps both
/// devices running until `<dir>/done` exists (at most 10 minutes). Run with
/// `cargo test --release --test peer_boundaries -- --ignored --nocapture screenshot_scene_name_clash`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn screenshot_scene_name_clash() {
    let _p = ports_lock();
    let dir = scratch("shot-name-clash");
    let mut node = Node::init(&dir, 0, "alpha", &["--discovery", "off"]);
    node.start();
    node.write("budget.xlsx", b"quarterly budget, kept on alpha\n");
    node.write("notes.txt", b"meeting notes\n");
    block(|| node.add_folder("docs"));
    let peer = Fake::new("linux-box");
    peer.pair(&node).await;
    let names = ["Plan.md", "plan.md", "Budget.xlsx", "report.txt"];
    let text = |name: &str| format!("{name} as written on linux-box\n").into_bytes();
    let entries = names.iter().map(|n| peer.entry(n, &text(n))).collect();
    let contents: Vec<Vec<u8>> = names.iter().map(|n| text(n)).collect();
    let (mut rx, mut tx, _) = peer.connect(&node, vec![announce("docs")]).await;
    until(&mut rx, 5, |m| matches!(m, Message::IndexRequest { .. }))
        .await
        .unwrap();
    tx.send(
        &Message::IndexUpdate {
            folder: "docs".into(),
            index_id: 1,
            max_sequence: 1,
            entries,
        },
        None,
    )
    .await
    .unwrap();
    let server = serve(rx, tx, &contents, Arc::new(Mutex::new(Vec::new())));
    block(|| {
        wait_until("report.txt arrives", Duration::from_secs(30), || {
            node.read("report.txt").is_some()
        });
        if ignores_case(&node.data) {
            wait_until("two name clashes", Duration::from_secs(30), || {
                node.conflicts(false).len() == 2
            });
        }
    });
    if let Ok(shots) = std::env::var("RONIN_SHOT_DIR") {
        let shots = std::path::PathBuf::from(shots);
        std::fs::create_dir_all(&shots).unwrap();
        std::fs::write(shots.join("home.txt"), node.home.to_string_lossy().as_bytes()).unwrap();
        let done = shots.join("done");
        block(|| wait_until("the screenshots are taken", Duration::from_secs(600), || done.exists()));
    }
    server.abort();
    node.stop();
}
