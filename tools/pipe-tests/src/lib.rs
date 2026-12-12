#![cfg(test)]
#[path = "../../../abi/pipe.rs"]
mod pipe_abi;
use pipe_abi::{
    EndpointDirection, MAX_PIPES, NO_PIPE_DESCRIPTOR, PIPE_CAPACITY, PIPE_OPTIONS_VERSION,
    PipeBuffer, PipeError, PipeIdentity, PipeLifecycle, PipeSlotState, SpawnWithStdioOptions,
};

#[test]
fn ring_buffer_preserves_fifo_order_across_wraparound() {
    let mut pipe = PipeBuffer::<8>::new();
    assert_eq!(pipe.write(b"abcdef"), 6);
    let mut first = [0; 4];
    assert_eq!(pipe.read(&mut first), 4);
    assert_eq!(&first, b"abcd");
    assert_eq!(pipe.write(b"ghijkl"), 6);
    let mut rest = [0; 8];
    assert_eq!(pipe.read(&mut rest), 8);
    assert_eq!(&rest, b"efghijkl");
    assert!(pipe.is_empty());
}
#[test]
fn ring_buffer_never_overwrites_unread_data() {
    let mut pipe = PipeBuffer::<4>::new();
    assert_eq!(pipe.write(b"12345"), 4);
    assert!(pipe.is_full());
    assert_eq!(pipe.available(), 0);
    assert_eq!(pipe.write(b"x"), 0);
    let mut output = [0; 4];
    assert_eq!(pipe.read(&mut output), 4);
    assert_eq!(&output, b"1234");
}
#[test]
fn empty_and_zero_length_operations_are_stable() {
    let mut pipe = PipeBuffer::<8>::new();
    let mut output = [0; 1];
    assert_eq!(pipe.read(&mut output), 0);
    assert_eq!(pipe.write(&[]), 0);
    assert_eq!(pipe.read(&mut []), 0);
    assert_eq!(pipe.len(), 0);
}
#[test]
fn lifecycle_tracks_endpoint_references_and_eof() {
    let mut pipe = PipeLifecycle::empty();
    let generation = pipe.begin_generation().unwrap();
    let id = PipeIdentity {
        slot: 2,
        generation,
    };
    pipe.acquire(id, EndpointDirection::Write).unwrap();
    pipe.close(id, EndpointDirection::Write).unwrap();
    assert!(!pipe.eof());
    pipe.close(id, EndpointDirection::Write).unwrap();
    assert!(pipe.eof());
    assert!(!pipe.broken_pipe());
    pipe.close(id, EndpointDirection::Read).unwrap();
    assert!(pipe.broken_pipe());
    assert!(pipe.reusable());
}
#[test]
fn waiters_prevent_slot_reuse_and_stale_generations_fail_closed() {
    let mut pipe = PipeLifecycle::empty();
    let generation = pipe.begin_generation().unwrap();
    let id = PipeIdentity {
        slot: 0,
        generation,
    };
    pipe.add_waiter(id).unwrap();
    pipe.close(id, EndpointDirection::Read).unwrap();
    pipe.close(id, EndpointDirection::Write).unwrap();
    assert!(!pipe.reusable());
    pipe.remove_waiter(id).unwrap();
    assert!(pipe.reusable());
    let next = pipe.begin_generation().unwrap();
    assert!(next > generation);
    assert_eq!(pipe.validate(id), Err(PipeError::StaleGeneration));
}
#[test]
fn invalid_slot_and_reference_underflow_are_rejected() {
    let mut pipe = PipeLifecycle::empty();
    let generation = pipe.begin_generation().unwrap();
    let id = PipeIdentity {
        slot: 0,
        generation,
    };
    pipe.close(id, EndpointDirection::Read).unwrap();
    assert_eq!(
        pipe.close(id, EndpointDirection::Read),
        Err(PipeError::NoReferences)
    );
    assert_eq!(
        pipe.validate(PipeIdentity {
            slot: MAX_PIPES,
            generation
        }),
        Err(PipeError::InvalidSlot)
    );
}
#[test]
fn syscall_abi_limits_and_spawn_options_are_fixed() {
    assert_eq!(MAX_PIPES, 4);
    assert_eq!(PIPE_CAPACITY, 4096);
    assert_eq!(PIPE_OPTIONS_VERSION, 1);
    assert_eq!(core::mem::size_of::<SpawnWithStdioOptions>(), 56);
    let options = SpawnWithStdioOptions {
        version: PIPE_OPTIONS_VERSION,
        path_ptr: 1,
        path_len: 1,
        argv_ptr: 2,
        argc: 1,
        stdin_read_fd: NO_PIPE_DESCRIPTOR,
        stdout_write_fd: NO_PIPE_DESCRIPTOR,
    };
    assert!(options.version_valid());
}

#[test]
fn generation_exhaustion_quarantines_the_slot() {
    let mut lifecycle = PipeLifecycle::empty();
    lifecycle.generation = u64::MAX;
    assert_eq!(
        lifecycle.begin_generation(),
        Err(PipeError::GenerationExhausted)
    );
    assert_eq!(lifecycle.state, PipeSlotState::Quarantined);
    assert!(!lifecycle.reusable());
}
