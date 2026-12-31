//! Data Transfer Objects for the HTTP control plane API

use serde::{Deserialize, Serialize};

/// Response for the health endpoint
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthResponse {
    pub ok: bool,
    pub version: String,
    pub node_id: String,
}

/// Response for the mesh status endpoint
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshStatusResponse {
    pub alive: usize,
    pub suspect: usize,
    pub dead: usize,
    pub dht_peers: usize,
    pub local_agents: usize,
}

/// Peer information returned by the peers/nodes endpoints
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerInfo {
    pub node_id: String,
    pub status: String,
    pub last_seen_secs: u64,
}

/// Agent running on this node
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentInfo {
    pub agent_id: String,
    pub node_id: String,
    pub status: String,
    /// Steps run so far, on all nodes the agent has been on
    pub steps: u64,
    pub memory_bytes: usize,
    pub error: Option<String>,
}

/// Migration statistics response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MigrationStats {
    pub total_migrations: u64,
    pub active_migrations: usize,
    pub successful: u64,
    pub failed: u64,
}

/// Response after deploying an agent
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeployResponse {
    pub agent_id: String,
}

/// Request to migrate an agent to another node
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MigrateRequest {
    /// Address given to the target daemon as `--agent-listen`
    pub target: std::net::SocketAddr,
}

/// Outcome of a completed migration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MigrateResponse {
    pub agent_id: String,
    /// Copy rounds made while the agent kept running
    pub rounds: u32,
    pub bytes_sent: u64,
    pub downtime_ms: f64,
    pub total_ms: f64,
}
