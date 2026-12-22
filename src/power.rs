use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, AtomicUsize, Ordering};

use crate::{clock, scheduler, smp};

const STATE_IDLE: u8 = 0;
const STATE_RESERVED: u8 = 1;
const STATE_QUEUED: u8 = 2;
const STATE_RUNNING: u8 = 3;
const STATE_COMPLETING: u8 = 4;
#[cfg(feature = "smp-test-hooks")]
const STATE_HANDOFF_SUPPRESSED: u8 = 5;
const STATE_FIRMWARE_ENTERED: u8 = 6;
const STATE_FATAL: u8 = 7;

const ACTION_REBOOT: u8 = 1;
const ACTION_POWEROFF: u8 = 2;

const LOCK_TIMEOUT_TICKS: u64 = 200;
const WORKER_HANDOFF_TICKS: u64 = 500;
const STORAGE_TIMEOUT_TICKS: u64 = 500;
const AP_QUIESCENCE_TIMEOUT_TICKS: u64 = 300;
const AP_RELEASE_TIMEOUT_TICKS: u64 = 300;
#[cfg(feature = "smp-test-hooks")]
const AP_SAFE_POINT_TEST_TIMEOUT_TICKS: u64 = 1_000;
#[cfg(feature = "smp-test-hooks")]
const AP_LOCK_TEST_HOLD_TIMEOUT_TICKS: u64 = AP_SAFE_POINT_TEST_TIMEOUT_TICKS * 4;
const RESULT_POLL_TICKS: u64 = 10;
const RESULT_HANDOFF_TIMEOUT_TICKS: u64 = 10_000;
const RESULT_PENDING: i64 = i64::MIN;

static STATE: AtomicU8 = AtomicU8::new(STATE_IDLE);
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
static REQUEST_GENERATION: AtomicU64 = AtomicU64::new(0);
static REQUEST_ACTION: AtomicU8 = AtomicU8::new(0);
static REQUESTER_SLOT: AtomicUsize = AtomicUsize::new(usize::MAX);
static REQUESTER_GENERATION: AtomicU64 = AtomicU64::new(0);
static REQUESTER_IS_USER: AtomicBool = AtomicBool::new(false);
static REQUESTER_WAITABLE: AtomicBool = AtomicBool::new(false);
static REQUEST_DEADLINE_TICKS: AtomicU64 = AtomicU64::new(0);
static RESULT_GENERATION: AtomicU64 = AtomicU64::new(0);
static RESULT_CODE: AtomicI64 = AtomicI64::new(RESULT_PENDING);
static ADMISSION_CLOSED: AtomicBool = AtomicBool::new(false);
static WORKER_READY: AtomicBool = AtomicBool::new(false);
static WORKER_SLOT: AtomicUsize = AtomicUsize::new(usize::MAX);
static WORKER_GENERATION: AtomicU64 = AtomicU64::new(0);
static FIRMWARE_RUNTIME_GATE: AtomicBool = AtomicBool::new(false);

#[cfg(feature = "smp-test-hooks")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum PowerTestFault {
    WorkerUnavailable = 1,
    WorkerHandoffTimeout = 2,
    LockTimeout = 3,
    StorageUnavailable = 4,
    FlushUnsupported = 5,
    FlushFailed = 6,
    DirtyGenerationMismatch = 7,
    OtherUserProcessesActive = 8,
    ApQuiescenceTimeout = 9,
    ApReleaseTimeout = 10,
    UnsupportedFirmware = 11,
    DuplicateRequest = 12,
    ResetSystemReturns = 13,
    VfsLockTimeout = 14,
    BlockLockTimeout = 15,
    FlushTimeout = 16,
    WorkerResultTimeout = 17,
    ApLockSafePoint = 18,
    ApNestedInterruptSafePoint = 19,
}

#[cfg(feature = "smp-test-hooks")]
#[derive(Clone, Copy)]
enum ApSafePointTest {
    LockHeld,
    NestedInterrupt,
}

#[cfg(feature = "smp-test-hooks")]
static POWER_TEST_FAULT: AtomicU8 = AtomicU8::new(0);
#[cfg(feature = "smp-test-hooks")]
static FLUSH_FAILED_ARMED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static FLUSH_TIMEOUT_ARMED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static AP_ACK_TIMEOUT_ARMED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static AP_ACK_SUPPRESSED_CPU: AtomicUsize = AtomicUsize::new(usize::MAX);
#[cfg(feature = "smp-test-hooks")]
static AP_RELEASE_TIMEOUT_ARMED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static AP_LOCK_TEST_ARMED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static AP_LOCK_TEST_READY: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static AP_LOCK_TEST_IPI_SEEN: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static AP_LOCK_TEST_DEFERRED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static AP_LOCK_TEST_RELEASE: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static AP_LOCK_TEST_FAILED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static AP_LOCK_TEST_ERROR: AtomicU8 = AtomicU8::new(0);
#[cfg(feature = "smp-test-hooks")]
static AP_LOCK_TEST_OWNER: AtomicUsize = AtomicUsize::new(usize::MAX);
#[cfg(feature = "smp-test-hooks")]
static AP_LOCK_TEST_CPU: AtomicUsize = AtomicUsize::new(usize::MAX);
#[cfg(feature = "smp-test-hooks")]
static AP_LOCK_TEST_INTERRUPT_CONTEXT: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static AP_LOCK_TEST_TASK_SLOT: AtomicUsize = AtomicUsize::new(usize::MAX);
#[cfg(feature = "smp-test-hooks")]
static AP_LOCK_TEST_TASK_GENERATION: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "smp-test-hooks")]
static AP_NESTED_TEST_ARMED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static AP_NESTED_TEST_READY: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static AP_NESTED_TEST_IPI_SEEN: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static AP_NESTED_TEST_DEFERRED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static AP_NESTED_TEST_RELEASE: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static AP_NESTED_TEST_FAILED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static AP_NESTED_TEST_TASK_SLOT: AtomicUsize = AtomicUsize::new(usize::MAX);
#[cfg(feature = "smp-test-hooks")]
static AP_NESTED_TEST_TASK_GENERATION: AtomicU64 = AtomicU64::new(0);

#[cfg(feature = "smp-test-hooks")]
pub fn set_test_fault(fault: PowerTestFault) {
    POWER_TEST_FAULT.store(fault as u8, Ordering::Release);
    FLUSH_FAILED_ARMED.store(false, Ordering::Release);
    FLUSH_TIMEOUT_ARMED.store(false, Ordering::Release);
    AP_ACK_TIMEOUT_ARMED.store(false, Ordering::Release);
    AP_ACK_SUPPRESSED_CPU.store(usize::MAX, Ordering::Release);
    AP_RELEASE_TIMEOUT_ARMED.store(false, Ordering::Release);
    AP_LOCK_TEST_ARMED.store(false, Ordering::Release);
    AP_LOCK_TEST_READY.store(false, Ordering::Release);
    AP_LOCK_TEST_IPI_SEEN.store(false, Ordering::Release);
    AP_LOCK_TEST_DEFERRED.store(false, Ordering::Release);
    AP_LOCK_TEST_RELEASE.store(false, Ordering::Release);
    AP_LOCK_TEST_FAILED.store(false, Ordering::Release);
    AP_LOCK_TEST_ERROR.store(0, Ordering::Release);
    AP_LOCK_TEST_OWNER.store(usize::MAX, Ordering::Release);
    AP_LOCK_TEST_CPU.store(usize::MAX, Ordering::Release);
    AP_LOCK_TEST_INTERRUPT_CONTEXT.store(false, Ordering::Release);
    AP_LOCK_TEST_TASK_SLOT.store(usize::MAX, Ordering::Release);
    AP_LOCK_TEST_TASK_GENERATION.store(0, Ordering::Release);
    AP_NESTED_TEST_ARMED.store(false, Ordering::Release);
    AP_NESTED_TEST_READY.store(false, Ordering::Release);
    AP_NESTED_TEST_IPI_SEEN.store(false, Ordering::Release);
    AP_NESTED_TEST_DEFERRED.store(false, Ordering::Release);
    AP_NESTED_TEST_RELEASE.store(false, Ordering::Release);
    AP_NESTED_TEST_FAILED.store(false, Ordering::Release);
    AP_NESTED_TEST_TASK_SLOT.store(usize::MAX, Ordering::Release);
    AP_NESTED_TEST_TASK_GENERATION.store(0, Ordering::Release);
}

#[cfg(feature = "smp-test-hooks")]
pub(crate) fn take_test_fault(fault: PowerTestFault) -> bool {
    POWER_TEST_FAULT
        .compare_exchange(fault as u8, 0, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

#[cfg(feature = "smp-test-hooks")]
pub(crate) fn fail_flush_for_test() -> bool {
    FLUSH_FAILED_ARMED.swap(false, Ordering::AcqRel)
}

#[cfg(feature = "smp-test-hooks")]
pub(crate) fn force_flush_completion_timeout_for_test() -> bool {
    FLUSH_TIMEOUT_ARMED.swap(false, Ordering::AcqRel)
}

#[cfg(feature = "smp-test-hooks")]
pub(crate) fn suppress_ap_ack_for_test(cpu_index: usize) -> bool {
    if !AP_ACK_TIMEOUT_ARMED.load(Ordering::Acquire) {
        return false;
    }
    match AP_ACK_SUPPRESSED_CPU.compare_exchange(
        usize::MAX,
        cpu_index,
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        Ok(_) => true,
        Err(suppressed_cpu) => suppressed_cpu == cpu_index,
    }
}

#[cfg(feature = "smp-test-hooks")]
pub(crate) fn suppress_ap_release_ack_for_test() -> bool {
    AP_RELEASE_TIMEOUT_ARMED.swap(false, Ordering::AcqRel)
}

#[cfg(feature = "smp-test-hooks")]
pub(crate) fn clear_ap_ack_test() {
    AP_ACK_TIMEOUT_ARMED.store(false, Ordering::Release);
    AP_ACK_SUPPRESSED_CPU.store(usize::MAX, Ordering::Release);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i64)]
pub enum PowerError {
    UnsupportedFirmware = -95,
    Unauthorized = -13,
    RequestAlreadyActive = -16,
    OtherUserProcessesActive = -17,
    WorkerUnavailable = -19,
    WorkerHandoffTimeout = -110,
    LockTimeout = -116,
    VfsLockTimeout = -117,
    BlockLockTimeout = -118,
    StorageUnavailable = -19_001,
    FlushUnsupported = -95_001,
    FlushFailed = -5,
    FlushTimeout = -110_003,
    DirtyGenerationMismatch = -5_001,
    ApQuiescenceTimeout = -110_001,
    ApReleaseFatal = -110_002,
    SchedulerUnavailable = -11_001,
}

impl PowerError {
    pub fn message(self) -> &'static [u8] {
        match self {
            Self::UnsupportedFirmware => b"UEFI ResetSystem is unavailable on this boot path.",
            Self::Unauthorized => {
                b"Permission denied: only the initial interactive shell may request system power."
            }
            Self::RequestAlreadyActive => b"Another power transition request is already active.",
            Self::OtherUserProcessesActive => {
                b"Power transition refused: other user processes are still active."
            }
            Self::WorkerUnavailable => b"The BSP firmware worker is unavailable.",
            Self::WorkerHandoffTimeout => {
                b"The BSP firmware worker did not accept the request before its deadline."
            }
            Self::LockTimeout => b"Timed out acquiring the kernel serialization lock.",
            Self::VfsLockTimeout => b"Timed out acquiring the VFS synchronization lock.",
            Self::BlockLockTimeout => b"Timed out acquiring the block-device lock.",
            Self::StorageUnavailable => b"Storage synchronization is unavailable.",
            Self::FlushUnsupported => {
                b"The writable root device does not support a required durability flush."
            }
            Self::FlushFailed => b"The storage durability flush failed.",
            Self::FlushTimeout => {
                b"The storage device did not complete its durability flush before the deadline."
            }
            Self::DirtyGenerationMismatch => {
                b"Storage write generation changed or remains unflushed after synchronization."
            }
            Self::ApQuiescenceTimeout => {
                b"An online AP did not acknowledge the power-transition quiescence request."
            }
            Self::ApReleaseFatal => {
                b"Fatal: an AP did not confirm restoration after power-transition cancellation."
            }
            Self::SchedulerUnavailable => {
                b"The scheduler could not park the power-transition requester."
            }
        }
    }

    fn from_code(code: i64) -> Self {
        match code {
            -95 => Self::UnsupportedFirmware,
            -13 => Self::Unauthorized,
            -16 => Self::RequestAlreadyActive,
            -17 => Self::OtherUserProcessesActive,
            -19 => Self::WorkerUnavailable,
            -110 => Self::WorkerHandoffTimeout,
            -116 => Self::LockTimeout,
            -117 => Self::VfsLockTimeout,
            -118 => Self::BlockLockTimeout,
            -19_001 => Self::StorageUnavailable,
            -95_001 => Self::FlushUnsupported,
            -5 => Self::FlushFailed,
            -110_003 => Self::FlushTimeout,
            -5_001 => Self::DirtyGenerationMismatch,
            -110_001 => Self::ApQuiescenceTimeout,
            -110_002 => Self::ApReleaseFatal,
            _ => Self::SchedulerUnavailable,
        }
    }
}

#[derive(Clone, Copy)]
enum Action {
    Reboot,
    Poweroff,
}

impl Action {
    const fn raw(self) -> u8 {
        match self {
            Self::Reboot => ACTION_REBOOT,
            Self::Poweroff => ACTION_POWEROFF,
        }
    }

    const fn reset_type(self) -> u32 {
        match self {
            Self::Reboot => 0,   // EfiResetCold
            Self::Poweroff => 2, // EfiResetShutdown
        }
    }

    fn from_raw(raw: u8) -> Option<Self> {
        match raw {
            ACTION_REBOOT => Some(Self::Reboot),
            ACTION_POWEROFF => Some(Self::Poweroff),
            _ => None,
        }
    }
}

/// Process creation and user-originated mutations consult this single admission gate.
pub fn process_launch_allowed() -> bool {
    !ADMISSION_CLOSED.load(Ordering::Acquire)
}

pub fn storage_mutations_allowed() -> bool {
    !ADMISSION_CLOSED.load(Ordering::Acquire)
}

/// Creates the permanent firmware worker. Kernel threads are explicitly pinned to BSP CPU 0.
pub fn initialize_worker() -> Result<(), PowerError> {
    if WORKER_READY.load(Ordering::Acquire) {
        return Err(PowerError::WorkerUnavailable);
    }
    let task = scheduler::spawn(firmware_worker, 0).map_err(|_| PowerError::WorkerUnavailable)?;
    WORKER_SLOT.store(task.slot(), Ordering::Relaxed);
    WORKER_GENERATION.store(task.generation(), Ordering::Release);
    WORKER_READY.store(true, Ordering::Release);
    crate::serial_write(b"SHINU_POWER_WORKER_BSP_PINNED=1\r\n");
    Ok(())
}

/// Starts AP-pinned kernel probes used only by the QEMU SMP safe-point tests.
#[cfg(feature = "smp-test-hooks")]
pub fn initialize_test_ap_tasks() -> Result<(), PowerError> {
    match POWER_TEST_FAULT.load(Ordering::Acquire) {
        fault if fault == PowerTestFault::ApLockSafePoint as u8 => {
            if !smp::scheduler_online(2) {
                return Err(PowerError::SchedulerUnavailable);
            }
            let task = scheduler::spawn_test_task_on_cpu(ap_lock_safe_point_test_task, 0, 2)
                .map_err(|_| PowerError::SchedulerUnavailable)?;
            AP_LOCK_TEST_TASK_SLOT.store(task.slot(), Ordering::Relaxed);
            AP_LOCK_TEST_TASK_GENERATION.store(task.generation(), Ordering::Release);
        }
        fault if fault == PowerTestFault::ApNestedInterruptSafePoint as u8 => {
            if !smp::scheduler_online(3) {
                return Err(PowerError::SchedulerUnavailable);
            }
            let task = scheduler::spawn_test_task_on_cpu(ap_nested_interrupt_test_task, 0, 3)
                .map_err(|_| PowerError::SchedulerUnavailable)?;
            AP_NESTED_TEST_TASK_SLOT.store(task.slot(), Ordering::Relaxed);
            AP_NESTED_TEST_TASK_GENERATION.store(task.generation(), Ordering::Release);
        }
        _ => return Ok(()),
    }
    crate::serial_write(b"SHINU_POWER_AP_SAFE_POINT_TEST_TASKS_READY=1\r\n");
    Ok(())
}

#[cfg(feature = "smp-test-hooks")]
extern "C" fn ap_lock_safe_point_test_task(_argument: usize) {
    loop {
        if !AP_LOCK_TEST_ARMED.load(Ordering::Acquire) {
            scheduler::sleep_ticks(10);
            continue;
        }

        // Keep this task pinned while it deliberately holds the global lock,
        // but leave maskable interrupts enabled so the power IPI can be
        // observed and deferred at the lock-held safe point.
        let flags: u64;
        unsafe {
            core::arch::asm!(
                "pushfq",
                "pop {}",
                out(reg) flags,
                options(nomem, preserves_flags)
            );
        }
        let interrupts_were_enabled = flags & (1 << 9) != 0;
        let preemption = scheduler::PreemptionGuard::new();
        if !interrupts_were_enabled {
            unsafe {
                core::arch::asm!("sti", options(nomem, nostack));
            }
        }

        let guard = match crate::kernel_lock::acquire_bounded(AP_SAFE_POINT_TEST_TIMEOUT_TICKS) {
            Ok(guard) => guard,
            Err(error) => {
                if !interrupts_were_enabled {
                    unsafe {
                        core::arch::asm!("cli", options(nomem, nostack));
                    }
                }
                drop(preemption);
                let error_code = match error {
                    crate::kernel_lock::LockError::InterruptContext => 1,
                    crate::kernel_lock::LockError::RecursiveAcquisition => 2,
                    crate::kernel_lock::LockError::Timeout => 3,
                };
                AP_LOCK_TEST_ERROR.store(error_code, Ordering::Release);
                AP_LOCK_TEST_OWNER.store(
                    crate::kernel_lock::owner_cpu().unwrap_or(usize::MAX),
                    Ordering::Release,
                );
                AP_LOCK_TEST_CPU.store(
                    smp::current_cpu_index().unwrap_or(usize::MAX),
                    Ordering::Release,
                );
                AP_LOCK_TEST_INTERRUPT_CONTEXT
                    .store(crate::interrupts::in_interrupt_context(), Ordering::Release);
                AP_LOCK_TEST_FAILED.store(true, Ordering::Release);
                AP_LOCK_TEST_READY.store(true, Ordering::Release);
                AP_LOCK_TEST_ARMED.store(false, Ordering::Release);
                continue;
            }
        };

        AP_LOCK_TEST_READY.store(true, Ordering::Release);
        let deadline = clock::ticks().saturating_add(AP_LOCK_TEST_HOLD_TIMEOUT_TICKS);
        while !AP_LOCK_TEST_RELEASE.load(Ordering::Acquire) && clock::ticks() < deadline {
            core::hint::spin_loop();
        }
        if !AP_LOCK_TEST_RELEASE.load(Ordering::Acquire) {
            AP_LOCK_TEST_ERROR.store(4, Ordering::Release);
            AP_LOCK_TEST_OWNER.store(
                crate::kernel_lock::owner_cpu().unwrap_or(usize::MAX),
                Ordering::Release,
            );
            AP_LOCK_TEST_CPU.store(
                smp::current_cpu_index().unwrap_or(usize::MAX),
                Ordering::Release,
            );
            AP_LOCK_TEST_FAILED.store(true, Ordering::Release);
        }

        if !interrupts_were_enabled {
            unsafe {
                core::arch::asm!("cli", options(nomem, nostack));
            }
        }
        drop(guard);
        // Releasing preemption after the lock lets the deferred AP safe point
        // enter the generation-tagged park loop before another task can run.
        drop(preemption);
        AP_LOCK_TEST_ARMED.store(false, Ordering::Release);
    }
}
#[cfg(feature = "smp-test-hooks")]
extern "C" fn ap_nested_interrupt_test_task(_argument: usize) {
    loop {
        if !AP_NESTED_TEST_ARMED.load(Ordering::Acquire) {
            scheduler::sleep_ticks(10);
            continue;
        }
        let outer = crate::interrupts::InterruptContextGuard::new();
        let inner = crate::interrupts::InterruptContextGuard::new();
        AP_NESTED_TEST_READY.store(true, Ordering::Release);
        let deadline = clock::ticks().saturating_add(AP_SAFE_POINT_TEST_TIMEOUT_TICKS);
        while !AP_NESTED_TEST_RELEASE.load(Ordering::Acquire) && clock::ticks() < deadline {
            core::hint::spin_loop();
        }
        if !AP_NESTED_TEST_RELEASE.load(Ordering::Acquire) {
            AP_NESTED_TEST_FAILED.store(true, Ordering::Release);
        }
        drop(inner);
        drop(outer);
        AP_NESTED_TEST_ARMED.store(false, Ordering::Release);
    }
}

/// User entry point. Authority is read from the exact running task's kernel metadata.
pub fn request_user(reboot: bool) -> Result<(), PowerError> {
    if !scheduler::current_user_has_power_capability() {
        return Err(PowerError::Unauthorized);
    }
    #[cfg(feature = "smp-test-hooks")]
    match smp::current_cpu_index() {
        Some(cpu) if cpu > 0 => crate::serial_write(b"SHINU_POWER_REQUESTER_ON_AP=1\r\n"),
        Some(_) => crate::serial_write(b"SHINU_POWER_REQUESTER_ON_BSP=1\r\n"),
        None => crate::serial_write(b"SHINU_POWER_REQUESTER_CPU_UNKNOWN=1\r\n"),
    }
    // The power syscall deliberately bypasses ordinary syscall dispatch and
    // must not enter an unbounded reaper/lock path before publishing its request.
    // Pending child cleanup is counted as active until a normal syscall reaps it.
    let requester = scheduler::current_user_task_id().ok_or(PowerError::Unauthorized)?;
    submit(
        if reboot {
            Action::Reboot
        } else {
            Action::Poweroff
        },
        Some(requester),
        Some(requester),
    )
}

/// Privileged kernel recovery-shell entry point.
pub fn request_kernel(reboot: bool) -> Result<(), PowerError> {
    if smp::current_cpu_index() != Some(0) || crate::interrupts::in_interrupt_context() {
        return Err(PowerError::Unauthorized);
    }
    #[cfg(feature = "smp-test-hooks")]
    crate::serial_write(b"SHINU_POWER_REQUESTER_ON_BSP=1\r\n");
    let waiter = scheduler::current_task_id().ok_or(PowerError::SchedulerUnavailable)?;
    submit(
        if reboot {
            Action::Reboot
        } else {
            Action::Poweroff
        },
        None,
        Some(waiter),
    )
}

#[cfg(feature = "smp-test-hooks")]
fn wait_for_test_flags(ready: &AtomicBool, failed: &AtomicBool, timeout_ticks: u64) -> bool {
    let deadline = clock::ticks().saturating_add(timeout_ticks);
    loop {
        if failed.load(Ordering::Acquire) {
            return false;
        }
        if ready.load(Ordering::Acquire) {
            return true;
        }
        if clock::ticks() >= deadline {
            return false;
        }
        core::hint::spin_loop();
    }
}

#[cfg(feature = "smp-test-hooks")]
fn arm_ap_safe_point_test(test: ApSafePointTest) -> bool {
    let (armed, ready, ipi_seen, deferred, release, failed, task_slot, task_generation) = match test
    {
        ApSafePointTest::LockHeld => (
            &AP_LOCK_TEST_ARMED,
            &AP_LOCK_TEST_READY,
            &AP_LOCK_TEST_IPI_SEEN,
            &AP_LOCK_TEST_DEFERRED,
            &AP_LOCK_TEST_RELEASE,
            &AP_LOCK_TEST_FAILED,
            &AP_LOCK_TEST_TASK_SLOT,
            &AP_LOCK_TEST_TASK_GENERATION,
        ),
        ApSafePointTest::NestedInterrupt => (
            &AP_NESTED_TEST_ARMED,
            &AP_NESTED_TEST_READY,
            &AP_NESTED_TEST_IPI_SEEN,
            &AP_NESTED_TEST_DEFERRED,
            &AP_NESTED_TEST_RELEASE,
            &AP_NESTED_TEST_FAILED,
            &AP_NESTED_TEST_TASK_SLOT,
            &AP_NESTED_TEST_TASK_GENERATION,
        ),
    };
    ready.store(false, Ordering::Release);
    ipi_seen.store(false, Ordering::Release);
    deferred.store(false, Ordering::Release);
    release.store(false, Ordering::Release);
    failed.store(false, Ordering::Release);
    // Wake the task while it is still disarmed. Otherwise it can observe
    // ARMED and acquire the global kernel lock before wake_task_bounded does,
    // making the BSP wait for the very lock that the test task is holding.
    armed.store(false, Ordering::Release);

    let slot = task_slot.load(Ordering::Relaxed);
    let generation = task_generation.load(Ordering::Acquire);
    let task = scheduler::TaskId::from_parts(slot, generation);
    if slot == usize::MAX
        || generation == 0
        || !scheduler::wake_task_bounded(task, AP_SAFE_POINT_TEST_TIMEOUT_TICKS)
    {
        release.store(true, Ordering::Release);
        armed.store(false, Ordering::Release);
        crate::serial_write(b"SHINU_POWER_AP_SAFE_POINT_WAKE_FAILED=1\r\n");
        return false;
    }

    armed.store(true, Ordering::Release);
    if wait_for_test_flags(ready, failed, AP_SAFE_POINT_TEST_TIMEOUT_TICKS) {
        true
    } else {
        if failed.load(Ordering::Acquire) {
            crate::serial_write(b"SHINU_POWER_AP_SAFE_POINT_TASK_LOCK_FAILED=1\r\n");
            match AP_LOCK_TEST_ERROR.load(Ordering::Acquire) {
                1 => crate::serial_write(
                    b"SHINU_POWER_AP_SAFE_POINT_LOCK_ERROR=INTERRUPT_CONTEXT\r\n",
                ),
                2 => crate::serial_write(b"SHINU_POWER_AP_SAFE_POINT_LOCK_ERROR=RECURSIVE\r\n"),
                3 => crate::serial_write(b"SHINU_POWER_AP_SAFE_POINT_LOCK_ERROR=TIMEOUT\r\n"),
                4 => crate::serial_write(b"SHINU_POWER_AP_SAFE_POINT_LOCK_ERROR=HOLD_TIMEOUT\r\n"),
                _ => crate::serial_write(b"SHINU_POWER_AP_SAFE_POINT_LOCK_ERROR=UNKNOWN\r\n"),
            }
            match AP_LOCK_TEST_OWNER.load(Ordering::Acquire) {
                0 => crate::serial_write(b"SHINU_POWER_AP_SAFE_POINT_LOCK_OWNER=CPU0\r\n"),
                1 => crate::serial_write(b"SHINU_POWER_AP_SAFE_POINT_LOCK_OWNER=CPU1\r\n"),
                2 => crate::serial_write(b"SHINU_POWER_AP_SAFE_POINT_LOCK_OWNER=CPU2\r\n"),
                3 => crate::serial_write(b"SHINU_POWER_AP_SAFE_POINT_LOCK_OWNER=CPU3\r\n"),
                _ => crate::serial_write(
                    b"SHINU_POWER_AP_SAFE_POINT_LOCK_OWNER=UNLOCKED_OR_UNKNOWN\r\n",
                ),
            }
            match AP_LOCK_TEST_CPU.load(Ordering::Acquire) {
                0 => crate::serial_write(b"SHINU_POWER_AP_SAFE_POINT_TASK_CPU=CPU0\r\n"),
                1 => crate::serial_write(b"SHINU_POWER_AP_SAFE_POINT_TASK_CPU=CPU1\r\n"),
                2 => crate::serial_write(b"SHINU_POWER_AP_SAFE_POINT_TASK_CPU=CPU2\r\n"),
                3 => crate::serial_write(b"SHINU_POWER_AP_SAFE_POINT_TASK_CPU=CPU3\r\n"),
                _ => crate::serial_write(b"SHINU_POWER_AP_SAFE_POINT_TASK_CPU=UNKNOWN\r\n"),
            }
            if AP_LOCK_TEST_INTERRUPT_CONTEXT.load(Ordering::Acquire) {
                crate::serial_write(b"SHINU_POWER_AP_SAFE_POINT_TASK_IN_INTERRUPT=1\r\n");
            }
        } else {
            crate::serial_write(b"SHINU_POWER_AP_SAFE_POINT_TASK_NOT_READY=1\r\n");
        }
        release.store(true, Ordering::Release);
        armed.store(false, Ordering::Release);
        false
    }
}

#[cfg(feature = "smp-test-hooks")]
fn wait_for_ap_safe_point_test_deferred(test: ApSafePointTest) -> bool {
    let deadline = clock::ticks().saturating_add(AP_QUIESCENCE_TIMEOUT_TICKS);
    loop {
        let (ipi_seen, deferred, failed) = match test {
            ApSafePointTest::LockHeld => (
                AP_LOCK_TEST_IPI_SEEN.load(Ordering::Acquire),
                AP_LOCK_TEST_DEFERRED.load(Ordering::Acquire),
                AP_LOCK_TEST_FAILED.load(Ordering::Acquire),
            ),
            ApSafePointTest::NestedInterrupt => (
                AP_NESTED_TEST_IPI_SEEN.load(Ordering::Acquire),
                AP_NESTED_TEST_DEFERRED.load(Ordering::Acquire),
                AP_NESTED_TEST_FAILED.load(Ordering::Acquire),
            ),
        };
        if failed {
            return false;
        }
        if ipi_seen && deferred {
            return true;
        }
        if clock::ticks() >= deadline {
            return false;
        }
        core::hint::spin_loop();
    }
}

#[cfg(feature = "smp-test-hooks")]
fn release_ap_safe_point_test(test: ApSafePointTest) {
    match test {
        ApSafePointTest::LockHeld => AP_LOCK_TEST_RELEASE.store(true, Ordering::Release),
        ApSafePointTest::NestedInterrupt => AP_NESTED_TEST_RELEASE.store(true, Ordering::Release),
    }
}

#[cfg(feature = "smp-test-hooks")]
pub(crate) fn record_ap_test_ipi(cpu: usize) {
    if STATE.load(Ordering::Acquire) != STATE_RUNNING {
        return;
    }
    match cpu {
        2 if AP_LOCK_TEST_ARMED.load(Ordering::Acquire) => {
            AP_LOCK_TEST_IPI_SEEN.store(true, Ordering::Release);
        }
        3 if AP_NESTED_TEST_ARMED.load(Ordering::Acquire) => {
            AP_NESTED_TEST_IPI_SEEN.store(true, Ordering::Release);
        }
        _ => {}
    }
}

#[cfg(feature = "smp-test-hooks")]
pub(crate) fn record_ap_lock_safe_point_deferred(cpu: usize) {
    if cpu == 2
        && AP_LOCK_TEST_ARMED.load(Ordering::Acquire)
        && AP_LOCK_TEST_IPI_SEEN.load(Ordering::Acquire)
    {
        AP_LOCK_TEST_DEFERRED.store(true, Ordering::Release);
    }
}

#[cfg(feature = "smp-test-hooks")]
pub(crate) fn record_ap_nested_safe_point_deferred(cpu: usize) {
    if cpu == 3
        && AP_NESTED_TEST_ARMED.load(Ordering::Acquire)
        && AP_NESTED_TEST_IPI_SEEN.load(Ordering::Acquire)
    {
        AP_NESTED_TEST_DEFERRED.store(true, Ordering::Release);
    }
}

fn wake_worker() -> bool {
    if !WORKER_READY.load(Ordering::Acquire) {
        return false;
    }
    let generation = WORKER_GENERATION.load(Ordering::Acquire);
    let slot = WORKER_SLOT.load(Ordering::Acquire);
    if generation == 0 || slot == usize::MAX {
        return false;
    }
    scheduler::wake_task_bounded(
        scheduler::TaskId::from_parts(slot, generation),
        LOCK_TIMEOUT_TICKS,
    )
}

fn submit(
    action: Action,
    requester: Option<scheduler::TaskId>,
    waiter: Option<scheduler::TaskId>,
) -> Result<(), PowerError> {
    // Reject unsupported firmware before reserving the mailbox or changing any admission state.
    #[cfg(feature = "smp-test-hooks")]
    if take_test_fault(PowerTestFault::UnsupportedFirmware) {
        return Err(PowerError::UnsupportedFirmware);
    }
    if !crate::uefi_runtime::reset_system_available() {
        return Err(PowerError::UnsupportedFirmware);
    }
    if !WORKER_READY.load(Ordering::Acquire) {
        return Err(PowerError::WorkerUnavailable);
    }

    // The privileged recovery shell enters this coordinator while its
    // command dispatcher owns the global lock. Reuse that ownership for the
    // short mailbox reservation, then let the dedicated wait state suspend it.
    // Ring-3 callers acquire the lock here with a finite deadline.
    let guard = if crate::kernel_lock::is_owned_by_current_cpu() {
        None
    } else {
        Some(
            crate::kernel_lock::acquire_bounded(LOCK_TIMEOUT_TICKS)
                .map_err(|_| PowerError::LockTimeout)?,
        )
    };
    if STATE
        .compare_exchange(
            STATE_IDLE,
            STATE_RESERVED,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        drop(guard);
        return Err(PowerError::RequestAlreadyActive);
    }

    #[cfg(feature = "smp-test-hooks")]
    if take_test_fault(PowerTestFault::WorkerUnavailable) {
        STATE.store(STATE_IDLE, Ordering::Release);
        drop(guard);
        return Err(PowerError::WorkerUnavailable);
    }
    #[cfg(feature = "smp-test-hooks")]
    let suppress_handoff = take_test_fault(PowerTestFault::WorkerHandoffTimeout);
    #[cfg(not(feature = "smp-test-hooks"))]
    let suppress_handoff = false;

    let generation =
        match NEXT_GENERATION.fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            current.checked_add(1)
        }) {
            Ok(generation) => generation,
            Err(_) => {
                STATE.store(STATE_IDLE, Ordering::Release);
                drop(guard);
                return Err(PowerError::WorkerUnavailable);
            }
        };

    REQUEST_GENERATION.store(generation, Ordering::Relaxed);
    REQUEST_DEADLINE_TICKS.store(
        clock::ticks().saturating_add(RESULT_HANDOFF_TIMEOUT_TICKS),
        Ordering::Relaxed,
    );
    REQUEST_ACTION.store(action.raw(), Ordering::Relaxed);
    REQUESTER_IS_USER.store(requester.is_some(), Ordering::Relaxed);
    REQUESTER_WAITABLE.store(waiter.is_some(), Ordering::Relaxed);
    REQUESTER_SLOT.store(
        waiter.map_or(usize::MAX, scheduler::TaskId::slot),
        Ordering::Relaxed,
    );
    REQUESTER_GENERATION.store(
        waiter.map_or(0, scheduler::TaskId::generation),
        Ordering::Relaxed,
    );
    RESULT_CODE.store(RESULT_PENDING, Ordering::Relaxed);
    RESULT_GENERATION.store(0, Ordering::Relaxed);
    #[cfg(feature = "smp-test-hooks")]
    let queued_state = if suppress_handoff {
        STATE_HANDOFF_SUPPRESSED
    } else {
        STATE_QUEUED
    };
    #[cfg(not(feature = "smp-test-hooks"))]
    let queued_state = STATE_QUEUED;
    STATE.store(queued_state, Ordering::Release);
    drop(guard);

    #[cfg(feature = "smp-test-hooks")]
    if take_test_fault(PowerTestFault::DuplicateRequest) {
        if submit(action, requester, waiter) != Err(PowerError::RequestAlreadyActive) {
            crate::halt();
        }
        crate::serial_write(b"SHINU_POWER_DUPLICATE_REQUEST_REJECTED=1\r\n");
    }

    if !suppress_handoff && !wake_worker() {
        if STATE
            .compare_exchange(
                STATE_QUEUED,
                STATE_IDLE,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            REQUESTER_WAITABLE.store(false, Ordering::Release);
            return Err(PowerError::WorkerUnavailable);
        }
    }

    crate::interrupts::enable();
    loop {
        if STATE.load(Ordering::Acquire) == STATE_FATAL {
            crate::halt();
        }
        if RESULT_GENERATION.load(Ordering::Acquire) == generation {
            let result = PowerError::from_code(RESULT_CODE.load(Ordering::Relaxed));
            REQUESTER_WAITABLE.store(false, Ordering::Release);
            if STATE
                .compare_exchange(
                    STATE_COMPLETING,
                    STATE_IDLE,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
            {
                crate::halt();
            }
            return Err(result);
        }

        match STATE.load(Ordering::Acquire) {
            STATE_QUEUED => {
                let accepted = scheduler::wait_for_power_transition(WORKER_HANDOFF_TICKS, || {
                    STATE.load(Ordering::Acquire) != STATE_QUEUED
                })
                .unwrap_or_else(|_| crate::halt());
                if !accepted
                    && STATE
                        .compare_exchange(
                            STATE_QUEUED,
                            STATE_IDLE,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                {
                    REQUESTER_WAITABLE.store(false, Ordering::Release);
                    return Err(PowerError::WorkerHandoffTimeout);
                }
            }
            #[cfg(feature = "smp-test-hooks")]
            STATE_HANDOFF_SUPPRESSED => {
                let accepted = scheduler::wait_for_power_transition(WORKER_HANDOFF_TICKS, || {
                    STATE.load(Ordering::Acquire) != STATE_HANDOFF_SUPPRESSED
                })
                .unwrap_or_else(|_| crate::halt());
                if !accepted
                    && STATE
                        .compare_exchange(
                            STATE_HANDOFF_SUPPRESSED,
                            STATE_IDLE,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                {
                    REQUESTER_WAITABLE.store(false, Ordering::Release);
                    return Err(PowerError::WorkerHandoffTimeout);
                }
            }
            STATE_RUNNING => {
                let deadline = REQUEST_DEADLINE_TICKS.load(Ordering::Acquire);
                let remaining = deadline.saturating_sub(clock::ticks());
                if remaining == 0 {
                    if STATE
                        .compare_exchange(
                            STATE_RUNNING,
                            STATE_FATAL,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        fatal_result_handoff_timeout(generation);
                    }
                    continue;
                }
                // A finite poll is the fallback if a bounded scheduler wake
                // cannot acquire the kernel lock. The total pre-firmware wait
                // is capped by the request deadline.
                scheduler::wait_for_power_transition(remaining.min(RESULT_POLL_TICKS), || {
                    STATE.load(Ordering::Acquire) != STATE_RUNNING
                        || RESULT_GENERATION.load(Ordering::Acquire) == generation
                })
                .unwrap_or_else(|_| crate::halt());
            }
            STATE_FIRMWARE_ENTERED => {
                // ResetSystem is specified not to return. Do not apply a guest
                // timeout after entering firmware; the QEMU harness owns it.
                scheduler::wait_for_power_transition(RESULT_POLL_TICKS, || {
                    RESULT_GENERATION.load(Ordering::Acquire) == generation
                })
                .unwrap_or_else(|_| crate::halt());
            }
            STATE_FATAL => crate::halt(),
            STATE_IDLE => {
                if RESULT_GENERATION.load(Ordering::Acquire) == generation {
                    let result = PowerError::from_code(RESULT_CODE.load(Ordering::Relaxed));
                    REQUESTER_WAITABLE.store(false, Ordering::Release);
                    return Err(result);
                }
                REQUESTER_WAITABLE.store(false, Ordering::Release);
                return Err(PowerError::WorkerUnavailable);
            }
            _ => {
                scheduler::wait_for_power_transition(RESULT_POLL_TICKS, || {
                    RESULT_GENERATION.load(Ordering::Acquire) == generation
                })
                .unwrap_or_else(|_| crate::halt());
            }
        }
    }
}

extern "C" fn firmware_worker(_argument: usize) {
    if smp::current_cpu_index() != Some(0) {
        crate::halt();
    }
    crate::serial_write(b"SHINU_POWER_WORKER_RUNNING_ON_BSP=1\r\n");

    loop {
        if STATE
            .compare_exchange(
                STATE_QUEUED,
                STATE_RUNNING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            wake_requester(REQUEST_GENERATION.load(Ordering::Acquire));
            process_request();
            continue;
        }

        // Check the mailbox and block under the scheduler's serialization
        // lock. A request racing with the transition into WaitingPower is
        // either observed by the predicate or wakes this exact task.
        let _ = scheduler::wait_for_power_transition(u64::MAX, || {
            STATE.load(Ordering::Acquire) == STATE_QUEUED
        })
        .unwrap_or_else(|_| crate::halt());
    }
}

fn process_request() {
    let generation = REQUEST_GENERATION.load(Ordering::Acquire);
    #[cfg(feature = "smp-test-hooks")]
    if take_test_fault(PowerTestFault::WorkerResultTimeout) {
        REQUEST_DEADLINE_TICKS.store(clock::ticks().saturating_add(50), Ordering::Release);
        loop {
            if STATE.load(Ordering::Acquire) != STATE_RUNNING {
                fatal_result_handoff_timeout(generation);
            }
            if clock::ticks() >= REQUEST_DEADLINE_TICKS.load(Ordering::Acquire) {
                let _ = STATE.compare_exchange(
                    STATE_RUNNING,
                    STATE_FATAL,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                fatal_result_handoff_timeout(generation);
            }
            scheduler::sleep_ticks(1);
        }
    }
    let Some(action) = Action::from_raw(REQUEST_ACTION.load(Ordering::Acquire)) else {
        finish(generation, PowerError::WorkerUnavailable);
        return;
    };
    let requester = if REQUESTER_IS_USER.load(Ordering::Acquire) {
        Some(scheduler::TaskId::from_parts(
            REQUESTER_SLOT.load(Ordering::Acquire),
            REQUESTER_GENERATION.load(Ordering::Acquire),
        ))
    } else {
        None
    };

    #[cfg(feature = "smp-test-hooks")]
    if take_test_fault(PowerTestFault::LockTimeout) {
        finish(generation, PowerError::LockTimeout);
        return;
    }
    let guard = match crate::kernel_lock::acquire_bounded(LOCK_TIMEOUT_TICKS) {
        Ok(guard) => guard,
        Err(_) => {
            finish(generation, PowerError::LockTimeout);
            return;
        }
    };
    #[cfg(feature = "smp-test-hooks")]
    if take_test_fault(PowerTestFault::OtherUserProcessesActive) {
        drop(guard);
        finish(generation, PowerError::OtherUserProcessesActive);
        return;
    }
    if scheduler::active_user_processes_except(requester) != 0 {
        drop(guard);
        finish(generation, PowerError::OtherUserProcessesActive);
        return;
    }
    // This write is serialized against process launch and userland VFS operations.
    ADMISSION_CLOSED.store(true, Ordering::Release);
    drop(guard);

    #[cfg(feature = "smp-test-hooks")]
    if take_test_fault(PowerTestFault::StorageUnavailable) {
        finish(generation, PowerError::StorageUnavailable);
        return;
    }
    #[cfg(feature = "smp-test-hooks")]
    if take_test_fault(PowerTestFault::FlushFailed) {
        let vfs_write_rejected = matches!(
            crate::vfs::create(b"/var/lib/shinu/power-gate-probe.tmp"),
            Err(crate::vfs::VfsError::TransitionInProgress),
        );
        let block_write_rejected = matches!(
            crate::virtio_blk::write_sectors(u64::MAX, &[0u8; 512]),
            Err(crate::block::BlockError::NotReady),
        );
        if process_launch_allowed()
            || storage_mutations_allowed()
            || !vfs_write_rejected
            || !block_write_rejected
        {
            crate::serial_write(b"SHINU_POWER_ADMISSION_GATE_FAILURE\r\n");
            crate::halt();
        }
        crate::serial_write(b"SHINU_POWER_ADMISSION_GATES_CLOSED=1\r\n");
        FLUSH_FAILED_ARMED.store(true, Ordering::Release);
    }
    #[cfg(feature = "smp-test-hooks")]
    if take_test_fault(PowerTestFault::FlushTimeout) {
        let vfs_write_rejected = matches!(
            crate::vfs::create(b"/var/lib/shinu/power-gate-probe.tmp"),
            Err(crate::vfs::VfsError::TransitionInProgress),
        );
        let block_write_rejected = matches!(
            crate::virtio_blk::write_sectors(u64::MAX, &[0u8; 512]),
            Err(crate::block::BlockError::NotReady),
        );
        if process_launch_allowed()
            || storage_mutations_allowed()
            || !vfs_write_rejected
            || !block_write_rejected
        {
            crate::serial_write(b"SHINU_POWER_ADMISSION_GATE_FAILURE\r\n");
            crate::halt();
        }
        crate::serial_write(b"SHINU_POWER_ADMISSION_GATES_CLOSED=1\r\n");
        FLUSH_TIMEOUT_ARMED.store(true, Ordering::Release);
    }
    let write_generation = crate::virtio_blk::write_generation();
    match crate::vfs::sync_bounded(STORAGE_TIMEOUT_TICKS) {
        Ok(()) => {}
        Err(crate::vfs::VfsError::Block(crate::block::BlockError::UnsupportedOperation)) => {
            finish(generation, PowerError::FlushUnsupported);
            return;
        }
        Err(
            crate::vfs::VfsError::NotMounted
            | crate::vfs::VfsError::Block(crate::block::BlockError::NotReady),
        ) => {
            finish(generation, PowerError::StorageUnavailable);
            return;
        }
        Err(crate::vfs::VfsError::LockTimeout) => {
            finish(generation, PowerError::VfsLockTimeout);
            return;
        }
        Err(crate::vfs::VfsError::Block(crate::block::BlockError::LockTimeout)) => {
            finish(generation, PowerError::BlockLockTimeout);
            return;
        }
        Err(crate::vfs::VfsError::Block(crate::block::BlockError::Timeout)) => {
            #[cfg(feature = "smp-test-hooks")]
            crate::serial_write(b"SHINU_POWER_FLUSH_TIMEOUT_BEFORE_AP_QUIESCENCE=1\r\n");
            finish(generation, PowerError::FlushTimeout);
            return;
        }
        Err(crate::vfs::VfsError::Block(crate::block::BlockError::DirtyGenerationMismatch)) => {
            finish(generation, PowerError::DirtyGenerationMismatch);
            return;
        }
        Err(_) => {
            finish(generation, PowerError::FlushFailed);
            return;
        }
    }
    if crate::virtio_blk::write_generation() != write_generation
        || crate::virtio_blk::has_unflushed_writes()
    {
        finish(generation, PowerError::DirtyGenerationMismatch);
        return;
    }

    #[cfg(feature = "smp-test-hooks")]
    if take_test_fault(PowerTestFault::ApQuiescenceTimeout) {
        AP_ACK_TIMEOUT_ARMED.store(true, Ordering::Release);
        AP_ACK_SUPPRESSED_CPU.store(usize::MAX, Ordering::Release);
    }
    #[cfg(feature = "smp-test-hooks")]
    let ap_safe_point_test = if take_test_fault(PowerTestFault::ApLockSafePoint) {
        Some(ApSafePointTest::LockHeld)
    } else if take_test_fault(PowerTestFault::ApNestedInterruptSafePoint) {
        Some(ApSafePointTest::NestedInterrupt)
    } else {
        None
    };
    // The AP safe-point test holds the global kernel lock. Keep the BSP worker
    // pinned so scheduler preemption cannot park it behind that same lock.
    #[cfg(feature = "smp-test-hooks")]
    let ap_test_preemption = ap_safe_point_test.map(|_| scheduler::PreemptionGuard::new());
    #[cfg(feature = "smp-test-hooks")]
    if let Some(test) = ap_safe_point_test {
        if !arm_ap_safe_point_test(test) {
            crate::serial_write(b"SHINU_POWER_AP_SAFE_POINT_TEST_FAILED=1\r\n");
            finish(generation, PowerError::ApQuiescenceTimeout);
            return;
        }
    }

    let target_mask = smp::begin_power_quiescence(generation);
    #[cfg(feature = "smp-test-hooks")]
    if let Some(test) = ap_safe_point_test {
        let deferred = wait_for_ap_safe_point_test_deferred(test);
        release_ap_safe_point_test(test);
        if !deferred {
            match test {
                ApSafePointTest::LockHeld => {
                    if AP_LOCK_TEST_IPI_SEEN.load(Ordering::Acquire) {
                        crate::serial_write(b"SHINU_POWER_AP_LOCK_TEST_IPI_SEEN_NO_DEFER=1\r\n");
                    } else {
                        crate::serial_write(b"SHINU_POWER_AP_LOCK_TEST_IPI_NOT_SEEN=1\r\n");
                    }
                }
                ApSafePointTest::NestedInterrupt => {
                    if AP_NESTED_TEST_IPI_SEEN.load(Ordering::Acquire) {
                        crate::serial_write(b"SHINU_POWER_AP_NESTED_TEST_IPI_SEEN_NO_DEFER=1\r\n");
                    } else {
                        crate::serial_write(b"SHINU_POWER_AP_NESTED_TEST_IPI_NOT_SEEN=1\r\n");
                    }
                }
            }
            crate::serial_write(b"SHINU_POWER_AP_SAFE_POINT_DEFERRED_FAILED=1\r\n");
            crate::serial_write(b"SHINU_POWER_AP_SAFE_POINT_TEST_FAILED=1\r\n");
            let release_mask = smp::begin_power_release(generation);
            if !wait_for_ap_release(generation, release_mask) {
                fatal_ap_release(generation);
            }
            smp::finish_power_quiescence(generation);
            finish(generation, PowerError::ApQuiescenceTimeout);
            return;
        }
        match test {
            ApSafePointTest::LockHeld => {
                crate::serial_write(b"SHINU_POWER_AP_LOCK_SAFE_POINT_DEFERRED=1\r\n");
            }
            ApSafePointTest::NestedInterrupt => {
                crate::serial_write(b"SHINU_POWER_AP_NESTED_SAFE_POINT_DEFERRED=1\r\n");
            }
        }
    }
    if !wait_for_ap_quiescence(generation, target_mask) {
        let release_mask = smp::begin_power_release(generation);
        if !wait_for_ap_release(generation, release_mask) {
            fatal_ap_release(generation);
        }
        smp::finish_power_quiescence(generation);
        #[cfg(feature = "smp-test-hooks")]
        if smp::verify_stale_power_ipi_for_test(release_mask, AP_RELEASE_TIMEOUT_TICKS) {
            crate::serial_write(b"SHINU_POWER_STALE_AP_IPI_IGNORED=1\r\n");
        } else {
            crate::serial_write(b"SHINU_POWER_STALE_AP_IPI_TEST_FAILED=1\r\n");
        }
        finish(generation, PowerError::ApQuiescenceTimeout);
        return;
    }

    #[cfg(feature = "smp-test-hooks")]
    drop(ap_test_preemption);

    #[cfg(feature = "smp-test-hooks")]
    if take_test_fault(PowerTestFault::ApReleaseTimeout) {
        AP_RELEASE_TIMEOUT_ARMED.store(true, Ordering::Release);
        let release_mask = smp::begin_power_release(generation);
        if !wait_for_ap_release(generation, release_mask) {
            fatal_ap_release(generation);
        }
        smp::finish_power_quiescence(generation);
        finish(generation, PowerError::ApReleaseFatal);
        return;
    }

    if smp::current_cpu_index() != Some(0)
        || crate::interrupts::in_interrupt_context()
        || crate::kernel_lock::is_locked()
        || crate::vfs::is_locked()
        || crate::virtio_blk::is_locked()
        || scheduler::preemption_disabled_current()
    {
        let release_mask = smp::begin_power_release(generation);
        if !wait_for_ap_release(generation, release_mask) {
            fatal_ap_release(generation);
        }
        smp::finish_power_quiescence(generation);
        finish(generation, PowerError::WorkerUnavailable);
        return;
    }

    // Prevent another BSP task from acquiring a storage lock after the final
    // lock checks but before the firmware call. Interrupts remain enabled until
    // all validation and the exclusive Runtime Services gate are complete.
    let _preemption_guard = scheduler::PreemptionGuard::new();
    if smp::current_cpu_index() != Some(0)
        || crate::interrupts::in_interrupt_context()
        || crate::kernel_lock::is_locked()
        || crate::vfs::is_locked()
        || crate::virtio_blk::is_locked()
        || !scheduler::preemption_disabled_current()
        || FIRMWARE_RUNTIME_GATE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
    {
        drop(_preemption_guard);
        let release_mask = smp::begin_power_release(generation);
        if !wait_for_ap_release(generation, release_mask) {
            fatal_ap_release(generation);
        }
        smp::finish_power_quiescence(generation);
        finish(generation, PowerError::WorkerUnavailable);
        return;
    }

    enter_firmware(generation);

    #[cfg(feature = "smp-test-hooks")]
    if take_test_fault(PowerTestFault::ResetSystemReturns) {
        fatal_reset_system_returned();
    }

    // No locks, scheduler waits, allocation, or shared logging are permitted before firmware entry.
    crate::interrupts::disable();
    unsafe {
        crate::uefi_runtime::invoke_reset_system(action.reset_type());
    }
    fatal_reset_system_returned();
}

fn fatal_reset_system_returned() -> ! {
    crate::interrupts::disable();
    crate::serial_write_raw(b"SHINU_POWER_FATAL_RESET_SYSTEM_RETURNED\r\n");
    crate::halt();
}

fn wait_for_ap_quiescence(generation: u64, target_mask: u64) -> bool {
    let deadline = clock::ticks().saturating_add(AP_QUIESCENCE_TIMEOUT_TICKS);
    loop {
        if smp::power_quiescent_mask(generation) & target_mask == target_mask {
            return true;
        }
        if clock::ticks() >= deadline {
            let acknowledged = smp::power_quiescent_mask(generation);
            let missing = target_mask & !acknowledged;
            crate::serial_write(b"SHINU_POWER_AP_QUIESCENCE_TIMEOUT generation=");
            crate::serial_write_u64(generation);
            crate::serial_write(b" missing_mask=0x");
            crate::serial_write_hex(missing);
            crate::serial_write(b"\r\n");
            return false;
        }
        if scheduler::sleep_ticks(1).is_err() {
            return false;
        }
    }
}

fn wait_for_ap_release(generation: u64, release_mask: u64) -> bool {
    let deadline = clock::ticks().saturating_add(AP_RELEASE_TIMEOUT_TICKS);
    loop {
        let released = smp::power_released_mask(generation);
        if released & release_mask == release_mask {
            return true;
        }
        if clock::ticks() >= deadline {
            let missing = release_mask & !released;
            crate::serial_write(b"SHINU_POWER_AP_RELEASE_TIMEOUT generation=");
            crate::serial_write_u64(generation);
            crate::serial_write(b" missing_mask=0x");
            crate::serial_write_hex(missing);
            crate::serial_write(b"\r\n");
            return false;
        }
        if scheduler::sleep_ticks(1).is_err() {
            return false;
        }
    }
}

fn finish(generation: u64, error: PowerError) {
    #[cfg(feature = "smp-test-hooks")]
    FLUSH_FAILED_ARMED.store(false, Ordering::Release);
    #[cfg(feature = "smp-test-hooks")]
    FLUSH_TIMEOUT_ARMED.store(false, Ordering::Release);
    #[cfg(feature = "smp-test-hooks")]
    AP_RELEASE_TIMEOUT_ARMED.store(false, Ordering::Release);
    // Keep result publication and the bounded wake in one non-preemptible
    // completion section; the requester polls if the wake cannot acquire the lock.
    let _preemption_guard = scheduler::PreemptionGuard::new();
    if clock::ticks() >= REQUEST_DEADLINE_TICKS.load(Ordering::Acquire)
        || STATE
            .compare_exchange(
                STATE_RUNNING,
                STATE_COMPLETING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
    {
        STATE.store(STATE_FATAL, Ordering::Release);
        fatal_result_handoff_timeout(generation);
    }
    ADMISSION_CLOSED.store(false, Ordering::Release);
    #[cfg(feature = "smp-test-hooks")]
    crate::serial_write(b"SHINU_POWER_ADMISSION_OPEN=1\r\n");
    RESULT_CODE.store(error as i64, Ordering::Relaxed);
    RESULT_GENERATION.store(generation, Ordering::Release);
    // The result is published before the bounded requester wake. If the wake
    // cannot acquire the lock, the requester observes it on its next finite poll.
    wake_requester(generation);
}

fn enter_firmware(generation: u64) {
    if clock::ticks() >= REQUEST_DEADLINE_TICKS.load(Ordering::Acquire)
        || STATE
            .compare_exchange(
                STATE_RUNNING,
                STATE_FIRMWARE_ENTERED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
    {
        STATE.store(STATE_FATAL, Ordering::Release);
        fatal_result_handoff_timeout(generation);
    }
}

fn fatal_result_handoff_timeout(generation: u64) -> ! {
    crate::interrupts::disable();
    crate::serial_write_raw(b"SHINU_POWER_FATAL_RESULT_HANDOFF_TIMEOUT generation=");
    crate::serial_write_u64_raw(generation);
    crate::serial_write_raw(b" cpu=");
    crate::serial_write_u64_raw(smp::current_cpu_index().unwrap_or(usize::MAX) as u64);
    crate::serial_write_raw(b" state=0x");
    crate::serial_write_hex_raw(STATE.load(Ordering::Acquire) as u64);
    crate::serial_write_raw(b"\r\n");
    crate::halt();
}

fn wake_requester(generation: u64) {
    if REQUESTER_WAITABLE.load(Ordering::Acquire)
        && REQUEST_GENERATION.load(Ordering::Acquire) == generation
    {
        let waiter = scheduler::TaskId::from_parts(
            REQUESTER_SLOT.load(Ordering::Acquire),
            REQUESTER_GENERATION.load(Ordering::Acquire),
        );
        let _ = scheduler::wake_task_bounded(waiter, LOCK_TIMEOUT_TICKS);
    }
}

fn fatal_ap_release(generation: u64) -> ! {
    crate::serial_write_raw(b"SHINU_POWER_FATAL_AP_RELEASE generation=");
    crate::serial_write_u64_raw(generation);
    crate::serial_write_raw(b"\r\n");
    crate::halt()
}
