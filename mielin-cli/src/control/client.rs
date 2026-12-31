//! HTTP client for the control-plane API
//!
//! Uses `oxihttp-client` to speak with the `ControlServer` started by `mielinctl daemon`.

use super::dto::{
    AgentInfo, DeployResponse, HealthResponse, MeshStatusResponse, MigrateRequest, MigrateResponse,
    PeerInfo,
};
use super::CONTROL_HEADER;
use crate::error::DaemonRefusal;
use anyhow::{Context, Result};
use axum::http::Method;
use oxihttp_client::{Client, HttpsClient};
use std::net::SocketAddr;
use uuid::Uuid;

/// Typed HTTP client for the MielinOS control-plane REST API.
pub struct ControlClient {
    http: HttpsClient,
    base_url: String,
}

impl ControlClient {
    /// Create a new client pointing at `base_url` (e.g. `"http://127.0.0.1:8081"`).
    pub fn new(base_url: &str) -> Self {
        let http = Client::builder()
            .with_webpki_roots()
            // Accept invalid certs for local daemon (self-signed)
            .danger_accept_invalid_certs(true)
            .build_https()
            .expect("oxihttp-client build should not fail");
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
        }
    }

    /// `GET /api/v1/health`
    pub async fn health(&self) -> Result<HealthResponse> {
        let resp = self
            .http
            .get(&format!("{}/api/v1/health", self.base_url))
            .context("health request build failed")?
            .send()
            .await
            .context("health request failed")?;
        resp.error_for_status()
            .context("health endpoint returned error status")?
            .body_json()
            .await
            .context("failed to deserialize health response")
    }

    /// `GET /api/v1/mesh/status`
    pub async fn mesh_status(&self) -> Result<MeshStatusResponse> {
        let resp = self
            .http
            .get(&format!("{}/api/v1/mesh/status", self.base_url))
            .context("mesh/status request build failed")?
            .send()
            .await
            .context("mesh/status request failed")?;
        resp.error_for_status()
            .context("mesh/status endpoint returned error status")?
            .body_json()
            .await
            .context("failed to deserialize mesh status response")
    }

    /// `GET /api/v1/mesh/peers`
    pub async fn mesh_peers(&self) -> Result<Vec<PeerInfo>> {
        let resp = self
            .http
            .get(&format!("{}/api/v1/mesh/peers", self.base_url))
            .context("mesh/peers request build failed")?
            .send()
            .await
            .context("mesh/peers request failed")?;
        resp.error_for_status()
            .context("mesh/peers endpoint returned error status")?
            .body_json()
            .await
            .context("failed to deserialize peers response")
    }

    /// `GET /api/v1/agents`
    pub async fn agents(&self) -> Result<Vec<AgentInfo>> {
        parse(&self.call(Method::GET, "agents", None).await?)
    }

    /// `GET /api/v1/agents/{id}`
    pub async fn agent(&self, id: Uuid) -> Result<AgentInfo> {
        let path = format!("agents/{id}");
        parse(&self.call(Method::GET, &path, None).await?)
    }

    /// `POST /api/v1/agents`
    pub async fn deploy(&self, module: Vec<u8>) -> Result<DeployResponse> {
        let body = Some(("application/wasm", module));
        parse(&self.call(Method::POST, "agents", body).await?)
    }

    /// `POST /api/v1/agents/{id}/migrate`
    pub async fn migrate(&self, id: Uuid, target: SocketAddr) -> Result<MigrateResponse> {
        let path = format!("agents/{id}/migrate");
        let body = serde_json::to_vec(&MigrateRequest { target })?;
        let body = Some(("application/json", body));
        parse(&self.call(Method::POST, &path, body).await?)
    }

    /// `POST /api/v1/agents/{id}/pause`
    pub async fn pause(&self, id: Uuid) -> Result<()> {
        let path = format!("agents/{id}/pause");
        self.call(Method::POST, &path, None).await.map(drop)
    }

    /// `POST /api/v1/agents/{id}/resume`
    pub async fn resume(&self, id: Uuid) -> Result<()> {
        let path = format!("agents/{id}/resume");
        self.call(Method::POST, &path, None).await.map(drop)
    }

    /// `DELETE /api/v1/agents/{id}`
    pub async fn stop(&self, id: Uuid) -> Result<()> {
        let path = format!("agents/{id}");
        self.call(Method::DELETE, &path, None).await.map(drop)
    }

    /// Send a request and return the answer's body. Error statuses become errors carrying
    /// the daemon's reason.
    async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<(&str, Vec<u8>)>,
    ) -> Result<String> {
        let url = format!("{}/api/v1/{path}", self.base_url);
        let mut request = match method {
            Method::GET => self.http.get(&url),
            Method::DELETE => self.http.delete(&url),
            _ => self.http.post(&url),
        }
        .and_then(|r| r.header(CONTROL_HEADER, "1"))
        .context("invalid daemon address")?;
        if let Some((content_type, body)) = body {
            request = request.header("content-type", content_type)?.body(body);
        }
        let response = request.send().await.context("cannot reach the daemon")?;
        let status = response.status();
        let body = response
            .body_text()
            .await
            .context("the daemon closed the connection")?;
        if !status.is_success() {
            let reason = if body.is_empty() {
                status.to_string()
            } else {
                body
            };
            return Err(DaemonRefusal(reason).into());
        }
        Ok(body)
    }
}

fn parse<T: serde::de::DeserializeOwned>(body: &str) -> Result<T> {
    serde_json::from_str(body).context("unexpected answer from the daemon")
}
