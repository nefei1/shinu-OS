#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

#[path = "../abi/directory.rs"]
mod directory_abi;
#[path = "../abi/input.rs"]
mod input_abi;
#[path = "../abi/ipc.rs"]
mod ipc_abi;
#[path = "../abi/open_handles.rs"]
mod open_handle_abi;
#[path = "../abi/pipe.rs"]
mod pipe_abi;
#[path = "../abi/process.rs"]
mod process_abi;
#[path = "../abi/shared_memory.rs"]
mod shared_memory_abi;
#[path = "../abi/temporary_file.rs"]
mod temporary_file_abi;
#[path = "../abi/user_file.rs"]
mod user_file_abi;
#[path = "../abi/user_mapping.rs"]
mod user_mapping_abi;
#[path = "../abi/window.rs"]
mod window_abi;

use core::{
    alloc::Layout,
    arch::asm,
    panic::PanicInfo,
    sync::atomic::{AtomicU64, Ordering},
};

use limine::{
    BaseRevision, RequestsEndMarker, RequestsStartMarker,
    request::{
        BootloaderInfoRequest, EfiMemmapRequest, EfiRequest, ExecutableCmdlineRequest,
        FramebufferRequest, HhdmRequest, MemmapRequest, MpRequest, RsdpRequest, StackSizeRequest,
    },
};

mod acpi;
mod apic;
mod block;
mod clock;
mod cpu;
mod display;
mod elf;
mod fat32;
mod fat32_lfn;
mod fpu;
mod gdt;
mod graphics;
mod heap;
mod i8042;
mod input;
mod interrupts;
mod ipc;
mod jfs;
mod kernel_lock;
mod keyboard;
mod memory;
mod mouse;
mod paging;
mod partition;
mod partition_provision;
mod path;
mod pci;
mod pic;
mod pipes;
mod power;
mod process;
mod scheduler;
mod shell;
mod smp;
mod smp_validation;
mod spinlock;
mod storage_sync_policy;
mod syscall;
mod terminal;
mod tty;
mod uefi_runtime;
mod user;
mod user_layout;
mod user_mapping;
mod userland_bootstrap;
mod vfs;
mod virtio_blk;
mod virtio_lifecycle;

#[used]
#[unsafe(link_section = ".requests_start")]
static REQUESTS_START: RequestsStartMarker = RequestsStartMarker::new();

#[used]
#[unsafe(link_section = ".requests")]
static BASE_REVISION: BaseRevision = BaseRevision::with_revision(6);

#[used]
#[unsafe(link_section = ".requests")]
static BOOTLOADER_INFO: BootloaderInfoRequest = BootloaderInfoRequest::new();

#[used]
#[unsafe(link_section = ".requests")]
static EXECUTABLE_CMDLINE: ExecutableCmdlineRequest = ExecutableCmdlineRequest::new();

#[used]
#[unsafe(link_section = ".requests")]
static MEMORY_MAP: MemmapRequest = MemmapRequest::new();

#[used]
#[unsafe(link_section = ".requests")]
static HHDM: HhdmRequest = HhdmRequest::new();

#[used]
#[unsafe(link_section = ".requests")]
static FRAMEBUFFER: FramebufferRequest = FramebufferRequest::new();

#[used]
#[unsafe(link_section = ".requests")]
static RSDP: RsdpRequest = RsdpRequest::new();

#[used]
#[unsafe(link_section = ".requests")]
static EFI_REQUEST: EfiRequest = EfiRequest::new();

#[used]
#[unsafe(link_section = ".requests")]
static EFI_MEMMAP_REQUEST: EfiMemmapRequest = EfiMemmapRequest::new();

#[used]
#[unsafe(link_section = ".requests")]
static MP_REQUEST: MpRequest = MpRequest::new(0);

#[used]
#[unsafe(link_section = ".requests")]
static STACK_SIZE_REQUEST: StackSizeRequest = StackSizeRequest::new(64 * 1024);

#[used]
#[unsafe(link_section = ".requests_end")]
static REQUESTS_END: RequestsEndMarker = RequestsEndMarker::new();

static TASK_LIFECYCLE_PROGRESS: AtomicU64 = AtomicU64::new(0);

extern "C" fn task_lifecycle_test(_argument: usize) {
    for _ in 0..2 {
        TASK_LIFECYCLE_PROGRESS.fetch_add(1, Ordering::Release);
        unsafe {
            asm!("hlt", options(nomem, nostack));
        }
    }
}

const SERIAL_PORT: u16 = 0x3F8;
const SERIAL_LINE_STATUS: u16 = SERIAL_PORT + 5;

#[inline]
fn port_write(port: u16, value: u8) {
    unsafe {
        asm!(
            "out dx, al",
            in("dx") port,
            in("al") value,
            options(nomem, nostack, preserves_flags),
        );
    }
}

#[inline]
fn port_read(port: u16) -> u8 {
    let value: u8;

    unsafe {
        asm!(
            "in al, dx",
            in("dx") port,
            out("al") value,
            options(nomem, nostack, preserves_flags),
        );
    }

    value
}

fn serial_init() {
    // Configure COM1 for 115200 baud, 8 data bits, no parity, one stop bit.
    port_write(SERIAL_PORT + 1, 0x00);
    port_write(SERIAL_PORT + 3, 0x80);
    port_write(SERIAL_PORT, 0x01);
    port_write(SERIAL_PORT + 1, 0x00);
    port_write(SERIAL_PORT + 3, 0x03);
    port_write(SERIAL_PORT + 2, 0xC7);
    port_write(SERIAL_PORT + 4, 0x0B);
}

fn serial_write_byte(byte: u8) {
    // A missing physical UART must not stall kernel startup indefinitely.
    let mut retries = 100_000;

    while retries > 0 {
        if port_read(SERIAL_LINE_STATUS) & 0x20 != 0 {
            break;
        }

        retries -= 1;
        core::hint::spin_loop();
    }

    port_write(SERIAL_PORT, byte);
}

/// Writes only to the UART. Fatal paths use this to avoid terminal locks and
/// scheduler safe points that are inappropriate while the kernel is halting.
pub(crate) fn serial_write_raw(message: &[u8]) {
    for &byte in message {
        serial_write_byte(byte);
    }
}

pub(crate) fn serial_write_u64_raw(mut value: u64) {
    let mut buffer = [0u8; 20];
    let mut cursor = buffer.len();
    if value == 0 {
        serial_write_raw(b"0");
        return;
    }
    while value != 0 {
        cursor -= 1;
        buffer[cursor] = b'0' + (value % 10) as u8;
        value /= 10;
    }
    serial_write_raw(&buffer[cursor..]);
}

pub(crate) fn serial_write_hex_raw(mut value: u64) {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let mut buffer = [b'0'; 16];
    for index in (0..16).rev() {
        buffer[index] = DIGITS[(value & 0xF) as usize];
        value >>= 4;
    }
    serial_write_raw(&buffer);
}

pub(crate) fn serial_write(message: &[u8]) {
    let _preemption = scheduler::PreemptionGuard::new();
    for &byte in message {
        serial_write_byte(byte);
    }

    // The graphical desktop server owns the visible session. Mirroring its
    // periodic diagnostics into the kernel console would synchronously
    // recompose and present the console over the desktop on every report.
    // Keep diagnostics on COM1, but leave scanout exclusively to the server.
    if !scheduler::current_user_has_display_capability() {
        terminal::write_bytes(message);
    }
}

pub(crate) fn serial_write_u64(mut value: u64) {
    let mut buffer = [0u8; 20];
    let mut cursor = buffer.len();

    if value == 0 {
        serial_write(b"0");
        return;
    }

    while value != 0 {
        cursor -= 1;
        buffer[cursor] = b'0' + (value % 10) as u8;
        value /= 10;
    }

    serial_write(&buffer[cursor..]);
}

pub(crate) fn serial_write_hex(mut value: u64) {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let mut buffer = [b'0'; 16];

    for index in (0..16).rev() {
        buffer[index] = DIGITS[(value & 0xF) as usize];
        value >>= 4;
    }

    serial_write(&buffer);
}

fn print_pat_memory_type(entry: u8) {
    match entry & 0x7 {
        0 => serial_write(b"UC"),
        1 => serial_write(b"WC"),
        4 => serial_write(b"WT"),
        5 => serial_write(b"WP"),
        6 => serial_write(b"WB"),
        7 => serial_write(b"UC-"),
        _ => serial_write(b"reserved"),
    }
}

fn print_cpu_features(features: cpu::CpuFeatures) {
    fn emit(name: &[u8], supported: bool) {
        if supported {
            serial_write(name);
            serial_write(b" ");
        }
    }

    emit(b"TSC", features.tsc);
    emit(b"MSR", features.msr);
    emit(b"PAE", features.pae);
    emit(b"APIC", features.apic);
    emit(b"x2APIC", features.x2apic);
    emit(b"FXSR", features.fxsr);
    emit(b"SSE", features.sse);
    emit(b"SSE2", features.sse2);
    emit(b"XSAVE", features.xsave);
    emit(b"OSXSAVE", features.osxsave);
    emit(b"AVX", features.avx);
    emit(b"AVX2", features.avx2);
    emit(b"NX", features.nx);
    emit(b"1GiB-pages", features.page_1g);
    emit(b"RDTSCP", features.rdtscp);
    emit(b"invariant-TSC", features.invariant_tsc);
    emit(b"FSGSBASE", features.fsgsbase);
    emit(b"INVPCID", features.invpcid);
    emit(b"SMEP", features.smep);
    emit(b"SMAP", features.smap);
    emit(b"LA57", features.la57);
    emit(b"RDRAND", features.rdrand);
    emit(b"RDSEED", features.rdseed);
    emit(b"AES", features.aes);
    emit(b"TSCD", features.tsc_deadline);
    emit(b"PAT", features.pat);
    emit(b"PGE", features.pge);
    emit(b"hypervisor", features.hypervisor);
}

fn halt() -> ! {
    loop {
        unsafe {
            asm!("cli", "hlt", options(nomem, nostack));
        }
    }
}

fn fail(message: &[u8]) -> ! {
    serial_write(b"ERROR: ");
    serial_write(message);
    serial_write(b"\r\n");
    halt()
}

#[cfg(feature = "smp-test-hooks")]
/// An opt-in boot argument used only by the QEMU exception-dispatch test.
///
/// The normal boot entry never executes this instruction. The dedicated test
/// entry deliberately raises #UD after the IDT is installed, verifying that
/// the assembly stub and Rust dispatcher agree on the normalized stack frame.
fn run_exception_self_test_if_requested() {
    let Some(response) = EXECUTABLE_CMDLINE.response() else {
        return;
    };

    let requested = response
        .cmdline()
        .split_ascii_whitespace()
        .any(|argument| argument == "shinu.exception-test=ud2");

    if requested {
        serial_write(b"SHINU_EXCEPTION_TEST_TRIGGERED\r\n");
        unsafe {
            asm!("ud2", options(noreturn, nomem, nostack));
        }
    }
}

fn smp_timeout_test_requested() -> bool {
    #[cfg(feature = "smp-test-hooks")]
    {
        return EXECUTABLE_CMDLINE
            .response()
            .map(|response| {
                response
                    .cmdline()
                    .split_ascii_whitespace()
                    .any(|argument| argument == "shinu.smp-timeout-test=1")
            })
            .unwrap_or(false);
    }

    #[cfg(not(feature = "smp-test-hooks"))]
    {
        false
    }
}

fn smp_timeout_late_entry_test_requested() -> bool {
    #[cfg(feature = "smp-test-hooks")]
    {
        return EXECUTABLE_CMDLINE
            .response()
            .map(|response| {
                response
                    .cmdline()
                    .split_ascii_whitespace()
                    .any(|argument| argument == "shinu.smp-timeout-late-entry=1")
            })
            .unwrap_or(false);
    }
    #[cfg(not(feature = "smp-test-hooks"))]
    {
        false
    }
}

#[cfg(feature = "smp-test-hooks")]
fn virtio_request_timeout_test_requested() -> bool {
    EXECUTABLE_CMDLINE
        .response()
        .map(|response| {
            response
                .cmdline()
                .split_ascii_whitespace()
                .any(|argument| argument == "shinu.virtio-request-timeout-test=1")
        })
        .unwrap_or(false)
}

#[cfg(feature = "smp-test-hooks")]
fn virtio_request_fault_injection_test_requested() -> bool {
    EXECUTABLE_CMDLINE
        .response()
        .map(|response| {
            response
                .cmdline()
                .split_ascii_whitespace()
                .any(|argument| argument == "shinu.virtio-fault-injection-test=1")
        })
        .unwrap_or(false)
}

fn smp_tlb_timeout_test_requested() -> bool {
    #[cfg(feature = "smp-test-hooks")]
    {
        return EXECUTABLE_CMDLINE
            .response()
            .map(|response| {
                response
                    .cmdline()
                    .split_ascii_whitespace()
                    .any(|argument| argument == "shinu.smp-tlb-timeout-test=1")
            })
            .unwrap_or(false);
    }
    #[cfg(not(feature = "smp-test-hooks"))]
    {
        false
    }
}

#[cfg(feature = "smp-test-hooks")]
fn power_test_fault_requested() -> Option<power::PowerTestFault> {
    EXECUTABLE_CMDLINE.response().and_then(|response| {
        response
            .cmdline()
            .split_ascii_whitespace()
            .find_map(|argument| {
                let fault = argument.strip_prefix("shinu.power-test=")?;
                Some(match fault {
                    "worker-unavailable" => power::PowerTestFault::WorkerUnavailable,
                    "worker-handoff-timeout" => power::PowerTestFault::WorkerHandoffTimeout,
                    "lock-timeout" => power::PowerTestFault::LockTimeout,
                    "storage-unavailable" => power::PowerTestFault::StorageUnavailable,
                    "flush-unsupported" => power::PowerTestFault::FlushUnsupported,
                    "flush-failed" => power::PowerTestFault::FlushFailed,
                    "dirty-generation-mismatch" => power::PowerTestFault::DirtyGenerationMismatch,
                    "other-user-processes-active" => {
                        power::PowerTestFault::OtherUserProcessesActive
                    }
                    "ap-quiescence-timeout" => power::PowerTestFault::ApQuiescenceTimeout,
                    "ap-release-timeout" => power::PowerTestFault::ApReleaseTimeout,
                    "unsupported-firmware" => power::PowerTestFault::UnsupportedFirmware,
                    "duplicate-request" => power::PowerTestFault::DuplicateRequest,
                    "reset-system-returns" => power::PowerTestFault::ResetSystemReturns,
                    "vfs-lock-timeout" => power::PowerTestFault::VfsLockTimeout,
                    "block-lock-timeout" => power::PowerTestFault::BlockLockTimeout,
                    "flush-timeout" => power::PowerTestFault::FlushTimeout,
                    "worker-result-timeout" => power::PowerTestFault::WorkerResultTimeout,
                    "ap-lock-safe-point" => power::PowerTestFault::ApLockSafePoint,
                    "ap-nested-interrupt-safe-point" => {
                        power::PowerTestFault::ApNestedInterruptSafePoint
                    }
                    _ => return None,
                })
            })
    })
}

fn smp_ap_timer_failure_test_requested() -> bool {
    #[cfg(feature = "smp-test-hooks")]
    {
        return EXECUTABLE_CMDLINE
            .response()
            .map(|response| {
                response
                    .cmdline()
                    .split_ascii_whitespace()
                    .any(|argument| argument == "shinu.smp-ap-timer-timeout-test=1")
            })
            .unwrap_or(false);
    }

    #[cfg(not(feature = "smp-test-hooks"))]
    {
        false
    }
}

fn apic_disabled_requested() -> bool {
    EXECUTABLE_CMDLINE
        .response()
        .map(|response| {
            response
                .cmdline()
                .split_ascii_whitespace()
                .any(|argument| argument == "shinu.apic=off")
        })
        .unwrap_or(false)
}

fn keyboard_test_requested() -> bool {
    EXECUTABLE_CMDLINE
        .response()
        .map(|response| {
            response
                .cmdline()
                .split_ascii_whitespace()
                .any(|argument| argument == "shinu.keyboard-test=1")
        })
        .unwrap_or(false)
}

fn mouse_test_requested() -> bool {
    EXECUTABLE_CMDLINE
        .response()
        .map(|response| {
            response
                .cmdline()
                .split_ascii_whitespace()
                .any(|argument| argument == "shinu.mouse-test=1")
        })
        .unwrap_or(false)
}

fn mouse_disabled_requested() -> bool {
    EXECUTABLE_CMDLINE
        .response()
        .map(|response| {
            response
                .cmdline()
                .split_ascii_whitespace()
                .any(|argument| argument == "shinu.mouse-disable=1")
        })
        .unwrap_or(false)
}

fn mouse_route_disabled_requested() -> bool {
    EXECUTABLE_CMDLINE
        .response()
        .map(|response| {
            response
                .cmdline()
                .split_ascii_whitespace()
                .any(|argument| argument == "shinu.mouse-no-route=1")
        })
        .unwrap_or(false)
}

fn run_mouse_self_test(mouse_ready: bool, mouse_route_ready: bool) {
    if !mouse_test_requested() {
        return;
    }
    if !mouse_ready || !mouse_route_ready {
        fail(b"PS/2 mouse or IRQ12 route unavailable during mouse self-test");
    }

    serial_write(b"SHINU_MOUSE_TEST_READY\r\n");
    let (master_mask, slave_mask) = pic::mask_snapshot();
    serial_write(b"SHINU_MOUSE_DIAG_PIC_MASTER_MASK=0x");
    serial_write_hex(master_mask as u64);
    serial_write(b" SLAVE_MASK=0x");
    serial_write_hex(slave_mask as u64);
    if let Ok(configuration) = i8042::configuration_byte() {
        serial_write(b" I8042_CONFIG=0x");
        serial_write_hex(configuration as u64);
    }
    serial_write(b"\r\n");
    // Bound the self-test with TSC cycles instead of PIT/APIC ticks. The PIC
    // fallback is exactly the path under test, so depending on its timer IRQ
    // for the timeout could leave a broken legacy interrupt path spinning
    // forever and hide the useful IRQ/byte diagnostics.
    let started_at = clock::read_tsc();
    const MAX_SELF_TEST_CYCLES: u64 = 10_000_000_000;
    let mut saw_motion = false;
    let mut saw_button = false;
    let mut saw_release = false;
    interrupts::enable();

    while clock::read_tsc().wrapping_sub(started_at) < MAX_SELF_TEST_CYCLES
        && !(saw_motion && saw_button && saw_release)
    {
        while let Some(event) = input::POINTER_EVENTS.pop() {
            if event.event.delta_x != 0 || event.event.delta_y != 0 {
                saw_motion = true;
            }
            if event.event.buttons & 1 != 0 {
                saw_button = true;
            } else if saw_button {
                saw_release = true;
            }
        }
        if !(saw_motion && saw_button && saw_release) {
            unsafe {
                asm!("pause", options(nomem, nostack, preserves_flags));
            }
        }
    }

    interrupts::disable();
    if !saw_motion {
        let (irq_count, byte_count, packet_count) = mouse::diagnostic_counts();
        serial_write(b"SHINU_MOUSE_DIAG_IRQS=");
        serial_write_u64(irq_count);
        serial_write(b" BYTES=");
        serial_write_u64(byte_count);
        serial_write(b" PACKETS=");
        serial_write_u64(packet_count);
        serial_write(b" TICKS=");
        serial_write_u64(clock::ticks());
        serial_write(b"\r\n");
        fail(b"PS/2 mouse movement did not reach the pointer event queue");
    }
    if !saw_button {
        fail(b"PS/2 mouse button press did not reach the pointer event queue");
    }
    if !saw_release || input::pointer_snapshot().buttons & 1 != 0 {
        fail(b"PS/2 mouse button release did not update pointer state");
    }
    if input::POINTER_EVENTS.dropped() != 0 {
        fail(b"PS/2 mouse event queue overflowed during self-test");
    }
    let _keyboard_event_drops = input::KEY_EVENTS.dropped();
    let _tty_event_drops = input::TTY_EVENTS.dropped();
    serial_write(b"SHINU_MOUSE_MOTION_READY\r\n");
    serial_write(b"SHINU_MOUSE_BUTTON_READY\r\n");
}

fn block_test_requested() -> bool {
    EXECUTABLE_CMDLINE
        .response()
        .map(|response| {
            response
                .cmdline()
                .split_ascii_whitespace()
                .any(|argument| argument == "shinu.block-test=1")
        })
        .unwrap_or(false)
}

fn vfs_test_requested() -> bool {
    EXECUTABLE_CMDLINE
        .response()
        .map(|response| {
            response
                .cmdline()
                .split_ascii_whitespace()
                .any(|argument| argument == "shinu.vfs-test=1")
        })
        .unwrap_or(false)
}

/// Explicit test-fixture-only policy. Normal boot entries never set this argument.
fn provisioning_test_requested() -> bool {
    EXECUTABLE_CMDLINE
        .response()
        .map(|response| {
            response
                .cmdline()
                .split_ascii_whitespace()
                .any(|argument| argument == "shinu.vfs-provision-test=1")
        })
        .unwrap_or(false)
}

fn run_keyboard_self_test(keyboard_ready: bool) {
    if !keyboard_test_requested() {
        return;
    }

    if !keyboard_ready {
        fail(b"PS/2 keyboard initialization failed");
    }

    serial_write(b"SHINU_KEYBOARD_TEST_READY\r\n");
    interrupts::enable();

    loop {
        if let Some(character) = keyboard::pop_char() {
            serial_write(b"SHINU_KEYBOARD_INPUT=");
            serial_write(&[character]);
            serial_write(b"\r\n");

            if character == b'a' {
                interrupts::disable();
                serial_write(b"SHINU_KEYBOARD_READY\r\n");
                return;
            }
        }

        unsafe {
            asm!("hlt", options(nomem, nostack));
        }
    }
}

fn verify_page_allocator() {
    let Some(page) = memory::allocate_zeroed_page() else {
        fail(b"physical page allocation failed");
    };

    let pointer = page.as_ptr();

    for offset in 0..memory::PAGE_SIZE as usize {
        let value = unsafe { pointer.add(offset).read_volatile() };
        if value != 0 {
            fail(b"allocated page was not zero-filled");
        }
    }

    unsafe {
        pointer.write_volatile(0x53);
        pointer
            .add(memory::PAGE_SIZE as usize - 1)
            .write_volatile(0xA7);

        if pointer.read_volatile() != 0x53
            || pointer.add(memory::PAGE_SIZE as usize - 1).read_volatile() != 0xA7
        {
            fail(b"allocated page read/write verification failed");
        }
    }

    let page_address = pointer as usize;

    if unsafe { memory::free_page(page) } != Ok(()) {
        fail(b"physical page release failed");
    }

    if unsafe { memory::free_page(page) } != Err(memory::PageFreeError::AlreadyFree) {
        fail(b"physical page allocator did not reject a double free");
    }

    let Some(reused_page) = memory::allocate_zeroed_page() else {
        fail(b"physical page reallocation failed");
    };
    if reused_page.as_ptr() as usize != page_address {
        fail(b"physical page allocator did not reuse the released frame");
    }

    for offset in 0..memory::PAGE_SIZE as usize {
        if unsafe { reused_page.as_ptr().add(offset).read_volatile() } != 0 {
            fail(b"reused physical page was not zero-filled");
        }
    }

    const CONTIGUOUS_TEST_PAGES: usize = 3;
    let Some(contiguous_pages) = memory::allocate_zeroed_pages(CONTIGUOUS_TEST_PAGES) else {
        fail(b"contiguous physical page allocation failed");
    };
    let contiguous_address = contiguous_pages.as_ptr() as usize;
    let page_size = memory::PAGE_SIZE as usize;

    for page_index in 0..CONTIGUOUS_TEST_PAGES {
        let page_pointer = unsafe { contiguous_pages.as_ptr().add(page_index * page_size) };
        unsafe {
            page_pointer.write_volatile(0x31 + page_index as u8);
            page_pointer
                .add(page_size - 1)
                .write_volatile(0x71 + page_index as u8);
        }
        let Some(frame) = core::ptr::NonNull::new(page_pointer) else {
            fail(b"contiguous physical page pointer was null");
        };
        if unsafe { memory::free_page(frame) } != Ok(()) {
            fail(b"contiguous physical page release failed");
        }
    }

    let Some(reused_pages) = memory::allocate_zeroed_pages(CONTIGUOUS_TEST_PAGES) else {
        fail(b"contiguous physical page reuse failed");
    };
    if reused_pages.as_ptr() as usize != contiguous_address {
        fail(b"physical allocator did not reuse the contiguous page run");
    }

    for offset in 0..(CONTIGUOUS_TEST_PAGES * page_size) {
        if unsafe { reused_pages.as_ptr().add(offset).read_volatile() } != 0 {
            fail(b"reused contiguous pages were not zero-filled");
        }
    }

    for page_index in 0..CONTIGUOUS_TEST_PAGES {
        let page_pointer = unsafe { reused_pages.as_ptr().add(page_index * page_size) };
        let Some(frame) = core::ptr::NonNull::new(page_pointer) else {
            fail(b"reused contiguous physical page pointer was null");
        };
        if unsafe { memory::free_page(frame) } != Ok(()) {
            fail(b"reused contiguous physical page release failed");
        }
    }

    serial_write(b"Physical page allocate/free/reuse: verified\r\n");
    serial_write(b"SHINU_MEMORY_REUSE_READY\r\n");
    serial_write(b"Physical contiguous page allocation/reuse: verified\r\n");
    serial_write(b"SHINU_MEMORY_CONTIGUOUS_READY\r\n");
    serial_write(b"SHINU_MEMORY_READY\r\n");
}

const BOOTSTRAP_STACK_SIZE: usize = 512 * 1024;
const BOOTSTRAP_STACK_GUARD_SIZE: usize = 32 * 1024;
const BOOTSTRAP_STACK_GUARD_BYTE: u8 = 0xA5;

#[repr(C, align(4096))]
struct BootstrapStack([u8; BOOTSTRAP_STACK_SIZE]);

pub(crate) fn bootstrap_stack_guard_intact() -> bool {
    let guard = core::ptr::addr_of!(BOOTSTRAP_STACK).cast::<u8>();
    for offset in 0..BOOTSTRAP_STACK_GUARD_SIZE {
        if unsafe { guard.add(offset).read_volatile() } != BOOTSTRAP_STACK_GUARD_BYTE {
            return false;
        }
    }
    true
}

#[used]
#[unsafe(no_mangle)]
static mut BOOTSTRAP_STACK: BootstrapStack = BootstrapStack([0; BOOTSTRAP_STACK_SIZE]);

core::arch::global_asm!(
    ".section .text, \"ax\", @progbits",
    ".global _start",
    ".type _start,@function",
    "_start:",
    "cli",
    "lea rsp, [rip + {stack}]",
    "add rsp, {stack_size}",
    "and rsp, -16",
    "xor rbp, rbp",
    "call {kernel_main}",
    "1:",
    "hlt",
    "jmp 1b",
    stack = sym BOOTSTRAP_STACK,
    stack_size = const BOOTSTRAP_STACK_SIZE,
    kernel_main = sym kernel_main,
);

#[unsafe(no_mangle)]
pub extern "C" fn kernel_main() -> ! {
    serial_init();

    let current_stack_pointer: u64;
    unsafe {
        asm!(
            "mov {}, rsp",
            out(reg) current_stack_pointer,
            options(nomem, nostack, preserves_flags),
        );
    }
    let stack_start = core::ptr::addr_of!(BOOTSTRAP_STACK) as u64;
    let stack_end = stack_start + BOOTSTRAP_STACK_SIZE as u64;
    let stack_guard_end = stack_start + BOOTSTRAP_STACK_GUARD_SIZE as u64;
    if current_stack_pointer < stack_guard_end || current_stack_pointer > stack_end {
        fail(b"kernel entry did not switch to the dedicated bootstrap stack");
    }
    unsafe {
        (stack_start as *mut u8)
            .write_bytes(BOOTSTRAP_STACK_GUARD_BYTE, BOOTSTRAP_STACK_GUARD_SIZE);
    }
    serial_write(b"SHINU_BOOTSTRAP_STACK_READY\r\n");
    serial_write(b"SHINU_BOOTSTRAP_STACK_SIZE=");
    serial_write_u64(BOOTSTRAP_STACK_SIZE as u64);
    serial_write(b"\r\nSHINU_BOOTSTRAP_STACK_GUARD_READY\r\n");
    serial_write(b"\r\nShinu OS kernel\r\n");
    serial_write(b"Architecture: x86_64\r\n");

    let cpu_info = cpu::identify();
    if !cpu::enable_nx(cpu_info.features) {
        fail(b"CPU does not support or could not enable NX page protections");
    }
    serial_write(b"Execute Disable (NX): enabled and verified\r\nSHINU_NX_READY\r\n");
    if !cpu::tsc_frequency_math_self_test()
        || !clock::arithmetic_self_test()
        || !pic::clock_calibration_math_self_test()
    {
        fail(b"clocksource frequency or time conversion arithmetic self-test failed");
    }
    serial_write(b"Clocksource frequency and conversion math: verified\r\n");
    serial_write(b"SHINU_CLOCK_MATH_READY\r\n");

    if !cpu_info.features.long_mode {
        fail(b"CPU does not support long mode");
    }
    if !fpu::initialize(cpu_info.features) {
        fail(b"CPU lacks the FXSR/SSE features required by kernel context switching");
    }
    serial_write(b"x87/SSE execution state enabled; AVX remains disabled until XSAVE support is implemented\r\n");
    serial_write(b"SHINU_FPU_READY\r\n");

    let smp_discovered = match smp::initialize_bsp(MP_REQUEST.response(), cpu::local_apic_id()) {
        Ok(count) => count,
        Err(_) => {
            serial_write(
                b"WARNING: Limine MP topology is invalid or unsupported; continuing BSP-only\r\n",
            );
            1
        }
    };
    serial_write(b"SMP logical CPUs discovered: ");
    serial_write_u64(smp_discovered as u64);
    serial_write(b"\r\nSHINU_SMP_DISCOVERED_CPUS=");
    serial_write_u64(smp_discovered as u64);
    serial_write(b"\r\nSHINU_SMP_DISCOVERY_READY\r\n");

    serial_write(b"CPU vendor: ");
    serial_write(&cpu_info.vendor);
    serial_write(b"\r\nCPU brand: ");
    serial_write(cpu_info.brand());
    serial_write(b"\r\nCPU family/model/stepping: ");
    serial_write_u64(cpu_info.family as u64);
    serial_write(b"/");
    serial_write_u64(cpu_info.model as u64);
    serial_write(b"/");
    serial_write_u64(cpu_info.stepping as u64);
    serial_write(b"\r\nCPU address widths: physical ");
    serial_write_u64(cpu_info.physical_address_bits as u64);
    serial_write(b", linear ");
    serial_write_u64(cpu_info.linear_address_bits as u64);
    serial_write(b" bits\r\nCPU max CPUID leaves: basic 0x");
    serial_write_hex(cpu_info.max_basic_leaf as u64);
    serial_write(b", extended 0x");
    serial_write_hex(cpu_info.max_extended_leaf as u64);
    serial_write(b"\r\nCPU features: ");
    print_cpu_features(cpu_info.features);
    serial_write(b"\r\nSHINU_CPU_READY\r\n");

    if !BASE_REVISION.is_supported() {
        fail(b"Limine base revision 6 is not supported");
    }

    serial_write(b"Limine base revision 6: supported\r\n");

    // Capture only copied framebuffer metadata now; the backbuffer allocation
    // must wait until the physical allocator and kernel heap are initialized.
    let framebuffer_info = FRAMEBUFFER
        .response()
        .and_then(|response| response.framebuffers().first())
        .and_then(|framebuffer| terminal::capture(framebuffer).ok());

    if !gdt::initialize() {
        fail(b"GDT/TSS installation verification failed");
    }

    serial_write(b"CPU GDT and TSS: loaded\r\n");
    serial_write(b"SHINU_GDT_TSS_READY\r\n");

    if !interrupts::initialize() {
        fail(b"IDT installation verification failed");
    }

    serial_write(b"CPU exception IDT and IRQ vectors: 51 gates installed, including the SMP IPI and APIC spurious vector; IST stacks configured\r\n");
    serial_write(b"SHINU_IDT_READY\r\n");
    serial_write(b"SHINU_KERNEL_SYMBOL_ANCHOR=0x");
    serial_write_hex(pic::shinu_irq_dispatch as *const () as usize as u64);
    serial_write(b"\r\n");

    #[cfg(feature = "smp-test-hooks")]
    run_exception_self_test_if_requested();

    if let Some(info) = BOOTLOADER_INFO.response() {
        serial_write(b"Bootloader: ");
        serial_write(info.name().as_bytes());
        serial_write(b" ");
        serial_write(info.version().as_bytes());
        serial_write(b"\r\n");
    } else {
        serial_write(b"WARNING: bootloader information was not provided\r\n");
    }

    let Some(memory_map) = MEMORY_MAP.response() else {
        fail(b"memory map response was not provided");
    };

    let Some(hhdm) = HHDM.response() else {
        fail(b"HHDM response was not provided");
    };

    let summary = match memory::initialize(memory_map.entries(), hhdm.offset) {
        Ok(summary) => summary,
        Err(_) => fail(b"physical memory manager initialization failed"),
    };

    serial_write(b"Usable memory regions: ");
    serial_write_u64(summary.region_count as u64);
    serial_write(b"\r\nUsable memory: ");
    serial_write_u64(summary.usable_bytes);
    serial_write(b" bytes\r\n");

    verify_page_allocator();

    #[cfg(feature = "smp-test-hooks")]
    {
        if !memory::allocation_failure_self_test() {
            fail(b"physical-page allocation rollback/quarantine self-test failed");
        }
        serial_write(b"SHINU_MEMORY_ALLOC_FAILURE_ROLLBACK_OK\r\n");

        if !virtio_blk::dma_ownership_self_test() {
            fail(b"VirtIO DMA reset ownership self-test failed");
        }
        serial_write(b"SHINU_VIRTIO_DMA_OWNERSHIP_OK\r\n");
    }

    let heap_summary = match heap::initialize_and_test() {
        Ok(summary) => summary,
        Err(_) => fail(b"kernel heap initialization or self-test failed"),
    };

    serial_write(b"Kernel heap: ");
    serial_write_u64(heap_summary.pages_allocated as u64);
    serial_write(b" pages allocated, ");
    serial_write_u64(heap_summary.pages_reclaimed as u64);
    serial_write(b" pages reclaimed, ");
    serial_write_u64(heap_summary.free_bytes as u64);

    serial_write(b" free bytes; Vec capacity ");
    serial_write_u64(heap_summary.vector_capacity as u64);
    serial_write(b"\r\nSHINU_HEAP_RECLAIM_READY\r\nSHINU_HEAP_READY\r\n");

    if !uefi_runtime::self_test() {
        fail(b"UEFI runtime memory-map parser self-test failed");
    }
    serial_write(b"SHINU_UEFI_RUNTIME_PARSER_SELF_TEST_READY\r\n");
    let efi_system_table = EFI_REQUEST
        .response()
        .map(|response| response.address as u64);
    let efi_memory_map = EFI_MEMMAP_REQUEST.response().map(|response| {
        (
            response.memmap(),
            response.desc_size as usize,
            response.desc_version as u32,
        )
    });
    match uefi_runtime::discover(efi_system_table, efi_memory_map) {
        uefi_runtime::Discovery::Ready(info) => {
            serial_write(b"UEFI Runtime Services metadata: ");
            serial_write_u64(info.runtime_region_count as u64);
            serial_write(b" runtime regions, ");
            serial_write_u64(info.runtime_page_count);
            serial_write(b" pages; runtime mapping initialization pending\r\n");
            serial_write(b"SHINU_UEFI_RUNTIME_DISCOVERY_READY\r\n");
        }
        uefi_runtime::Discovery::Unavailable => {
            serial_write(
                b"UEFI Runtime Services metadata unavailable; guest reset/shutdown disabled\r\n",
            );
            serial_write(b"SHINU_UEFI_RUNTIME_DISCOVERY_UNAVAILABLE\r\n");
        }
        uefi_runtime::Discovery::Invalid => {
            serial_write(
                b"UEFI Runtime Services metadata invalid; guest reset/shutdown disabled\r\n",
            );
            serial_write(b"SHINU_UEFI_RUNTIME_DISCOVERY_INVALID\r\n");
        }
    }

    let framebuffer_mapping = framebuffer_info.map(|info| {
        let first = info.address() as u64;
        let last = first + info.scanout_bytes() as u64 - 1;
        (first, last)
    });
    let video_ready = framebuffer_info.and_then(|info| terminal::initialize(info).ok());
    if let Some((width, height)) = video_ready {
        input::set_display_size(width, height);
        serial_write(b"Framebuffer graphics: ");
        serial_write_u64(width as u64);
        serial_write(b"x");
        serial_write_u64(height as u64);
        serial_write(b"\r\nSHINU_VIDEO_READY\r\n");
    } else {
        serial_write(
            b"WARNING: framebuffer graphics unavailable; serial console remains active\r\n",
        );
    }
    if let Some((first, last)) = framebuffer_mapping {
        if let Some(pat) = cpu::read_pat(cpu_info.features) {
            let first_index = paging::current_mapping_pat_index(first);
            let last_index = paging::current_mapping_pat_index(last);
            serial_write(b"SHINU_FRAMEBUFFER_PAT=");
            serial_write_hex(pat);
            serial_write(b" first_index=");
            if let Some(index) = first_index {
                serial_write_u64(index as u64);
                serial_write(b" first_type=");
                print_pat_memory_type(((pat >> (index * 8)) & 0xFF) as u8);
            } else {
                serial_write(b"unmapped");
            }
            serial_write(b" last_index=");
            if let Some(index) = last_index {
                serial_write_u64(index as u64);
                serial_write(b" last_type=");
                print_pat_memory_type(((pat >> (index * 8)) & 0xFF) as u8);
            } else {
                serial_write(b"unmapped");
            }
            serial_write(b"\r\n");
        } else {
            serial_write(b"SHINU_FRAMEBUFFER_PAT=unavailable\r\n");
        }
    }

    if !syscall::process_permission_mapping_self_test() {
        fail(b"process and user-file permission errors did not map to EACCES");
    }
    serial_write(b"Process and user-file permission errno mapping: verified\r\n");
    if !elf::self_test() {
        fail(b"ELF64 parser self-test failed");
    }
    if !tty::self_test_passed() {
        fail(b"TTY canonical line buffer self-test failed");
    }
    serial_write(b"Static ELF64 parser validation: verified\r\n");
    serial_write(b"TTY canonical line buffer bounds: verified\r\nSHINU_TTY_BUFFER_READY\r\n");
    serial_write(b"SHINU_ELF_PARSER_READY\r\n");

    let rsdp_address = RSDP
        .response()
        .map(|response| response.address as u64)
        .unwrap_or(0);
    // Base Revision 6 reports the RSDP as an HHDM virtual address.
    let rsdp_physical = rsdp_address
        .checked_sub(hhdm.offset)
        .filter(|_| rsdp_address >= hhdm.offset)
        .unwrap_or(rsdp_address);

    let acpi_info = match acpi::discover(
        rsdp_physical,
        memory_map.entries(),
        cpu_info.physical_address_bits,
    ) {
        Ok(info) => {
            serial_write(b"ACPI revision: ");
            serial_write_u64(info.rsdp_revision as u64);
            serial_write(b", root: ");
            serial_write(&info.root_signature);
            serial_write(b", tables: ");
            serial_write_u64(info.root_table_count as u64);
            serial_write(b"\r\nACPI local APIC address: 0x");
            serial_write_hex(info.local_apic_address);
            serial_write(b"\r\nACPI CPUs: ");
            serial_write_u64(info.enabled_processor_count as u64);
            serial_write(b"/");
            serial_write_u64(info.processor_count as u64);
            serial_write(b", I/O APICs: ");
            serial_write_u64(info.io_apic_count as u64);
            serial_write(b"\r\nACPI NMI sources: ");
            serial_write_u64(info.nmi_source_count as u64);
            serial_write(b", Local APIC NMI entries: ");
            serial_write_u64(info.local_apic_nmi_count as u64);
            if info.pci_mcfg_valid {
                serial_write(b"\r\nACPI PCIe ECAM segments: ");
                serial_write_u64(info.pci_segment_count as u64);
                serial_write(b"\r\nSHINU_ACPI_MCFG_READY\r\n");
            } else if info.pci_mcfg_present {
                serial_write(b"\r\nWARNING: ACPI MCFG is present but failed validation; PCIe enumeration disabled\r\n");
                serial_write(b"SHINU_ACPI_MCFG_INVALID\r\n");
            } else {
                serial_write(b"\r\nACPI MCFG not present; PCIe enumeration unavailable\r\n");
                serial_write(b"SHINU_ACPI_MCFG_UNAVAILABLE\r\n");
            }
            for io_apic in info.io_apics.iter().flatten() {
                serial_write(b"\r\nACPI I/O APIC ID ");
                serial_write_u64(io_apic.id as u64);
                serial_write(b": MMIO 0x");
                serial_write_hex(io_apic.physical_address as u64);
                serial_write(b", GSI base: ");
                serial_write_u64(io_apic.global_irq_base as u64);
            }
            for (irq, override_info) in info.interrupt_overrides.iter().enumerate() {
                if let Some(override_info) = override_info {
                    serial_write(b"\r\nACPI ISA IRQ ");
                    serial_write_u64(irq as u64);
                    serial_write(b" override: GSI ");
                    serial_write_u64(override_info.global_irq as u64);
                    serial_write(b", flags 0x");
                    serial_write_hex(override_info.flags as u64);
                }
            }
            serial_write(b"\r\nSHINU_ACPI_READY\r\n");
            Some(info)
        }
        Err(_) => {
            serial_write(b"WARNING: ACPI discovery unavailable or invalid; keeping legacy PIC\r\n");
            None
        }
    };

    let paging_summary = match paging::initialize_and_test() {
        Ok(summary) => summary,
        Err(error) => fail(paging::error_message(error)),
    };

    #[cfg(feature = "smp-test-hooks")]
    {
        if !paging::allocation_failure_self_test() {
            fail(b"page-table allocation failure rollback self-test failed");
        }
        serial_write(b"SHINU_PAGE_TABLE_ALLOC_FAILURE_ROLLBACK_OK\r\n");
    }

    serial_write(b"Virtual page mapping: 0x");
    serial_write_hex(paging_summary.virtual_address);
    serial_write(b" -> physical 0x");
    serial_write_hex(paging_summary.physical_address);
    serial_write(b" (map/read/write/unmap verified)\r\n");
    serial_write(b"User page mapping: 0x");
    serial_write_hex(paging_summary.user_virtual_address);
    serial_write(b"; supervisor mapping: 0x");
    serial_write_hex(paging_summary.supervisor_virtual_address);
    serial_write(b" (U/S hierarchy and supervisor-leaf protection verified)\r\n");
    serial_write(b"SHINU_PAGING_USER_READY\r\n");
    serial_write(b"Independent address-space root: 0x");
    serial_write_hex(paging_summary.address_space_root);
    serial_write(b"; isolated user VA: 0x");
    serial_write_hex(paging_summary.isolated_user_address);
    serial_write(b" (kernel-half shared, user-half isolated, CR3 unchanged)\r\n");
    serial_write(b"SHINU_ADDRESS_SPACE_READY\r\n");
    serial_write(b"SHINU_PAGING_READY\r\n");

    match uefi_runtime::initialize(efi_system_table, efi_memory_map, hhdm.offset) {
        Ok(Some(info)) if uefi_runtime::reset_system_available() => {
            serial_write(b"UEFI Runtime Services virtual map initialized: ");
            serial_write_u64(info.runtime_region_count as u64);
            serial_write(b" regions, ");
            serial_write_u64(info.runtime_page_count);
            serial_write(b" pages; ResetSystem validated on BSP\r\n");
            serial_write(b"SHINU_UEFI_RUNTIME_MAPPING_READY\r\n");
            serial_write(b"SHINU_UEFI_RESET_SYSTEM_READY\r\n");
        }
        Ok(Some(_)) => {
            serial_write(b"WARNING: UEFI virtual map initialized but ResetSystem validation failed; guest power control disabled\r\n");
            serial_write(b"SHINU_UEFI_RUNTIME_MAPPING_READY\r\n");
            serial_write(b"SHINU_UEFI_RESET_SYSTEM_UNAVAILABLE\r\n");
        }
        Ok(None) => {
            serial_write(b"UEFI Runtime Services unavailable on this boot path; guest power control disabled\r\n");
            serial_write(b"SHINU_UEFI_RUNTIME_MAPPING_UNAVAILABLE\r\n");
        }
        Err(error) => {
            serial_write(b"WARNING: UEFI Runtime Services mapping or validation failed; guest power control disabled\r\n");
            match error {
                uefi_runtime::InitializationError::InvalidMemoryMap => {
                    serial_write(b"SHINU_UEFI_RUNTIME_ERROR=INVALID_MEMORY_MAP\r\n");
                }
                uefi_runtime::InitializationError::InvalidSystemTable => {
                    serial_write(b"SHINU_UEFI_RUNTIME_ERROR=INVALID_SYSTEM_TABLE\r\n");
                }
                uefi_runtime::InitializationError::InvalidRuntimeServicesTable => {
                    serial_write(b"SHINU_UEFI_RUNTIME_ERROR=INVALID_RUNTIME_SERVICES_TABLE\r\n");
                }
                uefi_runtime::InitializationError::UnsupportedRuntimeDescriptor => {
                    serial_write(b"SHINU_UEFI_RUNTIME_ERROR=UNSUPPORTED_RUNTIME_DESCRIPTOR\r\n");
                    if let Some((memory_type, attributes)) =
                        uefi_runtime::first_unsupported_runtime_descriptor(efi_memory_map)
                    {
                        serial_write(b"SHINU_UEFI_RUNTIME_UNSUPPORTED_TYPE=0x");
                        serial_write_hex(memory_type as u64);
                        serial_write(b" ATTRIBUTES=0x");
                        serial_write_hex(attributes);
                        serial_write(b"\r\n");
                    }
                }
                uefi_runtime::InitializationError::UnsupportedMemoryAttributes => {
                    serial_write(b"SHINU_UEFI_RUNTIME_ERROR=UNSUPPORTED_MEMORY_ATTRIBUTES\r\n");
                }
                uefi_runtime::InitializationError::RuntimeMappingFailed => {
                    serial_write(b"SHINU_UEFI_RUNTIME_ERROR=RUNTIME_MAPPING_FAILED\r\n");
                }
                uefi_runtime::InitializationError::SetVirtualAddressMapFailed => {
                    serial_write(b"SHINU_UEFI_RUNTIME_ERROR=SET_VIRTUAL_ADDRESS_MAP_FAILED\r\n");
                }
                uefi_runtime::InitializationError::InvalidConvertedRuntimeServices => {
                    serial_write(
                        b"SHINU_UEFI_RUNTIME_ERROR=INVALID_CONVERTED_RUNTIME_SERVICES\r\n",
                    );
                }
            }
            serial_write(b"SHINU_UEFI_RUNTIME_MAPPING_FAILED\r\n");
        }
    }

    if !pci::extended_capability_decode_self_test() {
        fail(b"PCI Express extended-capability decoding self-test failed");
    }
    serial_write(b"PCI Express extended-capability decoding: verified\r\n");
    serial_write(b"SHINU_PCI_EXT_CAPABILITY_DECODE_READY\r\n");

    if !pci::capability_decode_self_test() {
        fail(b"PCI conventional capability decoding self-test failed");
    }
    serial_write(b"PCI conventional capability decoding: verified\r\n");
    serial_write(b"SHINU_PCI_CAPABILITY_DECODE_READY\r\n");

    if !pci::bar_decode_self_test() {
        fail(b"PCI BAR register decoding self-test failed");
    }
    serial_write(b"PCI BAR register decoding: verified\r\n");
    serial_write(b"SHINU_PCI_BAR_DECODE_READY\r\n");

    if !virtio_blk::capability_decode_self_test() {
        fail(b"VirtIO modern PCI capability decoder self-test failed");
    }
    serial_write(b"VirtIO modern PCI capability decoding: verified\r\n");
    serial_write(b"SHINU_VIRTIO_PCI_CAPABILITY_DECODE_READY\r\n");

    let pci_summary = match acpi_info.as_ref() {
        Some(info) => match pci::initialize(info) {
            Ok(summary) => summary,
            Err(_) => {
                serial_write(b"WARNING: PCIe ECAM enumeration failed\r\n");
                pci::PciSummary::empty()
            }
        },
        None => pci::PciSummary::empty(),
    };
    serial_write(b"PCIe inventory: ");
    serial_write_u64(pci_summary.device_count as u64);
    serial_write(b" functions across ");
    serial_write_u64(pci_summary.segment_count as u64);
    serial_write(b" segment(s), ");
    serial_write_u64(pci_summary.bus_count as u64);
    serial_write(b" bus(es), ");
    serial_write_u64(pci_summary.bridge_count as u64);
    serial_write(b" bridge(s), ");
    serial_write_u64(pci_summary.nonzero_bar_count as u64);
    serial_write(b" nonzero BAR(s) (");
    serial_write_u64(pci_summary.io_bar_count as u64);
    serial_write(b" I/O, ");
    serial_write_u64(pci_summary.memory_bar_count as u64);
    serial_write(b" memory, ");
    serial_write_u64(pci_summary.memory_64_bar_count as u64);
    serial_write(b" 64-bit), capabilities: ");
    serial_write_u64(pci_summary.capability_count as u64);
    serial_write(b" (");
    serial_write_u64(pci_summary.power_management_capability_count as u64);
    serial_write(b" PM, ");
    serial_write_u64(pci_summary.pcie_capability_count as u64);
    serial_write(b" PCIe, ");
    serial_write_u64(pci_summary.msi_capability_count as u64);
    serial_write(b" MSI, ");
    serial_write_u64(pci_summary.msix_capability_count as u64);
    serial_write(b" MSI-X), malformed chains: ");
    serial_write_u64(pci_summary.malformed_capability_chain_count as u64);
    serial_write(b", extended capabilities: ");
    serial_write_u64(pci_summary.extended_capability_count as u64);
    serial_write(b" (AER ");
    serial_write_u64(pci_summary.aer_extended_capability_count as u64);
    serial_write(b", DSN ");
    serial_write_u64(pci_summary.dsn_extended_capability_count as u64);
    serial_write(b", ACS ");
    serial_write_u64(pci_summary.acs_extended_capability_count as u64);
    serial_write(b", ARI ");
    serial_write_u64(pci_summary.ari_extended_capability_count as u64);
    serial_write(b", ATS ");
    serial_write_u64(pci_summary.ats_extended_capability_count as u64);
    serial_write(b", SR-IOV ");
    serial_write_u64(pci_summary.sriov_extended_capability_count as u64);
    serial_write(b", ReBAR ");
    serial_write_u64(pci_summary.resizable_bar_extended_capability_count as u64);
    serial_write(b", LTR ");
    serial_write_u64(pci_summary.ltr_extended_capability_count as u64);
    serial_write(b"), malformed extended chains: ");
    serial_write_u64(pci_summary.malformed_extended_capability_chain_count as u64);
    serial_write(b"\r\n");
    serial_write(b"SHINU_PCI_READY\r\n");
    if pci_summary.capability_count > 0 {
        serial_write(b"SHINU_PCI_CAPABILITY_READY\r\n");
    }
    if pci_summary.extended_capability_count > 0 {
        serial_write(b"SHINU_PCI_EXT_CAPABILITY_READY\r\n");
    }
    if pci_summary.nonzero_bar_count > 0 {
        serial_write(b"SHINU_PCI_BAR_READY\r\n");
    }
    if pci_summary.device_count > 0 {
        serial_write(b"SHINU_PCI_DEVICE_READY\r\n");
    }
    if pci_summary.bridge_count > 0 {
        serial_write(b"SHINU_PCI_BRIDGE_READY\r\n");
    }
    if pci_summary.bus_count > 1 {
        serial_write(b"SHINU_PCI_SECONDARY_BUS_READY\r\n");
    }

    match virtio_blk::initialize() {
        Ok(Some(info)) => {
            serial_write(b"VirtIO block device initialized: ");
            serial_write_u64(info.capacity_sectors);
            serial_write(b" sectors (512-byte), ");
            if info.device_read_only {
                serial_write(b"device read-only");
            } else {
                serial_write(b"device writable");
            }
            serial_write(b", cache flush: ");
            if info.flush_supported {
                serial_write(b"supported");
            } else {
                serial_write(b"not advertised");
            }
            serial_write(b"\r\nSHINU_VIRTIO_BLK_READY\r\n");
        }
        Ok(None) => {
            serial_write(b"No supported legacy VirtIO block device found\r\n");
        }
        Err(_) => {
            serial_write(b"WARNING: legacy VirtIO block initialization failed\r\n");
            if block_test_requested() {
                fail(b"requested VirtIO block self-test device could not be initialized");
            }
        }
    }

    let mut apic_probe = None;
    let force_legacy_pic = apic_disabled_requested();

    if force_legacy_pic {
        serial_write(
            b"Legacy PIC/PIT forced by boot parameter; preferring LINT0 ExtINT virtual-wire delivery\r\n",
        );
    }

    if cpu_info.features.apic && cpu_info.features.msr {
        if let Some(info) = acpi_info.as_ref() {
            match apic::probe(info) {
                Ok(summary) => {
                    serial_write(b"Local APIC probe: ID ");
                    serial_write_u64(summary.local_apic_id as u64);
                    serial_write(b", version 0x");
                    serial_write_hex(summary.local_apic_version as u64);
                    serial_write(b", max LVT entry ");
                    serial_write_u64(summary.local_apic_max_lvt as u64);

                    for io_apic in summary.io_apics.iter().flatten() {
                        serial_write(b"\r\nI/O APIC probe: ID ");
                        serial_write_u64(io_apic.hardware_id as u64);
                        serial_write(b", version 0x");
                        serial_write_hex(io_apic.version as u64);
                        serial_write(b", redirection entries ");
                        serial_write_u64(io_apic.redirection_entries as u64);
                    }

                    if force_legacy_pic
                        && !apic::supports_legacy_pic_virtual_wire(info, summary.local_apic_id)
                    {
                        serial_write(
                            b"WARNING: LINT0 is reserved for NMI; cannot use PIC virtual-wire delivery\r\n",
                        );
                    } else {
                        serial_write(b"\r\nSHINU_APIC_PROBE_READY\r\n");
                        apic_probe = Some((*info, summary));
                    }
                }
                Err(_) => {
                    serial_write(b"WARNING: APIC MMIO probe failed; keeping legacy PIC\r\n");
                }
            }
        }
    } else {
        serial_write(b"WARNING: CPU APIC/MSR support unavailable; keeping legacy PIC\r\n");
    }

    if force_legacy_pic && apic_probe.is_none() && cpu_info.features.apic && cpu_info.features.msr {
        if apic::disable_for_legacy_pic().is_err() {
            fail(b"local APIC could not be disabled after PIC virtual-wire probe failed");
        }
        serial_write(b"Local APIC disabled; using direct legacy PIC/PIT fallback\r\n");
    }

    pic::initialize_timer();
    serial_write(b"8259 compatibility controller prepared; PIT programmed for 100 Hz\r\n");

    let tsc_frequency_hz = if cpu_info.features.tsc
        && (cpu_info.features.invariant_tsc || cfg!(feature = "qemu-perf-counter"))
    {
        cpu_info
            .tsc_frequency_hz
            .or_else(pic::calibrate_tsc_frequency)
    } else {
        None
    };
    if clock::initialize(
        cpu_info.features.tsc && cpu_info.features.invariant_tsc,
        tsc_frequency_hz,
    ) {
        serial_write(b"Clocksource: invariant TSC, frequency ");
        serial_write_u64(tsc_frequency_hz.unwrap_or(0));
        serial_write(b" Hz\r\nSHINU_CLOCKSOURCE_TSC_READY\r\n");
    } else {
        serial_write(
            b"Clocksource: 100 Hz interrupt-tick fallback\r\nSHINU_CLOCKSOURCE_TICK_READY\r\n",
        );
    }
    serial_write(b"SHINU_CLOCKSOURCE_READY\r\n");
    if clock::performance_counter_available() {
        if clock::uses_invariant_tsc() {
            serial_write(b"SHINU_PERF_CLOCK_SOURCE=INVARIANT_TSC\r\n");
        } else {
            serial_write(b"SHINU_PERF_CLOCK_SOURCE=QEMU_CALIBRATED_TSC\r\n");
        }
        serial_write(b"SHINU_PERF_CLOCK_READY\r\n");
    }

    let controller_ready = match i8042::initialize() {
        Ok(auxiliary) => {
            if auxiliary {
                serial_write(b"i8042 controller initialized; auxiliary channel detected\r\n");
            } else {
                serial_write(b"i8042 controller initialized; auxiliary channel unavailable\r\n");
            }
            true
        }
        Err(_) => {
            serial_write(b"WARNING: i8042 controller unavailable\r\n");
            false
        }
    };

    let mut keyboard_ready = if controller_ready {
        match keyboard::initialize() {
            Ok(()) => {
                serial_write(b"PS/2 keyboard initialized; awaiting interrupt routing\r\n");
                true
            }
            Err(_) => {
                serial_write(b"WARNING: PS/2 keyboard unavailable\r\n");
                false
            }
        }
    } else {
        false
    };

    let mouse_disabled = mouse_disabled_requested();
    let mut mouse_ready = if controller_ready && !mouse_disabled {
        match mouse::initialize() {
            Ok(()) => {
                serial_write(b"PS/2 mouse initialized; awaiting interrupt routing\r\n");
                true
            }
            Err(_) => {
                serial_write(b"WARNING: optional PS/2 mouse unavailable; continuing without pointer input\r\n");
                false
            }
        }
    } else {
        if mouse_disabled {
            serial_write(b"PS/2 mouse disabled for fallback verification\r\n");
            serial_write(b"SHINU_MOUSE_DISABLED_FALLBACK\r\n");
        }
        false
    };

    let mouse_route_disabled = mouse_route_disabled_requested();
    let mut mouse_route_ready = false;
    let apic_ready = match apic_probe {
        Some((info, probe)) => match apic::initialize(
            &info,
            &probe,
            keyboard_ready && !force_legacy_pic,
            mouse_ready && !mouse_route_disabled && !force_legacy_pic,
        ) {
            Ok(routes) if force_legacy_pic => {
                if apic::enable_legacy_pic_virtual_wire().is_err() {
                    fail(b"Local APIC could not establish the legacy PIC ExtINT route");
                }
                // APIC initialization masks the 8259s; restore PIT/IRQ0 now
                // that LINT0 is configured to forward the PIC's ExtINT signal.
                pic::initialize_timer();
                serial_write(
                    b"Local APIC LINT0 ExtINT virtual-wire active; device/timer IRQs use 8259 PIC/PIT\r\n",
                );
                serial_write(b"SHINU_PIC_VIRTUAL_WIRE_READY\r\n");
                let _ = routes;
                false
            }
            Ok(routes) => {
                serial_write(b"xAPIC + I/O APIC routing active; Local APIC timer initial count ");
                serial_write_u64(routes.local_timer_initial_count as u64);
                if let Some(gsi) = routes.keyboard_gsi {
                    serial_write(b", keyboard GSI ");
                    serial_write_u64(gsi as u64);
                }
                if let Some(gsi) = routes.mouse_gsi {
                    mouse_route_ready = true;
                    serial_write(b", mouse GSI ");
                    serial_write_u64(gsi as u64);
                }
                if routes.local_nmi_lint_mask != 0 {
                    serial_write(b"\r\nLocal APIC NMI inputs configured: LINT mask 0x");
                    serial_write_hex(routes.local_nmi_lint_mask as u64);
                    serial_write(b"\r\nSHINU_APIC_NMI_READY");
                }
                serial_write(b"\r\nSHINU_LAPIC_TIMER_READY\r\n");
                serial_write(b"SHINU_APIC_READY\r\n");
                true
            }
            Err(_) => {
                if force_legacy_pic && apic::disable_for_legacy_pic().is_err() {
                    fail(b"local APIC could not be disabled after virtual-wire initialization failed");
                }
                false
            }
        },
        None => false,
    };

    if !apic_ready {
        if let Some((info, _)) = apic_probe.as_ref() {
            if info.nmi_source_count != 0 {
                serial_write(b"WARNING: MADT I/O APIC NMI sources are not yet supported; leaving their routes untouched\r\n");
            }
        }
        if keyboard_ready {
            pic::enable_keyboard_irq();
        }
        if mouse_ready && !mouse_route_disabled {
            pic::enable_mouse_irq();
            mouse_route_ready = true;
        }
        serial_write(b"Legacy PIC/PIT interrupt routing active\r\n");
        serial_write(b"SHINU_PIC_FALLBACK_READY\r\n");
    }

    if mouse_ready && !mouse_route_ready {
        serial_write(b"WARNING: PS/2 mouse detected but no safe IRQ12 route was available; pointer input disabled\r\n");
        if mouse_route_disabled {
            serial_write(b"SHINU_MOUSE_NO_ROUTE_FALLBACK\r\n");
        }
    }

    if controller_ready
        && i8042::enable_irqs(keyboard_ready, mouse_ready && mouse_route_ready).is_err()
    {
        serial_write(
            b"WARNING: i8042 device IRQ configuration failed; input devices remain unavailable\r\n",
        );
        keyboard_ready = false;
        mouse_ready = false;
        mouse_route_ready = false;
    }

    if mouse_ready && mouse_route_ready {
        if mouse::enable_streaming().is_err() {
            serial_write(b"WARNING: PS/2 mouse streaming could not be enabled; pointer input unavailable\r\n");
            // Keep the routed IRQ enabled: the device may have accepted the
            // command even if its acknowledgement was lost, so drain any data.
            mouse_ready = false;
        }
    }
    input::set_keyboard_available(keyboard_ready);
    if !mouse_ready || !mouse_route_ready {
        input::set_pointer_available(false);
    }

    if apic_ready && virtio_blk::enable_msix_interrupts() {
        serial_write(b"VirtIO block MSI-X completion interrupts enabled\r\n");
        serial_write(b"SHINU_VIRTIO_MSIX_READY\r\n");
    } else {
        serial_write(b"VirtIO block completion uses polling fallback\r\n");
    }

    #[cfg(feature = "smp-test-hooks")]
    if virtio_request_timeout_test_requested() {
        if !virtio_blk::request_timeout_and_dma_self_test() {
            fail(b"VirtIO request timeout/reset DMA ownership self-test failed");
        }
        loop {
            unsafe {
                asm!("cli; hlt", options(nomem, nostack));
            }
        }
    }

    #[cfg(feature = "smp-test-hooks")]
    if virtio_request_fault_injection_test_requested() {
        if virtio_blk::info().is_none() || !virtio_blk::request_fault_injection_self_test() {
            fail(b"VirtIO notification/completion fault-injection self-test failed");
        }
        serial_write(b"SHINU_VIRTIO_REQUEST_FAULT_INJECTION_OK\r\n");
    }

    run_keyboard_self_test(keyboard_ready);
    run_mouse_self_test(mouse_ready, mouse_route_ready);

    #[cfg(feature = "smp-test-hooks")]
    if let Some(fault) = power_test_fault_requested() {
        power::set_test_fault(fault);
        serial_write(b"SHINU_POWER_FAULT_INJECTION_REQUESTED=1\r\n");
    }
    let smp_timeout_test = smp_timeout_test_requested();
    let smp_timeout_late_entry_test = smp_timeout_late_entry_test_requested();
    let smp_tlb_timeout_test = smp_tlb_timeout_test_requested();
    let smp_ap_timer_failure_test = smp_ap_timer_failure_test_requested();
    smp::set_tlb_ack_timeout_test_requested(smp_tlb_timeout_test);
    smp::set_ap_timer_failure_test_requested(smp_ap_timer_failure_test);
    if smp_tlb_timeout_test {
        serial_write(b"SHINU_SMP_TLB_ACK_TIMEOUT_TEST_REQUESTED=1\r\n");
    }
    if smp_ap_timer_failure_test {
        serial_write(b"SHINU_SMP_AP_TIMER_FAILURE_TEST_REQUESTED=1\r\n");
    }
    if smp_timeout_test {
        serial_write(b"SHINU_SMP_FAULT_INJECTION_REQUESTED=1\r\n");
    }

    interrupts::disable();
    let stack_size_supported = STACK_SIZE_REQUEST.response().is_some();
    let smp_summary = if apic_ready {
        if let Some(info) = acpi_info.as_ref() {
            smp::start_aps(
                info,
                stack_size_supported,
                smp_timeout_test,
                smp_timeout_late_entry_test,
            )
        } else {
            smp::summary()
        }
    } else {
        smp::summary()
    };
    serial_write(b"SMP CPUs online: ");
    serial_write_u64(smp_summary.online_cpus as u64);
    serial_write(b"/");
    serial_write_u64(smp_discovered as u64);
    serial_write(b", targeted IPI acknowledgements: ");
    serial_write_u64(smp_summary.ipi_acknowledgements as u64);
    serial_write(b"\r\n");
    if smp_discovered > 1 && smp_summary.online_cpus == 1 {
        serial_write(b"WARNING: secondary processors were discovered but none passed AP startup; BSP-only execution retained\r\n");
    }
    if !stack_size_supported {
        serial_write(b"WARNING: Limine did not acknowledge the 64 KiB AP stack request; AP startup disabled\r\n");
    }
    serial_write(b"SHINU_SMP_ONLINE_CPUS=");
    serial_write_u64(smp_summary.online_cpus as u64);
    serial_write(b"\r\nSHINU_SMP_IPI_ACKS=");
    serial_write_u64(smp_summary.ipi_acknowledgements as u64);
    serial_write(b"\r\nSHINU_SMP_READY\r\n");
    if let Some(passed) = smp::finish_ap_timeout_test() {
        if passed {
            serial_write(b"SHINU_SMP_FAULT_INJECTION_AP_ENTERED=1\r\n");
            serial_write(b"SHINU_SMP_FAULT_INJECTION_AP_OBSERVED_FAILED=1\r\n");
            if smp_timeout_late_entry_test {
                serial_write(b"SHINU_SMP_FAULT_INJECTION_AP_ENTERED_AFTER_FAILED=1\r\n");
            }
            serial_write(b"SHINU_SMP_FAULT_INJECTION_RESULT=PASS\r\n");
        } else {
            serial_write(b"SHINU_SMP_FAULT_INJECTION_RESULT=FAIL\r\n");
            fail(b"SMP AP startup-timeout fault-injection handshake failed");
        }
    }

    // AP timer calibration measures against BSP-owned clock ticks, so the
    // BSP must accept its timer interrupt while APs perform calibration.
    interrupts::enable();
    let scheduler_timer_ready_cpus = smp::prepare_scheduler_aps();
    interrupts::disable();
    serial_write(b"SMP scheduler timer-ready CPUs: ");
    serial_write_u64(scheduler_timer_ready_cpus as u64);
    serial_write(b"\r\nSHINU_SMP_SCHEDULER_TIMER_READY_CPUS=");
    serial_write_u64(scheduler_timer_ready_cpus as u64);
    serial_write(b"\r\n");

    if scheduler::initialize().is_err() {
        fail(b"kernel scheduler initialization failed");
    }
    if power::initialize_worker().is_err() {
        fail(b"BSP firmware worker initialization failed");
    }
    if scheduler::start().is_err() {
        fail(b"kernel scheduler start failed");
    }
    let scheduler_online_cpus = smp::start_scheduler_aps();
    serial_write(b"SMP scheduler-online CPUs: ");
    serial_write_u64(scheduler_online_cpus as u64);
    serial_write(b"\r\nSHINU_SMP_SCHEDULER_ONLINE_CPUS=");
    serial_write_u64(scheduler_online_cpus as u64);
    serial_write(b"\r\n");

    #[cfg(feature = "smp-test-hooks")]
    {
        if !scheduler::elf_allocation_failure_self_test(userland_bootstrap::shell_binary_for_test())
        {
            fail(b"ELF process allocation failure rollback self-test failed");
        }
        serial_write(b"SHINU_ELF_ALLOC_FAILURE_ROLLBACK_OK\r\n");

        if !scheduler::task_slot_quarantine_self_test() {
            fail(b"quarantined task slot was incorrectly reusable");
        }
        serial_write(b"SHINU_TASK_SLOT_QUARANTINE_OK\r\n");
    }
    let first_task = match scheduler::spawn(task_lifecycle_test, 0) {
        Ok(task_id) => task_id,
        Err(_) => fail(b"runtime kernel task creation failed"),
    };
    serial_write(b"Round-robin kernel scheduler started; runtime task slot ");
    serial_write_u64(first_task.slot() as u64);
    serial_write(b" created\r\n");

    let target_ticks = clock::ticks().saturating_add(5);
    interrupts::enable();

    while clock::ticks() < target_ticks {
        unsafe {
            asm!("hlt", options(nomem, nostack));
        }
    }

    if scheduler::wait_for(first_task) != Ok(0) {
        fail(b"waiting for runtime kernel task failed");
    }

    if !scheduler::is_terminated(first_task) || TASK_LIFECYCLE_PROGRESS.load(Ordering::Acquire) < 2
    {
        fail(b"runtime kernel task did not make progress");
    }

    let second_task = match scheduler::spawn(task_lifecycle_test, 1) {
        Ok(task_id) => task_id,
        Err(_) => fail(b"terminated kernel task slot could not be reused"),
    };
    if second_task.slot() != first_task.slot()
        || second_task.generation() <= first_task.generation()
    {
        fail(b"kernel task slot reuse did not advance its generation");
    }

    if scheduler::is_terminated(first_task) {
        fail(b"stale kernel task ID still matched a reused task slot");
    }
    if scheduler::wait_for(second_task) != Ok(0) {
        fail(b"waiting for reused kernel task failed");
    }
    if !scheduler::is_terminated(second_task) || TASK_LIFECYCLE_PROGRESS.load(Ordering::Acquire) < 4
    {
        fail(b"runtime kernel task wait/exit self-test failed");
    }

    let (active_tasks, terminated_tasks, task_capacity) = scheduler::task_counts();
    if active_tasks != 4 || terminated_tasks != 1 || task_capacity != scheduler::MAX_TASKS {
        fail(b"kernel task accounting self-test failed");
    }

    interrupts::disable();
    if clock::uses_invariant_tsc() {
        let ticks_before = clock::ticks();
        let start_nanos = clock::now_nanos();
        let mut end_nanos = start_nanos;
        for _ in 0..10_000 {
            end_nanos = clock::now_nanos();
            if end_nanos > start_nanos {
                break;
            }
        }
        let elapsed_nanos = end_nanos.saturating_sub(start_nanos);
        if elapsed_nanos == 0 || elapsed_nanos >= 10_000_000 || clock::ticks() != ticks_before {
            fail(b"invariant TSC did not advance monotonically within one scheduler tick");
        }
        serial_write(b"High-resolution clocksource: sub-tick monotonicity verified\r\n");
        serial_write(b"SHINU_CLOCKSOURCE_SUBTICK_READY\r\n");
    } else {
        serial_write(b"High-resolution clocksource unavailable; tick fallback active\r\n");
        serial_write(b"SHINU_CLOCKSOURCE_SUBTICK_FALLBACK\r\n");
    }
    if !scheduler::self_test_passed() {
        fail(b"round-robin scheduling or kernel thread sleep/wakeup self-test failed");
    }
    serial_write(b"Preemptive round-robin scheduling: verified\r\n");
    serial_write(b"Kernel thread sleep/wakeup: verified\r\n");
    serial_write(b"Runtime kernel task create/exit/reuse: verified\r\n");
    serial_write(b"Kernel task wait/join: verified\r\n");
    serial_write(b"FPU/SSE XMM context switching: verified\r\n");
    serial_write(b"Monotonic clock API: verified\r\n");
    serial_write(b"SHINU_SCHEDULER_FPU_READY\r\n");
    serial_write(b"SHINU_SCHEDULER_WAIT_READY\r\n");
    serial_write(b"SHINU_SCHEDULER_TASK_LIFECYCLE_READY\r\n");
    serial_write(b"SHINU_SCHEDULER_SLEEP_READY\r\n");
    serial_write(b"SHINU_SCHEDULER_READY\r\n");

    let user_task = match scheduler::spawn_user(user::program()) {
        Ok(task_id) => task_id,
        Err(_) => fail(b"could not create the isolated ring-3 test process"),
    };
    interrupts::enable();
    let user_exit_code = scheduler::wait_for(user_task);
    if user_exit_code.is_err() {
        fail(b"waiting for the ring-3 test process failed");
    }
    if user_exit_code != Ok(0) {
        fail(b"ring-3 process did not exit successfully through the syscall ABI");
    }
    if syscall::user_write_calls() != 1 || syscall::user_write_bytes() == 0 {
        fail(b"ring-3 write syscall did not validate and print the user buffer");
    }
    serial_write(b"Ring-3 execution and int 0x80 write/exit syscalls: verified\r\n");
    serial_write(b"Kernel-owned ring-3 test task is excluded from process syscalls: verified\r\n");
    serial_write(b"SHINU_USERMODE_PROCESS_API_ISOLATION_READY\r\n");
    serial_write(b"SHINU_USERMODE_BAD_ADDRESS_REJECTED\r\n");
    serial_write(b"SHINU_USERMODE_WRITE_OK\r\n");
    serial_write(b"SHINU_USERMODE_READY\r\n");

    let fault_task = match scheduler::spawn_user(user::fault_program()) {
        Ok(task_id) => task_id,
        Err(_) => fail(b"could not create the ring-3 exception-isolation process"),
    };
    let fault_exit_code = scheduler::wait_for(fault_task);
    if fault_exit_code.is_err() {
        fail(b"waiting for the ring-3 fault-isolation process failed");
    }
    if fault_exit_code != Ok(-7) {
        fail(b"user-mode exception was not isolated to its own process");
    }
    serial_write(b"Ring-3 invalid-opcode exception terminated only its process: verified\r\n");
    serial_write(b"SHINU_USERMODE_FAULT_ISOLATED\r\n");

    let nx_task = match scheduler::spawn_user(user::nx_fault_program()) {
        Ok(task_id) => task_id,
        Err(_) => fail(b"could not create the user-mode NX self-test process"),
    };
    let nx_exit_code = scheduler::wait_for(nx_task);
    if nx_exit_code.is_err() {
        fail(b"waiting for the user-mode NX self-test process failed");
    }
    if nx_exit_code != Ok(-15) {
        fail(b"user stack was executable or its NX protection could not be verified");
    }
    serial_write(b"User stack writes succeeded and instruction fetch was blocked: verified\r\n");
    serial_write(b"SHINU_USERMODE_NX_ENFORCED\r\n");
    interrupts::disable();

    let observed_ticks = clock::ticks();
    if observed_ticks < target_ticks {
        fail(b"hardware timer interrupt self-test failed");
    }

    let uptime_millis = clock::uptime_millis();
    if observed_ticks < target_ticks || uptime_millis < 50 {
        fail(b"monotonic kernel clock self-test failed");
    }

    serial_write(b"Timer IRQ ticks observed: ");
    serial_write_u64(observed_ticks);
    serial_write(b"\r\nKernel clock uptime: ");
    serial_write_u64(uptime_millis);
    serial_write(b" ms\r\nSHINU_CLOCK_READY\r\n");
    serial_write(b"SHINU_IRQ_READY\r\n");

    serial_write(b"SHINU_KERNEL_READY\r\n");
    let current_root = paging::current_root_physical().unwrap_or(0);
    let kernel_root = scheduler::kernel_root_physical().unwrap_or(0);
    serial_write(b"SHINU_KERNEL_ROOT=0x");
    serial_write_hex(kernel_root);
    serial_write(b"\r\nSHINU_CURRENT_ROOT=0x");
    serial_write_hex(current_root);
    let exception_address = interrupts::shinu_exception_dispatch as *const () as usize as u64;
    let exception_mapping = paging::inspect_current_mapping(exception_address);
    serial_write(b"\r\nSHINU_EXCEPTION_PML4E=0x");
    serial_write_hex(exception_mapping[0]);
    serial_write(b"\r\nSHINU_EXCEPTION_PTE=0x");
    serial_write_hex(exception_mapping[3]);
    let kernel_mapping = paging::inspect_kernel_mapping_from_root(kernel_root, exception_address);
    serial_write(b"\r\nSHINU_KERNEL_EXCEPTION_PTE=0x");
    serial_write_hex(kernel_mapping[3]);
    serial_write(b"\r\n");

    if keyboard_ready {
        shell::run(
            block_test_requested(),
            vfs_test_requested(),
            provisioning_test_requested(),
        );
    }

    serial_write(b"Interactive shell unavailable because keyboard input was not initialized.\r\n");
    halt()
}

#[alloc_error_handler]
fn allocation_error(layout: Layout) -> ! {
    serial_write(b"\r\nKERNEL HEAP ALLOCATION FAILED: ");
    serial_write_u64(layout.size() as u64);
    serial_write(b" bytes, alignment ");
    serial_write_u64(layout.align() as u64);
    serial_write(b"\r\n");
    halt()
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    serial_write(b"\r\nSHINU KERNEL PANIC\r\n");
    if let Some(location) = info.location() {
        serial_write(b"  at ");
        serial_write(location.file().as_bytes());
        serial_write(b":");
        serial_write_u64(location.line() as u64);
        serial_write(b"\r\n");
    }
    halt()
}
