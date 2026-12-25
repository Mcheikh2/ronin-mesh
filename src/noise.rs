//! Noise sessions over any async byte stream.
//!
//! * Handshake: `Noise_XX_25519_ChaChaPoly_BLAKE2s` with the prologue `ronin-mesh/1`. Each of the three
//!   handshake messages is sent as a `u16` big-endian length followed by the message.
//! * Transport: every frame is a `u16` length followed by one Noise transport message (at most 65,535
//!   bytes, 65,519 of plaintext). The nonce of each direction is a counter kept by both ends, so a
//!   frame that is altered, replayed, reordered or dropped fails authentication.
//! * Messages: an application message is a `u32` length plus postcard bytes, split over as many frames
//!   as it needs. Its length is checked against `MAX_MESSAGE` before anything is allocated.

use std::sync::Arc;

use snow::StatelessTransportState;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::{
    bucket::TokenBucket,
    ids::{Identity, NOISE_PARAMS, PublicKey},
    proto::{self, MAX_MESSAGE, Message, PROLOGUE},
};

/// Largest Noise message.
pub const MAX_FRAME: usize = 65_535;
/// Authentication tag length.
pub const TAG: usize = 16;
/// Largest plaintext per transport frame.
pub const MAX_PLAINTEXT: usize = MAX_FRAME - TAG;

#[derive(Debug, thiserror::Error)]
pub enum NoiseError {
    #[error("connection closed")]
    Closed,
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("handshake failed: {0}")]
    Handshake(snow::Error),
    #[error("frame failed authentication (altered, replayed or out of order)")]
    Decrypt,
    #[error("message of {0} bytes is larger than the limit")]
    TooLarge(usize),
    #[error("protocol violation: {0}")]
    Protocol(&'static str),
    #[error("undecodable message: {0}")]
    Decode(#[from] postcard::Error),
}

/// The result of a completed handshake.
pub struct Established {
    pub transport: Arc<StatelessTransportState>,
    /// The other device's static public key, proven by the handshake.
    pub remote: PublicKey,
    /// Hash of the whole handshake transcript; binds pairing to this session.
    pub handshake_hash: [u8; 32],
    pub initiator: bool,
}

impl Established {
    pub fn receiver<R>(&self, reader: R) -> Receiver<R> {
        Receiver::new(reader, self.transport.clone())
    }

    pub fn sender<W>(&self, writer: W) -> Sender<W> {
        Sender::new(writer, self.transport.clone())
    }
}

async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, data: &[u8]) -> Result<(), NoiseError> {
    debug_assert!(data.len() <= MAX_FRAME);
    let mut buf = Vec::with_capacity(2 + data.len());
    buf.extend_from_slice(&(data.len() as u16).to_be_bytes());
    buf.extend_from_slice(data);
    w.write_all(&buf).await?;
    Ok(())
}

async fn read_frame<R: AsyncRead + Unpin>(r: &mut R, buf: &mut Vec<u8>) -> Result<(), NoiseError> {
    let mut len = [0u8; 2];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Err(NoiseError::Closed),
        Err(e) => return Err(e.into()),
    }
    let len = u16::from_be_bytes(len) as usize;
    if len == 0 {
        return Err(NoiseError::Protocol("empty frame"));
    }
    buf.resize(len, 0);
    r.read_exact(buf).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            NoiseError::Closed
        } else {
            e.into()
        }
    })?;
    Ok(())
}

fn builder(identity: &Identity) -> Result<snow::Builder<'_>, NoiseError> {
    let params = NOISE_PARAMS.parse().map_err(NoiseError::Handshake)?;
    snow::Builder::new(params)
        .local_private_key(identity.private_bytes())
        .and_then(|b| b.prologue(PROLOGUE))
        .map_err(NoiseError::Handshake)
}

fn finish(hs: snow::HandshakeState) -> Result<Established, NoiseError> {
    let remote = hs
        .get_remote_static()
        .and_then(PublicKey::from_slice)
        .ok_or(NoiseError::Protocol("no static key"))?;
    let handshake_hash: [u8; 32] = hs
        .get_handshake_hash()
        .try_into()
        .map_err(|_| NoiseError::Protocol("handshake hash length"))?;
    let initiator = hs.is_initiator();
    let transport = hs.into_stateless_transport_mode().map_err(NoiseError::Handshake)?;
    Ok(Established {
        transport: Arc::new(transport),
        remote,
        handshake_hash,
        initiator,
    })
}

/// Runs the initiator side: `-> e`, `<- e, ee, s, es`, `-> s, se`.
pub async fn initiate<R, W>(r: &mut R, w: &mut W, identity: &Identity) -> Result<Established, NoiseError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut hs = builder(identity)?.build_initiator().map_err(NoiseError::Handshake)?;
    let mut out = vec![0u8; MAX_FRAME];
    let mut inp = Vec::new();
    let mut payload = vec![0u8; MAX_FRAME];
    let n = hs.write_message(&[], &mut out).map_err(NoiseError::Handshake)?;
    write_frame(w, &out[..n]).await?;
    read_frame(r, &mut inp).await?;
    hs.read_message(&inp, &mut payload).map_err(NoiseError::Handshake)?;
    let n = hs.write_message(&[], &mut out).map_err(NoiseError::Handshake)?;
    write_frame(w, &out[..n]).await?;
    w.flush().await?;
    finish(hs)
}

/// Runs the responder side of the handshake.
pub async fn respond<R, W>(r: &mut R, w: &mut W, identity: &Identity) -> Result<Established, NoiseError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut hs = builder(identity)?.build_responder().map_err(NoiseError::Handshake)?;
    let mut out = vec![0u8; MAX_FRAME];
    let mut inp = Vec::new();
    let mut payload = vec![0u8; MAX_FRAME];
    read_frame(r, &mut inp).await?;
    hs.read_message(&inp, &mut payload).map_err(NoiseError::Handshake)?;
    let n = hs.write_message(&[], &mut out).map_err(NoiseError::Handshake)?;
    write_frame(w, &out[..n]).await?;
    w.flush().await?;
    read_frame(r, &mut inp).await?;
    hs.read_message(&inp, &mut payload).map_err(NoiseError::Handshake)?;
    finish(hs)
}

/// Receiving half of an established session.
pub struct Receiver<R> {
    reader: R,
    transport: Arc<StatelessTransportState>,
    nonce: u64,
    frame: Vec<u8>,
    plain: Vec<u8>,
    /// Bytes read from the wire so far (frames including length prefixes).
    pub wire_bytes: u64,
}

impl<R> Receiver<R> {
    pub fn new(reader: R, transport: Arc<StatelessTransportState>) -> Self {
        Receiver {
            reader,
            transport,
            nonce: 0,
            frame: Vec::new(),
            plain: vec![0u8; MAX_FRAME],
            wire_bytes: 0,
        }
    }
}

impl<R: AsyncRead + Unpin> Receiver<R> {
    /// Reads one complete application payload.
    pub async fn recv_payload(&mut self) -> Result<Vec<u8>, NoiseError> {
        let mut msg: Vec<u8> = Vec::new();
        let mut expected: Option<usize> = None;
        loop {
            read_frame(&mut self.reader, &mut self.frame).await?;
            self.wire_bytes += 2 + self.frame.len() as u64;
            let n = self
                .transport
                .read_message(self.nonce, &self.frame, &mut self.plain)
                .map_err(|_| NoiseError::Decrypt)?;
            self.nonce += 1;
            let piece = &self.plain[..n];
            match expected {
                None => {
                    if piece.len() < 4 {
                        return Err(NoiseError::Protocol("short first frame"));
                    }
                    let total = u32::from_be_bytes(piece[..4].try_into().expect("4 bytes")) as usize;
                    if total > MAX_MESSAGE {
                        return Err(NoiseError::TooLarge(total));
                    }
                    msg.reserve_exact(total);
                    msg.extend_from_slice(&piece[4..]);
                    expected = Some(total);
                }
                Some(_) => msg.extend_from_slice(piece),
            }
            let total = expected.expect("set above");
            if msg.len() == total {
                return Ok(msg);
            }
            if msg.len() > total {
                return Err(NoiseError::Protocol("frame overruns its message"));
            }
        }
    }

    pub async fn recv(&mut self) -> Result<Message, NoiseError> {
        let payload = self.recv_payload().await?;
        Ok(proto::decode(&payload)?)
    }
}

/// Sending half of an established session.
pub struct Sender<W> {
    writer: W,
    transport: Arc<StatelessTransportState>,
    nonce: u64,
    cipher: Vec<u8>,
    /// Bytes written to the wire so far.
    pub wire_bytes: u64,
}

impl<W> Sender<W> {
    pub fn new(writer: W, transport: Arc<StatelessTransportState>) -> Self {
        Sender {
            writer,
            transport,
            nonce: 0,
            cipher: vec![0u8; MAX_FRAME],
            wire_bytes: 0,
        }
    }

    pub fn into_inner(self) -> W {
        self.writer
    }
}

impl<W: AsyncWrite + Unpin> Sender<W> {
    /// Sends one payload, waiting on `bucket` (if any) before each frame. Returns the wire bytes used.
    pub async fn send_payload(&mut self, payload: &[u8], bucket: Option<&TokenBucket>) -> Result<u64, NoiseError> {
        if payload.len() > MAX_MESSAGE {
            return Err(NoiseError::TooLarge(payload.len()));
        }
        let mut whole = Vec::with_capacity(4 + payload.len());
        whole.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        whole.extend_from_slice(payload);
        let mut used = 0u64;
        for piece in whole.chunks(MAX_PLAINTEXT) {
            let n = self
                .transport
                .write_message(self.nonce, piece, &mut self.cipher)
                .map_err(|_| NoiseError::Protocol("encryption failed"))?;
            self.nonce += 1;
            if let Some(b) = bucket {
                b.take(2 + n as u64).await;
            }
            write_frame(&mut self.writer, &self.cipher[..n]).await?;
            used += 2 + n as u64;
        }
        self.writer.flush().await?;
        self.wire_bytes += used;
        Ok(used)
    }

    pub async fn send(&mut self, msg: &Message, bucket: Option<&TokenBucket>) -> Result<u64, NoiseError> {
        self.send_payload(&proto::encode(msg), bucket).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pair() -> (Established, Established, Identity, Identity) {
        let a = Identity::generate().unwrap();
        let b = Identity::generate().unwrap();
        let (x, y) = tokio::io::duplex(1 << 20);
        let (mut xr, mut xw) = tokio::io::split(x);
        let (mut yr, mut yw) = tokio::io::split(y);
        let (ea, eb) = tokio::join!(initiate(&mut xr, &mut xw, &a), respond(&mut yr, &mut yw, &b));
        (ea.unwrap(), eb.unwrap(), a, b)
    }

    #[tokio::test]
    async fn handshake_authenticates_both_static_keys() {
        let (ea, eb, a, b) = pair().await;
        assert_eq!(ea.remote, b.public());
        assert_eq!(eb.remote, a.public());
        assert_eq!(ea.handshake_hash, eb.handshake_hash);
        assert!(ea.initiator && !eb.initiator);
    }

    #[tokio::test]
    async fn large_messages_are_fragmented_and_reassembled() {
        let (ea, eb, _, _) = pair().await;
        let mut wire = Vec::new();
        let msg = Message::ChunkData {
            id: 1,
            data: (0..300_000u32).map(|i| i as u8).collect(),
        };
        let mut s = ea.sender(&mut wire);
        let used = s.send(&msg, None).await.unwrap();
        assert!(used as usize > 300_000 && used as usize == wire.len());
        let mut r = eb.receiver(&wire[..]);
        assert_eq!(r.recv().await.unwrap(), msg);
    }
}
