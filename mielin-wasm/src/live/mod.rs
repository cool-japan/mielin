//! Live migration of running agents, memory included.
//!
//! # What an agent must look like
//!
//! A WebAssembly call stack cannot be portably moved between machines, so a live agent
//! runs as a sequence of short *steps* and is only ever moved between two of them. The
//! module exports:
//!
//! ```text
//! mielin_step: () -> i32     required
//!     0        call again immediately
//!     n > 0    call again after n milliseconds
//!     -1       finished
//!     other    failed with that code
//! _initialize, mielin_init: () -> ()     optional, run once at launch, never on arrival
//! ```
//!
//! # What moves
//!
//! Between steps the whole state of an instance is its linear memories, its mutable
//! globals (exported or not, the shadow stack pointer included) and the host-side state it
//! can observe: tensors, random generator, environment and monotonic clock. All of it is
//! transferred, so an agent continues exactly where it stopped. Modules that keep state
//! elsewhere (mutated tables, reference-typed mutable globals, dropped segments, shared
//! memory) are refused at launch rather than migrated incompletely.
//!
//! # How it moves
//!
//! [`AgentNode::migrate`] copies memory while the agent keeps running, repeats for the
//! pages that changed meanwhile, then pauses the agent for the last difference only. The
//! target rebuilds and verifies the agent before the source commits. Until the commit the
//! source can always resume; after it only the target runs. If the answer to a commit is
//! lost and the target stays unreachable, the agent is left paused and marked
//! [`AgentStatus::InDoubt`] for an operator to decide, because resuming could run it twice.
//!
//! # Security
//!
//! Accepting an agent means executing somebody else's code, and the mesh transport does
//! not authenticate peers. Both nodes must therefore hold the same [`MigrationKey`]; every
//! frame is encrypted and authenticated with keys derived from it for that session.

mod agent;
mod channel;
mod instrument;
mod node;
mod protocol;
#[cfg(test)]
mod test_agents;

pub use agent::{LiveAgent, LiveLimits, StepOutcome};
pub use channel::MigrationKey;
pub use node::{
    AgentInfo, AgentNode, AgentStatus, MigrationOptions, MigrationReport, MigrationTotals,
};

use thiserror::Error;

/// Errors raised by live agents and their migration.
#[derive(Debug, Error)]
pub enum LiveError {
    /// The module cannot be run as a live agent.
    #[error("not a live agent: {0}")]
    Unsupported(String),
    /// The agent trapped, or the engine refused to run it.
    #[error("agent execution failed: {0}")]
    Execution(String),
    /// A configured limit would be exceeded.
    #[error("limit exceeded: {0}")]
    Limit(String),
    /// Received state is inconsistent.
    #[error("invalid agent state: {0}")]
    InvalidState(String),
    /// No agent with this identifier runs here.
    #[error("no such agent: {0}")]
    NotFound(uuid::Uuid),
    /// The operation is not possible in the agent's current status.
    #[error("agent is busy: {0}")]
    Busy(String),
    /// Key handling, encryption or authentication failed.
    #[error("security: {0}")]
    Security(String),
    /// The peer could not be reached or stopped answering.
    #[error("transport: {0}")]
    Transport(String),
    /// The peer answered with a refusal.
    #[error("refused by target: {0}")]
    Refused(String),
    /// The commit was sent but its outcome could not be learned.
    #[error("migration outcome unknown, agent left paused here; check the target, then resume or stop it ({0})")]
    InDoubt(String),
}
