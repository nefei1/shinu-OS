pub const MAX_CPUS: usize = 16;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CpuIdentity {
    pub processor_uid: u32,
    pub lapic_id: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SmpError {
    LocalApicIdentityUnavailable,
    X2ApicEnabled,
    InvalidCpuCount,
    NullCpuArray,
    NullCpuRecord,
    UnsupportedApicId,
    DuplicateProcessorUid,
    DuplicateApicId,
    MissingBootstrapProcessor,
    AmbiguousBootstrapProcessor,
    BootstrapIdentityMismatch,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CpuState {
    Empty = 0,
    Discovered = 1,
    Starting = 2,
    Online = 3,
    Failed = 4,
}

impl CpuState {
    pub fn from_raw(value: u8) -> Self {
        match value {
            1 => Self::Discovered,
            2 => Self::Starting,
            3 => Self::Online,
            4 => Self::Failed,
            _ => Self::Empty,
        }
    }
}

pub fn validate_cpu_array_pointer(is_null: bool, is_aligned: bool) -> Result<(), SmpError> {
    if is_null || !is_aligned {
        Err(SmpError::NullCpuArray)
    } else {
        Ok(())
    }
}

pub fn validate_cpu_record_pointer(is_null: bool, is_aligned: bool) -> Result<(), SmpError> {
    if is_null || !is_aligned {
        Err(SmpError::NullCpuRecord)
    } else {
        Ok(())
    }
}

/// Validates the complete, already-decoded topology and returns its BSP index.
pub fn validate_topology(
    identities: &[CpuIdentity],
    bsp_lapic_id: u32,
    observed_lapic_id: u8,
    x2apic_enabled: bool,
) -> Result<usize, SmpError> {
    if x2apic_enabled {
        return Err(SmpError::X2ApicEnabled);
    }
    if identities.is_empty() || identities.len() > MAX_CPUS {
        return Err(SmpError::InvalidCpuCount);
    }
    if bsp_lapic_id > u8::MAX as u32 || bsp_lapic_id != observed_lapic_id as u32 {
        return Err(SmpError::BootstrapIdentityMismatch);
    }

    let mut bsp_index = None;
    for (index, identity) in identities.iter().enumerate() {
        if identity.lapic_id > u8::MAX as u32 {
            return Err(SmpError::UnsupportedApicId);
        }
        for previous in &identities[..index] {
            if previous.processor_uid == identity.processor_uid {
                return Err(SmpError::DuplicateProcessorUid);
            }
            if previous.lapic_id == identity.lapic_id {
                if identity.lapic_id == bsp_lapic_id {
                    return Err(SmpError::AmbiguousBootstrapProcessor);
                }
                return Err(SmpError::DuplicateApicId);
            }
        }
        if identity.lapic_id == bsp_lapic_id {
            bsp_index = Some(index);
        }
    }
    bsp_index.ok_or(SmpError::MissingBootstrapProcessor)
}

/// A MADT processor record is usable only when both identities agree and the
/// entry is enabled or online-capable.
pub fn madt_processor_matches(
    processor_uid: u32,
    lapic_id: u32,
    madt_processor_uid: u32,
    madt_lapic_id: u32,
    flags: u32,
) -> bool {
    processor_uid == madt_processor_uid && lapic_id == madt_lapic_id && flags & 0x3 != 0
}

/// A local reschedule is observed by the next interrupt on that CPU; only
/// remote targets require an APIC IPI.
pub fn should_send_reschedule_ipi(current_cpu: Option<usize>, target_cpu: usize) -> bool {
    current_cpu != Some(target_cpu)
}

/// The AP lifecycle is deliberately one-way. Failed is terminal.
pub fn is_valid_transition(from: CpuState, to: CpuState) -> bool {
    matches!(
        (from, to),
        (CpuState::Discovered, CpuState::Starting)
            | (CpuState::Discovered, CpuState::Failed)
            | (CpuState::Starting, CpuState::Online)
            | (CpuState::Starting, CpuState::Failed)
            | (CpuState::Online, CpuState::Failed)
    )
}
