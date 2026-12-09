use crate::{clock, fpu::FxState, gdt, memory, paging};

use core::{
    arch::asm,
    cell::UnsafeCell,
    mem::size_of,
    ptr::NonNull,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};

const MAX_TASKS: usize = 8;
const WORKER_TASKS: usize = 2;
const TASK_STACK_SIZE: usize = 16 * 1024;
const SAVED_FRAME_WORDS: usize = 22;
const KERNEL_CODE_SELECTOR: u64 = 0x08;
const KERNEL_DATA_SELECTOR: u64 = 0x10;
const INITIAL_RFLAGS: u64 = (1 << 9) | (1 << 1);
const WORKER_SLEEP_TEST_TICKS: u64 = 3;
const USER_CODE_BASE: u64 = 0x0040_0000;
const USER_STACK_BASE: u64 = 0x0000_7FFF_FFFF_E000;
const USER_STACK_TOP: u64 = USER_STACK_BASE + memory::PAGE_SIZE;

pub type ThreadEntry = extern "C" fn(usize);

#[repr(C, align(16))]
struct ThreadStack([u8; TASK_STACK_SIZE]);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TaskState {
    Empty,
    Ready,
    Running,
    Sleeping,
    Waiting,
    Terminated,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TaskId {
    slot: usize,
    generation: u64,
}

impl TaskId {
    pub const fn slot(self) -> usize {
        self.slot
    }

    pub const fn generation(self) -> u64 {
        self.generation
    }
}


struct UserPage(NonNull<u8>);

impl UserPage {
    fn allocate() -> Option<Self> {
        memory::allocate_zeroed_page().map(Self)
    }

    fn physical_address(&self) -> Option<u64> {
        (self.0.as_ptr() as u64).checked_sub(memory::hhdm_offset())
    }
}

impl Drop for UserPage {
    fn drop(&mut self) {
        unsafe {
            let _ = memory::free_page(self.0);
        }
    }
}

struct Task {
    stack: ThreadStack,
    fx_state: FxState,
    saved_stack_pointer: usize,
    wake_at_tick: u64,
    generation: u64,
    waiting_for: Option<TaskId>,
    address_space: Option<paging::AddressSpace>,
    user_pages: [Option<UserPage>; 2],
    user_mode: bool,
    exit_code: Option<i64>,
    state: TaskState,
}

impl Task {
    const fn new() -> Self {
        Self {
            stack: ThreadStack([0; TASK_STACK_SIZE]),
            fx_state: FxState::initial(),
            saved_stack_pointer: 0,
            wake_at_tick: 0,
            generation: 0,
            waiting_for: None,
            address_space: None,
            user_pages: [None, None],
            user_mode: false,
            exit_code: None,
            state: TaskState::Empty,
        }
    }
}

struct SchedulerState {
    initialized: bool,
    active: bool,
    current_task: usize,
    task_count: usize,
    kernel_root_physical: u64,
    tasks: [Task; MAX_TASKS],
}

impl SchedulerState {
    const fn new() -> Self {
        Self {
            initialized: false,
            active: false,
            current_task: 0,
            task_count: 0,
            kernel_root_physical: 0,
            tasks: [
                Task::new(),
                Task::new(),
                Task::new(),
                Task::new(),
                Task::new(),
                Task::new(),
                Task::new(),
                Task::new(),
            ],
        }
    }
}

struct SchedulerCell(UnsafeCell<SchedulerState>);

// SAFETY: Shinu currently runs on one CPU. Bootstrap and runtime task-table
// operations disable local interrupts, and timer scheduling runs through an
// interrupt gate with IF cleared. SMP synchronization is not implemented yet.
unsafe impl Sync for SchedulerCell {}

static SCHEDULER: SchedulerCell = SchedulerCell(UnsafeCell::new(SchedulerState::new()));
static WORKER_PROGRESS: [AtomicU64; WORKER_TASKS] =
    [const { AtomicU64::new(0) }; WORKER_TASKS];
static WORKER_SLEEP_ELAPSED: AtomicU64 = AtomicU64::new(0);
static WORKER_FX_FAILURES: AtomicU64 = AtomicU64::new(0);
static PREEMPTION_DISABLE_DEPTH: AtomicUsize = AtomicUsize::new(0);

/// Prevents the single-CPU scheduler from switching tasks while a short,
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
        PREEMPTION_DISABLE_DEPTH.fetch_add(1, Ordering::AcqRel);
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
        let previous = PREEMPTION_DISABLE_DEPTH.fetch_sub(1, Ordering::AcqRel);
        if previous == 0 {
            // Recover from a corrupted nesting count without wrapping to usize::MAX.
            PREEMPTION_DISABLE_DEPTH.store(0, Ordering::Release);
        }
        if restore_interrupts {
            unsafe {
                asm!("sti", options(nomem, nostack));
            }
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
    SchedulerInactive,
    InvalidUserProgram,
    UserProgramTooLarge,
    OutOfMemory,
    AddressSpaceCreationFailed,
    Paging(paging::PagingError),
}



#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitError {
    InterruptsDisabled,
    SchedulerInactive,
    InvalidCurrentTask,
    InvalidTaskId,
    SelfWait,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SleepError {
    InterruptsDisabled,
    SchedulerInactive,
    InvalidCurrentTask,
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

fn prepare_task(task: &mut Task, entry: ThreadEntry, argument: usize) -> bool {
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
        frame.add(17).write(thread_trampoline as *const () as usize as u64); // RIP
        frame.add(18).write(KERNEL_CODE_SELECTOR); // CS
        frame.add(19).write(INITIAL_RFLAGS); // RFLAGS
        frame.add(20).write(initial_stack_pointer as u64); // RSP
        frame.add(21).write(KERNEL_DATA_SELECTOR); // SS

        (initial_stack_pointer as *mut u64)
            .write(thread_returned as *const () as usize as u64);
    }

    task.fx_state = FxState::initial();
    task.saved_stack_pointer = frame_address;
    task.wake_at_tick = 0;
    task.waiting_for = None;
    task.user_mode = false;
    task.exit_code = None;
    task.state = TaskState::Ready;
    true
}

/// Builds an interrupt frame that returns directly to a ring-3 entry point.
fn prepare_user_task(task: &mut Task) -> bool {
    let stack_start = task.stack.0.as_mut_ptr() as usize;
    let Some(stack_end) = stack_start.checked_add(TASK_STACK_SIZE) else {
        return false;
    };
    let aligned_end = stack_end & !0xF;
    let Some(frame_address) =
        aligned_end.checked_sub(SAVED_FRAME_WORDS * size_of::<u64>())
    else {
        return false;
    };
    if frame_address < stack_start || frame_address & 0xF != 0 {
        return false;
    }

    // This is the same normalized frame consumed by shinu_irq_common:
    // r15..rax, vector, error code, RIP, CS, RFLAGS, user RSP, user SS.
    unsafe {
        let frame = frame_address as *mut u64;
        for index in 0..SAVED_FRAME_WORDS {
            frame.add(index).write(0);
        }
        frame.add(17).write(USER_CODE_BASE);
        frame.add(18).write(gdt::USER_CODE_SELECTOR);
        frame.add(19).write(INITIAL_RFLAGS);
        frame.add(20).write(USER_STACK_TOP);
        frame.add(21).write(gdt::USER_DATA_SELECTOR);
    }

    task.fx_state = FxState::initial();
    task.saved_stack_pointer = frame_address;
    task.wake_at_tick = 0;
    task.waiting_for = None;
    task.user_mode = true;
    task.exit_code = None;
    task.state = TaskState::Ready;
    true
}

fn release_user_resources(task: &mut Task) {
    // Drop page tables before returning the user frames to the physical allocator.
    drop(task.address_space.take());
    drop(task.user_pages[0].take());
    drop(task.user_pages[1].take());
    task.user_mode = false;
    task.exit_code = None;
}

fn find_available_task_slot(state: &SchedulerState) -> Option<usize> {
    (1..state.task_count).find(|&slot| {
        if slot == state.current_task {
            return false;
        }

        let task = &state.tasks[slot];
        match task.state {
            TaskState::Empty => true,
            TaskState::Terminated => {
                let task_id = TaskId {
                    slot,
                    generation: task.generation,
                };
                !state
                    .tasks
                    .iter()
                    .take(state.task_count)
                    .any(|waiter| waiter.waiting_for == Some(task_id))
            }
            _ => false,
        }
    })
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
    unsafe {
        asm!("cli", options(nostack));
    }

    {
        let state = unsafe { &mut *SCHEDULER.0.get() };
        let current = state.current_task;
        if state.initialized && current < state.task_count {
            state.tasks[current].waiting_for = None;
            state.tasks[current].exit_code = Some(exit_code);
            state.tasks[current].state = TaskState::Terminated;
        }
    }

    // The timer interrupt moves execution to another runnable thread. If none
    // exists yet, this terminated context remains parked until one is ready.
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
        WORKER_SLEEP_ELAPSED.store(
            clock::ticks().saturating_sub(start_tick),
            Ordering::Release,
        );
    }

    loop {
        progress.fetch_add(1, Ordering::Relaxed);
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

        let current = state.current_task;
        if current >= state.task_count || state.tasks[current].state != TaskState::Running {
            unsafe {
                asm!("sti", options(nostack));
            }
            return Err(SleepError::InvalidCurrentTask);
        }

        state.tasks[current].wake_at_tick = clock::ticks().saturating_add(ticks);
        state.tasks[current].state = TaskState::Sleeping;
        current
    };

    // Keep the state check and the STI; HLT pair atomic with respect to IRQs:
    // this prevents a timer tick from being lost between checking and sleeping.
    loop {
        unsafe {
            asm!("cli", options(nostack));
        }

        let is_running = {
            let state = unsafe { &*SCHEDULER.0.get() };
            state.current_task == current && state.tasks[current].state == TaskState::Running
        };

        if is_running {
            unsafe {
                asm!("sti", options(nostack));
            }
            return Ok(());
        }

        unsafe {
            asm!("sti", "hlt", options(nostack));
        }
    }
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

    let kernel_root_physical =
        paging::current_root_physical().map_err(SchedulerError::Paging)?;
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
    state.current_task = 0;
    state.task_count = MAX_TASKS;
    state.kernel_root_physical = kernel_root_physical;
    state.active = false;
    state.initialized = true;

    Ok(())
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

    state.active = true;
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
                            release_user_resources(task);
                            if prepare_task(task, entry, argument) {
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

/// Creates an isolated single-page user program with a private writable stack.
///
/// The code page is user-readable/executable and read-only; the stack page is
/// user-readable/writable and NX. Both frames are reclaimed when the terminated
/// task slot is safely reused.
pub fn spawn_user(program: &[u8]) -> Result<TaskId, SchedulerError> {
    if program.is_empty() {
        return Err(SchedulerError::InvalidUserProgram);
    }
    if program.len() > memory::PAGE_SIZE as usize {
        return Err(SchedulerError::UserProgramTooLarge);
    }

    let mut address_space =
        paging::AddressSpace::new().map_err(SchedulerError::Paging)?;
    let code_page = UserPage::allocate().ok_or(SchedulerError::OutOfMemory)?;
    let stack_page = UserPage::allocate().ok_or(SchedulerError::OutOfMemory)?;

    unsafe {
        core::ptr::copy_nonoverlapping(
            program.as_ptr(),
            code_page.0.as_ptr(),
            program.len(),
        );
    }

    let code_physical = code_page
        .physical_address()
        .ok_or(SchedulerError::AddressSpaceCreationFailed)?;
    let stack_physical = stack_page
        .physical_address()
        .ok_or(SchedulerError::AddressSpaceCreationFailed)?;
    address_space
        .map_user_code_page(USER_CODE_BASE, code_physical)
        .map_err(SchedulerError::Paging)?;
    address_space
        .map_user_page(USER_STACK_BASE, stack_physical)
        .map_err(SchedulerError::Paging)?;

    let mut address_space = Some(address_space);
    let mut code_page = Some(code_page);
    let mut stack_page = Some(stack_page);

    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }

    let result = {
        let state = unsafe { &mut *SCHEDULER.0.get() };
        if !state.initialized {
            Err(SchedulerError::NotInitialized)
        } else if !state.active {
            Err(SchedulerError::SchedulerInactive)
        } else {
            match find_available_task_slot(state) {
                None => Err(SchedulerError::TaskCapacityReached),
                Some(slot) => {
                    let task = &mut state.tasks[slot];
                    match task.generation.checked_add(1) {
                        None => Err(SchedulerError::TaskGenerationExhausted),
                        Some(generation) => {
                            release_user_resources(task);
                            if prepare_user_task(task) {
                                task.address_space = address_space.take();
                                task.user_pages = [code_page.take(), stack_page.take()];
                                task.user_mode = true;
                                task.exit_code = None;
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

    // Unused local resources are automatically dropped on every error path.
    result
}

/// Blocks the current thread until the exact task generation has terminated.
///
/// Multiple threads may wait for one task. Its slot cannot be reused until every
/// waiter has resumed and cleared its wait reference.
pub fn wait_for(task_id: TaskId) -> Result<(), WaitError> {
    if interrupts_are_disabled() {
        return Err(WaitError::InterruptsDisabled);
    }

    unsafe {
        asm!("cli", options(nostack));
    }

    let setup = {
        let state = unsafe { &mut *SCHEDULER.0.get() };
        let current = state.current_task;

        if !state.active {
            Err(WaitError::SchedulerInactive)
        } else if current >= state.task_count
            || state.tasks[current].state != TaskState::Running
        {
            Err(WaitError::InvalidCurrentTask)
        } else if task_id.slot >= state.task_count
            || state.tasks[task_id.slot].generation != task_id.generation
            || state.tasks[task_id.slot].state == TaskState::Empty
        {
            Err(WaitError::InvalidTaskId)
        } else if task_id.slot == current {
            Err(WaitError::SelfWait)
        } else if state.tasks[task_id.slot].state == TaskState::Terminated {
            Ok(None)
        } else {
            state.tasks[current].waiting_for = Some(task_id);
            state.tasks[current].state = TaskState::Waiting;
            Ok(Some(current))
        }
    };

    let current = match setup {
        Err(error) => {
            unsafe {
                asm!("sti", options(nostack));
            }
            return Err(error);
        }
        Ok(None) => {
            unsafe {
                asm!("sti", options(nostack));
            }
            return Ok(());
        }
        Ok(Some(current)) => current,
    };

    loop {
        unsafe {
            asm!("cli", options(nostack));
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

        let current_is_running = state.current_task == current
            && state.tasks[current].state == TaskState::Running;
        let target_has_terminated = state.tasks[task_id.slot].state == TaskState::Terminated;

        if current_is_running && target_has_terminated {
            state.tasks[current].waiting_for = None;
            unsafe {
                asm!("sti", options(nostack));
            }
            return Ok(());
        }

        if current_is_running {
            state.tasks[current].state = TaskState::Waiting;
        }

        // The timer wakes this thread after observing the target's matching
        // generation in Terminated state. STI;HLT avoids a lost wakeup.
        unsafe {
            asm!("sti", "hlt", options(nostack));
        }
    }
}

/// Returns true only while this exact task generation is terminated.
/// A stale ID becomes false if its slot has since been reused.
pub fn task_exit_code(task_id: TaskId) -> Option<i64> {
    let restore_interrupts = !interrupts_are_disabled();
    unsafe {
        asm!("cli", options(nostack));
    }

    let state = unsafe { &*SCHEDULER.0.get() };
    let result = if task_id.slot < state.task_count
        && state.tasks[task_id.slot].generation == task_id.generation
        && state.tasks[task_id.slot].state == TaskState::Terminated
    {
        state.tasks[task_id.slot].exit_code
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
            TaskState::Ready | TaskState::Running | TaskState::Sleeping | TaskState::Waiting => {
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

/// Saves the interrupted task's FPU state, chooses the next ready thread, and
/// returns matching stack/FPU contexts. Runs only with maskable IRQs disabled.
pub fn on_timer_interrupt(frame: *const u64, saved_fx_state: &FxState) -> TaskSwitch {
    let unchanged = || TaskSwitch {
        stack_pointer: frame,
        fx_state: saved_fx_state as *const FxState,
    };
    if frame.is_null() || PREEMPTION_DISABLE_DEPTH.load(Ordering::Acquire) != 0 {
        return unchanged();
    }

    let state = unsafe { &mut *SCHEDULER.0.get() };
    if !state.active || state.task_count < 2 {
        return unchanged();
    }

    let current = state.current_task;
    if current >= state.task_count {
        return unchanged();
    }

    state.tasks[current].fx_state = *saved_fx_state;

    let now = clock::ticks();
    for task in state.tasks.iter_mut().take(state.task_count) {
        if task.state == TaskState::Sleeping && now >= task.wake_at_tick {
            task.state = TaskState::Ready;
        }
    }

    for waiter_index in 0..state.task_count {
        let Some(target) = state.tasks[waiter_index].waiting_for else {
            continue;
        };

        let target_has_terminated = target.slot < state.task_count
            && state.tasks[target.slot].generation == target.generation
            && state.tasks[target.slot].state == TaskState::Terminated;

        if target_has_terminated && state.tasks[waiter_index].state == TaskState::Waiting {
            state.tasks[waiter_index].state = TaskState::Ready;
        }
    }

    state.tasks[current].saved_stack_pointer = frame as usize;
    if state.tasks[current].state == TaskState::Running {
        state.tasks[current].state = TaskState::Ready;
    }

    let mut next = None;
    for offset in 1..=state.task_count {
        let candidate = (current + offset) % state.task_count;
        let task = &state.tasks[candidate];
        if task.state == TaskState::Ready && task.saved_stack_pointer != 0 {
            next = Some(candidate);
            break;
        }
    }

    let Some(next) = next else {
        // No other thread is runnable. If the interrupted thread was running,
        // keep it Running rather than leaving the current task marked Ready.
        if state.tasks[current].state == TaskState::Ready {
            state.tasks[current].state = TaskState::Running;
        }
        // A sleeping current thread remains asleep and retries STI; HLT.
        return TaskSwitch {
            stack_pointer: frame,
            fx_state: core::ptr::addr_of!(state.tasks[current].fx_state),
        };
    };

    if state.tasks[next].user_mode {
        if state.tasks[next].address_space.is_none() {
            if state.tasks[current].state == TaskState::Ready {
                state.tasks[current].state = TaskState::Running;
            }
            return unchanged();
        }

        let kernel_stack_top =
            state.tasks[next].stack.0.as_mut_ptr() as u64 + TASK_STACK_SIZE as u64;
        if !gdt::set_ring0_stack(kernel_stack_top) {
            if state.tasks[current].state == TaskState::Ready {
                state.tasks[current].state = TaskState::Running;
            }
            return unchanged();
        }
        if let Some(address_space) = state.tasks[next].address_space.as_ref() {
            address_space.activate();
        }
    } else if paging::activate_root_physical(state.kernel_root_physical).is_err() {
        if state.tasks[current].state == TaskState::Ready {
            state.tasks[current].state = TaskState::Running;
        }
        return unchanged();
    }

    state.tasks[next].state = TaskState::Running;
    state.current_task = next;
    TaskSwitch {
        stack_pointer: state.tasks[next].saved_stack_pointer as *const u64,
        fx_state: core::ptr::addr_of!(state.tasks[next].fx_state),
    }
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
