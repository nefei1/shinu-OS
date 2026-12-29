use alloc::vec::Vec;

use crate::{
    clock, elf,
    fpu::FxState,
    gdt,
    ipc::{Mailbox, Message, SenderPermissions, enqueue_authorized},
    memory,
    open_handle_abi::{self, OpenHandleList, OpenHandleRecord},
    paging, path,
    user_mapping_abi::{self, MappingDescriptor, MappingState},
    vfs,
};

use core::{
    arch::asm,
    cell::UnsafeCell,
    mem::size_of,
    ptr::NonNull,
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};

pub const MAX_TASKS: usize = 32;
const _: () = assert!(MAX_TASKS <= open_handle_abi::MAX_CWD_RECORDS);
const MAX_SHARED_OBJECTS: usize = crate::shared_memory_abi::MAX_OBJECTS;
const MAX_SHARED_HANDLES: usize = crate::shared_memory_abi::MAX_HANDLES_PER_PROCESS;
const SHM_MAX_OBJECT_PAGES: usize = crate::shared_memory_abi::MAX_OBJECT_PAGES;
pub const SHM_RIGHT_READ: u64 = 1;
pub const SHM_RIGHT_WRITE: u64 = 2;
pub const SHM_RIGHT_GRANT: u64 = 4;

#[derive(Clone, Copy)]
struct SharedHandle {
    token: u64,
    object_slot: usize,
    object_generation: u64,
    rights: u64,
    mapped_base: u64,
}
struct SharedObject {
    active: bool,
    quarantined: bool,
    generation: u64,
    byte_size: usize,
    page_count: usize,
    handle_count: usize,
    frames: [u64; SHM_MAX_OBJECT_PAGES],
}
impl SharedObject {
    const fn new() -> Self {
        Self {
            active: false,
            quarantined: false,
            generation: 0,
            byte_size: 0,
            page_count: 0,
            handle_count: 0,
            frames: [0; SHM_MAX_OBJECT_PAGES],
        }
    }
}

const WORKER_TASKS: usize = 2;
// Ring-3 syscall dispatch can nest process teardown, remote-TLB recovery,
// and child-wait paths on the same per-task kernel stack. Keep enough headroom
// for that deepest supported path; the stack guard remains enabled in test builds.
const TASK_STACK_SIZE: usize = 256 * 1024;
const TASK_STACK_GUARD_SIZE: usize = 32 * 1024;
const TASK_STACK_GUARD_BYTE: u8 = 0xA5;
#[cfg(feature = "smp-test-hooks")]
const TASK_STACK_PATTERN_BYTE: u8 = 0xCD;
const SAVED_FRAME_WORDS: usize = 22;
const KERNEL_CODE_SELECTOR: u64 = 0x08;
const KERNEL_DATA_SELECTOR: u64 = 0x10;
const INITIAL_RFLAGS: u64 = (1 << 9) | (1 << 1);
const WORKER_SLEEP_TEST_TICKS: u64 = 3;
const USER_CODE_BASE: u64 = 0x0040_0000;
const USER_STACK_BASE: u64 = crate::user_layout::USER_STACK_BASE;
const USER_STACK_TOP: u64 = crate::user_layout::USER_STACK_END;
const USER_STACK_PAGES: usize = crate::user_layout::USER_STACK_PAGES;
const MAX_USER_PAGES: usize = elf::MAX_LOAD_PAGES + USER_STACK_PAGES;
const MAX_USER_HEAP_PAGES: usize = crate::user_layout::MAX_USER_HEAP_PAGES;
const MAX_USER_MAPPINGS: usize = crate::user_mapping_abi::MAX_MAPPINGS;
const MAX_USER_MAPPING_PAGES: usize = crate::user_mapping_abi::MAX_PROCESS_PAGES;
const MAX_USER_FILES: usize = crate::user_file_abi::MAX_USER_FILE_DESCRIPTORS;
const MAX_CWD_LENGTH: usize = path::MAX_PATH_LENGTH;

const fn root_cwd() -> [u8; MAX_CWD_LENGTH + 1] {
    let mut cwd = [0u8; MAX_CWD_LENGTH + 1];
    cwd[0] = b'/';
    cwd
}
const USER_FILE_DESCRIPTOR_BASE: usize = 3;
const USER_FILE_READ: u64 = 1 << 0;
const USER_FILE_WRITE: u64 = 1 << 1;
const USER_FILE_CREATE: u64 = 1 << 2;
const USER_FILE_APPEND: u64 = 1 << 3;
const USER_FILE_OPEN_DIRECTORY: u64 = 1 << 4;
const USER_FILE_OPEN_FLAGS: u64 = USER_FILE_READ
    | USER_FILE_WRITE
    | USER_FILE_CREATE
    | USER_FILE_APPEND
    | USER_FILE_OPEN_DIRECTORY;
pub const MAX_PROCESS_ARGUMENTS: usize = 16;
pub const MAX_PROCESS_ARGUMENT_LENGTH: usize = 255;
pub const MAX_PROCESS_ARGUMENT_BYTES: usize = 1024;

pub const WAIT_ANY_INPUT: u64 = 1 << 0;
pub const WAIT_ANY_IPC: u64 = 1 << 1;
pub const WAIT_ANY_PIPE_READ: u64 = 1 << 2;
pub const WAIT_ANY_CHILD: u64 = 1 << 3;
pub const WAIT_ANY_ALL: u64 = WAIT_ANY_INPUT | WAIT_ANY_IPC | WAIT_ANY_PIPE_READ | WAIT_ANY_CHILD;

static NEXT_PROCESS_ID: AtomicU64 = AtomicU64::new(1);

pub type ThreadEntry = extern "C" fn(usize);

#[repr(C, align(16))]
struct ThreadStack([u8; TASK_STACK_SIZE]);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TaskState {
    Empty,
    Ready,
    Running,
    Sleeping,
    WaitingPower,
    Waiting,
    WaitingInput,
    WaitingIpc,
    WaitingPipeRead,
    WaitingPipeWrite,
    WaitingAny,
    Terminated,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TaskId {
    slot: usize,
    generation: u64,
}

impl TaskId {
    /// Reconstructs an internal task identity from a slot and generation
    /// already published by kernel-owned state.
    pub const fn from_parts(slot: usize, generation: u64) -> Self {
        Self { slot, generation }
    }

    pub const fn slot(self) -> usize {
        self.slot
    }

    pub const fn generation(self) -> u64 {
        self.generation
    }
}

/// Opaque, monotonically allocated identity for one user-process lifetime.
/// The token is never derived from a task-table slot and is never reused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProcessId(u64);

impl ProcessId {
    /// Converts the syscall representation into an opaque token. Zero is reserved.
    pub const fn from_raw(raw: u64) -> Option<Self> {
        if raw == 0 || raw > i64::MAX as u64 {
            None
        } else {
            Some(Self(raw))
        }
    }

    pub const fn as_raw(self) -> u64 {
        self.0
    }
}

struct UserPage(NonNull<u8>);

/// Grows page-owner bookkeeping only as backing pages are requested.
fn ensure_owner_slots<T>(owners: &mut Vec<Option<T>>, required_len: usize, maximum: usize) -> bool {
    if required_len > maximum || owners.len() > maximum {
        return false;
    }
    if required_len <= owners.len() {
        return true;
    }
    let additional = required_len - owners.len();
    if owners.try_reserve_exact(additional).is_err() {
        return false;
    }
    owners.resize_with(required_len, || None);
    true
}

/// Reclaims trailing empty metadata slots after rollback or unmap.
fn trim_empty_owner_slots<T>(owners: &mut Vec<Option<T>>) {
    while owners.last().is_some_and(Option::is_none) {
        owners.pop();
    }
}

#[cfg(test)]
mod page_owner_metadata_tests {
    use super::*;

    #[test]
    fn owner_metadata_grows_only_as_capacity_is_requested() {
        let mut owners: Vec<Option<u32>> = Vec::new();
        assert!(ensure_owner_slots(&mut owners, 3, 8));
        assert_eq!(owners.len(), 3);
        assert!(owners.iter().all(Option::is_none));
        assert!(ensure_owner_slots(&mut owners, 6, 8));
        assert_eq!(owners.len(), 6);
        assert!(!ensure_owner_slots(&mut owners, 9, 8));
        assert_eq!(owners.len(), 6);
    }

    #[test]
    fn owner_metadata_reuses_holes_and_trims_only_empty_tail() {
        let mut owners = alloc::vec![Some(1u32), None, Some(3), None, None];
        trim_empty_owner_slots(&mut owners);
        assert_eq!(owners.len(), 3);
        assert_eq!(owners[0], Some(1));
        assert_eq!(owners[1], None);
        assert_eq!(owners[2], Some(3));

        owners[2] = None;
        trim_empty_owner_slots(&mut owners);
        assert_eq!(owners.len(), 1);
        assert_eq!(owners[0], Some(1));
        assert!(ensure_owner_slots(&mut owners, 3, 8));
        assert_eq!(owners.len(), 3);
        assert!(owners[1..].iter().all(Option::is_none));
    }
}

struct UserFile {
    file: vfs::File,
    readable: bool,
    writable: bool,
    append: bool,
}

enum UserDescriptor {
    File(UserFile),
    Directory(vfs::Directory),
    PipeRead(crate::pipe_abi::PipeIdentity),
    PipeWrite(crate::pipe_abi::PipeIdentity),
}

impl UserPage {
    fn allocate() -> Option<Self> {
        memory::allocate_zeroed_page().map(Self)
    }

    fn physical_address(&self) -> Option<u64> {
        (self.0.as_ptr() as u64).checked_sub(memory::hhdm_offset())
    }

    fn try_release(self) -> Result<(), Self> {
        let page = core::mem::ManuallyDrop::new(self);
        match unsafe { memory::free_page(page.0) } {
            Ok(()) => Ok(()),
            Err(_) => Err(core::mem::ManuallyDrop::into_inner(page)),
        }
    }
}

impl Drop for UserPage {
    fn drop(&mut self) {
        unsafe {
            let _ = memory::free_page(self.0);
        }
    }
}

#[derive(Clone, Copy)]
struct StdioBindings {
    stdin: Option<crate::pipe_abi::PipeIdentity>,
    stdout: Option<crate::pipe_abi::PipeIdentity>,
    stderr: Option<crate::pipe_abi::PipeIdentity>,
    stdin_at_eof: bool,
}
impl StdioBindings {
    const fn empty() -> Self {
        Self {
            stdin: None,
            stdout: None,
            stderr: None,
            stdin_at_eof: false,
        }
    }
}

// The sacrificial guard precedes each downward-growing stack in the task array.
// A stack underflow must not overwrite the preceding task's trailing state fields.
#[repr(C, align(16))]
struct StackGuard([u8; TASK_STACK_GUARD_SIZE]);

#[repr(C)]
struct Task {
    stack_guard: StackGuard,
    stack: ThreadStack,
    fx_state: FxState,
    saved_stack_pointer: usize,
    wake_at_tick: u64,
    generation: u64,
    waiting_for: Option<TaskId>,
    input_wait_predicate: Option<fn(u64) -> bool>,
    input_wait_context: u64,
    waiting_pipe: Option<crate::pipe_abi::PipeIdentity>,
    wait_any_mask: u64,
    wait_any_pipe: Option<crate::pipe_abi::PipeIdentity>,
    stdin_pipe: Option<crate::pipe_abi::PipeIdentity>,
    stdout_pipe: Option<crate::pipe_abi::PipeIdentity>,
    stderr_pipe: Option<crate::pipe_abi::PipeIdentity>,
    stdin_at_eof: bool,
    termination_requested: bool,
    pending_sigint: bool,
    parent: Option<TaskId>,
    process_id: u64,
    completion_consumed: bool,
    address_space: Option<paging::AddressSpace>,
    user_pages: [Option<UserPage>; MAX_USER_PAGES],
    user_heap_page_owners: Vec<Option<UserPage>>,
    user_heap_page_count: usize,
    user_heap_quarantined: bool,
    user_mapping_descriptors: [MappingDescriptor; MAX_USER_MAPPINGS],
    user_mapping_page_owners: Vec<Option<UserPage>>,
    user_mapping_page_count: usize,
    user_mapping_quarantined: bool,
    user_files: [Option<UserDescriptor>; MAX_USER_FILES],
    cwd: [u8; MAX_CWD_LENGTH + 1],
    cwd_length: usize,
    mailbox: Mailbox,
    ipc_senders: SenderPermissions<{ MAX_TASKS - 1 }>,
    shared_handles: [Option<SharedHandle>; MAX_SHARED_HANDLES],
    user_mode: bool,
    power_capability: bool,
    display_capability: bool,
    session_id: u64,
    session_leader: bool,
    session_closed: bool,
    exit_code: Option<i64>,
    state: TaskState,
    owner_cpu: usize,
    terminated_cleanup_done: bool,
    #[cfg(feature = "smp-test-hooks")]
    test_next_spawn_cpu: usize,
}

impl Task {
    const fn new() -> Self {
        Self {
            stack_guard: StackGuard([TASK_STACK_GUARD_BYTE; TASK_STACK_GUARD_SIZE]),
            stack: ThreadStack([0; TASK_STACK_SIZE]),
            fx_state: FxState::initial(),
            saved_stack_pointer: 0,
            wake_at_tick: 0,
            generation: 0,
            waiting_for: None,
            input_wait_predicate: None,
            input_wait_context: 0,
            waiting_pipe: None,
            wait_any_mask: 0,
            wait_any_pipe: None,
            stdin_pipe: None,
            stdout_pipe: None,
            stderr_pipe: None,
            stdin_at_eof: false,
            termination_requested: false,
            pending_sigint: false,
            parent: None,
            process_id: 0,
            completion_consumed: true,
            address_space: None,
            user_pages: [const { None }; MAX_USER_PAGES],
            user_heap_page_owners: Vec::new(),
            user_heap_page_count: 0,
            user_heap_quarantined: false,
            user_mapping_descriptors: [MappingDescriptor::empty(); MAX_USER_MAPPINGS],
            user_mapping_page_owners: Vec::new(),
            user_mapping_page_count: 0,
            user_mapping_quarantined: false,
            user_files: [const { None }; MAX_USER_FILES],
            cwd: root_cwd(),
            cwd_length: 1,
            mailbox: Mailbox::new(),
            ipc_senders: SenderPermissions::new(),
            shared_handles: [None; MAX_SHARED_HANDLES],
            user_mode: false,
            power_capability: false,
            display_capability: false,
            session_id: 0,
            session_leader: false,
            session_closed: false,
            exit_code: None,
            state: TaskState::Empty,
            owner_cpu: 0,
            terminated_cleanup_done: false,
            #[cfg(feature = "smp-test-hooks")]
            test_next_spawn_cpu: usize::MAX,
        }
    }
}

struct SchedulerState {
    initialized: bool,
    active: bool,
    current_tasks: [usize; crate::smp::MAX_CPUS],
    current_generations: [u64; crate::smp::MAX_CPUS],
    runnable_sets: [u64; crate::smp::MAX_CPUS],
    idle_frames: [usize; crate::smp::MAX_CPUS],
    idle_fx_states: [FxState; crate::smp::MAX_CPUS],
    next_cpu_assignment: usize,
    task_count: usize,
    kernel_root_physical: u64,
    tasks: [Task; MAX_TASKS],
    shared_objects: [SharedObject; MAX_SHARED_OBJECTS],
    shared_pages: usize,
    user_heap_pages: usize,
    user_mapping_pages: usize,
    dynamic_user_pages: usize,
    next_shared_handle_token: u64,
    display_service_owner: u64,
}

impl SchedulerState {
    const fn new() -> Self {
        Self {
            initialized: false,
            active: false,
            current_tasks: [MAX_TASKS; crate::smp::MAX_CPUS],
            current_generations: [0; crate::smp::MAX_CPUS],
            runnable_sets: [0; crate::smp::MAX_CPUS],
            idle_frames: [0; crate::smp::MAX_CPUS],
            idle_fx_states: [const { FxState::initial() }; crate::smp::MAX_CPUS],
            next_cpu_assignment: 0,
            task_count: 0,
            kernel_root_physical: 0,
            shared_objects: [const { SharedObject::new() }; MAX_SHARED_OBJECTS],
            shared_pages: 0,
            user_heap_pages: 0,
            user_mapping_pages: 0,
            dynamic_user_pages: 0,
            next_shared_handle_token: 1,
            display_service_owner: 0,
            tasks: [const { Task::new() }; MAX_TASKS],
        }
    }
}

struct SchedulerCell(UnsafeCell<SchedulerState>);

// SAFETY: Process-context scheduler mutations are serialized by kernel_lock.
// Timer/IRQ mutations use one bounded try-acquire; AP idle state is published
// before its scheduler-online flag becomes visible.
unsafe impl Sync for SchedulerCell {}

static SCHEDULER: SchedulerCell = SchedulerCell(UnsafeCell::new(SchedulerState::new()));
static WORKER_PROGRESS: [AtomicU64; WORKER_TASKS] = [const { AtomicU64::new(0) }; WORKER_TASKS];
static WORKER_SLEEP_ELAPSED: AtomicU64 = AtomicU64::new(0);
static WORKER_FX_FAILURES: AtomicU64 = AtomicU64::new(0);
static INPUT_WAIT_CALLS: AtomicU64 = AtomicU64::new(0);
static INPUT_WAIT_TIMER_RESUMES: AtomicU64 = AtomicU64::new(0);
static INPUT_WAIT_PROGRESS_FAILURES: AtomicU64 = AtomicU64::new(0);
static INPUT_WAIT_SPURIOUS_RESUMES: AtomicU64 = AtomicU64::new(0);
static IPC_WAIT_SPURIOUS_RESUMES: AtomicU64 = AtomicU64::new(0);
static REAP_PENDING: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static PREEMPTION_DISABLE_DEPTH: [AtomicUsize; crate::smp::MAX_CPUS] =
    [const { AtomicUsize::new(0) }; crate::smp::MAX_CPUS];
static INPUT_PENDING: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static USER_TASK_DISPATCHES: [AtomicU64; crate::smp::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::smp::MAX_CPUS];
static NEXT_TLB_GENERATION: AtomicU64 = AtomicU64::new(1);
fn current_cpu_index() -> usize {
    crate::smp::current_cpu_index()
        .unwrap_or(0)
        .min(crate::smp::MAX_CPUS - 1)
}

fn choose_owner_cpu(state: &mut SchedulerState, _parent: Option<TaskId>) -> usize {
    // The initial shell is launched by the kernel bootstrap, so it has no
    // user-process parent whose per-task test placement request can be used.
    // In the dedicated TLB-timeout fixture, keep that top-level shell on the
    // BSP; the test child is explicitly placed on a remote AP afterwards.
    #[cfg(feature = "smp-test-hooks")]
    if _parent.is_none() && crate::smp::tlb_ack_timeout_test_requested() {
        let bsp = 0;
        if crate::smp::scheduler_online(bsp) && !crate::smp::cpu_failed(bsp) {
            return bsp;
        }
    }

    #[cfg(feature = "smp-test-hooks")]
    if let Some(parent_id) = _parent {
        if parent_id.slot < state.task_count
            && state.tasks[parent_id.slot].generation == parent_id.generation
        {
            // Bind the one-shot placement request to its owning process. A
            // global request can be stolen by another concurrent spawn while
            // this process is preempted during executable loading.
            let requested = core::mem::replace(
                &mut state.tasks[parent_id.slot].test_next_spawn_cpu,
                usize::MAX,
            );
            if requested < crate::smp::MAX_CPUS
                && crate::smp::scheduler_online(requested)
                && !crate::smp::cpu_failed(requested)
            {
                return requested;
            }
        }
    }

    let mut loads = [0usize; crate::smp::MAX_CPUS];
    // Kernel threads and the recovery shell are deliberately pinned to the BSP;
    // they are infrastructure, not user-process load for placement purposes.
    for task in state.tasks.iter().take(state.task_count) {
        if task.user_mode
            && task.state != TaskState::Empty
            && task.state != TaskState::Terminated
            && task.owner_cpu < crate::smp::MAX_CPUS
        {
            loads[task.owner_cpu] = loads[task.owner_cpu].saturating_add(1);
        }
    }
    let start = state.next_cpu_assignment % crate::smp::MAX_CPUS;
    let mut selected = 0usize;
    let mut selected_load = usize::MAX;
    for offset in 0..crate::smp::MAX_CPUS {
        let cpu = (start + offset) % crate::smp::MAX_CPUS;
        if !crate::smp::scheduler_online(cpu) {
            continue;
        }
        if loads[cpu] < selected_load {
            selected = cpu;
            selected_load = loads[cpu];
        }
    }
    state.next_cpu_assignment = (selected + 1) % crate::smp::MAX_CPUS;
    selected
}

#[cfg(feature = "smp-test-hooks")]
pub fn arm_next_user_spawn_on_current_cpu() -> bool {
    let _kernel_lock = crate::kernel_lock::acquire_if_needed().unwrap_or_else(|_| crate::halt());
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }

    let current_cpu = current_cpu_index();
    let state = unsafe { &mut *SCHEDULER.0.get() };
    let caller = state.current_tasks[current_cpu];
    let selected = caller < state.task_count
        && state.tasks[caller].user_mode
        && state.tasks[caller].state == TaskState::Running
        && crate::smp::scheduler_online(current_cpu)
        && !crate::smp::cpu_failed(current_cpu);
    if selected {
        state.tasks[caller].test_next_spawn_cpu = current_cpu;
    }

    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    selected
}

#[cfg(feature = "smp-test-hooks")]
pub fn arm_next_user_spawn_on_remote_cpu() -> bool {
    let _kernel_lock = crate::kernel_lock::acquire_if_needed().unwrap_or_else(|_| crate::halt());
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }

    // Bind the remote placement request to this process. The request must not
    // be consumed by an unrelated concurrent spawn while this process waits
    // for the remote TLB acknowledgement test child.
    let current_cpu = current_cpu_index();
    let state = unsafe { &mut *SCHEDULER.0.get() };
    let caller = state.current_tasks[current_cpu];
    let selected = if caller < state.task_count
        && state.tasks[caller].user_mode
        && state.tasks[caller].state == TaskState::Running
    {
        (0..crate::smp::MAX_CPUS).find(|&cpu| {
            cpu != current_cpu && crate::smp::scheduler_online(cpu) && !crate::smp::cpu_failed(cpu)
        })
    } else {
        None
    };
    if let Some(cpu) = selected {
        state.tasks[caller].test_next_spawn_cpu = cpu;
    }

    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    selected.is_some()
}

/// Rebuilds the bounded per-CPU runnable set from authoritative task states.
/// The global kernel lock is held by every caller; pinned ownership prevents
/// a task from appearing in more than one CPU's set.
fn refresh_runnable_set(state: &mut SchedulerState, cpu: usize) -> u64 {
    let mut runnable = 0u64;
    for (slot, task) in state.tasks.iter().take(state.task_count).enumerate() {
        if task.owner_cpu == cpu && task.state == TaskState::Ready && task.saved_stack_pointer != 0
        {
            runnable |= 1u64 << slot;
        }
    }
    state.runnable_sets[cpu] = runnable;
    runnable
}

fn dynamic_user_page_accounting_valid(state: &SchedulerState) -> bool {
    state
        .user_heap_pages
        .checked_add(state.user_mapping_pages)
        .and_then(|pages| pages.checked_add(state.shared_pages))
        == Some(state.dynamic_user_pages)
}

/// Prevents the local CPU scheduler from switching tasks while a short,
/// non-sleeping critical section is active. Hardware interrupts and clock ticks
/// remain enabled; only context switching is deferred.
#[must_use = "preemption is re-enabled when the guard is dropped"]
pub struct PreemptionGuard;

impl PreemptionGuard {
    pub fn new() -> Self {
        let restore_interrupts = !interrupts_are_disabled();
        unsafe {
            asm!("cli", options(nomem, nostack));
        }
        PREEMPTION_DISABLE_DEPTH[current_cpu_index()].fetch_add(1, Ordering::AcqRel);
        if restore_interrupts {
            unsafe {
                asm!("sti", options(nomem, nostack));
            }
        }
        Self
    }
}

impl Drop for PreemptionGuard {
    fn drop(&mut self) {
        let restore_interrupts = !interrupts_are_disabled();
        unsafe {
            asm!("cli", options(nomem, nostack));
        }
        let previous = PREEMPTION_DISABLE_DEPTH[current_cpu_index()].fetch_sub(1, Ordering::AcqRel);
        if previous == 0 {
            // Recover from a corrupted nesting count without wrapping to usize::MAX.
            PREEMPTION_DISABLE_DEPTH[current_cpu_index()].store(0, Ordering::Release);
        }
        if restore_interrupts {
            unsafe {
                asm!("sti", options(nomem, nostack));
            }
        }
        if previous == 1 {
            crate::smp::power_safe_point();
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SchedulerError {
    InterruptsEnabled,
    AlreadyInitialized,
    NotInitialized,
    AlreadyStarted,
    InvalidTaskStack,
    TaskCapacityReached,
    TaskGenerationExhausted,
    ProcessIdExhausted,
    IpcPermissionCapacity,
    PipeInvariant,
    DisplayServiceBusy,
    SessionClosed,
    InvalidPipeDescriptor,
    PipeDirectionMismatch,
    NotUserTask,
    SchedulerInactive,
    InvalidUserProgram,
    UserProgramTooLarge,
    OutOfMemory,
    AddressSpaceCreationFailed,
    Paging(paging::PagingError),
    Elf(elf::ElfError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UserFileError {
    NotUserTask,
    InvalidPath,
    NameTooLong,
    InvalidDescriptor,
    DescriptorTableFull,
    InvalidFlags,
    PermissionDenied,
    IsDirectory,
    NotDirectory,
    DirectoryBufferTooSmall,
    BrokenPipe,
    Interrupted,
    PipeInvariant,
    PipeTableFull,
    PipeGenerationExhausted,
    PipeDirectionMismatch,
    Vfs(vfs::VfsError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitError {
    InterruptsDisabled,
    SchedulerInactive,
    InvalidCurrentTask,
    InvalidTaskId,
    SelfWait,
    NotUserTask,
    NotChild,
    Interrupted,
    MissingExitCode,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SleepError {
    InterruptsDisabled,
    SchedulerInactive,
    InvalidCurrentTask,
    Interrupted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputWaitError {
    SchedulerInactive,
    InvalidCurrentTask,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IpcError {
    NotUserTask,
    TargetNotFound,
    PermissionDenied,
    QueueFull,
    InvalidMessage,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IpcPermissionError {
    NotUserTask,
    InvalidProcessId,
    TargetNotFound,
    PermissionListFull,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IpcWaitError {
    SchedulerInactive,
    InvalidCurrentTask,
    NotUserTask,
    NoAuthorizedSenders,
}

#[inline]
fn interrupts_are_disabled() -> bool {
    let flags: u64;
    unsafe {
        asm!(
            "pushfq",
            "pop {}",
            out(reg) flags,
            options(preserves_flags),
        );
    }
    flags & (1 << 9) == 0
}

#[cfg(feature = "smp-test-hooks")]
fn task_stack_guard_intact(task: &Task) -> bool {
    task.stack_guard
        .0
        .iter()
        .all(|byte| *byte == TASK_STACK_GUARD_BYTE)
}

#[cfg(feature = "smp-test-hooks")]
fn task_stack_guard_damage_from_stack_edge(task: &Task) -> usize {
    task.stack_guard
        .0
        .iter()
        .rposition(|byte| *byte != TASK_STACK_GUARD_BYTE)
        .map_or(0, |index| task.stack_guard.0.len() - index)
}

#[cfg(feature = "smp-test-hooks")]
fn task_stack_high_watermark(task: &Task) -> usize {
    task.stack
        .0
        .iter()
        .position(|byte| *byte != TASK_STACK_PATTERN_BYTE)
        .map_or(0, |index| TASK_STACK_SIZE - index)
}

fn prepare_task(task: &mut Task, entry: ThreadEntry, argument: usize) -> bool {
    // Re-arm the guard when a task slot is reused; prior stack damage must
    // not be attributed to the next task lifetime.
    task.stack_guard.0.fill(TASK_STACK_GUARD_BYTE);
    #[cfg(feature = "smp-test-hooks")]
    task.stack.0.fill(TASK_STACK_PATTERN_BYTE);
    let stack_start = task.stack.0.as_mut_ptr() as usize;
    let Some(stack_end) = stack_start.checked_add(TASK_STACK_SIZE) else {
        return false;
    };

    // A function entered by CALL observes RSP % 16 == 8. IRETQ does not push a
    // return address, so reserve that slot explicitly and put a termination
    // fallback there in case the trampoline ever returns unexpectedly.
    let aligned_end = stack_end & !0xF;
    let Some(initial_stack_pointer) = aligned_end.checked_sub(size_of::<u64>()) else {
        return false;
    };
    let Some(frame_address) =
        initial_stack_pointer.checked_sub(SAVED_FRAME_WORDS * size_of::<u64>())
    else {
        return false;
    };

    if frame_address < stack_start || (frame_address & 0xF) != 8 {
        return false;
    }

    // Layout matches shinu_irq_common and the complete 64-bit IRETQ frame:
    // r15..rax, vector, error code, RIP, CS, RFLAGS, RSP, SS.
    // In long mode IRETQ pops RSP and SS even when returning to ring 0.
    unsafe {
        let frame = frame_address as *mut u64;
        for index in 0..SAVED_FRAME_WORDS {
            frame.add(index).write(0);
        }

        frame.add(9).write(entry as *const () as usize as u64); // RDI
        frame.add(10).write(argument as u64); // RSI
        frame
            .add(17)
            .write(thread_trampoline as *const () as usize as u64); // RIP
        frame.add(18).write(KERNEL_CODE_SELECTOR); // CS
        frame.add(19).write(INITIAL_RFLAGS); // RFLAGS
        frame.add(20).write(initial_stack_pointer as u64); // RSP
        frame.add(21).write(KERNEL_DATA_SELECTOR); // SS

        (initial_stack_pointer as *mut u64).write(thread_returned as *const () as usize as u64);
    }

    task.fx_state = FxState::initial();
    task.saved_stack_pointer = frame_address;
    task.user_heap_page_owners = Vec::new();
    task.user_heap_page_count = 0;
    task.user_heap_quarantined = false;
    task.user_mapping_descriptors = [MappingDescriptor::empty(); MAX_USER_MAPPINGS];
    task.user_mapping_page_owners = Vec::new();
    task.user_mapping_page_count = 0;
    task.user_mapping_quarantined = false;
    task.wake_at_tick = 0;
    task.waiting_for = None;
    task.waiting_pipe = None;
    task.wait_any_mask = 0;
    task.wait_any_pipe = None;
    task.stdin_pipe = None;
    task.stdout_pipe = None;
    task.stderr_pipe = None;
    task.stdin_at_eof = false;
    task.termination_requested = false;
    task.pending_sigint = false;
    task.parent = None;
    task.process_id = 0;
    task.mailbox.clear();
    task.ipc_senders.clear();
    task.completion_consumed = true;
    task.user_mode = false;
    task.power_capability = false;
    task.display_capability = false;
    task.session_id = 0;
    task.session_leader = false;
    task.session_closed = false;
    task.terminated_cleanup_done = false;
    task.exit_code = None;
    #[cfg(feature = "smp-test-hooks")]
    {
        task.test_next_spawn_cpu = usize::MAX;
    }
    task.state = TaskState::Ready;
    true
}

/// Builds the minimal System V AMD64 process-entry stack in the top page of
/// the private multi-page user stack.
///
/// Layout: argc, argv pointers and terminator, envp terminator, then auxiliary
/// vector entries for AT_PAGESZ, AT_ENTRY, and AT_NULL.
fn build_initial_user_stack(
    stack_page: &UserPage,
    argv: &[&[u8]],
    entry_point: u64,
) -> Result<u64, SchedulerError> {
    const AT_PAGESZ: u64 = 6;
    const AT_ENTRY: u64 = 9;
    const AT_NULL: u64 = 0;

    if argv.is_empty() || argv.len() > MAX_PROCESS_ARGUMENTS || argv[0].is_empty() {
        return Err(SchedulerError::InvalidUserProgram);
    }

    let mut total_argument_bytes = 0usize;
    for argument in argv {
        if argument.len() > MAX_PROCESS_ARGUMENT_LENGTH || argument.contains(&0) {
            return Err(SchedulerError::InvalidUserProgram);
        }
        total_argument_bytes = total_argument_bytes
            .checked_add(argument.len())
            .and_then(|size| size.checked_add(1))
            .ok_or(SchedulerError::InvalidUserProgram)?;
        if total_argument_bytes > MAX_PROCESS_ARGUMENT_BYTES {
            return Err(SchedulerError::InvalidUserProgram);
        }
    }

    let page_size = memory::PAGE_SIZE as usize;
    let stack_page_base = USER_STACK_TOP
        .checked_sub(memory::PAGE_SIZE as u64)
        .ok_or(SchedulerError::InvalidUserProgram)?;
    let mut string_cursor = page_size;
    let mut argument_addresses = [0u64; MAX_PROCESS_ARGUMENTS];

    // Copy strings from the top page of the child's private stack downwards.
    for index in (0..argv.len()).rev() {
        let argument = argv[index];
        let string_size = argument
            .len()
            .checked_add(1)
            .ok_or(SchedulerError::InvalidUserProgram)?;
        string_cursor = string_cursor
            .checked_sub(string_size)
            .ok_or(SchedulerError::InvalidUserProgram)?;
        argument_addresses[index] = stack_page_base
            .checked_add(string_cursor as u64)
            .ok_or(SchedulerError::InvalidUserProgram)?;

        unsafe {
            core::ptr::copy_nonoverlapping(
                argument.as_ptr(),
                stack_page.0.as_ptr().add(string_cursor),
                argument.len(),
            );
            stack_page
                .0
                .as_ptr()
                .add(string_cursor + argument.len())
                .write(0);
        }
    }

    // argc, argv pointers + NULL, empty envp + NULL, and three auxv pairs.
    let word_count = argv
        .len()
        .checked_add(9)
        .ok_or(SchedulerError::InvalidUserProgram)?;
    let table_size = word_count
        .checked_mul(size_of::<u64>())
        .ok_or(SchedulerError::InvalidUserProgram)?;
    let unaligned_offset = string_cursor
        .checked_sub(table_size)
        .ok_or(SchedulerError::InvalidUserProgram)?;
    let table_offset = unaligned_offset & !0xF;
    let stack_pointer = stack_page_base
        .checked_add(table_offset as u64)
        .ok_or(SchedulerError::InvalidUserProgram)?;

    if table_offset
        .checked_add(table_size)
        .is_none_or(|table_end| table_end > string_cursor)
        || stack_pointer < USER_STACK_BASE
        || stack_pointer >= USER_STACK_TOP
        || stack_pointer & 0xF != 0
    {
        return Err(SchedulerError::InvalidUserProgram);
    }

    let mut initial_words = [0u64; MAX_PROCESS_ARGUMENTS + 9];
    initial_words[0] = argv.len() as u64;
    for (index, address) in argument_addresses.iter().take(argv.len()).enumerate() {
        initial_words[index + 1] = *address;
    }

    let argv_null_index = 1 + argv.len();
    let envp_null_index = argv_null_index + 1;
    let auxv_index = envp_null_index + 1;
    initial_words[argv_null_index] = 0;
    initial_words[envp_null_index] = 0;
    initial_words[auxv_index] = AT_PAGESZ;
    initial_words[auxv_index + 1] = memory::PAGE_SIZE;
    initial_words[auxv_index + 2] = AT_ENTRY;
    initial_words[auxv_index + 3] = entry_point;
    initial_words[auxv_index + 4] = AT_NULL;
    initial_words[auxv_index + 5] = 0;

    unsafe {
        core::ptr::copy_nonoverlapping(
            initial_words.as_ptr(),
            stack_page.0.as_ptr().add(table_offset).cast::<u64>(),
            word_count,
        );
    }

    Ok(stack_pointer)
}

/// Builds an interrupt frame that returns directly to a ring-3 entry point.
fn prepare_user_task(task: &mut Task, entry_point: u64, user_stack_pointer: u64) -> bool {
    // Re-arm the guard for every reused task slot, including user tasks.
    task.stack_guard.0.fill(TASK_STACK_GUARD_BYTE);
    #[cfg(feature = "smp-test-hooks")]
    task.stack.0.fill(TASK_STACK_PATTERN_BYTE);
    let stack_start = task.stack.0.as_mut_ptr() as usize;
    let Some(stack_end) = stack_start.checked_add(TASK_STACK_SIZE) else {
        return false;
    };
    let aligned_end = stack_end & !0xF;
    let Some(frame_address) = aligned_end.checked_sub(SAVED_FRAME_WORDS * size_of::<u64>()) else {
        return false;
    };
    if frame_address < stack_start
        || frame_address & 0xF != 0
        || user_stack_pointer < USER_STACK_BASE
        || user_stack_pointer > USER_STACK_TOP
        || user_stack_pointer & 0xF != 0
    {
        return false;
    }

    // This is the same normalized frame consumed by shinu_irq_common:
    // r15..rax, vector, error code, RIP, CS, RFLAGS, user RSP, user SS.
    unsafe {
        let frame = frame_address as *mut u64;
        for index in 0..SAVED_FRAME_WORDS {
            frame.add(index).write(0);
        }
        frame.add(17).write(entry_point);
        frame.add(18).write(gdt::USER_CODE_SELECTOR);
        frame.add(19).write(INITIAL_RFLAGS);
        frame.add(20).write(user_stack_pointer);
        frame.add(21).write(gdt::USER_DATA_SELECTOR);
    }

    task.fx_state = FxState::initial();
    task.saved_stack_pointer = frame_address;
    task.wake_at_tick = 0;
    task.waiting_for = None;
    task.waiting_pipe = None;
    task.wait_any_mask = 0;
    task.stdin_pipe = None;
    task.stdout_pipe = None;
    task.stderr_pipe = None;
    task.stdin_at_eof = false;
    task.termination_requested = false;
    task.pending_sigint = false;
    task.parent = None;
    task.process_id = 0;
    task.mailbox.clear();
    task.ipc_senders.clear();
    task.completion_consumed = true;
    task.user_mode = true;
    task.display_capability = false;
    task.session_id = 0;
    task.session_leader = false;
    task.session_closed = false;
    task.terminated_cleanup_done = false;
    task.exit_code = None;
    #[cfg(feature = "smp-test-hooks")]
    {
        task.test_next_spawn_cpu = usize::MAX;
    }
    task.state = TaskState::Ready;
    true
}

fn wake_pipe_waiters(state: &mut SchedulerState, identity: crate::pipe_abi::PipeIdentity) {
    for task in state.tasks.iter_mut().take(state.task_count) {
        if (task.waiting_pipe == Some(identity)
            && matches!(
                task.state,
                TaskState::WaitingPipeRead | TaskState::WaitingPipeWrite
            ))
            || (task.state == TaskState::WaitingAny
                && task.wait_any_mask & WAIT_ANY_PIPE_READ != 0
                && task.wait_any_pipe == Some(identity))
        {
            task.state = TaskState::Ready;
            if task.owner_cpu != current_cpu_index() {
                let _ = crate::smp::send_reschedule_ipi(task.owner_cpu);
            }
        }
    }
}

fn close_user_files(state: &mut SchedulerState, slot: usize) {
    for index in 0..MAX_USER_FILES {
        let descriptor = state.tasks[slot].user_files[index].take();
        match descriptor {
            Some(UserDescriptor::PipeRead(identity)) => {
                if crate::pipes::close(identity, crate::pipe_abi::EndpointDirection::Read).is_err()
                {
                    crate::pipes::quarantine(identity);
                }
                wake_pipe_waiters(state, identity);
            }
            Some(UserDescriptor::PipeWrite(identity)) => {
                if crate::pipes::close(identity, crate::pipe_abi::EndpointDirection::Write).is_err()
                {
                    crate::pipes::quarantine(identity);
                }
                wake_pipe_waiters(state, identity);
            }
            other => drop(other),
        }
    }
    let stdin = state.tasks[slot].stdin_pipe.take();
    let stdout = state.tasks[slot].stdout_pipe.take();
    let stderr = state.tasks[slot].stderr_pipe.take();
    if let Some(identity) = stdin {
        if crate::pipes::close(identity, crate::pipe_abi::EndpointDirection::Read).is_err() {
            crate::pipes::quarantine(identity);
        }
        wake_pipe_waiters(state, identity);
    }
    if let Some(identity) = stdout {
        if crate::pipes::close(identity, crate::pipe_abi::EndpointDirection::Write).is_err() {
            crate::pipes::quarantine(identity);
        }
        wake_pipe_waiters(state, identity);
    }
    if let Some(identity) = stderr {
        if crate::pipes::close(identity, crate::pipe_abi::EndpointDirection::Write).is_err() {
            crate::pipes::quarantine(identity);
        }
        wake_pipe_waiters(state, identity);
    }
}

fn revoke_process_ipc_permissions(state: &mut SchedulerState, process_id: u64) {
    if process_id == 0 {
        return;
    }
    for slot in 0..state.task_count {
        let owner_to_wake = {
            let receiver = &mut state.tasks[slot];
            let removed = receiver.ipc_senders.remove(process_id);
            if removed
                && receiver.state == TaskState::WaitingIpc
                && (!receiver.mailbox.is_empty() || receiver.ipc_senders.is_empty())
            {
                receiver.state = TaskState::Ready;
                Some(receiver.owner_cpu)
            } else {
                None
            }
        };
        if let Some(owner) = owner_to_wake {
            if owner != current_cpu_index() {
                let _ = crate::smp::send_reschedule_ipi(owner);
            }
        }
    }
}

fn close_terminated_user_io(state: &mut SchedulerState, slot: usize) {
    if state.tasks[slot].terminated_cleanup_done {
        return;
    }
    let process_id = state.tasks[slot].process_id;
    revoke_process_ipc_permissions(state, process_id);
    if let Some(identity) = state.tasks[slot].waiting_pipe.take() {
        if crate::pipes::remove_waiter(identity).is_err() {
            crate::pipes::quarantine(identity);
        }
    }
    close_user_files(state, slot);
    state.tasks[slot].mailbox.clear();
    state.tasks[slot].ipc_senders.clear();
    state.tasks[slot].terminated_cleanup_done = true;
}

#[cfg(feature = "smp-test-hooks")]
fn trace_resource_release(stage: &[u8], process_id: u64, slot: usize) {
    crate::serial_write_raw(b"SHINU_REAP_TRACE stage=");
    crate::serial_write_raw(stage);
    crate::serial_write_raw(b" pid=");
    crate::serial_write_u64_raw(process_id);
    crate::serial_write_raw(b" slot=");
    crate::serial_write_u64_raw(slot as u64);
    let (gs_base, gs_self) = crate::smp::debug_gs_anchor();
    crate::serial_write_raw(b" gs=");
    crate::serial_write_u64_raw(gs_base as u64);
    crate::serial_write_raw(b" self=");
    crate::serial_write_u64_raw(gs_self as u64);
    crate::serial_write_raw(b"\r\n");
}

#[cfg(not(feature = "smp-test-hooks"))]
fn trace_resource_release(_: &[u8], _: u64, _: usize) {}

#[cfg(feature = "smp-test-hooks")]
fn trace_wait_child_failure(
    stage: &[u8],
    requested_pid: u64,
    current: usize,
    child_slot: Option<usize>,
    state: &SchedulerState,
) {
    crate::serial_write_raw(b"SHINU_WAIT_CHILD_FAILURE stage=");
    crate::serial_write_raw(stage);
    crate::serial_write_raw(b" requested_pid=");
    crate::serial_write_u64_raw(requested_pid);
    crate::serial_write_raw(b" caller_pid=");
    crate::serial_write_u64_raw(state.tasks[current].process_id);
    crate::serial_write_raw(b" caller_slot=");
    crate::serial_write_u64_raw(current as u64);
    crate::serial_write_raw(b" caller_generation=");
    crate::serial_write_u64_raw(state.tasks[current].generation);
    crate::serial_write_raw(b" child_slot=");
    let Some(slot) = child_slot else {
        crate::serial_write_u64_raw(u64::MAX);
        crate::serial_write_raw(b"\r\n");
        return;
    };
    let child = &state.tasks[slot];
    crate::serial_write_u64_raw(slot as u64);
    crate::serial_write_raw(b" child_generation=");
    crate::serial_write_u64_raw(child.generation);
    crate::serial_write_raw(b" child_pid=");
    crate::serial_write_u64_raw(child.process_id);
    crate::serial_write_raw(b" child_parent_slot=");
    crate::serial_write_u64_raw(child.parent.map_or(u64::MAX, |parent| parent.slot as u64));
    crate::serial_write_raw(b" child_parent_generation=");
    crate::serial_write_u64_raw(child.parent.map_or(u64::MAX, |parent| parent.generation));
    crate::serial_write_raw(b" consumed=");
    crate::serial_write_u64_raw(child.completion_consumed as u64);
    crate::serial_write_raw(b" child_state=");
    crate::serial_write_u64_raw(child.state as u64);
    crate::serial_write_raw(b"\r\n");
}

#[cfg(not(feature = "smp-test-hooks"))]
fn trace_wait_child_failure(_: &[u8], _: u64, _: usize, _: Option<usize>, _: &SchedulerState) {}

fn release_user_resources(state: &mut SchedulerState, slot: usize) -> bool {
    let process_id = state.tasks[slot].process_id;
    trace_resource_release(b"begin", process_id, slot);
    if process_id != 0 {
        // Release a terminated child's abandoned TTY read before restoring
        // parent focus. Otherwise the first key typed at the returned prompt
        // can arrive while the dead child's reader gate is still held.
        crate::tty::release_reader_for_process(process_id);
        trace_resource_release(b"after-tty-release", process_id, slot);
        let parent_process_id = state.tasks[slot].parent.and_then(|parent_id| {
            if parent_id.slot >= state.task_count {
                return None;
            }
            let parent = &state.tasks[parent_id.slot];
            (parent.generation == parent_id.generation
                && parent.user_mode
                && parent.process_id != 0
                && !matches!(parent.state, TaskState::Empty | TaskState::Terminated))
            .then_some(parent.process_id)
        });
        crate::input::process_exited(process_id, parent_process_id);
        trace_resource_release(b"after-input-exit", process_id, slot);
    }
    if let Some(owner) = ProcessId::from_raw(process_id) {
        crate::display::cleanup_process(owner);
    }
    trace_resource_release(b"after-display-cleanup", process_id, slot);
    close_terminated_user_io(state, slot);
    trace_resource_release(b"after-io-close", process_id, slot);
    if !vfs::cleanup_temporary_files_for_process(state.tasks[slot].process_id) {
        trace_resource_release(b"vfs-cleanup-pending", process_id, slot);
        state.tasks[slot].completion_consumed = true;
        REAP_PENDING.store(true, Ordering::Release);
        return false;
    }
    trace_resource_release(b"after-vfs-cleanup", process_id, slot);
    // wait() can consume a cancelled child's completion before the deferred
    // reaper runs. Release its abandoned canonical-TTY read before clearing
    // the PID below, otherwise the reader gate would retain an unreachable owner.
    crate::tty::release_reader_for_process(state.tasks[slot].process_id);

    let heap_owned = state.tasks[slot]
        .user_heap_page_owners
        .iter()
        .filter(|owner| owner.is_some())
        .count();
    let mapping_owned = state.tasks[slot]
        .user_mapping_page_owners
        .iter()
        .filter(|owner| owner.is_some())
        .count();
    let private_owned = heap_owned.checked_add(mapping_owned);
    let private_accounting_valid = dynamic_user_page_accounting_valid(state)
        && private_owned.is_some_and(|owned| {
            state.user_heap_pages >= heap_owned
                && state.user_mapping_pages >= mapping_owned
                && state.dynamic_user_pages >= owned
                && state.tasks[slot].user_heap_page_count == heap_owned
                && state.tasks[slot].user_mapping_page_count == mapping_owned
        });

    let mut released_heap_pages = 0usize;
    let mut released_mapping_pages = 0usize;
    let handles = {
        let task = &mut state.tasks[slot];
        // Drop the address space before releasing private frames. No stale PTE
        // can retain access when the final physical frame is returned.
        trace_resource_release(b"before-address-space-drop", process_id, slot);
        drop(task.address_space.take());
        trace_resource_release(b"after-address-space-drop", process_id, slot);
        for page in &mut task.user_pages {
            drop(page.take());
        }
        trace_resource_release(b"after-user-pages", process_id, slot);

        if private_accounting_valid {
            for page in &mut task.user_heap_page_owners {
                if let Some(owner) = page.take() {
                    match owner.try_release() {
                        Ok(()) => released_heap_pages += 1,
                        Err(owner) => *page = Some(owner),
                    }
                }
            }
            for page in &mut task.user_mapping_page_owners {
                if let Some(owner) = page.take() {
                    match owner.try_release() {
                        Ok(()) => released_mapping_pages += 1,
                        Err(owner) => *page = Some(owner),
                    }
                }
            }
        }

        task.user_heap_page_count = task
            .user_heap_page_owners
            .iter()
            .filter(|owner| owner.is_some())
            .count();
        task.user_heap_quarantined = task.user_heap_page_count != 0 || !private_accounting_valid;
        task.user_mapping_page_count = task
            .user_mapping_page_owners
            .iter()
            .filter(|owner| owner.is_some())
            .count();

        for descriptor in &mut task.user_mapping_descriptors {
            if descriptor.state == MappingState::Free {
                continue;
            }
            let Some(virtual_end) = descriptor
                .virtual_start_page
                .checked_add(descriptor.page_count)
            else {
                descriptor.state = MappingState::Quarantined;
                continue;
            };
            let Some(owner_end) = descriptor.owner_start.checked_add(descriptor.owner_count) else {
                descriptor.state = MappingState::Quarantined;
                continue;
            };
            if descriptor.page_count == 0
                || descriptor.owner_count == 0
                || descriptor.owner_count > descriptor.page_count
                || (descriptor.state == MappingState::Active
                    && descriptor.owner_count != descriptor.page_count)
                || virtual_end > crate::user_layout::USER_MAPPING_ARENA_PAGES
                || owner_end > task.user_mapping_page_owners.len()
            {
                descriptor.state = MappingState::Quarantined;
                continue;
            }
            let retained = task.user_mapping_page_owners[descriptor.owner_start..owner_end]
                .iter()
                .any(Option::is_some);
            if retained || !private_accounting_valid {
                descriptor.state = MappingState::Quarantined;
            } else {
                *descriptor = MappingDescriptor::empty();
            }
        }
        task.user_mapping_quarantined = task.user_mapping_page_count != 0
            || task
                .user_mapping_descriptors
                .iter()
                .any(|descriptor| descriptor.state == MappingState::Quarantined)
            || !private_accounting_valid;
        trace_resource_release(b"after-private-page-release", process_id, slot);

        if task.user_heap_page_count == 0 {
            task.user_heap_page_owners = Vec::new();
        }
        if task.user_mapping_page_count == 0 {
            task.user_mapping_page_owners = Vec::new();
        }

        let handles = core::mem::replace(&mut task.shared_handles, [None; MAX_SHARED_HANDLES]);
        task.user_mode = false;
        task.waiting_for = None;
        task.cwd = root_cwd();
        task.cwd_length = 1;
        task.mailbox.clear();
        task.ipc_senders.clear();
        task.process_id = 0;
        task.parent = None;
        task.stdin_at_eof = false;
        task.termination_requested = false;
        task.pending_sigint = false;
        task.completion_consumed = true;
        task.terminated_cleanup_done = true;
        task.exit_code = None;
        handles
    };

    // The preflight above proves these decrements cannot underflow. Failed
    // frame releases remain owned and charged, and quarantine the task slot.
    if private_accounting_valid {
        state.user_heap_pages -= released_heap_pages;
        state.user_mapping_pages -= released_mapping_pages;
        state.dynamic_user_pages -= released_heap_pages + released_mapping_pages;
    }

    trace_resource_release(b"before-shared-handle-release", process_id, slot);
    for handle in handles.into_iter().flatten() {
        release_shared_handle_reference(state, handle);
    }
    trace_resource_release(b"complete", process_id, slot);
    true
}

fn release_terminated_task_shared_handles(state: &mut SchedulerState, slot: usize) {
    // The target task is terminated and is not the current task, so its CR3 is
    // inactive. Remove every mapping before dropping the corresponding object
    // reference, even if the parent has not consumed the exit status yet.
    for index in 0..MAX_SHARED_HANDLES {
        let Some(handle) = state.tasks[slot].shared_handles[index] else {
            continue;
        };
        if handle.mapped_base != 0 && unmap_shared_handle(state, slot, handle.token).is_err() {
            state.shared_objects[handle.object_slot].quarantined = true;
            continue;
        }
        state.tasks[slot].shared_handles[index] = None;
        release_shared_handle_reference(state, handle);
    }
}

/// Reclaims terminated user-process resources from process context only.
/// Callers may already own the global kernel lock; IRQ handlers must never call this.
pub fn reap_terminated_tasks() {
    if !REAP_PENDING.load(Ordering::Acquire) {
        return;
    }
    if crate::interrupts::in_interrupt_context() {
        crate::halt();
    }
    let _kernel_lock = crate::kernel_lock::acquire_if_needed().unwrap_or_else(|_| crate::halt());
    if !REAP_PENDING.swap(false, Ordering::AcqRel) {
        return;
    }

    let state = unsafe { &mut *SCHEDULER.0.get() };
    let mut pending = false;
    for slot in 0..state.task_count {
        if state.tasks[slot].state != TaskState::Terminated || !state.tasks[slot].user_mode {
            continue;
        }
        if state.current_tasks.contains(&slot) {
            pending = true;
            continue;
        }

        let owner_failed = crate::smp::cpu_failed(state.tasks[slot].owner_cpu);
        close_terminated_user_io(state, slot);
        if owner_failed {
            // A failed owner CPU may still be executing against its address space;
            // retain its display resources until quiescence can be established.
            continue;
        }
        if let Some(owner) = ProcessId::from_raw(state.tasks[slot].process_id) {
            crate::display::cleanup_process(owner);
        }
        if owner_failed {
            // Preserve all task-owned resources when the owner CPU is failed;
            // its execution state cannot be proven quiescent.
            continue;
        }
        // A killed process may have abandoned tty::read while holding the
        // canonical-input reader gate. Its stack will never unwind, so release
        // that task-owned resource only after a healthy owner CPU switched away.
        if !vfs::cleanup_temporary_files_for_process(state.tasks[slot].process_id) {
            pending = true;
            continue;
        }
        crate::tty::release_reader_for_process(state.tasks[slot].process_id);
        release_terminated_task_shared_handles(state, slot);
        if !state.tasks[slot].completion_consumed {
            continue;
        }
        let task_id = TaskId {
            slot,
            generation: state.tasks[slot].generation,
        };
        let has_waiter = state
            .tasks
            .iter()
            .take(state.task_count)
            .any(|waiter| waiter.waiting_for == Some(task_id));
        if !has_waiter {
            let _ = release_user_resources(state, slot);
        }
    }

    // Keep exclusive display ownership until every process in the GUI
    // session is terminal and no owner CPU can still be executing it. Clearing
    // the owner when the leader first exits would briefly make display syscalls
    // available to its still-running descendants while cancellation IPIs are
    // in flight.
    let display_owner = state.display_service_owner;
    if display_owner != 0 {
        let session_quiescent =
            state
                .tasks
                .iter()
                .take(state.task_count)
                .enumerate()
                .all(|(slot, task)| {
                    task.session_id != display_owner
                        || (task.state == TaskState::Terminated
                            && !state.current_tasks.contains(&slot)
                            && !crate::smp::cpu_failed(task.owner_cpu))
                });
        if session_quiescent {
            state.display_service_owner = 0;
        }
    }

    if pending {
        REAP_PENDING.store(true, Ordering::Release);
    }
}

fn task_slot_reusable(state: &SchedulerState, slot: usize) -> bool {
    if slot == 0 || slot >= state.task_count || state.current_tasks.contains(&slot) {
        return false;
    }

    let task = &state.tasks[slot];
    let task_id = TaskId {
        slot,
        generation: task.generation,
    };
    // A completed parent is not reusable while it still owns a wait target or
    // any live child still carries its identity. Otherwise a reused slot can
    // invalidate the child's parent generation and strand the original waiter.
    if task.waiting_for.is_some()
        || state
            .tasks
            .iter()
            .take(state.task_count)
            .any(|child| child.state != TaskState::Empty && child.parent == Some(task_id))
    {
        return false;
    }
    if task.owner_cpu < crate::smp::MAX_CPUS && crate::smp::cpu_failed(task.owner_cpu) {
        return false;
    }
    if task.user_mode
        || task.address_space.is_some()
        || task.user_pages.iter().any(Option::is_some)
        || task.shared_handles.iter().any(Option::is_some)
        || task.user_files.iter().any(Option::is_some)
        || !task.mailbox.is_empty()
        || !task.ipc_senders.is_empty()
        || task.user_heap_quarantined
        || task.user_heap_page_owners.iter().any(Option::is_some)
        || task.user_mapping_quarantined
        || task.user_mapping_page_count != 0
        || task.user_mapping_page_owners.iter().any(Option::is_some)
        || task
            .user_mapping_descriptors
            .iter()
            .any(|descriptor| descriptor.state != MappingState::Free)
    {
        return false;
    }
    match task.state {
        TaskState::Empty => true,
        TaskState::Terminated => {
            let task_id = TaskId {
                slot,
                generation: task.generation,
            };
            task.completion_consumed
                && !state
                    .tasks
                    .iter()
                    .take(state.task_count)
                    .any(|waiter| waiter.waiting_for == Some(task_id))
        }
        _ => false,
    }
}

fn find_available_task_slot(state: &SchedulerState) -> Option<usize> {
    (1..state.task_count).find(|&slot| task_slot_reusable(state, slot))
}

#[cfg(feature = "smp-test-hooks")]
pub fn task_slot_quarantine_self_test() -> bool {
    let _kernel_lock = crate::kernel_lock::acquire_if_needed().unwrap_or_else(|_| crate::halt());
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }

    let state = unsafe { &mut *SCHEDULER.0.get() };
    let passed = if let Some(slot) = find_available_task_slot(state) {
        let child_slot = (1..state.task_count)
            .find(|&candidate| candidate != slot && task_slot_reusable(state, candidate));
        if let Some(child_slot) = child_slot {
            let task_id = TaskId {
                slot,
                generation: state.tasks[slot].generation,
            };
            let child_id = TaskId {
                slot: child_slot,
                generation: state.tasks[child_slot].generation,
            };

            let original_state = state.tasks[slot].state;
            let original_completion_consumed = state.tasks[slot].completion_consumed;
            let original_cleanup_done = state.tasks[slot].terminated_cleanup_done;
            let original_user_mode = state.tasks[slot].user_mode;
            let original_quarantine = state.tasks[slot].user_mapping_quarantined;
            let original_waiting_for = state.tasks[slot].waiting_for;
            let original_child_state = state.tasks[child_slot].state;
            let original_child_parent = state.tasks[child_slot].parent;

            // A consumed parent completion is still not reusable while it
            // retains a child wait target or a live child references its ID.
            state.tasks[slot].state = TaskState::Terminated;
            state.tasks[slot].completion_consumed = true;
            state.tasks[slot].terminated_cleanup_done = true;
            state.tasks[slot].user_mode = false;
            state.tasks[slot].user_mapping_quarantined = false;
            state.tasks[slot].waiting_for = Some(child_id);
            let rejects_wait_target = !task_slot_reusable(state, slot);

            state.tasks[slot].waiting_for = None;
            state.tasks[child_slot].state = TaskState::Ready;
            state.tasks[child_slot].parent = Some(task_id);
            let rejects_live_child = !task_slot_reusable(state, slot);

            state.tasks[child_slot].state = original_child_state;
            state.tasks[child_slot].parent = original_child_parent;
            state.tasks[slot].state = original_state;
            state.tasks[slot].completion_consumed = original_completion_consumed;
            state.tasks[slot].terminated_cleanup_done = original_cleanup_done;
            state.tasks[slot].user_mode = original_user_mode;
            state.tasks[slot].user_mapping_quarantined = original_quarantine;
            state.tasks[slot].waiting_for = original_waiting_for;

            // Model a completed process whose mapping cleanup is still quarantined.
            state.tasks[slot].state = TaskState::Terminated;
            state.tasks[slot].completion_consumed = true;
            state.tasks[slot].terminated_cleanup_done = true;
            state.tasks[slot].user_mode = false;
            state.tasks[slot].user_mapping_quarantined = true;

            let rejects_quarantined =
                !task_slot_reusable(state, slot) && find_available_task_slot(state) != Some(slot);

            state.tasks[slot].state = original_state;
            state.tasks[slot].completion_consumed = original_completion_consumed;
            state.tasks[slot].terminated_cleanup_done = original_cleanup_done;
            state.tasks[slot].user_mode = original_user_mode;
            state.tasks[slot].user_mapping_quarantined = original_quarantine;
            state.tasks[slot].waiting_for = original_waiting_for;

            rejects_wait_target
                && rejects_live_child
                && rejects_quarantined
                && find_available_task_slot(state) == Some(slot)
        } else {
            false
        }
    } else {
        false
    };

    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    passed
}

extern "C" fn thread_trampoline(entry: ThreadEntry, argument: usize) -> ! {
    entry(argument);
    exit_current()
}

extern "C" fn thread_returned() -> ! {
    exit_current()
}

/// Terminates the current kernel thread. Its slot can be reused only after
/// the scheduler has switched execution to a different stack.
pub fn exit_current() -> ! {
    exit_current_with_code(0)
}

/// Terminates the current task and records the status for a waiter.
pub fn exit_current_with_code(exit_code: i64) -> ! {
    let _kernel_lock = crate::kernel_lock::acquire_if_needed().unwrap_or_else(|_| crate::halt());
    unsafe {
        asm!("cli", options(nostack));
    }

    let current_cpu = current_cpu_index();
    let mut parent_cpu_to_wake = None;
    let mut session_cpus_to_wake = [usize::MAX; MAX_TASKS];
    let mut session_cpu_count = 0usize;
    {
        let state = unsafe { &mut *SCHEDULER.0.get() };
        let current = state.current_tasks[current_cpu];
        if state.initialized && current < state.task_count {
            let exiting_id = TaskId {
                slot: current,
                generation: state.tasks[current].generation,
            };
            let exiting_session = state.tasks[current].session_id;
            let is_session_leader = state.tasks[current].session_leader;
            if exiting_session != 0 {
                for slot in 0..state.task_count {
                    if slot == current {
                        continue;
                    }
                    let task = &mut state.tasks[slot];
                    let should_terminate = is_session_leader || task.parent == Some(exiting_id);
                    if !should_terminate
                        || !task.user_mode
                        || task.process_id == 0
                        || task.session_id != exiting_session
                        || matches!(task.state, TaskState::Empty | TaskState::Terminated)
                    {
                        continue;
                    }
                    task.session_closed = true;
                    task.termination_requested = true;
                    let owner = task.owner_cpu;
                    if owner != current_cpu
                        && !session_cpus_to_wake[..session_cpu_count].contains(&owner)
                        && session_cpu_count < session_cpus_to_wake.len()
                    {
                        session_cpus_to_wake[session_cpu_count] = owner;
                        session_cpu_count += 1;
                    }
                }
            }
            #[cfg(feature = "smp-test-hooks")]
            if crate::smp::tlb_ack_timeout_test_requested()
                && !task_stack_guard_intact(&state.tasks[current])
            {
                let task = &state.tasks[current];
                crate::serial_write_raw(b"SHINU_KERNEL_TASK_STACK_GUARD_CORRUPTED slot=");
                crate::serial_write_u64_raw(current as u64);
                crate::serial_write_raw(b" pid=");
                crate::serial_write_u64_raw(task.process_id);
                crate::serial_write_raw(b" owner_cpu=");
                crate::serial_write_u64_raw(task.owner_cpu as u64);
                let stack_start = task.stack.0.as_ptr() as usize;
                let stack_end = stack_start.saturating_add(TASK_STACK_SIZE);
                let current_rsp: usize;
                unsafe {
                    asm!(
                        "mov {}, rsp",
                        out(reg) current_rsp,
                        options(nomem, nostack, preserves_flags),
                    );
                }
                crate::serial_write_raw(b" edge_bytes=");
                crate::serial_write_u64_raw(task_stack_guard_damage_from_stack_edge(task) as u64);
                crate::serial_write_raw(b" rsp_below_bytes=");
                crate::serial_write_u64_raw(stack_start.saturating_sub(current_rsp) as u64);
                crate::serial_write_raw(b" rsp_used_bytes=");
                crate::serial_write_u64_raw(stack_end.saturating_sub(current_rsp) as u64);
                crate::serial_write_raw(b" high_watermark_bytes=");
                crate::serial_write_u64_raw(task_stack_high_watermark(task) as u64);
                crate::serial_write_raw(b"\\r\\n");
            }

            // Wake the exact parent waiter at the point the child becomes
            // terminal. Do not rely solely on a later timer scan: the parent
            // may be the only runnable task on this CPU after a nested wait.
            #[cfg(feature = "smp-test-hooks")]
            if crate::smp::tlb_ack_timeout_test_requested() {
                let parent = state.tasks[current].parent;
                crate::serial_write_raw(b"SHINU_TLB_EXIT_REL current=");
                crate::serial_write_u64_raw(current as u64);
                crate::serial_write_raw(b" parent=");
                crate::serial_write_u64_raw(parent.map_or(usize::MAX, |id| id.slot) as u64);
                crate::serial_write_raw(b" waiter=");
                crate::serial_write_u64_raw(
                    state.tasks[current]
                        .waiting_for
                        .map_or(usize::MAX, |id| id.slot) as u64,
                );
                if let Some(parent_id) = parent {
                    if parent_id.slot < state.task_count {
                        crate::serial_write_raw(b" parent_state=");
                        crate::serial_write_u64_raw(match state.tasks[parent_id.slot].state {
                            TaskState::Empty => 0,
                            TaskState::Ready => 1,
                            TaskState::Running => 2,
                            TaskState::Waiting => 3,
                            TaskState::WaitingIpc => 4,
                            TaskState::Sleeping => 5,
                            TaskState::WaitingPower => 6,
                            TaskState::Terminated => 7,
                            TaskState::WaitingInput => 8,
                            TaskState::WaitingPipeRead => 9,
                            TaskState::WaitingPipeWrite => 10,
                            TaskState::WaitingAny => 11,
                        });
                        crate::serial_write_raw(b" parent_waiter=");
                        crate::serial_write_u64_raw(
                            state.tasks[parent_id.slot]
                                .waiting_for
                                .map_or(usize::MAX, |id| id.slot)
                                as u64,
                        );
                    }
                }
                crate::serial_write_raw(b"\r\n");
            }
            if let Some(parent_id) = state.tasks[current].parent {
                if parent_id.slot < state.task_count
                    && state.tasks[parent_id.slot].generation == parent_id.generation
                    && state.tasks[parent_id.slot].waiting_for == Some(exiting_id)
                    && state.tasks[parent_id.slot].state == TaskState::Waiting
                {
                    state.tasks[parent_id.slot].state = TaskState::Ready;
                    parent_cpu_to_wake = Some(state.tasks[parent_id.slot].owner_cpu);
                } else if parent_id.slot < state.task_count
                    && state.tasks[parent_id.slot].generation == parent_id.generation
                    && state.tasks[parent_id.slot].state == TaskState::WaitingAny
                    && state.tasks[parent_id.slot].wait_any_mask & WAIT_ANY_CHILD != 0
                {
                    state.tasks[parent_id.slot].state = TaskState::Ready;
                    parent_cpu_to_wake = Some(state.tasks[parent_id.slot].owner_cpu);
                }
            }

            // Detach children without introducing a dedicated init/reaper process.
            // Their completed resources are reclaimed here only when they are
            // different from the current task; running orphans are reaped by a
            // later timer interrupt after the scheduler switches away from them.
            for child_slot in 0..state.task_count {
                if child_slot == current || state.tasks[child_slot].parent != Some(exiting_id) {
                    continue;
                }

                state.tasks[child_slot].parent = None;
                state.tasks[child_slot].completion_consumed = true;
                if state.tasks[child_slot].state == TaskState::Terminated {
                    if crate::smp::cpu_failed(state.tasks[child_slot].owner_cpu) {
                        state.tasks[child_slot].completion_consumed = true;
                    } else if state.current_tasks.contains(&child_slot) {
                        REAP_PENDING.store(true, Ordering::Release);
                    } else {
                        let _ = release_user_resources(state, child_slot);
                    }
                }
            }

            close_terminated_user_io(state, current);
            state.tasks[current].waiting_for = None;
            state.tasks[current].exit_code = Some(exit_code);
            state.tasks[current].state = TaskState::Terminated;
            REAP_PENDING.store(true, Ordering::Release);
        }
    }

    // This path never returns to the syscall dispatcher. Release serialization
    // before notifying the parent so its reschedule IPI can acquire the lock.
    #[cfg(feature = "smp-test-hooks")]
    if crate::smp::tlb_ack_timeout_test_requested() {
        crate::serial_write_raw(b"SHINU_TLB_TEST_EXIT cpu=");
        crate::serial_write_u64_raw(current_cpu as u64);
        crate::serial_write_raw(b" parent_cpu=");
        crate::serial_write_u64_raw(parent_cpu_to_wake.unwrap_or(usize::MAX) as u64);
        crate::serial_write_raw(b"\r\n");
    }
    let _ = crate::kernel_lock::release_current();
    if let Some(owner_cpu) = parent_cpu_to_wake {
        let _ = crate::smp::send_reschedule_ipi(owner_cpu);
    }
    for owner_cpu in session_cpus_to_wake.iter().take(session_cpu_count) {
        if *owner_cpu < crate::smp::MAX_CPUS && !crate::smp::cpu_failed(*owner_cpu) {
            let _ = crate::smp::send_reschedule_ipi(*owner_cpu);
        }
    }

    // The timer interrupt (or the explicit parent reschedule IPI) moves
    // execution away from this terminated stack.
    loop {
        unsafe {
            asm!("sti", "hlt", options(nostack));
        }
    }
}

extern "C" fn worker_task(argument: usize) {
    let (progress, xmm0_marker) = match argument {
        0 => (&WORKER_PROGRESS[0], 0x1357_9BDF_2468_ACE0u64),
        1 => (&WORKER_PROGRESS[1], 0xFEDC_BA98_7654_3210u64),
        _ => exit_current(),
    };

    if argument == 0 {
        let start_tick = clock::ticks();
        if sleep_ticks(WORKER_SLEEP_TEST_TICKS).is_err() {
            exit_current();
        }
        WORKER_SLEEP_ELAPSED.store(clock::ticks().saturating_sub(start_tick), Ordering::Release);
    }

    loop {
        progress.fetch_add(1, Ordering::Relaxed);
        reap_terminated_tasks();
        let observed_xmm0: u64;
        unsafe {
            // Keep the marker in XMM0 across HLT so timer-driven switches must
            // restore this task's own FXSAVE image before returning here.
            asm!(
                "movq xmm0, {marker}",
                "hlt",
                "movq {observed}, xmm0",
                marker = in(reg) xmm0_marker,
                observed = lateout(reg) observed_xmm0,
                out("xmm0") _,
                options(nostack),
            );
        }
        if observed_xmm0 != xmm0_marker {
            WORKER_FX_FAILURES.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "smp-test-hooks")]
            if crate::smp::tlb_ack_timeout_test_requested() {
                crate::serial_write_raw(b"SHINU_WORKER_FX_MISMATCH worker=");
                crate::serial_write_u64_raw(argument as u64);
                crate::serial_write_raw(b" expected=");
                crate::serial_write_u64_raw(xmm0_marker);
                crate::serial_write_raw(b" observed=");
                crate::serial_write_u64_raw(observed_xmm0);
                crate::serial_write_raw(b"\r\n");
            }
            exit_current();
        }
    }
}

/// Blocks the current kernel thread for at least the requested number of timer ticks.
///
/// The scheduler must be active and maskable interrupts must be enabled. The
/// current implementation uses the shared 100 Hz clock and scans its fixed task
/// table during each timer interrupt; it does not allocate or use a wait queue.
pub fn sleep_ticks(ticks: u64) -> Result<(), SleepError> {
    let _kernel_lock = crate::kernel_lock::acquire_if_needed().unwrap_or_else(|_| crate::halt());
    if ticks == 0 {
        return Ok(());
    }

    if interrupts_are_disabled() {
        return Err(SleepError::InterruptsDisabled);
    }

    unsafe {
        asm!("cli", options(nostack));
    }

    let current = {
        let state = unsafe { &mut *SCHEDULER.0.get() };
        if !state.active {
            unsafe {
                asm!("sti", options(nostack));
            }
            return Err(SleepError::SchedulerInactive);
        }

        let current = state.current_tasks[current_cpu_index()];
        if current >= state.task_count || state.tasks[current].state != TaskState::Running {
            unsafe {
                asm!("sti", options(nostack));
            }
            return Err(SleepError::InvalidCurrentTask);
        }
        if state.tasks[current].pending_sigint {
            unsafe {
                asm!("sti", options(nostack));
            }
            return Err(SleepError::Interrupted);
        }

        state.tasks[current].wake_at_tick = clock::ticks().saturating_add(ticks);
        state.tasks[current].state = TaskState::Sleeping;
        current
    };

    let mut lock_suspended = crate::kernel_lock::suspend_current();
    if !lock_suspended {
        crate::halt();
    }

    // Keep the state check and the STI; HLT pair atomic with respect to IRQs:
    // this prevents a timer tick from being lost between checking and sleeping.
    loop {
        unsafe {
            asm!("cli", options(nostack));
        }

        if crate::kernel_lock::resume_current(lock_suspended).is_err() {
            crate::halt();
        }
        let (is_running, interrupted) = {
            let state = unsafe { &*SCHEDULER.0.get() };
            let is_running = state.current_tasks[current_cpu_index()] == current
                && state.tasks[current].state == TaskState::Running;
            (
                is_running,
                is_running && state.tasks[current].pending_sigint,
            )
        };

        if interrupted {
            unsafe {
                asm!("sti", options(nostack));
            }
            return Err(SleepError::Interrupted);
        }

        if is_running {
            unsafe {
                asm!("sti", options(nostack));
            }
            return Ok(());
        }

        lock_suspended = crate::kernel_lock::suspend_current();
        if !lock_suspended {
            crate::halt();
        }
        unsafe {
            asm!("sti", "hlt", options(nostack));
        }
    }
}

/// Blocks the current task on the power-transition mailbox. The supplied
/// predicate is checked under scheduler serialization before sleeping and
/// after every wake, preventing a completion notification from being lost.
pub fn wait_for_power_transition<F>(timeout_ticks: u64, ready: F) -> Result<bool, SleepError>
where
    F: Fn() -> bool,
{
    let _kernel_lock = if crate::kernel_lock::is_owned_by_current_cpu() {
        None
    } else {
        Some(crate::kernel_lock::acquire_bounded(200).unwrap_or_else(|_| crate::halt()))
    };
    if interrupts_are_disabled() {
        return Err(SleepError::InterruptsDisabled);
    }

    unsafe {
        asm!("cli", options(nostack));
    }
    let current = {
        let state = unsafe { &mut *SCHEDULER.0.get() };
        if !state.active {
            unsafe {
                asm!("sti", options(nostack));
            }
            return Err(SleepError::SchedulerInactive);
        }
        let current = state.current_tasks[current_cpu_index()];
        if current >= state.task_count || state.tasks[current].state != TaskState::Running {
            unsafe {
                asm!("sti", options(nostack));
            }
            return Err(SleepError::InvalidCurrentTask);
        }
        if ready() {
            unsafe {
                asm!("sti", options(nostack));
            }
            return Ok(true);
        }
        state.tasks[current].wake_at_tick = clock::ticks().saturating_add(timeout_ticks);
        state.tasks[current].state = TaskState::WaitingPower;
        current
    };

    let mut lock_suspended = crate::kernel_lock::suspend_current();
    if !lock_suspended {
        crate::halt();
    }

    loop {
        // The bounded lock acquisition uses the timer deadline, so interrupts
        // must remain enabled while it waits for another process context.
        unsafe {
            asm!("sti", options(nostack));
        }
        if crate::kernel_lock::resume_current_bounded(lock_suspended, 200).is_err() {
            // Continuing without the global serialization lock would violate
            // the scheduler and process-context invariants.
            crate::halt();
        }
        unsafe {
            asm!("cli", options(nostack));
        }

        let (is_running, is_ready, timed_out) = {
            let state = unsafe { &mut *SCHEDULER.0.get() };
            let running = state.current_tasks[current_cpu_index()] == current
                && state.tasks[current].state == TaskState::Running;
            (
                running,
                ready(),
                clock::ticks() >= state.tasks[current].wake_at_tick,
            )
        };
        if is_running && (is_ready || timed_out) {
            unsafe {
                asm!("sti", options(nostack));
            }
            return Ok(is_ready);
        }
        if is_running {
            unsafe {
                (&mut *SCHEDULER.0.get()).tasks[current].state = TaskState::WaitingPower;
            }
        }

        lock_suspended = crate::kernel_lock::suspend_current();
        if !lock_suspended {
            crate::halt();
        }
        unsafe {
            asm!("sti", "hlt", options(nomem, nostack));
        }
    }
}

fn worker_progress_snapshot() -> u64 {
    WORKER_PROGRESS[0]
        .load(Ordering::Acquire)
        .saturating_add(WORKER_PROGRESS[1].load(Ordering::Acquire))
}

/// Resets the single-CPU TTY wait self-test counters before launching its fixture.
pub fn reset_input_wait_verification() {
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    INPUT_WAIT_CALLS.store(0, Ordering::Release);
    INPUT_WAIT_TIMER_RESUMES.store(0, Ordering::Release);
    INPUT_WAIT_PROGRESS_FAILURES.store(0, Ordering::Release);
    INPUT_WAIT_SPURIOUS_RESUMES.store(0, Ordering::Release);
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
}

/// Number of times a TTY waiter was made runnable without input being available.
pub fn input_wait_spurious_resumes() -> u64 {
    INPUT_WAIT_SPURIOUS_RESUMES.load(Ordering::Acquire)
}

/// Returns whether every observed input wait avoided timer-only resumption and
/// at least one background worker made progress while the reader was parked.
pub fn input_wait_verification() -> Option<bool> {
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    let calls = INPUT_WAIT_CALLS.load(Ordering::Acquire);
    let passed = INPUT_WAIT_TIMER_RESUMES.load(Ordering::Acquire) == 0
        && INPUT_WAIT_PROGRESS_FAILURES.load(Ordering::Acquire) == 0;
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }

    (calls != 0).then_some(passed)
}

/// Parks the current task until the caller's input predicate becomes true.
///
/// The predicate is checked with local maskable interrupts disabled before
/// publishing WaitingInput. The keyboard IRQ publishes the event to the queue
/// observed by this predicate before its final notify_input_ready() call, so
/// STI;HLT cannot lose an input event at the empty-check/park boundary. The
/// predicate must be bounded and IRQ-independent.
///
/// System calls enter through an interrupt gate with IF already clear. This
/// routine temporarily enables interrupts while parked, then restores the
/// caller's original IF state before returning to the syscall dispatcher.
pub fn wait_for_input(
    input_available: fn(u64) -> bool,
    input_context: u64,
) -> Result<(), InputWaitError> {
    let _kernel_lock = crate::kernel_lock::acquire_if_needed().unwrap_or_else(|_| crate::halt());
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }

    let setup = {
        let state = unsafe { &mut *SCHEDULER.0.get() };
        if !state.active {
            Err(InputWaitError::SchedulerInactive)
        } else {
            let current = state.current_tasks[current_cpu_index()];
            if current >= state.task_count || state.tasks[current].state != TaskState::Running {
                Err(InputWaitError::InvalidCurrentTask)
            } else if input_available(input_context) {
                Ok(None)
            } else {
                state.tasks[current].input_wait_predicate = Some(input_available);
                state.tasks[current].input_wait_context = input_context;
                state.tasks[current].state = TaskState::WaitingInput;
                Ok(Some(current))
            }
        }
    };

    let current = match setup {
        Err(error) => {
            if restore_interrupts {
                unsafe {
                    asm!("sti", options(nostack));
                }
            }
            return Err(error);
        }
        Ok(None) => {
            if restore_interrupts {
                unsafe {
                    asm!("sti", options(nostack));
                }
            }
            return Ok(());
        }
        Ok(Some(current)) => current,
    };

    let mut lock_suspended = crate::kernel_lock::suspend_current();
    if !lock_suspended {
        crate::halt();
    }
    let worker_progress_before = worker_progress_snapshot();
    let tick_at_wait_start = clock::ticks();
    INPUT_WAIT_CALLS.fetch_add(1, Ordering::AcqRel);

    loop {
        // If an IRQ arrives after STI but before HLT, the CPU services it and
        // does not sleep. Otherwise HLT is released by a later interrupt.
        let tick_before_halt = clock::ticks();
        unsafe {
            asm!("sti", "hlt", options(nostack));
            asm!("cli", options(nostack));
        }

        if crate::kernel_lock::resume_current(lock_suspended).is_err() {
            crate::halt();
        }
        let input_ready = {
            let state = unsafe { &mut *SCHEDULER.0.get() };
            if state.current_tasks[current_cpu_index()] == current && input_available(input_context)
            {
                // The IRQ may have marked this task Ready before the timer
                // switched away from it. It is still the executing context.
                state.tasks[current].state = TaskState::Running;
                state.tasks[current].input_wait_predicate = None;
                state.tasks[current].input_wait_context = 0;
                true
            } else {
                // A timer can return to this context when no other task is
                // runnable. Keep it parked rather than making it runnable.
                if state.current_tasks[current_cpu_index()] == current
                    && state.tasks[current].state == TaskState::Running
                {
                    INPUT_WAIT_SPURIOUS_RESUMES.fetch_add(1, Ordering::AcqRel);
                    if clock::ticks() > tick_before_halt {
                        INPUT_WAIT_TIMER_RESUMES.fetch_add(1, Ordering::AcqRel);
                    }
                    state.tasks[current].state = TaskState::WaitingInput;
                }
                false
            }
        };

        if input_ready {
            // A character may arrive before the first timer tick. Only require
            // worker progress when the task was parked across at least one
            // scheduler quantum.
            if clock::ticks() > tick_at_wait_start
                && worker_progress_snapshot() == worker_progress_before
            {
                INPUT_WAIT_PROGRESS_FAILURES.fetch_add(1, Ordering::AcqRel);
            }
            if restore_interrupts {
                unsafe {
                    asm!("sti", options(nostack));
                }
            }
            return Ok(());
        }

        lock_suspended = crate::kernel_lock::suspend_current();
        if !lock_suspended {
            crate::halt();
        }
    }
}

fn wake_wait_any_tasks(
    state: &mut SchedulerState,
    source: u64,
    pipe: Option<crate::pipe_abi::PipeIdentity>,
) {
    for task in state.tasks.iter_mut().take(state.task_count) {
        if task.state != TaskState::WaitingAny || task.wait_any_mask & source == 0 {
            continue;
        }
        if source == WAIT_ANY_PIPE_READ && task.wait_any_pipe != pipe {
            continue;
        }
        task.state = TaskState::Ready;
        if task.owner_cpu != current_cpu_index() {
            let _ = crate::smp::send_reschedule_ipi(task.owner_cpu);
        }
    }
}

/// Announces a keyboard, pointer, or focus transition to blocked input readers.
///
/// The producer publishes the event before calling this method. IRQ callers
/// only set an atomic predicate; scheduler state is updated in process context.
pub fn notify_input_ready() {
    // IRQ context only publishes an atomic event. Scheduler state is changed
    // later by the process-context/timer path under kernel serialization.
    INPUT_PENDING.store(true, Ordering::Release);
}

/// Exposes the current interrupt state to the pipe subsystem.
pub(crate) fn interrupts_are_disabled_for_pipe() -> bool {
    interrupts_are_disabled()
}

/// Wakes tasks waiting on either condition for this exact pipe generation.
pub fn notify_pipe_ready(identity: crate::pipe_abi::PipeIdentity) {
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    let state = unsafe { &mut *SCHEDULER.0.get() };
    if state.active {
        for task in state.tasks.iter_mut().take(state.task_count) {
            if (task.waiting_pipe == Some(identity)
                && matches!(
                    task.state,
                    TaskState::WaitingPipeRead | TaskState::WaitingPipeWrite
                ))
                || (task.state == TaskState::WaitingAny
                    && task.wait_any_mask & WAIT_ANY_PIPE_READ != 0
                    && task.wait_any_pipe == Some(identity))
            {
                task.state = TaskState::Ready;
                if task.owner_cpu != current_cpu_index() {
                    let _ = crate::smp::send_reschedule_ipi(task.owner_cpu);
                }
            }
        }
    }
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
}

/// Parks the current ring-3 task until the pipe predicate becomes true.
/// Predicate checks and publication of the wait state share the CLI boundary.
pub fn wait_for_pipe(
    identity: crate::pipe_abi::PipeIdentity,
    writing: bool,
    required: usize,
    ready: fn(crate::pipe_abi::PipeIdentity, usize) -> bool,
) -> Result<(), WaitError> {
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    let setup = {
        let state = unsafe { &mut *SCHEDULER.0.get() };
        let current = state.current_tasks[current_cpu_index()];
        if !state.active {
            Err(WaitError::SchedulerInactive)
        } else if current >= state.task_count {
            Err(WaitError::InvalidCurrentTask)
        } else if !state.tasks[current].user_mode {
            Err(WaitError::NotUserTask)
        } else if state.tasks[current].state != TaskState::Running {
            Err(WaitError::InvalidCurrentTask)
        } else if ready(identity, required) {
            Ok(None)
        } else {
            // The pipe layer has registered this waiter already. Preserve the
            // identity even for a pre-existing signal so completion can release it.
            state.tasks[current].waiting_pipe = Some(identity);
            if state.tasks[current].pending_sigint {
                Ok(Some(current))
            } else {
                state.tasks[current].state = if writing {
                    TaskState::WaitingPipeWrite
                } else {
                    TaskState::WaitingPipeRead
                };
                Ok(Some(current))
            }
        }
    };
    let current = match setup {
        Err(error) => {
            if restore_interrupts {
                unsafe {
                    asm!("sti", options(nostack));
                }
            }
            return Err(error);
        }
        Ok(None) => {
            if restore_interrupts {
                unsafe {
                    asm!("sti", options(nostack));
                }
            }
            return Ok(());
        }
        Ok(Some(current)) => current,
    };

    let interrupted_before_wait = {
        let state = unsafe { &*SCHEDULER.0.get() };
        state.current_tasks[current_cpu_index()] == current
            && state.tasks[current].state == TaskState::Running
            && state.tasks[current].pending_sigint
    };
    if interrupted_before_wait {
        if restore_interrupts {
            unsafe {
                asm!("sti", options(nostack));
            }
        }
        return Err(WaitError::Interrupted);
    }

    let mut lock_suspended = crate::kernel_lock::suspend_current();
    if !lock_suspended {
        crate::halt();
    }
    loop {
        unsafe {
            asm!("sti", "hlt", options(nostack));
        }
        unsafe {
            asm!("cli", options(nostack));
        }
        if crate::kernel_lock::resume_current(lock_suspended).is_err() {
            crate::halt();
        }
        let state = unsafe { &mut *SCHEDULER.0.get() };
        let current_is_running = state.current_tasks[current_cpu_index()] == current
            && state.tasks[current].state == TaskState::Running;
        if current_is_running && ready(identity, required) {
            state.tasks[current].state = TaskState::Running;
            if restore_interrupts {
                unsafe {
                    asm!("sti", options(nostack));
                }
            }
            return Ok(());
        }
        if current_is_running && state.tasks[current].pending_sigint {
            if restore_interrupts {
                unsafe {
                    asm!("sti", options(nostack));
                }
            }
            return Err(WaitError::Interrupted);
        }
        if current_is_running {
            state.tasks[current].state = if writing {
                TaskState::WaitingPipeWrite
            } else {
                TaskState::WaitingPipeRead
            };
        }
        lock_suspended = crate::kernel_lock::suspend_current();
        if !lock_suspended {
            crate::halt();
        }
    }
}

/// Completes the waiter reference for a pipe operation and clears the
/// current task's scheduler registration atomically with respect to cancellation.
pub fn complete_pipe_wait(identity: crate::pipe_abi::PipeIdentity) -> Result<(), ()> {
    let _kernel_lock = crate::kernel_lock::acquire_if_needed().unwrap_or_else(|_| crate::halt());
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    let current = current_cpu_index();
    let released = crate::pipes::remove_waiter(identity);
    let state = unsafe { &mut *SCHEDULER.0.get() };
    if current < crate::smp::MAX_CPUS {
        let slot = state.current_tasks[current];
        if slot < state.task_count && state.tasks[slot].waiting_pipe == Some(identity) {
            state.tasks[slot].waiting_pipe = None;
        }
    }
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    released.map_err(|_| ())
}

/// Sleeps for at least the requested number of milliseconds.
///
/// Durations are rounded up to the scheduler's 100 Hz tick interval.
pub fn sleep_millis(milliseconds: u64) -> Result<(), SleepError> {
    let whole_seconds = milliseconds / 1_000;
    let remaining_millis = milliseconds % 1_000;
    let fractional_ticks = remaining_millis
        .saturating_mul(clock::TICK_HZ)
        .saturating_add(999)
        / 1_000;
    let ticks = whole_seconds
        .saturating_mul(clock::TICK_HZ)
        .saturating_add(fractional_ticks);

    sleep_ticks(ticks)
}

/// Initializes the fixed-capacity kernel task table. Call once with interrupts disabled.
///
/// Task 0 is the bootstrap thread running on the Limine-provided kernel stack.
/// Tasks 1 and 2 are the initial background workers; remaining slots are available
/// for runtime-created threads.
pub fn initialize() -> Result<(), SchedulerError> {
    if !interrupts_are_disabled() {
        return Err(SchedulerError::InterruptsEnabled);
    }

    let kernel_root_physical = paging::current_root_physical().map_err(SchedulerError::Paging)?;
    let state = unsafe { &mut *SCHEDULER.0.get() };
    if state.initialized {
        return Err(SchedulerError::AlreadyInitialized);
    }

    if !prepare_task(&mut state.tasks[1], worker_task, 0)
        || !prepare_task(&mut state.tasks[2], worker_task, 1)
    {
        return Err(SchedulerError::InvalidTaskStack);
    }

    state.tasks[0].saved_stack_pointer = 0;
    state.tasks[0].state = TaskState::Running;
    state.tasks[0].owner_cpu = 0;
    state.current_tasks[0] = 0;
    state.current_generations[0] = state.tasks[0].generation;
    state.task_count = MAX_TASKS;
    state.kernel_root_physical = kernel_root_physical;
    state.active = false;
    state.initialized = true;

    Ok(())
}

#[cfg(feature = "smp-test-hooks")]
pub fn is_active_for_test() -> bool {
    let _kernel_lock = crate::kernel_lock::acquire_if_needed().unwrap_or_else(|_| crate::halt());
    let state = unsafe { &*SCHEDULER.0.get() };
    state.initialized && state.active
}

#[cfg(feature = "smp-test-hooks")]
pub fn diagnostic_state_for_test() -> (bool, bool, usize, usize, bool) {
    let _kernel_lock = crate::kernel_lock::acquire_if_needed().unwrap_or_else(|_| crate::halt());
    let state = unsafe { &*SCHEDULER.0.get() };
    let cpu = current_cpu_index();
    let current = state.current_tasks.get(cpu).copied().unwrap_or(MAX_TASKS);
    let guards_intact = state
        .tasks
        .iter()
        .take(state.task_count.min(MAX_TASKS))
        .all(task_stack_guard_intact);
    (
        state.initialized,
        state.active,
        state.task_count,
        current,
        guards_intact,
    )
}

/// Returns the kernel page-table root captured before scheduler startup.
pub fn kernel_root_physical() -> Option<u64> {
    let state = unsafe { &*SCHEDULER.0.get() };
    if state.initialized {
        Some(state.kernel_root_physical)
    } else {
        None
    }
}

/// Enables timer-driven preemption. The timer backend must already be active.
pub fn start() -> Result<(), SchedulerError> {
    if !interrupts_are_disabled() {
        return Err(SchedulerError::InterruptsEnabled);
    }

    let state = unsafe { &mut *SCHEDULER.0.get() };
    if !state.initialized {
        return Err(SchedulerError::NotInitialized);
    }
    if state.active {
        return Err(SchedulerError::AlreadyStarted);
    }

    // Prefer the first scheduler-online AP for the first user process when
    // available, keeping CPU 0 responsive for the privileged recovery shell
    // and device IRQs. A BSP-only machine naturally falls back to CPU 0.
    state.next_cpu_assignment = 1;
    state.active = true;
    crate::smp::set_bsp_scheduler_online(true);
    Ok(())
}

/// Creates a kernel thread in an unused or safely-reusable task slot.
///
/// The task table is fixed-capacity and each slot owns a static 16 KiB stack.
/// Terminated slots are reused only after the scheduler has switched away from
/// their old stack. All tasks currently share ring 0 and one address space.
pub fn spawn(entry: ThreadEntry, argument: usize) -> Result<TaskId, SchedulerError> {
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }

    let result = {
        let state = unsafe { &mut *SCHEDULER.0.get() };
        if !state.initialized {
            Err(SchedulerError::NotInitialized)
        } else {
            match find_available_task_slot(state) {
                None => Err(SchedulerError::TaskCapacityReached),
                Some(slot) => {
                    let task = &mut state.tasks[slot];
                    match task.generation.checked_add(1) {
                        None => Err(SchedulerError::TaskGenerationExhausted),
                        Some(generation) => {
                            let _ = release_user_resources(state, slot);
                            let task = &mut state.tasks[slot];
                            if prepare_task(task, entry, argument) {
                                task.owner_cpu = 0;
                                task.generation = generation;
                                Ok(TaskId { slot, generation })
                            } else {
                                Err(SchedulerError::InvalidTaskStack)
                            }
                        }
                    }
                }
            }
        }
    };

    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }

    result
}

/// Creates an isolated kernel test task pinned to a selected online CPU.
#[cfg(feature = "smp-test-hooks")]
pub(crate) fn spawn_test_task_on_cpu(
    entry: ThreadEntry,
    argument: usize,
    owner_cpu: usize,
) -> Result<TaskId, SchedulerError> {
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }

    let result = {
        let state = unsafe { &mut *SCHEDULER.0.get() };
        if !state.initialized || !crate::smp::scheduler_online(owner_cpu) {
            Err(SchedulerError::NotInitialized)
        } else {
            match find_available_task_slot(state) {
                None => Err(SchedulerError::TaskCapacityReached),
                Some(slot) => {
                    let task = &mut state.tasks[slot];
                    match task.generation.checked_add(1) {
                        None => Err(SchedulerError::TaskGenerationExhausted),
                        Some(generation) => {
                            let _ = release_user_resources(state, slot);
                            let task = &mut state.tasks[slot];
                            if prepare_task(task, entry, argument) {
                                task.owner_cpu = owner_cpu;
                                task.generation = generation;
                                Ok(TaskId { slot, generation })
                            } else {
                                Err(SchedulerError::InvalidTaskStack)
                            }
                        }
                    }
                }
            }
        }
    };

    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }

    result
}

/// Publishes a fully prepared user address space as a schedulable task.
///
/// All page allocation and mapping is completed before the task becomes visible
/// to the timer scheduler. On every error path the local address space and page
/// owners are dropped without exposing a partially initialized process.
fn enqueue_user_task(
    address_space: paging::AddressSpace,
    user_pages: [Option<UserPage>; MAX_USER_PAGES],
    entry_point: u64,
    user_stack_pointer: u64,
    parent: Option<TaskId>,
    expose_process_identity: bool,
    power_capability: bool,
    stdio: StdioBindings,
) -> Result<(TaskId, Option<ProcessId>), SchedulerError> {
    // Slot selection, generation assignment, parent linkage, and publication
    // must be one SMP-serialized transaction. CLI alone protects only this CPU.
    let _kernel_lock = crate::kernel_lock::acquire_if_needed().unwrap_or_else(|_| crate::halt());
    let mut address_space = Some(address_space);
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }

    let result = {
        let state = unsafe { &mut *SCHEDULER.0.get() };
        if !state.initialized {
            Err(SchedulerError::NotInitialized)
        } else if !state.active || !crate::power::process_launch_allowed() {
            Err(SchedulerError::SchedulerInactive)
        } else if parent.is_some_and(|parent_id| {
            parent_id.slot < state.task_count
                && state.tasks[parent_id.slot].generation == parent_id.generation
                && state.tasks[parent_id.slot].session_closed
        }) {
            Err(SchedulerError::SessionClosed)
        } else if parent.is_some_and(|parent_id| {
            parent_id.slot >= state.task_count
                || state.current_tasks[current_cpu_index()] != parent_id.slot
                || state.tasks[parent_id.slot].generation != parent_id.generation
                || !state.tasks[parent_id.slot].user_mode
                || state.tasks[parent_id.slot].process_id == 0
                || state.tasks[parent_id.slot].state != TaskState::Running
        }) {
            Err(SchedulerError::NotUserTask)
        } else {
            match find_available_task_slot(state) {
                None => Err(SchedulerError::TaskCapacityReached),
                Some(slot) => match state.tasks[slot].generation.checked_add(1) {
                    None => Err(SchedulerError::TaskGenerationExhausted),
                    Some(generation) => {
                        let process_id = if expose_process_identity {
                            NEXT_PROCESS_ID
                                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                                    if current <= i64::MAX as u64 {
                                        current.checked_add(1)
                                    } else {
                                        None
                                    }
                                })
                                .map(ProcessId)
                                .map(Some)
                                .map_err(|_| SchedulerError::ProcessIdExhausted)
                        } else {
                            Ok(None)
                        };

                        match process_id {
                            Err(error) => Err(error),
                            Ok(process_id) => {
                                let (inherited_cwd, inherited_cwd_length, inherited_session_id) =
                                    parent
                                        .map(|parent_id| {
                                            let parent_task = &state.tasks[parent_id.slot];
                                            (
                                                parent_task.cwd,
                                                parent_task.cwd_length,
                                                parent_task.session_id,
                                            )
                                        })
                                        .unwrap_or((root_cwd(), 1, 0));
                                let _ = release_user_resources(state, slot);
                                let owner_cpu = choose_owner_cpu(state, parent);
                                let task = &mut state.tasks[slot];
                                if prepare_user_task(task, entry_point, user_stack_pointer) {
                                    task.owner_cpu = owner_cpu;
                                    task.address_space = address_space.take();
                                    task.user_pages = user_pages;
                                    task.user_mode = true;
                                    // Power authority is explicit and non-inheritable.
                                    // Child/background launch paths always pass false.
                                    task.power_capability = power_capability;
                                    task.session_id = inherited_session_id;
                                    task.session_leader = false;
                                    task.session_closed = false;
                                    task.cwd = inherited_cwd;
                                    task.cwd_length = inherited_cwd_length;
                                    task.exit_code = None;
                                    task.generation = generation;
                                    task.parent = parent;
                                    task.process_id = process_id.map_or(0, ProcessId::as_raw);
                                    task.stdin_at_eof = stdio.stdin_at_eof;
                                    task.termination_requested = false;
                                    task.pending_sigint = false;
                                    // Even a kernel-launched top-level process may
                                    // terminate before its TaskId waiter is registered.
                                    // Preserve every completion until wait consumes it
                                    // or a user parent explicitly detaches the child.
                                    task.completion_consumed = false;
                                    let retain_result = (|| {
                                        if let Some(identity) = stdio.stdin {
                                            if let Err(error) = crate::pipes::retain(
                                                identity,
                                                crate::pipe_abi::EndpointDirection::Read,
                                            ) {
                                                wake_pipe_waiters(state, identity);
                                                return Err(map_pipe_spawn_error(error));
                                            }
                                        }
                                        if let Some(identity) = stdio.stdout {
                                            if let Err(error) = crate::pipes::retain(
                                                identity,
                                                crate::pipe_abi::EndpointDirection::Write,
                                            ) {
                                                wake_pipe_waiters(state, identity);
                                                if let Some(stdin) = stdio.stdin {
                                                    let _ = crate::pipes::close(
                                                        stdin,
                                                        crate::pipe_abi::EndpointDirection::Read,
                                                    );
                                                    wake_pipe_waiters(state, stdin);
                                                }
                                                return Err(map_pipe_spawn_error(error));
                                            }
                                        }
                                        if let Some(identity) = stdio.stderr {
                                            if let Err(error) = crate::pipes::retain(
                                                identity,
                                                crate::pipe_abi::EndpointDirection::Write,
                                            ) {
                                                wake_pipe_waiters(state, identity);
                                                if let Some(stdout) = stdio.stdout {
                                                    let _ = crate::pipes::close(
                                                        stdout,
                                                        crate::pipe_abi::EndpointDirection::Write,
                                                    );
                                                    wake_pipe_waiters(state, stdout);
                                                }
                                                if let Some(stdin) = stdio.stdin {
                                                    let _ = crate::pipes::close(
                                                        stdin,
                                                        crate::pipe_abi::EndpointDirection::Read,
                                                    );
                                                    wake_pipe_waiters(state, stdin);
                                                }
                                                return Err(map_pipe_spawn_error(error));
                                            }
                                        }
                                        Ok(())
                                    })();
                                    if let Err(error) = retain_result {
                                        let _ = release_user_resources(state, slot);
                                        state.tasks[slot].state = TaskState::Empty;
                                        Err(error)
                                    } else {
                                        state.tasks[slot].stdin_pipe = stdio.stdin;
                                        state.tasks[slot].stdout_pipe = stdio.stdout;
                                        state.tasks[slot].stderr_pipe = stdio.stderr;
                                        let task_id = TaskId { slot, generation };

                                        // Grant child-to-parent messaging before interrupts
                                        // are restored and the new Ready task can be scheduled.
                                        let grant_result = match (parent, process_id) {
                                            (Some(parent_id), Some(child_pid)) => state.tasks
                                                [parent_id.slot]
                                                .ipc_senders
                                                .allow(child_pid.as_raw())
                                                .map_err(|_| SchedulerError::IpcPermissionCapacity),
                                            _ => Ok(()),
                                        };
                                        match grant_result {
                                            Ok(()) => Ok((task_id, process_id)),
                                            Err(error) => {
                                                let _ = release_user_resources(state, slot);
                                                state.tasks[slot].state = TaskState::Empty;
                                                Err(error)
                                            }
                                        }
                                    }
                                } else {
                                    Err(SchedulerError::InvalidTaskStack)
                                }
                            }
                        }
                    }
                },
            }
        }
    };

    if let Ok((task_id, _)) = &result {
        let owner = unsafe { (*SCHEDULER.0.get()).tasks[task_id.slot].owner_cpu };
        if owner != current_cpu_index() {
            let _ = crate::smp::send_reschedule_ipi(owner);
        }
    }

    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }

    result
}

/// Creates an isolated single-page user program with a private multi-page stack.
///
/// This small built-in test path remains useful for validating privilege
/// transitions independently of the filesystem-backed ELF loader.
pub fn spawn_user(program: &[u8]) -> Result<TaskId, SchedulerError> {
    if program.is_empty() {
        return Err(SchedulerError::InvalidUserProgram);
    }
    if program.len() > memory::PAGE_SIZE as usize {
        return Err(SchedulerError::UserProgramTooLarge);
    }

    let mut address_space = paging::AddressSpace::new().map_err(SchedulerError::Paging)?;
    let code_page = UserPage::allocate().ok_or(SchedulerError::OutOfMemory)?;

    unsafe {
        core::ptr::copy_nonoverlapping(program.as_ptr(), code_page.0.as_ptr(), program.len());
    }

    let code_physical = code_page
        .physical_address()
        .ok_or(SchedulerError::AddressSpaceCreationFailed)?;
    address_space
        .map_user_code_page(USER_CODE_BASE, code_physical)
        .map_err(SchedulerError::Paging)?;

    let mut user_pages = core::array::from_fn(|_| None);
    user_pages[0] = Some(code_page);
    for stack_index in 0..USER_STACK_PAGES {
        let stack_page = UserPage::allocate().ok_or(SchedulerError::OutOfMemory)?;
        let stack_virtual = USER_STACK_BASE + (stack_index as u64) * memory::PAGE_SIZE as u64;
        let stack_physical = stack_page
            .physical_address()
            .ok_or(SchedulerError::AddressSpaceCreationFailed)?;
        address_space
            .map_user_page(stack_virtual, stack_physical)
            .map_err(SchedulerError::Paging)?;
        user_pages[stack_index + 1] = Some(stack_page);
    }

    enqueue_user_task(
        address_space,
        user_pages,
        USER_CODE_BASE,
        USER_STACK_TOP,
        None,
        false,
        false,
        StdioBindings::empty(),
    )
    .map(|(task_id, _)| task_id)
}

/// Loads a validated static ELF64 executable into an isolated address space.
///
/// PT_LOAD file bytes are copied to their virtual offsets. Newly allocated
/// frames are zero-filled first, which supplies the required zero-filled
/// p_memsz - p_filesz tail (including complete BSS pages). Segment permissions
/// are applied independently; the parser rejects overlapping pages and W+X.
#[cfg(feature = "smp-test-hooks")]
fn allocation_test_resource_counts() -> (usize, usize, usize, usize) {
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    let state = unsafe { &*SCHEDULER.0.get() };
    let counts = (
        state.shared_pages,
        state.user_heap_pages,
        state.user_mapping_pages,
        state.dynamic_user_pages,
    );
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    counts
}

#[cfg(feature = "smp-test-hooks")]
pub fn elf_allocation_failure_self_test(program: &[u8]) -> bool {
    let image = match elf::parse(program) {
        Ok(image) => image,
        Err(_) => return false,
    };

    let mut pml4_keys = [0u64; MAX_USER_PAGES];
    let mut pdpt_keys = [0u64; MAX_USER_PAGES];
    let mut pd_keys = [0u64; MAX_USER_PAGES];
    let mut pml4_count = 0usize;
    let mut pdpt_count = 0usize;
    let mut pd_count = 0usize;
    let mut add_page_table_path = |virtual_address: u64| -> bool {
        let pml4_key = (virtual_address >> 39) & 0x1FF;
        let pdpt_key = (pml4_key << 9) | ((virtual_address >> 30) & 0x1FF);
        let pd_key = (pdpt_key << 9) | ((virtual_address >> 21) & 0x1FF);

        if !pml4_keys[..pml4_count].contains(&pml4_key) {
            if pml4_count == MAX_USER_PAGES {
                return false;
            }
            pml4_keys[pml4_count] = pml4_key;
            pml4_count += 1;
        }
        if !pdpt_keys[..pdpt_count].contains(&pdpt_key) {
            if pdpt_count == MAX_USER_PAGES {
                return false;
            }
            pdpt_keys[pdpt_count] = pdpt_key;
            pdpt_count += 1;
        }
        if !pd_keys[..pd_count].contains(&pd_key) {
            if pd_count == MAX_USER_PAGES {
                return false;
            }
            pd_keys[pd_count] = pd_key;
            pd_count += 1;
        }
        true
    };

    for segment in &image.segments {
        let mut virtual_page = segment.page_start;
        while virtual_page < segment.page_end {
            if !add_page_table_path(virtual_page) {
                return false;
            }
            let Some(next_page) = virtual_page.checked_add(memory::PAGE_SIZE) else {
                return false;
            };
            virtual_page = next_page;
        }
    }
    if !add_page_table_path(USER_STACK_BASE) {
        return false;
    }
    drop(add_page_table_path);

    let table_page_count = pml4_count + pdpt_count + pd_count;
    let allocation_count = 1usize
        .saturating_add(image.page_count)
        .saturating_add(table_page_count)
        .saturating_add(1); // initial user stack backing page
    if allocation_count == 0 {
        return false;
    }

    let pages_before = memory::allocated_page_count();

    // Fail each physical allocation before enqueue: the root page, every ELF
    // segment frame and intermediate page-table page, then the initial stack
    // frame and its page-table path. No successful probe may publish a task.
    for failure_after in 0..allocation_count {
        let tasks_before = task_counts();
        let resources_before = allocation_test_resource_counts();

        memory::set_allocation_failure_after_for_test(failure_after);
        let result = spawn_elf(program, &[b"elf-allocation-failure-self-test"]);
        memory::set_allocation_failure_after_for_test(usize::MAX);

        if !matches!(
            result,
            Err(SchedulerError::OutOfMemory)
                | Err(SchedulerError::Paging(paging::PagingError::OutOfMemory))
        ) || memory::allocated_page_count() != pages_before
            || task_counts() != tasks_before
            || allocation_test_resource_counts() != resources_before
        {
            return false;
        }

        // Prove the allocator remains usable after every partial loader unwind.
        let probe = memory::allocate_zeroed_page();
        let probe_released = probe.is_some_and(|page| unsafe { memory::free_page(page).is_ok() });
        if !probe_released || memory::allocated_page_count() != pages_before {
            return false;
        }
    }

    true
}

pub fn spawn_elf(bytes: &[u8], argv: &[&[u8]]) -> Result<TaskId, SchedulerError> {
    spawn_elf_with_parent(bytes, argv, None, StdioBindings::empty(), false)
        .map(|(task_id, _)| task_id)
}

/// Starts the one initial interactive shell and grants it the sole system-power
/// capability. A later replacement shell must not inherit this authority.
pub fn spawn_initial_shell_elf(bytes: &[u8], argv: &[&[u8]]) -> Result<TaskId, SchedulerError> {
    static INITIAL_POWER_CAPABILITY_GRANTED: AtomicBool = AtomicBool::new(false);
    if INITIAL_POWER_CAPABILITY_GRANTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err(SchedulerError::NotUserTask);
    }
    match spawn_elf_with_parent(bytes, argv, None, StdioBindings::empty(), true) {
        Ok((task_id, _)) => Ok(task_id),
        Err(error) => {
            INITIAL_POWER_CAPABILITY_GRANTED.store(false, Ordering::Release);
            Err(error)
        }
    }
}

pub fn spawn_child_elf_with_options(
    bytes: &[u8],
    argv: &[&[u8]],
    stdin_read_fd: u64,
    stdout_write_fd: u64,
    stdin_at_eof: bool,
) -> Result<ProcessId, SchedulerError> {
    let parent = current_user_task_id().ok_or(SchedulerError::NotUserTask)?;
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    let bindings_result = (|| {
        let state = unsafe { &*SCHEDULER.0.get() };
        if parent.slot >= state.task_count
            || state.tasks[parent.slot].generation != parent.generation
            || state.current_tasks[current_cpu_index()] != parent.slot
            || state.tasks[parent.slot].state != TaskState::Running
        {
            return Err(SchedulerError::NotUserTask);
        }
        let task = &state.tasks[parent.slot];
        let stdin = if stdin_read_fd == crate::pipe_abi::NO_PIPE_DESCRIPTOR {
            None
        } else {
            let slot = usize::try_from(stdin_read_fd)
                .ok()
                .and_then(|fd| fd.checked_sub(USER_FILE_DESCRIPTOR_BASE))
                .filter(|&slot| slot < MAX_USER_FILES)
                .ok_or(SchedulerError::InvalidPipeDescriptor)?;
            match task.user_files[slot].as_ref() {
                Some(UserDescriptor::PipeRead(identity)) => Some(*identity),
                Some(UserDescriptor::PipeWrite(_)) => {
                    return Err(SchedulerError::PipeDirectionMismatch);
                }
                _ => return Err(SchedulerError::InvalidPipeDescriptor),
            }
        };
        let stdout = if stdout_write_fd == crate::pipe_abi::NO_PIPE_DESCRIPTOR {
            None
        } else {
            let slot = usize::try_from(stdout_write_fd)
                .ok()
                .and_then(|fd| fd.checked_sub(USER_FILE_DESCRIPTOR_BASE))
                .filter(|&slot| slot < MAX_USER_FILES)
                .ok_or(SchedulerError::InvalidPipeDescriptor)?;
            match task.user_files[slot].as_ref() {
                Some(UserDescriptor::PipeWrite(identity)) => Some(*identity),
                Some(UserDescriptor::PipeRead(_)) => {
                    return Err(SchedulerError::PipeDirectionMismatch);
                }
                _ => return Err(SchedulerError::InvalidPipeDescriptor),
            }
        };
        Ok(StdioBindings {
            stdin,
            stdout,
            stderr: None,
            stdin_at_eof,
        })
    })();
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    let bindings = bindings_result?;
    spawn_elf_with_parent(bytes, argv, Some(parent), bindings, false)
        .and_then(|(_, process_id)| process_id.ok_or(SchedulerError::NotUserTask))
}

fn resolve_stdio_pipe(
    task: &Task,
    descriptor: u64,
    direction: crate::pipe_abi::EndpointDirection,
) -> Result<Option<crate::pipe_abi::PipeIdentity>, SchedulerError> {
    if descriptor == crate::pipe_abi::NO_PIPE_DESCRIPTOR {
        return Ok(None);
    }
    let slot = usize::try_from(descriptor)
        .ok()
        .and_then(|fd| fd.checked_sub(USER_FILE_DESCRIPTOR_BASE))
        .filter(|&slot| slot < MAX_USER_FILES)
        .ok_or(SchedulerError::InvalidPipeDescriptor)?;
    match (task.user_files[slot].as_ref(), direction) {
        (Some(UserDescriptor::PipeRead(identity)), crate::pipe_abi::EndpointDirection::Read) => {
            Ok(Some(*identity))
        }
        (Some(UserDescriptor::PipeWrite(identity)), crate::pipe_abi::EndpointDirection::Write) => {
            Ok(Some(*identity))
        }
        (Some(UserDescriptor::PipeRead(_)), crate::pipe_abi::EndpointDirection::Write)
        | (Some(UserDescriptor::PipeWrite(_)), crate::pipe_abi::EndpointDirection::Read) => {
            Err(SchedulerError::PipeDirectionMismatch)
        }
        _ => Err(SchedulerError::InvalidPipeDescriptor),
    }
}

/// Version-2 stdio launch. Explicit descriptors override inherited streams;
/// absent descriptors inherit only when the caller opted in.
pub fn spawn_child_elf_with_options_v2(
    bytes: &[u8],
    argv: &[&[u8]],
    stdin_read_fd: u64,
    stdout_write_fd: u64,
    stderr_write_fd: u64,
    stdin_at_eof: bool,
    inherit_stdio: bool,
    take_input_focus: bool,
) -> Result<ProcessId, SchedulerError> {
    let _kernel_lock = if take_input_focus {
        crate::kernel_lock::acquire_if_needed().unwrap_or_else(|_| crate::halt())
    } else {
        None
    };
    let parent = current_user_task_id().ok_or(SchedulerError::NotUserTask)?;
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    let bindings_result = (|| {
        let state = unsafe { &*SCHEDULER.0.get() };
        if parent.slot >= state.task_count
            || state.tasks[parent.slot].generation != parent.generation
            || state.current_tasks[current_cpu_index()] != parent.slot
            || state.tasks[parent.slot].state != TaskState::Running
        {
            return Err(SchedulerError::NotUserTask);
        }
        let task = &state.tasks[parent.slot];
        if task.session_closed {
            return Err(SchedulerError::SessionClosed);
        }
        let inherited_stdin = if inherit_stdio { task.stdin_pipe } else { None };
        let inherited_stdout = if inherit_stdio {
            task.stdout_pipe
        } else {
            None
        };
        let inherited_stderr = if inherit_stdio {
            task.stderr_pipe
        } else {
            None
        };
        let stdin = if stdin_at_eof {
            None
        } else if stdin_read_fd == crate::pipe_abi::NO_PIPE_DESCRIPTOR {
            inherited_stdin
        } else {
            resolve_stdio_pipe(
                task,
                stdin_read_fd,
                crate::pipe_abi::EndpointDirection::Read,
            )?
        };
        let stdout = if stdout_write_fd == crate::pipe_abi::NO_PIPE_DESCRIPTOR {
            inherited_stdout
        } else {
            resolve_stdio_pipe(
                task,
                stdout_write_fd,
                crate::pipe_abi::EndpointDirection::Write,
            )?
        };
        let stderr = if stderr_write_fd == crate::pipe_abi::NO_PIPE_DESCRIPTOR {
            inherited_stderr
        } else {
            resolve_stdio_pipe(
                task,
                stderr_write_fd,
                crate::pipe_abi::EndpointDirection::Write,
            )?
        };
        let effective_stdin_at_eof = stdin_at_eof
            || (stdin_read_fd == crate::pipe_abi::NO_PIPE_DESCRIPTOR
                && inherit_stdio
                && task.stdin_at_eof);
        Ok(StdioBindings {
            stdin,
            stdout,
            stderr,
            stdin_at_eof: effective_stdin_at_eof,
        })
    })();
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    let bindings = bindings_result?;
    let (_, process_id) = spawn_elf_with_parent(bytes, argv, Some(parent), bindings, false)?;
    let process_id = process_id.ok_or(SchedulerError::NotUserTask)?;
    if take_input_focus {
        let current_owner = crate::input::focus_snapshot().0;
        if authorize_input_focus(process_id.as_raw(), current_owner).is_err() {
            let _ = request_child_termination(process_id);
            return Err(SchedulerError::NotUserTask);
        }
        crate::input::set_focus(process_id.as_raw());
    }
    Ok(process_id)
}

/// Starts one designated direct child as the exclusive graphical display service.
///
/// Only the original power-capable shell may delegate this capability. The
/// kernel lock remains held until the child task is marked, so it cannot run
/// with an incomplete capability state.
pub fn spawn_child_elf_as_display_service(
    bytes: &[u8],
    argv: &[&[u8]],
    stdin_read_fd: u64,
    stdout_write_fd: u64,
    stdin_at_eof: bool,
) -> Result<ProcessId, SchedulerError> {
    let _kernel_lock = crate::kernel_lock::acquire_if_needed().unwrap_or_else(|_| crate::halt());
    if !current_user_has_power_capability() {
        return Err(SchedulerError::NotUserTask);
    }
    {
        let _preemption = PreemptionGuard::new();
        let state = unsafe { &*SCHEDULER.0.get() };
        if state.display_service_owner != 0 {
            return Err(SchedulerError::DisplayServiceBusy);
        }
    }

    let process_id =
        spawn_child_elf_with_options(bytes, argv, stdin_read_fd, stdout_write_fd, stdin_at_eof)?;
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    let state = unsafe { &mut *SCHEDULER.0.get() };
    let slot = state.tasks.iter().take(state.task_count).position(|task| {
        task.user_mode && task.process_id == process_id.as_raw() && task.state != TaskState::Empty
    });
    let result = if let Some(slot) = slot {
        if state.display_service_owner != 0 {
            Err(SchedulerError::DisplayServiceBusy)
        } else {
            state.tasks[slot].display_capability = true;
            state.tasks[slot].session_id = process_id.as_raw();
            state.tasks[slot].session_leader = true;
            state.tasks[slot].session_closed = false;
            state.display_service_owner = process_id.as_raw();
            Ok(process_id)
        }
    } else {
        Err(SchedulerError::NotUserTask)
    };
    // A display-service launch is also the session's input handoff. The
    // parent is authorized to focus its direct child, and doing this before
    // the child is scheduled lets the server's first input_info() succeed.
    if result.is_ok() {
        crate::input::set_focus(process_id.as_raw());
    }
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    result
}

fn spawn_elf_with_parent(
    bytes: &[u8],
    argv: &[&[u8]],
    parent: Option<TaskId>,
    stdio: StdioBindings,
    power_capability: bool,
) -> Result<(TaskId, Option<ProcessId>), SchedulerError> {
    let image = elf::parse(bytes).map_err(SchedulerError::Elf)?;
    let mut address_space = paging::AddressSpace::new().map_err(SchedulerError::Paging)?;
    let mut user_pages = core::array::from_fn(|_| None);
    let mut page_index = 0usize;

    for segment in &image.segments {
        let file_virtual_end = segment
            .virtual_address
            .checked_add(segment.file_size as u64)
            .ok_or(SchedulerError::InvalidUserProgram)?;

        for virtual_page in
            (segment.page_start..segment.page_end).step_by(memory::PAGE_SIZE as usize)
        {
            if page_index >= elf::MAX_LOAD_PAGES {
                return Err(SchedulerError::InvalidUserProgram);
            }

            let page = UserPage::allocate().ok_or(SchedulerError::OutOfMemory)?;
            let page_virtual_end = virtual_page + memory::PAGE_SIZE;
            let copy_start = segment.virtual_address.max(virtual_page);
            let copy_end = file_virtual_end.min(page_virtual_end);

            if copy_start < copy_end {
                let source_offset = segment
                    .file_offset
                    .checked_add((copy_start - segment.virtual_address) as usize)
                    .ok_or(SchedulerError::InvalidUserProgram)?;
                let destination_offset = (copy_start - virtual_page) as usize;
                let copy_length = (copy_end - copy_start) as usize;

                // The ELF parser validated the complete file range and the
                // segment/page intersection before any memory is accessed.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        bytes.as_ptr().add(source_offset),
                        page.0.as_ptr().add(destination_offset),
                        copy_length,
                    );
                }
            }

            let physical = page
                .physical_address()
                .ok_or(SchedulerError::AddressSpaceCreationFailed)?;
            address_space
                .map_user_page_with_permissions(
                    virtual_page,
                    physical,
                    segment.writable,
                    segment.executable,
                )
                .map_err(SchedulerError::Paging)?;

            user_pages[page_index] = Some(page);
            page_index += 1;
        }
    }

    if page_index != image.page_count {
        return Err(SchedulerError::InvalidUserProgram);
    }

    if page_index
        .checked_add(USER_STACK_PAGES)
        .is_none_or(|end| end > MAX_USER_PAGES)
    {
        return Err(SchedulerError::InvalidUserProgram);
    }
    // Reserve the complete private stack range. All stack pages share one
    // page-table path, independent of the maximum ELF load-segment footprint.
    for stack_index in 0..USER_STACK_PAGES {
        let stack_page = UserPage::allocate().ok_or(SchedulerError::OutOfMemory)?;
        let stack_virtual = USER_STACK_BASE + (stack_index as u64) * memory::PAGE_SIZE as u64;
        let stack_physical = stack_page
            .physical_address()
            .ok_or(SchedulerError::AddressSpaceCreationFailed)?;
        address_space
            .map_user_page(stack_virtual, stack_physical)
            .map_err(SchedulerError::Paging)?;
        user_pages[page_index + stack_index] = Some(stack_page);
    }
    let top_stack_page = user_pages[page_index + USER_STACK_PAGES - 1]
        .as_ref()
        .ok_or(SchedulerError::AddressSpaceCreationFailed)?;
    let user_stack_pointer = build_initial_user_stack(top_stack_page, argv, image.entry_point)?;

    enqueue_user_task(
        address_space,
        user_pages,
        image.entry_point,
        user_stack_pointer,
        parent,
        true,
        power_capability,
        stdio,
    )
}

/// Errors returned by process working-directory operations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CwdError {
    NotUserTask,
    InvalidPath,
    NameTooLong,
    NotDirectory,
    Vfs(vfs::VfsError),
    BufferTooSmall,
}

/// Resolves a user path against the currently running process's CWD.
pub fn resolve_current_path(
    input: &[u8],
    output: &mut [u8; MAX_CWD_LENGTH + 1],
) -> Result<usize, CwdError> {
    let _preemption = PreemptionGuard::new();
    let state = unsafe { &*SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count || !state.tasks[current].user_mode {
        return Err(CwdError::NotUserTask);
    }
    let task = &state.tasks[current];
    path::normalize(&task.cwd[..task.cwd_length], input, output).map_err(|error| match error {
        path::PathError::NameTooLong => CwdError::NameTooLong,
        path::PathError::InvalidPath | path::PathError::InvalidBase => CwdError::InvalidPath,
    })
}

/// Changes the current process CWD only after the target is confirmed to be a directory.
pub fn change_directory(input: &[u8]) -> Result<(), CwdError> {
    let _preemption = PreemptionGuard::new();
    let state = unsafe { &mut *SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count || !state.tasks[current].user_mode {
        return Err(CwdError::NotUserTask);
    }

    let mut resolved = [0u8; MAX_CWD_LENGTH + 1];
    let length = path::normalize(
        &state.tasks[current].cwd[..state.tasks[current].cwd_length],
        input,
        &mut resolved,
    )
    .map_err(|error| match error {
        path::PathError::NameTooLong => CwdError::NameTooLong,
        path::PathError::InvalidPath | path::PathError::InvalidBase => CwdError::InvalidPath,
    })?;

    let owner_pid = state.tasks[current].process_id;
    let directory = vfs::open_directory_for_process(
        &resolved[..length],
        owner_pid,
        open_handle_abi::ACCESS_READ,
    )
    .map_err(|error| match error {
        vfs::VfsError::Fat32(crate::fat32::Fat32Error::NotDirectory)
        | vfs::VfsError::Fat32(crate::fat32::Fat32Error::IsDirectory)
        | vfs::VfsError::Jfs(crate::jfs::Error::NotDirectory) => CwdError::NotDirectory,
        other => CwdError::Vfs(other),
    })?;
    drop(directory);

    state.tasks[current].cwd[..length].copy_from_slice(&resolved[..length]);
    state.tasks[current].cwd[length] = 0;
    state.tasks[current].cwd_length = length;
    Ok(())
}

/// Copies the current absolute CWD and a trailing NUL into a caller-owned buffer.
pub fn copy_current_working_directory(output: &mut [u8]) -> Result<usize, CwdError> {
    let _preemption = PreemptionGuard::new();
    let state = unsafe { &*SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count || !state.tasks[current].user_mode {
        return Err(CwdError::NotUserTask);
    }
    let task = &state.tasks[current];
    let required = task
        .cwd_length
        .checked_add(1)
        .ok_or(CwdError::BufferTooSmall)?;
    if output.len() < required {
        return Err(CwdError::BufferTooSmall);
    }
    output[..task.cwd_length].copy_from_slice(&task.cwd[..task.cwd_length]);
    output[task.cwd_length] = 0;
    Ok(task.cwd_length)
}

fn normalize_task_path(
    state: &SchedulerState,
    current: usize,
    input: &[u8],
    output: &mut [u8; MAX_CWD_LENGTH + 1],
) -> Result<usize, UserFileError> {
    path::normalize(
        &state.tasks[current].cwd[..state.tasks[current].cwd_length],
        input,
        output,
    )
    .map_err(|error| match error {
        path::PathError::NameTooLong => UserFileError::NameTooLong,
        path::PathError::InvalidPath | path::PathError::InvalidBase => UserFileError::InvalidPath,
    })
}

fn is_live_user_process(task: &Task) -> bool {
    task.user_mode
        && task.process_id != 0
        && !matches!(task.state, TaskState::Empty | TaskState::Terminated)
}

/// Creates exactly one directory relative to the caller's CWD.
pub fn mkdir_user_path(input: &[u8]) -> Result<(), UserFileError> {
    let _preemption = PreemptionGuard::new();
    let state = unsafe { &*SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count || !state.tasks[current].user_mode {
        return Err(UserFileError::NotUserTask);
    }
    let mut resolved = [0u8; MAX_CWD_LENGTH + 1];
    let length = normalize_task_path(state, current, input, &mut resolved)?;
    vfs::create_directory(&resolved[..length]).map_err(UserFileError::Vfs)
}

/// Removes one regular file. Directories are rejected by VFS.
pub fn unlink_user_path(input: &[u8]) -> Result<(), UserFileError> {
    let _preemption = PreemptionGuard::new();
    let state = unsafe { &*SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count || !state.tasks[current].user_mode {
        return Err(UserFileError::NotUserTask);
    }
    let mut resolved = [0u8; MAX_CWD_LENGTH + 1];
    let length = normalize_task_path(state, current, input, &mut resolved)?;
    vfs::remove_file(&resolved[..length]).map_err(UserFileError::Vfs)
}

/// Removes one empty directory unless it is a live process's exact CWD.
pub fn rmdir_user_path(input: &[u8]) -> Result<(), UserFileError> {
    let _preemption = PreemptionGuard::new();
    let state = unsafe { &*SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count || !state.tasks[current].user_mode {
        return Err(UserFileError::NotUserTask);
    }
    let mut resolved = [0u8; MAX_CWD_LENGTH + 1];
    let length = normalize_task_path(state, current, input, &mut resolved)?;
    let target = &resolved[..length];
    if target == b"/" {
        return Err(UserFileError::InvalidPath);
    }
    for task in state.tasks.iter().take(state.task_count) {
        if is_live_user_process(task)
            && vfs::directory_is_ancestor_or_equal(target, &task.cwd[..task.cwd_length])
                .map_err(UserFileError::Vfs)?
        {
            return Err(UserFileError::Vfs(vfs::VfsError::Busy));
        }
    }
    vfs::remove_directory(target).map_err(UserFileError::Vfs)
}

/// Renames or moves a file/directory. Both operands use the same CWD snapshot.
pub fn rename_user_path(source: &[u8], destination: &[u8]) -> Result<(), UserFileError> {
    let _preemption = PreemptionGuard::new();
    let state = unsafe { &*SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count || !state.tasks[current].user_mode {
        return Err(UserFileError::NotUserTask);
    }
    let cwd = &state.tasks[current].cwd[..state.tasks[current].cwd_length];
    let mut resolved_source = [0u8; MAX_CWD_LENGTH + 1];
    let mut resolved_destination = [0u8; MAX_CWD_LENGTH + 1];
    let source_length =
        path::normalize(cwd, source, &mut resolved_source).map_err(|error| match error {
            path::PathError::NameTooLong => UserFileError::NameTooLong,
            path::PathError::InvalidPath | path::PathError::InvalidBase => {
                UserFileError::InvalidPath
            }
        })?;
    let destination_length = path::normalize(cwd, destination, &mut resolved_destination).map_err(
        |error| match error {
            path::PathError::NameTooLong => UserFileError::NameTooLong,
            path::PathError::InvalidPath | path::PathError::InvalidBase => {
                UserFileError::InvalidPath
            }
        },
    )?;
    let from = &resolved_source[..source_length];
    let to = &resolved_destination[..destination_length];
    if from == b"/" {
        return Err(UserFileError::InvalidPath);
    }

    let is_directory = match vfs::directory_identity(from) {
        Ok(_) => true,
        Err(vfs::VfsError::Fat32(crate::fat32::Fat32Error::NotDirectory))
        | Err(vfs::VfsError::Jfs(crate::jfs::Error::NotDirectory)) => false,
        Err(error) => return Err(UserFileError::Vfs(error)),
    };
    if is_directory {
        for task in state.tasks.iter().take(state.task_count) {
            if is_live_user_process(task)
                && vfs::directory_is_ancestor_or_equal(from, &task.cwd[..task.cwd_length])
                    .map_err(UserFileError::Vfs)?
            {
                return Err(UserFileError::Vfs(vfs::VfsError::Busy));
            }
        }
    }
    vfs::rename(from, to).map_err(UserFileError::Vfs)
}

/// Copies a regular file through the VFS bounded-buffer implementation.
pub fn copy_user_path(source: &[u8], destination: &[u8]) -> Result<u64, UserFileError> {
    let _preemption = PreemptionGuard::new();
    let state = unsafe { &*SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count || !state.tasks[current].user_mode {
        return Err(UserFileError::NotUserTask);
    }
    let cwd = &state.tasks[current].cwd[..state.tasks[current].cwd_length];
    let mut resolved_source = [0u8; MAX_CWD_LENGTH + 1];
    let mut resolved_destination = [0u8; MAX_CWD_LENGTH + 1];
    let source_length =
        path::normalize(cwd, source, &mut resolved_source).map_err(|error| match error {
            path::PathError::NameTooLong => UserFileError::NameTooLong,
            path::PathError::InvalidPath | path::PathError::InvalidBase => {
                UserFileError::InvalidPath
            }
        })?;
    let destination_length = path::normalize(cwd, destination, &mut resolved_destination).map_err(
        |error| match error {
            path::PathError::NameTooLong => UserFileError::NameTooLong,
            path::PathError::InvalidPath | path::PathError::InvalidBase => {
                UserFileError::InvalidPath
            }
        },
    )?;
    vfs::copy(
        &resolved_source[..source_length],
        &resolved_destination[..destination_length],
    )
    .map_err(UserFileError::Vfs)
}

/// Changes the length of a process-owned writable regular-file descriptor.
pub fn truncate_user_file(descriptor: u64, new_length: u64) -> Result<(), UserFileError> {
    let slot = usize::try_from(descriptor)
        .ok()
        .and_then(|value| value.checked_sub(USER_FILE_DESCRIPTOR_BASE))
        .filter(|&slot| slot < MAX_USER_FILES)
        .ok_or(UserFileError::InvalidDescriptor)?;
    let _preemption = PreemptionGuard::new();
    let state = unsafe { &mut *SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count || !state.tasks[current].user_mode {
        return Err(UserFileError::NotUserTask);
    }
    let descriptor = state.tasks[current].user_files[slot]
        .as_mut()
        .ok_or(UserFileError::InvalidDescriptor)?;
    let UserDescriptor::File(file) = descriptor else {
        return Err(UserFileError::IsDirectory);
    };
    if !file.writable {
        return Err(UserFileError::PermissionDenied);
    }
    file.file.set_len(new_length).map_err(UserFileError::Vfs)
}

/// Produces a bounded exact-object handle snapshot plus separate live-CWD users.
/// The first eight output slots are reserved for the maximum number of tasks so
/// a large direct-handle set cannot hide every CWD blocker.
pub fn list_user_open_handles(
    input: &[u8],
    output: &mut OpenHandleList,
) -> Result<(), UserFileError> {
    *output = OpenHandleList::empty();
    let _preemption = PreemptionGuard::new();
    let state = unsafe { &*SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count || !state.tasks[current].user_mode {
        return Err(UserFileError::NotUserTask);
    }
    let mut resolved = [0u8; MAX_CWD_LENGTH + 1];
    let length = normalize_task_path(state, current, input, &mut resolved)?;
    let target = &resolved[..length];
    let direct_limit = open_handle_abi::MAX_DIRECT_RECORDS;
    let (direct_required, is_directory) =
        vfs::list_open_handles(target, &mut output.records[..direct_limit])
            .map_err(UserFileError::Vfs)?;
    let mut written = direct_required.min(direct_limit);
    let mut required = direct_required;

    if is_directory {
        for task in state.tasks.iter().take(state.task_count) {
            if is_live_user_process(task)
                && vfs::directory_is_ancestor_or_equal(target, &task.cwd[..task.cwd_length])
                    .map_err(UserFileError::Vfs)?
            {
                if written < open_handle_abi::MAX_RECORDS {
                    output.records[written] = OpenHandleRecord {
                        process_id: task.process_id,
                        kind: open_handle_abi::KIND_CWD,
                        access: 0,
                        reserved: [0; 6],
                    };
                    written += 1;
                }
                required += 1;
            }
        }
    }

    output.written = written as u32;
    output.required = required as u32;
    output.truncated =
        u32::from(direct_required > direct_limit || required > open_handle_abi::MAX_RECORDS);
    Ok(())
}

fn map_pipe_spawn_error(error: crate::pipes::PipeIoError) -> SchedulerError {
    match error {
        crate::pipes::PipeIoError::InvalidDescriptor => SchedulerError::InvalidPipeDescriptor,
        crate::pipes::PipeIoError::DirectionMismatch => SchedulerError::PipeDirectionMismatch,
        crate::pipes::PipeIoError::Interrupted
        | crate::pipes::PipeIoError::Invariant
        | crate::pipes::PipeIoError::SchedulerUnavailable
        | crate::pipes::PipeIoError::NoCapacity
        | crate::pipes::PipeIoError::GenerationExhausted
        | crate::pipes::PipeIoError::InvalidWriteSize
        | crate::pipes::PipeIoError::BrokenPipe => SchedulerError::PipeInvariant,
    }
}

fn map_pipe_io_error(error: crate::pipes::PipeIoError) -> UserFileError {
    match error {
        crate::pipes::PipeIoError::InvalidDescriptor => UserFileError::InvalidDescriptor,
        crate::pipes::PipeIoError::DirectionMismatch => UserFileError::PipeDirectionMismatch,
        crate::pipes::PipeIoError::InvalidWriteSize => UserFileError::InvalidFlags,
        crate::pipes::PipeIoError::BrokenPipe => UserFileError::BrokenPipe,
        crate::pipes::PipeIoError::Interrupted => UserFileError::Interrupted,
        crate::pipes::PipeIoError::Invariant | crate::pipes::PipeIoError::SchedulerUnavailable => {
            UserFileError::PipeInvariant
        }
        crate::pipes::PipeIoError::NoCapacity => UserFileError::PipeTableFull,
        crate::pipes::PipeIoError::GenerationExhausted => UserFileError::PipeGenerationExhausted,
    }
}

/// Creates one anonymous pipe and installs its read and write endpoints in two
/// free process-local descriptor slots.
pub fn create_user_pipe() -> Result<(u64, u64), UserFileError> {
    let _preemption = PreemptionGuard::new();
    let state = unsafe { &mut *SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count || !state.tasks[current].user_mode {
        return Err(UserFileError::NotUserTask);
    }
    let mut free = state.tasks[current]
        .user_files
        .iter()
        .enumerate()
        .filter_map(|(index, descriptor)| descriptor.is_none().then_some(index));
    let read_slot = free.next().ok_or(UserFileError::PipeTableFull)?;
    let write_slot = free.next().ok_or(UserFileError::PipeTableFull)?;
    let identity = crate::pipes::create().map_err(map_pipe_io_error)?;
    state.tasks[current].user_files[read_slot] = Some(UserDescriptor::PipeRead(identity));
    state.tasks[current].user_files[write_slot] = Some(UserDescriptor::PipeWrite(identity));
    Ok((
        (read_slot + USER_FILE_DESCRIPTOR_BASE) as u64,
        (write_slot + USER_FILE_DESCRIPTOR_BASE) as u64,
    ))
}

/// Creates a process-owned temporary file and reserves its descriptor before
/// the VFS performs the exclusive create-and-register operation.
pub fn create_user_temporary_file(input: &[u8]) -> Result<u64, UserFileError> {
    let _preemption = PreemptionGuard::new();
    let state = unsafe { &mut *SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count || !state.tasks[current].user_mode {
        return Err(UserFileError::NotUserTask);
    }
    let descriptor = state.tasks[current]
        .user_files
        .iter()
        .position(Option::is_none)
        .ok_or(UserFileError::DescriptorTableFull)?;
    let mut resolved = [0u8; MAX_CWD_LENGTH + 1];
    let length = normalize_task_path(state, current, input, &mut resolved)?;
    let owner_pid = state.tasks[current].process_id;
    let file = vfs::create_temporary_for_process(
        &resolved[..length],
        owner_pid,
        open_handle_abi::ACCESS_WRITE,
    )
    .map_err(UserFileError::Vfs)?;
    state.tasks[current].user_files[descriptor] = Some(UserDescriptor::File(UserFile {
        file,
        readable: false,
        writable: true,
        append: false,
    }));
    Ok((descriptor + USER_FILE_DESCRIPTOR_BASE) as u64)
}

/// Publishes a caller-owned temporary file to a target in the same parent directory.
pub fn publish_user_temporary_file(
    temporary_input: &[u8],
    target_input: &[u8],
    output: &mut crate::temporary_file_abi::TemporaryPublicationResult,
) -> Result<(), UserFileError> {
    let _preemption = PreemptionGuard::new();
    let state = unsafe { &*SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count || !state.tasks[current].user_mode {
        return Err(UserFileError::NotUserTask);
    }
    let cwd = &state.tasks[current].cwd[..state.tasks[current].cwd_length];
    let mut temporary_path = [0u8; MAX_CWD_LENGTH + 1];
    let mut target_path = [0u8; MAX_CWD_LENGTH + 1];
    let temporary_length = path::normalize(cwd, temporary_input, &mut temporary_path).map_err(
        |error| match error {
            path::PathError::NameTooLong => UserFileError::NameTooLong,
            path::PathError::InvalidPath | path::PathError::InvalidBase => {
                UserFileError::InvalidPath
            }
        },
    )?;
    let target_length =
        path::normalize(cwd, target_input, &mut target_path).map_err(|error| match error {
            path::PathError::NameTooLong => UserFileError::NameTooLong,
            path::PathError::InvalidPath | path::PathError::InvalidBase => {
                UserFileError::InvalidPath
            }
        })?;
    vfs::publish_temporary_file_for_process(
        state.tasks[current].process_id,
        &temporary_path[..temporary_length],
        &target_path[..target_length],
        output,
    )
    .map_err(UserFileError::Vfs)
}

/// Explicitly discards a temporary file owned by the current process.
pub fn discard_user_temporary_file(input: &[u8]) -> Result<(), UserFileError> {
    let _preemption = PreemptionGuard::new();
    let state = unsafe { &*SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count || !state.tasks[current].user_mode {
        return Err(UserFileError::NotUserTask);
    }
    let mut resolved = [0u8; MAX_CWD_LENGTH + 1];
    let length = normalize_task_path(state, current, input, &mut resolved)?;
    vfs::discard_temporary_file_for_process(state.tasks[current].process_id, &resolved[..length])
        .map_err(UserFileError::Vfs)
}

/// Opens a file or directory in the current user process and returns a
/// process-local descriptor. File, directory, and pipe handles share the bounded slots.
pub fn open_user_file(path: &[u8], flags: u64) -> Result<u64, UserFileError> {
    let directory = flags & USER_FILE_OPEN_DIRECTORY != 0;
    if directory {
        if flags != (USER_FILE_READ | USER_FILE_OPEN_DIRECTORY) {
            return Err(UserFileError::InvalidFlags);
        }
    } else if flags & !USER_FILE_OPEN_FLAGS != 0
        || flags & (USER_FILE_READ | USER_FILE_WRITE) == 0
        || (flags & USER_FILE_CREATE != 0 && flags & USER_FILE_WRITE == 0)
        || (flags & USER_FILE_APPEND != 0 && flags & USER_FILE_WRITE == 0)
    {
        return Err(UserFileError::InvalidFlags);
    }

    let _preemption = PreemptionGuard::new();
    let state = unsafe { &mut *SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count || !state.tasks[current].user_mode {
        return Err(UserFileError::NotUserTask);
    }

    let mut resolved = [0u8; MAX_CWD_LENGTH + 1];
    let resolved_length = path::normalize(
        &state.tasks[current].cwd[..state.tasks[current].cwd_length],
        path,
        &mut resolved,
    )
    .map_err(|error| match error {
        path::PathError::NameTooLong => UserFileError::NameTooLong,
        path::PathError::InvalidPath | path::PathError::InvalidBase => UserFileError::InvalidPath,
    })?;
    let resolved_path = &resolved[..resolved_length];

    let owner_pid = state.tasks[current].process_id;
    let access = (if flags & USER_FILE_READ != 0 {
        open_handle_abi::ACCESS_READ
    } else {
        0
    }) | (if flags & USER_FILE_WRITE != 0 {
        open_handle_abi::ACCESS_WRITE
    } else {
        0
    }) | (if flags & USER_FILE_APPEND != 0 {
        open_handle_abi::ACCESS_APPEND
    } else {
        0
    });
    let opened = if directory {
        UserDescriptor::Directory(
            vfs::open_directory_for_process(resolved_path, owner_pid, open_handle_abi::ACCESS_READ)
                .map_err(UserFileError::Vfs)?,
        )
    } else {
        let file = if flags & USER_FILE_CREATE != 0 {
            vfs::create_for_process(resolved_path, owner_pid, access)
        } else {
            vfs::open_for_process(resolved_path, owner_pid, access)
        }
        .map_err(UserFileError::Vfs)?;
        UserDescriptor::File(UserFile {
            file,
            readable: flags & USER_FILE_READ != 0,
            writable: flags & USER_FILE_WRITE != 0,
            append: flags & USER_FILE_APPEND != 0,
        })
    };
    let Some(descriptor) = state.tasks[current]
        .user_files
        .iter()
        .position(Option::is_none)
    else {
        return Err(UserFileError::DescriptorTableFull);
    };
    state.tasks[current].user_files[descriptor] = Some(opened);
    Ok((descriptor + USER_FILE_DESCRIPTOR_BASE) as u64)
}

/// Reads from a readable file or pipe descriptor owned by the current process.
pub fn read_user_file(descriptor: u64, output: &mut [u8]) -> Result<usize, UserFileError> {
    let descriptor = usize::try_from(descriptor)
        .ok()
        .and_then(|value| value.checked_sub(USER_FILE_DESCRIPTOR_BASE))
        .filter(|&slot| slot < MAX_USER_FILES)
        .ok_or(UserFileError::InvalidDescriptor)?;

    let pipe_identity = {
        let _preemption = PreemptionGuard::new();
        let state = unsafe { &mut *SCHEDULER.0.get() };
        let current = state.current_tasks[current_cpu_index()];
        if current >= state.task_count || !state.tasks[current].user_mode {
            return Err(UserFileError::NotUserTask);
        }
        match state.tasks[current].user_files[descriptor]
            .as_ref()
            .ok_or(UserFileError::InvalidDescriptor)?
        {
            UserDescriptor::PipeRead(identity) => Some(*identity),
            UserDescriptor::PipeWrite(_) => return Err(UserFileError::PipeDirectionMismatch),
            _ => None,
        }
    };
    if let Some(identity) = pipe_identity {
        return crate::pipes::read(identity, output).map_err(map_pipe_io_error);
    }

    let _preemption = PreemptionGuard::new();
    let state = unsafe { &mut *SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count || !state.tasks[current].user_mode {
        return Err(UserFileError::NotUserTask);
    }
    let descriptor = state.tasks[current].user_files[descriptor]
        .as_mut()
        .ok_or(UserFileError::InvalidDescriptor)?;
    let UserDescriptor::File(file) = descriptor else {
        return Err(UserFileError::IsDirectory);
    };
    if output.is_empty() {
        return Ok(0);
    }
    if !file.readable {
        return Err(UserFileError::PermissionDenied);
    }
    vfs::read(&mut file.file, output).map_err(UserFileError::Vfs)
}

/// Reads one chunk without parking. Pipe descriptors return `Ok(None)`
/// while empty and still connected; regular files complete immediately.
pub fn read_user_file_nonblocking(
    descriptor: u64,
    output: &mut [u8],
) -> Result<Option<usize>, UserFileError> {
    let descriptor = usize::try_from(descriptor)
        .ok()
        .and_then(|value| value.checked_sub(USER_FILE_DESCRIPTOR_BASE))
        .filter(|&slot| slot < MAX_USER_FILES)
        .ok_or(UserFileError::InvalidDescriptor)?;

    let _preemption = PreemptionGuard::new();
    let state = unsafe { &mut *SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count || !state.tasks[current].user_mode {
        return Err(UserFileError::NotUserTask);
    }
    let entry = state.tasks[current].user_files[descriptor]
        .as_mut()
        .ok_or(UserFileError::InvalidDescriptor)?;
    match entry {
        UserDescriptor::PipeRead(identity) => {
            crate::pipes::try_read(*identity, output).map_err(map_pipe_io_error)
        }
        UserDescriptor::PipeWrite(_) => Err(UserFileError::PipeDirectionMismatch),
        UserDescriptor::File(file) => {
            if !file.readable {
                return Err(UserFileError::PermissionDenied);
            }
            if output.is_empty() {
                return Ok(Some(0));
            }
            vfs::read(&mut file.file, output)
                .map(Some)
                .map_err(UserFileError::Vfs)
        }
        UserDescriptor::Directory(_) => Err(UserFileError::IsDirectory),
    }
}

/// Writes to a writable file or pipe descriptor owned by the current process.
pub fn write_user_file(descriptor: u64, input: &[u8]) -> Result<usize, UserFileError> {
    let descriptor = usize::try_from(descriptor)
        .ok()
        .and_then(|value| value.checked_sub(USER_FILE_DESCRIPTOR_BASE))
        .filter(|&slot| slot < MAX_USER_FILES)
        .ok_or(UserFileError::InvalidDescriptor)?;

    let pipe_identity = {
        let _preemption = PreemptionGuard::new();
        let state = unsafe { &mut *SCHEDULER.0.get() };
        let current = state.current_tasks[current_cpu_index()];
        if current >= state.task_count || !state.tasks[current].user_mode {
            return Err(UserFileError::NotUserTask);
        }
        match state.tasks[current].user_files[descriptor]
            .as_ref()
            .ok_or(UserFileError::InvalidDescriptor)?
        {
            UserDescriptor::PipeWrite(identity) => Some(*identity),
            UserDescriptor::PipeRead(_) => return Err(UserFileError::PipeDirectionMismatch),
            _ => None,
        }
    };
    if let Some(identity) = pipe_identity {
        return crate::pipes::write(identity, input).map_err(map_pipe_io_error);
    }

    let _preemption = PreemptionGuard::new();
    let state = unsafe { &mut *SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count || !state.tasks[current].user_mode {
        return Err(UserFileError::NotUserTask);
    }
    let descriptor = state.tasks[current].user_files[descriptor]
        .as_mut()
        .ok_or(UserFileError::InvalidDescriptor)?;
    let UserDescriptor::File(file) = descriptor else {
        return Err(UserFileError::IsDirectory);
    };
    if input.is_empty() {
        return Ok(0);
    }
    if !file.writable {
        return Err(UserFileError::PermissionDenied);
    }
    if file.append {
        vfs::append(&mut file.file, input).map_err(UserFileError::Vfs)
    } else {
        vfs::write(&mut file.file, input).map_err(UserFileError::Vfs)
    }
}

/// Reads a bounded batch of records from a process-owned directory descriptor.
pub fn getdents_user_directory(descriptor: u64, output: &mut [u8]) -> Result<usize, UserFileError> {
    let descriptor = usize::try_from(descriptor)
        .ok()
        .and_then(|value| value.checked_sub(USER_FILE_DESCRIPTOR_BASE))
        .filter(|&slot| slot < MAX_USER_FILES)
        .ok_or(UserFileError::InvalidDescriptor)?;

    let _preemption = PreemptionGuard::new();
    let state = unsafe { &mut *SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count || !state.tasks[current].user_mode {
        return Err(UserFileError::NotUserTask);
    }
    let descriptor = state.tasks[current].user_files[descriptor]
        .as_mut()
        .ok_or(UserFileError::InvalidDescriptor)?;
    let UserDescriptor::Directory(directory) = &mut *descriptor else {
        return Err(UserFileError::NotDirectory);
    };
    vfs::read_directory_batch(directory, output).map_err(|error| {
        if error == vfs::VfsError::DirectoryBufferTooSmall {
            UserFileError::DirectoryBufferTooSmall
        } else {
            UserFileError::Vfs(error)
        }
    })
}

/// Closes either kind of descriptor owned by the current user process.
pub fn close_user_file(descriptor: u64) -> Result<(), UserFileError> {
    let descriptor = usize::try_from(descriptor)
        .ok()
        .and_then(|value| value.checked_sub(USER_FILE_DESCRIPTOR_BASE))
        .filter(|&slot| slot < MAX_USER_FILES)
        .ok_or(UserFileError::InvalidDescriptor)?;

    let _preemption = PreemptionGuard::new();
    let state = unsafe { &mut *SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count || !state.tasks[current].user_mode {
        return Err(UserFileError::NotUserTask);
    }
    let descriptor_slot = descriptor;
    let descriptor = state.tasks[current].user_files[descriptor_slot]
        .take()
        .ok_or(UserFileError::InvalidDescriptor)?;
    let result = match descriptor {
        UserDescriptor::PipeRead(identity) => {
            let result = crate::pipes::close(identity, crate::pipe_abi::EndpointDirection::Read)
                .map_err(map_pipe_io_error);
            if result.is_err() {
                crate::pipes::quarantine(identity);
            }
            wake_pipe_waiters(state, identity);
            result
        }
        UserDescriptor::PipeWrite(identity) => {
            let result = crate::pipes::close(identity, crate::pipe_abi::EndpointDirection::Write)
                .map_err(map_pipe_io_error);
            if result.is_err() {
                crate::pipes::quarantine(identity);
            }
            wake_pipe_waiters(state, identity);
            result
        }
        other => {
            drop(other);
            Ok(())
        }
    };
    result
}

/// Returns the redirected stdin endpoint for the current process, if any.
pub fn current_stdin_at_eof() -> bool {
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    let state = unsafe { &*SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    let result = current < state.task_count
        && state.tasks[current].user_mode
        && state.tasks[current].stdin_at_eof
        && state.tasks[current].stdin_pipe.is_none();
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    result
}

pub fn current_stdin_pipe() -> Option<crate::pipe_abi::PipeIdentity> {
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    let state = unsafe { &*SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    let result = if current < state.task_count && state.tasks[current].user_mode {
        state.tasks[current].stdin_pipe
    } else {
        None
    };
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    result
}

/// Returns the redirected stdout endpoint for the current process, if any.
pub fn current_stdout_pipe() -> Option<crate::pipe_abi::PipeIdentity> {
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    let state = unsafe { &*SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    let result = if current < state.task_count && state.tasks[current].user_mode {
        state.tasks[current].stdout_pipe
    } else {
        None
    };
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    result
}

/// Returns the redirected stderr endpoint for the current process, if any.
pub fn current_stderr_pipe() -> Option<crate::pipe_abi::PipeIdentity> {
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    let state = unsafe { &*SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    let result = if current < state.task_count && state.tasks[current].user_mode {
        state.tasks[current].stderr_pipe
    } else {
        None
    };
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    result
}

/// Allows legacy non-desktop display use only while no graphical session owns scanout.
pub fn display_syscall_allowed() -> bool {
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    let state = unsafe { &*SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    let allowed = state.display_service_owner == 0
        || (current < state.task_count
            && state.tasks[current].user_mode
            && state.tasks[current].process_id != 0
            && state.tasks[current].state == TaskState::Running
            && state.tasks[current].display_capability
            && state.display_service_owner == state.tasks[current].process_id);
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    allowed
}

/// Returns true only for the exact live owner of the exclusive display service.
pub fn current_user_has_display_capability() -> bool {
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    let state = unsafe { &*SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    let allowed = current < state.task_count
        && state.tasks[current].user_mode
        && state.tasks[current].process_id != 0
        && state.tasks[current].state == TaskState::Running
        && state.tasks[current].display_capability
        && state.display_service_owner == state.tasks[current].process_id;
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    allowed
}

/// Returns the current user task's generation-safe internal identity.
/// Checks the non-inheritable capability on the exact currently running task.
pub fn current_user_has_power_capability() -> bool {
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    let state = unsafe { &*SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    let allowed = current < state.task_count
        && state.tasks[current].user_mode
        && state.tasks[current].process_id != 0
        && state.tasks[current].state == TaskState::Running
        && state.tasks[current].power_capability;
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    allowed
}

/// Counts live ring-3 processes except the exact requester task generation.
pub fn active_user_processes_except(except: Option<TaskId>) -> usize {
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    let state = unsafe { &*SCHEDULER.0.get() };
    let count = state
        .tasks
        .iter()
        .take(state.task_count)
        .enumerate()
        .filter(|(slot, task)| {
            // A terminated process whose cleanup is still pending retains its
            // PID and user-owned resources; it must not be ignored by the
            // storage-durability gate.
            task.user_mode
                && task.process_id != 0
                && !except.is_some_and(|id| id.slot == *slot && id.generation == task.generation)
        })
        .count();
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    count
}

pub fn preemption_disabled_current() -> bool {
    PREEMPTION_DISABLE_DEPTH[current_cpu_index()].load(Ordering::Acquire) != 0
}

/// Bounded counterpart used by power-transition completion paths. A failed
/// lock acquisition leaves the waiter blocked; its finite wait deadline is the
/// fallback notification and prevents an unbounded wakeup spin.
pub fn wake_task_bounded(task_id: TaskId, timeout_ticks: u64) -> bool {
    let guard = if crate::kernel_lock::is_owned_by_current_cpu() {
        None
    } else {
        match crate::kernel_lock::acquire_bounded(timeout_ticks) {
            Ok(guard) => Some(guard),
            Err(_) => return false,
        }
    };
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    let mut target_cpu = None;
    let valid = {
        let state = unsafe { &mut *SCHEDULER.0.get() };
        if task_id.slot >= state.task_count
            || state.tasks[task_id.slot].generation != task_id.generation
            || matches!(
                state.tasks[task_id.slot].state,
                TaskState::Empty | TaskState::Terminated
            )
        {
            false
        } else {
            let task = &mut state.tasks[task_id.slot];
            if task.state != TaskState::Ready && task.state != TaskState::Running {
                task.state = TaskState::Ready;
                target_cpu = Some(task.owner_cpu);
            }
            true
        }
    };
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    drop(guard);
    if let Some(cpu) = target_cpu {
        if cpu != current_cpu_index() {
            let _ = crate::smp::send_reschedule_ipi(cpu);
        }
    }
    valid
}

/// Returns the generation-safe identity of the current running scheduler task,
/// including privileged kernel threads such as the recovery shell.
pub fn current_task_id() -> Option<TaskId> {
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    let state = unsafe { &*SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    let result = (current < state.task_count && state.tasks[current].state == TaskState::Running)
        .then_some(TaskId {
            slot: current,
            generation: state.tasks[current].generation,
        });
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    result
}

pub fn current_user_task_id() -> Option<TaskId> {
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }

    let state = unsafe { &*SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    let result = (current < state.task_count
        && state.tasks[current].user_mode
        && state.tasks[current].process_id != 0
        && state.tasks[current].state == TaskState::Running)
        .then_some(TaskId {
            slot: current,
            generation: state.tasks[current].generation,
        });

    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }

    result
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UserHeapError {
    NotUserTask,
    InvalidArgument,
    OutOfMemory,
    MappingFailed,
}

/// Extends the current ring-3 process heap with zero-filled, writable, NX pages.
pub fn extend_user_heap(page_count: usize) -> Result<u64, UserHeapError> {
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }

    let result = {
        let state = unsafe { &mut *SCHEDULER.0.get() };
        let current = state.current_tasks[current_cpu_index()];

        if current >= state.task_count
            || !state.tasks[current].user_mode
            || state.tasks[current].process_id == 0
            || state.tasks[current].state != TaskState::Running
        {
            Err(UserHeapError::NotUserTask)
        } else if page_count == 0 {
            Err(UserHeapError::InvalidArgument)
        } else if !dynamic_user_page_accounting_valid(state) {
            Err(UserHeapError::MappingFailed)
        } else {
            let start_page = state.tasks[current].user_heap_page_count;
            if state.tasks[current].user_heap_quarantined {
                Err(UserHeapError::MappingFailed)
            } else {
                match crate::user_layout::validate_heap_growth(
                    start_page,
                    state.user_heap_pages,
                    page_count,
                ) {
                    Err(crate::user_layout::HeapGrowthLimitError::InvalidArgument) => {
                        Err(UserHeapError::InvalidArgument)
                    }
                    Err(crate::user_layout::HeapGrowthLimitError::OutOfMemory) => {
                        Err(UserHeapError::OutOfMemory)
                    }
                    Ok(_end_page)
                        if !user_mapping_abi::aggregate_quota_allows(
                            state.dynamic_user_pages,
                            page_count,
                        ) =>
                    {
                        Err(UserHeapError::OutOfMemory)
                    }
                    Ok(end_page)
                        if !ensure_owner_slots(
                            &mut state.tasks[current].user_heap_page_owners,
                            end_page,
                            MAX_USER_HEAP_PAGES,
                        ) =>
                    {
                        Err(UserHeapError::OutOfMemory)
                    }
                    Ok(end_page)
                        if state.tasks[current].user_heap_page_owners[start_page..end_page]
                            .iter()
                            .any(Option::is_some) =>
                    {
                        Err(UserHeapError::MappingFailed)
                    }
                    Ok(end_page) => {
                        let mut mapped = 0usize;
                        let mut failure = None;

                        while mapped < page_count {
                            let page_index = start_page + mapped;
                            let Some(page) = UserPage::allocate() else {
                                failure = Some(UserHeapError::OutOfMemory);
                                break;
                            };

                            let Some(physical_address) = page.physical_address() else {
                                if let Err(owner) = page.try_release() {
                                    state.tasks[current].user_heap_page_owners[page_index] =
                                        Some(owner);
                                }
                                failure = Some(UserHeapError::MappingFailed);
                                break;
                            };

                            let virtual_address = crate::user_layout::USER_HEAP_BASE
                                + page_index as u64 * memory::PAGE_SIZE;
                            let mapping_result =
                                state.tasks[current].address_space.as_mut().map_or(
                                    Err(paging::PagingError::AddressSpaceCreationFailed),
                                    |space| space.map_user_page(virtual_address, physical_address),
                                );

                            match mapping_result {
                                Ok(()) => {
                                    state.tasks[current].user_heap_page_owners[page_index] =
                                        Some(page);
                                    mapped += 1;
                                }
                                Err(error) => {
                                    if let Err(owner) = page.try_release() {
                                        state.tasks[current].user_heap_page_owners[page_index] =
                                            Some(owner);
                                    }
                                    failure = Some(if error == paging::PagingError::OutOfMemory {
                                        UserHeapError::OutOfMemory
                                    } else {
                                        UserHeapError::MappingFailed
                                    });
                                    break;
                                }
                            }
                        }

                        if let Some(error) = failure {
                            for offset in 0..mapped {
                                let page_index = start_page + offset;
                                let virtual_address = crate::user_layout::USER_HEAP_BASE
                                    + page_index as u64 * memory::PAGE_SIZE;
                                let unmap_result =
                                    state.tasks[current].address_space.as_mut().map_or(
                                        Err(paging::PagingError::AddressSpaceCreationFailed),
                                        |space| space.unmap_user_page(virtual_address),
                                    );

                                if unmap_result.is_ok() {
                                    if let Some(owner) = state.tasks[current].user_heap_page_owners
                                        [page_index]
                                        .take()
                                    {
                                        if let Err(owner) = owner.try_release() {
                                            state.tasks[current].user_heap_page_owners
                                                [page_index] = Some(owner);
                                        }
                                    }
                                }
                            }

                            let retained = state.tasks[current].user_heap_page_owners
                                [start_page..end_page]
                                .iter()
                                .filter(|owner| owner.is_some())
                                .count();
                            let owned_pages = state.tasks[current]
                                .user_heap_page_owners
                                .iter()
                                .filter(|owner| owner.is_some())
                                .count();
                            state.tasks[current].user_heap_page_count = owned_pages;
                            state.user_heap_pages += retained;
                            state.dynamic_user_pages += retained;
                            state.tasks[current].user_heap_quarantined = retained != 0;
                            if retained == 0 {
                                trim_empty_owner_slots(
                                    &mut state.tasks[current].user_heap_page_owners,
                                );
                            }

                            if retained != 0 {
                                Err(UserHeapError::MappingFailed)
                            } else {
                                Err(error)
                            }
                        } else {
                            state.tasks[current].user_heap_page_count = end_page;
                            state.user_heap_pages += page_count;
                            state.dynamic_user_pages += page_count;
                            Ok(crate::user_layout::USER_HEAP_BASE
                                + start_page as u64 * memory::PAGE_SIZE)
                        }
                    }
                }
            }
        }
    };

    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    result
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UserMappingError {
    NotUserTask,
    InvalidArgument,
    OutOfMemory,
    MappingFailed,
}

/// Creates a private, eagerly allocated anonymous mapping in the current task.
pub fn map_user_memory(byte_length: usize, flags: u64) -> Result<u64, UserMappingError> {
    let _preemption = PreemptionGuard::new();
    let state = unsafe { &mut *SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count
        || !state.tasks[current].user_mode
        || state.tasks[current].process_id == 0
        || state.tasks[current].state != TaskState::Running
    {
        return Err(UserMappingError::NotUserTask);
    }
    if !dynamic_user_page_accounting_valid(state) {
        return Err(UserMappingError::MappingFailed);
    }

    let page_count =
        user_mapping_abi::round_pages(byte_length).ok_or(UserMappingError::InvalidArgument)?;
    if !user_mapping_abi::flags_valid(flags) {
        return Err(UserMappingError::InvalidArgument);
    }
    if !user_mapping_abi::quota_allows(
        state.tasks[current].user_mapping_page_count,
        page_count,
        MAX_USER_MAPPING_PAGES,
    ) || !user_mapping_abi::quota_allows(
        state.user_mapping_pages,
        page_count,
        crate::user_mapping_abi::MAX_GLOBAL_PAGES,
    ) || !user_mapping_abi::aggregate_quota_allows(state.dynamic_user_pages, page_count)
    {
        return Err(UserMappingError::OutOfMemory);
    }

    let task = &mut state.tasks[current];
    let descriptor_slot = task
        .user_mapping_descriptors
        .iter()
        .position(|descriptor| descriptor.state == MappingState::Free)
        .ok_or(UserMappingError::OutOfMemory)?;
    let owner_start =
        user_mapping_abi::find_owner_range(&task.user_mapping_page_owners, page_count)
            .or_else(|| {
                let end = task
                    .user_mapping_page_owners
                    .len()
                    .checked_add(page_count)?;
                (end <= MAX_USER_MAPPING_PAGES).then_some(task.user_mapping_page_owners.len())
            })
            .ok_or(UserMappingError::OutOfMemory)?;
    let owner_end = owner_start
        .checked_add(page_count)
        .ok_or(UserMappingError::OutOfMemory)?;
    if !ensure_owner_slots(
        &mut task.user_mapping_page_owners,
        owner_end,
        MAX_USER_MAPPING_PAGES,
    ) {
        return Err(UserMappingError::OutOfMemory);
    }
    let virtual_start_page = user_mapping_abi::find_virtual_range(
        &task.user_mapping_descriptors,
        crate::user_layout::USER_MAPPING_ARENA_PAGES,
        page_count,
    )
    .ok_or(UserMappingError::OutOfMemory)?;
    let virtual_base = crate::user_layout::USER_MAPPING_ARENA_BASE
        .checked_add(
            (virtual_start_page as u64)
                .checked_mul(memory::PAGE_SIZE)
                .ok_or(UserMappingError::InvalidArgument)?,
        )
        .ok_or(UserMappingError::InvalidArgument)?;
    if task.address_space.is_none() {
        return Err(UserMappingError::MappingFailed);
    }

    let writable = flags & user_mapping_abi::VM_WRITE != 0;
    let transaction = {
        let (owners, address_space_slot) =
            (&mut task.user_mapping_page_owners, &mut task.address_space);
        let Some(address_space) = address_space_slot.as_mut() else {
            return Err(UserMappingError::MappingFailed);
        };
        crate::user_mapping::map_transaction(
            owners,
            owner_start,
            page_count,
            || UserPage::allocate().ok_or(UserMappingError::OutOfMemory),
            |operation, offset, owner| {
                let virtual_address = virtual_base + offset as u64 * memory::PAGE_SIZE;
                match operation {
                    crate::user_mapping::MapOperation::Map => {
                        let physical_address = owner
                            .and_then(UserPage::physical_address)
                            .ok_or(UserMappingError::MappingFailed)?;
                        address_space
                            .map_user_page_with_permissions(
                                virtual_address,
                                physical_address,
                                writable,
                                false,
                            )
                            .map_err(|error| match error {
                                paging::PagingError::OutOfMemory
                                | paging::PagingError::NoVirtualRegion => {
                                    UserMappingError::OutOfMemory
                                }
                                _ => UserMappingError::MappingFailed,
                            })
                    }
                    crate::user_mapping::MapOperation::Unmap => address_space
                        .unmap_user_page(virtual_address)
                        .map_err(|_| UserMappingError::MappingFailed),
                }
            },
            |owner| owner.try_release(),
        )
    };

    let outcome = transaction.map_err(|_| UserMappingError::MappingFailed)?;
    if let Some(failure) = outcome.failure {
        if outcome.quarantined || outcome.retained_pages != 0 {
            task.user_mapping_descriptors[descriptor_slot] = MappingDescriptor::new(
                MappingState::Quarantined,
                virtual_start_page,
                page_count,
                owner_start,
                outcome.allocated_pages,
                writable,
            );
            task.user_mapping_page_count += outcome.retained_pages;
            state.user_mapping_pages += outcome.retained_pages;
            state.dynamic_user_pages += outcome.retained_pages;
            task.user_mapping_quarantined = true;
            return Err(UserMappingError::MappingFailed);
        }
        trim_empty_owner_slots(&mut task.user_mapping_page_owners);
        return Err(match failure {
            crate::user_mapping::MapFailure::Allocation(error)
            | crate::user_mapping::MapFailure::Mapping(error) => error,
        });
    }

    task.user_mapping_descriptors[descriptor_slot] = MappingDescriptor::new(
        MappingState::Active,
        virtual_start_page,
        page_count,
        owner_start,
        page_count,
        writable,
    );
    task.user_mapping_page_count += page_count;
    state.user_mapping_pages += page_count;
    state.dynamic_user_pages += page_count;
    Ok(virtual_base)
}

/// Removes one complete mapping. Partial and interior unmaps are rejected.
pub fn unmap_user_memory(base: u64, byte_length: usize) -> Result<(), UserMappingError> {
    let _preemption = PreemptionGuard::new();
    let state = unsafe { &mut *SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count
        || !state.tasks[current].user_mode
        || state.tasks[current].process_id == 0
        || state.tasks[current].state != TaskState::Running
    {
        return Err(UserMappingError::NotUserTask);
    }
    if !dynamic_user_page_accounting_valid(state) {
        state.tasks[current].user_mapping_quarantined = true;
        return Err(UserMappingError::MappingFailed);
    }

    let page_count =
        user_mapping_abi::round_pages(byte_length).ok_or(UserMappingError::InvalidArgument)?;
    if base & (memory::PAGE_SIZE - 1) != 0
        || base < crate::user_layout::USER_MAPPING_ARENA_BASE
        || base >= crate::user_layout::USER_MAPPING_ARENA_END
    {
        return Err(UserMappingError::InvalidArgument);
    }
    let offset = base - crate::user_layout::USER_MAPPING_ARENA_BASE;
    let virtual_start_page = usize::try_from(offset / memory::PAGE_SIZE)
        .map_err(|_| UserMappingError::InvalidArgument)?;

    let task = &mut state.tasks[current];
    let Some(descriptor_slot) = task.user_mapping_descriptors.iter().position(|descriptor| {
        descriptor.state != MappingState::Free
            && descriptor.virtual_start_page == virtual_start_page
    }) else {
        return Err(UserMappingError::InvalidArgument);
    };
    let descriptor = task.user_mapping_descriptors[descriptor_slot];
    if descriptor.state == MappingState::Quarantined {
        return Err(UserMappingError::MappingFailed);
    }
    if descriptor.state != MappingState::Active
        || descriptor.page_count != page_count
        || descriptor.owner_count != page_count
    {
        return Err(UserMappingError::InvalidArgument);
    }
    let owner_end = descriptor
        .owner_start
        .checked_add(descriptor.owner_count)
        .ok_or(UserMappingError::MappingFailed)?;
    if owner_end > task.user_mapping_page_owners.len()
        || task.user_mapping_page_owners[descriptor.owner_start..owner_end]
            .iter()
            .any(Option::is_none)
        || task.user_mapping_page_count < page_count
        || state.user_mapping_pages < page_count
        || state.dynamic_user_pages < page_count
    {
        task.user_mapping_descriptors[descriptor_slot].state = MappingState::Quarantined;
        task.user_mapping_quarantined = true;
        return Err(UserMappingError::MappingFailed);
    }

    let transaction = {
        let (owners, address_space_slot) =
            (&mut task.user_mapping_page_owners, &mut task.address_space);
        let Some(address_space) = address_space_slot.as_mut() else {
            task.user_mapping_descriptors[descriptor_slot].state = MappingState::Quarantined;
            task.user_mapping_quarantined = true;
            return Err(UserMappingError::MappingFailed);
        };
        crate::user_mapping::unmap_transaction(
            owners,
            descriptor.owner_start,
            descriptor.owner_count,
            |page_offset| {
                let virtual_address = base + page_offset as u64 * memory::PAGE_SIZE;
                address_space.unmap_user_page(virtual_address)
            },
            |owner| owner.try_release(),
        )
    };
    let outcome = transaction.map_err(|_| {
        task.user_mapping_descriptors[descriptor_slot].state = MappingState::Quarantined;
        task.user_mapping_quarantined = true;
        UserMappingError::MappingFailed
    })?;

    task.user_mapping_page_count -= outcome.released_pages;
    state.user_mapping_pages -= outcome.released_pages;
    state.dynamic_user_pages -= outcome.released_pages;

    if outcome.failure.is_some() || outcome.quarantined {
        task.user_mapping_descriptors[descriptor_slot].state = MappingState::Quarantined;
        task.user_mapping_quarantined = true;
        Err(UserMappingError::MappingFailed)
    } else {
        task.user_mapping_descriptors[descriptor_slot] = MappingDescriptor::empty();
        trim_empty_owner_slots(&mut task.user_mapping_page_owners);
        task.user_mapping_quarantined = task
            .user_mapping_descriptors
            .iter()
            .any(|entry| entry.state == MappingState::Quarantined);
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SharedMemoryError {
    NotUserTask,
    InvalidArgument,
    InvalidHandle,
    HandleTableFull,
    ObjectTableFull,
    OutOfMemory,
    TokenExhausted,
    TargetNotFound,
    PermissionDenied,
    AlreadyMapped,
    NotMapped,
    Paging(paging::PagingError),
    MappingInconsistent,
}

fn next_shared_handle_token(state: &mut SchedulerState) -> Result<u64, SharedMemoryError> {
    let (token, next) = crate::shared_memory_abi::next_token(state.next_shared_handle_token)
        .ok_or(SharedMemoryError::TokenExhausted)?;
    state.next_shared_handle_token = next;
    Ok(token)
}

fn find_shared_handle(task: &Task, token: u64) -> Result<usize, SharedMemoryError> {
    task.shared_handles
        .iter()
        .position(|entry| entry.is_some_and(|handle| handle.token == token))
        .ok_or(SharedMemoryError::InvalidHandle)
}

fn release_shared_handle_reference(state: &mut SchedulerState, handle: SharedHandle) {
    let slot = handle.object_slot;
    if slot >= MAX_SHARED_OBJECTS {
        return;
    }
    {
        let object = &state.shared_objects[slot];
        if !crate::shared_memory_abi::generation_matches(
            object.active && !object.quarantined,
            object.generation,
            handle.object_generation,
        ) || object.handle_count == 0
        {
            return;
        }
    }

    let owned_frames = state.shared_objects[slot].frames[..state.shared_objects[slot].page_count]
        .iter()
        .filter(|&&address| address != 0)
        .count();
    if !dynamic_user_page_accounting_valid(state)
        || state.shared_pages < owned_frames
        || state.dynamic_user_pages < owned_frames
    {
        state.shared_objects[slot].active = false;
        state.shared_objects[slot].quarantined = true;
        return;
    }

    let mut free_count = 0usize;
    let mut failed = false;
    {
        let object = &mut state.shared_objects[slot];
        let Some(next_count) = crate::shared_memory_abi::release_reference(object.handle_count)
        else {
            return;
        };
        object.handle_count = next_count;
        if next_count != 0 {
            return;
        }
        for index in 0..object.page_count {
            let address = object.frames[index];
            if address == 0 {
                continue;
            }
            let Some(page) = NonNull::new(address as *mut u8) else {
                failed = true;
                break;
            };
            if unsafe { memory::free_page(page) }.is_err() {
                failed = true;
                object.quarantined = true;
                break;
            }
            object.frames[index] = 0;
            free_count += 1;
        }
        object.active = false;
        if failed {
            object.quarantined = true;
        } else {
            object.byte_size = 0;
            object.page_count = 0;
            object.handle_count = 0;
        }
    }
    state.shared_pages -= free_count;
    state.dynamic_user_pages -= free_count;
}

pub fn shared_memory_create(byte_size: usize) -> Result<u64, SharedMemoryError> {
    let _preemption = PreemptionGuard::new();
    let state = unsafe { &mut *SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count
        || !state.tasks[current].user_mode
        || state.tasks[current].process_id == 0
        || state.tasks[current].state != TaskState::Running
    {
        return Err(SharedMemoryError::NotUserTask);
    }
    if !dynamic_user_page_accounting_valid(state) {
        return Err(SharedMemoryError::MappingInconsistent);
    }
    let rounded = crate::shared_memory_abi::round_size(byte_size)
        .ok_or(SharedMemoryError::InvalidArgument)?;
    let pages = rounded / memory::PAGE_SIZE as usize;
    if !crate::shared_memory_abi::quota_allows(state.shared_pages, pages)
        || !user_mapping_abi::aggregate_quota_allows(state.dynamic_user_pages, pages)
    {
        return Err(SharedMemoryError::OutOfMemory);
    }
    let handle_slot = state.tasks[current]
        .shared_handles
        .iter()
        .position(Option::is_none)
        .ok_or(SharedMemoryError::HandleTableFull)?;
    let object_slot = state
        .shared_objects
        .iter()
        .position(|object| !object.active && !object.quarantined)
        .ok_or(SharedMemoryError::ObjectTableFull)?;
    let token = next_shared_handle_token(state)?;
    let generation =
        crate::shared_memory_abi::next_generation(state.shared_objects[object_slot].generation)
            .ok_or(SharedMemoryError::TokenExhausted)?;
    state.shared_pages += pages;
    state.dynamic_user_pages += pages;
    let mut allocated = 0usize;
    for index in 0..pages {
        let Some(page) = memory::allocate_zeroed_page() else {
            break;
        };
        state.shared_objects[object_slot].frames[index] = page.as_ptr() as u64;
        allocated += 1;
    }
    if allocated != pages {
        let mut freed = 0usize;
        for index in 0..allocated {
            let address = state.shared_objects[object_slot].frames[index];
            if let Some(page) = NonNull::new(address as *mut u8) {
                if unsafe { memory::free_page(page) }.is_ok() {
                    state.shared_objects[object_slot].frames[index] = 0;
                    freed += 1;
                } else {
                    state.shared_objects[object_slot].quarantined = true;
                }
            }
        }
        let remaining = crate::shared_memory_abi::allocation_rollback(pages, allocated, freed)
            .unwrap_or(allocated.saturating_sub(freed));
        state.shared_pages -= pages - remaining;
        state.dynamic_user_pages -= pages - remaining;
        if state.shared_objects[object_slot].quarantined {
            state.shared_objects[object_slot].page_count = remaining;
        }
        return Err(SharedMemoryError::OutOfMemory);
    }
    let object = &mut state.shared_objects[object_slot];
    object.generation = generation;
    object.byte_size = rounded;
    object.page_count = pages;
    object.handle_count = 1;
    object.active = true;
    state.tasks[current].shared_handles[handle_slot] = Some(SharedHandle {
        token,
        object_slot,
        object_generation: generation,
        rights: SHM_RIGHT_READ | SHM_RIGHT_WRITE | SHM_RIGHT_GRANT,
        mapped_base: 0,
    });
    Ok(token)
}

pub fn shared_memory_grant(
    target_pid: ProcessId,
    token: u64,
    rights: u64,
) -> Result<u64, SharedMemoryError> {
    let _preemption = PreemptionGuard::new();
    let state = unsafe { &mut *SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count
        || !state.tasks[current].user_mode
        || state.tasks[current].process_id == 0
        || state.tasks[current].state != TaskState::Running
    {
        return Err(SharedMemoryError::NotUserTask);
    }
    if !crate::shared_memory_abi::rights_valid(rights) {
        return Err(SharedMemoryError::InvalidArgument);
    }
    let source_index = find_shared_handle(&state.tasks[current], token)?;
    let source = state.tasks[current].shared_handles[source_index].unwrap();
    if source.rights & SHM_RIGHT_GRANT == 0
        || !crate::shared_memory_abi::rights_subset(rights, source.rights)
    {
        return Err(SharedMemoryError::PermissionDenied);
    }
    let target_slot = state
        .tasks
        .iter()
        .take(state.task_count)
        .position(|task| {
            task.process_id == target_pid.as_raw()
                && task.user_mode
                && task.state != TaskState::Empty
                && task.state != TaskState::Terminated
        })
        .ok_or(SharedMemoryError::TargetNotFound)?;
    if target_slot == current {
        return Err(SharedMemoryError::InvalidArgument);
    }
    let target_handle_slot = state.tasks[target_slot]
        .shared_handles
        .iter()
        .position(Option::is_none)
        .ok_or(SharedMemoryError::HandleTableFull)?;
    let new_token = next_shared_handle_token(state)?;
    let object = &mut state.shared_objects[source.object_slot];
    if !object.active || object.quarantined || object.generation != source.object_generation {
        return Err(SharedMemoryError::InvalidHandle);
    }
    object.handle_count = crate::shared_memory_abi::retain_reference(object.handle_count)
        .ok_or(SharedMemoryError::OutOfMemory)?;
    state.tasks[target_slot].shared_handles[target_handle_slot] = Some(SharedHandle {
        token: new_token,
        object_slot: source.object_slot,
        object_generation: source.object_generation,
        rights,
        mapped_base: 0,
    });
    Ok(new_token)
}

pub fn shared_memory_map(token: u64) -> Result<(u64, u64), SharedMemoryError> {
    let _preemption = PreemptionGuard::new();
    let state = unsafe { &mut *SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count
        || !state.tasks[current].user_mode
        || state.tasks[current].process_id == 0
        || state.tasks[current].state != TaskState::Running
    {
        return Err(SharedMemoryError::NotUserTask);
    }
    let handle_index = find_shared_handle(&state.tasks[current], token)?;
    let handle = state.tasks[current].shared_handles[handle_index].unwrap();
    if handle.mapped_base != 0 {
        return Err(SharedMemoryError::AlreadyMapped);
    }
    let SchedulerState {
        tasks,
        shared_objects,
        ..
    } = state;
    let object = &shared_objects[handle.object_slot];
    if !crate::shared_memory_abi::generation_matches(
        object.active && !object.quarantined,
        object.generation,
        handle.object_generation,
    ) {
        return Err(SharedMemoryError::InvalidHandle);
    }
    let task = &mut tasks[current];
    let address_space = task
        .address_space
        .as_mut()
        .ok_or(SharedMemoryError::MappingInconsistent)?;
    let byte_size = object.byte_size;
    let page_count = object.page_count;
    let base = address_space
        .find_shared_mapping_range(byte_size)
        .map_err(SharedMemoryError::Paging)?;
    let map_result = address_space.map_user_shared_frames(
        base,
        &object.frames[..page_count],
        handle.rights & SHM_RIGHT_WRITE != 0,
    );
    if let Err(error) = map_result {
        if error == paging::PagingError::AddressSpaceCleanupFailed {
            shared_objects[handle.object_slot].quarantined = true;
            // Keep the address-space range associated with this handle so a
            // later unmap/close/revoke can retry cleanup of any remaining leaves.
            task.shared_handles[handle_index]
                .as_mut()
                .unwrap()
                .mapped_base = base;
        }
        return Err(SharedMemoryError::Paging(error));
    }
    task.shared_handles[handle_index]
        .as_mut()
        .unwrap()
        .mapped_base = base;
    Ok((base, byte_size as u64))
}

pub fn shared_memory_unmap(token: u64) -> Result<(), SharedMemoryError> {
    let _preemption = PreemptionGuard::new();
    let state = unsafe { &mut *SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count
        || !state.tasks[current].user_mode
        || state.tasks[current].process_id == 0
        || state.tasks[current].state != TaskState::Running
    {
        return Err(SharedMemoryError::NotUserTask);
    }
    unmap_shared_handle(state, current, token)
}

fn unmap_shared_handle(
    state: &mut SchedulerState,
    task_slot: usize,
    token: u64,
) -> Result<(), SharedMemoryError> {
    let index = find_shared_handle(&state.tasks[task_slot], token)?;
    let handle = state.tasks[task_slot].shared_handles[index].unwrap();
    if handle.mapped_base == 0 {
        return Err(SharedMemoryError::NotMapped);
    }
    let object = &state.shared_objects[handle.object_slot];
    if !crate::shared_memory_abi::generation_matches(
        object.active,
        object.generation,
        handle.object_generation,
    ) {
        return Err(SharedMemoryError::InvalidHandle);
    }
    let page_count = object.page_count;
    let Some(address_space) = state.tasks[task_slot].address_space.as_mut() else {
        state.shared_objects[handle.object_slot].quarantined = true;
        return Err(SharedMemoryError::MappingInconsistent);
    };
    let result = address_space.unmap_user_pages(handle.mapped_base, page_count);
    if result.is_err() {
        state.shared_objects[handle.object_slot].quarantined = true;
        return Err(SharedMemoryError::MappingInconsistent);
    }
    state.tasks[task_slot].shared_handles[index]
        .as_mut()
        .unwrap()
        .mapped_base = 0;
    Ok(())
}

pub fn shared_memory_close(token: u64) -> Result<(), SharedMemoryError> {
    let _preemption = PreemptionGuard::new();
    let state = unsafe { &mut *SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count
        || !state.tasks[current].user_mode
        || state.tasks[current].process_id == 0
        || state.tasks[current].state != TaskState::Running
    {
        return Err(SharedMemoryError::NotUserTask);
    }
    let index = find_shared_handle(&state.tasks[current], token)?;
    let handle = state.tasks[current].shared_handles[index].unwrap();
    if handle.object_slot >= MAX_SHARED_OBJECTS
        || !crate::shared_memory_abi::generation_matches(
            state.shared_objects[handle.object_slot].active,
            state.shared_objects[handle.object_slot].generation,
            handle.object_generation,
        )
    {
        return Err(SharedMemoryError::InvalidHandle);
    }
    if handle.mapped_base != 0 {
        unmap_shared_handle(state, current, token)?;
    }
    let handle = state.tasks[current].shared_handles[index].take().unwrap();
    release_shared_handle_reference(state, handle);
    Ok(())
}

pub fn shared_memory_revoke(token: u64) -> Result<usize, SharedMemoryError> {
    let _preemption = PreemptionGuard::new();
    let state = unsafe { &mut *SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    if current >= state.task_count
        || !state.tasks[current].user_mode
        || state.tasks[current].process_id == 0
        || state.tasks[current].state != TaskState::Running
    {
        return Err(SharedMemoryError::NotUserTask);
    }
    let index = find_shared_handle(&state.tasks[current], token)?;
    let source = state.tasks[current].shared_handles[index].unwrap();
    if source.object_slot >= MAX_SHARED_OBJECTS
        || !crate::shared_memory_abi::generation_matches(
            state.shared_objects[source.object_slot].active,
            state.shared_objects[source.object_slot].generation,
            source.object_generation,
        )
    {
        return Err(SharedMemoryError::InvalidHandle);
    }
    if source.rights & SHM_RIGHT_GRANT == 0 {
        return Err(SharedMemoryError::PermissionDenied);
    }
    let mut revoked = 0usize;
    for slot in 0..state.task_count {
        for handle_index in 0..MAX_SHARED_HANDLES {
            if slot == current && handle_index == index {
                continue;
            }
            let Some(handle) = state.tasks[slot].shared_handles[handle_index] else {
                continue;
            };
            if handle.object_slot != source.object_slot
                || handle.object_generation != source.object_generation
            {
                continue;
            }
            if handle.mapped_base != 0 {
                let owner = state.tasks[slot].owner_cpu;
                let remote_is_running = owner != current_cpu_index()
                    && state
                        .current_tasks
                        .get(owner)
                        .is_some_and(|&running| running == slot);
                let generation = if remote_is_running {
                    let generation = NEXT_TLB_GENERATION.fetch_update(
                        Ordering::AcqRel,
                        Ordering::Acquire,
                        |current| current.checked_add(1),
                    );
                    let Ok(generation) = generation else {
                        state.shared_objects[source.object_slot].quarantined = true;
                        return Err(SharedMemoryError::MappingInconsistent);
                    };
                    if !crate::smp::send_tlb_shootdown(owner, generation) {
                        // The remote CPU did not confirm invalidation. Keep the
                        // mapping and backing object quarantined; the caller must
                        // arrange for the remote owner to stop using this mapping.
                        state.shared_objects[source.object_slot].quarantined = true;
                        return Err(SharedMemoryError::MappingInconsistent);
                    }
                    Some(generation)
                } else {
                    None
                };

                if unmap_shared_handle(state, slot, handle.token).is_err() {
                    if let Some(generation) = generation {
                        crate::smp::release_tlb_shootdown(owner, generation);
                    }
                    state.shared_objects[source.object_slot].quarantined = true;
                    return Err(SharedMemoryError::MappingInconsistent);
                }
                if let Some(generation) = generation {
                    crate::smp::release_tlb_shootdown(owner, generation);
                }
            }
            state.tasks[slot].shared_handles[handle_index] = None;
            release_shared_handle_reference(state, handle);
            revoked += 1;
        }
    }
    Ok(revoked)
}

#[cfg(feature = "smp-test-hooks")]
pub fn tlb_ack_timeout_quarantine_valid() -> bool {
    let state = unsafe { &*SCHEDULER.0.get() };
    if !dynamic_user_page_accounting_valid(state) {
        return false;
    }

    let Some((page_count, quarantined_frames)) = state.shared_objects.iter().find_map(|object| {
        if !object.active
            || !object.quarantined
            || object.handle_count == 0
            || object.page_count == 0
            || object.page_count > SHM_MAX_OBJECT_PAGES
        {
            return None;
        }
        let owned_frames = object.frames[..object.page_count]
            .iter()
            .filter(|&&address| address != 0)
            .count();
        (owned_frames == object.page_count
            && state.shared_pages >= owned_frames
            && state.dynamic_user_pages >= owned_frames)
            .then_some((object.page_count, object.frames))
    }) else {
        return false;
    };

    // The allocator must not expose any quarantined frame through its free list.
    if quarantined_frames[..page_count]
        .iter()
        .any(|&address| memory::page_is_reclaimed_for_test(address as usize))
    {
        return false;
    }

    // Attempt fresh allocations while the object is quarantined. None may
    // resolve to a frame that the still-live object continues to own.
    let baseline = memory::allocated_page_count();
    let mut replacements = [None; SHM_MAX_OBJECT_PAGES];
    let mut allocated = 0usize;
    let mut no_reuse = true;
    for index in 0..page_count {
        let Some(page) = memory::allocate_zeroed_page() else {
            no_reuse = false;
            break;
        };
        if quarantined_frames[..page_count].contains(&(page.as_ptr() as u64)) {
            // Do not free a frame that the quarantined object still references.
            no_reuse = false;
            break;
        }
        replacements[index] = Some(page);
        allocated += 1;
    }

    let mut replacements_released = true;
    for page in replacements.into_iter().flatten() {
        if unsafe { memory::free_page(page) }.is_err() {
            replacements_released = false;
        }
    }

    no_reuse
        && allocated == page_count
        && replacements_released
        && memory::allocated_page_count() == baseline
}

/// Returns the opaque PID of the currently running user process.
pub fn current_process_id() -> Option<ProcessId> {
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }

    let state = unsafe { &*SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    let result = if current < state.task_count
        && state.tasks[current].user_mode
        && state.tasks[current].state == TaskState::Running
        && state.tasks[current].process_id != 0
    {
        Some(ProcessId(state.tasks[current].process_id))
    } else {
        None
    };

    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }

    result
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputFocusError {
    NotUserTask,
    InvalidProcessId,
    NoSuchProcess,
    PermissionDenied,
}

/// Validates the current process's authority to transfer or revoke input focus.
/// Only the caller itself or one of its live direct children can be a target.
pub fn authorize_input_focus(
    target_process_id: u64,
    current_owner_process_id: u64,
) -> Result<(), InputFocusError> {
    if target_process_id > i64::MAX as u64 {
        return Err(InputFocusError::InvalidProcessId);
    }
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    let state = unsafe { &*SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    let result = if current >= state.task_count
        || !state.tasks[current].user_mode
        || state.tasks[current].process_id == 0
        || state.tasks[current].state != TaskState::Running
    {
        Err(InputFocusError::NotUserTask)
    } else {
        let caller = &state.tasks[current];
        let caller_process_id = caller.process_id;
        let caller_task = TaskId {
            slot: current,
            generation: caller.generation,
        };
        let owner_is_self_or_child = current_owner_process_id == 0
            || current_owner_process_id == caller_process_id
            || state.tasks.iter().take(state.task_count).any(|task| {
                task.user_mode
                    && task.process_id == current_owner_process_id
                    && task.parent == Some(caller_task)
                    && task.state != TaskState::Empty
            });
        if !owner_is_self_or_child {
            Err(InputFocusError::PermissionDenied)
        } else if target_process_id == 0 || target_process_id == caller_process_id {
            Ok(())
        } else {
            let target = state.tasks.iter().take(state.task_count).find(|task| {
                task.user_mode
                    && task.process_id == target_process_id
                    && !matches!(task.state, TaskState::Empty | TaskState::Terminated)
            });
            match target {
                Some(task) if task.parent == Some(caller_task) => Ok(()),
                Some(_) => Err(InputFocusError::PermissionDenied),
                None => Err(InputFocusError::NoSuchProcess),
            }
        }
    };
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    result
}

pub fn send_ipc(target_pid: ProcessId, payload: &[u8]) -> Result<(), IpcError> {
    if payload.is_empty() || payload.len() > crate::ipc::MAX_MESSAGE_LENGTH {
        return Err(IpcError::InvalidMessage);
    }
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }

    let result = {
        let state = unsafe { &mut *SCHEDULER.0.get() };
        let current = state.current_tasks[current_cpu_index()];
        if current >= state.task_count
            || !state.tasks[current].user_mode
            || state.tasks[current].process_id == 0
            || state.tasks[current].state != TaskState::Running
        {
            Err(IpcError::NotUserTask)
        } else {
            let sender_pid = state.tasks[current].process_id;
            let target_slot = (0..state.task_count).find(|&slot| {
                is_live_user_process(&state.tasks[slot])
                    && state.tasks[slot].process_id == target_pid.as_raw()
            });
            match target_slot {
                None => Err(IpcError::TargetNotFound),
                Some(slot) => {
                    let target = &mut state.tasks[slot];
                    match enqueue_authorized(
                        &mut target.mailbox,
                        &target.ipc_senders,
                        sender_pid,
                        payload,
                    ) {
                        Err(crate::ipc::AuthorizedEnqueueError::PermissionDenied) => {
                            Err(IpcError::PermissionDenied)
                        }
                        Err(crate::ipc::AuthorizedEnqueueError::QueueFull) => {
                            Err(IpcError::QueueFull)
                        }
                        Err(crate::ipc::AuthorizedEnqueueError::InvalidMessage) => {
                            Err(IpcError::InvalidMessage)
                        }
                        Ok(()) => {
                            if target.state == TaskState::WaitingIpc
                                || (target.state == TaskState::WaitingAny
                                    && target.wait_any_mask & WAIT_ANY_IPC != 0)
                            {
                                target.state = TaskState::Ready;
                                let owner = target.owner_cpu;
                                if owner == current_cpu_index() {
                                    // A local waiter may be asleep in HLT; a pending
                                    // flag alone cannot wake it without a timer interrupt.
                                    let _ = crate::smp::send_reschedule_ipi(owner);
                                } else {
                                    let _ = crate::smp::send_reschedule_ipi(owner);
                                }
                            }
                            Ok(())
                        }
                    }
                }
            }
        }
    };

    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    result
}

/// Allows a live user process to send to the caller's mailbox.
pub fn ipc_allow_sender(raw_sender_pid: u64) -> Result<(), IpcPermissionError> {
    let sender_pid =
        ProcessId::from_raw(raw_sender_pid).ok_or(IpcPermissionError::InvalidProcessId)?;
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }

    let result = {
        let state = unsafe { &mut *SCHEDULER.0.get() };
        let current = state.current_tasks[current_cpu_index()];
        if current >= state.task_count
            || !state.tasks[current].user_mode
            || state.tasks[current].process_id == 0
            || state.tasks[current].state != TaskState::Running
        {
            Err(IpcPermissionError::NotUserTask)
        } else if state.tasks[current].process_id == sender_pid.as_raw() {
            Err(IpcPermissionError::InvalidProcessId)
        } else {
            let sender_is_live = (0..state.task_count).any(|slot| {
                is_live_user_process(&state.tasks[slot])
                    && state.tasks[slot].process_id == sender_pid.as_raw()
            });
            if !sender_is_live {
                Err(IpcPermissionError::TargetNotFound)
            } else {
                state.tasks[current]
                    .ipc_senders
                    .allow(sender_pid.as_raw())
                    .map_err(|_| IpcPermissionError::PermissionListFull)
            }
        }
    };

    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    result
}

/// Revokes a sender. A valid stale PID is accepted as an idempotent no-op.
pub fn ipc_deny_sender(raw_sender_pid: u64) -> Result<(), IpcPermissionError> {
    let sender_pid =
        ProcessId::from_raw(raw_sender_pid).ok_or(IpcPermissionError::InvalidProcessId)?;
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }

    let result = {
        let state = unsafe { &mut *SCHEDULER.0.get() };
        let current = state.current_tasks[current_cpu_index()];
        if current >= state.task_count
            || !state.tasks[current].user_mode
            || state.tasks[current].process_id == 0
            || state.tasks[current].state != TaskState::Running
        {
            Err(IpcPermissionError::NotUserTask)
        } else if state.tasks[current].process_id == sender_pid.as_raw() {
            Err(IpcPermissionError::InvalidProcessId)
        } else {
            state.tasks[current].ipc_senders.deny(sender_pid.as_raw());
            Ok(())
        }
    };

    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    result
}

pub fn peek_current_ipc() -> Result<Option<Message>, IpcError> {
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    let state = unsafe { &*SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    let result = if current >= state.task_count
        || !state.tasks[current].user_mode
        || state.tasks[current].process_id == 0
    {
        Err(IpcError::NotUserTask)
    } else {
        Ok(state.tasks[current].mailbox.peek())
    };
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    result
}

pub fn consume_current_ipc() -> Result<Option<Message>, IpcError> {
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    let state = unsafe { &mut *SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    let result = if current >= state.task_count
        || !state.tasks[current].user_mode
        || state.tasks[current].process_id == 0
    {
        Err(IpcError::NotUserTask)
    } else {
        Ok(state.tasks[current].mailbox.dequeue())
    };
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    result
}

/// Atomically waits for one or more independent event sources.
///
/// The caller rechecks its nonblocking input/IPC/pipe operations after wakeup.
/// Event producers only mark the task runnable; no callback enters userland.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitAnyError {
    SchedulerInactive,
    InvalidCurrentTask,
    NotUserTask,
    InvalidMask,
    InvalidPipeDescriptor,
}

fn wait_any_ready_mask(
    state: &SchedulerState,
    current: usize,
    mask: u64,
    pipe: Option<crate::pipe_abi::PipeIdentity>,
) -> u64 {
    let task = &state.tasks[current];
    let mut ready = 0;
    if mask & WAIT_ANY_INPUT != 0 && crate::input::read_ready(task.process_id) {
        ready |= WAIT_ANY_INPUT;
    }
    if mask & WAIT_ANY_IPC != 0 && !task.mailbox.is_empty() {
        ready |= WAIT_ANY_IPC;
    }
    if mask & WAIT_ANY_PIPE_READ != 0
        && pipe.is_some_and(|identity| crate::pipes::read_ready(identity, 1))
    {
        ready |= WAIT_ANY_PIPE_READ;
    }
    if mask & WAIT_ANY_CHILD != 0 {
        let parent = TaskId {
            slot: current,
            generation: task.generation,
        };
        if state.tasks.iter().take(state.task_count).any(|child| {
            child.user_mode
                && child.process_id != 0
                && child.parent == Some(parent)
                && child.state == TaskState::Terminated
                && !child.completion_consumed
        }) {
            ready |= WAIT_ANY_CHILD;
        }
    }
    ready
}

/// Waits until input, IPC, a readable pipe, or a child completion is available.
/// `pipe_descriptor` is required only when WAIT_ANY_PIPE_READ is selected.
pub fn wait_any(mask: u64, pipe_descriptor: u64) -> Result<u64, WaitAnyError> {
    if mask == 0 || mask & !WAIT_ANY_ALL != 0 {
        return Err(WaitAnyError::InvalidMask);
    }
    let _kernel_lock = crate::kernel_lock::acquire_if_needed().unwrap_or_else(|_| crate::halt());
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }

    let setup = (|| {
        let state = unsafe { &mut *SCHEDULER.0.get() };
        let current = state.current_tasks[current_cpu_index()];
        if !state.active {
            return Err(WaitAnyError::SchedulerInactive);
        }
        if current >= state.task_count || state.tasks[current].state != TaskState::Running {
            return Err(WaitAnyError::InvalidCurrentTask);
        }
        if !state.tasks[current].user_mode || state.tasks[current].process_id == 0 {
            return Err(WaitAnyError::NotUserTask);
        }
        let pipe = if mask & WAIT_ANY_PIPE_READ != 0 {
            let slot = usize::try_from(pipe_descriptor)
                .ok()
                .and_then(|fd| fd.checked_sub(USER_FILE_DESCRIPTOR_BASE))
                .filter(|&fd| fd < MAX_USER_FILES)
                .ok_or(WaitAnyError::InvalidPipeDescriptor)?;
            match state.tasks[current].user_files[slot].as_ref() {
                Some(UserDescriptor::PipeRead(identity)) => Some(*identity),
                _ => return Err(WaitAnyError::InvalidPipeDescriptor),
            }
        } else {
            None
        };
        let ready = wait_any_ready_mask(state, current, mask, pipe);
        if ready != 0 {
            Ok((current, pipe, Some(ready)))
        } else {
            state.tasks[current].wait_any_pipe = pipe;
            state.tasks[current].wait_any_mask = mask;
            state.tasks[current].state = TaskState::WaitingAny;
            Ok((current, pipe, None))
        }
    })();

    let (current, pipe) = match setup {
        Err(error) => {
            if restore_interrupts {
                unsafe {
                    asm!("sti", options(nostack));
                }
            }
            return Err(error);
        }
        Ok((_, _, Some(ready))) => {
            if restore_interrupts {
                unsafe {
                    asm!("sti", options(nostack));
                }
            }
            return Ok(ready);
        }
        Ok((current, pipe, None)) => (current, pipe),
    };

    let mut lock_suspended = crate::kernel_lock::suspend_current();
    if !lock_suspended {
        crate::halt();
    }
    loop {
        unsafe {
            asm!("sti", "hlt", options(nostack));
        }
        unsafe {
            asm!("cli", options(nostack));
        }
        if crate::kernel_lock::resume_current(lock_suspended).is_err() {
            crate::halt();
        }
        let ready = {
            let state = unsafe { &mut *SCHEDULER.0.get() };
            if state.current_tasks[current_cpu_index()] == current
                && state.tasks[current].state == TaskState::Running
            {
                let ready = wait_any_ready_mask(state, current, mask, pipe);
                if ready != 0 {
                    state.tasks[current].wait_any_mask = 0;
                    state.tasks[current].wait_any_pipe = None;
                    Some(ready)
                } else {
                    state.tasks[current].state = TaskState::WaitingAny;
                    None
                }
            } else {
                None
            }
        };
        if let Some(ready) = ready {
            if restore_interrupts {
                unsafe {
                    asm!("sti", options(nostack));
                }
            }
            return Ok(ready);
        }
        lock_suspended = crate::kernel_lock::suspend_current();
        if !lock_suspended {
            crate::halt();
        }
    }
}

/// Resets the IPC wait self-test counter before a userland integration run.
pub fn reset_ipc_wait_verification() {
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    IPC_WAIT_SPURIOUS_RESUMES.store(0, Ordering::Release);
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
}

/// Number of times an IPC waiter resumed while its mailbox was still empty.
pub fn ipc_wait_spurious_resumes() -> u64 {
    IPC_WAIT_SPURIOUS_RESUMES.load(Ordering::Acquire)
}

/// Atomically checks the mailbox and parks the current process when it is empty.
pub fn wait_for_ipc() -> Result<(), IpcWaitError> {
    let _kernel_lock = crate::kernel_lock::acquire_if_needed().unwrap_or_else(|_| crate::halt());
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }

    let setup = {
        let state = unsafe { &mut *SCHEDULER.0.get() };
        let current = state.current_tasks[current_cpu_index()];
        if !state.active {
            Err(IpcWaitError::SchedulerInactive)
        } else if current >= state.task_count || state.tasks[current].state != TaskState::Running {
            Err(IpcWaitError::InvalidCurrentTask)
        } else if !state.tasks[current].user_mode || state.tasks[current].process_id == 0 {
            Err(IpcWaitError::NotUserTask)
        } else if !state.tasks[current].mailbox.is_empty() {
            Ok(None)
        } else if state.tasks[current].ipc_senders.is_empty() {
            Err(IpcWaitError::NoAuthorizedSenders)
        } else {
            state.tasks[current].state = TaskState::WaitingIpc;
            Ok(Some(current))
        }
    };

    let current = match setup {
        Err(error) => {
            if restore_interrupts {
                unsafe {
                    asm!("sti", options(nostack));
                }
            }
            return Err(error);
        }
        Ok(None) => {
            if restore_interrupts {
                unsafe {
                    asm!("sti", options(nostack));
                }
            }
            return Ok(());
        }
        Ok(Some(current)) => current,
    };

    let mut lock_suspended = crate::kernel_lock::suspend_current();
    if !lock_suspended {
        crate::halt();
    }
    loop {
        unsafe {
            asm!("sti", "hlt", options(nostack));
        }
        unsafe {
            asm!("cli", options(nostack));
        }
        if crate::kernel_lock::resume_current(lock_suspended).is_err() {
            crate::halt();
        }

        let state = unsafe { &mut *SCHEDULER.0.get() };
        let current_is_running = state.current_tasks[current_cpu_index()] == current
            && state.tasks[current].state == TaskState::Running;
        if current_is_running && !state.tasks[current].mailbox.is_empty() {
            if restore_interrupts {
                unsafe {
                    asm!("sti", options(nostack));
                }
            }
            return Ok(());
        }
        if current_is_running && state.tasks[current].ipc_senders.is_empty() {
            if restore_interrupts {
                unsafe {
                    asm!("sti", options(nostack));
                }
            }
            return Err(IpcWaitError::NoAuthorizedSenders);
        }
        if current_is_running {
            IPC_WAIT_SPURIOUS_RESUMES.fetch_add(1, Ordering::AcqRel);
            state.tasks[current].state = TaskState::WaitingIpc;
        }
        lock_suspended = crate::kernel_lock::suspend_current();
        if !lock_suspended {
            crate::halt();
        }
    }
}

/// Blocks until the caller's direct child exits, then consumes its completion once.
pub fn wait_for_child(process_id: ProcessId) -> Result<i64, WaitError> {
    let _kernel_lock = crate::kernel_lock::acquire_if_needed().unwrap_or_else(|_| crate::halt());
    if interrupts_are_disabled() {
        return Err(WaitError::InterruptsDisabled);
    }

    unsafe {
        asm!("cli", options(nostack));
    }

    let setup = {
        let state = unsafe { &mut *SCHEDULER.0.get() };
        let current = state.current_tasks[current_cpu_index()];

        if !state.active {
            Err(WaitError::SchedulerInactive)
        } else if current >= state.task_count || state.tasks[current].state != TaskState::Running {
            Err(WaitError::InvalidCurrentTask)
        } else if !state.tasks[current].user_mode || state.tasks[current].process_id == 0 {
            Err(WaitError::NotUserTask)
        } else {
            let parent_id = TaskId {
                slot: current,
                generation: state.tasks[current].generation,
            };
            let child_slot = state.tasks.iter().take(state.task_count).position(|task| {
                task.process_id == process_id.0
                    && task.process_id != 0
                    && task.user_mode
                    && task.state != TaskState::Empty
            });

            match child_slot {
                None => {
                    trace_wait_child_failure(
                        b"initial-missing",
                        process_id.as_raw(),
                        current,
                        None,
                        state,
                    );
                    Err(WaitError::InvalidTaskId)
                }
                Some(slot) if slot == current => Err(WaitError::SelfWait),
                Some(slot) => {
                    let child_generation = state.tasks[slot].generation;
                    let child_parent = state.tasks[slot].parent;
                    let child_consumed = state.tasks[slot].completion_consumed;
                    let child_state = state.tasks[slot].state;
                    let child_owner_cpu = state.tasks[slot].owner_cpu;
                    let child_exit_code = state.tasks[slot].exit_code;
                    let child_id = TaskId {
                        slot,
                        generation: child_generation,
                    };
                    if child_parent != Some(parent_id) || child_consumed {
                        trace_wait_child_failure(
                            b"initial-not-child",
                            process_id.as_raw(),
                            current,
                            Some(slot),
                            state,
                        );
                        Err(WaitError::NotChild)
                    } else if child_state == TaskState::Terminated
                        && (!state.current_tasks.contains(&slot)
                            || crate::smp::cpu_failed(child_owner_cpu))
                    {
                        match child_exit_code {
                            Some(exit_code) => {
                                // A healthy child must leave its stack before resources are released.
                                if crate::smp::cpu_failed(child_owner_cpu) {
                                    state.tasks[slot].completion_consumed = true;
                                } else {
                                    let _ = release_user_resources(state, slot);
                                }
                                Ok((current, child_id, Some(exit_code)))
                            }
                            None => Err(WaitError::MissingExitCode),
                        }
                    } else if state.tasks[current].pending_sigint {
                        Err(WaitError::Interrupted)
                    } else {
                        state.tasks[current].waiting_for = Some(child_id);
                        state.tasks[current].state = TaskState::Waiting;
                        Ok((current, child_id, None))
                    }
                }
            }
        }
    };

    let (current, child_id, completed_code) = match setup {
        Err(error) => {
            unsafe {
                asm!("sti", options(nostack));
            }
            return Err(error);
        }
        Ok(setup) => setup,
    };

    if let Some(exit_code) = completed_code {
        unsafe {
            asm!("sti", options(nostack));
        }
        return Ok(exit_code);
    }

    let mut lock_suspended = crate::kernel_lock::suspend_current();
    if !lock_suspended {
        crate::halt();
    }
    loop {
        unsafe {
            asm!("cli", options(nostack));
        }
        if crate::kernel_lock::resume_current(lock_suspended).is_err() {
            crate::halt();
        }

        let state = unsafe { &mut *SCHEDULER.0.get() };
        let child_is_valid = child_id.slot < state.task_count
            && state.tasks[child_id.slot].generation == child_id.generation
            && state.tasks[child_id.slot].process_id == process_id.0
            && state.tasks[child_id.slot].parent
                == Some(TaskId {
                    slot: current,
                    generation: state.tasks[current].generation,
                })
            && !state.tasks[child_id.slot].completion_consumed
            && state.tasks[child_id.slot].state != TaskState::Empty;

        if !child_is_valid {
            trace_wait_child_failure(
                b"after-wake-invalid",
                process_id.as_raw(),
                current,
                Some(child_id.slot),
                state,
            );
            state.tasks[current].waiting_for = None;
            unsafe {
                asm!("sti", options(nostack));
            }
            return Err(WaitError::NotChild);
        }

        let current_is_running = state.current_tasks[current_cpu_index()] == current
            && state.tasks[current].state == TaskState::Running;
        let child_has_terminated = state.tasks[child_id.slot].state == TaskState::Terminated
            && (!state.current_tasks.contains(&child_id.slot)
                || crate::smp::cpu_failed(state.tasks[child_id.slot].owner_cpu));

        if current_is_running && child_has_terminated {
            let Some(exit_code) = state.tasks[child_id.slot].exit_code else {
                state.tasks[current].waiting_for = None;
                unsafe {
                    asm!("sti", options(nostack));
                }
                return Err(WaitError::MissingExitCode);
            };
            state.tasks[current].waiting_for = None;
            // The scheduler has switched away from a healthy child. Failed-CPU
            // resources remain quarantined because their old CR3 may still be loaded.
            if crate::smp::cpu_failed(state.tasks[child_id.slot].owner_cpu) {
                state.tasks[child_id.slot].completion_consumed = true;
            } else {
                let _ = release_user_resources(state, child_id.slot);
            }
            unsafe {
                asm!("sti", options(nostack));
            }
            return Ok(exit_code);
        }

        if current_is_running && state.tasks[current].pending_sigint {
            state.tasks[current].waiting_for = None;
            unsafe {
                asm!("sti", options(nostack));
            }
            return Err(WaitError::Interrupted);
        }

        if current_is_running {
            state.tasks[current].state = TaskState::Waiting;
        }

        // The timer wakes this parent only after its exact child generation exits.
        lock_suspended = crate::kernel_lock::suspend_current();
        if !lock_suspended {
            crate::halt();
        }
        unsafe {
            asm!("sti", "hlt", options(nostack));
        }
    }
}

/// Nonblocking direct-child wait used after WAIT_ANY_CHILD notification.
/// Completion is consumed immediately; resource reclamation remains deferred
/// until the child is no longer current on any CPU.
pub fn try_wait_for_child(process_id: ProcessId) -> Result<Option<i64>, WaitError> {
    trace_resource_release(b"wait-enter", process_id.as_raw(), usize::MAX);
    let _kernel_lock = crate::kernel_lock::acquire_if_needed().unwrap_or_else(|_| crate::halt());
    trace_resource_release(b"wait-lock-acquired", process_id.as_raw(), usize::MAX);
    if interrupts_are_disabled() {
        return Err(WaitError::InterruptsDisabled);
    }
    unsafe {
        asm!("cli", options(nostack));
    }
    let result = {
        let state = unsafe { &mut *SCHEDULER.0.get() };
        let current = state.current_tasks[current_cpu_index()];
        if !state.active {
            Err(WaitError::SchedulerInactive)
        } else if current >= state.task_count || state.tasks[current].state != TaskState::Running {
            Err(WaitError::InvalidCurrentTask)
        } else if !state.tasks[current].user_mode || state.tasks[current].process_id == 0 {
            Err(WaitError::NotUserTask)
        } else {
            let parent = TaskId {
                slot: current,
                generation: state.tasks[current].generation,
            };
            let child_slot = state.tasks.iter().take(state.task_count).position(|task| {
                task.user_mode
                    && task.process_id == process_id.as_raw()
                    && task.state != TaskState::Empty
            });
            match child_slot {
                None => Err(WaitError::InvalidTaskId),
                Some(slot) if slot == current => Err(WaitError::SelfWait),
                Some(slot) => {
                    let child = &state.tasks[slot];
                    if child.parent != Some(parent) || child.completion_consumed {
                        Err(WaitError::NotChild)
                    } else if child.state != TaskState::Terminated {
                        Ok(None)
                    } else {
                        match child.exit_code {
                            None => Err(WaitError::MissingExitCode),
                            Some(exit_code) => {
                                trace_resource_release(
                                    b"wait-child-terminated",
                                    process_id.as_raw(),
                                    slot,
                                );
                                let owner_cpu = child.owner_cpu;
                                if crate::smp::cpu_failed(owner_cpu)
                                    || state.current_tasks.contains(&slot)
                                {
                                    state.tasks[slot].completion_consumed = true;
                                    REAP_PENDING.store(true, Ordering::Release);
                                } else {
                                    trace_resource_release(
                                        b"wait-before-release",
                                        process_id.as_raw(),
                                        slot,
                                    );
                                    let _ = release_user_resources(state, slot);
                                    trace_resource_release(
                                        b"wait-after-release",
                                        process_id.as_raw(),
                                        slot,
                                    );
                                }
                                Ok(Some(exit_code))
                            }
                        }
                    }
                }
            }
        }
    };
    unsafe {
        asm!("sti", options(nostack));
    }
    result
}

/// Blocks the current thread until the exact task generation has terminated.
///
/// Returns the exit code captured while the target slot is still protected from
/// reuse. Multiple waiters independently receive the same completion status.
pub fn wait_for(task_id: TaskId) -> Result<i64, WaitError> {
    let _kernel_lock = crate::kernel_lock::acquire_if_needed().unwrap_or_else(|_| crate::halt());
    if interrupts_are_disabled() {
        return Err(WaitError::InterruptsDisabled);
    }

    unsafe {
        asm!("cli", options(nostack));
    }

    let setup = {
        let state = unsafe { &mut *SCHEDULER.0.get() };
        let current = state.current_tasks[current_cpu_index()];

        if !state.active {
            Err(WaitError::SchedulerInactive)
        } else if current >= state.task_count || state.tasks[current].state != TaskState::Running {
            Err(WaitError::InvalidCurrentTask)
        } else if task_id.slot >= state.task_count
            || state.tasks[task_id.slot].generation != task_id.generation
            || state.tasks[task_id.slot].state == TaskState::Empty
        {
            Err(WaitError::InvalidTaskId)
        } else if task_id.slot == current {
            Err(WaitError::SelfWait)
        } else if state.tasks[task_id.slot].state == TaskState::Terminated
            && (!state.current_tasks.contains(&task_id.slot)
                || crate::smp::cpu_failed(state.tasks[task_id.slot].owner_cpu))
        {
            match state.tasks[task_id.slot].exit_code {
                Some(exit_code) => {
                    if state.tasks[task_id.slot].user_mode {
                        if crate::smp::cpu_failed(state.tasks[task_id.slot].owner_cpu) {
                            state.tasks[task_id.slot].completion_consumed = true;
                        } else {
                            let _ = release_user_resources(state, task_id.slot);
                        }
                    }
                    Ok((current, Some(exit_code)))
                }
                None => Err(WaitError::MissingExitCode),
            }
        } else {
            state.tasks[current].waiting_for = Some(task_id);
            state.tasks[current].state = TaskState::Waiting;
            Ok((current, None))
        }
    };

    let (current, completed_code) = match setup {
        Err(error) => {
            unsafe {
                asm!("sti", options(nostack));
            }
            return Err(error);
        }
        Ok(setup) => setup,
    };

    if let Some(exit_code) = completed_code {
        unsafe {
            asm!("sti", options(nostack));
        }
        return Ok(exit_code);
    }

    let mut lock_suspended = crate::kernel_lock::suspend_current();
    if !lock_suspended {
        crate::halt();
    }
    loop {
        unsafe {
            asm!("cli", options(nostack));
        }
        if crate::kernel_lock::resume_current(lock_suspended).is_err() {
            crate::halt();
        }

        let state = unsafe { &mut *SCHEDULER.0.get() };
        let target_is_valid = task_id.slot < state.task_count
            && state.tasks[task_id.slot].generation == task_id.generation
            && state.tasks[task_id.slot].state != TaskState::Empty;

        if !target_is_valid {
            state.tasks[current].waiting_for = None;
            unsafe {
                asm!("sti", options(nostack));
            }
            return Err(WaitError::InvalidTaskId);
        }

        let current_is_running = state.current_tasks[current_cpu_index()] == current
            && state.tasks[current].state == TaskState::Running;
        let target_has_terminated = state.tasks[task_id.slot].state == TaskState::Terminated
            && (!state.current_tasks.contains(&task_id.slot)
                || crate::smp::cpu_failed(state.tasks[task_id.slot].owner_cpu));

        if current_is_running && target_has_terminated {
            // Copy the result before dropping the wait reference. User tasks
            // can then release their address space and owned frames immediately.
            let exit_code = state.tasks[task_id.slot].exit_code;
            state.tasks[current].waiting_for = None;
            if state.tasks[task_id.slot].user_mode {
                if crate::smp::cpu_failed(state.tasks[task_id.slot].owner_cpu) {
                    state.tasks[task_id.slot].completion_consumed = true;
                } else {
                    let _ = release_user_resources(state, task_id.slot);
                }
            }
            unsafe {
                asm!("sti", options(nostack));
            }
            return exit_code.ok_or(WaitError::MissingExitCode);
        }

        if current_is_running {
            state.tasks[current].state = TaskState::Waiting;
        }

        // The timer wakes this thread after observing the target's matching
        // generation in Terminated state. STI;HLT avoids a lost wakeup.
        lock_suspended = crate::kernel_lock::suspend_current();
        if !lock_suspended {
            crate::halt();
        }
        unsafe {
            asm!("sti", "hlt", options(nostack));
        }
    }
}

pub fn is_terminated(task_id: TaskId) -> bool {
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }

    let state = unsafe { &*SCHEDULER.0.get() };
    let terminated = task_id.slot < state.task_count
        && state.tasks[task_id.slot].generation == task_id.generation
        && state.tasks[task_id.slot].state == TaskState::Terminated;

    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }

    terminated
}

/// Returns a non-consuming snapshot of the caller's direct children.
pub fn snapshot_direct_children() -> Result<crate::process_abi::ProcessSnapshot, WaitError> {
    let _lock = crate::kernel_lock::acquire_if_needed().unwrap_or_else(|_| crate::halt());
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    let state = unsafe { &*SCHEDULER.0.get() };
    let current = state.current_tasks[current_cpu_index()];
    let result = if current >= state.task_count
        || !state.tasks[current].user_mode
        || state.tasks[current].process_id == 0
        || state.tasks[current].state != TaskState::Running
    {
        Err(WaitError::NotUserTask)
    } else {
        let parent = TaskId {
            slot: current,
            generation: state.tasks[current].generation,
        };
        let mut output = crate::process_abi::ProcessSnapshot::empty();
        for task in state.tasks.iter().take(state.task_count) {
            if !task.user_mode
                || task.process_id == 0
                || task.state == TaskState::Empty
                || task.parent != Some(parent)
                || task.completion_consumed
            {
                continue;
            }
            if output.count as usize == output.records.len() {
                break;
            }
            let public_state = if task.state == TaskState::Terminated {
                crate::process_abi::PublicProcessState::Exited
            } else if task.termination_requested {
                crate::process_abi::PublicProcessState::Terminating
            } else {
                match task.state {
                    TaskState::Ready => crate::process_abi::PublicProcessState::Ready,
                    TaskState::Running => crate::process_abi::PublicProcessState::Running,
                    TaskState::Sleeping => crate::process_abi::PublicProcessState::Sleeping,
                    _ => crate::process_abi::PublicProcessState::Blocked,
                }
            };
            let mut flags = 0;
            if task.exit_code.is_some() {
                flags |= crate::process_abi::PROCESS_FLAG_EXIT_CODE_VALID;
            }
            if task.termination_requested {
                flags |= crate::process_abi::PROCESS_FLAG_TERMINATION_REQUESTED;
            }
            output.records[output.count as usize] = crate::process_abi::ProcessRecord {
                process_id: task.process_id,
                owner_cpu: task.owner_cpu as u32,
                state: public_state as u32,
                exit_code: task.exit_code.unwrap_or(0),
                flags,
            };
            output.count += 1;
        }
        Ok(output)
    };
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    result
}

/// Requests cancellation; only the pinned owner CPU finalizes termination.
pub fn request_child_termination(process_id: ProcessId) -> Result<(), WaitError> {
    let _lock = crate::kernel_lock::acquire_if_needed().unwrap_or_else(|_| crate::halt());
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    let cpu = current_cpu_index();
    let result = {
        let state = unsafe { &mut *SCHEDULER.0.get() };
        let current = state.current_tasks[cpu];
        if current >= state.task_count
            || !state.tasks[current].user_mode
            || state.tasks[current].process_id == 0
            || state.tasks[current].state != TaskState::Running
        {
            Err(WaitError::NotUserTask)
        } else {
            let parent = TaskId {
                slot: current,
                generation: state.tasks[current].generation,
            };
            match (0..state.task_count).find(|&slot| {
                state.tasks[slot].user_mode
                    && state.tasks[slot].process_id == process_id.as_raw()
                    && state.tasks[slot].state != TaskState::Empty
            }) {
                None => Err(WaitError::InvalidTaskId),
                Some(slot)
                    if state.tasks[slot].parent != Some(parent)
                        || state.tasks[slot].completion_consumed =>
                {
                    Err(WaitError::NotChild)
                }
                Some(slot) if state.tasks[slot].state == TaskState::Terminated => Ok(None),
                Some(slot) => {
                    state.tasks[slot].termination_requested = true;
                    Ok(Some(state.tasks[slot].owner_cpu))
                }
            }
        }
    };
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    match result {
        Ok(Some(owner)) => {
            let _ = crate::smp::send_reschedule_ipi(owner);
            Ok(())
        }
        Ok(None) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Sends a coalescing SIGINT notification to one direct child.
/// This deliberately does not implement process groups or POSIX signal delivery.
pub fn request_child_sigint(process_id: ProcessId) -> Result<(), WaitError> {
    let _lock = crate::kernel_lock::acquire_if_needed().unwrap_or_else(|_| crate::halt());
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    let cpu = current_cpu_index();
    let result = {
        let state = unsafe { &mut *SCHEDULER.0.get() };
        let current = state.current_tasks[cpu];
        if current >= state.task_count
            || !state.tasks[current].user_mode
            || state.tasks[current].process_id == 0
            || state.tasks[current].state != TaskState::Running
        {
            Err(WaitError::NotUserTask)
        } else {
            let parent = TaskId {
                slot: current,
                generation: state.tasks[current].generation,
            };
            match (0..state.task_count).find(|&slot| {
                state.tasks[slot].user_mode
                    && state.tasks[slot].process_id == process_id.as_raw()
                    && state.tasks[slot].state != TaskState::Empty
            }) {
                None => Err(WaitError::InvalidTaskId),
                Some(slot)
                    if state.tasks[slot].parent != Some(parent)
                        || state.tasks[slot].completion_consumed =>
                {
                    Err(WaitError::NotChild)
                }
                Some(slot) if state.tasks[slot].state == TaskState::Terminated => Ok(None),
                Some(slot) => {
                    let child = &mut state.tasks[slot];
                    child.pending_sigint = true;
                    let owner = child.owner_cpu;
                    if matches!(
                        child.state,
                        TaskState::Waiting
                            | TaskState::WaitingPipeRead
                            | TaskState::WaitingPipeWrite
                            | TaskState::Sleeping
                    ) {
                        child.state = TaskState::Ready;
                        Ok(Some(owner))
                    } else {
                        Ok(None)
                    }
                }
            }
        }
    };
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    match result {
        Ok(Some(owner)) => {
            let _ = crate::smp::send_reschedule_ipi(owner);
            Ok(())
        }
        Ok(None) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Takes the current process's pending SIGINT. Repeated sends coalesce into one.
pub fn take_pending_sigint() -> Result<bool, WaitError> {
    let _lock = crate::kernel_lock::acquire_if_needed().unwrap_or_else(|_| crate::halt());
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }
    let cpu = current_cpu_index();
    let result = {
        let state = unsafe { &mut *SCHEDULER.0.get() };
        let slot = state.current_tasks[cpu];
        if slot >= state.task_count
            || !state.tasks[slot].user_mode
            || state.tasks[slot].process_id == 0
        {
            Err(WaitError::NotUserTask)
        } else {
            let pending = state.tasks[slot].pending_sigint;
            state.tasks[slot].pending_sigint = false;
            Ok(pending)
        }
    };
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    result
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TaskSnapshotState {
    Ready,
    Running,
    Sleeping,
    Blocked,
    Terminating,
    Terminated,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TaskSnapshotRecord {
    pub process_id: u64,
    pub owner_cpu: usize,
    pub user_mode: bool,
    pub state: TaskSnapshotState,
}

impl TaskSnapshotRecord {
    const EMPTY: Self = Self {
        process_id: 0,
        owner_cpu: 0,
        user_mode: false,
        state: TaskSnapshotState::Ready,
    };
}

/// Returns a bounded snapshot for the privileged recovery console.
pub fn task_snapshot() -> ([TaskSnapshotRecord; MAX_TASKS], usize) {
    let _lock = crate::kernel_lock::acquire_if_needed().unwrap_or_else(|_| crate::halt());
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }

    let state = unsafe { &*SCHEDULER.0.get() };
    let mut records = [TaskSnapshotRecord::EMPTY; MAX_TASKS];
    let mut count = 0usize;
    for task in state.tasks.iter().take(state.task_count) {
        if task.state == TaskState::Empty
            || (task.state == TaskState::Terminated && !task.user_mode)
        {
            continue;
        }
        let public_state = if task.termination_requested && task.state != TaskState::Terminated {
            TaskSnapshotState::Terminating
        } else {
            match task.state {
                TaskState::Ready => TaskSnapshotState::Ready,
                TaskState::Running => TaskSnapshotState::Running,
                TaskState::Sleeping => TaskSnapshotState::Sleeping,
                TaskState::Terminated => TaskSnapshotState::Terminated,
                TaskState::Waiting
                | TaskState::WaitingInput
                | TaskState::WaitingIpc
                | TaskState::WaitingPipeRead
                | TaskState::WaitingPipeWrite
                | TaskState::WaitingAny
                | TaskState::WaitingPower
                | TaskState::Empty => TaskSnapshotState::Blocked,
            }
        };
        records[count] = TaskSnapshotRecord {
            process_id: task.process_id,
            owner_cpu: task.owner_cpu,
            user_mode: task.user_mode,
            state: public_state,
        };
        count += 1;
    }

    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    (records, count)
}

/// Privileged termination request used only by the kernel recovery console.
pub fn request_process_termination(process_id: ProcessId) -> Result<(), WaitError> {
    let _lock = crate::kernel_lock::acquire_if_needed().unwrap_or_else(|_| crate::halt());
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }

    let owner = {
        let state = unsafe { &mut *SCHEDULER.0.get() };
        match (0..state.task_count).find(|&slot| {
            let task = &state.tasks[slot];
            task.user_mode
                && task.process_id == process_id.as_raw()
                && task.state != TaskState::Empty
        }) {
            None => Err(WaitError::InvalidTaskId),
            Some(slot) if state.tasks[slot].state == TaskState::Terminated => Ok(None),
            Some(slot) => {
                state.tasks[slot].termination_requested = true;
                Ok(Some(state.tasks[slot].owner_cpu))
            }
        }
    };

    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }
    match owner {
        Ok(Some(owner)) => {
            if owner < crate::smp::MAX_CPUS && !crate::smp::cpu_failed(owner) {
                let _ = crate::smp::send_reschedule_ipi(owner);
            }
            Ok(())
        }
        Ok(None) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Returns (active, terminated, capacity) task counts from a stable snapshot.
pub fn task_counts() -> (usize, usize, usize) {
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }

    let state = unsafe { &*SCHEDULER.0.get() };
    let mut active = 0;
    let mut terminated = 0;
    for task in state.tasks.iter().take(state.task_count) {
        match task.state {
            TaskState::Empty => {}
            TaskState::Terminated => terminated += 1,
            TaskState::Ready
            | TaskState::Running
            | TaskState::Sleeping
            | TaskState::WaitingPower
            | TaskState::Waiting
            | TaskState::WaitingInput
            | TaskState::WaitingIpc
            | TaskState::WaitingPipeRead
            | TaskState::WaitingPipeWrite
            | TaskState::WaitingAny => {
                active += 1;
            }
        }
    }
    let capacity = state.task_count;

    if restore_interrupts {
        unsafe {
            asm!("sti", options(nostack));
        }
    }

    (active, terminated, capacity)
}

/// The selected kernel context returned to the IRQ assembly epilogue.
pub struct TaskSwitch {
    pub stack_pointer: *const u64,
    pub fx_state: *const FxState,
}

/// Saves the interrupted CPU/task context and schedules only tasks pinned to
/// this logical CPU. The caller holds the non-blocking IRQ acquisition of the
/// global kernel lock and maskable interrupts are disabled.
pub fn on_timer_interrupt(frame: *const u64, saved_fx_state: &FxState) -> TaskSwitch {
    let unchanged = || TaskSwitch {
        stack_pointer: frame,
        fx_state: saved_fx_state as *const FxState,
    };
    if frame.is_null() {
        return unchanged();
    }
    let cpu = current_cpu_index();
    if PREEMPTION_DISABLE_DEPTH[cpu].load(Ordering::Acquire) != 0 {
        return unchanged();
    }

    let state = unsafe { &mut *SCHEDULER.0.get() };
    if !state.active || state.task_count < 2 {
        return unchanged();
    }
    if !crate::smp::scheduler_online(cpu) {
        if cpu != 0 && crate::smp::scheduler_activation_pending() {
            state.idle_frames[cpu] = frame as usize;
            state.idle_fx_states[cpu] = *saved_fx_state;
            let _ = crate::smp::publish_scheduler_online();
        }
        return unchanged();
    }

    let _ = crate::smp::take_reschedule_pending();
    // A processor that halts after a fatal kernel exception can no longer
    // own any task pinned to it, including tasks that were ready or blocked.
    let mut failed_cpus = [false; crate::smp::MAX_CPUS];
    for failed_cpu in 1..crate::smp::MAX_CPUS {
        if crate::smp::cpu_failed(failed_cpu) {
            failed_cpus[failed_cpu] = true;
            state.current_tasks[failed_cpu] = MAX_TASKS;
            state.current_generations[failed_cpu] = 0;
            state.runnable_sets[failed_cpu] = 0;
        }
    }

    let mut failed_tasks = [None; MAX_TASKS];
    for slot in 0..state.task_count {
        let owner = state.tasks[slot].owner_cpu;
        if owner >= crate::smp::MAX_CPUS
            || !failed_cpus[owner]
            || state.tasks[slot].state == TaskState::Empty
        {
            continue;
        }

        failed_tasks[slot] = Some(TaskId {
            slot,
            generation: state.tasks[slot].generation,
        });
        state.tasks[slot].terminated_cleanup_done = false;
        if state.tasks[slot].state != TaskState::Terminated {
            state.tasks[slot].state = TaskState::Terminated;
            state.tasks[slot].exit_code = Some(-255);
            state.tasks[slot].waiting_for = None;
            // Keep any pipe waiter identity for safe process-context cleanup.
        }
    }

    for failed_id in failed_tasks.iter().flatten().copied() {
        for task in state.tasks.iter_mut().take(state.task_count) {
            if task.parent == Some(failed_id) {
                task.parent = None;
                task.completion_consumed = true;
            }
        }
    }
    for failed_id in failed_tasks.iter().flatten().copied() {
        let parent = state.tasks[failed_id.slot].parent;
        let parent_terminated = parent.is_none_or(|parent_id| {
            parent_id.slot >= state.task_count
                || state.tasks[parent_id.slot].generation != parent_id.generation
                || state.tasks[parent_id.slot].state == TaskState::Terminated
        });
        if parent_terminated {
            state.tasks[failed_id.slot].completion_consumed = true;
        }
    }

    // The target CPU alone publishes cancellation as terminal. The interrupt
    // path performs no allocation or resource release; the process-context
    // reaper handles cleanup after this CPU has switched away.
    let mut cancelled_tasks = [None; MAX_TASKS];
    for slot in 0..state.task_count {
        let task = &mut state.tasks[slot];
        if task.user_mode
            && task.owner_cpu == cpu
            && task.termination_requested
            && task.state != TaskState::Terminated
        {
            cancelled_tasks[slot] = Some(TaskId {
                slot,
                generation: task.generation,
            });
            task.state = TaskState::Terminated;
            task.exit_code = Some(-125);
            task.waiting_for = None;
            // Keep a blocked pipe identity for process-context waiter cleanup.
            task.terminated_cleanup_done = false;
            REAP_PENDING.store(true, Ordering::Release);
        }
    }

    // Match the normal parent-exit contract: children of a cancelled process
    // become detached and are reaped after their own owner CPUs switch away.
    for cancelled_id in cancelled_tasks.iter().flatten().copied() {
        for child_slot in 0..state.task_count {
            if state.tasks[child_slot].parent == Some(cancelled_id) {
                state.tasks[child_slot].parent = None;
                state.tasks[child_slot].completion_consumed = true;
                if state.tasks[child_slot].state == TaskState::Terminated {
                    REAP_PENDING.store(true, Ordering::Release);
                }
            }
        }
    }
    let current = state.current_tasks[cpu];
    if current < state.task_count
        && (state.current_generations[cpu] != state.tasks[current].generation
            || state.tasks[current].owner_cpu != cpu)
    {
        if cpu != 0 {
            crate::smp::mark_current_cpu_failed();
        }
        crate::halt();
    }
    if current < state.task_count {
        state.tasks[current].fx_state = *saved_fx_state;
        state.tasks[current].saved_stack_pointer = frame as usize;
    } else {
        state.idle_frames[cpu] = frame as usize;
        state.idle_fx_states[cpu] = *saved_fx_state;
    }

    if INPUT_PENDING.swap(false, Ordering::AcqRel) {
        wake_wait_any_tasks(state, WAIT_ANY_INPUT, None);
        for task in state.tasks.iter_mut().take(state.task_count) {
            if task.state == TaskState::WaitingInput
                && task
                    .input_wait_predicate
                    .is_some_and(|predicate| predicate(task.input_wait_context))
            {
                task.state = TaskState::Ready;
                task.input_wait_predicate = None;
                task.input_wait_context = 0;
                if task.owner_cpu != cpu {
                    let _ = crate::smp::send_reschedule_ipi(task.owner_cpu);
                }
            }
        }
    }

    if state.tasks.iter().take(state.task_count).any(|task| {
        task.state == TaskState::Terminated && task.user_mode && !task.terminated_cleanup_done
    }) {
        REAP_PENDING.store(true, Ordering::Release);
    }

    let now = clock::ticks();
    for task in state.tasks.iter_mut().take(state.task_count) {
        if matches!(task.state, TaskState::Sleeping | TaskState::WaitingPower)
            && now >= task.wake_at_tick
        {
            task.state = TaskState::Ready;
            if task.owner_cpu != cpu {
                let _ = crate::smp::send_reschedule_ipi(task.owner_cpu);
            }
        }
    }

    for waiter_index in 0..state.task_count {
        let Some(target) = state.tasks[waiter_index].waiting_for else {
            continue;
        };
        // A terminated task that is still the current task on this CPU is
        // leaving its stack in this very interrupt. Wake a same-CPU parent
        // now, rather than requiring an idle-frame round trip that the BSP
        // deliberately does not have.
        let target_is_current_terminated = target.slot == current
            && current < state.task_count
            && state.tasks[current].state == TaskState::Terminated
            && state.tasks[current].owner_cpu == cpu;
        let target_has_terminated = target.slot < state.task_count
            && state.tasks[target.slot].generation == target.generation
            && state.tasks[target.slot].state == TaskState::Terminated
            && (target_is_current_terminated
                || !state.current_tasks.contains(&target.slot)
                || crate::smp::cpu_failed(state.tasks[target.slot].owner_cpu));
        if target_has_terminated && state.tasks[waiter_index].state == TaskState::Waiting {
            state.tasks[waiter_index].state = TaskState::Ready;
            let owner = state.tasks[waiter_index].owner_cpu;
            #[cfg(feature = "smp-test-hooks")]
            if crate::smp::tlb_ack_timeout_test_requested() {
                crate::serial_write_raw(b"SHINU_TLB_TEST_WAKE cpu=");
                crate::serial_write_u64_raw(cpu as u64);
                crate::serial_write_raw(b" waiter=");
                crate::serial_write_u64_raw(waiter_index as u64);
                crate::serial_write_raw(b" target=");
                crate::serial_write_u64_raw(target.slot as u64);
                crate::serial_write_raw(b" owner=");
                crate::serial_write_u64_raw(owner as u64);
                crate::serial_write_raw(b"\r\n");
            }
            if owner != cpu {
                let _ = crate::smp::send_reschedule_ipi(owner);
            }
        }
    }

    if current < state.task_count && state.tasks[current].state == TaskState::Running {
        state.tasks[current].state = TaskState::Ready;
    }

    let runnable = refresh_runnable_set(state, cpu);
    let mut next = None;
    let start_offset = if current < state.task_count {
        (current + 1) % state.task_count
    } else {
        0
    };
    for offset in 0..state.task_count {
        let candidate = (start_offset + offset) % state.task_count;
        if runnable & (1u64 << candidate) != 0 {
            next = Some(candidate);
            break;
        }
    }

    let Some(next) = next else {
        if current < state.task_count && state.tasks[current].state == TaskState::Ready {
            state.tasks[current].state = TaskState::Running;
            state.runnable_sets[cpu] &= !(1u64 << current);
            return TaskSwitch {
                stack_pointer: frame,
                fx_state: core::ptr::addr_of!(state.tasks[current].fx_state),
            };
        }
        if cpu != 0 && state.idle_frames[cpu] != 0 {
            // A user CR3 must not remain loaded after the CPU stops owning its task.
            // Otherwise another CPU could reap the task and free page tables that
            // are still active on this idle processor.
            if paging::activate_root_physical(state.kernel_root_physical).is_err() {
                crate::smp::mark_current_cpu_failed();
                crate::halt();
            }
            state.current_tasks[cpu] = MAX_TASKS;
            state.current_generations[cpu] = 0;
            return TaskSwitch {
                stack_pointer: state.idle_frames[cpu] as *const u64,
                fx_state: core::ptr::addr_of!(state.idle_fx_states[cpu]),
            };
        }
        return unchanged();
    };

    if state.tasks[next].user_mode {
        if state.tasks[next].address_space.is_none() {
            if current < state.task_count && state.tasks[current].state == TaskState::Ready {
                state.tasks[current].state = TaskState::Running;
                state.runnable_sets[cpu] &= !(1u64 << current);
            }
            return unchanged();
        }
        let kernel_stack_top =
            state.tasks[next].stack.0.as_mut_ptr() as u64 + TASK_STACK_SIZE as u64;
        if !gdt::set_ring0_stack(kernel_stack_top) {
            if current < state.task_count && state.tasks[current].state == TaskState::Ready {
                state.tasks[current].state = TaskState::Running;
            }
            return unchanged();
        }
        if let Some(address_space) = state.tasks[next].address_space.as_ref() {
            address_space.activate();
        }
    } else if paging::activate_root_physical(state.kernel_root_physical).is_err() {
        if current < state.task_count && state.tasks[current].state == TaskState::Ready {
            state.tasks[current].state = TaskState::Running;
        }
        return unchanged();
    }

    #[cfg(feature = "smp-test-hooks")]
    if crate::smp::tlb_ack_timeout_test_requested()
        && current < state.task_count
        && state.tasks[current].state == TaskState::Terminated
    {
        crate::serial_write_raw(b"SHINU_TLB_TEST_SWITCH cpu=");
        crate::serial_write_u64_raw(cpu as u64);
        crate::serial_write_raw(b" current=");
        crate::serial_write_u64_raw(current as u64);
        crate::serial_write_raw(b" next=");
        crate::serial_write_u64_raw(next as u64);
        crate::serial_write_raw(b"\r\n");
    }
    state.tasks[next].state = TaskState::Running;
    state.runnable_sets[cpu] &= !(1u64 << next);
    if state.tasks[next].user_mode {
        USER_TASK_DISPATCHES[cpu].fetch_add(1, Ordering::AcqRel);
    }
    state.current_tasks[cpu] = next;
    state.current_generations[cpu] = state.tasks[next].generation;
    TaskSwitch {
        stack_pointer: state.tasks[next].saved_stack_pointer as *const u64,
        fx_state: core::ptr::addr_of!(state.tasks[next].fx_state),
    }
}

/// Number of ring-3 dispatches performed by the requested logical CPU.
pub fn user_execution_count(cpu: usize) -> u64 {
    USER_TASK_DISPATCHES
        .get(cpu)
        .map_or(0, |count| count.load(Ordering::Acquire))
}

/// Verifies preemption, progress by both workers, and a complete sleep/wakeup cycle.
pub fn self_test_passed() -> bool {
    WORKER_PROGRESS
        .iter()
        .all(|progress| progress.load(Ordering::Acquire) > 0)
        && WORKER_PROGRESS[1].load(Ordering::Acquire) >= 2
        && WORKER_SLEEP_ELAPSED.load(Ordering::Acquire) >= WORKER_SLEEP_TEST_TICKS
        && WORKER_PROGRESS
            .iter()
            .all(|progress| progress.load(Ordering::Acquire) >= 2)
        && WORKER_FX_FAILURES.load(Ordering::Acquire) == 0
}
