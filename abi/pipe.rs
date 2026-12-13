//! Fixed-capacity policy and ABI definitions for anonymous byte-stream pipes.

// The complete ABI surface is shared with separately compiled userland.
#![allow(dead_code)]
pub const MAX_PIPES: usize = 4;
pub const PIPE_CAPACITY: usize = 4096;
pub const MAX_PIPE_COMMANDS: usize = 4;
pub const PIPE_OPTIONS_VERSION: u64 = 1;
pub const NO_PIPE_DESCRIPTOR: u64 = u64::MAX;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PipeIdentity {
    pub slot: usize,
    pub generation: u64,
}
impl PipeIdentity {
    pub const fn valid_for(self, slot: usize, generation: u64) -> bool {
        self.slot == slot && self.generation != 0 && self.generation == generation
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EndpointDirection {
    Read,
    Write,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PipeError {
    InvalidSlot,
    StaleGeneration,
    DirectionMismatch,
    ReferenceOverflow,
    GenerationExhausted,
    Quarantined,
    NoReferences,
    WaiterOverflow,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SpawnWithStdioOptions {
    pub version: u64,
    pub path_ptr: u64,
    pub path_len: u64,
    pub argv_ptr: u64,
    pub argc: u64,
    pub stdin_read_fd: u64,
    pub stdout_write_fd: u64,
}
impl SpawnWithStdioOptions {
    pub const fn version_valid(self) -> bool {
        self.version == PIPE_OPTIONS_VERSION
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PipeDescriptorPair {
    pub read_fd: u64,
    pub write_fd: u64,
}
impl PipeDescriptorPair {
    pub const fn as_array(self) -> [u64; 2] {
        [self.read_fd, self.write_fd]
    }
}

pub struct PipeBuffer<const N: usize = PIPE_CAPACITY> {
    bytes: [u8; N],
    read_index: usize,
    write_index: usize,
    length: usize,
}
impl<const N: usize> PipeBuffer<N> {
    pub const fn new() -> Self {
        Self {
            bytes: [0; N],
            read_index: 0,
            write_index: 0,
            length: 0,
        }
    }
    pub const fn len(&self) -> usize {
        self.length
    }
    pub const fn capacity(&self) -> usize {
        N
    }
    pub const fn is_empty(&self) -> bool {
        self.length == 0
    }
    pub const fn is_full(&self) -> bool {
        self.length == N
    }
    pub const fn available(&self) -> usize {
        N - self.length
    }
    pub fn write(&mut self, input: &[u8]) -> usize {
        if N == 0 {
            return 0;
        }
        let count = input.len().min(self.available());
        let first = count.min(N - self.write_index);
        self.bytes[self.write_index..self.write_index + first].copy_from_slice(&input[..first]);
        let second = count - first;
        if second != 0 {
            self.bytes[..second].copy_from_slice(&input[first..first + second]);
        }
        self.write_index = (self.write_index + count) % N;
        self.length += count;
        count
    }
    pub fn read(&mut self, output: &mut [u8]) -> usize {
        if N == 0 {
            return 0;
        }
        let count = output.len().min(self.length);
        let first = count.min(N - self.read_index);
        output[..first].copy_from_slice(&self.bytes[self.read_index..self.read_index + first]);
        let second = count - first;
        if second != 0 {
            output[first..first + second].copy_from_slice(&self.bytes[..second]);
        }
        self.read_index = (self.read_index + count) % N;
        self.length -= count;
        count
    }
}
impl<const N: usize> Default for PipeBuffer<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PipeSlotState {
    Free,
    Active,
    Quarantined,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PipeLifecycle {
    pub state: PipeSlotState,
    pub generation: u64,
    pub readers: usize,
    pub writers: usize,
    pub waiters: usize,
}
impl PipeLifecycle {
    pub const fn empty() -> Self {
        Self {
            state: PipeSlotState::Free,
            generation: 0,
            readers: 0,
            writers: 0,
            waiters: 0,
        }
    }
    pub const fn reusable(self) -> bool {
        matches!(self.state, PipeSlotState::Free)
            || (matches!(self.state, PipeSlotState::Active)
                && self.readers == 0
                && self.writers == 0
                && self.waiters == 0)
    }
    pub fn begin_generation(&mut self) -> Result<u64, PipeError> {
        if !self.reusable() {
            return Err(PipeError::NoReferences);
        }
        let Some(next) = self.generation.checked_add(1) else {
            self.state = PipeSlotState::Quarantined;
            return Err(PipeError::GenerationExhausted);
        };
        self.generation = next;
        self.state = PipeSlotState::Active;
        self.readers = 1;
        self.writers = 1;
        self.waiters = 0;
        Ok(next)
    }
    pub fn acquire(
        &mut self,
        id: PipeIdentity,
        direction: EndpointDirection,
    ) -> Result<(), PipeError> {
        self.validate(id)?;
        let count = match direction {
            EndpointDirection::Read => &mut self.readers,
            EndpointDirection::Write => &mut self.writers,
        };
        *count = count.checked_add(1).ok_or(PipeError::ReferenceOverflow)?;
        Ok(())
    }
    pub fn close(
        &mut self,
        id: PipeIdentity,
        direction: EndpointDirection,
    ) -> Result<(), PipeError> {
        self.validate(id)?;
        let count = match direction {
            EndpointDirection::Read => &mut self.readers,
            EndpointDirection::Write => &mut self.writers,
        };
        if *count == 0 {
            return Err(PipeError::NoReferences);
        }
        *count -= 1;
        Ok(())
    }
    pub fn add_waiter(&mut self, id: PipeIdentity) -> Result<(), PipeError> {
        self.validate(id)?;
        self.waiters = self
            .waiters
            .checked_add(1)
            .ok_or(PipeError::WaiterOverflow)?;
        Ok(())
    }
    pub fn remove_waiter(&mut self, id: PipeIdentity) -> Result<(), PipeError> {
        self.validate(id)?;
        if self.waiters == 0 {
            return Err(PipeError::NoReferences);
        }
        self.waiters -= 1;
        Ok(())
    }
    pub const fn validate(self, id: PipeIdentity) -> Result<(), PipeError> {
        if id.slot >= MAX_PIPES {
            return Err(PipeError::InvalidSlot);
        }
        if matches!(self.state, PipeSlotState::Quarantined) {
            return Err(PipeError::Quarantined);
        }
        if !matches!(self.state, PipeSlotState::Active)
            || id.generation == 0
            || id.generation != self.generation
        {
            return Err(PipeError::StaleGeneration);
        }
        Ok(())
    }
    pub const fn eof(self) -> bool {
        matches!(self.state, PipeSlotState::Active) && self.writers == 0
    }
    pub const fn broken_pipe(self) -> bool {
        matches!(self.state, PipeSlotState::Active) && self.readers == 0
    }
}
