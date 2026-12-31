//! Migration frames and reassembly on the receiving side.

use super::agent::{AgentState, LiveLimits, Page, PAGE};
use super::channel::decode;
use super::LiveError;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use uuid::Uuid;

/// Bulk data per frame.
pub(super) const CHUNK: usize = 13 * PAGE;
/// Pages per frame.
/// Leaves room for the numbers in front of each page.
pub(super) const PAGES_PER_FRAME: usize = CHUNK / PAGE;

pub(super) type Digest = [u8; 32];

#[derive(Serialize, Deserialize)]
pub(super) enum Request {
    /// Announce an agent. Nothing is allocated before the limits were checked.
    Prepare {
        agent: Uuid,
        module_len: u64,
        memories: Vec<u64>,
    },
    /// Next part of the module.
    Module(Vec<u8>),
    /// The module is complete. Compile it while the agent still runs at the source.
    Compile { module_digest: Digest },
    /// Pages in the order they were captured; later ones win.
    Pages(Vec<Page>),
    /// Next part of the encoded [`AgentState`].
    State(Vec<u8>),
    /// Everything was sent: rebuild the agent, but do not run it yet.
    Finalize {
        memories: Vec<u64>,
        memory_digest: Digest,
        state_digest: Digest,
    },
    /// Hand over responsibility. `run` is false for an agent that was paused.
    Commit { run: bool },
    /// Ask how the migration ended. Ends it if it is still undecided.
    Status,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) enum Response {
    Ok,
    Ready,
    Committed,
    Aborted,
    Refused(String),
}

impl Response {
    pub fn refused(reason: &impl std::fmt::Display) -> Self {
        Self::Refused(reason.to_string().chars().take(1000).collect())
    }
}

/// Digest of the parts' digests, which keeps part boundaries unambiguous.
pub(super) fn sha256<'a>(parts: impl IntoIterator<Item = &'a [u8]>) -> Digest {
    let digests: Vec<u8> = parts
        .into_iter()
        .flat_map(|part| oxicrypto_hash::Sha256.hash_fixed(part))
        .collect();
    oxicrypto_hash::Sha256.hash_fixed(&digests)
}

/// An agent under construction on the target.
pub(super) struct Incoming {
    module_len: usize,
    module: Vec<u8>,
    memories: Vec<Vec<u8>>,
    state: Vec<u8>,
    limits: LiveLimits,
}

/// The captured state of an agent, verified.
pub(super) struct Arrived {
    pub memories: Vec<Vec<u8>>,
    pub state: AgentState,
}

fn invalid(what: &str) -> LiveError {
    LiveError::InvalidState(what.to_string())
}

impl Incoming {
    pub fn new(module_len: u64, memories: &[u64], limits: &LiveLimits) -> Result<Self, LiveError> {
        let module_len = usize::try_from(module_len)
            .ok()
            .filter(|n| *n <= limits.max_module_bytes)
            .ok_or_else(|| LiveError::Limit("module too large".to_string()))?;
        let mut incoming = Self {
            module_len,
            module: Vec::new(),
            memories: Vec::new(),
            state: Vec::new(),
            limits: limits.clone(),
        };
        incoming.resize(memories)?;
        Ok(incoming)
    }

    fn resize(&mut self, sizes: &[u64]) -> Result<(), LiveError> {
        let total = sizes
            .iter()
            .try_fold(0u64, |sum, n| sum.checked_add(*n))
            .filter(|n| *n <= self.limits.max_memory_bytes as u64);
        if total.is_none() || sizes.len() > 1024 {
            return Err(LiveError::Limit("memory too large".to_string()));
        }
        self.memories.resize(sizes.len(), Vec::new());
        for (memory, size) in self.memories.iter_mut().zip(sizes) {
            if (*size as usize) < memory.len() {
                return Err(invalid("memory shrank"));
            }
            memory.resize(*size as usize, 0);
        }
        Ok(())
    }

    /// Apply memory sizes reported together with pages.
    pub fn grow(&mut self, sizes: &[u64]) -> Result<(), LiveError> {
        if sizes.len() != self.memories.len() {
            return Err(invalid("number of memories changed"));
        }
        self.resize(sizes)
    }

    pub fn module(&mut self, part: &[u8]) -> Result<(), LiveError> {
        if self.module.len() + part.len() > self.module_len {
            return Err(invalid("module longer than announced"));
        }
        self.module.extend_from_slice(part);
        Ok(())
    }

    /// Hand out the complete module.
    pub fn take_module(&mut self, digest: Digest) -> Result<Arc<Vec<u8>>, LiveError> {
        if self.module.len() != self.module_len || sha256([self.module.as_slice()]) != digest {
            return Err(invalid("module does not match its checksum"));
        }
        // Nothing may follow.
        self.module_len = 0;
        Ok(Arc::new(std::mem::take(&mut self.module)))
    }

    pub fn state(&mut self, part: &[u8]) -> Result<(), LiveError> {
        if self.state.len() + part.len() > self.limits.max_state_bytes {
            return Err(LiveError::Limit("state too large".to_string()));
        }
        self.state.extend_from_slice(part);
        Ok(())
    }

    pub fn pages(&mut self, pages: Vec<Page>) -> Result<(), LiveError> {
        for (memory, number, data) in pages {
            // A page may lie beyond the announced size if memory grew since. Grow in
            // whole pages here; `finish` sets and verifies the exact final sizes.
            let end = usize::try_from(number)
                .ok()
                .and_then(|n| n.checked_mul(PAGE))
                .and_then(|start| start.checked_add(PAGE))
                .ok_or_else(|| invalid("page out of range"))?;
            let index = memory as usize;
            if data.len() != PAGE || index >= self.memories.len() {
                return Err(invalid("malformed page"));
            }
            if end > self.memories[index].len() {
                let mut sizes: Vec<u64> = self.memories.iter().map(|m| m.len() as u64).collect();
                sizes[index] = end as u64;
                self.grow(&sizes)?;
            }
            self.memories[index][end - PAGE..end].copy_from_slice(&data);
        }
        Ok(())
    }

    pub fn finish(
        mut self,
        memories: &[u64],
        memory_digest: Digest,
        state_digest: Digest,
    ) -> Result<Arrived, LiveError> {
        self.grow(memories)?;
        if sha256(self.memories.iter().map(Vec::as_slice)) != memory_digest
            || sha256([self.state.as_slice()]) != state_digest
        {
            return Err(invalid("received data does not match its checksums"));
        }
        Ok(Arrived {
            memories: self.memories,
            state: decode(&self.state)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn incoming(memory: u64) -> Incoming {
        Incoming::new(4, &[memory], &LiveLimits::default()).expect("incoming")
    }

    #[test]
    fn announcements_beyond_the_limits_are_refused() {
        let limits = LiveLimits::default();
        assert!(Incoming::new(u64::MAX, &[], &limits).is_err());
        assert!(Incoming::new(1, &[u64::MAX, u64::MAX], &limits).is_err());
        assert!(Incoming::new(1, &[limits.max_memory_bytes as u64 + 1], &limits).is_err());
        assert!(Incoming::new(1, &vec![0; 5000], &limits).is_err());
    }

    #[test]
    fn hostile_pages_are_refused() {
        let page = vec![1; PAGE];
        assert!(incoming(65536).pages(vec![(1, 0, page.clone())]).is_err());
        assert!(incoming(65536)
            .pages(vec![(0, u64::MAX, page.clone())])
            .is_err());
        assert!(incoming(65536)
            .pages(vec![(0, 1 << 40, page.clone())])
            .is_err());
        assert!(incoming(65536).pages(vec![(0, 0, vec![1; 3])]).is_err());
        assert!(incoming(65536).pages(vec![(0, 20, page)]).is_ok());
    }

    #[test]
    fn oversized_module_and_wrong_checksum_are_refused() {
        assert!(incoming(0).module(&[0; 5]).is_err());
        let mut short = incoming(0);
        short.module(&[0; 3]).expect("fits");
        assert!(short.take_module(sha256([[0u8; 3].as_slice()])).is_err());
        short.module(&[0; 1]).expect("fits");
        assert!(short.take_module([0; 32]).is_err());
        assert!(short.take_module(sha256([[0u8; 4].as_slice()])).is_ok());
        assert!(short.module(&[0; 1]).is_err());
        assert!(short.finish(&[0], [0; 32], [0; 32]).is_err());
    }
}
