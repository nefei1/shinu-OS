use core::{
    arch::asm,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use crate::{interrupts, smp};

const UNLOCKED: usize = usize::MAX;
static OWNER: AtomicUsize = AtomicUsize::new(UNLOCKED);
static WAITING: [AtomicBool; smp::MAX_CPUS] = [const { AtomicBool::new(false) }; smp::MAX_CPUS];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LockError {
    InterruptContext,
    RecursiveAcquisition,
    Timeout,
}

pub struct KernelLockGuard {
    owner: usize,
}

fn interrupts_enabled() -> bool {
    let flags: u64;
    unsafe {
        asm!(
            "pushfq",
            "pop {}",
            out(reg) flags,
            options(nomem, preserves_flags)
        );
    }
    flags & (1 << 9) != 0
}

fn current_owner() -> usize {
    smp::current_cpu_index().unwrap_or(0)
}

fn acquire_raw() -> Result<usize, LockError> {
    if interrupts::in_interrupt_context() {
        return Err(LockError::InterruptContext);
    }

    let owner = current_owner();
    let restore_interrupts = interrupts_enabled();
    WAITING[owner].store(true, Ordering::Release);
    if !restore_interrupts {
        // Keep maskable interrupts enabled for the entire contended wait. A
        // single-instruction STI window is too fragile for remote TLB/IPI
        // progress when this CPU is spinning on the global kernel lock.
        unsafe {
            asm!("sti", options(nomem, nostack));
        }
    }
    loop {
        match OWNER.compare_exchange(UNLOCKED, owner, Ordering::Acquire, Ordering::Relaxed) {
            Ok(_) => {
                if !restore_interrupts {
                    unsafe {
                        asm!("cli", options(nomem, nostack));
                    }
                }
                WAITING[owner].store(false, Ordering::Release);
                return Ok(owner);
            }
            Err(actual) if actual == owner => {
                if !restore_interrupts {
                    unsafe {
                        asm!("cli", options(nomem, nostack));
                    }
                }
                WAITING[owner].store(false, Ordering::Release);
                return Err(LockError::RecursiveAcquisition);
            }
            Err(_) => core::hint::spin_loop(),
        }
    }
}

fn release_raw(owner: usize) -> bool {
    let restore_interrupts = interrupts_enabled();
    unsafe {
        asm!("cli", options(nomem, nostack));
    }
    let released = OWNER
        .compare_exchange(owner, UNLOCKED, Ordering::Release, Ordering::Relaxed)
        .is_ok();
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nomem, nostack));
        }
    }
    if released {
        crate::smp::power_safe_point();
    }
    released
}

/// Acquires the process-context kernel serialization lock.
pub fn acquire() -> Result<KernelLockGuard, LockError> {
    acquire_raw().map(|owner| KernelLockGuard { owner })
}

/// Acquires the process-context lock with a finite timer-tick deadline.
/// Interrupts remain enabled while contended so remote progress can continue.
pub fn acquire_bounded(timeout_ticks: u64) -> Result<KernelLockGuard, LockError> {
    if interrupts::in_interrupt_context() {
        return Err(LockError::InterruptContext);
    }
    let owner = current_owner();
    let restore_interrupts = interrupts_enabled();
    let deadline = crate::clock::ticks().saturating_add(timeout_ticks);
    WAITING[owner].store(true, Ordering::Release);
    if !restore_interrupts {
        unsafe {
            asm!("sti", options(nomem, nostack));
        }
    }
    loop {
        match OWNER.compare_exchange(UNLOCKED, owner, Ordering::Acquire, Ordering::Relaxed) {
            Ok(_) => {
                if !restore_interrupts {
                    unsafe {
                        asm!("cli", options(nomem, nostack));
                    }
                }
                WAITING[owner].store(false, Ordering::Release);
                return Ok(KernelLockGuard { owner });
            }
            Err(actual) if actual == owner => {
                if !restore_interrupts {
                    unsafe {
                        asm!("cli", options(nomem, nostack));
                    }
                }
                WAITING[owner].store(false, Ordering::Release);
                return Err(LockError::RecursiveAcquisition);
            }
            Err(_) if crate::clock::ticks() >= deadline => {
                if !restore_interrupts {
                    unsafe {
                        asm!("cli", options(nomem, nostack));
                    }
                }
                WAITING[owner].store(false, Ordering::Release);
                return Err(LockError::Timeout);
            }
            Err(_) => core::hint::spin_loop(),
        }
    }
}

pub fn is_locked() -> bool {
    OWNER.load(Ordering::Acquire) != UNLOCKED
}

/// Returns the logical CPU currently owning the global kernel lock.
/// Intended for bounded diagnostics and scheduler/power test assertions.
pub(crate) fn owner_cpu() -> Option<usize> {
    let owner = OWNER.load(Ordering::Acquire);
    (owner != UNLOCKED).then_some(owner)
}
pub fn is_owned_by_current_cpu() -> bool {
    OWNER.load(Ordering::Acquire) == current_owner()
}
pub fn current_is_waiting() -> bool {
    WAITING[current_owner()].load(Ordering::Acquire)
}

/// Acquires the lock only when the current task does not already own it.
/// This lets blocking scheduler APIs also be called by privileged kernel threads.
pub fn acquire_if_needed() -> Result<Option<KernelLockGuard>, LockError> {
    let owner = current_owner();
    if OWNER.load(Ordering::Acquire) == owner {
        Ok(None)
    } else {
        acquire().map(Some)
    }
}

/// One bounded lock attempt from a timer/IRQ dispatcher. The caller already
/// runs with maskable interrupts disabled; this never spins or enables them.
pub fn try_acquire_irq() -> Option<KernelLockGuard> {
    let owner = current_owner();
    if WAITING[owner].load(Ordering::Acquire) {
        return None;
    }
    OWNER
        .compare_exchange(UNLOCKED, owner, Ordering::Acquire, Ordering::Relaxed)
        .ok()
        .map(|_| KernelLockGuard { owner })
}

/// Releases the current task's lock ownership before it blocks.
pub fn suspend_current() -> bool {
    let owner = current_owner();
    let restore_interrupts = interrupts_enabled();
    unsafe {
        asm!("cli", options(nomem, nostack));
    }
    let suspended = OWNER
        .compare_exchange(owner, UNLOCKED, Ordering::Release, Ordering::Relaxed)
        .is_ok();
    if restore_interrupts {
        unsafe {
            asm!("sti", options(nomem, nostack));
        }
    }
    if suspended {
        crate::smp::power_safe_point();
    }
    suspended
}

/// Reacquires ownership after a task previously suspended it.
pub fn resume_current(suspended: bool) -> Result<(), LockError> {
    if suspended {
        acquire_raw().map(|_| ())?;
    }
    Ok(())
}

/// Reacquires a suspended process-context lock with a finite timer deadline.
/// The returned guard is intentionally forgotten because the original caller
/// retains the matching guard whose Drop will release this ownership.
pub fn resume_current_bounded(suspended: bool, timeout_ticks: u64) -> Result<(), LockError> {
    if suspended {
        let guard = acquire_bounded(timeout_ticks)?;
        core::mem::forget(guard);
    }
    Ok(())
}

/// Explicitly releases ownership before a non-returning task exit.
pub fn release_current() -> bool {
    release_raw(current_owner())
}

/// Releases ownership for a CPU identified by its logical index, including
/// fatal NMI/exception paths where GS may not yet be trustworthy.
pub fn release_cpu(cpu: usize) -> bool {
    if let Some(waiting) = WAITING.get(cpu) {
        waiting.store(false, Ordering::Release);
    }
    release_raw(cpu)
}

impl Drop for KernelLockGuard {
    fn drop(&mut self) {
        let _ = release_raw(self.owner);
    }
}
