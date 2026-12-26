//! Pairing: a short one-time code plus a short authentication string (SAS) compared on both devices.
//!
//! Runs inside an established Noise `XX` session (see `noise`), so both static keys and the handshake
//! hash `h` are already known.
//!
//! ```text
//! joiner  -> inviter  PairHello    { name, listen port }
//! inviter -> joiner   PairStart    { name, commit = H(nI), SPAKE2 message A }
//! joiner  -> inviter  PairResponse { nJ, SPAKE2 message B, confirm_J }
//! inviter -> joiner   PairReveal   { nI, confirm_I }
//! both                SAS = 6 digits of H(K', nI, nJ); people compare; PairDecision { accept }
//! ```
//!
//! `K' = BLAKE3-derive("ronin-mesh v1 pairing key", SPAKE2 key ‖ h)`; the SPAKE2 identities are the two
//! static public keys. A man in the middle without the code fails the key confirmation (one online guess
//! per attempt). One who knows the code still cannot choose a matching SAS: the inviter commits to `nI`
//! before it sees `nJ`, and the joiner sends `nJ` before it sees `nI`.

use std::time::Duration;

use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::oneshot,
};

use crate::{
    ids::PublicKey,
    noise::{Established, NoiseError, Receiver, Sender},
    proto::{Message, clean_name},
    util::random_bytes,
};

/// Digits in a pairing code.
pub const CODE_DIGITS: usize = 8;
/// How long an invitation stays open.
pub const INVITE_TTL_MS: i64 = 10 * 60 * 1000;
/// Failed or completed attempts allowed per invitation.
pub const INVITE_ATTEMPTS: u32 = 5;

#[derive(Debug, thiserror::Error)]
pub enum PairError {
    #[error("{0}")]
    Noise(#[from] NoiseError),
    #[error("wrong pairing code")]
    WrongCode,
    #[error("the other device refused: {0}")]
    Remote(String),
    #[error("unexpected message during pairing: {0}")]
    Unexpected(&'static str),
    #[error("the other device's revealed nonce does not match its commitment")]
    BadCommitment,
    #[error("the other device's key confirmation is wrong (wrong code or a man in the middle)")]
    BadConfirmation,
    #[error("malformed SPAKE2 message")]
    Spake,
    #[error("no decision within the time limit")]
    Timeout,
    #[error("the other device stopped answering during pairing")]
    Silent,
}

/// Time the other device has to send its next pairing message. No person is involved in these steps
/// (the decision after them has its own limit), so a device silent this long has gone away or is
/// stalling; before, the session and its connection waited for as long as the connection lasted.
pub const STEP_TIMEOUT: Duration = Duration::from_secs(30);

/// The other side's next message, within `STEP_TIMEOUT`.
async fn next_message<R: AsyncRead + Unpin>(rx: &mut Receiver<R>) -> Result<Message, PairError> {
    match tokio::time::timeout(STEP_TIMEOUT, rx.recv()).await {
        Ok(r) => Ok(r?),
        Err(_) => Err(PairError::Silent),
    }
}

/// A new uniformly random 8-digit code.
pub fn generate_code() -> String {
    loop {
        let x = u32::from_le_bytes(random_bytes::<4>());
        // 4,000,000,000 is a multiple of 10^8, so the remainder is uniform.
        if x < 4_000_000_000 {
            return format!("{:08}", x % 100_000_000);
        }
    }
}

/// `12345678` -> `1234-5678`.
pub fn format_code(code: &str) -> String {
    if code.len() == CODE_DIGITS {
        format!("{}-{}", &code[..4], &code[4..])
    } else {
        code.to_string()
    }
}

/// Accepts a code typed with or without spaces and dashes; anything else is refused.
pub fn normalize_code(input: &str) -> Option<String> {
    let digits: String = input.chars().filter(|c| !matches!(c, ' ' | '-')).collect();
    (digits.len() == CODE_DIGITS && digits.chars().all(|c| c.is_ascii_digit())).then_some(digits)
}

pub fn commitment(nonce: &[u8; 32]) -> [u8; 32] {
    blake3::derive_key("ronin-mesh v1 pairing commitment", nonce)
}

pub fn session_key(spake_key: &[u8], handshake_hash: &[u8; 32]) -> [u8; 32] {
    *blake3::Hasher::new_derive_key("ronin-mesh v1 pairing key")
        .update(&(spake_key.len() as u64).to_le_bytes())
        .update(spake_key)
        .update(handshake_hash)
        .finalize()
        .as_bytes()
}

pub fn confirmation(key: &[u8; 32], role: &[u8]) -> [u8; 32] {
    *blake3::keyed_hash(key, role).as_bytes()
}

/// Six digits shown as `123 456`.
pub fn sas(key: &[u8; 32], inviter_nonce: &[u8; 32], joiner_nonce: &[u8; 32]) -> String {
    let d = blake3::Hasher::new_derive_key("ronin-mesh v1 sas")
        .update(key)
        .update(inviter_nonce)
        .update(joiner_nonce)
        .finalize();
    let v = u64::from_be_bytes(d.as_bytes()[..8].try_into().expect("8 bytes")) % 1_000_000;
    format!("{:03} {:03}", v / 1000, v % 1000)
}

fn ct_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.ct_eq(b).into()
}

type Spake = spake2::Spake2<spake2::Ed25519Group>;

/// Result of the cryptographic part of pairing, before people confirm.
#[derive(Debug, Clone)]
pub struct Verified {
    pub sas: String,
    pub peer_name: String,
    pub peer_listen_port: Option<u16>,
}

/// Inviter side. Call after reading the joiner's `PairHello` (passed in as `peer_name` and
/// `peer_listen_port`) and after checking that an invitation is open.
#[allow(clippy::too_many_arguments)]
pub async fn run_inviter<R, W>(
    rx: &mut Receiver<R>,
    tx: &mut Sender<W>,
    session: &Established,
    local: PublicKey,
    my_name: &str,
    code: &str,
    peer_name: &str,
    peer_listen_port: Option<u16>,
) -> Result<Verified, PairError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let nonce_i = random_bytes::<32>();
    let (state, msg_a) = Spake::start_a(
        &spake2::Password::new(code.as_bytes()),
        &spake2::Identity::new(&local.0),
        &spake2::Identity::new(&session.remote.0),
    );
    tx.send(
        &Message::PairStart {
            name: my_name.to_string(),
            commitment: commitment(&nonce_i),
            spake: msg_a,
        },
        None,
    )
    .await?;
    let (nonce_j, msg_b, confirm_j) = match next_message(rx).await? {
        Message::PairResponse { nonce, spake, confirm } => (nonce, spake, confirm),
        Message::PairFailed { reason } => return Err(PairError::Remote(clean_name(&reason))),
        _ => return Err(PairError::Unexpected("expected PairResponse")),
    };
    let k = state.finish(&msg_b).map_err(|_| PairError::Spake)?;
    let key = session_key(&k, &session.handshake_hash);
    if !ct_eq(&confirm_j, &confirmation(&key, b"joiner")) {
        let _ = tx
            .send(
                &Message::PairFailed {
                    reason: "wrong code".into(),
                },
                None,
            )
            .await;
        return Err(PairError::WrongCode);
    }
    tx.send(
        &Message::PairReveal {
            nonce: nonce_i,
            confirm: confirmation(&key, b"inviter"),
        },
        None,
    )
    .await?;
    Ok(Verified {
        sas: sas(&key, &nonce_i, &nonce_j),
        peer_name: clean_name(peer_name),
        peer_listen_port,
    })
}

/// Joiner side: sends `PairHello` and runs the exchange.
pub async fn run_joiner<R, W>(
    rx: &mut Receiver<R>,
    tx: &mut Sender<W>,
    session: &Established,
    local: PublicKey,
    my_name: &str,
    my_listen_port: Option<u16>,
    code: &str,
) -> Result<Verified, PairError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    tx.send(
        &Message::PairHello {
            name: my_name.to_string(),
            listen_port: my_listen_port,
        },
        None,
    )
    .await?;
    let (peer_name, commit, msg_a) = match next_message(rx).await? {
        Message::PairStart {
            name,
            commitment,
            spake,
        } => (name, commitment, spake),
        Message::PairFailed { reason } => return Err(PairError::Remote(clean_name(&reason))),
        _ => return Err(PairError::Unexpected("expected PairStart")),
    };
    let (state, msg_b) = Spake::start_b(
        &spake2::Password::new(code.as_bytes()),
        &spake2::Identity::new(&session.remote.0),
        &spake2::Identity::new(&local.0),
    );
    let k = state.finish(&msg_a).map_err(|_| PairError::Spake)?;
    let key = session_key(&k, &session.handshake_hash);
    let nonce_j = random_bytes::<32>();
    tx.send(
        &Message::PairResponse {
            nonce: nonce_j,
            spake: msg_b,
            confirm: confirmation(&key, b"joiner"),
        },
        None,
    )
    .await?;
    let (nonce_i, confirm_i) = match next_message(rx).await? {
        Message::PairReveal { nonce, confirm } => (nonce, confirm),
        Message::PairFailed { reason } => return Err(PairError::Remote(clean_name(&reason))),
        _ => return Err(PairError::Unexpected("expected PairReveal")),
    };
    if !ct_eq(&commitment(&nonce_i), &commit) {
        return Err(PairError::BadCommitment);
    }
    if !ct_eq(&confirm_i, &confirmation(&key, b"inviter")) {
        return Err(PairError::BadConfirmation);
    }
    Ok(Verified {
        sas: sas(&key, &nonce_i, &nonce_j),
        peer_name: clean_name(&peer_name),
        peer_listen_port: None,
    })
}

/// Sends the local person's decision as soon as it is made and waits for the other device's.
/// Returns true only if both accepted. A refusal on either side ends the exchange at once.
pub async fn exchange_decisions<R, W>(
    rx: &mut Receiver<R>,
    tx: &mut Sender<W>,
    local_decision: oneshot::Receiver<bool>,
    timeout: std::time::Duration,
) -> Result<bool, PairError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let work = async {
        let mut remote = Box::pin(rx.recv());
        let mut local = local_decision;
        let mut local_done: Option<bool> = None;
        let mut remote_done: Option<bool> = None;
        loop {
            tokio::select! {
                r = &mut remote, if remote_done.is_none() => {
                    let accept = matches!(r?, Message::PairDecision { accept: true });
                    remote_done = Some(accept);
                    if !accept { return Ok(false); }
                }
                l = &mut local, if local_done.is_none() => {
                    let accept = l.unwrap_or(false);
                    local_done = Some(accept);
                    tx.send(&Message::PairDecision { accept }, None).await?;
                    if !accept { return Ok(false); }
                }
            }
            if let (Some(a), Some(b)) = (local_done, remote_done) {
                return Ok(a && b);
            }
        }
    };
    tokio::time::timeout(timeout, work)
        .await
        .map_err(|_| PairError::Timeout)?
}

/// An open invitation on the inviting device.
#[derive(Debug, Clone)]
pub struct Invitation {
    pub code: String,
    pub created_ms: i64,
    pub expires_ms: i64,
    pub attempts_left: u32,
}

impl Invitation {
    pub fn new(now: i64) -> Invitation {
        Invitation {
            code: generate_code(),
            created_ms: now,
            expires_ms: now + INVITE_TTL_MS,
            attempts_left: INVITE_ATTEMPTS,
        }
    }

    /// Takes one attempt if the invitation is still open.
    pub fn take_attempt(&mut self, now: i64) -> bool {
        if now >= self.expires_ms || self.attempts_left == 0 {
            return false;
        }
        self.attempts_left -= 1;
        true
    }

    pub fn is_open(&self, now: i64) -> bool {
        now < self.expires_ms && self.attempts_left > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_eight_digits_and_normalise() {
        for _ in 0..200 {
            let c = generate_code();
            assert_eq!(c.len(), 8);
            assert!(c.chars().all(|c| c.is_ascii_digit()));
            assert_eq!(normalize_code(&format_code(&c)), Some(c));
        }
        assert_eq!(normalize_code("1234 5678"), Some("12345678".into()));
        assert_eq!(normalize_code("1234-567"), None);
        assert_eq!(normalize_code("1234-567x"), None);
        assert_eq!(normalize_code("١٢٣٤٥٦٧٨"), None, "only ASCII digits");
    }

    #[test]
    fn sas_depends_on_every_input() {
        let k = [1u8; 32];
        let (a, b) = ([2u8; 32], [3u8; 32]);
        let s = sas(&k, &a, &b);
        assert_eq!(s.len(), 7);
        assert_ne!(s, sas(&[9u8; 32], &a, &b));
        assert_ne!(s, sas(&k, &b, &a));
        assert_eq!(s, sas(&k, &a, &b));
    }

    #[test]
    fn invitations_expire_and_count_attempts() {
        let mut inv = Invitation::new(1_000);
        for _ in 0..INVITE_ATTEMPTS {
            assert!(inv.take_attempt(1_001));
        }
        assert!(!inv.take_attempt(1_002), "attempts used up");
        let mut inv = Invitation::new(1_000);
        assert!(inv.is_open(1_000 + INVITE_TTL_MS - 1));
        assert!(!inv.take_attempt(1_000 + INVITE_TTL_MS), "expired");
    }
}
