use core::{arch::global_asm, slice};

global_asm!(
    r#"
.section .text.shinu_user_program, "ax"
.balign 16
.global shinu_user_program_start
.global shinu_user_program_end
.type shinu_user_program_start, @function
shinu_user_program_start:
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
