//! Client for a running device's HTTP API, used by the CLI and by the end-to-end tests.

use std::{net::SocketAddr, time::Duration};

use anyhow::{Context, Result, anyhow};
use serde::{Serialize, de::DeserializeOwned};

use crate::{api::ApiErrorBody, config::Home};

pub struct Client {
    base: String,
    token: String,
    agent: ureq::Agent,
}

impl Client {
    pub fn new(addr: SocketAddr, token: String) -> Client {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(60)))
            .build()
            .into();
        Client {
            base: format!("http://{addr}"),
            token,
            agent,
        }
    }

    /// Reads the UI address from the home's configuration and the token from `api.token`.
    pub fn from_home(home: &Home) -> Result<Client> {
        let cfg = home.load_config()?;
        Ok(Client::new(cfg.ui, home.load_token()?))
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    /// The URL that opens the web UI with the token in the fragment (never sent to the server).
    pub fn ui_url(&self) -> String {
        format!("{}/#token={}", self.base, self.token)
    }

    fn finish<T: DeserializeOwned>(
        &self,
        what: &str,
        res: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    ) -> Result<T> {
        let mut res = res.map_err(|e| match e {
            ureq::Error::Io(io) if io.kind() == std::io::ErrorKind::ConnectionRefused => {
                anyhow!(
                    "no device is running at {} (start it with `ronin-mesh daemon`)",
                    self.base
                )
            }
            other => anyhow!("{what}: {other}"),
        })?;
        let status = res.status();
        let text = res
            .body_mut()
            .read_to_string()
            .with_context(|| format!("{what}: reading the response"))?;
        if !status.is_success() {
            let msg = serde_json::from_str::<ApiErrorBody>(&text)
                .map(|b| b.error)
                .unwrap_or(text);
            return Err(anyhow!("{what}: {msg} (HTTP {})", status.as_u16()));
        }
        serde_json::from_str(&text).with_context(|| format!("{what}: unexpected response"))
    }

    pub fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let res = self
            .agent
            .get(&format!("{}{path}", self.base))
            .header("Authorization", &format!("Bearer {}", self.token))
            .call();
        self.finish(&format!("GET {path}"), res)
    }

    pub fn post<B: Serialize, T: DeserializeOwned>(&self, path: &str, body: &B) -> Result<T> {
        let res = self
            .agent
            .post(&format!("{}{path}", self.base))
            .header("Authorization", &format!("Bearer {}", self.token))
            .send_json(body);
        self.finish(&format!("POST {path}"), res)
    }
}
