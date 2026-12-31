# mielin-cli

**Command Line Interface - mielinctl**

Control and management tool for MielinOS clusters and agents.

## Features

- **Node Management**: Start, stop, and monitor nodes
- **Agent Operations**: Deploy, migrate, and terminate agents
- **Mesh Inspection**: View network topology and status
- **Interactive & Scripting**: Both CLI and programmatic usage

## Installation

Build from source:

```bash
cargo build --release -p mielin-cli
```

The binary will be at `target/release/mielinctl`.

## Usage

```bash
mielinctl <COMMAND>
```

### Available Commands

#### Node Management

```bash
# List all nodes in the mesh
mielinctl node list

# Show detailed info about a node
mielinctl node info <NODE_ID>

# Start a node
mielinctl node start

# Stop a node
mielinctl node stop
```

#### Agent Management

These need a running daemon (`--daemon <ADDRESS>` or the `MIELIN_DAEMON` environment
variable). Without one, `list` and `inspect` show labelled sample data and the others fail.

```bash
export MIELIN_DAEMON=127.0.0.1:8081

# List running agents
mielinctl agent list

# Deploy a new agent
mielinctl agent deploy <WASM_PATH>

# Move a running agent to another node, given that node's --agent-listen address
mielinctl agent migrate <AGENT_ID> <IP:PORT>

# Pause, resume or stop an agent
mielinctl agent pause <AGENT_ID>
mielinctl agent resume <AGENT_ID>
mielinctl agent stop <AGENT_ID>
```

#### Mesh Operations

```bash
# Show mesh network status
mielinctl mesh status

# List connected peers
mielinctl mesh peers
```

## Examples

### Deploy and Migrate an Agent

See [Live Migration of Running Agents](../docs/MIGRATION.md#live-migration-of-running-agents)
for a complete walk-through, the requirements for agents, and security.

```bash
mielinctl daemon --agent-listen 0.0.0.0:9002 --migration-key migration.key
```

### Monitor Mesh

```bash
# Watch mesh status
watch -n 1 mielinctl mesh status

# List all peers with details
mielinctl mesh peers --verbose
```

## Architecture

The CLI is built with:
- **clap**: Command-line argument parsing
- **tokio**: Async runtime
- **tracing**: Structured logging

```rust
use mielin_cli::*;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Node { action } => handle_node_command(action).await,
        Commands::Agent { action } => handle_agent_command(action).await,
        Commands::Mesh { action } => handle_mesh_command(action).await,
    }
}
```

## Command Reference

### `node` Commands

| Command | Description | Example |
|---------|-------------|---------|
| `list` | List all nodes | `mielinctl node list` |
| `info <ID>` | Show node details | `mielinctl node info abc123` |
| `start` | Start local node | `mielinctl node start` |
| `stop` | Stop local node | `mielinctl node stop` |

### `agent` Commands

| Command | Description | Example |
|---------|-------------|---------|
| `list` | List agents | `mielinctl agent list` |
| `deploy <PATH>` | Deploy WASM | `mielinctl agent deploy app.wasm` |
| `migrate <ID> <IP:PORT>` | Migrate agent | `mielinctl agent migrate <ID> 192.0.2.7:9002` |
| `pause <ID>` / `resume <ID>` | Pause or resume agent | `mielinctl agent pause <ID>` |
| `stop <ID>` | Stop agent | `mielinctl agent stop id123` |

### `mesh` Commands

| Command | Description | Example |
|---------|-------------|---------|
| `status` | Show mesh status | `mielinctl mesh status` |
| `peers` | List peers | `mielinctl mesh peers` |

## Configuration

Future: Configuration file support:

```toml
# ~/.mielin/config.toml
[node]
id = "my-node-id"
role = "relay"

[mesh]
bootstrap_nodes = [
    "node1.example.com:7070",
    "node2.example.com:7070"
]

[agents]
max_concurrent = 10
default_policy = { min_battery = 20, max_latency = 100 }
```

## Output Formats

Future: Multiple output formats:

```bash
# JSON output
mielinctl agent list --output json

# YAML output
mielinctl node info <ID> --output yaml

# Table output (default)
mielinctl mesh peers
```

## Scripting

Use in scripts:

```bash
#!/bin/bash

# Deploy multiple agents
for agent in agents/*.wasm; do
    mielinctl agent deploy "$agent"
done

# Check mesh health
if mielinctl mesh status | grep -q "Healthy"; then
    echo "Mesh is healthy"
else
    echo "Mesh has issues"
    exit 1
fi
```

## Development

The CLI is implemented as subcommands:

```rust
#[derive(Subcommand)]
enum Commands {
    Node {
        #[command(subcommand)]
        action: NodeCommands,
    },
    Agent {
        #[command(subcommand)]
        action: AgentCommands,
    },
    Mesh {
        #[command(subcommand)]
        action: MeshCommands,
    },
}
```

## Future Enhancements

- [ ] Interactive TUI mode
- [ ] Configuration file support
- [ ] Multiple output formats (JSON, YAML)
- [ ] Shell completion
- [ ] Agent logs streaming
- [ ] Real-time metrics display
- [ ] Cluster orchestration
- [ ] Backup/restore operations

## API Integration

Currently, the CLI provides stubs. Future integration:

```rust
async fn handle_agent_deploy(path: String) -> anyhow::Result<()> {
    let wasm = std::fs::read(&path)?;
    let agent = Agent::new(wasm);

    let client = MielinClient::connect("localhost:7070").await?;
    let agent_id = client.deploy_agent(agent).await?;

    println!("Deployed agent: {}", agent_id);
    Ok(())
}
```

## Testing

```bash
cargo test -p mielin-cli
```

## Logging

Enable detailed logging:

```bash
RUST_LOG=debug mielinctl agent deploy myagent.wasm
```

## License

Apache-2.0
