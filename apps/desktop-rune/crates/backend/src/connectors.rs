//! How this app reaches its own server and paired ones. SSH has its own module.

use crate::catalog::Secrets;
use crate::connection::{Blocked, ConnectionEvents, Connector, Failure, Link, OnClose};
use crate::http;

/// Connects to the local HelmR shim attached by the launcher (`T3_URL`/`T3_TOKEN`).
pub struct OwnServer {
    pub url: String,
    pub token: String,
}

impl Connector for OwnServer {
    fn open(&mut self, on_close: OnClose, events: &mut ConnectionEvents) -> Result<Link, Failure> {
        http::open(&self.url, &self.token, Some("helmr-host"), on_close, events)
    }
}

/// A server someone paired with, by its address.
pub struct Paired {
    pub http_base: String,
    pub environment: String,
    pub secrets: Secrets,
}

impl Connector for Paired {
    fn open(&mut self, on_close: OnClose, events: &mut ConnectionEvents) -> Result<Link, Failure> {
        let token = self
            .secrets
            .read(&self.environment)
            .map_err(|error| {
                // A locked keyring opens later.
                Failure::transient("The saved bearer credential is unavailable.").with_detail(error)
            })?
            .ok_or_else(|| {
                let text = "The saved bearer credential is unavailable.";
                Failure::blocked(Blocked::Authentication, text)
            })?;
        http::open(&self.http_base, &token, Some(&self.environment), on_close, events)
    }
}

/// `T3_URL` and `T3_TOKEN`: a throwaway server for development.
pub fn attached_server() -> Option<(String, String)> {
    if !cfg!(debug_assertions) && std::env::var("HELMR_ACTIVE").as_deref() != Ok("1") {
        return None;
    }
    let url = std::env::var("T3_URL").ok()?;
    let token = std::env::var("T3_TOKEN").ok()?;
    let is_live = url::Url::parse(&url).ok()?.port_or_known_default() == Some(3773);
    if is_live {
        eprintln!("T3_URL names port 3773, where the real server runs. It is ignored.");
    }
    (!is_live).then(|| (url.trim_end_matches('/').to_owned(), token))
}
