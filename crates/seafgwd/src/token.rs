//! Seafile API tokens for users.
//!
//! In production the gateway asks the seahub plugin (`seahub-plugin/
//! seafgw_token`) to issue a device token for a user. The request uses a
//! TLS client certificate; nginx in front of seahub checks it and passes
//! its fingerprint to the plugin. Tokens are kept in memory only: the
//! plugin returns the same device token for the same user and gateway, so a
//! restart does not create new devices.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use reqwest::blocking::Client;
use serde::Deserialize;

use crate::config::{Config, Token};

pub trait TokenProvider: Send + Sync {
    /// Returns an API token for `email`.
    fn token(&self, email: &str) -> Result<String>;
}

pub struct StaticTokens(HashMap<String, String>);

impl TokenProvider for StaticTokens {
    fn token(&self, email: &str) -> Result<String> {
        self.0.get(email).cloned().ok_or_else(|| anyhow!("no static token for {email}"))
    }
}

pub struct Delegated {
    http: Client,
    url: String,
}

#[derive(Deserialize)]
struct TokenResp {
    token: String,
}

impl TokenProvider for Delegated {
    fn token(&self, email: &str) -> Result<String> {
        let r = self
            .http
            .post(&self.url)
            .json(&serde_json::json!({
                "username": email,
                "client_version": concat!("seafgw-", env!("CARGO_PKG_VERSION")),
            }))
            .send()
            .context("token request")?;
        let status = r.status();
        if !status.is_success() {
            let body = r.text().unwrap_or_default();
            bail!("token request for {email}: HTTP {status}: {}", body.chars().take(200).collect::<String>());
        }
        Ok(r.json::<TokenResp>()?.token)
    }
}

pub fn provider(cfg: &Config) -> Result<Box<dyn TokenProvider>> {
    match &cfg.token {
        Token::Static { file } => {
            let text = std::fs::read_to_string(file).with_context(|| format!("read {}", file.display()))?;
            let map: HashMap<String, String> = toml::from_str(&text)?;
            Ok(Box::new(StaticTokens(map)))
        }
        Token::Delegated { endpoint, url, client_cert, client_key, ca } => {
            let mut pem = std::fs::read(client_cert).with_context(|| format!("read {}", client_cert.display()))?;
            pem.push(b'\n');
            pem.extend(std::fs::read(client_key).with_context(|| format!("read {}", client_key.display()))?);
            let id = reqwest::Identity::from_pem(&pem).context("client certificate")?;
            let mut b = Client::builder()
                .identity(id)
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(30))
                .user_agent(concat!("seafgwd/", env!("CARGO_PKG_VERSION")));
            if let Some(ca) = ca {
                let c = std::fs::read(ca).with_context(|| format!("read {}", ca.display()))?;
                b = b.add_root_certificate(reqwest::Certificate::from_pem(&c)?);
            }
            Ok(Box::new(Delegated {
                http: b.build()?,
                url: url.clone().unwrap_or_else(|| format!("{}{}", cfg.server.url.trim_end_matches('/'), endpoint)),
            }))
        }
    }
}
