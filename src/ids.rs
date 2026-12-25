//! Device identity: the long-term Noise static key pair and the identifiers derived from it.
//!
//! * `PublicKey`: the X25519 static public key a device proves in every Noise handshake.
//! * `DeviceId`: 24 base32 characters of BLAKE3(public key), shown to people.
//! * `ShortId`: the first 8 bytes of the same hash, used inside version vectors.

use std::{fmt, fs, path::Path};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::util::{hex, unhex};

/// The Noise protocol every connection uses.
pub const NOISE_PARAMS: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";

/// An X25519 static public key.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PublicKey(pub [u8; 32]);

/// Short numeric device identifier used in version vectors.
pub type ShortId = u64;

/// Human-facing device identifier: 24 base32 characters (120 bits of BLAKE3 of the public key).
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DeviceId(String);

impl PublicKey {
    pub fn from_slice(bytes: &[u8]) -> Option<PublicKey> {
        Some(PublicKey(bytes.try_into().ok()?))
    }

    fn digest(&self) -> [u8; 32] {
        *blake3::Hasher::new_derive_key("ronin-mesh v1 device id")
            .update(&self.0)
            .finalize()
            .as_bytes()
    }

    pub fn device_id(&self) -> DeviceId {
        DeviceId(data_encoding::BASE32_NOPAD.encode(&self.digest()[..15]))
    }

    pub fn short_id(&self) -> ShortId {
        let d = self.digest();
        u64::from_be_bytes(d[..8].try_into().expect("8 bytes"))
    }
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PublicKey({})", hex(&self.0[..6]))
    }
}

impl DeviceId {
    /// Parses a device id typed by a person: case-insensitive, dashes and spaces ignored.
    pub fn parse(input: &str) -> Option<DeviceId> {
        let s: String = input
            .chars()
            .filter(|c| !matches!(c, '-' | ' '))
            .map(|c| c.to_ascii_uppercase())
            .collect();
        if s.len() != 24 || !s.chars().all(|c| c.is_ascii_uppercase() || ('2'..='7').contains(&c)) {
            return None;
        }
        Some(DeviceId(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Grouped form for display: `ABCDEF-GHIJKL-MNOPQR-STUVWX`.
    pub fn grouped(&self) -> String {
        self.0
            .as_bytes()
            .chunks(6)
            .map(|c| std::str::from_utf8(c).unwrap_or(""))
            .collect::<Vec<_>>()
            .join("-")
    }

    /// The first seven characters, used in conflict-copy names.
    pub fn tag(&self) -> &str {
        &self.0[..7]
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DeviceId({})", self.0)
    }
}

/// The seven-character tag of a device, from its short id (equal to `DeviceId::tag`).
pub fn short_tag(id: ShortId) -> String {
    data_encoding::BASE32_NOPAD.encode(&id.to_be_bytes())[..7].to_string()
}

/// A device's long-term static key pair.
pub struct Identity {
    private: [u8; 32],
    public: PublicKey,
}

impl Identity {
    /// Generates a fresh key pair with snow's key generation.
    pub fn generate() -> Result<Identity> {
        let builder = snow::Builder::new(NOISE_PARAMS.parse()?);
        let kp = builder.generate_keypair()?;
        let private: [u8; 32] = kp
            .private
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("bad key length"))?;
        let public = PublicKey::from_slice(&kp.public).ok_or_else(|| anyhow!("bad key length"))?;
        Ok(Identity { private, public })
    }

    pub fn public(&self) -> PublicKey {
        self.public
    }

    pub fn private_bytes(&self) -> &[u8; 32] {
        &self.private
    }

    pub fn device_id(&self) -> DeviceId {
        self.public.device_id()
    }

    pub fn short_id(&self) -> ShortId {
        self.public.short_id()
    }

    /// Writes the key pair to `path`, refusing to replace an existing identity.
    pub fn save_new(&self, path: &Path) -> Result<()> {
        if path.exists() {
            bail!(
                "{} already exists; refusing to replace a device identity",
                path.display()
            );
        }
        let text = format!(
            "# Ronin Mesh device identity. Anyone with this file can act as this device.\nprivate = {}\npublic = {}\n",
            hex(&self.private),
            hex(&self.public.0)
        );
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
        fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))?;
        Ok(())
    }

    /// Loads a key pair and checks that the public key really belongs to the private key.
    pub fn load(path: &Path) -> Result<Identity> {
        let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let mut private = None;
        let mut public = None;
        for line in text.lines() {
            let line = line.trim();
            if let Some(v) = line.strip_prefix("private = ") {
                private = unhex::<32>(v);
            } else if let Some(v) = line.strip_prefix("public = ") {
                public = unhex::<32>(v).map(PublicKey);
            }
        }
        let (private, public) = match (private, public) {
            (Some(a), Some(b)) => (a, b),
            _ => bail!("{} is not a valid identity file", path.display()),
        };
        let derived = derive_public(&private)?;
        if derived != public {
            bail!("{}: the public key does not match the private key", path.display());
        }
        Ok(Identity { private, public })
    }
}

/// Derives the public key of a private key by running an in-memory Noise handshake against it and
/// reading the static key the other side learns. Uses snow only; no curve arithmetic here.
fn derive_public(private: &[u8; 32]) -> Result<PublicKey> {
    let params: snow::params::NoiseParams = NOISE_PARAMS.parse()?;
    let other = snow::Builder::new(params.clone()).generate_keypair()?;
    let mut init = snow::Builder::new(params.clone())
        .local_private_key(private)?
        .build_initiator()?;
    let mut resp = snow::Builder::new(params)
        .local_private_key(&other.private)?
        .build_responder()?;
    let mut buf = vec![0u8; 1024];
    let mut payload = vec![0u8; 1024];
    let n = init.write_message(&[], &mut buf)?;
    resp.read_message(&buf[..n], &mut payload)?;
    let n = resp.write_message(&[], &mut buf)?;
    init.read_message(&buf[..n], &mut payload)?;
    let n = init.write_message(&[], &mut buf)?;
    resp.read_message(&buf[..n], &mut payload)?;
    let rs = resp
        .get_remote_static()
        .ok_or_else(|| anyhow!("no remote static key"))?;
    PublicKey::from_slice(rs).ok_or_else(|| anyhow!("bad key length"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_stable_and_parse_back() {
        let pk = PublicKey([7u8; 32]);
        let id = pk.device_id();
        assert_eq!(id.as_str().len(), 24);
        assert_eq!(DeviceId::parse(&id.grouped().to_lowercase()), Some(id.clone()));
        assert_eq!(short_tag(pk.short_id()), id.tag());
        assert_eq!(DeviceId::parse("not-an-id"), None);
        assert_eq!(DeviceId::parse("AAAAAAAAAAAAAAAAAAAAAAA1"), None, "1 is not base32");
    }

    #[test]
    fn derive_public_matches_generated_key() {
        let id = Identity::generate().unwrap();
        assert_eq!(derive_public(id.private_bytes()).unwrap(), id.public());
    }
}
