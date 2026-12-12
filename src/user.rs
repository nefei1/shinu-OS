use core::{arch::global_asm, slice};

global_asm!(
    r#"
.section .text.shinu_user_program, "ax"
.balign 16
.global shinu_user_program_start
.global shinu_user_program_end
.type shinu_user_program_start, @function
shinu_user_program_start:
    // Prove the private ring-3 stack is user-writable before testing its NX bit.
    movabsq $0x1122334455667788, %rax
    pushq %rax
    popq %rbx
    cmpq %rax, %rbx
    jne shinu_user_program_write_failed

    // The syscall must reject an unmapped user pointer without dereferencing it.
    movq $1, %rax
    movq $0x1000, %rdi
    movq $1, %rsi
    int $0x80
    cmpq $-14, %rax
    jne shinu_user_program_write_failed

    movq $1, %rax
    leaq shinu_user_message(%rip), %rdi
    movq $(shinu_user_message_end - shinu_user_message), %rsi
    int $0x80
    cmpq $(shinu_user_message_end - shinu_user_message), %rax
    jne shinu_user_program_write_failed

    // Kernel-owned ring-3 self-tests must not acquire the user process API.
    movq $8, %rax
    int $0x80
    cmpq $-1, %rax
    jne shinu_user_program_write_failed

    // Kernel-owned ring-3 tasks cannot grow a user process heap.
    movq $29, %rax
    movq $1, %rdi
    int $0x80
    cmpq $-1, %rax
    jne shinu_user_program_write_failed

    // Kernel-owned ring-3 tasks cannot send or receive through user IPC.
    movq $19, %rax
    movq $1, %rdi
    leaq shinu_user_message(%rip), %rsi
    movq $1, %rdx
    int $0x80
    cmpq $-1, %rax
    jne shinu_user_program_write_failed

    movq $20, %rax
    leaq shinu_user_probe_buffer(%rip), %rdi
    movq $1, %rsi
    xorq %rdx, %rdx
    movq $1, %rcx
    int $0x80
    cmpq $-1, %rax
    jne shinu_user_program_write_failed

    // Kernel-owned ring-3 tasks cannot wait for user-process children.
    movq $7, %rax
    movq $1, %rdi
    xorq %rsi, %rsi
    int $0x80
    cmpq $-1, %rax
    jne shinu_user_program_write_failed

    // The valid spawn request must be rejected before argument capture or VFS lookup.
    subq $16, %rsp
    leaq shinu_user_probe_argument(%rip), %rbx
    movq %rbx, (%rsp)
    leaq shinu_user_probe_path(%rip), %rdi
    movq $(shinu_user_probe_path_end - shinu_user_probe_path), %rsi
    movq %rsp, %rdx
    movq $1, %rcx
    movq $6, %rax
    int $0x80
    addq $16, %rsp
    cmpq $-1, %rax
    jne shinu_user_program_write_failed

    xorq %rdi, %rdi
    xorq %rax, %rax
    int $0x80

shinu_user_program_write_failed:
    movq $1, %rdi
    xorq %rax, %rax
    int $0x80
    ud2

shinu_user_message:
    .ascii "SHINU_USERMODE_HELLO\n"
shinu_user_message_end:
shinu_user_probe_path:
    .ascii "MISSING.ELF"
shinu_user_probe_path_end:
shinu_user_probe_argument:
    .asciz "kernel-test"
shinu_user_probe_buffer:
    .byte 0
shinu_user_program_end:
"#,
    options(att_syntax)
);

unsafe extern "C" {
    static shinu_user_program_start: u8;
    static shinu_user_program_end: u8;
}

/// Returns a position-independent ring-3 test program copied into its own page.
pub fn program() -> &'static [u8] {
    let start = core::ptr::addr_of!(shinu_user_program_start);
    let end = core::ptr::addr_of!(shinu_user_program_end);
    let length = end as usize - start as usize;
    unsafe { slice::from_raw_parts(start, length) }
}

/// A tiny test image that should terminate through the user exception path.
pub const fn fault_program() -> &'static [u8] {
    &[0x0F, 0x0B] // UD2
}


/// Writes UD2 into the user stack and jumps to it. The stack is deliberately
/// mapped writable but NX, so the instruction fetch must raise #PF (vector 14).
pub const fn nx_fault_program() -> &'static [u8] {
    &[
        0x48, 0x8D, 0x44, 0x24, 0xFE, // lea -2(%rsp), %rax
        0x66, 0xC7, 0x00, 0x0F, 0x0B, // movw $0x0B0F, (%rax)
        0xFF, 0xE0, // jmp *%rax
    ]
}
