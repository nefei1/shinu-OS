use core::{
    arch::{asm, global_asm},
    mem::size_of,
    ptr,
};

use crate::{fpu::FxState, halt, serial_write, serial_write_hex, serial_write_u64};

/// Marks execution inside a hardware IRQ or CPU exception dispatcher.
pub(crate) struct InterruptContextGuard {
    cpu: Option<&'static crate::smp::CpuLocal>,
}

impl InterruptContextGuard {
    pub(crate) fn new() -> Self {
        let cpu = crate::smp::current_cpu();
        if let Some(local) = cpu {
            local.interrupt_enter();
        }
        Self { cpu }
    }
}

impl Drop for InterruptContextGuard {
    fn drop(&mut self) {
        if let Some(local) = self.cpu {
            local.interrupt_exit();
            crate::smp::power_safe_point();
        }
    }
}

/// Returns true while a hardware IRQ or CPU exception is being dispatched.
pub(crate) fn in_interrupt_context() -> bool {
    crate::smp::current_cpu().is_some_and(|cpu| cpu.in_interrupt_context())
}

/// Returns the current CPU's private FXSAVE image for the Rust dispatcher.
pub fn irq_fx_scratch_ptr() -> *const FxState {
    crate::smp::irq_fx_scratch_ptr()
}

global_asm!(
    r#"
.section .text

// Keep GS anchored to the kernel CpuLocal record before touching per-CPU
// interrupt state. CS-based SWAPGS is the fast path; this paranoid check
// repairs a stale user GS base if a context transition left it active.
.macro shinu_write_text label
    leaq \label(%rip), %rsi
    movw $0x3f8, %dx
.Lshinu_text_write\@:
    lodsb
    testb %al, %al
    jz .Lshinu_text_done\@
    outb %al, %dx
    jmp .Lshinu_text_write\@
.Lshinu_text_done\@:
.endm

.macro shinu_write_hex64 reg
    movq \reg, %rax
    movl $16, %ecx
.Lshinu_hex_loop\@:
    rolq $4, %rax
    movb %al, %bl
    andb $0x0f, %bl
    cmpb $10, %bl
    jb .Lshinu_hex_digit\@
    addb $55, %bl
    jmp .Lshinu_hex_emit\@
.Lshinu_hex_digit\@:
    addb $48, %bl
.Lshinu_hex_emit\@:
    movw $0x3f8, %dx
    movb %bl, %al
    outb %al, %dx
    loop .Lshinu_hex_loop\@
.endm

.macro shinu_ensure_kernel_gs
    movl $0xC0000101, %ecx
    rdmsr
    movl %eax, %r8d
    movl %edx, %r9d
    shlq $32, %r9
    orq %r9, %r8
    movq %r8, %rbp
    xorq %r15, %r15
    testq %r8, %r8
    jz .Lshinu_try_kernel_gs\@
    movabsq $0xffff800000000000, %r10
    cmpq %r10, %r8
    jb .Lshinu_try_kernel_gs\@
    movq %gs:0, %rax
    movq %rax, %r15
    cmpq %r8, %rax
    je .Lshinu_kernel_gs_done\@

    // Recover the observed four-byte GS skew without trusting self_pointer:
    // validate the candidate against this CPU's APIC ID and logical index,
    // then repair the anchor word before installing the corrected base.
    movq %r8, %r10
    andq $63, %r10
    cmpq $4, %r10
    jne .Lshinu_scan_cpu_local_start\@
    movq %r8, %r10
    subq $4, %r10
    movl 8(%r10), %eax
    cmpl $16, %eax
    jae .Lshinu_scan_cpu_local_start\@
    // CPUID clobbers EDX, so keep the candidate APIC ID in a
    // preserved register across the instruction.
    movl 16(%r10), %r14d
    movl $1, %eax
    cpuid
    shrl $24, %ebx
    cmpl %ebx, %r14d
    jne .Lshinu_scan_cpu_local_start\@
    movq %r10, (%r10)
    movq %r10, %r8
    jmp .Lshinu_install_recovered_gs\@

.Lshinu_scan_cpu_local_start\@:
    // Other stale anchors may point before or after CpuLocal. Probe a bounded
    // window in both directions, accepting only a self-identifying record.
    movq %r8, %r10
    andq $-64, %r10
    movq %r10, %r12
    movq (%r10), %rax
    movq %rax, %r14
    movl $16, %ecx
.Lshinu_scan_cpu_local\@:
    movq (%r10), %rax
    cmpq %r10, %rax
    je .Lshinu_cpu_local_found_back\@
    movq (%r12), %rax
    cmpq %r12, %rax
    je .Lshinu_cpu_local_found_forward\@
    subq $64, %r10
    addq $64, %r12
    loop .Lshinu_scan_cpu_local\@
    jmp .Lshinu_try_rust_gs\@

.Lshinu_cpu_local_found_back\@:
    movq %r10, %r8
    jmp .Lshinu_install_recovered_gs\@
.Lshinu_cpu_local_found_forward\@:
    movq %r12, %r8

.Lshinu_install_recovered_gs\@:
    movl $0xC0000101, %ecx
    movq %r8, %rax
    movq %r8, %rdx
    shrq $32, %rdx
    wrmsr
    movq %gs:0, %rax
    movq %rax, %r15
    cmpq %r8, %rax
    je .Lshinu_kernel_gs_done\@

.Lshinu_try_rust_gs\@:
    // The assembly probes cover known layout skews. If they cannot identify
    // this CPU, use the bounded Rust lookup over CpuLocal records keyed by
    // CPUID APIC ID; it does not dereference the damaged GS anchor.
    movq %rsp, %rbx
    andq $-16, %rsp
    call shinu_recover_kernel_gs
    movq %rbx, %rsp
    movq %rax, %r14
    testq %rax, %rax
    jz .Lshinu_try_kernel_gs\@
    movabsq $0xffff800000000000, %r10
    cmpq %r10, %rax
    jb .Lshinu_try_kernel_gs\@
    movq %rax, %r8
    movq %gs:0, %rax
    movq %rax, %r15
    cmpq %r8, %rax
    je .Lshinu_kernel_gs_done\@

.Lshinu_try_kernel_gs\@:
    movl $0xC0000102, %ecx
    rdmsr
    movl %eax, %r8d
    movl %edx, %r9d
    shlq $32, %r9
    orq %r9, %r8
    movq %r8, %r13
    testq %r8, %r8
    jz .Lshinu_kernel_gs_fatal\@
    movabsq $0xffff800000000000, %r10
    cmpq %r10, %r8
    jb .Lshinu_kernel_gs_fatal\@
    swapgs
    movq %gs:0, %rax
    movq %rax, %r15
    cmpq %r8, %rax
    jne .Lshinu_kernel_gs_fatal\@

    shinu_write_text .Lshinu_gs_recovered_msg\@
    jmp .Lshinu_kernel_gs_done\@
.Lshinu_gs_recovered_msg\@:
    .asciz "SHINU_IRQ_GS_RECOVERED\r\n"

.Lshinu_kernel_gs_fatal\@:
    shinu_write_text .Lshinu_gs_fatal_msg\@
    shinu_write_hex64 %rbp
    shinu_write_text .Lshinu_gs_recovery_msg\@
    shinu_write_hex64 %r14
    shinu_write_text .Lshinu_gs_kgs_msg\@
    shinu_write_hex64 %r13
    shinu_write_text .Lshinu_gs_self_msg\@
    shinu_write_hex64 %r15
    shinu_write_text .Lshinu_gs_newline\@
    cli
.Lshinu_gs_fatal_loop\@:
    hlt
    jmp .Lshinu_gs_fatal_loop\@
.Lshinu_gs_fatal_msg\@:
    .asciz "SHINU_IRQ_GS_FATAL GS="
.Lshinu_gs_recovery_msg\@:
    .asciz " RECOVERY="
.Lshinu_gs_kgs_msg\@:
    .asciz " KGS="
.Lshinu_gs_self_msg\@:
    .asciz " SELF="
.Lshinu_gs_newline\@:
    .asciz "\r\n"

.Lshinu_kernel_gs_done\@:
    movq %gs:0, %rax
.endm
.global shinu_isr_0
.type shinu_isr_0, @function
shinu_isr_0:
    pushq $0
    pushq $0
    jmp shinu_exception_common

.global shinu_isr_1
.type shinu_isr_1, @function
shinu_isr_1:
    pushq $0
    pushq $1
    jmp shinu_exception_common

.global shinu_isr_2
.type shinu_isr_2, @function
shinu_isr_2:
    pushq $0
    pushq $2
    jmp shinu_exception_common

.global shinu_isr_3
.type shinu_isr_3, @function
shinu_isr_3:
    pushq $0
    pushq $3
    jmp shinu_exception_common

.global shinu_isr_4
.type shinu_isr_4, @function
shinu_isr_4:
    pushq $0
    pushq $4
    jmp shinu_exception_common

.global shinu_isr_5
.type shinu_isr_5, @function
shinu_isr_5:
    pushq $0
    pushq $5
    jmp shinu_exception_common

.global shinu_isr_6
.type shinu_isr_6, @function
shinu_isr_6:
    pushq $0
    pushq $6
    jmp shinu_exception_common

.global shinu_isr_7
.type shinu_isr_7, @function
shinu_isr_7:
    pushq $0
    pushq $7
    jmp shinu_exception_common

.global shinu_isr_9
.type shinu_isr_9, @function
shinu_isr_9:
    pushq $0
    pushq $9
    jmp shinu_exception_common

.global shinu_isr_15
.type shinu_isr_15, @function
shinu_isr_15:
    pushq $0
    pushq $15
    jmp shinu_exception_common

.global shinu_isr_16
.type shinu_isr_16, @function
shinu_isr_16:
    pushq $0
    pushq $16
    jmp shinu_exception_common

.global shinu_isr_18
.type shinu_isr_18, @function
shinu_isr_18:
    pushq $0
    pushq $18
    jmp shinu_exception_common

.global shinu_isr_19
.type shinu_isr_19, @function
shinu_isr_19:
    pushq $0
    pushq $19
    jmp shinu_exception_common

.global shinu_isr_20
.type shinu_isr_20, @function
shinu_isr_20:
    pushq $0
    pushq $20
    jmp shinu_exception_common

.global shinu_isr_22
.type shinu_isr_22, @function
shinu_isr_22:
    pushq $0
    pushq $22
    jmp shinu_exception_common

.global shinu_isr_23
.type shinu_isr_23, @function
shinu_isr_23:
    pushq $0
    pushq $23
    jmp shinu_exception_common

.global shinu_isr_24
.type shinu_isr_24, @function
shinu_isr_24:
    pushq $0
    pushq $24
    jmp shinu_exception_common

.global shinu_isr_25
.type shinu_isr_25, @function
shinu_isr_25:
    pushq $0
    pushq $25
    jmp shinu_exception_common

.global shinu_isr_26
.type shinu_isr_26, @function
shinu_isr_26:
    pushq $0
    pushq $26
    jmp shinu_exception_common

.global shinu_isr_27
.type shinu_isr_27, @function
shinu_isr_27:
    pushq $0
    pushq $27
    jmp shinu_exception_common

.global shinu_isr_28
.type shinu_isr_28, @function
shinu_isr_28:
    pushq $0
    pushq $28
    jmp shinu_exception_common

.global shinu_isr_31
.type shinu_isr_31, @function
shinu_isr_31:
    pushq $0
    pushq $31
    jmp shinu_exception_common

.global shinu_isr_8
.type shinu_isr_8, @function
shinu_isr_8:
    pushq $8
    jmp shinu_exception_common

.global shinu_isr_10
.type shinu_isr_10, @function
shinu_isr_10:
    pushq $10
    jmp shinu_exception_common

.global shinu_isr_11
.type shinu_isr_11, @function
shinu_isr_11:
    pushq $11
    jmp shinu_exception_common

.global shinu_isr_12
.type shinu_isr_12, @function
shinu_isr_12:
    pushq $12
    jmp shinu_exception_common

.global shinu_isr_13
.type shinu_isr_13, @function
shinu_isr_13:
    pushq $13
    jmp shinu_exception_common

.global shinu_isr_14
.type shinu_isr_14, @function
shinu_isr_14:
    # Raw UART breadcrumb before Rust exception dispatch. This distinguishes
    # a failure to enter the IDT stub from a recursive fault in its handler.
    movb $0x46, %al
    movw $0x3F8, %dx
    outb %al, %dx
    pushq $14
    jmp shinu_exception_common

.global shinu_isr_17
.type shinu_isr_17, @function
shinu_isr_17:
    pushq $17
    jmp shinu_exception_common

.global shinu_isr_21
.type shinu_isr_21, @function
shinu_isr_21:
    pushq $21
    jmp shinu_exception_common

.global shinu_isr_29
.type shinu_isr_29, @function
shinu_isr_29:
    pushq $29
    jmp shinu_exception_common

.global shinu_isr_30
.type shinu_isr_30, @function
shinu_isr_30:
    pushq $30
    jmp shinu_exception_common

.global shinu_exception_common
.type shinu_exception_common, @function
shinu_exception_common:
    cli
    cld
    // A user-to-kernel entry must establish kernel GS before any CPU-local access.
    testb $3, 24(%rsp)
    jz 1f
    swapgs
1:

    pushq %rax
    pushq %rbx
    pushq %rcx
    pushq %rdx
    pushq %rsi
    pushq %rdi
    pushq %rbp
    pushq %r8
    pushq %r9
    pushq %r10
    pushq %r11
    pushq %r12
    pushq %r13
    pushq %r14
    pushq %r15

    movq %rsp, %rdi
    andq $-16, %rsp
    call shinu_exception_dispatch
    ud2
    .global shinu_irq_0
.type shinu_irq_0, @function
shinu_irq_0:
    pushq $0
    pushq $32
    jmp shinu_irq_common

.global shinu_irq_1
.type shinu_irq_1, @function
shinu_irq_1:
    pushq $0
    pushq $33
    jmp shinu_irq_common

.global shinu_irq_2
.type shinu_irq_2, @function
shinu_irq_2:
    pushq $0
    pushq $34
    jmp shinu_irq_common

.global shinu_irq_3
.type shinu_irq_3, @function
shinu_irq_3:
    pushq $0
    pushq $35
    jmp shinu_irq_common

.global shinu_irq_4
.type shinu_irq_4, @function
shinu_irq_4:
    pushq $0
    pushq $36
    jmp shinu_irq_common

.global shinu_irq_5
.type shinu_irq_5, @function
shinu_irq_5:
    pushq $0
    pushq $37
    jmp shinu_irq_common

.global shinu_irq_6
.type shinu_irq_6, @function
shinu_irq_6:
    pushq $0
    pushq $38
    jmp shinu_irq_common

.global shinu_irq_7
.type shinu_irq_7, @function
shinu_irq_7:
    pushq $0
    pushq $39
    jmp shinu_irq_common

.global shinu_irq_8
.type shinu_irq_8, @function
shinu_irq_8:
    pushq $0
    pushq $40
    jmp shinu_irq_common

.global shinu_irq_9
.type shinu_irq_9, @function
shinu_irq_9:
    pushq $0
    pushq $41
    jmp shinu_irq_common

.global shinu_irq_10
.type shinu_irq_10, @function
shinu_irq_10:
    pushq $0
    pushq $42
    jmp shinu_irq_common

.global shinu_irq_11
.type shinu_irq_11, @function
shinu_irq_11:
    pushq $0
    pushq $43
    jmp shinu_irq_common

.global shinu_irq_12
.type shinu_irq_12, @function
shinu_irq_12:
    pushq $0
    pushq $44
    jmp shinu_irq_common

.global shinu_irq_13
.type shinu_irq_13, @function
shinu_irq_13:
    pushq $0
    pushq $45
    jmp shinu_irq_common

.global shinu_irq_14
.type shinu_irq_14, @function
shinu_irq_14:
    pushq $0
    pushq $46
    jmp shinu_irq_common

.global shinu_irq_15
.type shinu_irq_15, @function
shinu_irq_15:
    pushq $0
    pushq $47
    jmp shinu_irq_common

.global shinu_irq_virtio
.type shinu_irq_virtio, @function
shinu_irq_virtio:
    pushq $0
    pushq $48
    jmp shinu_irq_common

.global shinu_irq_mouse
.type shinu_irq_mouse, @function
shinu_irq_mouse:
    pushq $0
    pushq $49
    jmp shinu_irq_common

.global shinu_irq_ipi
.type shinu_irq_ipi, @function
shinu_irq_ipi:
    pushq $0
    pushq $50
    jmp shinu_irq_common


.global shinu_irq_spurious
.type shinu_irq_spurious, @function
shinu_irq_spurious:
    pushq $0
    pushq $255
    jmp shinu_irq_common

.global shinu_irq_syscall
.type shinu_irq_syscall, @function
shinu_irq_syscall:
    pushq $0
    pushq $128
    jmp shinu_irq_common

.global shinu_irq_common
.type shinu_irq_common, @function
shinu_irq_common:
    cli
    cld
    // Fast path for ordinary user-to-kernel entries. The anchor check below
    // also covers stale GS state after a context transition.
    testb $3, 24(%rsp)
    jz 2f
    swapgs
2:

    pushq %rax
    pushq %rbx
    pushq %rcx
    pushq %rdx
    pushq %rsi
    pushq %rdi
    pushq %rbp
    pushq %r8
    pushq %r9
    pushq %r10
    pushq %r11
    pushq %r12
    pushq %r13
    pushq %r14
    pushq %r15

    // The scratch image belongs to this CPU. Maskable IRQs are disabled
    // here; the terminal NMI path never touches or overwrites this slot.
    shinu_ensure_kernel_gs
    fxsave64 {irq_fx_offset}(%rax)
    movq %rsp, %rdi
    andq $-16, %rsp
    call shinu_irq_dispatch
    movq %rax, %rsp
    fxrstor64 (%rdx)

    popq %r15
    popq %r14
    popq %r13
    popq %r12
    popq %r11
    popq %r10
    popq %r9
    popq %r8
    popq %rbp
    popq %rdi
    popq %rsi
    popq %rdx
    popq %rcx
    popq %rbx
    popq %rax

    testb $3, 24(%rsp)
    jz 3f
    swapgs
3:
    addq $16, %rsp
    iretq

    "#,
    irq_fx_offset = const crate::smp::IRQ_FX_SCRATCH_OFFSET,
    options(att_syntax)
);

/// Dedicated APIC vector used by the VirtIO block queue MSI-X entry.
pub const VIRTIO_BLOCK_VECTOR: u8 = 48;
pub const MOUSE_VECTOR: u8 = 49;
pub const IPI_VECTOR: u8 = 50;
pub const SYSCALL_VECTOR: u8 = 0x80;

type Handler = unsafe extern "C" fn();

unsafe extern "C" {
    fn shinu_isr_0();
    fn shinu_isr_1();
    fn shinu_isr_2();
    fn shinu_isr_3();
    fn shinu_isr_4();
    fn shinu_isr_5();
    fn shinu_isr_6();
    fn shinu_isr_7();
    fn shinu_isr_8();
    fn shinu_isr_9();
    fn shinu_isr_10();
    fn shinu_isr_11();
    fn shinu_isr_12();
    fn shinu_isr_13();
    fn shinu_isr_14();
    fn shinu_isr_15();
    fn shinu_isr_16();
    fn shinu_isr_17();
    fn shinu_isr_18();
    fn shinu_isr_19();
    fn shinu_isr_20();
    fn shinu_isr_21();
    fn shinu_isr_22();
    fn shinu_isr_23();
    fn shinu_isr_24();
    fn shinu_isr_25();
    fn shinu_isr_26();
    fn shinu_isr_27();
    fn shinu_isr_28();
    fn shinu_isr_29();
    fn shinu_isr_30();
    fn shinu_isr_31();
    fn shinu_irq_0();
    fn shinu_irq_1();
    fn shinu_irq_2();
    fn shinu_irq_3();
    fn shinu_irq_4();
    fn shinu_irq_5();
    fn shinu_irq_6();
    fn shinu_irq_7();
    fn shinu_irq_8();
    fn shinu_irq_9();
    fn shinu_irq_10();
    fn shinu_irq_11();
    fn shinu_irq_12();
    fn shinu_irq_13();
    fn shinu_irq_14();
    fn shinu_irq_15();
    fn shinu_irq_virtio();
    fn shinu_irq_mouse();
    fn shinu_irq_ipi();
    fn shinu_irq_spurious();
    fn shinu_irq_syscall();
}

const HANDLERS: [Handler; 51] = [
    shinu_isr_0,
    shinu_isr_1,
    shinu_isr_2,
    shinu_isr_3,
    shinu_isr_4,
    shinu_isr_5,
    shinu_isr_6,
    shinu_isr_7,
    shinu_isr_8,
    shinu_isr_9,
    shinu_isr_10,
    shinu_isr_11,
    shinu_isr_12,
    shinu_isr_13,
    shinu_isr_14,
    shinu_isr_15,
    shinu_isr_16,
    shinu_isr_17,
    shinu_isr_18,
    shinu_isr_19,
    shinu_isr_20,
    shinu_isr_21,
    shinu_isr_22,
    shinu_isr_23,
    shinu_isr_24,
    shinu_isr_25,
    shinu_isr_26,
    shinu_isr_27,
    shinu_isr_28,
    shinu_isr_29,
    shinu_isr_30,
    shinu_isr_31,
    shinu_irq_0,
    shinu_irq_1,
    shinu_irq_2,
    shinu_irq_3,
    shinu_irq_4,
    shinu_irq_5,
    shinu_irq_6,
    shinu_irq_7,
    shinu_irq_8,
    shinu_irq_9,
    shinu_irq_10,
    shinu_irq_11,
    shinu_irq_12,
    shinu_irq_13,
    shinu_irq_14,
    shinu_irq_15,
    shinu_irq_virtio,
    shinu_irq_mouse,
    shinu_irq_ipi,
];

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IdtEntry {
    offset_low: u16,
    selector: u16,
    ist: u8,
    attributes: u8,
    offset_middle: u16,
    offset_high: u32,
    reserved: u32,
}

impl IdtEntry {
    const MISSING: Self = Self {
        offset_low: 0,
        selector: 0,
        ist: 0,
        attributes: 0,
        offset_middle: 0,
        offset_high: 0,
        reserved: 0,
    };

    const fn interrupt_gate(handler: u64, selector: u16, ist: u8) -> Self {
        Self {
            offset_low: handler as u16,
            selector,
            ist: ist & 0x7,
            attributes: 0x8E,
            offset_middle: (handler >> 16) as u16,
            offset_high: (handler >> 32) as u32,
            reserved: 0,
        }
    }

    const fn user_interrupt_gate(handler: u64, selector: u16) -> Self {
        Self {
            offset_low: handler as u16,
            selector,
            ist: 0,
            attributes: 0xEE,
            offset_middle: (handler >> 16) as u16,
            offset_high: (handler >> 32) as u32,
            reserved: 0,
        }
    }
}

#[repr(C, align(16))]
struct Idt([IdtEntry; 256]);

#[repr(C, packed)]
struct Idtr {
    limit: u16,
    base: u64,
}

static mut IDT: Idt = Idt([IdtEntry::MISSING; 256]);

pub fn initialize() -> bool {
    let code_segment: u16;

    unsafe {
        asm!(
            "mov {0:x}, cs",
            out(reg) code_segment,
            options(nomem, nostack, preserves_flags),
        );
    }

    let gates = unsafe { ptr::addr_of_mut!(IDT.0).cast::<IdtEntry>() };

    for (vector, handler) in HANDLERS.iter().enumerate() {
        let address = *handler as usize as u64;
        let ist = match vector {
            8 => 1,  // Double fault: dedicated IST1 stack.
            2 => 2,  // NMI: dedicated IST2 stack.
            18 => 3, // Machine check: dedicated IST3 stack.
            // Use the interrupted kernel stack for page faults until IST4
            // mapping is validated across every CR3 used by the scheduler.
            14 => 0,
            _ => 0,
        };
        let gate = IdtEntry::interrupt_gate(address, code_segment, ist);

        unsafe {
            gates.add(vector).write_volatile(gate);
        }
    }

    let spurious_gate = IdtEntry::interrupt_gate(
        shinu_irq_spurious as *const () as usize as u64,
        code_segment,
        0,
    );
    unsafe {
        gates.add(255).write_volatile(spurious_gate);
    }

    let syscall_gate =
        IdtEntry::user_interrupt_gate(shinu_irq_syscall as *const () as usize as u64, code_segment);
    unsafe {
        gates
            .add(SYSCALL_VECTOR as usize)
            .write_volatile(syscall_gate);
    }

    let expected_base = ptr::addr_of!(IDT) as u64;
    let expected_limit = (size_of::<Idt>() - 1) as u16;
    let descriptor = Idtr {
        limit: expected_limit,
        base: expected_base,
    };

    let mut observed = Idtr { limit: 0, base: 0 };

    unsafe {
        // Keep external interrupts disabled until the interrupt controllers are initialized.
        asm!("cli", options(nomem, nostack));
        asm!(
            "lidt [{}]",
            in(reg) ptr::addr_of!(descriptor),
            options(readonly, nostack, preserves_flags),
        );
        asm!(
            "sidt [{}]",
            in(reg) ptr::addr_of_mut!(observed),
            options(nostack, preserves_flags),
        );
    }

    let observed_limit = unsafe { ptr::addr_of!(observed.limit).read_unaligned() };
    let observed_base = unsafe { ptr::addr_of!(observed.base).read_unaligned() };

    observed_base == expected_base && observed_limit == expected_limit
}

pub fn enable() {
    unsafe {
        asm!("sti", options(nomem, nostack));
    }
}

pub fn disable() {
    unsafe {
        asm!("cli", options(nomem, nostack));
    }
}

// Minimal exception-path UART output. This path deliberately avoids string
// literals and normal formatting helpers because a page fault can be caused by
// an unmapped .rodata page, making those helpers fault recursively.
fn exception_raw_write(message: &[u8]) {
    for &byte in message {
        exception_raw_byte(byte);
    }
}

fn exception_raw_byte(byte: u8) {
    let mut remaining = 100_000u32;
    while remaining != 0 {
        let status: u8;
        unsafe {
            asm!(
                "in al, dx",
                in("dx") 0x3FDu16,
                out("al") status,
                options(nomem, nostack, preserves_flags),
            );
        }
        if status & 0x20 != 0 {
            break;
        }
        remaining -= 1;
        core::hint::spin_loop();
    }
    unsafe {
        asm!(
            "out dx, al",
            in("dx") 0x3F8u16,
            in("al") byte,
            options(nomem, nostack, preserves_flags),
        );
    }
}

fn exception_raw_hex(value: u64) {
    for shift in (0..16).rev() {
        let digit = ((value >> (shift * 4)) & 0x0F) as u8;
        let ascii = if digit < 10 {
            b'0' + digit
        } else {
            b'a' + digit - 10
        };
        exception_raw_byte(ascii);
    }
}

fn exception_raw_label(a: u8, b: u8, c: u8, d: u8, value: u64) {
    exception_raw_byte(a);
    exception_raw_byte(b);
    exception_raw_byte(c);
    exception_raw_byte(d);
    exception_raw_hex(value);
    exception_raw_byte(b' ');
}

fn exception_raw_page_table_dump(frame: *const u64, fault_address: u64) {
    let root_physical: u64;
    unsafe {
        asm!(
            "mov {}, cr3",
            out(reg) root_physical,
            options(nomem, nostack, preserves_flags),
        );
    }

    exception_raw_byte(b'P');
    exception_raw_byte(b'F');
    exception_raw_byte(b' ');
    exception_raw_label(b'R', b'I', b'P', b'=', unsafe {
        frame.add(17).read_volatile()
    });
    exception_raw_label(b'C', b'R', b'2', b'=', fault_address);
    exception_raw_label(b'C', b'R', b'3', b'=', root_physical);

    let entries = crate::paging::inspect_current_mapping(fault_address);
    exception_raw_label(b'P', b'4', b'E', b'=', entries[0]);
    exception_raw_label(b'P', b'3', b'E', b'=', entries[1]);
    exception_raw_label(b'P', b'2', b'E', b'=', entries[2]);
    exception_raw_label(b'P', b'1', b'E', b'=', entries[3]);
    exception_raw_label(b'R', b'D', b'I', b'=', unsafe {
        frame.add(9).read_volatile()
    });
    exception_raw_label(b'R', b'S', b'I', b'=', unsafe {
        frame.add(10).read_volatile()
    });

    let base_pointer = unsafe { frame.add(8).read_volatile() };
    exception_raw_label(b'R', b'B', b'P', b'=', base_pointer);
    // serial_write keeps a conventional frame pointer. Capture its caller
    // without symbolization or any access to static strings.
    if (0xFFFF_8000_0000_0000..0xFFFF_9000_0000_0000).contains(&base_pointer)
        && base_pointer & 7 == 0
    {
        let previous = unsafe { (base_pointer as *const u64).read_volatile() };
        let return_address = unsafe { (base_pointer as *const u64).add(1).read_volatile() };
        exception_raw_label(b'P', b'R', b'E', b'V', previous);
        exception_raw_label(b'R', b'E', b'T', b'=', return_address);
    }

    exception_raw_byte(b'\r');
    exception_raw_byte(b'\n');
}

/// Common fatal exception path.
///
/// The assembly entry stubs push 15 general-purpose registers followed by the
/// vector number, error code, and interrupted RIP. CPU exceptions remain fatal;
/// this path does not attempt to recover or resume a faulting kernel thread.
#[unsafe(no_mangle)]
pub extern "C" fn shinu_exception_dispatch(frame: *const u64) -> ! {
    let vector = unsafe { frame.add(15).read_volatile() };
    // NMI can arrive in the small user/kernel SWAPGS transition window. Its
    // terminal path deliberately avoids GS-backed state and never reuses IRQ
    // FPU scratch, so it cannot corrupt an interrupted maskable-IPI save image.
    let interrupt_context = (vector != 2 && vector != 18).then(InterruptContextGuard::new);
    let error_code = unsafe { frame.add(16).read_volatile() };
    let instruction_pointer = unsafe { frame.add(17).read_volatile() };
    let code_segment = unsafe { frame.add(18).read_volatile() };

    if vector == 2 || vector == 18 {
        if let Some(apic_id) = crate::cpu::local_apic_id() {
            crate::smp::mark_cpu_failed_by_apic_id(apic_id);
        }
        if vector == 2 {
            exception_raw_write(b"NMI on CPU; stopping this processor.\r\n");
        } else {
            exception_raw_write(b"Machine check on CPU; stopping this processor.\r\n");
        }
        halt();
    }

    if code_segment & 0x3 == 0x3 {
        drop(interrupt_context);
        let _kernel_lock = match crate::kernel_lock::acquire() {
            Ok(guard) => guard,
            Err(_) => {
                exception_raw_write(b"Unable to acquire kernel lock during user exception.\r\n");
                halt();
            }
        };
        serial_write(b"SHINU_USER_EXCEPTION_VECTOR=");
        serial_write_u64(vector);
        if vector == 14 {
            let fault_address: u64;
            unsafe {
                asm!(
                    "mov {}, cr2",
                    out(reg) fault_address,
                    options(nomem, nostack, preserves_flags),
                );
            }
            serial_write(b"\r\nSHINU_USER_EXCEPTION_CR2=0x");
            serial_write_hex(fault_address);
            serial_write(b"\r\nSHINU_USER_EXCEPTION_ERROR=");
            serial_write_u64(error_code);
        }
        serial_write(b"\r\nSHINU_USER_EXCEPTION_RIP=0x");
        serial_write_hex(instruction_pointer);
        serial_write(b"\r\n");
        crate::scheduler::exit_current_with_code(-((vector + 1) as i64));
    }

    if crate::smp::current_cpu_index().is_some_and(|index| index != 0) {
        crate::smp::mark_current_cpu_failed();
        exception_raw_write(b"Fatal exception on AP; stopping processor. Vector=");
        exception_raw_hex(vector);
        exception_raw_write(b"\r\n");
        halt();
    }

    // A kernel page fault may be caused by an absent .rodata mapping. Emit
    // CR3/page-table diagnostics before any string formatting or other read
    // from static data, so the diagnostic path cannot recursively fault.
    if vector == 14 {
        let fault_address: u64;
        unsafe {
            asm!(
                "mov {}, cr2",
                out(reg) fault_address,
                options(nomem, nostack, preserves_flags),
            );
        }
        exception_raw_page_table_dump(frame, fault_address);
        halt();
    }

    serial_write(b"SHINU_EXCEPTION_VECTOR=");
    serial_write_u64(vector);
    serial_write(b"\r\nSHINU_EXCEPTION_ERROR=");
    serial_write_u64(error_code);
    serial_write(b"\r\nSHINU_EXCEPTION_RIP=0x");
    serial_write_hex(instruction_pointer);
    serial_write(b"\r\n");

    serial_write(b"FATAL CPU EXCEPTION\r\nVector: ");
    serial_write_u64(vector);
    serial_write(b"\r\nError code: ");
    serial_write_u64(error_code);
    serial_write(b"\r\nRIP: 0x");
    serial_write_hex(instruction_pointer);

    serial_write(b"\r\nSystem halted.\r\n");
    halt()
}

/// Loads the shared immutable IDT on the current CPU after its private TSS is ready.
pub fn load() -> bool {
    let expected_base = ptr::addr_of!(IDT) as u64;
    let expected_limit = (size_of::<Idt>() - 1) as u16;
    let descriptor = Idtr {
        limit: expected_limit,
        base: expected_base,
    };
    let mut observed = Idtr { limit: 0, base: 0 };

    unsafe {
        asm!("cli", options(nomem, nostack));
        asm!(
            "lidt [{}]",
            in(reg) ptr::addr_of!(descriptor),
            options(readonly, nostack, preserves_flags),
        );
        asm!(
            "sidt [{}]",
            in(reg) ptr::addr_of_mut!(observed),
            options(nostack, preserves_flags),
        );
    }

    let observed_limit = unsafe { ptr::addr_of!(observed.limit).read_unaligned() };
    let observed_base = unsafe { ptr::addr_of!(observed.base).read_unaligned() };
    observed_base == expected_base && observed_limit == expected_limit
}
