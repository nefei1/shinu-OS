use core::{
    cell::UnsafeCell,
    mem::{MaybeUninit, align_of, size_of},
    ptr,
    sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering},
};

use limine::{
    mp::{MP_FLAG_X2APIC, MpInfo, MpRespData},
    request::MpResponse,
};

pub use crate::smp_validation::MAX_CPUS;

use crate::{
    acpi::AcpiInfo,
    apic, cpu, fpu, gdt, interrupts,
    smp_validation::{
        CpuIdentity, CpuState, SmpError, is_valid_transition, madt_processor_matches,
        should_send_reschedule_ipi, validate_cpu_array_pointer, validate_cpu_record_pointer,
        validate_topology,
    },
};

const IA32_GS_BASE: u32 = 0xC000_0101;
const IA32_KERNEL_GS_BASE: u32 = 0xC000_0102;
const AP_CR3_ADDRESS_MASK: u64 = 0x000F_FFFF_FFFF_F000;
const AP_BOOT_INDEX_MASK: u64 = 0xFFF;
const AP_START_TIMEOUT: usize = 20_000_000;
const IPI_ACK_TIMEOUT: usize = 10_000_000;
#[cfg(feature = "smp-test-hooks")]
const AP_TIMEOUT_TEST_HANDSHAKE_TIMEOUT: usize = 20_000_000;

#[repr(C, align(64))]
pub struct CpuLocal {
    self_pointer: usize,
    logical_id: u32,
    processor_uid: u32,
    lapic_id: u32,
    state: AtomicU8,
    interrupt_depth: AtomicUsize,
    ipi_acknowledgements: AtomicU64,
    scheduler_phase: AtomicU8,
    scheduler_timer_count: AtomicU32,
    scheduler_activation_generation: AtomicU64,
    scheduler_online_generation: AtomicU64,
    scheduler_online: AtomicBool,
    reschedule_pending: AtomicBool,
    reschedule_request_generation: AtomicU64,
    reschedule_ack_generation: AtomicU64,
    tlb_request_generation: AtomicU64,
    tlb_ack_generation: AtomicU64,
    irq_fx_scratch: UnsafeCell<fpu::FxState>,
}

pub const IRQ_FX_SCRATCH_OFFSET: usize = core::mem::offset_of!(CpuLocal, irq_fx_scratch);
const _: () = assert!(IRQ_FX_SCRATCH_OFFSET & 0xF == 0);

impl CpuLocal {
    const fn new() -> Self {
        Self {
            self_pointer: 0,
            logical_id: 0,
            processor_uid: 0,
            lapic_id: 0,
            state: AtomicU8::new(CpuState::Empty as u8),
            interrupt_depth: AtomicUsize::new(0),
            ipi_acknowledgements: AtomicU64::new(0),
            scheduler_phase: AtomicU8::new(0),
            scheduler_timer_count: AtomicU32::new(0),
            scheduler_activation_generation: AtomicU64::new(0),
            scheduler_online_generation: AtomicU64::new(0),
            scheduler_online: AtomicBool::new(false),
            reschedule_pending: AtomicBool::new(false),
            reschedule_request_generation: AtomicU64::new(0),
            reschedule_ack_generation: AtomicU64::new(0),
            tlb_request_generation: AtomicU64::new(0),
            tlb_ack_generation: AtomicU64::new(0),
            irq_fx_scratch: UnsafeCell::new(fpu::FxState::initial()),
        }
    }

    pub(crate) fn interrupt_enter(&self) {
        self.interrupt_depth.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn interrupt_exit(&self) {
        let _ = self
            .interrupt_depth
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |depth| {
                depth.checked_sub(1)
            });
    }

    pub(crate) fn in_interrupt_context(&self) -> bool {
        self.interrupt_depth.load(Ordering::Acquire) != 0
    }

    fn state(&self) -> CpuState {
        CpuState::from_raw(self.state.load(Ordering::Acquire))
    }

    fn irq_fx_scratch_ptr(&self) -> *const fpu::FxState {
        self.irq_fx_scratch.get()
    }
}

struct CpuLocalStorage(UnsafeCell<[CpuLocal; MAX_CPUS]>);
unsafe impl Sync for CpuLocalStorage {}

impl CpuLocalStorage {
    const fn new() -> Self {
        Self(UnsafeCell::new([const { CpuLocal::new() }; MAX_CPUS]))
    }
}

struct FallbackScratch(UnsafeCell<fpu::FxState>);
unsafe impl Sync for FallbackScratch {}

static CPU_LOCALS: CpuLocalStorage = CpuLocalStorage::new();
static FALLBACK_IRQ_FX_SCRATCH: FallbackScratch =
    FallbackScratch(UnsafeCell::new(fpu::FxState::initial()));
static CPU_COUNT: AtomicUsize = AtomicUsize::new(1);
static BSP_KERNEL_CR3: AtomicU64 = AtomicU64::new(0);
static IPI_ACK_COUNT: AtomicUsize = AtomicUsize::new(0);
static TLB_SHOOTDOWN_ACK_COUNT: AtomicU64 = AtomicU64::new(0);
static TLB_SHOOTDOWN_RELEASE_GENERATION: [AtomicU64; MAX_CPUS] =
    [const { AtomicU64::new(0) }; MAX_CPUS];
static NEXT_RESCHEDULE_GENERATION: AtomicU64 = AtomicU64::new(1);
static NEXT_SCHEDULER_ACTIVATION_GENERATION: AtomicU64 = AtomicU64::new(1);
static SCHEDULER_ACTIVATION_GENERATION: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "smp-test-hooks")]
static AP_TIMER_FAILURE_TEST_REQUESTED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static AP_TIMER_FAILURE_TEST_AP_FAILED: AtomicBool = AtomicBool::new(false);
static TOPOLOGY_VALID: AtomicBool = AtomicBool::new(false);
// Limine's MP records reside in bootloader-reclaimable memory. The physical
// allocator currently admits only MEMMAP_USABLE ranges, so these pointers stay
// reserved while APs are released through the original MpInfo records.
static MP_INFO_POINTERS: [AtomicUsize; MAX_CPUS] = [const { AtomicUsize::new(0) }; MAX_CPUS];
struct AcpiInfoStorage(UnsafeCell<MaybeUninit<AcpiInfo>>);
unsafe impl Sync for AcpiInfoStorage {}

static ACPI_INFO: AcpiInfoStorage = AcpiInfoStorage(UnsafeCell::new(MaybeUninit::uninit()));
static ACPI_INFO_READY: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static AP_TIMEOUT_TEST_REQUESTED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static AP_TIMEOUT_TEST_AP_ENTERED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static AP_TIMEOUT_TEST_AP_OBSERVED_FAILED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static AP_TIMEOUT_TEST_LATE_ENTRY_REQUESTED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static AP_TIMEOUT_TEST_ALLOW_LATE_ENTRY: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static TLB_ACK_TIMEOUT_TEST_REQUESTED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static TLB_ACK_TIMEOUT_TEST_ARMED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static TLB_ACK_TIMEOUT_TEST_SUPPRESSED_GENERATION: AtomicU64 = AtomicU64::new(0);

#[repr(C)]
struct RawMpRespData {
    flags: u32,
    bsp_lapic_id: u32,
    cpu_count: u64,
    cpus: *const *const MpInfo,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SmpSummary {
    pub discovered_cpus: usize,
    pub online_cpus: usize,
    pub ipi_acknowledgements: usize,
}

fn local_ptr(index: usize) -> *mut CpuLocal {
    unsafe { CPU_LOCALS.0.get().cast::<CpuLocal>().add(index) }
}

fn local_at(index: usize) -> Option<&'static CpuLocal> {
    if index >= MAX_CPUS {
        return None;
    }
    Some(unsafe { &*local_ptr(index) })
}

fn initialize_local(index: usize, processor_uid: u32, lapic_id: u32, state: CpuState) {
    let pointer = local_ptr(index);
    unsafe {
        ptr::addr_of_mut!((*pointer).self_pointer).write(pointer as usize);
        ptr::addr_of_mut!((*pointer).logical_id).write(index as u32);
        ptr::addr_of_mut!((*pointer).processor_uid).write(processor_uid);
        ptr::addr_of_mut!((*pointer).lapic_id).write(lapic_id);
        (*pointer).interrupt_depth.store(0, Ordering::Relaxed);
        (*pointer).ipi_acknowledgements.store(0, Ordering::Relaxed);
        (*pointer).scheduler_phase.store(0, Ordering::Relaxed);
        (*pointer).scheduler_timer_count.store(0, Ordering::Relaxed);
        (*pointer)
            .scheduler_activation_generation
            .store(0, Ordering::Relaxed);
        (*pointer)
            .scheduler_online_generation
            .store(0, Ordering::Relaxed);
        (*pointer).scheduler_online.store(false, Ordering::Relaxed);
        (*pointer)
            .reschedule_pending
            .store(false, Ordering::Relaxed);
        (*pointer)
            .reschedule_request_generation
            .store(0, Ordering::Relaxed);
        (*pointer)
            .reschedule_ack_generation
            .store(0, Ordering::Relaxed);
        (*pointer)
            .tlb_request_generation
            .store(0, Ordering::Relaxed);
        (*pointer).tlb_ack_generation.store(0, Ordering::Relaxed);
        (*pointer).state.store(state as u8, Ordering::Release);
    }
}

fn read_msr(index: u32) -> u64 {
    let low: u32;
    let high: u32;
    unsafe {
        core::arch::asm!(
            "rdmsr",
            in("ecx") index,
            out("eax") low,
            out("edx") high,
            options(nomem, nostack, preserves_flags),
        );
    }
    ((high as u64) << 32) | low as u64
}

fn write_msr(index: u32, value: u64) {
    unsafe {
        core::arch::asm!(
            "wrmsr",
            in("ecx") index,
            in("eax") value as u32,
            in("edx") (value >> 32) as u32,
            options(nomem, nostack, preserves_flags),
        );
    }
}

/// Installs the current CPU's GS-based kernel-local anchor.
///
/// IA32_KERNEL_GS_BASE is kept at zero for the current user ABI. Interrupt
/// entry swaps GS only when the interrupted CS has user privilege.
fn install_current_cpu(index: usize) -> bool {
    let Some(local) = local_at(index) else {
        return false;
    };
    let pointer = local as *const CpuLocal as u64;
    if pointer == 0 || pointer & 0x3F != 0 {
        return false;
    }

    write_msr(IA32_GS_BASE, pointer);
    write_msr(IA32_KERNEL_GS_BASE, 0);
    current_cpu_index() == Some(index)
}

/// Returns the current CPU-local record after validating the GS anchor.
pub fn current_cpu() -> Option<&'static CpuLocal> {
    // Read GS_BASE before dereferencing it. Early boot and AP entry can run
    // before this CPU has installed its private GS anchor; blindly loading
    // GS:[0] in that state could fault on an unrelated bootloader base.
    let pointer = read_msr(IA32_GS_BASE) as usize;
    if pointer == 0 {
        return None;
    }

    let start = CPU_LOCALS.0.get() as usize;
    let length = size_of::<CpuLocal>() * MAX_CPUS;
    let end = start.checked_add(length)?;
    if pointer < start || pointer >= end || (pointer - start) % size_of::<CpuLocal>() != 0 {
        return None;
    }

    let local = unsafe { &*(pointer as *const CpuLocal) };
    (local.self_pointer == pointer).then_some(local)
}

pub fn current_cpu_index() -> Option<usize> {
    current_cpu().map(|local| local.logical_id as usize)
}

/// Restore a damaged kernel GS anchor using CPUID's local APIC identity.
/// This routine is called only from the IRQ entry fallback, before any
/// GS-relative access is trusted.
#[unsafe(no_mangle)]
pub extern "C" fn shinu_recover_kernel_gs() -> u64 {
    // Use CPUID's xAPIC ID only. This entry runs from an interrupt with the
    // interrupted address space active, so it must not depend on LAPIC MMIO.
    let lapic_id = unsafe { core::arch::x86_64::__cpuid(1).ebx >> 24 };
    let mut matched = None;
    let mut same_id = 0u64;
    let mut published = 0u64;
    let mut id_sum = 0u64;
    let mut logical_sum = 0u64;
    for index in 0..MAX_CPUS {
        // SAFETY: CPU_LOCALS is a fixed, statically allocated array; every
        // element is initialized by CpuLocal::new before any AP is released.
        let local = unsafe { &*local_ptr(index) };
        if local.state() != CpuState::Empty {
            published += 1;
        }
        id_sum = id_sum.wrapping_add(u64::from(local.lapic_id));
        logical_sum = logical_sum.wrapping_add(u64::from(local.logical_id));
        if local.lapic_id == lapic_id {
            same_id += 1;
            if local.logical_id == index as u32 && local.state() != CpuState::Empty {
                if matched.is_some() {
                    return 0xD000_0000_0000_0000
                        | ((lapic_id as u64) << 32)
                        | (same_id << 24)
                        | (published << 16)
                        | ((id_sum & 0xFF) << 8)
                        | (logical_sum & 0xFF);
                }
                matched = Some(index);
            }
        }
    }
    let Some(index) = matched else {
        return 0xD000_0000_0000_0000
            | ((lapic_id as u64) << 32)
            | (same_id << 24)
            | (published << 16)
            | ((id_sum & 0xFF) << 8)
            | (logical_sum & 0xFF);
    };
    let address = local_ptr(index) as usize;
    // SAFETY: the unique matching record was validated by its published
    // state, logical index, and hardware APIC identity above.
    unsafe {
        ptr::addr_of_mut!((*local_ptr(index)).self_pointer).write(address);
    }
    write_msr(IA32_GS_BASE, address as u64);
    address as u64
}

/// Returns a bounded diagnostic snapshot of the current CPU-local GS anchor.
/// The pointer is dereferenced only after proving it identifies an array slot.
#[cfg(feature = "smp-test-hooks")]
pub(crate) fn debug_gs_anchor() -> (usize, usize) {
    let pointer = read_msr(IA32_GS_BASE) as usize;
    let start = CPU_LOCALS.0.get() as usize;
    let length = size_of::<CpuLocal>() * MAX_CPUS;
    let end = start.saturating_add(length);
    let valid = pointer >= start && pointer < end && (pointer - start) % size_of::<CpuLocal>() == 0;
    let first_word = if valid {
        unsafe { (pointer as *const usize).read_volatile() }
    } else {
        0
    };
    (pointer, first_word)
}

pub fn irq_fx_scratch_ptr() -> *const fpu::FxState {
    current_cpu()
        .map(CpuLocal::irq_fx_scratch_ptr)
        .unwrap_or_else(|| FALLBACK_IRQ_FX_SCRATCH.0.get())
}

pub fn handle_ipi() {
    if let Some(local) = current_cpu() {
        if local.state() == CpuState::Online {
            let index = local.logical_id as usize;
            #[cfg(feature = "smp-test-hooks")]
            crate::power::record_ap_test_ipi(index);
            #[cfg(feature = "smp-test-hooks")]
            let stale_power_ipi_test_ack =
                if index > 0 && index < MAX_CPUS && POWER_GENERATION.load(Ordering::Acquire) == 0 {
                    let bit = 1u64 << index;
                    STALE_POWER_IPI_PENDING_MASK.fetch_and(!bit, Ordering::AcqRel) & bit != 0
                } else {
                    false
                };
            if index > 0
                && index < MAX_CPUS
                && POWER_CPU_QUIESCENT_GENERATION[index].load(Ordering::Acquire) != 0
            {
                // A parked AP accepts the release notification through the
                // common interrupt epilogue, but must not run TLB or scheduler
                // work while the BSP owns the firmware transition.
                return;
            }
            let request = local.tlb_request_generation.load(Ordering::Acquire);
            let acknowledged = local.tlb_ack_generation.load(Ordering::Acquire);
            if request != acknowledged {
                unsafe {
                    let root: u64;
                    core::arch::asm!("mov {}, cr3", out(reg) root, options(nomem, nostack, preserves_flags));
                    core::arch::asm!("mov cr3, {}", in(reg) root, options(nomem, nostack, preserves_flags));
                }
                #[cfg(feature = "smp-test-hooks")]
                let suppress_ack = {
                    if TLB_ACK_TIMEOUT_TEST_ARMED.swap(false, Ordering::AcqRel) {
                        TLB_ACK_TIMEOUT_TEST_SUPPRESSED_GENERATION
                            .store(request, Ordering::Release);
                    }
                    TLB_ACK_TIMEOUT_TEST_SUPPRESSED_GENERATION.load(Ordering::Acquire) == request
                };
                #[cfg(not(feature = "smp-test-hooks"))]
                let suppress_ack = false;
                if !suppress_ack {
                    local.tlb_ack_generation.store(request, Ordering::Release);
                    TLB_SHOOTDOWN_ACK_COUNT.fetch_add(1, Ordering::AcqRel);
                }
                // Keep the target CPU out of user mode until the caller has
                // finished changing the page tables. This closes the window
                // between acknowledging the invalidation and removing PTEs.
                while TLB_SHOOTDOWN_RELEASE_GENERATION[index].load(Ordering::Acquire) != request {
                    core::hint::spin_loop();
                }
                // A failed shootdown makes this CPU permanently unsafe to
                // schedule: it may still hold translations for live mappings.
                if local.state() != CpuState::Online {
                    offline_halt();
                }
            }
            local.ipi_acknowledgements.fetch_add(1, Ordering::Release);
            #[cfg(feature = "smp-test-hooks")]
            if stale_power_ipi_test_ack {
                STALE_POWER_IPI_ACK_MASK.fetch_or(1u64 << index, Ordering::Release);
            }
        }
    }
}

fn use_bsp_only(processor_id: u32, lapic_id: u8) {
    for pointer in &MP_INFO_POINTERS {
        pointer.store(0, Ordering::Relaxed);
    }
    initialize_local(0, processor_id, lapic_id as u32, CpuState::Online);
    CPU_COUNT.store(1, Ordering::Release);
    IPI_ACK_COUNT.store(0, Ordering::Release);
    TOPOLOGY_VALID.store(false, Ordering::Release);
    let _ = install_current_cpu(0);
}

/// Validates the complete Limine MP response before making any AP releasable.
/// A malformed or unsupported response leaves a fully initialized BSP-only
/// CPU-local context and never releases a secondary processor.
pub fn initialize_bsp(
    response: Option<&MpResponse>,
    observed_lapic_id: Option<u8>,
) -> Result<usize, SmpError> {
    unsafe {
        core::arch::asm!("cli", options(nomem, nostack));
    }
    // AP entry must use the same kernel page-table root as the BSP before
    // touching shared per-CPU statics. The root is packed into Limine's
    // per-AP extra argument below; low 12 bits carry the logical CPU index.
    let active_cr3: u64;
    unsafe {
        core::arch::asm!(
            "mov {}, cr3",
            out(reg) active_cr3,
            options(nomem, nostack, preserves_flags),
        );
    }
    BSP_KERNEL_CR3.store(active_cr3 & AP_CR3_ADDRESS_MASK, Ordering::Release);
    let Some(observed) = observed_lapic_id else {
        use_bsp_only(0, 0);
        return Err(SmpError::LocalApicIdentityUnavailable);
    };

    let Some(response) = response else {
        use_bsp_only(0, observed);
        return Ok(1);
    };

    let data: &MpRespData = &**response;
    let raw = data as *const MpRespData as *const RawMpRespData;
    let flags = unsafe { ptr::addr_of!((*raw).flags).read_volatile() };
    let bsp_lapic_id = unsafe { ptr::addr_of!((*raw).bsp_lapic_id).read_volatile() };
    let cpu_count = unsafe { ptr::addr_of!((*raw).cpu_count).read_volatile() };
    let cpus = unsafe { ptr::addr_of!((*raw).cpus).read_volatile() };

    if flags & (MP_FLAG_X2APIC as u32) != 0 {
        use_bsp_only(0, observed);
        return Err(SmpError::X2ApicEnabled);
    }
    if cpu_count == 0 || cpu_count as usize > MAX_CPUS {
        use_bsp_only(0, observed);
        return Err(SmpError::InvalidCpuCount);
    }
    if validate_cpu_array_pointer(
        cpus.is_null(),
        (cpus as usize) % align_of::<*const MpInfo>() == 0,
    )
    .is_err()
    {
        use_bsp_only(0, observed);
        return Err(SmpError::NullCpuArray);
    }
    if bsp_lapic_id > u8::MAX as u32 || bsp_lapic_id != observed as u32 {
        use_bsp_only(0, observed);
        return Err(SmpError::BootstrapIdentityMismatch);
    }

    let count = cpu_count as usize;
    let mut identities = [CpuIdentity::default(); MAX_CPUS];
    let mut pointers = [0usize; MAX_CPUS];

    for index in 0..count {
        let info = unsafe { ptr::read_volatile(cpus.add(index)) };
        if validate_cpu_record_pointer(info.is_null(), (info as usize) % align_of::<MpInfo>() == 0)
            .is_err()
        {
            use_bsp_only(0, observed);
            return Err(SmpError::NullCpuRecord);
        }

        let processor_uid = unsafe { ptr::addr_of!((*info).processor_id).read_volatile() };
        let lapic_id = unsafe { ptr::addr_of!((*info).lapic_id).read_volatile() };
        identities[index] = CpuIdentity {
            processor_uid,
            lapic_id,
        };
        pointers[index] = info as usize;
    }

    let bsp_index = match validate_topology(&identities[..count], bsp_lapic_id, observed, false) {
        Ok(index) => index,
        Err(error) => {
            use_bsp_only(0, observed);
            return Err(error);
        }
    };

    let bsp_identity = identities[bsp_index];
    let bsp_pointer = pointers[bsp_index];
    initialize_local(
        0,
        bsp_identity.processor_uid,
        bsp_identity.lapic_id,
        CpuState::Online,
    );
    MP_INFO_POINTERS[0].store(bsp_pointer, Ordering::Relaxed);

    let mut logical_index = 1usize;
    for index in 0..count {
        if index == bsp_index {
            continue;
        }
        let identity = identities[index];
        initialize_local(
            logical_index,
            identity.processor_uid,
            identity.lapic_id,
            CpuState::Discovered,
        );
        MP_INFO_POINTERS[logical_index].store(pointers[index], Ordering::Relaxed);
        logical_index += 1;
    }

    CPU_COUNT.store(count, Ordering::Release);
    IPI_ACK_COUNT.store(0, Ordering::Release);
    TOPOLOGY_VALID.store(true, Ordering::Release);

    if !install_current_cpu(0) {
        use_bsp_only(0, observed);
        return Err(SmpError::LocalApicIdentityUnavailable);
    }

    Ok(count)
}

fn acpi_topology_matches(info: &AcpiInfo) -> bool {
    let count = CPU_COUNT.load(Ordering::Acquire);
    let madt_count = (info.processor_apic_count as usize).min(info.processor_apics.len());

    for index in 0..count {
        let Some(local) = local_at(index) else {
            return false;
        };

        let mut matching = None;
        for entry in info.processor_apics[..madt_count].iter().flatten() {
            if entry.processor_uid as u32 == local.processor_uid
                || entry.apic_id as u32 == local.lapic_id
            {
                if matching.replace(entry).is_some() {
                    return false;
                }
            }
        }

        if let Some(entry) = matching {
            if !madt_processor_matches(
                local.processor_uid,
                local.lapic_id,
                entry.processor_uid as u32,
                entry.apic_id as u32,
                entry.flags,
            ) {
                return false;
            }
        }
    }

    true
}

fn transition_cpu_state(local: &CpuLocal, from: CpuState, to: CpuState) -> bool {
    is_valid_transition(from, to)
        && local
            .state
            .compare_exchange(from as u8, to as u8, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
}

fn fail_cpu(index: usize) {
    if let Some(local) = local_at(index) {
        local.scheduler_online.store(false, Ordering::Release);
        local.scheduler_phase.store(0, Ordering::Release);
        local
            .scheduler_online_generation
            .store(0, Ordering::Release);
        local.reschedule_pending.store(false, Ordering::Release);
        let request = local.reschedule_request_generation.load(Ordering::Acquire);
        local
            .reschedule_ack_generation
            .store(request, Ordering::Release);
        let mut current = local.state();
        loop {
            if !is_valid_transition(current, CpuState::Failed) {
                break;
            }
            match local.state.compare_exchange(
                current as u8,
                CpuState::Failed as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => current = CpuState::from_raw(actual),
            }
        }
    }
}

/// Enables the AP timer-failure scenario only in the isolated test kernel.
pub fn set_ap_timer_failure_test_requested(requested: bool) {
    #[cfg(feature = "smp-test-hooks")]
    AP_TIMER_FAILURE_TEST_REQUESTED.store(requested, Ordering::Release);
    #[cfg(not(feature = "smp-test-hooks"))]
    let _ = requested;
}

/// Reports whether the isolated AP timer-failure scenario reached degraded BSP-only operation.
pub fn finish_ap_timer_failure_test() -> Option<bool> {
    #[cfg(feature = "smp-test-hooks")]
    {
        if !AP_TIMER_FAILURE_TEST_REQUESTED.load(Ordering::Acquire) {
            return None;
        }
        return Some(
            CPU_COUNT.load(Ordering::Acquire) == 2
                && AP_TIMER_FAILURE_TEST_AP_FAILED.load(Ordering::Acquire)
                && cpu_failed(1)
                && scheduler_online_cpu_count() == 1,
        );
    }
    #[cfg(not(feature = "smp-test-hooks"))]
    {
        None
    }
}

fn force_ap_timer_failure(index: usize) -> bool {
    #[cfg(feature = "smp-test-hooks")]
    {
        return index == 1 && AP_TIMER_FAILURE_TEST_REQUESTED.load(Ordering::Acquire);
    }
    #[cfg(not(feature = "smp-test-hooks"))]
    {
        let _ = index;
        false
    }
}

const POWER_PHASE_IDLE: u8 = 0;
const POWER_PHASE_REQUESTED: u8 = 1;
const POWER_PHASE_RELEASING: u8 = 2;
const POWER_CPU_IDLE: u8 = 0;
const POWER_CPU_REQUESTED: u8 = 1;
const POWER_CPU_ENTERING: u8 = 2;
const POWER_CPU_PARKED: u8 = 3;
const POWER_CPU_RELEASED: u8 = 4;
const POWER_CPU_FAILED: u8 = 5;
const POWER_CPU_RESTORE_FAILED: u8 = 6;

static POWER_PHASE: AtomicU8 = AtomicU8::new(POWER_PHASE_IDLE);
static POWER_GENERATION: AtomicU64 = AtomicU64::new(0);
static POWER_TARGET_MASK: AtomicU64 = AtomicU64::new(0);
static POWER_CPU_REQUEST_GENERATION: [AtomicU64; MAX_CPUS] =
    [const { AtomicU64::new(0) }; MAX_CPUS];
static POWER_CPU_STATE: [AtomicU8; MAX_CPUS] = [const { AtomicU8::new(POWER_CPU_IDLE) }; MAX_CPUS];
static POWER_CPU_QUIESCENT_GENERATION: [AtomicU64; MAX_CPUS] =
    [const { AtomicU64::new(0) }; MAX_CPUS];
static POWER_CPU_RELEASED_GENERATION: [AtomicU64; MAX_CPUS] =
    [const { AtomicU64::new(0) }; MAX_CPUS];
#[cfg(feature = "smp-test-hooks")]
static STALE_POWER_IPI_PENDING_MASK: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "smp-test-hooks")]
static STALE_POWER_IPI_ACK_MASK: AtomicU64 = AtomicU64::new(0);

/// Starts a generation-tagged rendezvous with every online AP, including
/// processors that are online but not eligible for scheduler task placement.
/// The BSP is deliberately excluded from the target mask.
pub fn begin_power_quiescence(generation: u64) -> u64 {
    let mut target_mask = 0u64;
    let count = CPU_COUNT.load(Ordering::Acquire).min(MAX_CPUS);
    for index in 1..count {
        if local_at(index).is_some_and(|local| local.state() == CpuState::Online) {
            target_mask |= 1u64 << index;
        }
    }
    POWER_GENERATION.store(generation, Ordering::Relaxed);
    POWER_TARGET_MASK.store(target_mask, Ordering::Relaxed);
    for index in 1..count {
        if target_mask & (1u64 << index) != 0 {
            POWER_CPU_QUIESCENT_GENERATION[index].store(0, Ordering::Relaxed);
            POWER_CPU_RELEASED_GENERATION[index].store(0, Ordering::Relaxed);
            POWER_CPU_REQUEST_GENERATION[index].store(generation, Ordering::Release);
            POWER_CPU_STATE[index].store(POWER_CPU_REQUESTED, Ordering::Release);
        }
    }
    POWER_PHASE.store(POWER_PHASE_REQUESTED, Ordering::Release);
    for index in 1..count {
        if target_mask & (1u64 << index) != 0 {
            if let Some(local) = local_at(index) {
                // The local APIC ICR is shared by every destination. Serialize
                // each bounded send so a later AP is not silently skipped while
                // the previous IPI is still in delivery.
                let _ = apic::send_fixed_ipi(local.lapic_id as u8, interrupts::IPI_VECTOR);
            }
        }
    }
    target_mask
}

/// Returns the AP mask that has saved local interrupt state and entered its park loop.
pub fn power_quiescent_mask(generation: u64) -> u64 {
    if POWER_GENERATION.load(Ordering::Acquire) != generation {
        return 0;
    }
    let mut mask = 0u64;
    for index in 1..CPU_COUNT.load(Ordering::Acquire).min(MAX_CPUS) {
        if POWER_CPU_QUIESCENT_GENERATION[index].load(Ordering::Acquire) == generation {
            mask |= 1u64 << index;
        }
    }
    mask
}

/// Cancels a rendezvous and notifies every targeted AP, including late entrants.
pub fn begin_power_release(generation: u64) -> u64 {
    if POWER_GENERATION.load(Ordering::Acquire) != generation {
        return 0;
    }
    let mask = POWER_TARGET_MASK.load(Ordering::Acquire);
    POWER_PHASE.store(POWER_PHASE_RELEASING, Ordering::Release);
    for index in 1..CPU_COUNT.load(Ordering::Acquire).min(MAX_CPUS) {
        if mask & (1u64 << index) != 0 {
            if let Some(local) = local_at(index) {
                let _ = apic::send_fixed_ipi(local.lapic_id as u8, interrupts::IPI_VECTOR);
            }
        }
    }
    mask
}

/// Returns APs that restored their local APIC state or never entered the park state.
pub fn power_released_mask(generation: u64) -> u64 {
    if POWER_GENERATION.load(Ordering::Acquire) != generation {
        return 0;
    }
    let mut mask = 0u64;
    for index in 1..CPU_COUNT.load(Ordering::Acquire).min(MAX_CPUS) {
        if POWER_CPU_RELEASED_GENERATION[index].load(Ordering::Acquire) == generation
            || (POWER_CPU_REQUEST_GENERATION[index].load(Ordering::Acquire) == generation
                && POWER_CPU_STATE[index].load(Ordering::Acquire) == POWER_CPU_FAILED)
        {
            mask |= 1u64 << index;
        }
    }
    mask
}

/// Sends a post-cancellation IPI and verifies that every targeted AP
/// handles it with no active power generation and remains scheduler-eligible.
#[cfg(feature = "smp-test-hooks")]
pub fn verify_stale_power_ipi_for_test(target_mask: u64, timeout_ticks: u64) -> bool {
    if POWER_GENERATION.load(Ordering::Acquire) != 0 {
        return false;
    }
    let mask = target_mask & !1;
    if mask == 0 {
        return true;
    }
    STALE_POWER_IPI_ACK_MASK.fetch_and(!mask, Ordering::AcqRel);
    STALE_POWER_IPI_PENDING_MASK.store(mask, Ordering::Release);
    for index in 1..CPU_COUNT.load(Ordering::Acquire).min(MAX_CPUS) {
        if mask & (1u64 << index) == 0 {
            continue;
        }
        let Some(local) = local_at(index) else {
            STALE_POWER_IPI_PENDING_MASK.fetch_and(!mask, Ordering::AcqRel);
            return false;
        };
        if apic::send_fixed_ipi(local.lapic_id as u8, interrupts::IPI_VECTOR).is_err() {
            STALE_POWER_IPI_PENDING_MASK.fetch_and(!mask, Ordering::AcqRel);
            return false;
        }
    }
    let deadline = crate::clock::ticks().saturating_add(timeout_ticks);
    loop {
        if STALE_POWER_IPI_ACK_MASK.load(Ordering::Acquire) & mask == mask {
            STALE_POWER_IPI_PENDING_MASK.fetch_and(!mask, Ordering::AcqRel);
            for index in 1..CPU_COUNT.load(Ordering::Acquire).min(MAX_CPUS) {
                if mask & (1u64 << index) != 0
                    && (POWER_CPU_STATE[index].load(Ordering::Acquire) != POWER_CPU_IDLE
                        || POWER_CPU_QUIESCENT_GENERATION[index].load(Ordering::Acquire) != 0)
                {
                    return false;
                }
            }
            return true;
        }
        if crate::clock::ticks() >= deadline {
            STALE_POWER_IPI_PENDING_MASK.fetch_and(!mask, Ordering::AcqRel);
            return false;
        }
        crate::scheduler::sleep_ticks(1);
    }
}

/// Ends a fully acknowledged cancellation generation.
pub fn finish_power_quiescence(generation: u64) {
    if POWER_GENERATION.load(Ordering::Acquire) != generation {
        return;
    }
    POWER_PHASE.store(POWER_PHASE_IDLE, Ordering::Release);
    #[cfg(feature = "smp-test-hooks")]
    crate::power::clear_ap_ack_test();
    for index in 1..CPU_COUNT.load(Ordering::Acquire).min(MAX_CPUS) {
        POWER_CPU_REQUEST_GENERATION[index].store(0, Ordering::Relaxed);
        POWER_CPU_STATE[index].store(POWER_CPU_IDLE, Ordering::Relaxed);
        POWER_CPU_QUIESCENT_GENERATION[index].store(0, Ordering::Relaxed);
        POWER_CPU_RELEASED_GENERATION[index].store(0, Ordering::Relaxed);
    }
    POWER_TARGET_MASK.store(0, Ordering::Relaxed);
    POWER_GENERATION.store(0, Ordering::Release);
}

/// Called only at outermost interrupt, lock-release, or preemption safe points.
/// The park loop never runs scheduler or filesystem work and only accepts a
/// matching release generation.
pub(crate) fn power_safe_point() {
    let flags: u64;
    unsafe {
        core::arch::asm!("pushfq", "pop {}", out(reg) flags, options(nomem, preserves_flags));
        core::arch::asm!("cli", options(nomem, nostack));
    }
    let restore_interrupts = flags & (1 << 9) != 0;
    let Some(local) = current_cpu() else {
        if restore_interrupts {
            unsafe {
                core::arch::asm!("sti", options(nomem, nostack));
            }
        }
        return;
    };
    let index = local.logical_id as usize;
    if index == 0 || index >= MAX_CPUS {
        if restore_interrupts {
            unsafe {
                core::arch::asm!("sti", options(nomem, nostack));
            }
        }
        return;
    }
    if local.in_interrupt_context() {
        #[cfg(feature = "smp-test-hooks")]
        crate::power::record_ap_nested_safe_point_deferred(index);
        if restore_interrupts {
            unsafe {
                core::arch::asm!("sti", options(nomem, nostack));
            }
        }
        return;
    }
    if crate::kernel_lock::is_owned_by_current_cpu() || crate::kernel_lock::current_is_waiting() {
        #[cfg(feature = "smp-test-hooks")]
        crate::power::record_ap_lock_safe_point_deferred(index);
        if restore_interrupts {
            unsafe {
                core::arch::asm!("sti", options(nomem, nostack));
            }
        }
        return;
    }
    if crate::scheduler::preemption_disabled_current() {
        if restore_interrupts {
            unsafe {
                core::arch::asm!("sti", options(nomem, nostack));
            }
        }
        return;
    }

    let generation = POWER_CPU_REQUEST_GENERATION[index].load(Ordering::Acquire);
    if generation == 0
        || POWER_GENERATION.load(Ordering::Acquire) != generation
        || POWER_TARGET_MASK.load(Ordering::Acquire) & (1u64 << index) == 0
    {
        if restore_interrupts {
            unsafe {
                core::arch::asm!("sti", options(nomem, nostack));
            }
        }
        return;
    }

    let state = POWER_CPU_STATE[index].load(Ordering::Acquire);
    let phase = POWER_PHASE.load(Ordering::Acquire);
    if phase == POWER_PHASE_RELEASING {
        if state == POWER_CPU_PARKED || state == POWER_CPU_ENTERING {
            if restore_interrupts {
                unsafe {
                    core::arch::asm!("sti", options(nomem, nostack));
                }
            }
            return;
        }
        if state == POWER_CPU_REQUESTED || state == POWER_CPU_FAILED {
            // A CPU that failed before publishing PARKED never entered the
            // quiescent state, so it needs no APIC restoration rendezvous.
            POWER_CPU_STATE[index].store(POWER_CPU_RELEASED, Ordering::Release);
            POWER_CPU_RELEASED_GENERATION[index].store(generation, Ordering::Release);
        }
        if restore_interrupts {
            unsafe {
                core::arch::asm!("sti", options(nomem, nostack));
            }
        }
        return;
    }
    if phase != POWER_PHASE_REQUESTED || state != POWER_CPU_REQUESTED {
        if restore_interrupts {
            unsafe {
                core::arch::asm!("sti", options(nomem, nostack));
            }
        }
        return;
    }
    #[cfg(feature = "smp-test-hooks")]
    if crate::power::suppress_ap_ack_for_test(index) {
        if restore_interrupts {
            unsafe {
                core::arch::asm!("sti", options(nomem, nostack));
            }
        }
        return;
    }
    if POWER_CPU_REQUEST_GENERATION[index].load(Ordering::Acquire) != generation
        || POWER_PHASE.load(Ordering::Acquire) != POWER_PHASE_REQUESTED
        || POWER_CPU_STATE[index]
            .compare_exchange(
                POWER_CPU_REQUESTED,
                POWER_CPU_ENTERING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
    {
        if restore_interrupts {
            unsafe {
                core::arch::asm!("sti", options(nomem, nostack));
            }
        }
        return;
    }

    let saved = match apic::quiesce_local_apic() {
        Ok(saved) => saved,
        Err(_) => {
            POWER_CPU_STATE[index].store(POWER_CPU_FAILED, Ordering::Release);
            if restore_interrupts {
                unsafe {
                    core::arch::asm!("sti", options(nomem, nostack));
                }
            }
            return;
        }
    };

    if POWER_PHASE.load(Ordering::Acquire) != POWER_PHASE_REQUESTED
        || POWER_GENERATION.load(Ordering::Acquire) != generation
    {
        if apic::restore_local_apic(saved).is_err() {
            // This CPU had already changed local interrupt state. It must not
            // be counted as released; the BSP will enter the fatal release path.
            POWER_CPU_STATE[index].store(POWER_CPU_RESTORE_FAILED, Ordering::Release);
            loop {
                unsafe {
                    core::arch::asm!("cli", "hlt", options(nomem, nostack));
                }
            }
        }
        POWER_CPU_STATE[index].store(POWER_CPU_RELEASED, Ordering::Release);
        POWER_CPU_RELEASED_GENERATION[index].store(generation, Ordering::Release);
        if restore_interrupts {
            unsafe {
                core::arch::asm!("sti", options(nomem, nostack));
            }
        }
        return;
    }

    // Publish PARKED before the acknowledgement. The BSP may proceed as soon
    // as the generation becomes visible, so no work may remain before this point.
    POWER_CPU_STATE[index].store(POWER_CPU_PARKED, Ordering::Release);
    POWER_CPU_QUIESCENT_GENERATION[index].store(generation, Ordering::Release);
    loop {
        if POWER_PHASE.load(Ordering::Acquire) == POWER_PHASE_RELEASING
            && POWER_GENERATION.load(Ordering::Acquire) == generation
        {
            break;
        }
        // STI; HLT is atomic with respect to the release IPI's wakeup.
        unsafe {
            core::arch::asm!("sti", "hlt", options(nomem, nostack));
        }
        unsafe {
            core::arch::asm!("cli", options(nomem, nostack));
        }
    }

    if apic::restore_local_apic(saved).is_err() {
        POWER_CPU_STATE[index].store(POWER_CPU_RESTORE_FAILED, Ordering::Release);
        loop {
            unsafe {
                core::arch::asm!("cli", "hlt", options(nomem, nostack));
            }
        }
    }
    #[cfg(feature = "smp-test-hooks")]
    if crate::power::suppress_ap_release_ack_for_test() {
        POWER_CPU_STATE[index].store(POWER_CPU_RESTORE_FAILED, Ordering::Release);
        loop {
            unsafe {
                core::arch::asm!("cli", "hlt", options(nomem, nostack));
            }
        }
    }
    // Stop suppressing ordinary IPI work only after the APIC state is restored.
    // The release acknowledgement is published afterwards, so the BSP cannot
    // consider this CPU released while it can still discard a TLB/reschedule IPI.
    POWER_CPU_QUIESCENT_GENERATION[index].store(0, Ordering::Release);
    POWER_CPU_STATE[index].store(POWER_CPU_RELEASED, Ordering::Release);
    POWER_CPU_RELEASED_GENERATION[index].store(generation, Ordering::Release);
    if restore_interrupts {
        unsafe {
            core::arch::asm!("sti", options(nomem, nostack));
        }
    }
}

const AP_SCHEDULER_CALIBRATE: u8 = 1;
const AP_SCHEDULER_TIMER_READY: u8 = 2;
const AP_SCHEDULER_START: u8 = 3;
const AP_SCHEDULER_TIMER_STARTED: u8 = 4;
const AP_SCHEDULER_ONLINE: u8 = 5;
const AP_SCHEDULER_TIMEOUT: usize = 2_000_000_000;

pub fn scheduler_online(index: usize) -> bool {
    local_at(index).is_some_and(|local| {
        local.state() == CpuState::Online && local.scheduler_online.load(Ordering::Acquire)
    })
}

pub fn cpu_failed(index: usize) -> bool {
    local_at(index).is_some_and(|local| local.state() == CpuState::Failed)
}

pub fn tlb_shootdown_acknowledgements() -> u64 {
    TLB_SHOOTDOWN_ACK_COUNT.load(Ordering::Acquire)
}

pub fn set_tlb_ack_timeout_test_requested(requested: bool) {
    #[cfg(feature = "smp-test-hooks")]
    {
        TLB_ACK_TIMEOUT_TEST_REQUESTED.store(requested, Ordering::Release);
        TLB_ACK_TIMEOUT_TEST_ARMED.store(false, Ordering::Release);
        TLB_ACK_TIMEOUT_TEST_SUPPRESSED_GENERATION.store(0, Ordering::Release);
    }
    #[cfg(not(feature = "smp-test-hooks"))]
    let _ = requested;
}

#[cfg(feature = "smp-test-hooks")]
pub fn tlb_ack_timeout_test_requested() -> bool {
    TLB_ACK_TIMEOUT_TEST_REQUESTED.load(Ordering::Acquire)
}

#[cfg(feature = "smp-test-hooks")]
pub fn arm_tlb_ack_timeout_test() -> bool {
    if !TLB_ACK_TIMEOUT_TEST_REQUESTED.load(Ordering::Acquire)
        || CPU_COUNT.load(Ordering::Acquire) < 2
        || scheduler_online_cpu_count() < 2
    {
        return false;
    }
    TLB_ACK_TIMEOUT_TEST_SUPPRESSED_GENERATION.store(0, Ordering::Release);
    TLB_ACK_TIMEOUT_TEST_ARMED.store(true, Ordering::Release);
    true
}

#[cfg(feature = "smp-test-hooks")]
pub fn tlb_ack_timeout_test_suppressed() -> bool {
    TLB_ACK_TIMEOUT_TEST_SUPPRESSED_GENERATION.load(Ordering::Acquire) != 0
}

pub fn scheduler_online_cpu_count() -> usize {
    (0..CPU_COUNT.load(Ordering::Acquire))
        .filter(|&index| scheduler_online(index))
        .count()
}

pub fn scheduler_online_cpu_mask() -> u64 {
    let mut mask = 0u64;
    for index in 0..CPU_COUNT.load(Ordering::Acquire).min(MAX_CPUS) {
        if scheduler_online(index) {
            mask |= 1u64 << index;
        }
    }
    mask
}

pub fn set_bsp_scheduler_online(online: bool) {
    if let Some(local) = local_at(0) {
        local.scheduler_online.store(online, Ordering::Release);
    }
}

fn request_reschedule(local: &CpuLocal) {
    let generation = NEXT_RESCHEDULE_GENERATION.fetch_add(1, Ordering::Relaxed);
    local
        .reschedule_request_generation
        .store(generation, Ordering::Release);
    local.reschedule_pending.store(true, Ordering::Release);
}

pub fn send_reschedule_ipi(index: usize) -> bool {
    let Some(local) = local_at(index) else {
        return false;
    };
    if !scheduler_online(index) {
        return false;
    }
    request_reschedule(local);
    if !should_send_reschedule_ipi(current_cpu_index(), index) {
        return true;
    }
    apic::try_send_fixed_ipi(local.lapic_id as u8, interrupts::IPI_VECTOR)
}

pub fn mark_current_reschedule_pending() {
    if let Some(local) = current_cpu() {
        request_reschedule(local);
    }
}

pub fn take_reschedule_pending() -> bool {
    current_cpu().is_some_and(|local| {
        let index = local.logical_id as usize;
        if index < MAX_CPUS && POWER_CPU_QUIESCENT_GENERATION[index].load(Ordering::Acquire) != 0 {
            return false;
        }
        if !local.reschedule_pending.swap(false, Ordering::AcqRel) {
            return false;
        }
        let request = local.reschedule_request_generation.load(Ordering::Acquire);
        let acknowledged = local.reschedule_ack_generation.load(Ordering::Acquire);
        if request == acknowledged {
            return false;
        }
        local
            .reschedule_ack_generation
            .store(request, Ordering::Release);
        true
    })
}

fn report_tlb_shootdown_failure(
    reason: &[u8],
    cpu_index: usize,
    generation: u64,
    lapic_id: Option<u32>,
) {
    crate::serial_write(b"SHINU_TLB_SHOOTDOWN_FAILURE reason=");
    crate::serial_write(reason);
    crate::serial_write(b" cpu_index=");
    crate::serial_write_u64(cpu_index as u64);
    if let Some(lapic_id) = lapic_id {
        crate::serial_write(b" lapic_id=");
        crate::serial_write_u64(lapic_id as u64);
    }
    crate::serial_write(b" request_generation=");
    crate::serial_write_u64(generation);
    crate::serial_write(b"\r\n");
}

/// Sends a bounded TLB shootdown request. Failure diagnostics include the
/// target CPU and generation; callers must quarantine mappings on failure.
pub fn send_tlb_shootdown(index: usize, generation: u64) -> bool {
    let Some(local) = local_at(index) else {
        report_tlb_shootdown_failure(b"CPU_LOCAL_UNAVAILABLE", index, generation, None);
        return false;
    };
    if !scheduler_online(index) {
        report_tlb_shootdown_failure(
            b"TARGET_NOT_SCHEDULER_ONLINE",
            index,
            generation,
            Some(local.lapic_id),
        );
        return false;
    }
    if current_cpu_index() == Some(index) {
        return true;
    }
    local
        .tlb_request_generation
        .store(generation, Ordering::Release);
    if apic::send_fixed_ipi(local.lapic_id as u8, interrupts::IPI_VECTOR).is_err() {
        report_tlb_shootdown_failure(b"IPI_SEND_FAILED", index, generation, Some(local.lapic_id));
        return false;
    }
    for _ in 0..IPI_ACK_TIMEOUT {
        if local.tlb_ack_generation.load(Ordering::Acquire) == generation {
            return true;
        }
        core::hint::spin_loop();
    }
    // A CPU that did not acknowledge a shootdown cannot safely resume:
    // it may retain stale translations. Mark it failed before releasing the
    // rendezvous; the IPI handler will halt it instead of returning to user.
    fail_cpu(index);
    TLB_SHOOTDOWN_RELEASE_GENERATION[index].store(generation, Ordering::Release);
    report_tlb_shootdown_failure(b"ACK_TIMEOUT", index, generation, Some(local.lapic_id));
    false
}

/// Releases a CPU parked by a successful TLB shootdown rendezvous.
pub fn release_tlb_shootdown(index: usize, generation: u64) {
    if index < MAX_CPUS {
        TLB_SHOOTDOWN_RELEASE_GENERATION[index].store(generation, Ordering::Release);
    }
}

/// Requests independent AP timer calibration while APs remain outside scheduling.
pub fn prepare_scheduler_aps() -> usize {
    const TIMER_RATE_TOLERANCE_PERCENT: u64 = 20;
    let Some(bsp_timer_count) = apic::bsp_scheduler_timer_initial_count() else {
        for index in 1..CPU_COUNT.load(Ordering::Acquire) {
            fail_cpu(index);
        }
        return 1;
    };
    let discovered = CPU_COUNT.load(Ordering::Acquire);
    let bsp_lapic_id = local_at(0).map(|local| local.lapic_id);

    for index in 1..discovered {
        let Some(local) = local_at(index) else {
            continue;
        };
        if local.state() != CpuState::Online {
            continue;
        }
        if local.lapic_id > u8::MAX as u32 || Some(local.lapic_id) == bsp_lapic_id {
            fail_cpu(index);
            continue;
        }
        local
            .scheduler_phase
            .store(AP_SCHEDULER_CALIBRATE, Ordering::Release);
        if apic::send_fixed_ipi(local.lapic_id as u8, interrupts::IPI_VECTOR).is_err() {
            fail_cpu(index);
        }
    }
    for index in 1..discovered {
        let Some(local) = local_at(index) else {
            continue;
        };
        if local.state() != CpuState::Online {
            continue;
        }
        let mut ready = false;
        for _ in 0..AP_SCHEDULER_TIMEOUT {
            if local.scheduler_phase.load(Ordering::Acquire) == AP_SCHEDULER_TIMER_READY {
                let ap_count = local.scheduler_timer_count.load(Ordering::Acquire) as u64;
                let bsp_count = bsp_timer_count as u64;
                let difference = ap_count.abs_diff(bsp_count);
                if difference.saturating_mul(100)
                    > bsp_count.saturating_mul(TIMER_RATE_TOLERANCE_PERCENT)
                {
                    fail_cpu(index);
                    break;
                }
                ready = true;
                break;
            }
            if local.state() == CpuState::Failed {
                break;
            }
            core::hint::spin_loop();
        }
        if !ready {
            fail_cpu(index);
        }
    }
    1 + (1..discovered)
        .filter(|&index| {
            local_at(index).is_some_and(|local| {
                local.state() == CpuState::Online
                    && local.scheduler_phase.load(Ordering::Acquire) == AP_SCHEDULER_TIMER_READY
            })
        })
        .count()
}

/// Releases only APs whose timer calibration and BSP scheduler preparation succeeded.
pub fn start_scheduler_aps() -> usize {
    if SCHEDULER_ACTIVATION_GENERATION.load(Ordering::Acquire) != 0 {
        return scheduler_online_cpu_count();
    }
    let discovered = CPU_COUNT.load(Ordering::Acquire);
    let generation = match NEXT_SCHEDULER_ACTIVATION_GENERATION.fetch_update(
        Ordering::AcqRel,
        Ordering::Acquire,
        |current| current.checked_add(1),
    ) {
        Ok(generation) => generation,
        Err(_) => {
            for index in 1..discovered {
                fail_cpu(index);
            }
            return scheduler_online_cpu_count();
        }
    };
    if SCHEDULER_ACTIVATION_GENERATION
        .compare_exchange(0, generation, Ordering::Release, Ordering::Acquire)
        .is_err()
    {
        return scheduler_online_cpu_count();
    }
    if let Some(bsp) = local_at(0) {
        bsp.scheduler_activation_generation
            .store(generation, Ordering::Release);
        bsp.scheduler_online_generation
            .store(generation, Ordering::Release);
    }

    let mut requested = [false; MAX_CPUS];
    for index in 1..discovered {
        let Some(local) = local_at(index) else {
            continue;
        };
        if local.state() != CpuState::Online
            || local.scheduler_phase.load(Ordering::Acquire) != AP_SCHEDULER_TIMER_READY
        {
            continue;
        }
        requested[index] = true;
        local
            .scheduler_online_generation
            .store(0, Ordering::Relaxed);
        local
            .scheduler_activation_generation
            .store(generation, Ordering::Release);
        local
            .scheduler_phase
            .store(AP_SCHEDULER_START, Ordering::Release);
        if apic::send_fixed_ipi(local.lapic_id as u8, interrupts::IPI_VECTOR).is_err() {
            fail_cpu(index);
        }
    }

    for index in 1..discovered {
        if !requested[index] {
            continue;
        }
        let Some(local) = local_at(index) else {
            fail_cpu(index);
            continue;
        };
        let mut ready = false;
        for _ in 0..AP_SCHEDULER_TIMEOUT {
            if local.state() == CpuState::Online
                && local.scheduler_phase.load(Ordering::Acquire) == AP_SCHEDULER_ONLINE
                && local.scheduler_online.load(Ordering::Acquire)
                && local.scheduler_online_generation.load(Ordering::Acquire) == generation
            {
                ready = true;
                break;
            }
            if local.state() == CpuState::Failed {
                break;
            }
            core::hint::spin_loop();
        }
        if !ready {
            fail_cpu(index);
        }
    }
    scheduler_online_cpu_count()
}

/// Returns true only for the AP that has started its calibrated timer but has
/// not yet captured an idle interrupt frame for the activation generation.
pub(crate) fn scheduler_activation_pending() -> bool {
    current_cpu().is_some_and(|local| {
        let generation = local
            .scheduler_activation_generation
            .load(Ordering::Acquire);
        local.state() == CpuState::Online
            && local.scheduler_phase.load(Ordering::Acquire) == AP_SCHEDULER_TIMER_STARTED
            && generation != 0
            && generation == SCHEDULER_ACTIVATION_GENERATION.load(Ordering::Acquire)
    })
}

/// Publishes scheduler-online only after the scheduler has stored the AP's
/// first idle interrupt frame for the matching activation generation.
pub(crate) fn publish_scheduler_online() -> bool {
    let Some(local) = current_cpu() else {
        return false;
    };
    let generation = local
        .scheduler_activation_generation
        .load(Ordering::Acquire);
    if generation == 0
        || generation != SCHEDULER_ACTIVATION_GENERATION.load(Ordering::Acquire)
        || local.state() != CpuState::Online
        || local.scheduler_phase.load(Ordering::Acquire) != AP_SCHEDULER_TIMER_STARTED
    {
        return false;
    }
    local
        .scheduler_online_generation
        .store(generation, Ordering::Release);
    local.scheduler_online.store(true, Ordering::Release);
    local
        .scheduler_phase
        .store(AP_SCHEDULER_ONLINE, Ordering::Release);
    true
}

/// Marks the current AP failed when a fatal CPU exception is dispatched.
pub(crate) fn mark_current_cpu_failed() {
    if let Some(index) = current_cpu_index() {
        if index != 0 {
            fail_cpu(index);
            let _ = crate::kernel_lock::release_cpu(index);
        }
    }
}

/// Marks a CPU failed without consulting GS, for NMI and machine-check paths
/// that may interrupt the SWAPGS transition itself.
pub(crate) fn mark_cpu_failed_by_apic_id(apic_id: u8) {
    let count = CPU_COUNT.load(Ordering::Acquire);
    for index in 0..count {
        if let Some(local) = local_at(index) {
            if local.lapic_id == apic_id as u32 {
                fail_cpu(index);
                let _ = crate::kernel_lock::release_cpu(index);
                return;
            }
        }
    }
}

/// Releases validated APs, waits for their private initialization, and probes
/// each online processor with one targeted fixed IPI. APs remain in their
/// private idle loops until the scheduler activation protocol releases them.
pub fn start_aps(
    info: &AcpiInfo,
    stack_size_supported: bool,
    timeout_test_requested: bool,
    timeout_test_late_entry_requested: bool,
) -> SmpSummary {
    #[cfg(feature = "smp-test-hooks")]
    {
        AP_TIMEOUT_TEST_AP_ENTERED.store(false, Ordering::Relaxed);
        AP_TIMEOUT_TEST_AP_OBSERVED_FAILED.store(false, Ordering::Relaxed);
        AP_TIMEOUT_TEST_LATE_ENTRY_REQUESTED
            .store(timeout_test_late_entry_requested, Ordering::Release);
        AP_TIMEOUT_TEST_ALLOW_LATE_ENTRY.store(false, Ordering::Release);
        AP_TIMEOUT_TEST_REQUESTED.store(timeout_test_requested, Ordering::Release);
    }
    #[cfg(not(feature = "smp-test-hooks"))]
    {
        let _ = timeout_test_requested;
        let _ = timeout_test_late_entry_requested;
    }

    let discovered = CPU_COUNT.load(Ordering::Acquire);
    if discovered <= 1
        || !stack_size_supported
        || !TOPOLOGY_VALID.load(Ordering::Acquire)
        || !apic::is_active()
    {
        return summary();
    }
    let bsp_kernel_cr3 = BSP_KERNEL_CR3.load(Ordering::Acquire);
    if bsp_kernel_cr3 == 0 || bsp_kernel_cr3 & !AP_CR3_ADDRESS_MASK != 0 {
        for index in 1..discovered {
            fail_cpu(index);
        }
        return summary();
    }

    let bsp_lapic_id = local_at(0).map(|local| local.lapic_id as u8);
    if bsp_lapic_id != apic::local_apic_id() || !acpi_topology_matches(info) {
        for index in 1..discovered {
            fail_cpu(index);
        }
        return summary();
    }

    unsafe {
        (*ACPI_INFO.0.get()).write(*info);
    }
    ACPI_INFO_READY.store(true, Ordering::Release);

    for index in 1..discovered {
        let Some(local) = local_at(index) else {
            fail_cpu(index);
            continue;
        };
        if !transition_cpu_state(local, CpuState::Discovered, CpuState::Starting) {
            fail_cpu(index);
            continue;
        }

        let pointer = MP_INFO_POINTERS[index].load(Ordering::Acquire);
        if pointer == 0 {
            fail_cpu(index);
            continue;
        }
        let mp_info = unsafe { &*(pointer as *const MpInfo) };
        mp_info.bootstrap(ap_entry_dispatch, bsp_kernel_cr3 | index as u64);
    }

    for index in 1..discovered {
        let Some(local) = local_at(index) else {
            fail_cpu(index);
            continue;
        };

        let mut state = CpuState::from_raw(local.state.load(Ordering::Acquire));
        for _ in 0..AP_START_TIMEOUT {
            if state != CpuState::Starting {
                break;
            }
            core::hint::spin_loop();
            state = CpuState::from_raw(local.state.load(Ordering::Acquire));
        }

        if state != CpuState::Online {
            let _ = transition_cpu_state(local, CpuState::Starting, CpuState::Failed);
        }
    }

    for index in 1..discovered {
        let Some(local) = local_at(index) else {
            continue;
        };
        if local.state() != CpuState::Online {
            continue;
        }

        let target_ack = local
            .ipi_acknowledgements
            .load(Ordering::Acquire)
            .saturating_add(1);
        if apic::send_fixed_ipi(local.lapic_id as u8, interrupts::IPI_VECTOR).is_err() {
            fail_cpu(index);
            continue;
        }

        let mut acknowledged = false;
        for _ in 0..IPI_ACK_TIMEOUT {
            if local.ipi_acknowledgements.load(Ordering::Acquire) >= target_ack {
                acknowledged = true;
                break;
            }
            core::hint::spin_loop();
        }

        if acknowledged {
            IPI_ACK_COUNT.fetch_add(1, Ordering::AcqRel);
        } else {
            fail_cpu(index);
        }
    }

    summary()
}

/// Completes the isolated AP startup-timeout fault-injection handshake.
///
/// The AP-side gate is compiled only with `smp-test-hooks`; normal kernel
/// builds always return `None` and contain no active injection path.
#[cfg(feature = "smp-test-hooks")]
pub fn finish_ap_timeout_test() -> Option<bool> {
    if !AP_TIMEOUT_TEST_REQUESTED.load(Ordering::Acquire) {
        return None;
    }
    if CPU_COUNT.load(Ordering::Acquire) != 2 {
        return Some(false);
    }

    if AP_TIMEOUT_TEST_LATE_ENTRY_REQUESTED.load(Ordering::Acquire) {
        let ap_failed_before_entry =
            local_at(1).is_some_and(|local| local.state() == CpuState::Failed);
        if !ap_failed_before_entry {
            return Some(false);
        }
        AP_TIMEOUT_TEST_ALLOW_LATE_ENTRY.store(true, Ordering::Release);
    }

    for _ in 0..AP_TIMEOUT_TEST_HANDSHAKE_TIMEOUT {
        if AP_TIMEOUT_TEST_AP_ENTERED.load(Ordering::Acquire)
            && AP_TIMEOUT_TEST_AP_OBSERVED_FAILED.load(Ordering::Acquire)
        {
            break;
        }
        core::hint::spin_loop();
    }

    let ap_failed = local_at(1).is_some_and(|local| local.state() == CpuState::Failed);
    Some(
        AP_TIMEOUT_TEST_AP_ENTERED.load(Ordering::Acquire)
            && AP_TIMEOUT_TEST_AP_OBSERVED_FAILED.load(Ordering::Acquire)
            && ap_failed
            && summary().online_cpus == 1
            && IPI_ACK_COUNT.load(Ordering::Acquire) == 0,
    )
}

#[cfg(not(feature = "smp-test-hooks"))]
pub fn finish_ap_timeout_test() -> Option<bool> {
    None
}

pub fn summary() -> SmpSummary {
    SmpSummary {
        discovered_cpus: CPU_COUNT.load(Ordering::Acquire),
        online_cpus: (0..CPU_COUNT.load(Ordering::Acquire))
            .filter(|&index| local_at(index).is_some_and(|local| local.state() == CpuState::Online))
            .count(),
        ipi_acknowledgements: IPI_ACK_COUNT.load(Ordering::Acquire),
    }
}

fn offline_halt() -> ! {
    loop {
        unsafe {
            core::arch::asm!("cli", "hlt", options(nomem, nostack));
        }
    }
}

unsafe extern "C" fn ap_entry_dispatch(info: &MpInfo) -> ! {
    unsafe {
        core::arch::asm!("cli", options(nomem, nostack));
    }
    let argument = info.extra_argument();
    let index = (argument & AP_BOOT_INDEX_MASK) as usize;
    let kernel_cr3 = argument & AP_CR3_ADDRESS_MASK;
    if index == 0
        || index >= MAX_CPUS
        || kernel_cr3 == 0
        || argument & !(AP_CR3_ADDRESS_MASK | AP_BOOT_INDEX_MASK) != 0
    {
        offline_halt();
    }

    // Limine supplies the AP handoff context; switch to the BSP's canonical
    // root before reading CPU_COUNT, MP_INFO_POINTERS, or CPU_LOCALS.
    unsafe {
        core::arch::asm!(
            "mov cr3, {}",
            in(reg) kernel_cr3,
            options(nostack, preserves_flags),
        );
    }

    #[cfg(feature = "smp-test-hooks")]
    if index == 1
        && AP_TIMEOUT_TEST_REQUESTED.load(Ordering::Acquire)
        && AP_TIMEOUT_TEST_LATE_ENTRY_REQUESTED.load(Ordering::Acquire)
    {
        while !AP_TIMEOUT_TEST_ALLOW_LATE_ENTRY.load(Ordering::Acquire) {
            core::hint::spin_loop();
        }
    }
    unsafe { ap_entry(info) }
}

unsafe extern "C" fn ap_entry(info: &MpInfo) -> ! {
    unsafe {
        core::arch::asm!("cli", "cld", options(nomem, nostack));
    }

    let index = (info.extra_argument() & AP_BOOT_INDEX_MASK) as usize;
    if index == 0 || index >= CPU_COUNT.load(Ordering::Acquire) {
        offline_halt();
    }
    if MP_INFO_POINTERS[index].load(Ordering::Acquire) != info as *const MpInfo as usize {
        offline_halt();
    }

    let Some(local) = local_at(index) else {
        offline_halt();
    };

    // The test-only gate is deliberately inside the real Limine AP entry path,
    // before the normal Starting-state check. This also records an AP that
    // reaches Rust only after the BSP has already timed out and marked it Failed.
    #[cfg(feature = "smp-test-hooks")]
    if index == 1 && AP_TIMEOUT_TEST_REQUESTED.load(Ordering::Acquire) {
        AP_TIMEOUT_TEST_AP_ENTERED.store(true, Ordering::Release);
        while local.state() != CpuState::Failed {
            core::hint::spin_loop();
        }
        AP_TIMEOUT_TEST_AP_OBSERVED_FAILED.store(true, Ordering::Release);
        offline_halt();
    }

    if local.state() != CpuState::Starting {
        offline_halt();
    }
    if !install_current_cpu(index) {
        fail_cpu(index);
        offline_halt();
    }

    let features = cpu::identify().features;
    if !cpu::enable_nx(features) || !fpu::initialize(features) {
        fail_cpu(index);
        offline_halt();
    }
    if !gdt::initialize_cpu(index) || !interrupts::load() {
        fail_cpu(index);
        offline_halt();
    }
    if !ACPI_INFO_READY.load(Ordering::Acquire) {
        fail_cpu(index);
        offline_halt();
    }

    let acpi_info = unsafe { (*ACPI_INFO.0.get()).assume_init_ref() };
    if apic::initialize_ap(acpi_info, local.lapic_id as u8).is_err() {
        fail_cpu(index);
        offline_halt();
    }

    if !transition_cpu_state(local, CpuState::Starting, CpuState::Online) {
        offline_halt();
    }

    interrupts::enable();

    loop {
        if local.state() == CpuState::Failed {
            offline_halt();
        }
        match local.scheduler_phase.load(Ordering::Acquire) {
            AP_SCHEDULER_CALIBRATE if force_ap_timer_failure(index) => {
                #[cfg(feature = "smp-test-hooks")]
                AP_TIMER_FAILURE_TEST_AP_FAILED.store(true, Ordering::Release);
                fail_cpu(index);
                offline_halt();
            }
            AP_SCHEDULER_CALIBRATE => match apic::calibrate_ap_scheduler_timer() {
                Ok(count) => {
                    local.scheduler_timer_count.store(count, Ordering::Relaxed);
                    local
                        .scheduler_phase
                        .store(AP_SCHEDULER_TIMER_READY, Ordering::Release);
                }
                Err(_) => {
                    fail_cpu(index);
                    offline_halt();
                }
            },
            AP_SCHEDULER_START => {
                let generation = local
                    .scheduler_activation_generation
                    .load(Ordering::Acquire);
                if generation == 0
                    || generation != SCHEDULER_ACTIVATION_GENERATION.load(Ordering::Acquire)
                {
                    fail_cpu(index);
                    offline_halt();
                }
                let count = local.scheduler_timer_count.load(Ordering::Acquire);
                if apic::start_ap_scheduler_timer(count).is_err() {
                    fail_cpu(index);
                    offline_halt();
                }
                local
                    .scheduler_phase
                    .store(AP_SCHEDULER_TIMER_STARTED, Ordering::Release);
            }
            _ => unsafe {
                core::arch::asm!("hlt", options(nomem, nostack));
            },
        }
    }
}
