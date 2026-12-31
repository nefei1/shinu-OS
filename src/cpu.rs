use core::arch::x86_64::{__cpuid, __cpuid_count};

#[derive(Clone, Copy, Debug, Default)]
struct CpuidRegisters {
    eax: u32,
    ebx: u32,
    ecx: u32,
    edx: u32,
}

impl From<core::arch::x86_64::CpuidResult> for CpuidRegisters {
    fn from(registers: core::arch::x86_64::CpuidResult) -> Self {
        Self {
            eax: registers.eax,
            ebx: registers.ebx,
            ecx: registers.ecx,
            edx: registers.edx,
        }
    }
}

/// Converts the CPUID leaf 0x15 TSC/crystal ratio into a frequency.
/// Returns None when the firmware leaves out required fields or reports an
/// implausible frequency. Kept independent of CPUID so the arithmetic is testable.
fn tsc_frequency_from_ratio(denominator: u32, numerator: u32, crystal_hz: u32) -> Option<u64> {
    if denominator == 0 || numerator == 0 || crystal_hz == 0 {
        return None;
    }

    let frequency_hz =
        u64::from(crystal_hz).checked_mul(u64::from(numerator))? / u64::from(denominator);

    (1_000_000..=10_000_000_000)
        .contains(&frequency_hz)
        .then_some(frequency_hz)
}

/// Exercises CPUID.15 ratio conversion without relying on host-specific values.
pub fn tsc_frequency_math_self_test() -> bool {
    tsc_frequency_from_ratio(1, 2, 1_000_000_000) == Some(2_000_000_000)
        && tsc_frequency_from_ratio(2, 1, 1_000_000_000) == Some(500_000_000)
        && tsc_frequency_from_ratio(0, 1, 1_000_000_000).is_none()
        && tsc_frequency_from_ratio(1, 0, 1_000_000_000).is_none()
        && tsc_frequency_from_ratio(1, 1, 0).is_none()
        && tsc_frequency_from_ratio(1, u32::MAX, u32::MAX).is_none()
        && tsc_frequency_from_ratio(1, 1, 1).is_none()
}

fn query_if_supported(
    leaf: u32,
    subleaf: u32,
    max_basic_leaf: u32,
    max_extended_leaf: u32,
) -> CpuidRegisters {
    let supported = if leaf >= 0x8000_0000 {
        leaf <= max_extended_leaf
    } else {
        leaf <= max_basic_leaf
    };

    if !supported {
        return CpuidRegisters::default();
    }

    __cpuid_count(leaf, subleaf).into()
}

#[inline]
fn bit(value: u32, position: u32) -> bool {
    value & (1 << position) != 0
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CpuFeatures {
    pub tsc: bool,
    pub msr: bool,
    pub pae: bool,
    pub apic: bool,
    pub x2apic: bool,
    pub fxsr: bool,
    pub sse: bool,
    pub sse2: bool,
    pub xsave: bool,
    pub osxsave: bool,
    pub avx: bool,
    pub avx2: bool,
    pub nx: bool,
    pub page_1g: bool,
    pub rdtscp: bool,
    pub invariant_tsc: bool,
    pub long_mode: bool,
    pub fsgsbase: bool,
    pub invpcid: bool,
    pub smep: bool,
    pub smap: bool,
    pub la57: bool,
    pub rdrand: bool,
    pub rdseed: bool,
    pub aes: bool,
    pub tsc_deadline: bool,
    pub pat: bool,
    pub pge: bool,
    pub hypervisor: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct CpuInfo {
    pub vendor: [u8; 12],
    brand_bytes: [u8; 48],
    pub family: u16,
    pub model: u16,
    pub stepping: u8,
    pub physical_address_bits: u8,
    pub linear_address_bits: u8,
    pub max_basic_leaf: u32,
    pub max_extended_leaf: u32,
    pub tsc_frequency_hz: Option<u64>,
    pub features: CpuFeatures,
}

impl CpuInfo {
    /// Returns the processor brand string without its trailing spaces or NULs.
    pub fn brand(&self) -> &[u8] {
        let mut length = self.brand_bytes.len();

        while length > 0 {
            let byte = self.brand_bytes[length - 1];
            if byte != 0 && byte != b' ' {
                break;
            }
            length -= 1;
        }

        &self.brand_bytes[..length]
    }
}

pub fn identify() -> CpuInfo {
    let base = __cpuid(0);
    let max_basic_leaf = base.eax;

    let mut vendor = [0u8; 12];
    vendor[0..4].copy_from_slice(&base.ebx.to_le_bytes());
    vendor[4..8].copy_from_slice(&base.edx.to_le_bytes());
    vendor[8..12].copy_from_slice(&base.ecx.to_le_bytes());

    let extended_root = __cpuid(0x8000_0000);
    let max_extended_leaf = if extended_root.eax >= 0x8000_0000 {
        extended_root.eax
    } else {
        0
    };

    let leaf1 = query_if_supported(1, 0, max_basic_leaf, max_extended_leaf);
    let leaf7 = query_if_supported(7, 0, max_basic_leaf, max_extended_leaf);
    let extended1 = query_if_supported(0x8000_0001, 0, max_basic_leaf, max_extended_leaf);
    let extended7 = query_if_supported(0x8000_0007, 0, max_basic_leaf, max_extended_leaf);
    let extended8 = query_if_supported(0x8000_0008, 0, max_basic_leaf, max_extended_leaf);
    let tsc_ratio = query_if_supported(0x15, 0, max_basic_leaf, max_extended_leaf);

    let base_family = ((leaf1.eax >> 8) & 0x0F) as u16;
    let extended_family = ((leaf1.eax >> 20) & 0xFF) as u16;
    let family = if base_family == 0x0F {
        base_family + extended_family
    } else {
        base_family
    };

    let base_model = ((leaf1.eax >> 4) & 0x0F) as u16;
    let extended_model = ((leaf1.eax >> 16) & 0x0F) as u16;
    let model = if base_family == 0x06 || base_family == 0x0F {
        base_model | (extended_model << 4)
    } else {
        base_model
    };
    let stepping = (leaf1.eax & 0x0F) as u8;

    let tsc_frequency_hz = tsc_frequency_from_ratio(tsc_ratio.eax, tsc_ratio.ebx, tsc_ratio.ecx);

    let mut brand_bytes = [0u8; 48];
    if max_extended_leaf >= 0x8000_0004 {
        for index in 0..3 {
            let registers =
                query_if_supported(0x8000_0002 + index, 0, max_basic_leaf, max_extended_leaf);
            let start = (index as usize) * 16;
            brand_bytes[start..start + 4].copy_from_slice(&registers.eax.to_le_bytes());
            brand_bytes[start + 4..start + 8].copy_from_slice(&registers.ebx.to_le_bytes());
            brand_bytes[start + 8..start + 12].copy_from_slice(&registers.ecx.to_le_bytes());
            brand_bytes[start + 12..start + 16].copy_from_slice(&registers.edx.to_le_bytes());
        }
    }

    let physical_address_bits = if max_extended_leaf >= 0x8000_0008 {
        (extended8.eax & 0xFF) as u8
    } else {
        36
    };
    let linear_address_bits = if max_extended_leaf >= 0x8000_0008 {
        ((extended8.eax >> 8) & 0xFF) as u8
    } else {
        48
    };

    let features = CpuFeatures {
        tsc: bit(leaf1.edx, 4),
        msr: bit(leaf1.edx, 5),
        pae: bit(leaf1.edx, 6),
        apic: bit(leaf1.edx, 9),
        x2apic: bit(leaf1.ecx, 21),
        fxsr: bit(leaf1.edx, 24),
        sse: bit(leaf1.edx, 25),
        sse2: bit(leaf1.edx, 26),
        xsave: bit(leaf1.ecx, 26),
        osxsave: bit(leaf1.ecx, 27),
        avx: bit(leaf1.ecx, 28),
        rdrand: bit(leaf1.ecx, 30),
        aes: bit(leaf1.ecx, 25),
        tsc_deadline: bit(leaf1.ecx, 24),
        pat: bit(leaf1.edx, 16),
        pge: bit(leaf1.edx, 13),
        avx2: bit(leaf7.ebx, 5),
        fsgsbase: bit(leaf7.ebx, 0),
        invpcid: bit(leaf7.ebx, 10),
        smep: bit(leaf7.ebx, 7),
        smap: bit(leaf7.ebx, 20),
        rdseed: bit(leaf7.ebx, 18),
        la57: bit(leaf7.ecx, 16),
        nx: bit(extended1.edx, 20),
        page_1g: bit(extended1.edx, 26),
        rdtscp: bit(extended1.edx, 27),
        long_mode: bit(extended1.edx, 29),
        invariant_tsc: bit(extended7.edx, 8),
        hypervisor: bit(leaf1.ecx, 31),
    };

    CpuInfo {
        vendor,
        brand_bytes,
        family,
        model,
        stepping,
        physical_address_bits,
        linear_address_bits,
        max_basic_leaf,
        max_extended_leaf,
        tsc_frequency_hz,
        features,
    }
}

const IA32_PAT_MSR: u32 = 0x0000_0277;

/// Reads the active IA32_PAT layout when the processor advertises PAT.
pub fn read_pat(features: CpuFeatures) -> Option<u64> {
    if !features.msr || !features.pat {
        return None;
    }

    let low: u32;
    let high: u32;
    unsafe {
        core::arch::asm!(
            "rdmsr",
            in("ecx") IA32_PAT_MSR,
            out("eax") low,
            out("edx") high,
            options(nomem, nostack, preserves_flags),
        );
    }
    Some((u64::from(high) << 32) | u64::from(low))
}

const IA32_EFER_MSR: u32 = 0xC000_0080;
const EFER_NXE: u64 = 1 << 11;

/// Returns the 8-bit initial APIC ID reported by CPUID leaf 1 in xAPIC mode.
pub fn local_apic_id() -> Option<u8> {
    let registers = __cpuid(1);
    (registers.edx & (1 << 9) != 0).then_some((registers.ebx >> 24) as u8)
}

/// Enables the architectural Execute Disable page-table bit when the CPU
/// advertises NX support, then verifies that EFER.NXE is active.
pub fn enable_nx(features: CpuFeatures) -> bool {
    if !features.nx || !features.msr {
        return false;
    }

    let read_efer = || {
        let low: u32;
        let high: u32;
        unsafe {
            core::arch::asm!(
                "rdmsr",
                in("ecx") IA32_EFER_MSR,
                out("eax") low,
                out("edx") high,
                options(nomem, nostack, preserves_flags),
            );
        }
        (u64::from(high) << 32) | u64::from(low)
    };

    let current = read_efer();
    if current & EFER_NXE == 0 {
        let enabled = current | EFER_NXE;
        unsafe {
            core::arch::asm!(
                "wrmsr",
                in("ecx") IA32_EFER_MSR,
                in("eax") enabled as u32,
                in("edx") (enabled >> 32) as u32,
                options(nomem, nostack, preserves_flags),
            );
        }
    }

    read_efer() & EFER_NXE != 0
}
