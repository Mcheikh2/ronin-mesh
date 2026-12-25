//! Content-defined chunking (FastCDC 2020) and BLAKE3 hashing.
//!
//! A file is cut where its content says so, not at fixed offsets, so inserting bytes near the start of
//! a file only changes the chunks around the insertion. Every chunk and the whole file are hashed with
//! BLAKE3 in the same pass.

use std::{
    fs::File,
    io::{self, Read},
    path::Path,
};

use fastcdc::v2020::{FastCDC, StreamCDC};
use serde::{Deserialize, Serialize};

/// Smallest chunk (except the last one of a file).
pub const MIN_CHUNK: usize = 4 * 1024;
/// Target average chunk size.
pub const AVG_CHUNK: usize = 16 * 1024;
/// Largest chunk.
pub const MAX_CHUNK: usize = 64 * 1024;

/// One chunk of a file: its BLAKE3 hash and its length.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ChunkRef {
    pub hash: [u8; 32],
    pub len: u32,
}

/// The content description of a file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileManifest {
    pub size: u64,
    pub hash: [u8; 32],
    pub chunks: Vec<ChunkRef>,
}

pub fn hash_bytes(data: &[u8]) -> [u8; 32] {
    *blake3::hash(data).as_bytes()
}

/// Chunks and hashes everything a reader yields.
pub fn chunk_reader<R: Read>(reader: R) -> io::Result<FileManifest> {
    let mut whole = blake3::Hasher::new();
    let mut chunks = Vec::new();
    let mut size = 0u64;
    for item in StreamCDC::new(reader, MIN_CHUNK, AVG_CHUNK, MAX_CHUNK) {
        let chunk = item.map_err(|e| match e {
            fastcdc::v2020::Error::IoError(io) => io,
            other => io::Error::other(other.to_string()),
        })?;
        whole.update(&chunk.data);
        size += chunk.data.len() as u64;
        chunks.push(ChunkRef {
            hash: hash_bytes(&chunk.data),
            len: chunk.data.len() as u32,
        });
    }
    Ok(FileManifest {
        size,
        hash: *whole.finalize().as_bytes(),
        chunks,
    })
}

/// Chunks and hashes a file on disk.
pub fn chunk_file(path: &Path) -> io::Result<FileManifest> {
    chunk_reader(io::BufReader::with_capacity(256 * 1024, File::open(path)?))
}

/// Chunks and hashes bytes in memory (same cut points as the streaming version).
pub fn chunk_bytes(data: &[u8]) -> FileManifest {
    let chunks = FastCDC::new(data, MIN_CHUNK, AVG_CHUNK, MAX_CHUNK)
        .map(|c| {
            let slice = &data[c.offset..c.offset + c.length];
            ChunkRef {
                hash: hash_bytes(slice),
                len: c.length as u32,
            }
        })
        .collect();
    FileManifest {
        size: data.len() as u64,
        hash: hash_bytes(data),
        chunks,
    }
}

/// The byte offset of every chunk.
pub fn offsets(chunks: &[ChunkRef]) -> Vec<u64> {
    let mut out = Vec::with_capacity(chunks.len());
    let mut at = 0u64;
    for c in chunks {
        out.push(at);
        at += c.len as u64;
    }
    out
}

/// Checks that a chunk list is plausible for a file of `size` bytes: lengths add up, no chunk is
/// longer than `MAX_CHUNK`, no chunk is empty. Used on every list a peer sends.
pub fn chunks_consistent(size: u64, chunks: &[ChunkRef]) -> bool {
    let mut total = 0u64;
    for c in chunks {
        if c.len == 0 || c.len as usize > MAX_CHUNK {
            return false;
        }
        total += c.len as u64;
    }
    total == size
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic pseudo-random bytes (xorshift), so the tests need no fixture files.
    pub(crate) fn noise(len: usize, seed: u64) -> Vec<u8> {
        let mut x = seed | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn streaming_and_in_memory_agree() {
        let data = noise(1_000_000, 42);
        let a = chunk_bytes(&data);
        let b = chunk_reader(&data[..]).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.hash, hash_bytes(&data));
        assert!(chunks_consistent(a.size, &a.chunks));
        for c in &a.chunks[..a.chunks.len() - 1] {
            assert!(c.len as usize >= MIN_CHUNK && c.len as usize <= MAX_CHUNK);
        }
    }

    #[test]
    fn empty_and_tiny_files() {
        let empty = chunk_bytes(&[]);
        assert_eq!(empty.size, 0);
        assert!(empty.chunks.is_empty());
        assert_eq!(empty.hash, hash_bytes(&[]));
        assert_eq!(chunk_reader(&[][..]).unwrap(), empty);
        let tiny = chunk_bytes(b"hello");
        assert_eq!(tiny.chunks.len(), 1);
        assert_eq!(tiny.chunks[0].len, 5);
    }

    #[test]
    fn an_insertion_changes_only_nearby_chunks() {
        let data = noise(2_000_000, 7);
        let before = chunk_bytes(&data);
        let mut edited = data.clone();
        edited.splice(1_000_000..1_000_000, b"inserted text".iter().copied());
        let after = chunk_bytes(&edited);
        let old: std::collections::HashSet<_> = before.chunks.iter().map(|c| c.hash).collect();
        let new_bytes: u64 = after
            .chunks
            .iter()
            .filter(|c| !old.contains(&c.hash))
            .map(|c| c.len as u64)
            .sum();
        // Fixed-size blocks would re-send everything after the insertion (about 1 MB); here only the
        // chunk or two around it change.
        assert!(new_bytes <= 2 * MAX_CHUNK as u64, "new bytes {new_bytes}");
        assert!(after.chunks.len().abs_diff(before.chunks.len()) <= 2);
    }

    #[test]
    fn offsets_and_consistency() {
        let c = |len| ChunkRef { hash: [0; 32], len };
        assert_eq!(offsets(&[c(10), c(20), c(5)]), vec![0, 10, 30]);
        assert!(chunks_consistent(35, &[c(10), c(20), c(5)]));
        assert!(!chunks_consistent(36, &[c(10), c(20), c(5)]));
        assert!(!chunks_consistent(0, &[c(0)]));
        assert!(!chunks_consistent(MAX_CHUNK as u64 + 1, &[c(MAX_CHUNK as u32 + 1)]));
        assert!(chunks_consistent(0, &[]));
    }
}
