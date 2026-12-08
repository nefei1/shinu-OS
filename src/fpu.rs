use core::arch::asm;

use crate::cpu::CpuFeatures;

const CR0_MP: u64 = 1 << 1;
const CR0_EM: u64 = 1 << 2;
const CR0_TS: u64 = 1 << 3;
const CR0_NE: u64 = 1 << 5;
const CR4_OSFXSR: u64 = 1 << 9;
const CR4_OSXMMEXCPT: u64 = 1 << 10;
const CR4_OSXSAVE: u64 = 1 << 18;
const DEFAULT_MXCSR: u32 = 0x1F80;

/// The 512-byte, 16-byte-aligned legacy FPU/SSE save image used by FXSAVE64.
/// AVX and later extended state are intentionally disabled in the target config.
#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub struct FxState([u8; 512]);

impl FxState {
    /// A clean x87/SSE state: masked x87 exceptions and the architectural MXCSR default.
    pub const fn initial() -> Self {
        let mut image = [0u8; 512];
        image[0] = 0x7F;
        image[1] = 0x03;
        image[24] = 0x80;
        image[25] = 0x1F;
        Self(image)
    }
}

/// Enables the x87/SSE execution environment required by FXSAVE64/FXRSTOR64.
/// Call during bootstrap, before installing or unmasking any interrupt source.
pub fn initialize(features: CpuFeatures) -> bool {
    if !features.fxsr || !features.sse || !features.sse2 {
        return false;
    }

    unsafe {
        let mut cr0: u64;
        asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack, preserves_flags));
        cr0 &= !(CR0_EM | CR0_TS);
        cr0 |= CR0_MP | CR0_NE;
        asm!("mov cr0, {}", in(reg) cr0, options(nomem, nostack, preserves_flags));

        let mut cr4: u64;
        asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags));
        cr4 |= CR4_OSFXSR | CR4_OSXMMEXCPT;
        cr4 &= !CR4_OSXSAVE;
        asm!("mov cr4, {}", in(reg) cr4, options(nomem, nostack, preserves_flags));

        asm!("fninit", options(nostack));
        asm!("ldmxcsr [{}]", in(reg) &DEFAULT_MXCSR, options(nostack, preserves_flags));
    }

    true
}
