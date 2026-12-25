//! The device's home directory and its `config.toml`.

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Default ports, inside the block this project uses (47220-47229).
pub const DEFAULT_UI: &str = "127.0.0.1:47220";
pub const DEFAULT_LISTEN: &str = "127.0.0.1:47223";
pub const DEFAULT_DISCOVERY_PORT: u16 = 47226;
pub const DEFAULT_DISCOVERY_PORTS: [u16; 3] = [47226, 47227, 47228];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum DiscoveryMode {
    /// UDP unicast between the listed ports on 127.0.0.1 (never leaves the machine).
    Loopback,
    /// UDP multicast on the local network (untested on the build machine).
    Lan,
    Off,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryConfig {
    pub mode: DiscoveryMode,
    /// This device's beacon port.
    pub port: u16,
    /// Loopback mode: the beacon ports of the other devices on this machine.
    #[serde(default)]
    pub ports: Vec<u16>,
    #[serde(default = "default_interval")]
    pub interval_secs: u64,
}

fn default_interval() -> u64 {
    2
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        DiscoveryConfig {
            mode: DiscoveryMode::Loopback,
            port: DEFAULT_DISCOVERY_PORT,
            ports: DEFAULT_DISCOVERY_PORTS.to_vec(),
            interval_secs: default_interval(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitsConfig {
    /// Default upload limit per peer in bytes per second; 0 is unlimited.
    #[serde(default)]
    pub upload_bytes_per_sec: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    pub name: String,
    /// Address of the sync listener (TCP). Loopback by default: other machines can reach this device
    /// only after it is changed on purpose.
    pub listen: SocketAddr,
    /// Address of the HTTP API and web UI. Must be a loopback address.
    pub ui: SocketAddr,
    #[serde(default)]
    pub discovery: DiscoveryConfig,
    #[serde(default)]
    pub limits: LimitsConfig,
}

impl Config {
    pub fn validate(&self) -> Result<()> {
        if !self.ui.ip().is_loopback() {
            bail!(
                "ui = {} is refused: the API and web UI only listen on a loopback address",
                self.ui
            );
        }
        if self.name.trim().is_empty() || self.name.len() > crate::proto::MAX_NAME {
            bail!("name must be 1 to {} bytes", crate::proto::MAX_NAME);
        }
        if self.discovery.interval_secs == 0 {
            bail!("discovery.interval_secs must be at least 1");
        }
        Ok(())
    }
}

/// Paths inside a device's home directory.
#[derive(Clone, Debug)]
pub struct Home {
    pub dir: PathBuf,
}

impl Home {
    /// `--home`, else `RONIN_MESH_HOME`, else the platform's local data directory.
    pub fn resolve(arg: Option<&Path>) -> Result<Home> {
        if let Some(p) = arg {
            return Ok(Home { dir: absolute(p)? });
        }
        if let Ok(p) = std::env::var("RONIN_MESH_HOME")
            && !p.is_empty()
        {
            return Ok(Home {
                dir: absolute(Path::new(&p))?,
            });
        }
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("XDG_DATA_HOME").map(PathBuf::from))
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share")))
            .context("no home directory: pass --home or set RONIN_MESH_HOME")?;
        Ok(Home {
            dir: base.join("RoninMesh"),
        })
    }

    pub fn config_path(&self) -> PathBuf {
        self.dir.join("config.toml")
    }
    pub fn identity_path(&self) -> PathBuf {
        self.dir.join("identity.key")
    }
    pub fn db_path(&self) -> PathBuf {
        self.dir.join("mesh.db")
    }
    pub fn token_path(&self) -> PathBuf {
        self.dir.join("api.token")
    }

    pub fn load_config(&self) -> Result<Config> {
        let path = self.config_path();
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {} (run `ronin-mesh init` first)", path.display()))?;
        let cfg: Config = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn save_config(&self, cfg: &Config) -> Result<()> {
        cfg.validate()?;
        let text = format!("# Ronin Mesh device configuration\n{}", toml::to_string_pretty(cfg)?);
        let tmp = self.dir.join("config.toml.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, self.config_path())?;
        Ok(())
    }

    pub fn load_token(&self) -> Result<String> {
        let t = std::fs::read_to_string(self.token_path())
            .with_context(|| format!("reading {}", self.token_path().display()))?;
        Ok(t.trim().to_string())
    }
}

fn absolute(p: &Path) -> Result<PathBuf> {
    if p.is_absolute() {
        Ok(p.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(p))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        Config {
            name: "laptop".into(),
            listen: DEFAULT_LISTEN.parse().unwrap(),
            ui: DEFAULT_UI.parse().unwrap(),
            discovery: DiscoveryConfig::default(),
            limits: LimitsConfig::default(),
        }
    }

    #[test]
    fn config_round_trips_through_toml() {
        let c = cfg();
        let text = toml::to_string_pretty(&c).unwrap();
        assert_eq!(toml::from_str::<Config>(&text).unwrap(), c);
        assert!(text.contains("mode = \"loopback\""));
    }

    #[test]
    fn ui_must_stay_on_loopback() {
        let mut c = cfg();
        c.ui = "0.0.0.0:47220".parse().unwrap();
        assert!(c.validate().is_err());
        c.ui = "192.168.1.10:47220".parse().unwrap();
        assert!(c.validate().is_err());
        c.ui = "[::1]:47220".parse().unwrap();
        assert!(c.validate().is_ok());
    }

    #[test]
    fn minimal_file_gets_defaults() {
        let c: Config = toml::from_str("name = \"x\"\nlisten = \"127.0.0.1:1\"\nui = \"127.0.0.1:2\"\n").unwrap();
        assert_eq!(c.discovery.mode, DiscoveryMode::Loopback);
        assert_eq!(c.limits.upload_bytes_per_sec, 0);
    }
}
