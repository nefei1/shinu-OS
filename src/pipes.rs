//! Fixed-table anonymous byte-stream pipes.
use crate::pipe_abi::{
    EndpointDirection, MAX_PIPES, PIPE_CAPACITY, PipeBuffer, PipeError, PipeIdentity,
    PipeLifecycle, PipeSlotState,
};
use core::arch::asm;

use crate::spinlock::SpinLock;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PipeIoError {
    InvalidDescriptor,
    DirectionMismatch,
    InvalidWriteSize,
    BrokenPipe,
    Interrupted,
    Invariant,
    SchedulerUnavailable,
    NoCapacity,
    GenerationExhausted,
}

struct PipeObject {
    lifecycle: PipeLifecycle,
    buffer: PipeBuffer<PIPE_CAPACITY>,
}
impl PipeObject {
    const fn new() -> Self {
        Self {
            lifecycle: PipeLifecycle::empty(),
            buffer: PipeBuffer::new(),
        }
    }
}
// Cross-CPU exclusion protects the non-atomic ring-buffer indices. Local
// interrupt masking below also prevents same-CPU interrupt re-entry.
static PIPES: SpinLock<[PipeObject; MAX_PIPES]> = SpinLock::new([
    PipeObject::new(),
    PipeObject::new(),
    PipeObject::new(),
    PipeObject::new(),
]);

fn with_interrupts_disabled<R>(operation: impl FnOnce(&mut [PipeObject; MAX_PIPES]) -> R) -> R {
    let restore = !crate::scheduler::interrupts_are_disabled_for_pipe();
    unsafe {
        asm!("cli", options(nostack));
    }
    let result = {
        let mut pipes = PIPES.lock();
        operation(&mut pipes)
    };
    if restore {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    result
}

fn map_error(error: PipeError) -> PipeIoError {
    match error {
        PipeError::InvalidSlot | PipeError::StaleGeneration => PipeIoError::InvalidDescriptor,
        PipeError::DirectionMismatch => PipeIoError::DirectionMismatch,
        PipeError::Quarantined => PipeIoError::Invariant,
        PipeError::GenerationExhausted => PipeIoError::GenerationExhausted,
        PipeError::ReferenceOverflow | PipeError::NoReferences | PipeError::WaiterOverflow => {
            PipeIoError::Invariant
        }
    }
}

pub fn create() -> Result<PipeIdentity, PipeIoError> {
    with_interrupts_disabled(|pipes| {
        let mut generation_exhausted = false;
        for (slot, pipe) in pipes.iter_mut().enumerate() {
            if !pipe.lifecycle.reusable() {
                continue;
            }
            match pipe.lifecycle.begin_generation() {
                Ok(generation) => {
                    pipe.buffer = PipeBuffer::new();
                    return Ok(PipeIdentity { slot, generation });
                }
                Err(PipeError::GenerationExhausted) => generation_exhausted = true,
                Err(error) => return Err(map_error(error)),
            }
        }
        if generation_exhausted {
            Err(PipeIoError::GenerationExhausted)
        } else {
            Err(PipeIoError::NoCapacity)
        }
    })
}

pub fn quarantine(identity: PipeIdentity) {
    with_interrupts_disabled(|pipes| {
        if let Some(pipe) = pipes.get_mut(identity.slot) {
            if pipe.lifecycle.generation == identity.generation {
                pipe.lifecycle.state = PipeSlotState::Quarantined;
            }
        }
    });
}

pub fn retain(identity: PipeIdentity, direction: EndpointDirection) -> Result<(), PipeIoError> {
    with_interrupts_disabled(|pipes| {
        let pipe = pipes
            .get_mut(identity.slot)
            .ok_or(PipeIoError::InvalidDescriptor)?;
        match pipe.lifecycle.acquire(identity, direction) {
            Ok(()) => Ok(()),
            Err(error) => {
                if matches!(error, PipeError::ReferenceOverflow) {
                    pipe.lifecycle.state = PipeSlotState::Quarantined;
                }
                Err(map_error(error))
            }
        }
    })
}

/// Closes one endpoint reference. The caller wakes scheduler waiters after
/// leaving its scheduler-state critical section.
pub fn close(identity: PipeIdentity, direction: EndpointDirection) -> Result<(), PipeIoError> {
    with_interrupts_disabled(|pipes| {
        let pipe = pipes
            .get_mut(identity.slot)
            .ok_or(PipeIoError::InvalidDescriptor)?;
        if let Err(error) = pipe.lifecycle.close(identity, direction) {
            if matches!(error, PipeError::NoReferences)
                && pipe.lifecycle.generation == identity.generation
            {
                pipe.lifecycle.state = PipeSlotState::Quarantined;
            }
            return Err(map_error(error));
        }
        if pipe.lifecycle.reusable() {
            pipe.lifecycle.state = PipeSlotState::Free;
            pipe.buffer = PipeBuffer::new();
        }
        Ok(())
    })
}

/// Removes one waiter reference. The scheduler calls this from process
/// context after completion or cancellation, never from an interrupt handler.
pub(crate) fn remove_waiter(identity: PipeIdentity) -> Result<(), PipeIoError> {
    with_interrupts_disabled(|pipes| {
        let pipe = pipes
            .get_mut(identity.slot)
            .ok_or(PipeIoError::InvalidDescriptor)?;
        if let Err(error) = pipe.lifecycle.remove_waiter(identity) {
            if matches!(error, PipeError::NoReferences)
                && pipe.lifecycle.generation == identity.generation
            {
                pipe.lifecycle.state = PipeSlotState::Quarantined;
            }
            return Err(map_error(error));
        }
        if pipe.lifecycle.reusable() {
            pipe.lifecycle.state = PipeSlotState::Free;
            pipe.buffer = PipeBuffer::new();
        }
        Ok(())
    })
}

pub(crate) fn read_ready(identity: PipeIdentity, _required: usize) -> bool {
    with_interrupts_disabled(|pipes| {
        pipes.get(identity.slot).map_or(true, |pipe| {
            pipe.lifecycle.validate(identity).is_err()
                || !pipe.buffer.is_empty()
                || pipe.lifecycle.writers == 0
        })
    })
}
fn write_ready(identity: PipeIdentity, required: usize) -> bool {
    with_interrupts_disabled(|pipes| {
        pipes.get(identity.slot).map_or(true, |pipe| {
            pipe.lifecycle.validate(identity).is_err()
                || pipe.buffer.available() >= required
                || pipe.lifecycle.readers == 0
        })
    })
}

/// Attempts one pipe read without parking the current task.
///
/// `Ok(None)` means the pipe is currently empty but still has writers;
/// `Ok(Some(0))` means EOF; and `Ok(Some(n))` returns the bytes copied.
pub fn try_read(identity: PipeIdentity, output: &mut [u8]) -> Result<Option<usize>, PipeIoError> {
    if output.is_empty() {
        return Ok(Some(0));
    }
    let result = with_interrupts_disabled(|pipes| {
        let pipe = pipes
            .get_mut(identity.slot)
            .ok_or(PipeIoError::InvalidDescriptor)?;
        pipe.lifecycle.validate(identity).map_err(map_error)?;
        if !pipe.buffer.is_empty() {
            Ok(Some(pipe.buffer.read(output)))
        } else if pipe.lifecycle.writers == 0 {
            Ok(Some(0))
        } else {
            Ok(None)
        }
    });
    if matches!(result, Ok(Some(count)) if count != 0) {
        crate::scheduler::notify_pipe_ready(identity);
    }
    result
}

pub fn read(identity: PipeIdentity, output: &mut [u8]) -> Result<usize, PipeIoError> {
    if output.is_empty() {
        return Ok(0);
    }
    loop {
        enum ReadAction {
            Complete(usize),
            Wait,
        }
        let action = with_interrupts_disabled(|pipes| {
            let pipe = pipes
                .get_mut(identity.slot)
                .ok_or(PipeIoError::InvalidDescriptor)?;
            pipe.lifecycle.validate(identity).map_err(map_error)?;
            if !pipe.buffer.is_empty() {
                let count = pipe.buffer.read(output);
                Ok(ReadAction::Complete(count))
            } else if pipe.lifecycle.writers == 0 {
                Ok(ReadAction::Complete(0))
            } else {
                if let Err(error) = pipe.lifecycle.add_waiter(identity) {
                    if matches!(error, PipeError::WaiterOverflow) {
                        pipe.lifecycle.state = PipeSlotState::Quarantined;
                    }
                    return Err(map_error(error));
                }
                Ok(ReadAction::Wait)
            }
        });
        let action = match action {
            Ok(action) => action,
            Err(error) => {
                crate::scheduler::notify_pipe_ready(identity);
                return Err(error);
            }
        };
        match action {
            ReadAction::Complete(count) => {
                if count != 0 {
                    crate::scheduler::notify_pipe_ready(identity);
                }
                return Ok(count);
            }
            ReadAction::Wait => {
                let waited = crate::scheduler::wait_for_pipe(identity, false, 1, read_ready);
                if crate::scheduler::complete_pipe_wait(identity).is_err() {
                    crate::scheduler::notify_pipe_ready(identity);
                    return Err(PipeIoError::Invariant);
                }
                waited.map_err(|error| match error {
                    crate::scheduler::WaitError::Interrupted => PipeIoError::Interrupted,
                    _ => PipeIoError::SchedulerUnavailable,
                })?;
            }
        }
    }
}

pub fn write(identity: PipeIdentity, input: &[u8]) -> Result<usize, PipeIoError> {
    if input.is_empty() {
        return Ok(0);
    }
    if input.len() > PIPE_CAPACITY {
        return Err(PipeIoError::InvalidWriteSize);
    }
    loop {
        enum WriteAction {
            Complete(usize),
            Wait,
        }
        let action = with_interrupts_disabled(|pipes| {
            let pipe = pipes
                .get_mut(identity.slot)
                .ok_or(PipeIoError::InvalidDescriptor)?;
            pipe.lifecycle.validate(identity).map_err(map_error)?;
            if pipe.lifecycle.readers == 0 {
                return Err(PipeIoError::BrokenPipe);
            }
            if pipe.buffer.available() >= input.len() {
                let count = pipe.buffer.write(input);
                Ok(WriteAction::Complete(count))
            } else {
                if let Err(error) = pipe.lifecycle.add_waiter(identity) {
                    if matches!(error, PipeError::WaiterOverflow) {
                        pipe.lifecycle.state = PipeSlotState::Quarantined;
                    }
                    return Err(map_error(error));
                }
                Ok(WriteAction::Wait)
            }
        });
        let action = match action {
            Ok(action) => action,
            Err(error) => {
                crate::scheduler::notify_pipe_ready(identity);
                return Err(error);
            }
        };
        match action {
            WriteAction::Complete(count) => {
                if count != 0 {
                    crate::scheduler::notify_pipe_ready(identity);
                }
                return Ok(count);
            }
            WriteAction::Wait => {
                let waited =
                    crate::scheduler::wait_for_pipe(identity, true, input.len(), write_ready);
                if crate::scheduler::complete_pipe_wait(identity).is_err() {
                    crate::scheduler::notify_pipe_ready(identity);
                    return Err(PipeIoError::Invariant);
                }
                waited.map_err(|error| match error {
                    crate::scheduler::WaitError::Interrupted => PipeIoError::Interrupted,
                    _ => PipeIoError::SchedulerUnavailable,
                })?;
            }
        }
    }
}
