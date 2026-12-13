use core::{arch::global_asm, cell::UnsafeCell, mem::size_of, ptr};

use crate::smp::{self, MAX_CPUS};

const CODE_SELECTOR: u16 = 0x08;
const DATA_SELECTOR: u16 = 0x10;
const TSS_SELECTOR: u16 = 0x18;
pub const USER_DATA_SELECTOR: u64 = 0x2B;
pub const USER_CODE_SELECTOR: u64 = 0x33;
const STACK_SIZE: usize = 16 * 1024;

/// Long-mode TSS layout defined by the x86-64 architecture.
#[allow(dead_code)]
#[repr(C, packed)]
struct TaskStateSegment {
    reserved0: u32,
    rsp0: u64,
    rsp1: u64,
    rsp2: u64,
    reserved1: u64,
    ist1: u64,
    ist2: u64,
    ist3: u64,
    ist4: u64,
    ist5: u64,
    ist6: u64,
    ist7: u64,
    reserved2: u64,
    reserved3: u16,
    iomap_base: u16,
}

impl TaskStateSegment {
    const fn zeroed() -> Self {
        Self {
            reserved0: 0,
            rsp0: 0,
            rsp1: 0,
            rsp2: 0,
            reserved1: 0,
            ist1: 0,
            ist2: 0,
            ist3: 0,
            ist4: 0,
            ist5: 0,
            ist6: 0,
            ist7: 0,
            reserved2: 0,
            reserved3: 0,
            iomap_base: 0,
        }
    }
}

#[repr(C, align(16))]
struct TssStorage(TaskStateSegment);

#[repr(C, align(16))]
struct Stack([u8; STACK_SIZE]);

#[repr(C, align(16))]
struct Gdt([u64; 7]);

#[repr(C, packed)]
struct Gdtr {
    limit: u16,
    base: u64,
}

struct CpuGdt {
    gdt: Gdt,
    tss: TssStorage,
    ring0_stack: Stack,
    double_fault_stack: Stack,
    nmi_stack: Stack,
    machine_check_stack: Stack,
    page_fault_stack: Stack,
}

impl CpuGdt {
    const fn new() -> Self {
        Self {
            gdt: Gdt([
                0,
                0x00AF_9A00_0000_FFFF, // Ring-0, 64-bit code segment.
                0x00CF_9200_0000_FFFF, // Ring-0 data segment.
                0,
                0,
                0x00CF_F200_0000_FFFF, // Ring-3 writable data segment.
                0x00AF_FA00_0000_FFFF, // Ring-3, 64-bit code segment.
            ]),
            tss: TssStorage(TaskStateSegment::zeroed()),
            ring0_stack: Stack([0; STACK_SIZE]),
            double_fault_stack: Stack([0; STACK_SIZE]),
            nmi_stack: Stack([0; STACK_SIZE]),
            machine_check_stack: Stack([0; STACK_SIZE]),
            page_fault_stack: Stack([0; STACK_SIZE]),
        }
    }
}

struct CpuGdtStorage(UnsafeCell<[CpuGdt; MAX_CPUS]>);
unsafe impl Sync for CpuGdtStorage {}

static CPU_GDTS: CpuGdtStorage =
    CpuGdtStorage(UnsafeCell::new([const { CpuGdt::new() }; MAX_CPUS]));

global_asm!(
    r#"
.section .text
.global shinu_load_gdt
.type shinu_load_gdt, @function
shinu_load_gdt:
    cli
    lgdt [rdi]

    // Reload CS through a far return so it references the new GDT.
    push 0x08
    lea rax, [rip + 1f]
    push rax
    retfq

1:
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov ss, ax

    mov ax, 0x18
    ltr ax
    ret
"#
);

unsafe extern "C" {
    fn shinu_load_gdt(gdtr: *const Gdtr);
}

fn cpu_gdt_ptr(index: usize) -> Option<*mut CpuGdt> {
    if index >= MAX_CPUS {
        return None;
    }
    Some(unsafe { CPU_GDTS.0.get().cast::<CpuGdt>().add(index) })
}

fn stack_top(stack: *mut Stack) -> u64 {
    unsafe { stack.cast::<u8>().add(size_of::<Stack>()) as u64 }
}

fn write_tss_u64(base: *mut u8, offset: usize, value: u64) {
    unsafe {
        base.add(offset).cast::<u64>().write_unaligned(value);
    }
}

fn write_tss_u16(base: *mut u8, offset: usize, value: u16) {
    unsafe {
        base.add(offset).cast::<u16>().write_unaligned(value);
    }
}

fn make_tss_descriptor(base: u64, limit: u64) -> (u64, u64) {
    let low = (limit & 0xFFFF)
        | ((base & 0x00FF_FFFF) << 16)
        | (0x89u64 << 40) // Present, DPL 0, available 64-bit TSS.
        | (((limit >> 16) & 0x0F) << 48)
        | (((base >> 24) & 0xFF) << 56);

    let high = (base >> 32) & 0xFFFF_FFFF;
    (low, high)
}

/// Updates the privilege-transition stack in the current CPU's private TSS.
/// The stack must be a non-zero, 16-byte-aligned kernel address.
pub fn set_ring0_stack(stack_top: u64) -> bool {
    if stack_top == 0 || stack_top & 0xF != 0 {
        return false;
    }
    let Some(index) = smp::current_cpu_index() else {
        return false;
    };
    let Some(cpu) = cpu_gdt_ptr(index) else {
        return false;
    };

    let tss_base = unsafe { ptr::addr_of_mut!((*cpu).tss.0).cast::<u8>() };
    write_tss_u64(tss_base, 0x04, stack_top);
    true
}

/// Loads a private GDT/TSS pair for one logical CPU. Each CPU owns independent
/// RSP0 and IST stacks; only the immutable IDT is shared between processors.
pub fn initialize_cpu(index: usize) -> bool {
    let Some(cpu) = cpu_gdt_ptr(index) else {
        return false;
    };
    let tss_base = unsafe { ptr::addr_of_mut!((*cpu).tss.0).cast::<u8>() };

    // TSS offsets follow the 64-bit layout: RSP0 at 0x04, IST1 at 0x24,
    // IST2 at 0x2C, IST3 at 0x34, IST4 at 0x3C, and I/O-map base at 0x66.
    unsafe {
        write_tss_u64(
            tss_base,
            0x04,
            stack_top(ptr::addr_of_mut!((*cpu).ring0_stack)),
        );
        write_tss_u64(
            tss_base,
            0x24,
            stack_top(ptr::addr_of_mut!((*cpu).double_fault_stack)),
        );
        write_tss_u64(
            tss_base,
            0x2C,
            stack_top(ptr::addr_of_mut!((*cpu).nmi_stack)),
        );
        write_tss_u64(
            tss_base,
            0x34,
            stack_top(ptr::addr_of_mut!((*cpu).machine_check_stack)),
        );
        write_tss_u64(
            tss_base,
            0x3C,
            stack_top(ptr::addr_of_mut!((*cpu).page_fault_stack)),
        );
    }

    // No I/O permission bitmap is present; user-mode I/O is denied by default.
    write_tss_u16(tss_base, 0x66, size_of::<TaskStateSegment>() as u16);

    let tss_address = tss_base as u64;
    let tss_limit = (size_of::<TaskStateSegment>() - 1) as u64;
    let (tss_low, tss_high) = make_tss_descriptor(tss_address, tss_limit);

    unsafe {
        let entries = ptr::addr_of_mut!((*cpu).gdt.0).cast::<u64>();
        entries.add(3).write_volatile(tss_low);
        entries.add(4).write_volatile(tss_high);
    }

    let descriptor = Gdtr {
        limit: (size_of::<Gdt>() - 1) as u16,
        base: unsafe { ptr::addr_of!((*cpu).gdt) as u64 },
    };

    unsafe {
        shinu_load_gdt(ptr::addr_of!(descriptor));
    }

    let task_register: u16;
    unsafe {
        core::arch::asm!(
            "str {0:x}",
            out(reg) task_register,
            options(nomem, nostack, preserves_flags),
        );
    }

    let mut observed = Gdtr { limit: 0, base: 0 };
    unsafe {
        core::arch::asm!(
            "sgdt [{}]",
            in(reg) ptr::addr_of_mut!(observed),
            options(nostack, preserves_flags),
        );
    }

    let observed_limit = unsafe { ptr::addr_of!(observed.limit).read_unaligned() };
    let observed_base = unsafe { ptr::addr_of!(observed.base).read_unaligned() };

    task_register == TSS_SELECTOR
        && observed_limit == descriptor.limit
        && observed_base == descriptor.base
        && CODE_SELECTOR == 0x08
        && DATA_SELECTOR == 0x10
}

pub fn initialize() -> bool {
    initialize_cpu(0)
}
