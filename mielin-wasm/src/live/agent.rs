//! A single live agent: launching, stepping, capturing and restoring.

use super::instrument::instrument;
use super::LiveError;
use crate::executor::WasmExecutor;
use crate::host::{HostImage, HostState};
use mielin_hal::capabilities::HardwareCapabilities;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;
use wasmtime::{
    Config, Global, Instance, Memory, Module, Store, StoreLimitsBuilder, TypedFunc, Val,
};

/// Granularity of memory transfers.
pub(super) const PAGE: usize = 4096;
/// Size of a WebAssembly page, the unit of memory growth.
const WASM_PAGE: usize = 65536;

/// Resource limits applied to every live agent, local or arriving.
#[derive(Debug, Clone)]
pub struct LiveLimits {
    /// Largest accepted module.
    pub max_module_bytes: usize,
    /// Largest total of all linear memories.
    pub max_memory_bytes: usize,
    /// Largest total number of tensor elements held on the host side.
    pub max_tensor_elements: usize,
    /// Largest serialized state apart from linear memory.
    pub max_state_bytes: usize,
    /// Execution budget of one step; exceeding it fails the agent.
    pub step_fuel: u64,
    /// Largest number of agents on one node.
    pub max_agents: usize,
}

impl Default for LiveLimits {
    fn default() -> Self {
        Self {
            max_module_bytes: 32 << 20,
            max_memory_bytes: 256 << 20,
            max_tensor_elements: 16 << 20,
            max_state_bytes: 96 << 20,
            step_fuel: 1_000_000_000,
            max_agents: 256,
        }
    }
}

/// What the agent asked for at the end of a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepOutcome {
    /// Run the next step after this delay, which may be zero.
    Continue(Duration),
    /// The agent is done.
    Finished,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
enum GlobalValue {
    I32(i32),
    I64(i64),
    F32(u32),
    F64(u64),
    V128(u128),
}

/// Everything except the module and linear memory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct AgentState {
    pub steps: u64,
    pub finished: bool,
    globals: Vec<GlobalValue>,
    host: HostImage,
}

/// A page of one memory: memory index, page number, contents.
pub(super) type Page = (u32, u64, Vec<u8>);

/// Create the engine used for live agents.
pub(super) fn live_executor() -> Result<WasmExecutor, LiveError> {
    let mut config = Config::new();
    config.wasm_multi_memory(true);
    config.wasm_multi_value(true);
    config.consume_fuel(true);
    WasmExecutor::with_config(config, HardwareCapabilities::NONE)
        .map_err(|e| LiveError::Execution(e.to_string()))
}

/// A compiled module, ready to become an agent.
pub(super) struct Compiled {
    wasm: Arc<Vec<u8>>,
    module: Module,
    memories: Vec<String>,
    globals: Vec<String>,
}

impl Compiled {
    /// Compile for launching, or for `resuming` a captured agent.
    pub fn new(
        executor: &WasmExecutor,
        wasm: Arc<Vec<u8>>,
        limits: &LiveLimits,
        resuming: bool,
    ) -> Result<Self, LiveError> {
        if wasm.len() > limits.max_module_bytes {
            return Err(LiveError::Limit(format!(
                "module has {} bytes, limit is {}",
                wasm.len(),
                limits.max_module_bytes
            )));
        }
        let unsupported = |e: &dyn std::fmt::Display| LiveError::Unsupported(e.to_string());
        executor.validate(&wasm).map_err(|e| unsupported(&e))?;
        let prepared = instrument(&wasm)?;
        let code = if resuming {
            &prepared.resume
        } else {
            &prepared.launch
        };
        let module = executor.compile_module(code).map_err(|e| unsupported(&e))?;
        Ok(Self {
            wasm,
            module,
            memories: prepared.memories,
            globals: prepared.globals,
        })
    }
}

/// A running WebAssembly instance that can be captured between steps.
pub struct LiveAgent {
    id: Uuid,
    wasm: Arc<Vec<u8>>,
    store: Store<HostState>,
    step: TypedFunc<(), i32>,
    memories: Vec<Memory>,
    globals: Vec<Global>,
    step_fuel: u64,
    steps: u64,
    finished: bool,
}

fn execution(e: wasmtime::Error) -> LiveError {
    LiveError::Execution(format!("{e:#}"))
}

impl LiveAgent {
    /// Start a new agent from a module.
    pub fn launch(id: Uuid, wasm: Vec<u8>, limits: &LiveLimits) -> Result<Self, LiveError> {
        Self::launch_with(&live_executor()?, id, Arc::new(wasm), limits)
    }

    pub(super) fn launch_with(
        executor: &WasmExecutor,
        id: Uuid,
        wasm: Arc<Vec<u8>>,
        limits: &LiveLimits,
    ) -> Result<Self, LiveError> {
        let compiled = Compiled::new(executor, wasm, limits, false)?;
        let (mut agent, instance) = Self::instantiate(executor, id, compiled, limits)?;
        for name in ["_initialize", "mielin_init"] {
            if instance.get_func(&mut agent.store, name).is_none() {
                continue;
            }
            let init = instance
                .get_typed_func::<(), ()>(&mut agent.store, name)
                .map_err(|_| LiveError::Unsupported(format!("{name} must be () -> ()")))?;
            agent.store.set_fuel(limits.step_fuel).map_err(execution)?;
            init.call(&mut agent.store, ()).map_err(execution)?;
        }
        Ok(agent)
    }

    fn instantiate(
        executor: &WasmExecutor,
        id: Uuid,
        prepared: Compiled,
        limits: &LiveLimits,
    ) -> Result<(Self, Instance), LiveError> {
        let mut host = HostState::new(HardwareCapabilities::NONE);
        // The limiter works per memory; the total is bounded by dividing the budget.
        host.set_limits(
            StoreLimitsBuilder::new()
                .memory_size(limits.max_memory_bytes / prepared.memories.len().max(1))
                .memories(prepared.memories.len())
                .instances(1)
                .table_elements(1 << 20)
                .build(),
            limits.max_tensor_elements,
        );
        let mut store = Store::new(executor.engine(), host);
        store.limiter(|host| host.limits_mut());
        store.set_fuel(limits.step_fuel).map_err(execution)?;

        let instance = executor
            .linker()
            .instantiate(&mut store, &prepared.module)
            .map_err(execution)?;
        let step = instance
            .get_typed_func::<(), i32>(&mut store, "mielin_step")
            .map_err(|_| {
                LiveError::Unsupported("export mielin_step: () -> i32 is missing".into())
            })?;
        let missing = || LiveError::Unsupported("instrumented export is missing".into());
        let memories = prepared
            .memories
            .iter()
            .map(|n| instance.get_memory(&mut store, n).ok_or_else(missing))
            .collect::<Result<Vec<_>, _>>()?;
        let globals = prepared
            .globals
            .iter()
            .map(|n| instance.get_global(&mut store, n).ok_or_else(missing))
            .collect::<Result<Vec<_>, _>>()?;

        let agent = Self {
            id,
            wasm: prepared.wasm,
            store,
            step,
            memories,
            globals,
            step_fuel: limits.step_fuel,
            steps: 0,
            finished: false,
        };
        Ok((agent, instance))
    }

    /// Rebuild an agent from captured state. `compiled` must be made for resuming.
    pub(super) fn restore(
        executor: &WasmExecutor,
        id: Uuid,
        compiled: Compiled,
        memories: &[Vec<u8>],
        state: AgentState,
        limits: &LiveLimits,
    ) -> Result<Self, LiveError> {
        let invalid = |m: &str| LiveError::InvalidState(m.to_string());
        let (mut agent, _) = Self::instantiate(executor, id, compiled, limits)?;
        if memories.len() != agent.memories.len() || state.globals.len() != agent.globals.len() {
            return Err(invalid("state does not belong to this module"));
        }
        for (memory, data) in agent.memories.iter().zip(memories) {
            let current = memory.data_size(&agent.store);
            if data.len() < current || data.len() % WASM_PAGE != 0 {
                return Err(invalid("impossible memory size"));
            }
            memory
                .grow(
                    &mut agent.store,
                    ((data.len() - current) / WASM_PAGE) as u64,
                )
                .map_err(|e| LiveError::Limit(e.to_string()))?;
            memory.data_mut(&mut agent.store).copy_from_slice(data);
        }
        for (global, value) in agent.globals.iter().zip(&state.globals) {
            let value = match *value {
                GlobalValue::I32(v) => Val::I32(v),
                GlobalValue::I64(v) => Val::I64(v),
                GlobalValue::F32(v) => Val::F32(v),
                GlobalValue::F64(v) => Val::F64(v),
                GlobalValue::V128(v) => Val::V128(v.into()),
            };
            global
                .set(&mut agent.store, value)
                .map_err(|_| invalid("global has the wrong type"))?;
        }
        agent
            .store
            .data()
            .restore_image(state.host)
            .map_err(LiveError::InvalidState)?;
        agent.steps = state.steps;
        agent.finished = state.finished;
        Ok(agent)
    }

    /// Run one step.
    pub fn step(&mut self) -> Result<StepOutcome, LiveError> {
        if self.finished {
            return Ok(StepOutcome::Finished);
        }
        self.store.set_fuel(self.step_fuel).map_err(execution)?;
        let code = self.step.call(&mut self.store, ()).map_err(execution)?;
        self.steps += 1;
        match code {
            -1 => {
                self.finished = true;
                Ok(StepOutcome::Finished)
            }
            delay if delay >= 0 => Ok(StepOutcome::Continue(Duration::from_millis(delay as u64))),
            code => Err(LiveError::Execution(format!("agent returned {code}"))),
        }
    }

    /// Identifier, preserved across migrations.
    pub fn id(&self) -> Uuid {
        self.id
    }

    /// Steps run so far on all nodes together.
    pub fn steps(&self) -> u64 {
        self.steps
    }

    /// Whether the agent declared itself finished.
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Total size of all linear memories.
    pub fn memory_bytes(&self) -> usize {
        self.memories.iter().map(|m| m.data_size(&self.store)).sum()
    }

    /// Contents of the first linear memory.
    pub fn memory(&self) -> &[u8] {
        self.memories.first().map_or(&[], |m| m.data(&self.store))
    }

    pub(super) fn module(&self) -> &Arc<Vec<u8>> {
        &self.wasm
    }

    pub(super) fn memory_sizes(&self) -> Vec<u64> {
        self.memories
            .iter()
            .map(|m| m.data_size(&self.store) as u64)
            .collect()
    }

    pub(super) fn memory_contents(&self) -> impl Iterator<Item = &[u8]> {
        self.memories.iter().map(|m| m.data(&self.store))
    }

    /// Bring `shadow` up to date and return the pages that differed from it.
    pub(super) fn changed_pages(&self, shadow: &mut Vec<Vec<u8>>) -> Vec<Page> {
        shadow.resize(self.memories.len(), Vec::new());
        let mut changed = Vec::new();
        for (index, (memory, old)) in self.memories.iter().zip(shadow).enumerate() {
            let data = memory.data(&self.store);
            old.resize(data.len(), 0);
            for (number, (new, old)) in data.chunks(PAGE).zip(old.chunks_mut(PAGE)).enumerate() {
                if new != old {
                    old.copy_from_slice(new);
                    changed.push((index as u32, number as u64, new.to_vec()));
                }
            }
        }
        changed
    }

    pub(super) fn capture_state(&mut self) -> Result<AgentState, LiveError> {
        let mut globals = Vec::with_capacity(self.globals.len());
        for global in &self.globals {
            globals.push(match global.get(&mut self.store) {
                Val::I32(v) => GlobalValue::I32(v),
                Val::I64(v) => GlobalValue::I64(v),
                Val::F32(v) => GlobalValue::F32(v),
                Val::F64(v) => GlobalValue::F64(v),
                Val::V128(v) => GlobalValue::V128(v.as_u128()),
                _ => return Err(LiveError::Unsupported("reference-typed global".into())),
            });
        }
        Ok(AgentState {
            steps: self.steps,
            finished: self.finished,
            globals,
            host: self.store.data().capture_image(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_agents::{module, BUSY};
    use super::*;

    fn launch(text: &str) -> Result<LiveAgent, LiveError> {
        LiveAgent::launch(Uuid::new_v4(), module(text), &LiveLimits::default())
    }

    fn fork(agent: &mut LiveAgent) -> LiveAgent {
        let memories: Vec<Vec<u8>> = agent.memory_contents().map(<[u8]>::to_vec).collect();
        let state = agent.capture_state().expect("capture");
        let state = super::super::channel::encode(&state).expect("encode");
        let (executor, limits) = (live_executor().expect("engine"), LiveLimits::default());
        LiveAgent::restore(
            &executor,
            agent.id(),
            Compiled::new(&executor, agent.module().clone(), &limits, true).expect("compile"),
            &memories,
            super::super::channel::decode(&state).expect("decode"),
            &limits,
        )
        .expect("restore")
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn a_restored_agent_continues_identically() {
        let mut original = launch(BUSY).expect("launch");
        for _ in 0..25 {
            original.step().expect("step");
        }
        let mut moved = fork(&mut original);
        for _ in 0..60 {
            original.step().expect("step");
            moved.step().expect("step");
        }
        assert_eq!(original.steps(), 85);
        assert_eq!(moved.steps(), 85);
        assert!(original.memory_contents().eq(moved.memory_contents()));
        // Started once, on the first node only.
        assert_eq!(moved.memory()[28..32], 1i32.to_le_bytes());
        assert_eq!(moved.memory()[8..16], 85i64.to_le_bytes());
        // The random stream really was in use, so equality above means something.
        assert!(moved.memory()[4096..].iter().filter(|b| **b != 0).count() > 200);
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn changed_pages_reproduce_memory() {
        let mut agent = launch(BUSY).expect("launch");
        let mut shadow = Vec::new();
        agent.changed_pages(&mut shadow);
        for _ in 0..20 {
            agent.step().expect("step");
        }
        let changed = agent.changed_pages(&mut shadow);
        assert!(!changed.is_empty() && changed.len() * PAGE < agent.memory_bytes());
        assert!(agent.memory_contents().eq(shadow.iter().map(Vec::as_slice)));
        assert!(agent.changed_pages(&mut shadow).is_empty());
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn monotonic_time_does_not_go_backwards() {
        let mut agent = launch(BUSY).expect("launch");
        std::thread::sleep(Duration::from_millis(30));
        let before = agent.store.data().system_state().monotonic_nanos();
        let id = agent.store.data().system_state().instance_id();
        let moved = fork(&mut agent);
        assert!(moved.store.data().system_state().monotonic_nanos() >= before);
        assert_eq!(moved.store.data().system_state().instance_id(), id);
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn modules_with_uncapturable_state_are_refused() {
        let step = r#"(func (export "mielin_step") (result i32) (i32.const 0))"#;
        for part in [
            "",
            r#"(table $t 2 funcref) (func (table.set $t (i32.const 0) (ref.null func)))"#,
            r#"(global (mut funcref) (ref.null func))"#,
            r#"(memory 1) (data $d "x") (func (data.drop $d))"#,
            r#"(memory (export "__mielin_live_memory_0") 1)"#,
            r#"(memory 1 1 shared)"#,
        ] {
            // The first entry lacks the step function, the others have it.
            let step = if part.is_empty() { "" } else { step };
            assert!(
                matches!(
                    launch(&format!("(module {part} {step})")),
                    Err(LiveError::Unsupported(_))
                ),
                "accepted: {part}"
            );
        }
        assert!(launch(&format!("(module {step})")).is_ok());
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn limits_hold() {
        let mut endless = launch(
            r#"(module (func (export "mielin_step") (result i32) (loop (br 0)) (i32.const 0)))"#,
        )
        .expect("launch");
        assert!(matches!(endless.step(), Err(LiveError::Execution(_))));

        let mut greedy = launch(
            r#"(module (import "mielin" "tensor_ones" (func $ones (param i32 i32) (result i32)))
                 (memory (export "memory") 1)
                 (func (export "mielin_step") (result i32)
                   (i32.store (i32.const 0) (i32.const 0x7fffffff))
                   (i32.store (i32.const 4) (i32.const 0x7fffffff))
                   (if (memory.grow (i32.const 60000)) (then))
                   (if (result i32) (call $ones (i32.const 0) (i32.const 2))
                     (then (i32.const -7)) (else (i32.const -1)))))"#,
        )
        .expect("launch");
        assert_eq!(greedy.step().expect("step"), StepOutcome::Finished);
        assert_eq!(greedy.memory_bytes(), 65536);
    }

    #[cfg_attr(miri, ignore)]
    #[test]
    fn foreign_state_is_refused() {
        let mut agent = launch(BUSY).expect("launch");
        let state = agent.capture_state().expect("capture");
        let restore = |memories: &[Vec<u8>], state| {
            let (executor, limits) = (live_executor().expect("engine"), LiveLimits::default());
            let module = agent.module().clone();
            let compiled = Compiled::new(&executor, module, &limits, true).expect("compile");
            LiveAgent::restore(
                &executor,
                Uuid::new_v4(),
                compiled,
                memories,
                state,
                &limits,
            )
        };
        assert!(restore(&[], state.clone()).is_err());
        assert!(restore(&[vec![0; 7], vec![0; 65536]], state.clone()).is_err());
        let mut fewer = state;
        fewer.globals.pop();
        assert!(restore(&[vec![0; 131072], vec![0; 65536]], fewer).is_err());
    }
}
