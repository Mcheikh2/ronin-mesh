//! Wire messages. Encoded with postcard and carried inside Noise transport frames (see `noise`).

use serde::{Deserialize, Serialize};

use crate::{chunker::ChunkRef, ids::ShortId, vv::VersionVector};

/// Protocol version, also part of the Noise prologue: devices of different versions fail the
/// handshake instead of misreading each other.
pub const PROTOCOL_VERSION: u32 = 1;
/// Noise prologue.
pub const PROLOGUE: &[u8] = b"ronin-mesh/1";
/// Largest application message accepted (checked before any allocation).
pub const MAX_MESSAGE: usize = 4 * 1024 * 1024;
/// Most index entries sent in one `IndexUpdate`.
pub const MAX_ENTRIES_PER_UPDATE: usize = 1000;
/// Longest device or folder name accepted from a peer, in bytes.
pub const MAX_NAME: usize = 64;

/// One file version as devices exchange it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: String,
    /// The sender's local sequence number for this record.
    pub sequence: u64,
    pub version: VersionVector,
    pub deleted: bool,
    pub size: u64,
    /// BLAKE3 of the whole content; `None` for a deletion.
    pub hash: Option<[u8; 32]>,
    pub chunks: Vec<ChunkRef>,
    /// Modification time of this version (wall clock of the device that made it), Unix ms.
    pub modified_ms: i64,
    pub modified_by: ShortId,
}

/// A folder a device offers to a peer, with the newest sequence number of its index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderAnnounce {
    pub folder: String,
    pub index_id: u64,
    pub max_sequence: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Message {
    // Pairing (on a connection between devices that are not yet paired).
    PairHello {
        name: String,
        listen_port: Option<u16>,
    },
    PairStart {
        name: String,
        commitment: [u8; 32],
        spake: Vec<u8>,
    },
    PairResponse {
        nonce: [u8; 32],
        spake: Vec<u8>,
        confirm: [u8; 32],
    },
    PairReveal {
        nonce: [u8; 32],
        confirm: [u8; 32],
    },
    PairDecision {
        accept: bool,
    },
    PairFailed {
        reason: String,
    },
    // Synchronisation (between paired devices).
    Hello {
        name: String,
        listen_port: Option<u16>,
        folders: Vec<FolderAnnounce>,
    },
    IndexRequest {
        folder: String,
        since: u64,
    },
    IndexUpdate {
        folder: String,
        index_id: u64,
        max_sequence: u64,
        entries: Vec<FileEntry>,
    },
    ChunkRequest {
        id: u32,
        folder: String,
        hash: [u8; 32],
        len: u32,
    },
    ChunkData {
        id: u32,
        data: Vec<u8>,
    },
    ChunkMissing {
        id: u32,
    },
    Ping,
    Pong,
}

impl Message {
    pub fn kind(&self) -> &'static str {
        match self {
            Message::PairHello { .. } => "PairHello",
            Message::PairStart { .. } => "PairStart",
            Message::PairResponse { .. } => "PairResponse",
            Message::PairReveal { .. } => "PairReveal",
            Message::PairDecision { .. } => "PairDecision",
            Message::PairFailed { .. } => "PairFailed",
            Message::Hello { .. } => "Hello",
            Message::IndexRequest { .. } => "IndexRequest",
            Message::IndexUpdate { .. } => "IndexUpdate",
            Message::ChunkRequest { .. } => "ChunkRequest",
            Message::ChunkData { .. } => "ChunkData",
            Message::ChunkMissing { .. } => "ChunkMissing",
            Message::Ping => "Ping",
            Message::Pong => "Pong",
        }
    }
}

pub fn encode(msg: &Message) -> Vec<u8> {
    postcard::to_stdvec(msg).expect("messages always serialise")
}

pub fn decode(bytes: &[u8]) -> Result<Message, postcard::Error> {
    postcard::from_bytes(bytes)
}

/// A name received from a peer: trimmed, without control characters, at most `MAX_NAME` bytes.
pub fn clean_name(name: &str) -> String {
    let mut out: String = name
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string();
    while out.len() > MAX_NAME {
        out.pop();
    }
    if out.is_empty() { "unnamed device".into() } else { out }
}

/// Folder ids are shared names chosen by people: 1 to 64 of `a-z 0-9 - _ .`, starting with a letter or
/// digit.
pub fn valid_folder_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
        && id.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_round_trip() {
        let mut v = VersionVector::new();
        v.increment(5, 0);
        let msgs = vec![
            Message::Hello {
                name: "laptop".into(),
                listen_port: Some(47223),
                folders: vec![FolderAnnounce {
                    folder: "docs".into(),
                    index_id: 1,
                    max_sequence: 9,
                }],
            },
            Message::IndexUpdate {
                folder: "docs".into(),
                index_id: 1,
                max_sequence: 9,
                entries: vec![FileEntry {
                    path: "a.txt".into(),
                    sequence: 9,
                    version: v,
                    deleted: false,
                    size: 3,
                    hash: Some([1; 32]),
                    chunks: vec![ChunkRef { hash: [2; 32], len: 3 }],
                    modified_ms: 5,
                    modified_by: 5,
                }],
            },
            Message::ChunkData {
                id: 7,
                data: vec![0u8; 70_000],
            },
            Message::Ping,
        ];
        for m in msgs {
            assert_eq!(decode(&encode(&m)).unwrap(), m);
        }
    }

    #[test]
    fn garbage_does_not_decode() {
        assert!(decode(&[200, 1, 2, 3]).is_err());
        assert!(decode(&[]).is_err());
    }

    #[test]
    fn names_and_folder_ids() {
        assert_eq!(clean_name("  lap\u{1b}[31mtop \n"), "lap[31mtop");
        assert_eq!(clean_name(&"x".repeat(200)).len(), MAX_NAME);
        assert_eq!(clean_name("\n"), "unnamed device");
        assert!(valid_folder_id("photos-2026"));
        assert!(!valid_folder_id("Photos"));
        assert!(!valid_folder_id("-x"));
        assert!(!valid_folder_id("a/b"));
        assert!(!valid_folder_id(""));
    }
}
