//! Axum HTTP control-plane server
//!
//! Exposes the mesh service state over a REST API consumed by the CLI client
//! and any other tooling that speaks HTTP.

use super::dto::{
    AgentInfo, DeployResponse, HealthResponse, MeshStatusResponse, MigrateRequest, MigrateResponse,
    MigrationStats, PeerInfo,
};
use super::CONTROL_HEADER;
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{header, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use mielin_mesh_core::service::MeshService;
use mielin_wasm::live::{AgentInfo as LiveAgentInfo, AgentNode, LiveError, MigrationOptions};
use std::{net::SocketAddr, sync::Arc};
use tracing::info;
use uuid::Uuid;

/// Largest module accepted for deployment.
const MAX_UPLOAD: usize = 32 << 20;

// ---------------------------------------------------------------------------
// Shared application state
// ---------------------------------------------------------------------------

/// Shared handle to the running mesh service, accessible from every handler.
#[derive(Clone)]
pub struct AppState {
    mesh: Arc<MeshService>,
    agents: AgentNode,
}

// ---------------------------------------------------------------------------
// Error helper
// ---------------------------------------------------------------------------

/// Internal error wrapper that converts to an HTTP 500 response.
struct ServiceError(anyhow::Error);

impl IntoResponse for ServiceError {
    fn into_response(self) -> Response {
        let body = format!("Internal service error: {}", self.0);
        (StatusCode::INTERNAL_SERVER_ERROR, body).into_response()
    }
}

impl<E: Into<anyhow::Error>> From<E> for ServiceError {
    fn from(e: E) -> Self {
        ServiceError(e.into())
    }
}

/// Agent operation error with a fitting HTTP status.
struct AgentError(LiveError);

impl From<LiveError> for AgentError {
    fn from(e: LiveError) -> Self {
        AgentError(e)
    }
}

impl IntoResponse for AgentError {
    fn into_response(self) -> Response {
        let status = match self.0 {
            LiveError::NotFound(_) => StatusCode::NOT_FOUND,
            LiveError::Busy(_) | LiveError::InDoubt(_) => StatusCode::CONFLICT,
            LiveError::Unsupported(_)
            | LiveError::Execution(_)
            | LiveError::Limit(_)
            | LiveError::InvalidState(_) => StatusCode::UNPROCESSABLE_ENTITY,
            LiveError::Security(_) | LiveError::Transport(_) | LiveError::Refused(_) => {
                StatusCode::BAD_GATEWAY
            }
        };
        (status, self.0.to_string()).into_response()
    }
}

/// Only let local tools change anything.
///
/// The API has no user authentication. Changes are therefore limited to loopback
/// listeners, and since a browser on the same machine can reach those too, they need a
/// header no web page may send cross-origin and a `Host` no foreign domain can have.
async fn guard_changes(State(local_only): State<bool>, request: Request, next: Next) -> Response {
    if matches!(*request.method(), Method::GET | Method::HEAD) {
        return next.run(request).await;
    }
    let refuse = |why: &'static str| (StatusCode::FORBIDDEN, why).into_response();
    if !local_only {
        return refuse("changes need a daemon with a loopback --control-listen address");
    }
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .or_else(|| request.uri().authority().map(|a| a.as_str()));
    let local_host = host.is_some_and(|host| {
        let name = host.rsplit_once(':').map_or(host, |(name, port)| {
            if port.bytes().all(|b| b.is_ascii_digit()) {
                name
            } else {
                host
            }
        });
        name.eq_ignore_ascii_case("localhost")
            || name
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    });
    if !local_host || !request.headers().contains_key(CONTROL_HEADER) {
        return refuse("not a local control client");
    }
    next.run(request).await
}

// ---------------------------------------------------------------------------
// ControlServer
// ---------------------------------------------------------------------------

/// Axum-based HTTP server exposing the mesh service over a REST API.
pub struct ControlServer {
    state: AppState,
}

impl ControlServer {
    /// Create a new control server for the given mesh service and agents.
    pub fn new(mesh: Arc<MeshService>, agents: AgentNode) -> Self {
        Self {
            state: AppState { mesh, agents },
        }
    }

    /// Build and return the router (useful for testing without binding).
    ///
    /// `allow_changes` must only be true if the listener is reachable from this machine
    /// alone.
    pub fn router(&self, allow_changes: bool) -> Router {
        Router::new()
            .route("/api/v1/health", get(health_handler))
            .route("/api/v1/mesh/status", get(mesh_status_handler))
            .route("/api/v1/mesh/peers", get(mesh_peers_handler))
            .route("/api/v1/mesh/nodes", get(mesh_nodes_handler))
            .route("/api/v1/agents", get(agents_handler).post(deploy_handler))
            .route(
                "/api/v1/agents/{id}",
                get(agent_handler).delete(stop_handler),
            )
            .route("/api/v1/agents/{id}/pause", post(pause_handler))
            .route("/api/v1/agents/{id}/resume", post(resume_handler))
            .route("/api/v1/agents/{id}/migrate", post(migrate_handler))
            .route("/api/v1/migrate/status", get(migrate_status_handler))
            .layer(DefaultBodyLimit::max(MAX_UPLOAD))
            .layer(middleware::from_fn_with_state(allow_changes, guard_changes))
            .with_state(self.state.clone())
    }

    /// Bind to `addr` and serve requests until the process is shut down.
    pub async fn serve(self, addr: SocketAddr) -> anyhow::Result<()> {
        info!("Control plane listening on http://{}", addr);
        let listener = tokio::net::TcpListener::bind(addr).await?;
        axum::serve(listener, self.router(addr.ip().is_loopback())).await?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// `GET /api/v1/health`
///
/// Returns a simple liveness probe together with the running node ID.
async fn health_handler(State(state): State<AppState>) -> Json<HealthResponse> {
    let node_id = state.mesh.node_id().to_string();
    Json(HealthResponse {
        ok: true,
        version: env!("CARGO_PKG_VERSION").to_string(),
        node_id,
    })
}

/// `GET /api/v1/mesh/status`
///
/// Returns gossip membership counts, DHT peer count, and local agent count.
/// Failing sub-calls fall back to 0 rather than surfacing an error, because
/// these are purely informational metrics.
async fn mesh_status_handler(State(state): State<AppState>) -> Json<MeshStatusResponse> {
    let (alive, suspect, dead) = state.mesh.get_member_stats().await.unwrap_or((0, 0, 0));

    let dht_peers = state.mesh.dht_peer_count().await;

    let local_agents =
        state.mesh.local_agent_count().await.unwrap_or(0) + state.agents.list().len();

    Json(MeshStatusResponse {
        alive,
        suspect,
        dead,
        dht_peers,
        local_agents,
    })
}

/// Convert a `MemberInfo` from the gossip layer into the wire DTO.
fn member_to_peer_info(m: mielin_mesh_core::gossip::MemberInfo) -> PeerInfo {
    let status_str = match m.status {
        mielin_mesh_core::gossip::HealthStatus::Alive => "alive",
        mielin_mesh_core::gossip::HealthStatus::Suspect => "suspect",
        mielin_mesh_core::gossip::HealthStatus::Dead => "dead",
    };

    let last_seen_secs = m
        .last_seen
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    PeerInfo {
        node_id: m.node_id.to_string(),
        status: status_str.to_string(),
        last_seen_secs,
    }
}

/// `GET /api/v1/mesh/peers`
///
/// Returns all alive gossip members as `PeerInfo` DTOs.
async fn mesh_peers_handler(
    State(state): State<AppState>,
) -> Result<Json<Vec<PeerInfo>>, ServiceError> {
    let members = state.mesh.get_alive_members().await?;
    let peers: Vec<PeerInfo> = members.into_iter().map(member_to_peer_info).collect();
    Ok(Json(peers))
}

/// `GET /api/v1/mesh/nodes`
///
/// Alias for `/api/v1/mesh/peers` — returns alive mesh members.
async fn mesh_nodes_handler(
    State(state): State<AppState>,
) -> Result<Json<Vec<PeerInfo>>, ServiceError> {
    let members = state.mesh.get_alive_members().await?;
    let peers: Vec<PeerInfo> = members.into_iter().map(member_to_peer_info).collect();
    Ok(Json(peers))
}

fn agent_dto(state: &AppState, agent: LiveAgentInfo) -> AgentInfo {
    AgentInfo {
        agent_id: agent.id.to_string(),
        node_id: state.mesh.node_id().to_string(),
        status: agent.status.to_string(),
        steps: agent.steps,
        memory_bytes: agent.memory_bytes,
        error: agent.error,
    }
}

/// `GET /api/v1/agents`
async fn agents_handler(State(state): State<AppState>) -> Json<Vec<AgentInfo>> {
    let agents = state.agents.list();
    Json(agents.into_iter().map(|a| agent_dto(&state, a)).collect())
}

/// `GET /api/v1/agents/{id}`
async fn agent_handler(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<AgentInfo>, AgentError> {
    let agent = state.agents.get(id)?;
    Ok(Json(agent_dto(&state, agent)))
}

/// `POST /api/v1/agents` with the WASM module as body
async fn deploy_handler(
    State(state): State<AppState>,
    module: Bytes,
) -> Result<Json<DeployResponse>, AgentError> {
    let id = state.agents.launch(module.to_vec()).await?;
    info!(agent = %id, "agent deployed");
    Ok(Json(DeployResponse {
        agent_id: id.to_string(),
    }))
}

/// `DELETE /api/v1/agents/{id}`
async fn stop_handler(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, AgentError> {
    state.agents.stop(id)?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/v1/agents/{id}/pause`
async fn pause_handler(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, AgentError> {
    state.agents.pause(id)?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/v1/agents/{id}/resume`
async fn resume_handler(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, AgentError> {
    state.agents.resume(id)?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/v1/agents/{id}/migrate`
///
/// Answers once the agent runs on the target, or has stayed here.
async fn migrate_handler(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(request): Json<MigrateRequest>,
) -> Result<Json<MigrateResponse>, AgentError> {
    let report = state
        .agents
        .migrate(id, request.target, MigrationOptions::default())
        .await?;
    Ok(Json(MigrateResponse {
        agent_id: id.to_string(),
        rounds: report.rounds,
        bytes_sent: report.bytes_sent,
        downtime_ms: report.downtime.as_secs_f64() * 1000.0,
        total_ms: report.total.as_secs_f64() * 1000.0,
    }))
}

/// `GET /api/v1/migrate/status`
///
/// Returns aggregate migration statistics from the coordinator.
async fn migrate_status_handler(
    State(state): State<AppState>,
) -> Result<Json<MigrationStats>, ServiceError> {
    let raw = state.mesh.get_migration_stats().await?;

    let live = state.agents.migration_totals();

    let dto = MigrationStats {
        total_migrations: raw.total_migrations as u64 + live.succeeded + live.failed,
        active_migrations: raw.active_migrations + live.active,
        successful: raw.successful_migrations as u64 + live.succeeded,
        failed: raw.failed_migrations as u64 + live.failed,
    };

    Ok(Json(dto))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use mielin_mesh_core::{service::MeshConfig, Node, NodeRole};
    use tower::ServiceExt;

    async fn status(local: bool, method: Method, headers: &[(&str, &str)]) -> StatusCode {
        let config = MeshConfig::default();
        let mesh = MeshService::new(Arc::new(Node::new(NodeRole::Edge)), config).expect("mesh");
        let agents = AgentNode::new(Default::default(), None).expect("node");
        let mut request = Request::builder()
            .method(method)
            .uri(format!("/api/v1/agents/{}", Uuid::nil()));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        ControlServer::new(Arc::new(mesh), agents)
            .router(local)
            .oneshot(request.body(Body::empty()).expect("request"))
            .await
            .expect("response")
            .status()
    }

    #[tokio::test]
    async fn only_local_clients_may_change_anything() {
        let marker = (CONTROL_HEADER, "1");
        // Past the guard the agent is simply unknown.
        for host in ["127.0.0.1:9000", "localhost:9000", "[::1]:9000", "[::1]"] {
            let headers = [("host", host), marker];
            assert_eq!(
                status(true, Method::DELETE, &headers).await,
                StatusCode::NOT_FOUND,
                "{host}"
            );
        }
        for (local, headers) in [
            (false, vec![("host", "127.0.0.1:9000"), marker]),
            (true, vec![("host", "127.0.0.1:9000")]),
            (true, vec![("host", "evil.example:9000"), marker]),
            (true, vec![("host", "127.0.0.1.evil.example"), marker]),
            (true, vec![marker]),
        ] {
            assert_eq!(
                status(local, Method::DELETE, &headers).await,
                StatusCode::FORBIDDEN,
                "{headers:?}"
            );
        }
        assert_eq!(status(false, Method::GET, &[]).await, StatusCode::NOT_FOUND);
    }
}
