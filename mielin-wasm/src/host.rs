//! Host functions and capabilities

use crate::system::{HasSystemState, SystemHostFunctions, SystemImage, SystemState};
use crate::wasi::WasiContext;
use mielin_hal::capabilities::HardwareCapabilities;
use mielin_tensor::{Tensor, TensorRuntime};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use wasmtime::{Caller, Linker, StoreLimits};

/// Host state accessible to WASM agents
pub struct HostState {
    tensor_runtime: Arc<TensorRuntime>,
    tensors: Arc<Mutex<TensorStore>>,
    system_state: SystemState,
    wasi_context: Option<Arc<WasiContext>>,
    limits: StoreLimits,
}

impl HostState {
    pub fn new(capabilities: HardwareCapabilities) -> Self {
        Self {
            tensor_runtime: Arc::new(TensorRuntime::new(capabilities)),
            tensors: Arc::new(Mutex::new(TensorStore::new())),
            system_state: SystemState::new(),
            wasi_context: None,
            limits: StoreLimits::default(),
        }
    }

    /// Create with a specific random seed for deterministic execution
    pub fn with_seed(capabilities: HardwareCapabilities, seed: u64) -> Self {
        Self {
            tensor_runtime: Arc::new(TensorRuntime::new(capabilities)),
            tensors: Arc::new(Mutex::new(TensorStore::new())),
            system_state: SystemState::with_seed(seed),
            wasi_context: None,
            limits: StoreLimits::default(),
        }
    }

    /// Create with WASI support
    pub fn with_wasi(capabilities: HardwareCapabilities, wasi: WasiContext) -> Self {
        Self {
            tensor_runtime: Arc::new(TensorRuntime::new(capabilities)),
            tensors: Arc::new(Mutex::new(TensorStore::new())),
            system_state: SystemState::new(),
            wasi_context: Some(Arc::new(wasi)),
            limits: StoreLimits::default(),
        }
    }

    /// Create with WASI support and custom seed
    pub fn with_wasi_and_seed(
        capabilities: HardwareCapabilities,
        wasi: WasiContext,
        seed: u64,
    ) -> Self {
        Self {
            tensor_runtime: Arc::new(TensorRuntime::new(capabilities)),
            tensors: Arc::new(Mutex::new(TensorStore::new())),
            system_state: SystemState::with_seed(seed),
            wasi_context: Some(Arc::new(wasi)),
            limits: StoreLimits::default(),
        }
    }

    pub fn tensor_runtime(&self) -> &TensorRuntime {
        &self.tensor_runtime
    }

    pub fn tensors(&self) -> &Arc<Mutex<TensorStore>> {
        &self.tensors
    }

    pub fn system_state(&self) -> &SystemState {
        &self.system_state
    }

    pub fn wasi_context(&self) -> Option<&Arc<WasiContext>> {
        self.wasi_context.as_ref()
    }

    pub(crate) fn set_limits(&mut self, limits: StoreLimits, max_tensor_elements: usize) {
        self.limits = limits;
        lock(&self.tensors).max_elements = max_tensor_elements;
    }

    pub(crate) fn limits_mut(&mut self) -> &mut StoreLimits {
        &mut self.limits
    }

    /// Capture the host-side state an agent can observe.
    pub(crate) fn capture_image(&self) -> HostImage {
        let store = lock(&self.tensors);
        let mut tensors: Vec<TensorImage> = store
            .tensors
            .iter()
            .map(|(id, tensor)| TensorImage {
                id: *id,
                shape: tensor.shape().to_vec(),
                bits: tensor.data().iter().map(|v| v.to_bits()).collect(),
            })
            .collect();
        tensors.sort_by_key(|t| t.id);
        HostImage {
            tensors,
            next_tensor_id: store.next_id,
            system: self.system_state.capture_image(),
        }
    }

    /// Replace the host-side state with a captured one.
    pub(crate) fn restore_image(&self, image: HostImage) -> Result<(), String> {
        let mut store = lock(&self.tensors);
        store.clear();
        for TensorImage { id, shape, bits } in image.tensors {
            if id == 0 || id >= image.next_tensor_id {
                return Err("tensor identifier out of range".to_string());
            }
            if !store.can_hold(&shape) {
                return Err("tensor limit exceeded".to_string());
            }
            let data = bits.into_iter().map(f32::from_bits).collect();
            let tensor =
                Tensor::from_vec(data, shape).ok_or("tensor data does not match its shape")?;
            store.tensors.insert(id, tensor);
        }
        store.next_id = image.next_tensor_id;
        drop(store);
        self.system_state.restore_image(image.system);
        Ok(())
    }
}

fn lock(tensors: &Mutex<TensorStore>) -> std::sync::MutexGuard<'_, TensorStore> {
    tensors
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TensorImage {
    id: u32,
    shape: Vec<usize>,
    bits: Vec<u32>,
}

/// Host-side agent state in transferable form.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct HostImage {
    tensors: Vec<TensorImage>,
    next_tensor_id: u32,
    system: SystemImage,
}

impl HasSystemState for HostState {
    fn system_state(&self) -> &SystemState {
        &self.system_state
    }
}

/// Storage for tensors created by WASM agents
pub struct TensorStore {
    tensors: HashMap<u32, Tensor<f32>>,
    next_id: u32,
    max_elements: usize,
}

impl TensorStore {
    pub fn new() -> Self {
        Self {
            tensors: HashMap::new(),
            next_id: 1,
            max_elements: usize::MAX,
        }
    }

    /// Whether a further tensor of this shape fits the element limit.
    fn can_hold(&self, shape: &[usize]) -> bool {
        let used: usize = self.tensors.values().map(|t| t.data().len()).sum();
        shape
            .iter()
            .try_fold(1usize, |n, d| n.checked_mul(*d))
            .and_then(|n| n.checked_add(used))
            .is_some_and(|n| n <= self.max_elements)
    }

    pub fn allocate(&mut self, tensor: Tensor<f32>) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        self.tensors.insert(id, tensor);
        id
    }

    pub fn get(&self, id: u32) -> Option<&Tensor<f32>> {
        self.tensors.get(&id)
    }

    pub fn remove(&mut self, id: u32) -> Option<Tensor<f32>> {
        self.tensors.remove(&id)
    }

    pub fn clear(&mut self) {
        self.tensors.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.tensors.is_empty()
    }

    pub fn len(&self) -> usize {
        self.tensors.len()
    }
}

impl Default for TensorStore {
    fn default() -> Self {
        Self::new()
    }
}

/// Host functions exposed to WASM agents
pub struct HostFunctions;

impl HostFunctions {
    /// Register all host functions with the Wasmtime linker
    pub fn register(linker: &mut Linker<HostState>) -> anyhow::Result<()> {
        // System host functions (time, random, env, process)
        SystemHostFunctions::register(linker)?;

        // WASI functions (if needed, will be conditionally available)
        // WASI functions are registered separately via register_wasi_functions
        // when a WasiContext is provided

        // Hardware capability queries
        linker.func_wrap(
            "mielin",
            "tensor_supports_sve2",
            |caller: Caller<'_, HostState>| caller.data().tensor_runtime().supports_sve2() as i32,
        )?;

        linker.func_wrap(
            "mielin",
            "tensor_supports_neon",
            |caller: Caller<'_, HostState>| caller.data().tensor_runtime().supports_neon() as i32,
        )?;

        linker.func_wrap(
            "mielin",
            "tensor_supports_avx2",
            |caller: Caller<'_, HostState>| caller.data().tensor_runtime().supports_avx2() as i32,
        )?;

        // Tensor creation
        linker.func_wrap(
            "mielin",
            "tensor_zeros",
            |mut caller: Caller<'_, HostState>, shape_ptr: i32, shape_len: i32| -> i32 {
                let memory = match caller.get_export("memory") {
                    Some(wasmtime::Extern::Memory(mem)) => mem,
                    _ => return 0,
                };

                let shape_offset = shape_ptr as usize;
                let shape_size = (shape_len as usize) * 4; // u32 = 4 bytes

                let data = memory.data(&caller);
                if shape_offset + shape_size > data.len() {
                    return 0;
                }

                let (chunks, _remainder) =
                    data[shape_offset..shape_offset + shape_size].as_chunks::<4>();
                let shape: Vec<usize> = chunks
                    .iter()
                    .map(|chunk| {
                        u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as usize
                    })
                    .collect();

                let mut store = caller
                    .data()
                    .tensors()
                    .lock()
                    .expect("Tensor store lock poisoned");
                if !store.can_hold(&shape) {
                    return 0;
                }
                let tensor = Tensor::zeros(shape);
                store.allocate(tensor) as i32
            },
        )?;

        linker.func_wrap(
            "mielin",
            "tensor_ones",
            |mut caller: Caller<'_, HostState>, shape_ptr: i32, shape_len: i32| -> i32 {
                let memory = match caller.get_export("memory") {
                    Some(wasmtime::Extern::Memory(mem)) => mem,
                    _ => return 0,
                };

                let shape_offset = shape_ptr as usize;
                let shape_size = (shape_len as usize) * 4;

                let data = memory.data(&caller);
                if shape_offset + shape_size > data.len() {
                    return 0;
                }

                let (chunks, _remainder) =
                    data[shape_offset..shape_offset + shape_size].as_chunks::<4>();
                let shape: Vec<usize> = chunks
                    .iter()
                    .map(|chunk| {
                        u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as usize
                    })
                    .collect();

                let mut store = caller
                    .data()
                    .tensors()
                    .lock()
                    .expect("Tensor store lock poisoned");
                if !store.can_hold(&shape) {
                    return 0;
                }
                let tensor = Tensor::ones(shape);
                store.allocate(tensor) as i32
            },
        )?;

        // Tensor operations
        linker.func_wrap(
            "mielin",
            "tensor_dot",
            |mut caller: Caller<'_, HostState>, a_id: i32, b_id: i32, result_ptr: i32| -> i32 {
                let store_guard = caller
                    .data()
                    .tensors()
                    .lock()
                    .expect("Tensor store lock poisoned");

                let a = match store_guard.get(a_id as u32) {
                    Some(t) => t,
                    None => return 0,
                };
                let b = match store_guard.get(b_id as u32) {
                    Some(t) => t,
                    None => return 0,
                };

                let result = match caller.data().tensor_runtime().ops().dot(a, b) {
                    Some(r) => r,
                    None => return 0,
                };

                drop(store_guard);

                let memory = match caller.get_export("memory") {
                    Some(wasmtime::Extern::Memory(mem)) => mem,
                    _ => return 0,
                };

                let offset = result_ptr as usize;
                let data = memory.data_mut(&mut caller);
                if offset + 4 > data.len() {
                    return 0;
                }

                data[offset..offset + 4].copy_from_slice(&result.to_le_bytes());
                1
            },
        )?;

        linker.func_wrap(
            "mielin",
            "tensor_add",
            |caller: Caller<'_, HostState>, a_id: i32, b_id: i32| -> i32 {
                let mut store_guard = caller
                    .data()
                    .tensors()
                    .lock()
                    .expect("Tensor store lock poisoned");

                let a = match store_guard.get(a_id as u32) {
                    Some(t) => t.clone(),
                    None => return 0,
                };
                let b = match store_guard.get(b_id as u32) {
                    Some(t) => t.clone(),
                    None => return 0,
                };

                if !store_guard.can_hold(a.shape()) {
                    return 0;
                }

                let result = match caller.data().tensor_runtime().ops().add(&a, &b) {
                    Some(r) => r,
                    None => return 0,
                };

                store_guard.allocate(result) as i32
            },
        )?;

        linker.func_wrap(
            "mielin",
            "tensor_matmul",
            |caller: Caller<'_, HostState>, a_id: i32, b_id: i32| -> i32 {
                let mut store_guard = caller
                    .data()
                    .tensors()
                    .lock()
                    .expect("Tensor store lock poisoned");

                let a = match store_guard.get(a_id as u32) {
                    Some(t) => t.clone(),
                    None => return 0,
                };
                let b = match store_guard.get(b_id as u32) {
                    Some(t) => t.clone(),
                    None => return 0,
                };

                if let ([rows, _], [_, cols]) = (a.shape(), b.shape()) {
                    if !store_guard.can_hold(&[*rows, *cols]) {
                        return 0;
                    }
                }

                let result = match caller.data().tensor_runtime().ops().matmul(&a, &b) {
                    Some(r) => r,
                    None => return 0,
                };

                store_guard.allocate(result) as i32
            },
        )?;

        // Tensor introspection
        linker.func_wrap(
            "mielin",
            "tensor_get_shape",
            |mut caller: Caller<'_, HostState>,
             tensor_id: i32,
             shape_ptr: i32,
             max_dims: i32|
             -> i32 {
                let store_guard = caller
                    .data()
                    .tensors()
                    .lock()
                    .expect("Tensor store lock poisoned");

                let tensor = match store_guard.get(tensor_id as u32) {
                    Some(t) => t,
                    None => return 0,
                };

                let shape: Vec<usize> = tensor.shape().to_vec();
                let dims_to_copy = shape.len().min(max_dims as usize);

                drop(store_guard);

                let memory = match caller.get_export("memory") {
                    Some(wasmtime::Extern::Memory(mem)) => mem,
                    _ => return 0,
                };

                let offset = shape_ptr as usize;
                let data = memory.data_mut(&mut caller);
                if offset + dims_to_copy * 4 > data.len() {
                    return 0;
                }

                for (i, &dim) in shape.iter().take(dims_to_copy).enumerate() {
                    let bytes = (dim as u32).to_le_bytes();
                    data[offset + i * 4..offset + (i + 1) * 4].copy_from_slice(&bytes);
                }

                dims_to_copy as i32
            },
        )?;

        linker.func_wrap(
            "mielin",
            "tensor_free",
            |caller: Caller<'_, HostState>, tensor_id: i32| -> i32 {
                let mut store_guard = caller
                    .data()
                    .tensors()
                    .lock()
                    .expect("Tensor store lock poisoned");
                if store_guard.remove(tensor_id as u32).is_some() {
                    1
                } else {
                    0
                }
            },
        )?;

        Ok(())
    }
}
