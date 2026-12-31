//! Hosting live agents and moving them between nodes.

use super::agent::{live_executor, AgentState, Compiled, LiveAgent, LiveLimits, Page, StepOutcome};
use super::channel::{
    encode, read_opening, MigrationId, MigrationKey, Move, Opening, SecureChannel,
};
use super::protocol::{sha256, Digest, Incoming, Request, Response, CHUNK, PAGES_PER_FRAME};
use super::LiveError;
use crate::executor::WasmExecutor;
use mielin_mesh_wire::transport::{QuicConnection, QuicTransport};
use serde::{Deserialize, Serialize};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, Semaphore};
use tracing::{debug, info, warn};
use uuid::Uuid;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Limit for the target's longest operations, compiling a module above all.
const REBUILD_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a target keeps a rebuilt agent waiting for its commit.
const COMMIT_WINDOW: Duration = Duration::from_secs(30);
const REMEMBERED_OUTCOMES: usize = 4096;
const MAX_INCOMING: usize = 4;
/// Connections served at once before they authenticated.
const MAX_STRANGERS: usize = 16;

/// What an agent is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentStatus {
    Running,
    Paused,
    Finished,
    Failed,
    /// Being sent to another node.
    Migrating,
    /// Being received, not yet running here.
    Arriving,
    /// Committed to another node without learning the outcome. Check that node, then
    /// either [`AgentNode::resume`] or [`AgentNode::stop`] the copy kept here.
    InDoubt,
}

impl std::fmt::Display for AgentStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

/// A snapshot of one agent's situation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentInfo {
    pub id: Uuid,
    pub status: AgentStatus,
    /// Steps run so far on all nodes together.
    pub steps: u64,
    pub memory_bytes: usize,
    pub error: Option<String>,
}

/// Counts of outgoing migrations since the node was created.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MigrationTotals {
    pub succeeded: u64,
    /// Including those with unknown outcome.
    pub failed: u64,
    pub active: usize,
}

/// Tuning of one migration.
#[derive(Debug, Clone)]
pub struct MigrationOptions {
    /// Copy rounds made while the agent keeps running. 0 stops it right away.
    pub max_rounds: u32,
    /// Stop the agent once at most this many 4 KiB pages are outstanding.
    pub dirty_threshold: usize,
    /// How long to wait for each answer of the target.
    pub timeout: Duration,
}

impl Default for MigrationOptions {
    fn default() -> Self {
        Self {
            max_rounds: 8,
            dirty_threshold: 64,
            timeout: Duration::from_secs(15),
        }
    }
}

/// Measurements of a completed migration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MigrationReport {
    pub agent: Uuid,
    /// Copy rounds made while the agent was running.
    pub rounds: u32,
    /// Encrypted bytes sent.
    pub bytes_sent: u64,
    /// Time during which the agent ran nowhere, as seen by the source.
    pub downtime: Duration,
    pub total: Duration,
}

/// State handed over by a paused agent.
struct Frozen {
    was_running: bool,
    pages: Vec<Page>,
    memories: Vec<u64>,
    memory_digest: Digest,
    state: AgentState,
}

enum Command {
    /// Report pages changed since the previous call; all of them if `restart`.
    Changes {
        restart: bool,
        reply: oneshot::Sender<(Vec<u64>, Vec<Page>)>,
    },
    Freeze(oneshot::Sender<Result<Frozen, LiveError>>),
    Run(bool),
    Stop,
}

struct Shared {
    phase: AgentStatus,
    /// Set while a migration owns the agent; hides `phase`.
    hold: Option<AgentStatus>,
    steps: u64,
    memory_bytes: usize,
    error: Option<String>,
}

struct Handle {
    commands: mpsc::Sender<Command>,
    shared: Arc<Mutex<Shared>>,
    module: Arc<Vec<u8>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn gone<E>(_: E) -> LiveError {
    LiveError::Execution("agent thread ended".to_string())
}

impl Handle {
    fn spawn(
        agent: LiveAgent,
        running: bool,
        hold: Option<AgentStatus>,
    ) -> Result<Self, LiveError> {
        let shared = Arc::new(Mutex::new(Shared {
            phase: AgentStatus::Paused,
            hold,
            steps: agent.steps(),
            memory_bytes: agent.memory_bytes(),
            error: None,
        }));
        let module = agent.module().clone();
        let (commands, inbox) = mpsc::channel();
        let worker = Worker {
            agent,
            running,
            due: Instant::now(),
            shadow: Vec::new(),
            shared: shared.clone(),
        };
        std::thread::Builder::new()
            .name("mielin-live-agent".to_string())
            .spawn(move || worker.run(&inbox))
            .map_err(|e| LiveError::Execution(format!("cannot start thread: {e}")))?;
        Ok(Self {
            commands,
            shared,
            module,
        })
    }

    fn info(&self, id: Uuid) -> AgentInfo {
        let shared = lock(&self.shared);
        AgentInfo {
            id,
            status: shared.hold.unwrap_or(shared.phase),
            steps: shared.steps,
            memory_bytes: shared.memory_bytes,
            error: shared.error.clone(),
        }
    }
}

/// Owns an agent on its own thread. Commands are served between steps.
struct Worker {
    agent: LiveAgent,
    running: bool,
    due: Instant,
    shadow: Vec<Vec<u8>>,
    shared: Arc<Mutex<Shared>>,
}

impl Worker {
    fn run(mut self, inbox: &mpsc::Receiver<Command>) {
        self.publish(None);
        loop {
            let active = self.running && !self.agent.is_finished();
            let command = if active {
                match inbox.recv_timeout(self.due.saturating_duration_since(Instant::now())) {
                    Ok(command) => Some(command),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            } else {
                match inbox.recv() {
                    Ok(command) => Some(command),
                    Err(_) => return,
                }
            };
            match command {
                None => match self.agent.step() {
                    Ok(StepOutcome::Continue(delay)) => {
                        self.due = Instant::now() + delay;
                        self.publish(None);
                    }
                    Ok(StepOutcome::Finished) => self.publish(None),
                    Err(e) => {
                        self.publish(Some(e.to_string()));
                        return;
                    }
                },
                Some(Command::Changes { restart, reply }) => {
                    if restart {
                        self.shadow = Vec::new();
                    }
                    let pages = self.agent.changed_pages(&mut self.shadow);
                    let _ = reply.send((self.agent.memory_sizes(), pages));
                }
                Some(Command::Freeze(reply)) => {
                    let was_running = self.running;
                    self.running = false;
                    let frozen = self.agent.capture_state().map(|state| Frozen {
                        was_running,
                        pages: self.agent.changed_pages(&mut self.shadow),
                        memories: self.agent.memory_sizes(),
                        memory_digest: sha256(self.agent.memory_contents()),
                        state,
                    });
                    self.publish(None);
                    let _ = reply.send(frozen);
                }
                Some(Command::Run(running)) => {
                    self.running = running;
                    self.shadow = Vec::new();
                    self.publish(None);
                }
                Some(Command::Stop) => return,
            }
        }
    }

    fn publish(&self, error: Option<String>) {
        let mut shared = lock(&self.shared);
        shared.phase = match (&error, self.agent.is_finished(), self.running) {
            (Some(_), _, _) => AgentStatus::Failed,
            (None, true, _) => AgentStatus::Finished,
            (None, false, true) => AgentStatus::Running,
            (None, false, false) => AgentStatus::Paused,
        };
        shared.steps = self.agent.steps();
        shared.memory_bytes = self.agent.memory_bytes();
        shared.error = error;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// Rebuilt here and waiting for its commit.
    Pending(Uuid),
    Committed,
    Aborted,
}

/// How arriving migrations ended. Every decision is taken under one lock, so a commit and
/// a status query can never both win.
#[derive(Default)]
struct Outcomes {
    by_id: HashMap<MigrationId, Outcome>,
    order: VecDeque<MigrationId>,
}

impl Outcomes {
    fn set(&mut self, id: MigrationId, outcome: Outcome) {
        if self.by_id.insert(id, outcome).is_none() {
            self.order.push_back(id);
        }
        while self.order.len() > REMEMBERED_OUTCOMES {
            if let Some(oldest) = self.order.pop_front() {
                self.by_id.remove(&oldest);
            }
        }
    }
}

struct Inner {
    executor: WasmExecutor,
    limits: LiveLimits,
    key: Option<MigrationKey>,
    agents: Mutex<HashMap<Uuid, Handle>>,
    outcomes: Mutex<Outcomes>,
    incoming: Semaphore,
    totals: Mutex<MigrationTotals>,
    /// Arriving migrations, to hand them connections they move to.
    sessions: Sessions,
    strangers: Semaphore,
}

type Sessions = Mutex<HashMap<MigrationId, tokio::sync::mpsc::Sender<Move>>>;

/// Entry in the table of sessions, removed on drop.
struct Registered<'a> {
    sessions: &'a Sessions,
    id: MigrationId,
}

impl<'a> Registered<'a> {
    /// A session merely asking about a migration may run beside the one it asks about.
    /// The first one keeps the entry.
    fn new(
        sessions: &'a Sessions,
        id: MigrationId,
        session: tokio::sync::mpsc::Sender<Move>,
    ) -> Option<Self> {
        match lock(sessions).entry(id) {
            Entry::Occupied(_) => None,
            Entry::Vacant(entry) => {
                entry.insert(session);
                Some(Self { sessions, id })
            }
        }
    }
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        lock(self.sessions).remove(&self.id);
    }
}

/// Runs live agents and exchanges them with other nodes. Cheap to clone.
#[derive(Clone)]
pub struct AgentNode {
    inner: Arc<Inner>,
}

impl AgentNode {
    /// Create a node. Without a key agents can run but neither leave nor arrive.
    pub fn new(limits: LiveLimits, key: Option<MigrationKey>) -> Result<Self, LiveError> {
        Ok(Self {
            inner: Arc::new(Inner {
                executor: live_executor()?,
                limits,
                key,
                agents: Mutex::default(),
                outcomes: Mutex::default(),
                incoming: Semaphore::new(MAX_INCOMING),
                totals: Mutex::default(),
                sessions: Mutex::default(),
                strangers: Semaphore::new(MAX_STRANGERS),
            }),
        })
    }

    fn insert(&self, id: Uuid, handle: Handle) -> Result<(), LiveError> {
        let mut agents = lock(&self.inner.agents);
        if agents.contains_key(&id) {
            return Err(LiveError::Busy(format!("agent {id} already exists here")));
        }
        if agents.len() >= self.inner.limits.max_agents {
            return Err(LiveError::Limit("too many agents".to_string()));
        }
        agents.insert(id, handle);
        Ok(())
    }

    /// Launch an agent and start running it.
    pub async fn launch(&self, wasm: Vec<u8>) -> Result<Uuid, LiveError> {
        let node = self.clone();
        tokio::task::spawn_blocking(move || {
            let id = Uuid::new_v4();
            let inner = &node.inner;
            let agent = LiveAgent::launch_with(&inner.executor, id, Arc::new(wasm), &inner.limits)?;
            node.insert(id, Handle::spawn(agent, true, None)?)?;
            Ok(id)
        })
        .await
        .map_err(gone)?
    }

    /// All agents on this node, ordered by identifier.
    pub fn list(&self) -> Vec<AgentInfo> {
        let agents = lock(&self.inner.agents);
        let mut list: Vec<_> = agents.iter().map(|(id, h)| h.info(*id)).collect();
        list.sort_by_key(|a| a.id);
        list
    }

    /// One agent on this node.
    pub fn get(&self, id: Uuid) -> Result<AgentInfo, LiveError> {
        self.with(id, |handle| handle.info(id))
    }

    fn with<T>(&self, id: Uuid, f: impl FnOnce(&Handle) -> T) -> Result<T, LiveError> {
        let agents = lock(&self.inner.agents);
        agents.get(&id).map(f).ok_or(LiveError::NotFound(id))
    }

    fn command(&self, id: Uuid, command: Command) -> Result<(), LiveError> {
        self.with(id, |handle| handle.commands.send(command).map_err(gone))?
    }

    fn set_running(&self, id: Uuid, running: bool) -> Result<(), LiveError> {
        self.with(id, |handle| {
            let mut shared = lock(&handle.shared);
            match shared.hold {
                None => {}
                Some(AgentStatus::InDoubt) if running => shared.hold = None,
                Some(hold) => return Err(LiveError::Busy(hold.to_string())),
            }
            drop(shared);
            handle.commands.send(Command::Run(running)).map_err(gone)
        })?
    }

    /// Pause an agent after its current step.
    pub fn pause(&self, id: Uuid) -> Result<(), LiveError> {
        self.set_running(id, false)
    }

    /// Resume a paused agent. For an agent in doubt this asserts that it does not run on
    /// the node it was sent to.
    pub fn resume(&self, id: Uuid) -> Result<(), LiveError> {
        self.set_running(id, true)
    }

    /// Stop an agent and discard its state.
    pub fn stop(&self, id: Uuid) -> Result<(), LiveError> {
        let mut agents = lock(&self.inner.agents);
        let handle = agents.get(&id).ok_or(LiveError::NotFound(id))?;
        let hold = lock(&handle.shared).hold;
        if let Some(hold @ (AgentStatus::Migrating | AgentStatus::Arriving)) = hold {
            return Err(LiveError::Busy(hold.to_string()));
        }
        let _ = handle.commands.send(Command::Stop);
        agents.remove(&id);
        Ok(())
    }

    fn discard(&self, id: Uuid) {
        if let Some(handle) = lock(&self.inner.agents).remove(&id) {
            let _ = handle.commands.send(Command::Stop);
        }
    }

    fn key(&self) -> Result<&MigrationKey, LiveError> {
        self.inner
            .key
            .as_ref()
            .ok_or_else(|| LiveError::Security("no migration key configured".to_string()))
    }

    /// Counts of outgoing migrations.
    pub fn migration_totals(&self) -> MigrationTotals {
        *lock(&self.inner.totals)
    }

    // -- source side ---------------------------------------------------------------

    /// Move an agent to the node listening on `target`.
    ///
    /// On success the agent runs there and is gone here. On [`LiveError::InDoubt`] it is
    /// paused here; on any other error it continues here as before. The migration runs to
    /// its end even if the returned future is dropped.
    pub async fn migrate(
        &self,
        id: Uuid,
        target: SocketAddr,
        options: MigrationOptions,
    ) -> Result<MigrationReport, LiveError> {
        self.key()?;
        self.with(id, |handle| {
            let mut shared = lock(&handle.shared);
            if let Some(hold) = shared.hold {
                return Err(LiveError::Busy(hold.to_string()));
            }
            if shared.phase == AgentStatus::Failed {
                return Err(LiveError::Busy("agent has failed".to_string()));
            }
            shared.hold = Some(AgentStatus::Migrating);
            Ok(())
        })??;
        lock(&self.inner.totals).active += 1;
        let node = self.clone();
        tokio::spawn(async move { node.migrate_held(id, target, options).await })
            .await
            .map_err(gone)?
    }

    async fn migrate_held(
        &self,
        id: Uuid,
        target: SocketAddr,
        options: MigrationOptions,
    ) -> Result<MigrationReport, LiveError> {
        // None until the agent was frozen; then whether it had been running.
        let mut was_running = None;
        let result = self.transfer(id, target, &options, &mut was_running).await;
        {
            let mut totals = lock(&self.inner.totals);
            totals.active = totals.active.saturating_sub(1);
            match &result {
                Ok(_) => totals.succeeded += 1,
                Err(_) => totals.failed += 1,
            }
        }
        match &result {
            Ok(report) => {
                info!(agent = %id, %target, downtime = ?report.downtime, "agent migrated");
                self.discard(id);
            }
            Err(LiveError::InDoubt(reason)) => {
                warn!(agent = %id, %target, reason, "migration outcome unknown");
                let _ = self.with(id, |h| lock(&h.shared).hold = Some(AgentStatus::InDoubt));
            }
            Err(e) => {
                warn!(agent = %id, %target, error = %e, "migration failed, agent stays here");
                if let Some(running) = was_running {
                    let _ = self.command(id, Command::Run(running));
                }
                let _ = self.with(id, |h| lock(&h.shared).hold = None);
            }
        }
        result
    }

    async fn connect(
        &self,
        id: MigrationId,
        target: SocketAddr,
        timeout: Duration,
    ) -> Result<Link, LiveError> {
        let channel = SecureChannel::connect(target, id, self.key()?, HANDSHAKE_TIMEOUT).await?;
        Ok(Link {
            channel,
            timeout,
            bytes_sent: 0,
        })
    }

    async fn transfer(
        &self,
        id: Uuid,
        target: SocketAddr,
        options: &MigrationOptions,
        was_running: &mut Option<bool>,
    ) -> Result<MigrationReport, LiveError> {
        let started = Instant::now();
        let migration = *Uuid::new_v4().as_bytes();
        let mut link = self.connect(migration, target, options.timeout).await?;

        let module = self.with(id, |handle| handle.module.clone())?;
        let (memories, mut pages) = self.changes(id, true).await?;
        link.expect_ok(&Request::Prepare {
            agent: id,
            module_len: module.len() as u64,
            memories,
        })
        .await?;
        for part in module.chunks(CHUNK) {
            link.expect_ok(&Request::Module(part.to_vec())).await?;
        }
        link.timeout = REBUILD_TIMEOUT;
        link.expect_ok(&Request::Compile {
            module_digest: sha256([module.as_slice()]),
        })
        .await?;
        link.timeout = options.timeout;

        // Copy while the agent keeps running, until little changes between two rounds.
        let mut rounds = 0;
        while rounds < options.max_rounds {
            let outstanding = pages.len();
            link.send_pages(std::mem::take(&mut pages)).await?;
            rounds += 1;
            (_, pages) = self.changes(id, false).await?;
            if pages.len() <= options.dirty_threshold || pages.len() >= outstanding {
                break;
            }
        }

        // From here on the agent stands still.
        let stopped = Instant::now();
        let (reply, answer) = oneshot::channel();
        self.command(id, Command::Freeze(reply))?;
        let frozen = answer.await.map_err(gone)??;
        *was_running = Some(frozen.was_running);
        pages.extend(frozen.pages);
        link.send_pages(pages).await?;
        let state = encode(&frozen.state)?;
        for part in state.chunks(CHUNK) {
            link.expect_ok(&Request::State(part.to_vec())).await?;
        }
        let finalize = Request::Finalize {
            memories: frozen.memories,
            memory_digest: frozen.memory_digest,
            state_digest: sha256([state.as_slice()]),
        };
        link.timeout = REBUILD_TIMEOUT;
        match link.call(&finalize).await? {
            Response::Ready => {}
            other => return Err(unexpected(&other)),
        }

        // The target can run the agent now. Once the commit may have been delivered only
        // the target's word decides, whatever goes wrong on the way.
        link.timeout = options.timeout;
        let commit = Request::Commit {
            run: frozen.was_running,
        };
        match link.call(&commit).await {
            Ok(Response::Committed) => {}
            other => {
                debug!(?other, "commit not confirmed, asking the target");
                self.resolve(migration, target, options.timeout).await?;
            }
        }
        let downtime = stopped.elapsed();
        Ok(MigrationReport {
            agent: id,
            rounds,
            bytes_sent: link.bytes_sent,
            downtime,
            total: started.elapsed(),
        })
    }

    async fn changes(&self, id: Uuid, restart: bool) -> Result<(Vec<u64>, Vec<Page>), LiveError> {
        let (reply, answer) = oneshot::channel();
        self.command(id, Command::Changes { restart, reply })?;
        answer.await.map_err(gone)
    }

    /// Learn how a commit ended. `Ok` means the agent runs on the target.
    async fn resolve(
        &self,
        migration: MigrationId,
        target: SocketAddr,
        timeout: Duration,
    ) -> Result<(), LiveError> {
        let mut last = String::new();
        for attempt in 0..5u32 {
            tokio::time::sleep(Duration::from_millis(200 << attempt)).await;
            let answer = async {
                let mut link = self.connect(migration, target, timeout).await?;
                link.call(&Request::Status).await
            };
            match answer.await {
                Ok(Response::Committed) => return Ok(()),
                Ok(Response::Aborted) => {
                    return Err(LiveError::Refused("migration was aborted".to_string()))
                }
                Ok(other) => last = unexpected(&other).to_string(),
                Err(e) => last = e.to_string(),
            }
        }
        Err(LiveError::InDoubt(last))
    }

    // -- target side ---------------------------------------------------------------

    /// Accept arriving agents until the task is dropped.
    pub async fn serve(&self, transport: Arc<QuicTransport>) -> Result<(), LiveError> {
        self.key()?;
        loop {
            match transport.accept().await {
                Ok(connection) => {
                    let node = self.clone();
                    tokio::spawn(async move {
                        if let Err(e) = node.receive(connection).await {
                            debug!(error = %e, "incoming migration ended");
                        }
                    });
                }
                Err(e) => {
                    debug!(error = %e, "accept failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }

    async fn receive(&self, connection: QuicConnection) -> Result<(), LiveError> {
        // Until a peer has proven to hold the key it only gets a small, shared allowance.
        let stranger = self.inner.strangers.acquire().await.map_err(gone)?;
        let (id, nonce) = match read_opening(&connection, HANDSHAKE_TIMEOUT).await? {
            Opening::Session { id, nonce } => (id, nonce),
            Opening::Move { id, sealed } => {
                if let Some(session) = lock(&self.inner.sessions).get(&id) {
                    let _ = session.try_send((connection, sealed));
                }
                return Ok(());
            }
        };
        let (session, moves) = tokio::sync::mpsc::channel(1);
        let _registered = Registered::new(&self.inner.sessions, id, session.clone());
        let mut channel = SecureChannel::accept(connection, moves, id, nonce, self.key()?).await?;
        let first = match channel.receive::<Request>(HANDSHAKE_TIMEOUT).await {
            Ok(first) => first,
            Err(e) => {
                // Stay until the source closed, so that it learns about the rejection.
                let _ = channel.receive::<Request>(HANDSHAKE_TIMEOUT).await;
                return Err(e);
            }
        };
        drop(stranger);
        let Request::Prepare {
            agent,
            module_len,
            memories,
        } = first
        else {
            let answer = match first {
                Request::Status => self.settle(channel.id()),
                _ => Response::Refused("expected an announcement".to_string()),
            };
            channel.send(&answer).await?;
            let _ = channel.receive::<Request>(HANDSHAKE_TIMEOUT).await;
            return Ok(());
        };
        let result = self
            .receive_agent(&mut channel, agent, module_len, &memories)
            .await;
        // A rebuilt agent that was not committed must not linger.
        self.settle(channel.id());
        if let Err(e) = &result {
            let _ = channel.send(&Response::refused(&e)).await;
        }
        // Let the source close first, so that the last answer is delivered.
        let _ = channel.receive::<Request>(HANDSHAKE_TIMEOUT).await;
        result
    }

    /// Final word on a migration: committed, or from now on impossible to commit.
    fn settle(&self, id: MigrationId) -> Response {
        let mut outcomes = lock(&self.inner.outcomes);
        match outcomes.by_id.get(&id).copied() {
            Some(Outcome::Committed) => Response::Committed,
            Some(Outcome::Aborted) => Response::Aborted,
            Some(Outcome::Pending(agent)) => {
                outcomes.set(id, Outcome::Aborted);
                self.discard(agent);
                Response::Aborted
            }
            None => {
                outcomes.set(id, Outcome::Aborted);
                Response::Aborted
            }
        }
    }

    async fn receive_agent(
        &self,
        channel: &mut SecureChannel,
        agent: Uuid,
        module_len: u64,
        memories: &[u64],
    ) -> Result<(), LiveError> {
        let _permit = self
            .inner
            .incoming
            .try_acquire()
            .map_err(|_| LiveError::Busy("too many arriving agents".to_string()))?;
        if self.get(agent).is_ok() {
            return Err(LiveError::Busy(format!(
                "agent {agent} already exists here"
            )));
        }
        let mut incoming = Incoming::new(module_len, memories, &self.inner.limits)?;
        let mut compiled = None;
        channel.send(&Response::Ok).await?;

        let (arrived, compiled) = loop {
            match channel.receive::<Request>(REBUILD_TIMEOUT).await? {
                Request::Module(part) => incoming.module(&part)?,
                Request::Compile { module_digest } => {
                    let module = incoming.take_module(module_digest)?;
                    let inner = self.inner.clone();
                    let compile = tokio::task::spawn_blocking(move || {
                        Compiled::new(&inner.executor, module, &inner.limits, true)
                    });
                    compiled = Some(compile.await.map_err(gone)??);
                }
                Request::Pages(pages) => incoming.pages(pages)?,
                Request::State(part) => incoming.state(&part)?,
                Request::Finalize {
                    memories,
                    memory_digest,
                    state_digest,
                } => {
                    let compiled = compiled
                        .ok_or_else(|| LiveError::InvalidState("module is missing".to_string()))?;
                    let arrived = incoming.finish(&memories, memory_digest, state_digest)?;
                    break (arrived, compiled);
                }
                _ => return Err(LiveError::InvalidState("frame out of order".to_string())),
            }
            channel.send(&Response::Ok).await?;
        };

        let node = self.clone();
        let migration = channel.id();
        tokio::task::spawn_blocking(move || {
            let inner = &node.inner;
            let restored = LiveAgent::restore(
                &inner.executor,
                agent,
                compiled,
                &arrived.memories,
                arrived.state,
                &inner.limits,
            )?;
            let mut outcomes = lock(&inner.outcomes);
            if outcomes.by_id.contains_key(&migration) {
                return Err(LiveError::InvalidState(
                    "migration already ended".to_string(),
                ));
            }
            let handle = Handle::spawn(restored, false, Some(AgentStatus::Arriving))?;
            node.insert(agent, handle)?;
            outcomes.set(migration, Outcome::Pending(agent));
            Ok(())
        })
        .await
        .map_err(gone)??;
        channel.send(&Response::Ready).await?;

        let Request::Commit { run } = channel.receive::<Request>(COMMIT_WINDOW).await? else {
            return Err(LiveError::InvalidState("expected a commit".to_string()));
        };
        {
            let mut outcomes = lock(&self.inner.outcomes);
            if outcomes.by_id.get(&migration) != Some(&Outcome::Pending(agent)) {
                return Err(LiveError::InvalidState(
                    "migration already ended".to_string(),
                ));
            }
            self.with(agent, |handle| {
                lock(&handle.shared).hold = None;
                handle.commands.send(Command::Run(run)).map_err(gone)
            })??;
            outcomes.set(migration, Outcome::Committed);
        }
        info!(%agent, "agent arrived");
        channel.send(&Response::Committed).await?;
        Ok(())
    }
}

fn unexpected(response: &Response) -> LiveError {
    match response {
        Response::Refused(reason) => LiveError::Refused(reason.clone()),
        other => LiveError::Transport(format!("unexpected answer {other:?}")),
    }
}

/// Request/response exchange with the target. Closes the connection when dropped.
struct Link {
    channel: SecureChannel,
    timeout: Duration,
    bytes_sent: u64,
}

impl Drop for Link {
    fn drop(&mut self) {
        self.channel.close();
    }
}

impl Link {
    async fn call(&mut self, request: &Request) -> Result<Response, LiveError> {
        self.bytes_sent += self.channel.send(request).await? as u64;
        self.channel.receive(self.timeout).await
    }

    async fn expect_ok(&mut self, request: &Request) -> Result<(), LiveError> {
        match self.call(request).await? {
            Response::Ok => Ok(()),
            other => Err(unexpected(&other)),
        }
    }

    async fn send_pages(&mut self, mut pages: Vec<Page>) -> Result<(), LiveError> {
        while !pages.is_empty() {
            let rest = pages.split_off(pages.len().min(PAGES_PER_FRAME));
            self.expect_ok(&Request::Pages(pages)).await?;
            pages = rest;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_agents::{module, BUSY, COUNTER};
    use super::*;

    fn key(byte: u8) -> Option<MigrationKey> {
        Some(MigrationKey::from_secret(&[byte; 32]).expect("key"))
    }

    fn node(byte: u8) -> AgentNode {
        AgentNode::new(LiveLimits::default(), key(byte)).expect("node")
    }

    async fn listen() -> (Arc<QuicTransport>, SocketAddr) {
        let any = SocketAddr::from(([127, 0, 0, 1], 0));
        let transport = Arc::new(QuicTransport::new(any).await.expect("bind"));
        let address = transport.local_addr().expect("address");
        (transport, address)
    }

    async fn serve(node: &AgentNode) -> SocketAddr {
        let (transport, address) = listen().await;
        let node = node.clone();
        tokio::spawn(async move { node.serve(transport).await });
        address
    }

    async fn wait_for(node: &AgentNode, id: Uuid, what: impl Fn(&AgentInfo) -> bool) -> AgentInfo {
        for _ in 0..500 {
            if let Ok(info) = node.get(id) {
                if what(&info) {
                    return info;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("condition not reached: {:?}", node.get(id));
    }

    /// Freeze an agent and read its first memory.
    async fn frozen_memory(node: &AgentNode, id: Uuid) -> (u64, Vec<u8>) {
        node.pause(id).expect("pause");
        let (reply, answer) = oneshot::channel();
        let restart = true;
        node.command(id, Command::Changes { restart, reply })
            .expect("command");
        let (sizes, pages) = answer.await.expect("answer");
        let mut memory = vec![0; sizes[0] as usize];
        for (index, number, data) in pages {
            if index == 0 {
                let start = number as usize * super::super::agent::PAGE;
                memory[start..start + data.len()].copy_from_slice(&data);
            }
        }
        (node.get(id).expect("info").steps, memory)
    }

    #[cfg_attr(miri, ignore)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_running_agent_moves_there_and_back() {
        let (a, b) = (node(1), node(1));
        let (at_a, at_b) = (serve(&a).await, serve(&b).await);
        let id = a.launch(module(BUSY)).await.expect("launch");
        wait_for(&a, id, |i| i.steps > 50).await;

        let report = a
            .migrate(id, at_b, MigrationOptions::default())
            .await
            .expect("migrate");
        assert!(report.rounds >= 1 && report.downtime <= report.total);
        assert!(matches!(a.get(id), Err(LiveError::NotFound(_))));
        let there = b.get(id).expect("arrived").steps;
        assert!(there > 50);
        wait_for(&b, id, |i| i.steps > there + 50).await;

        b.migrate(id, at_a, MigrationOptions::default())
            .await
            .expect("migrate back");
        assert!(b.list().is_empty());
        let expected = MigrationTotals {
            succeeded: 1,
            ..MigrationTotals::default()
        };
        assert_eq!(a.migration_totals(), expected);
        let (steps, memory) = frozen_memory(&a, id).await;
        // The counter in the agent's own memory agrees with every step ever run, and the
        // start function ran once in its whole life.
        assert_eq!(memory[8..16], (steps as i64).to_le_bytes());
        assert_eq!(memory[24..28], (65536 - steps as i32).to_le_bytes());
        assert_eq!(memory[28..32], 1i32.to_le_bytes());
    }

    #[cfg_attr(miri, ignore)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_paused_agent_arrives_paused() {
        let (a, b) = (node(1), node(1));
        let at_b = serve(&b).await;
        let id = a.launch(module(COUNTER)).await.expect("launch");
        wait_for(&a, id, |i| i.steps > 3).await;
        a.pause(id).expect("pause");
        let steps = wait_for(&a, id, |i| i.status == AgentStatus::Paused)
            .await
            .steps;
        a.migrate(id, at_b, MigrationOptions::default())
            .await
            .expect("migrate");
        tokio::time::sleep(Duration::from_millis(50)).await;
        let info = b.get(id).expect("arrived");
        assert_eq!((info.status, info.steps), (AgentStatus::Paused, steps));
        b.resume(id).expect("resume");
        wait_for(&b, id, |i| i.steps > steps).await;
    }

    #[cfg_attr(miri, ignore)]
    #[tokio::test(flavor = "multi_thread")]
    async fn failures_leave_the_agent_running_at_home() {
        let a = node(1);
        let id = a.launch(module(COUNTER)).await.expect("launch");
        let options = MigrationOptions::default;
        let survived = async |expected: &str, result: Result<MigrationReport, LiveError>| {
            let error = result.expect_err(expected).to_string();
            assert!(error.contains(expected), "{expected}: {error}");
            let steps = a.get(id).expect("still here").steps;
            wait_for(&a, id, |i| {
                i.status == AgentStatus::Running && i.steps > steps
            })
            .await;
        };

        let stranger = node(2);
        let at = serve(&stranger).await;
        survived("same migration key", a.migrate(id, at, options()).await).await;
        assert!(stranger.list().is_empty());

        let small = AgentNode::new(
            LiveLimits {
                max_memory_bytes: 1000,
                ..LiveLimits::default()
            },
            key(1),
        )
        .expect("node");
        let at = serve(&small).await;
        survived("memory too large", a.migrate(id, at, options()).await).await;

        let full = AgentNode::new(
            LiveLimits {
                max_agents: 0,
                ..LiveLimits::default()
            },
            key(1),
        )
        .expect("node");
        let at = serve(&full).await;
        survived("too many agents", a.migrate(id, at, options()).await).await;

        let at = serve(&a).await;
        survived("already exists", a.migrate(id, at, options()).await).await;
    }

    #[test]
    fn short_keys_are_refused() {
        assert!(MigrationKey::from_secret(b"password").is_err());
    }

    /// Answer everything up to the commit like a real target, then apply `on_commit` to
    /// the commit and `on_status` to later status queries.
    async fn fake_target(on_commit: Option<Response>, on_status: fn() -> Response) -> SocketAddr {
        let (transport, address) = listen().await;
        tokio::spawn(async move {
            let key = key(1).expect("key");
            let mut on_commit = on_commit;
            loop {
                let connection = transport.accept().await.expect("accept");
                let opening = read_opening(&connection, HANDSHAKE_TIMEOUT).await;
                let Ok(Opening::Session { id, nonce }) = opening else {
                    panic!("no session opening");
                };
                let (_session, moves) = tokio::sync::mpsc::channel(1);
                let mut channel = SecureChannel::accept(connection, moves, id, nonce, &key)
                    .await
                    .expect("handshake");
                while let Ok(request) = channel.receive::<Request>(HANDSHAKE_TIMEOUT).await {
                    let response = match request {
                        Request::Finalize { .. } => Response::Ready,
                        Request::Commit { .. } => match on_commit.take() {
                            Some(response) => response,
                            None => break,
                        },
                        Request::Status => on_status(),
                        _ => Response::Ok,
                    };
                    let _ = channel.send(&response).await;
                }
                channel.close();
            }
        });
        address
    }

    fn impatient() -> MigrationOptions {
        MigrationOptions {
            timeout: Duration::from_secs(2),
            ..MigrationOptions::default()
        }
    }

    #[cfg_attr(miri, ignore)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_lost_commit_is_settled_by_asking() {
        let a = node(1);
        let id = a.launch(module(COUNTER)).await.expect("launch");
        let aborted = fake_target(None, || Response::Aborted).await;
        assert!(matches!(
            a.migrate(id, aborted, impatient()).await,
            Err(LiveError::Refused(_))
        ));
        wait_for(&a, id, |i| i.status == AgentStatus::Running).await;

        let committed = fake_target(None, || Response::Committed).await;
        a.migrate(id, committed, impatient()).await.expect("moved");
        assert!(a.list().is_empty());
    }

    #[cfg_attr(miri, ignore)]
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unknown_outcome_never_runs_the_agent_twice() {
        let a = node(1);
        let id = a.launch(module(COUNTER)).await.expect("launch");
        let silent = fake_target(None, || Response::Ok).await;
        assert!(matches!(
            a.migrate(id, silent, impatient()).await,
            Err(LiveError::InDoubt(_))
        ));
        let steps = a.get(id).expect("kept").steps;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let info = a.get(id).expect("kept");
        assert_eq!((info.status, info.steps), (AgentStatus::InDoubt, steps));
        a.resume(id).expect("operator decides");
        wait_for(&a, id, |i| i.steps > steps).await;
    }

    /// Drive a real target by hand up to the point where the agent is ready.
    async fn deliver(source: &AgentNode, target: SocketAddr) -> (Link, Uuid) {
        let mut agent = LiveAgent::launch(Uuid::new_v4(), module(COUNTER), &LiveLimits::default())
            .expect("launch");
        agent.step().expect("step");
        let migration = *Uuid::new_v4().as_bytes();
        let timeout = Duration::from_secs(10);
        let mut link = source
            .connect(migration, target, timeout)
            .await
            .expect("connect");
        let state = encode(&agent.capture_state().expect("capture")).expect("encode");
        let memories = agent.memory_sizes();
        for request in [
            Request::Prepare {
                agent: agent.id(),
                module_len: agent.module().len() as u64,
                memories: memories.clone(),
            },
            Request::Module(agent.module().to_vec()),
            Request::Compile {
                module_digest: sha256([agent.module().as_slice()]),
            },
        ] {
            link.expect_ok(&request).await.expect("accepted");
        }
        let pages = agent.changed_pages(&mut Vec::new());
        link.send_pages(pages).await.expect("accepted");
        let state_frame = Request::State(state.clone());
        link.expect_ok(&state_frame).await.expect("accepted");
        let finalize = Request::Finalize {
            memories,
            memory_digest: sha256(agent.memory_contents()),
            state_digest: sha256([state.as_slice()]),
        };
        assert!(matches!(link.call(&finalize).await, Ok(Response::Ready)));
        (link, agent.id())
    }

    #[cfg_attr(miri, ignore)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_status_query_forbids_a_later_commit() {
        let (a, b) = (node(1), node(1));
        let at_b = serve(&b).await;
        let (mut link, id) = deliver(&a, at_b).await;
        assert_eq!(b.get(id).expect("ready").status, AgentStatus::Arriving);
        assert!(b.resume(id).is_err() && b.stop(id).is_err());

        let asked = a
            .resolve(link.channel.id(), at_b, Duration::from_secs(5))
            .await;
        assert!(matches!(asked, Err(LiveError::Refused(_))));
        assert!(b.list().is_empty());
        let commit = link.call(&Request::Commit { run: true }).await;
        assert!(matches!(commit, Ok(Response::Refused(_))), "{commit:?}");
        assert!(b.list().is_empty());
    }

    #[cfg_attr(miri, ignore)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_commit_is_remembered() {
        let (a, b) = (node(1), node(1));
        let at_b = serve(&b).await;
        let (mut link, id) = deliver(&a, at_b).await;
        let commit = link.call(&Request::Commit { run: true }).await;
        assert!(matches!(commit, Ok(Response::Committed)));
        a.resolve(link.channel.id(), at_b, Duration::from_secs(5))
            .await
            .expect("committed");
        wait_for(&b, id, |i| i.steps > 5).await;
    }

    /// 3 MiB of incompressible memory: more than one connection carries in tests.
    #[cfg_attr(miri, ignore)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_large_agent_moves_over_several_connections() {
        let text = r#"(module (memory (export "memory") 48) (global $n (mut i32) (i32.const 0))
            (func (export "mielin_init") (local $p i32) (local $x i32)
              (local.set $x (i32.const 88172645))
              (loop $next
                (local.set $x (i32.xor (local.get $x) (i32.shl (local.get $x) (i32.const 13))))
                (local.set $x (i32.xor (local.get $x) (i32.shr_u (local.get $x) (i32.const 17))))
                (local.set $x (i32.xor (local.get $x) (i32.shl (local.get $x) (i32.const 5))))
                (i32.store (local.get $p) (local.get $x))
                (local.set $p (i32.add (local.get $p) (i32.const 4)))
                (br_if $next (i32.lt_u (local.get $p) (i32.const 3145728)))))
            (func (export "mielin_step") (result i32)
              (global.set $n (i32.add (global.get $n) (i32.const 4100)))
              (i32.store (i32.and (global.get $n) (i32.const 0x1ffffc)) (global.get $n))
              (i32.const 1)))"#;
        let (a, b) = (node(1), node(1));
        let at_b = serve(&b).await;
        let id = a.launch(module(text)).await.expect("launch");
        // The checksums make the target verify every byte.
        let report = a
            .migrate(id, at_b, MigrationOptions::default())
            .await
            .expect("migrate");
        assert!(report.bytes_sent > 3 << 20);
        let steps = b.get(id).expect("arrived").steps;
        wait_for(&b, id, |i| i.steps > steps).await;
        assert!(lock(&b.inner.sessions).len() <= 1);
    }
}
