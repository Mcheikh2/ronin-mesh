//! Protocol tests: the Noise handshake, refusal of tampered, replayed, reordered, dropped and oversized
//! frames, and the pairing exchange (right code, wrong code, a man in the middle with and without the
//! code, a nonce that does not match its commitment).
//!
//! Everything runs in memory over `tokio::io::duplex` pipes, with a relay in the middle that can alter
//! the frames it forwards. No sockets are opened.

use ronin_mesh::{
    ids::{Identity, NOISE_PARAMS},
    noise::{self, Established, NoiseError, Receiver, Sender},
    pairing::{self, PairError},
    proto::{MAX_MESSAGE, Message, PROLOGUE},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf, duplex, split};

type Rd = ReadHalf<DuplexStream>;
type Wr = WriteHalf<DuplexStream>;

/// What the relay does to the frames of one direction, counted from 0 (handshake frames included:
/// initiator to responder carries handshake frames 0 and 1, responder to initiator frame 0).
#[derive(Clone, Copy, Debug)]
enum Plan {
    Pass,
    /// Flip one bit in this frame.
    Flip(usize),
    /// Send this frame twice.
    Replay(usize),
    /// Do not forward this frame.
    Drop(usize),
    /// Forward this frame after the next one.
    Swap(usize),
}

async fn read_raw_frame(r: &mut Rd) -> Option<Vec<u8>> {
    let mut len = [0u8; 2];
    r.read_exact(&mut len).await.ok()?;
    let mut data = vec![0u8; u16::from_be_bytes(len) as usize];
    r.read_exact(&mut data).await.ok()?;
    Some(data)
}

async fn write_raw_frame(w: &mut Wr, data: &[u8]) {
    let _ = w.write_all(&(data.len() as u16).to_be_bytes()).await;
    let _ = w.write_all(data).await;
    let _ = w.flush().await;
}

async fn relay(mut from: Rd, mut to: Wr, plan: Plan) {
    let mut idx = 0;
    let mut held: Option<Vec<u8>> = None;
    while let Some(mut frame) = read_raw_frame(&mut from).await {
        match plan {
            Plan::Flip(i) if i == idx => {
                let mid = frame.len() / 2;
                frame[mid] ^= 0x01;
                write_raw_frame(&mut to, &frame).await;
            }
            Plan::Replay(i) if i == idx => {
                write_raw_frame(&mut to, &frame).await;
                write_raw_frame(&mut to, &frame).await;
            }
            Plan::Drop(i) if i == idx => {}
            Plan::Swap(i) if i == idx => held = Some(frame),
            _ => {
                write_raw_frame(&mut to, &frame).await;
                if let Some(h) = held.take() {
                    write_raw_frame(&mut to, &h).await;
                }
            }
        }
        idx += 1;
    }
}

struct Ends {
    a: Result<Established, NoiseError>,
    b: Result<Established, NoiseError>,
    a_io: (Rd, Wr),
    b_io: (Rd, Wr),
}

/// Initiator `a` and responder `b` connected through a relay applying `a_to_b` and `b_to_a`.
async fn connect(a: &Identity, b: &Identity, a_to_b: Plan, b_to_a: Plan) -> Ends {
    let (a_side, relay_a) = duplex(1 << 20);
    let (b_side, relay_b) = duplex(1 << 20);
    let (ra, wa) = split(relay_a);
    let (rb, wb) = split(relay_b);
    tokio::spawn(relay(ra, wb, a_to_b));
    tokio::spawn(relay(rb, wa, b_to_a));
    let (mut ar, mut aw) = split(a_side);
    let (mut br, mut bw) = split(b_side);
    let (ea, eb) = tokio::join!(
        tokio::time::timeout(std::time::Duration::from_secs(5), noise::initiate(&mut ar, &mut aw, a)),
        tokio::time::timeout(std::time::Duration::from_secs(5), noise::respond(&mut br, &mut bw, b)),
    );
    let timeout = || NoiseError::Protocol("timed out");
    Ends {
        a: ea.unwrap_or_else(|_| Err(timeout())),
        b: eb.unwrap_or_else(|_| Err(timeout())),
        a_io: (ar, aw),
        b_io: (br, bw),
    }
}

fn ping(n: u8) -> Message {
    Message::IndexRequest {
        folder: format!("folder-{n}"),
        since: n as u64,
    }
}

/// Sends three one-frame messages from the initiator through `plan` and returns what the responder reads.
async fn deliver(plan: Plan) -> Vec<Result<Message, String>> {
    let a = Identity::generate().unwrap();
    let b = Identity::generate().unwrap();
    // Initiator-to-responder frames 0 and 1 are the handshake; transport frames start at 2.
    let shifted = match plan {
        Plan::Pass => Plan::Pass,
        Plan::Flip(i) => Plan::Flip(i + 2),
        Plan::Replay(i) => Plan::Replay(i + 2),
        Plan::Drop(i) => Plan::Drop(i + 2),
        Plan::Swap(i) => Plan::Swap(i + 2),
    };
    let ends = connect(&a, &b, shifted, Plan::Pass).await;
    let (ea, eb) = (ends.a.unwrap(), ends.b.unwrap());
    let mut tx: Sender<Wr> = ea.sender(ends.a_io.1);
    let mut rx: Receiver<Rd> = eb.receiver(ends.b_io.0);
    for n in 0..3 {
        tx.send(&ping(n), None).await.unwrap();
    }
    let mut got = Vec::new();
    for _ in 0..3 {
        match tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv()).await {
            Ok(Ok(m)) => got.push(Ok(m)),
            Ok(Err(e)) => {
                got.push(Err(e.to_string()));
                break; // a session is unusable after a failed frame
            }
            Err(_) => {
                got.push(Err("nothing arrived".into()));
                break;
            }
        }
    }
    got
}

fn is_auth_failure(r: &Result<Message, String>) -> bool {
    matches!(r, Err(e) if e.contains("failed authentication"))
}

#[tokio::test]
async fn handshake_authenticates_both_devices_through_a_relay() {
    let a = Identity::generate().unwrap();
    let b = Identity::generate().unwrap();
    let ends = connect(&a, &b, Plan::Pass, Plan::Pass).await;
    let (ea, eb) = (ends.a.unwrap(), ends.b.unwrap());
    assert_eq!(ea.remote, b.public());
    assert_eq!(eb.remote, a.public());
    assert_eq!(ea.handshake_hash, eb.handshake_hash);
}

#[tokio::test]
async fn altered_handshake_messages_fail() {
    for (a_to_b, b_to_a, what) in [
        (Plan::Flip(0), Plan::Pass, "message 1"),
        (Plan::Pass, Plan::Flip(0), "message 2"),
        (Plan::Flip(1), Plan::Pass, "message 3"),
    ] {
        let a = Identity::generate().unwrap();
        let b = Identity::generate().unwrap();
        let ends = connect(&a, &b, a_to_b, b_to_a).await;
        assert!(
            ends.a.is_err() || ends.b.is_err(),
            "altering {what} must break the handshake"
        );
    }
}

#[tokio::test]
async fn a_peer_with_another_prologue_is_refused() {
    // A responder speaking "ronin-mesh/0" (a different protocol version) cannot complete the handshake.
    let a = Identity::generate().unwrap();
    let b = Identity::generate().unwrap();
    assert_eq!(PROLOGUE, b"ronin-mesh/1");
    let (a_side, b_side) = duplex(1 << 16);
    let (mut ar, mut aw) = split(a_side);
    let (mut br, mut bw) = split(b_side);
    let other = async move {
        let mut hs = snow::Builder::new(NOISE_PARAMS.parse().unwrap())
            .local_private_key(b.private_bytes())
            .unwrap()
            .prologue(b"ronin-mesh/0")
            .unwrap()
            .build_responder()
            .unwrap();
        let mut buf = vec![0u8; 65535];
        let mut len = [0u8; 2];
        br.read_exact(&mut len).await.unwrap();
        let mut m1 = vec![0u8; u16::from_be_bytes(len) as usize];
        br.read_exact(&mut m1).await.unwrap();
        hs.read_message(&m1, &mut buf).unwrap();
        let n = hs.write_message(&[], &mut buf).unwrap();
        bw.write_all(&(n as u16).to_be_bytes()).await.unwrap();
        bw.write_all(&buf[..n]).await.unwrap();
        bw.flush().await.unwrap();
        // Keep the pipe open until the initiator gives up.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    };
    let (ours, _) = tokio::join!(noise::initiate(&mut ar, &mut aw, &a), other);
    assert!(matches!(ours, Err(NoiseError::Handshake(_))), "got {:?}", ours.err());
}

#[tokio::test]
async fn untouched_frames_arrive_in_order() {
    let got = deliver(Plan::Pass).await;
    assert_eq!(got, vec![Ok(ping(0)), Ok(ping(1)), Ok(ping(2))]);
}

#[tokio::test]
async fn a_tampered_frame_is_refused() {
    let got = deliver(Plan::Flip(1)).await;
    assert_eq!(got[0], Ok(ping(0)));
    assert!(is_auth_failure(&got[1]), "{got:?}");
}

#[tokio::test]
async fn a_replayed_frame_is_refused() {
    let got = deliver(Plan::Replay(0)).await;
    assert_eq!(got[0], Ok(ping(0)));
    assert!(is_auth_failure(&got[1]), "the replayed copy must fail: {got:?}");
}

#[tokio::test]
async fn reordered_frames_are_refused() {
    let got = deliver(Plan::Swap(0)).await;
    assert!(is_auth_failure(&got[0]), "{got:?}");
}

#[tokio::test]
async fn a_dropped_frame_is_noticed() {
    let got = deliver(Plan::Drop(0)).await;
    assert!(is_auth_failure(&got[0]), "{got:?}");
}

#[tokio::test]
async fn an_oversized_message_is_refused_before_allocation() {
    let a = Identity::generate().unwrap();
    let b = Identity::generate().unwrap();
    let ends = connect(&a, &b, Plan::Pass, Plan::Pass).await;
    let (ea, eb) = (ends.a.unwrap(), ends.b.unwrap());
    let (_, mut aw) = ends.a_io;
    // An authenticated peer claims a message of MAX_MESSAGE + 1 bytes.
    let claim = ((MAX_MESSAGE + 1) as u32).to_be_bytes();
    let mut cipher = vec![0u8; 100];
    let n = ea.transport.write_message(0, &claim, &mut cipher).unwrap();
    write_raw_frame(&mut aw, &cipher[..n]).await;
    let mut rx = eb.receiver(ends.b_io.0);
    match rx.recv().await {
        Err(NoiseError::TooLarge(len)) => assert_eq!(len, MAX_MESSAGE + 1),
        other => panic!("expected TooLarge, got {other:?}"),
    }
    // And the sending side refuses to build one.
    let mut tx = ea.sender(tokio::io::sink());
    let big = vec![0u8; MAX_MESSAGE + 1];
    assert!(matches!(
        tx.send_payload(&big, None).await,
        Err(NoiseError::TooLarge(_))
    ));
}

#[tokio::test]
async fn a_truncated_stream_reports_a_closed_connection() {
    let a = Identity::generate().unwrap();
    let b = Identity::generate().unwrap();
    let ends = connect(&a, &b, Plan::Pass, Plan::Pass).await;
    let eb = ends.b.unwrap();
    let (_, mut aw) = ends.a_io;
    // A length prefix promising 100 bytes, then the connection ends.
    aw.write_all(&100u16.to_be_bytes()).await.unwrap();
    aw.write_all(&[7u8; 10]).await.unwrap();
    aw.shutdown().await.unwrap();
    drop(aw);
    drop(ends.b_io.1);
    let mut rx = eb.receiver(ends.b_io.0);
    let r = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()).await;
    // The relay stops forwarding at end of stream; either way nothing is accepted.
    match r {
        Ok(Err(NoiseError::Closed)) | Err(_) => {}
        other => panic!("expected a closed connection, got {other:?}"),
    }
}

// ---- pairing ----------------------------------------------------------------------------------

struct PairEnd {
    est: Established,
    rx: Receiver<Rd>,
    tx: Sender<Wr>,
    id: Identity,
}

async fn session(inviter: Identity, joiner: Identity) -> (PairEnd, PairEnd) {
    let ends = connect(&joiner, &inviter, Plan::Pass, Plan::Pass).await;
    let (ej, ei) = (ends.a.unwrap(), ends.b.unwrap());
    let j = PairEnd {
        rx: ej.receiver(ends.a_io.0),
        tx: ej.sender(ends.a_io.1),
        est: ej,
        id: joiner,
    };
    let i = PairEnd {
        rx: ei.receiver(ends.b_io.0),
        tx: ei.sender(ends.b_io.1),
        est: ei,
        id: inviter,
    };
    (i, j)
}

async fn run_inviter(e: &mut PairEnd, code: &str) -> Result<pairing::Verified, PairError> {
    let (name, port) = match e.rx.recv().await? {
        Message::PairHello { name, listen_port } => (name, listen_port),
        _ => return Err(PairError::Unexpected("expected PairHello")),
    };
    pairing::run_inviter(
        &mut e.rx,
        &mut e.tx,
        &e.est,
        e.id.public(),
        "inviter",
        code,
        &name,
        port,
    )
    .await
}

async fn run_joiner(e: &mut PairEnd, code: &str) -> Result<pairing::Verified, PairError> {
    pairing::run_joiner(&mut e.rx, &mut e.tx, &e.est, e.id.public(), "joiner", Some(47224), code).await
}

#[tokio::test]
async fn the_right_code_gives_the_same_string_on_both_devices() {
    let (mut i, mut j) = session(Identity::generate().unwrap(), Identity::generate().unwrap()).await;
    let (vi, vj) = tokio::join!(run_inviter(&mut i, "12345678"), run_joiner(&mut j, "12345678"));
    let (vi, vj) = (vi.unwrap(), vj.unwrap());
    assert_eq!(vi.sas, vj.sas);
    assert_eq!(vi.sas.len(), 7, "shown as 123 456");
    assert_eq!(vi.peer_name, "joiner");
    assert_eq!(vi.peer_listen_port, Some(47224));
    assert_eq!(vj.peer_name, "inviter");
}

#[tokio::test]
async fn a_wrong_code_fails_on_both_devices_without_a_string() {
    let (mut i, mut j) = session(Identity::generate().unwrap(), Identity::generate().unwrap()).await;
    let (vi, vj) = tokio::join!(run_inviter(&mut i, "12345678"), run_joiner(&mut j, "12345679"));
    assert!(matches!(vi, Err(PairError::WrongCode)), "{vi:?}");
    assert!(matches!(vj, Err(PairError::Remote(_))), "{vj:?}");
}

#[tokio::test]
async fn both_decisions_are_needed() {
    for (ai, aj, expect) in [(true, true, true), (true, false, false), (false, true, false)] {
        let (mut i, mut j) = session(Identity::generate().unwrap(), Identity::generate().unwrap()).await;
        let (vi, vj) = tokio::join!(run_inviter(&mut i, "00000001"), run_joiner(&mut j, "00000001"));
        assert_eq!(vi.unwrap().sas, vj.unwrap().sas);
        let (ti, ri) = tokio::sync::oneshot::channel();
        let (tj, rj) = tokio::sync::oneshot::channel();
        ti.send(ai).unwrap();
        tj.send(aj).unwrap();
        let t = std::time::Duration::from_secs(5);
        let (di, dj) = tokio::join!(
            pairing::exchange_decisions(&mut i.rx, &mut i.tx, ri, t),
            pairing::exchange_decisions(&mut j.rx, &mut j.tx, rj, t)
        );
        assert_eq!(di.unwrap(), expect);
        assert_eq!(dj.unwrap(), expect);
    }
}

/// A man in the middle who knows the code completes pairing with each side separately. The two
/// people then see different strings, because neither side can choose its nonce after seeing the
/// other's, and the keys of the two sessions differ.
#[tokio::test]
async fn a_man_in_the_middle_with_the_code_shows_different_strings() {
    let code = "31415926";
    let inviter = Identity::generate().unwrap();
    let joiner = Identity::generate().unwrap();
    let m1 = Identity::generate().unwrap();
    let m2 = Identity::generate().unwrap();
    // Real inviter <-> attacker acting as a joiner; attacker acting as an inviter <-> real joiner.
    let (mut real_i, mut fake_j) = session(inviter, m1).await;
    let (mut fake_i, mut real_j) = session(m2, joiner).await;
    let (a, b, c, d) = tokio::join!(
        run_inviter(&mut real_i, code),
        run_joiner(&mut fake_j, code),
        run_inviter(&mut fake_i, code),
        run_joiner(&mut real_j, code)
    );
    let (a, b, c, d) = (a.unwrap(), b.unwrap(), c.unwrap(), d.unwrap());
    assert_eq!(a.sas, b.sas);
    assert_eq!(c.sas, d.sas);
    // The two real devices: different strings (equal with probability one in a million).
    assert_ne!(a.sas, d.sas, "the people comparing would see the same digits");
    // And each real device saw the attacker's key, not the other real device's.
    assert_eq!(real_i.est.remote, fake_j.id.public());
    assert_eq!(real_j.est.remote, fake_i.id.public());
}

/// A man in the middle without the code: one guess per attempt, and a wrong guess fails.
#[tokio::test]
async fn a_man_in_the_middle_without_the_code_fails() {
    let (mut real_i, mut fake_j) = session(Identity::generate().unwrap(), Identity::generate().unwrap()).await;
    let (a, b) = tokio::join!(
        run_inviter(&mut real_i, "27182818"),
        run_joiner(&mut fake_j, "00000000")
    );
    assert!(matches!(a, Err(PairError::WrongCode)));
    assert!(b.is_err());
}

/// An inviter that reveals a nonce other than the one it committed to is refused by the joiner.
#[tokio::test]
async fn a_nonce_that_does_not_match_its_commitment_is_refused() {
    use spake2::{Ed25519Group, Identity as SId, Password, Spake2};
    let code = "55555555";
    let (mut i, mut j) = session(Identity::generate().unwrap(), Identity::generate().unwrap()).await;
    let cheat = async {
        let _hello = i.rx.recv().await.unwrap();
        let committed = [1u8; 32];
        let revealed = [2u8; 32];
        let (state, msg_a) = Spake2::<Ed25519Group>::start_a(
            &Password::new(code.as_bytes()),
            &SId::new(&i.id.public().0),
            &SId::new(&i.est.remote.0),
        );
        i.tx.send(
            &Message::PairStart {
                name: "cheat".into(),
                commitment: pairing::commitment(&committed),
                spake: msg_a,
            },
            None,
        )
        .await
        .unwrap();
        let msg_b = match i.rx.recv().await.unwrap() {
            Message::PairResponse { spake, .. } => spake,
            other => panic!("unexpected {other:?}"),
        };
        let k = state.finish(&msg_b).unwrap();
        let key = pairing::session_key(&k, &i.est.handshake_hash);
        // Correct key confirmation, but a different nonce than the commitment.
        i.tx.send(
            &Message::PairReveal {
                nonce: revealed,
                confirm: pairing::confirmation(&key, b"inviter"),
            },
            None,
        )
        .await
        .unwrap();
    };
    let (_, r) = tokio::join!(cheat, run_joiner(&mut j, code));
    assert!(matches!(r, Err(PairError::BadCommitment)), "{r:?}");
}

/// Pairing is bound to the Noise session: confirmations computed for another session do not verify.
#[tokio::test]
async fn pairing_keys_are_bound_to_the_session() {
    let k = [9u8; 32];
    let h1 = [1u8; 32];
    let h2 = [2u8; 32];
    assert_ne!(pairing::session_key(&k, &h1), pairing::session_key(&k, &h2));
    let key = pairing::session_key(&k, &h1);
    assert_ne!(
        pairing::confirmation(&key, b"joiner"),
        pairing::confirmation(&key, b"inviter")
    );
}

/// A device that goes silent half-way through pairing does not hold the session for ever: each step
/// waits at most `pairing::STEP_TIMEOUT` for the other side's next message. Time is paused, so the
/// 30 seconds pass at once.
#[tokio::test(start_paused = true)]
async fn a_device_that_goes_silent_during_pairing_is_given_up() {
    let limit = pairing::STEP_TIMEOUT * 3;
    // The joiner says hello and then nothing more.
    let (mut i, mut j) = session(Identity::generate().unwrap(), Identity::generate().unwrap()).await;
    j.tx.send(
        &Message::PairHello {
            name: "silent".into(),
            listen_port: None,
        },
        None,
    )
    .await
    .unwrap();
    let r = tokio::time::timeout(limit, run_inviter(&mut i, "12345678")).await;
    assert!(matches!(r, Ok(Err(PairError::Silent))), "inviter: {r:?}");
    // The inviter never answers the joiner's hello.
    let (_quiet_inviter, mut j2) = session(Identity::generate().unwrap(), Identity::generate().unwrap()).await;
    let r = tokio::time::timeout(limit, run_joiner(&mut j2, "12345678")).await;
    assert!(matches!(r, Ok(Err(PairError::Silent))), "joiner: {r:?}");
    drop(j);
}
