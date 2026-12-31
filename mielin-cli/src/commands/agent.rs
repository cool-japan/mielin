//! Agent command handlers

use super::mesh::{daemon_base_url, resolve_daemon};
use crate::control::ControlClient;
use crate::output::{render_output, OutputFormat};
use crate::types::{AgentInfo, AgentList, LiveAgentList, OperationResult};
use anyhow::{Context, Result};
use clap::Subcommand;
use std::net::SocketAddr;
use uuid::Uuid;

#[derive(Subcommand)]
pub enum AgentCommands {
    /// List all agents
    #[command(alias = "ls")]
    List {
        /// Filter by state
        #[arg(short, long)]
        state: Option<String>,
        /// Filter by node
        #[arg(short, long)]
        node: Option<String>,
    },
    /// Deploy a new WASM agent
    #[command(alias = "dep")]
    Deploy {
        /// Path to WASM file
        wasm_path: String,
        /// Target node (optional, auto-selects if not specified)
        #[arg(short, long)]
        node: Option<String>,
    },
    /// Migrate an agent to another node
    #[command(aliases = ["mv", "move"])]
    Migrate {
        /// Agent ID
        agent_id: String,
        /// Agent address (HOST:PORT) of the target node, see `daemon --agent-listen`
        target_node: String,
    },
    /// Pause an agent after its current step
    Pause {
        /// Agent ID
        agent_id: String,
    },
    /// Resume a paused agent, or one whose migration outcome is in doubt
    Resume {
        /// Agent ID
        agent_id: String,
    },
    /// Stop an agent
    #[command(aliases = ["kill", "terminate"])]
    Stop {
        /// Agent ID
        agent_id: String,
    },
    /// Show agent details
    #[command(aliases = ["show", "details"])]
    Inspect {
        /// Agent ID
        agent_id: String,
    },
    /// View agent logs
    #[command(alias = "log")]
    Logs {
        /// Agent ID
        agent_id: String,
        /// Follow log output
        #[arg(short, long)]
        follow: bool,
        /// Number of lines to show
        #[arg(short = 'n', long, default_value = "100")]
        lines: usize,
    },
    /// Create a new agent from WASM module
    #[command(aliases = ["new", "add"])]
    Create {
        /// Path to WASM file
        wasm_path: String,
        /// Agent name
        #[arg(short, long)]
        name: String,
        /// Target node (optional, auto-selects if not specified)
        #[arg(short = 't', long)]
        node: Option<String>,
        /// Environment variables (KEY=VALUE)
        #[arg(short, long)]
        env: Vec<String>,
        /// Memory limit in MB
        #[arg(short, long, default_value = "256")]
        memory: u64,
        /// CPU shares (relative weight)
        #[arg(short, long, default_value = "1024")]
        cpu: u64,
    },
    /// Execute a command inside an agent
    #[command(aliases = ["run", "execute"])]
    Exec {
        /// Agent ID
        agent_id: String,
        /// Command to execute
        command: Vec<String>,
        /// Interactive mode
        #[arg(short, long)]
        interactive: bool,
        /// Allocate a TTY
        #[arg(short, long)]
        tty: bool,
    },
}

pub async fn handle_agent_command(
    action: AgentCommands,
    daemon: Option<String>,
    format: OutputFormat,
) -> Result<()> {
    if let Some(address) = resolve_daemon(daemon) {
        let client = ControlClient::new(&daemon_base_url(&address));
        if let Some(action) = run_on_daemon(action, &client, format).await? {
            return handle_offline(action, format);
        }
        return Ok(());
    }
    handle_offline(action, format)
}

fn parse_id(id: &str) -> Result<Uuid> {
    id.parse()
        .with_context(|| format!("invalid agent ID '{id}'"))
}

/// Carry out `action` through the daemon. Returns it if the daemon cannot do it.
async fn run_on_daemon(
    action: AgentCommands,
    client: &ControlClient,
    format: OutputFormat,
) -> Result<Option<AgentCommands>> {
    let (message, id) = match action {
        AgentCommands::List { state, node } => {
            let mut agents = client.agents().await?;
            agents.retain(|a| {
                state
                    .as_ref()
                    .is_none_or(|s| a.status.eq_ignore_ascii_case(s))
                    && node.as_ref().is_none_or(|n| a.node_id.starts_with(n))
            });
            println!("{}", render_output(&LiveAgentList { agents }, format)?);
            return Ok(None);
        }
        AgentCommands::Inspect { agent_id } => {
            let agents = vec![client.agent(parse_id(&agent_id)?).await?];
            println!("{}", render_output(&LiveAgentList { agents }, format)?);
            return Ok(None);
        }
        AgentCommands::Deploy { wasm_path, node } => {
            if node.is_some() {
                anyhow::bail!("--node is not supported; point --daemon at the wanted node");
            }
            let module =
                std::fs::read(&wasm_path).with_context(|| format!("cannot read {wasm_path}"))?;
            let id = client.deploy(module).await?.agent_id;
            (format!("Agent deployed from {wasm_path}"), id)
        }
        AgentCommands::Migrate {
            agent_id,
            target_node,
        } => {
            let target: SocketAddr = target_node
                .parse()
                .with_context(|| format!("target '{target_node}' is not an IP:PORT address"))?;
            let report = client.migrate(parse_id(&agent_id)?, target).await?;
            (
                format!(
                    "Agent now runs on {target}: {} bytes sent, paused for {:.1} ms, {:.1} ms in total",
                    report.bytes_sent, report.downtime_ms, report.total_ms
                ),
                agent_id,
            )
        }
        AgentCommands::Pause { agent_id } => {
            client.pause(parse_id(&agent_id)?).await?;
            ("Agent paused".to_string(), agent_id)
        }
        AgentCommands::Resume { agent_id } => {
            client.resume(parse_id(&agent_id)?).await?;
            ("Agent resumed".to_string(), agent_id)
        }
        AgentCommands::Stop { agent_id } => {
            client.stop(parse_id(&agent_id)?).await?;
            ("Agent stopped".to_string(), agent_id)
        }
        action @ (AgentCommands::Logs { .. }
        | AgentCommands::Create { .. }
        | AgentCommands::Exec { .. }) => return Ok(Some(action)),
    };
    let result = OperationResult {
        success: true,
        message,
        id: Some(id),
    };
    println!("{}", render_output(&result, format)?);
    Ok(None)
}

/// Commands without a daemon to talk to, and those no daemon supports yet.
fn handle_offline(action: AgentCommands, format: OutputFormat) -> Result<()> {
    match action {
        AgentCommands::List { state: _, node: _ } => {
            eprintln!("note: sample/mock data — give --daemon to list real agents");
            let data = mock_agent_list();
            println!("{}", render_output(&data, format)?);
        }
        AgentCommands::Deploy { .. }
        | AgentCommands::Migrate { .. }
        | AgentCommands::Pause { .. }
        | AgentCommands::Resume { .. }
        | AgentCommands::Stop { .. } => {
            anyhow::bail!(
                "this command requires a live daemon; give its address with --daemon or MIELIN_DAEMON"
            );
        }
        AgentCommands::Inspect { agent_id } => {
            eprintln!("note: sample/mock data — give --daemon to inspect a real agent");
            let result = OperationResult {
                success: true,
                message: format!("[sample/mock] Agent {} details", agent_id),
                id: Some(agent_id),
            };
            println!("{}", render_output(&result, format)?);
        }
        AgentCommands::Logs {
            agent_id,
            follow: _,
            lines: _,
        } => {
            anyhow::bail!(
                "agent logs ({}) requires a live daemon and is not yet supported over the control plane",
                agent_id
            );
        }
        AgentCommands::Create {
            wasm_path,
            name,
            node: _,
            env,
            memory: _,
            cpu: _,
        } => {
            use std::path::Path;

            // Validate WASM file exists
            if !Path::new(&wasm_path).exists() {
                anyhow::bail!("WASM file not found: {}", wasm_path);
            }

            // Validate environment variables format
            for env_var in &env {
                if !env_var.contains('=') {
                    anyhow::bail!(
                        "Invalid environment variable format: {}. Expected KEY=VALUE",
                        env_var
                    );
                }
            }

            // Input validation above is real; the actual creation step needs a
            // live daemon connection over the control plane, which does not
            // exist yet (the control server exposes no POST endpoint for
            // agent creation). Report this honestly instead of fabricating a
            // created agent id.
            anyhow::bail!(
                "agent create ('{}' from {}) requires a live daemon and is not yet supported over the control plane",
                name,
                wasm_path
            );
        }
        AgentCommands::Exec {
            agent_id,
            command,
            interactive: _,
            tty: _,
        } => {
            if command.is_empty() {
                anyhow::bail!("No command specified");
            }

            let cmd_str = command.join(" ");
            anyhow::bail!(
                "agent exec ('{}' in {}) requires a live daemon and is not yet supported over the control plane",
                cmd_str,
                agent_id
            );
        }
    }
    Ok(())
}

fn mock_agent_list() -> AgentList {
    AgentList {
        agents: vec![
            AgentInfo {
                id: "agent-001-uuid-here-1234567890ab".to_string(),
                state: "Running".to_string(),
                node: "a1b2c3d4-e5f6-7890-abcd-ef1234567890".to_string(),
                dna_hash: "sha256:abc123def456789012345678901234567890".to_string(),
                memory_mb: 12.5,
                uptime: "2h 30m".to_string(),
            },
            AgentInfo {
                id: "agent-002-uuid-here-abcdef123456".to_string(),
                state: "Paused".to_string(),
                node: "a1b2c3d4-e5f6-7890-abcd-ef1234567890".to_string(),
                dna_hash: "sha256:def456abc789012345678901234567890123".to_string(),
                memory_mb: 8.2,
                uptime: "5h 15m".to_string(),
            },
        ],
        total: 2,
    }
}
