//! Local discovery: small UDP beacons that tell other devices "device X listens on port P".
//!
//! Beacons are unauthenticated hints. An address learned from one is only ever dialled, and the Noise
//! handshake then proves which device answered, so a forged beacon can delay a connection but cannot
//! impersonate a device.
//!
//! Transports:
//! * `Loopback`: unicast to a fixed list of ports on 127.0.0.1. Packets never leave the machine; every
//!   test and capture of this project uses it.
//! * `Lan`: IPv4 multicast to 239.255.72.22 with TTL 1. Written for real networks but **never run on the
//!   machine this was built on** (its rules forbid discovery traffic on the local network).
//! * `Memory`: an in-process hub, for tests of the logic without sockets.

use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use tokio::{
    net::UdpSocket,
    sync::{Mutex, mpsc},
};

use crate::{ids::DeviceId, proto::clean_name};

pub const MAGIC: &[u8; 6] = b"RMESH1";
pub const MAX_BEACON: usize = 512;
/// Devices kept in the table of nearby devices at most. A device already listed is always updated;
/// a new one waits for a free place (entries expire after their time to live), so a flood of
/// made-up beacons cannot grow the table without limit or push out devices already seen.
pub const MAX_NEARBY: usize = 256;
pub const LAN_GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 72, 22);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Beacon {
    pub device_id: String,
    pub name: String,
    /// TCP port of the sender's sync listener.
    pub port: u16,
    /// True while the sender has an open pairing invitation.
    pub pairing_open: bool,
}

pub fn encode(b: &Beacon) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    out.extend(postcard::to_stdvec(b).expect("beacons always serialise"));
    out
}

/// Decodes and validates a beacon; anything malformed, oversized or implausible is `None`.
pub fn decode(bytes: &[u8]) -> Option<Beacon> {
    if bytes.len() > MAX_BEACON || !bytes.starts_with(MAGIC) {
        return None;
    }
    let b: Beacon = postcard::from_bytes(&bytes[MAGIC.len()..]).ok()?;
    let id = DeviceId::parse(&b.device_id)?;
    if b.port == 0 {
        return None;
    }
    Some(Beacon {
        device_id: id.as_str().to_string(),
        name: clean_name(&b.name),
        ..b
    })
}

/// A device seen on the network.
#[derive(Clone, Debug, Serialize)]
pub struct Nearby {
    pub device_id: DeviceId,
    pub name: String,
    pub addr: SocketAddr,
    pub pairing_open: bool,
    pub last_seen_ms: i64,
}

/// Devices seen recently, keyed by device id.
#[derive(Debug, Default)]
pub struct NearbyTable {
    entries: HashMap<DeviceId, Nearby>,
    ttl_ms: i64,
}

impl NearbyTable {
    pub fn new(ttl_ms: i64) -> Self {
        NearbyTable {
            entries: HashMap::new(),
            ttl_ms,
        }
    }

    /// Records a beacon that arrived from `from`. The address used is the sender's IP with the port the
    /// beacon names; a beacon cannot point at another host. Returns the device id when accepted.
    pub fn observe(&mut self, beacon: &Beacon, from: SocketAddr, now_ms: i64, me: &DeviceId) -> Option<DeviceId> {
        let id = DeviceId::parse(&beacon.device_id)?;
        if &id == me {
            return None;
        }
        let addr = SocketAddr::new(from.ip(), beacon.port);
        if !self.entries.contains_key(&id) && self.entries.len() >= MAX_NEARBY {
            self.expire(now_ms);
            if self.entries.len() >= MAX_NEARBY {
                return None;
            }
        }
        self.entries.insert(
            id.clone(),
            Nearby {
                device_id: id.clone(),
                name: beacon.name.clone(),
                addr,
                pairing_open: beacon.pairing_open,
                last_seen_ms: now_ms,
            },
        );
        Some(id)
    }

    pub fn expire(&mut self, now_ms: i64) {
        let ttl = self.ttl_ms;
        self.entries.retain(|_, n| now_ms - n.last_seen_ms < ttl);
    }

    pub fn get(&self, id: &DeviceId) -> Option<&Nearby> {
        self.entries.get(id)
    }

    pub fn list(&self) -> Vec<Nearby> {
        let mut v: Vec<Nearby> = self.entries.values().cloned().collect();
        v.sort_by(|a, b| a.name.cmp(&b.name).then(a.device_id.cmp(&b.device_id)));
        v
    }
}

/// In-process beacon hub for tests: every endpoint receives what the others send.
/// A datagram and the address it came from.
type Datagram = (Vec<u8>, SocketAddr);
/// Every endpoint of the hub: its address and where its datagrams go.
type Endpoints = Vec<(SocketAddr, mpsc::UnboundedSender<Datagram>)>;

#[derive(Clone, Default)]
pub struct MemoryHub {
    endpoints: Arc<std::sync::Mutex<Endpoints>>,
}

pub struct MemoryEndpoint {
    hub: MemoryHub,
    addr: SocketAddr,
    rx: Mutex<mpsc::UnboundedReceiver<(Vec<u8>, SocketAddr)>>,
}

impl MemoryHub {
    pub fn endpoint(&self, addr: SocketAddr) -> MemoryEndpoint {
        let (tx, rx) = mpsc::unbounded_channel();
        self.endpoints.lock().expect("hub lock").push((addr, tx));
        MemoryEndpoint {
            hub: self.clone(),
            addr,
            rx: Mutex::new(rx),
        }
    }
}

pub enum Transport {
    Loopback {
        socket: UdpSocket,
        targets: Vec<SocketAddr>,
    },
    Lan {
        socket: UdpSocket,
        group: SocketAddrV4,
    },
    Memory(MemoryEndpoint),
}

impl Transport {
    /// Binds `127.0.0.1:port` and sends to the other ports in `ports` on 127.0.0.1.
    pub async fn loopback(port: u16, ports: &[u16]) -> std::io::Result<Transport> {
        let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)).await?;
        let targets = ports
            .iter()
            .filter(|p| **p != port)
            .map(|p| SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, *p)))
            .collect();
        Ok(Transport::Loopback { socket, targets })
    }

    /// Multicast on the local network. Untested on the build machine (see the module comment).
    pub async fn lan(port: u16) -> std::io::Result<Transport> {
        let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port)).await?;
        socket.join_multicast_v4(LAN_GROUP, Ipv4Addr::UNSPECIFIED)?;
        socket.set_multicast_ttl_v4(1)?;
        socket.set_multicast_loop_v4(false)?;
        Ok(Transport::Lan {
            socket,
            group: SocketAddrV4::new(LAN_GROUP, port),
        })
    }

    pub async fn send(&self, data: &[u8]) -> std::io::Result<()> {
        match self {
            Transport::Loopback { socket, targets } => {
                for t in targets {
                    // A port with nobody listening is normal; ignore per-target errors.
                    let _ = socket.send_to(data, t).await;
                }
                Ok(())
            }
            Transport::Lan { socket, group } => socket.send_to(data, *group).await.map(|_| ()),
            Transport::Memory(ep) => {
                let eps = ep.hub.endpoints.lock().expect("hub lock").clone();
                for (addr, tx) in eps {
                    if addr != ep.addr {
                        let _ = tx.send((data.to_vec(), ep.addr));
                    }
                }
                Ok(())
            }
        }
    }

    /// Receives one datagram. Loopback mode drops anything that did not come from a loopback address.
    pub async fn recv(&self, buf: &mut [u8]) -> std::io::Result<(usize, SocketAddr)> {
        match self {
            Transport::Loopback { socket, .. } => loop {
                let (n, from) = socket.recv_from(buf).await?;
                if from.ip().is_loopback() {
                    return Ok((n, from));
                }
            },
            Transport::Lan { socket, .. } => socket.recv_from(buf).await,
            Transport::Memory(ep) => {
                let (data, from) = ep.rx.lock().await.recv().await.ok_or(std::io::ErrorKind::BrokenPipe)?;
                let n = data.len().min(buf.len());
                buf[..n].copy_from_slice(&data[..n]);
                Ok((n, from))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::PublicKey;

    fn beacon(seed: u8, port: u16) -> Beacon {
        Beacon {
            device_id: PublicKey([seed; 32]).device_id().to_string(),
            name: format!("dev{seed}"),
            port,
            pairing_open: false,
        }
    }

    #[test]
    fn beacons_round_trip_and_bad_ones_are_dropped() {
        let b = beacon(1, 47223);
        assert_eq!(decode(&encode(&b)), Some(b.clone()));
        assert_eq!(decode(b"XMESH1garbage"), None);
        assert_eq!(decode(&[MAGIC.as_slice(), &[0xff; 20]].concat()), None);
        assert_eq!(decode(&encode(&Beacon { port: 0, ..b.clone() })), None);
        assert_eq!(
            decode(&encode(&Beacon {
                device_id: "nope".into(),
                ..b.clone()
            })),
            None
        );
        let mut big = encode(&b);
        big.resize(MAX_BEACON + 1, 0);
        assert_eq!(decode(&big), None);
        let named = decode(&encode(&Beacon {
            name: "evil\u{1b}[2J name".into(),
            ..b
        }))
        .unwrap();
        assert_eq!(named.name, "evil[2J name");
    }

    #[test]
    fn table_uses_sender_ip_ignores_self_and_expires() {
        let me = PublicKey([9; 32]).device_id();
        let mut t = NearbyTable::new(15_000);
        let from: SocketAddr = "127.0.0.1:50000".parse().unwrap();
        let id = t.observe(&beacon(1, 47224), from, 1_000, &me).unwrap();
        assert_eq!(t.get(&id).unwrap().addr, "127.0.0.1:47224".parse().unwrap());
        let own = Beacon {
            device_id: me.to_string(),
            ..beacon(9, 1)
        };
        assert_eq!(t.observe(&own, from, 1_000, &me), None);
        t.expire(15_999);
        assert_eq!(t.list().len(), 1);
        t.expire(16_000);
        assert!(t.list().is_empty());
    }

    /// A flood of beacons with made-up device ids keeps the table at its limit, and a device that
    /// was there before the flood stays listed and updated.
    #[test]
    fn a_flood_of_beacons_does_not_grow_the_table_without_limit() {
        let me = PublicKey([9; 32]).device_id();
        let mut t = NearbyTable::new(15_000);
        let from: SocketAddr = "127.0.0.1:50000".parse().unwrap();
        let known = t.observe(&beacon(1, 47224), from, 1_000, &me).unwrap();
        for i in 0..10_000u32 {
            let mut key = [7u8; 32];
            key[..4].copy_from_slice(&i.to_le_bytes());
            let fake = Beacon {
                device_id: PublicKey(key).device_id().to_string(),
                name: format!("fake{i}"),
                port: 40000,
                pairing_open: true,
            };
            t.observe(&fake, from, 2_000, &me);
        }
        assert!(t.list().len() <= MAX_NEARBY, "{} entries", t.list().len());
        assert!(t.observe(&beacon(1, 47225), from, 3_000, &me).is_some());
        assert_eq!(t.get(&known).unwrap().addr.port(), 47225);
        // Once the flood's entries expire, new devices get in again.
        assert!(t.observe(&beacon(2, 47226), from, 20_000, &me).is_some());
    }

    #[tokio::test]
    async fn memory_hub_delivers_to_others_only() {
        let hub = MemoryHub::default();
        let a = Transport::Memory(hub.endpoint("10.0.0.1:1".parse().unwrap()));
        let b = Transport::Memory(hub.endpoint("10.0.0.2:1".parse().unwrap()));
        a.send(b"hello").await.unwrap();
        let mut buf = [0u8; 16];
        let (n, from) = b.recv(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"hello");
        assert_eq!(from, "10.0.0.1:1".parse().unwrap());
    }
}
