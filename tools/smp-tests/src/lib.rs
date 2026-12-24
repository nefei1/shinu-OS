#[path = "../../../src/smp_validation.rs"]
mod smp_validation;
#[path = "../../../src/spinlock.rs"]
mod spinlock;

#[cfg(test)]
mod tests {
    use super::smp_validation::{
        CpuIdentity, CpuState, MAX_CPUS, SmpError, is_valid_transition, madt_processor_matches,
        should_send_reschedule_ipi, validate_cpu_array_pointer, validate_cpu_record_pointer,
        validate_topology,
    };

    fn cpu(uid: u32, apic_id: u32) -> CpuIdentity {
        CpuIdentity {
            processor_uid: uid,
            lapic_id: apic_id,
        }
    }

    #[test]
    fn accepts_single_cpu_and_returns_bsp_index() {
        assert_eq!(validate_topology(&[cpu(7, 3)], 3, 3, false), Ok(0));
    }

    #[test]
    fn accepts_bsp_in_any_response_position() {
        let topology = [cpu(11, 2), cpu(12, 4), cpu(10, 1), cpu(13, 8)];
        assert_eq!(validate_topology(&topology, 1, 1, false), Ok(2));
    }

    #[test]
    fn rejects_empty_and_oversized_topologies() {
        assert_eq!(
            validate_topology(&[], 0, 0, false),
            Err(SmpError::InvalidCpuCount)
        );
        let oversized = [cpu(0, 0); MAX_CPUS + 1];
        assert_eq!(
            validate_topology(&oversized, 0, 0, false),
            Err(SmpError::InvalidCpuCount)
        );
    }

    #[test]
    fn rejects_x2apic_mode() {
        assert_eq!(
            validate_topology(&[cpu(0, 0)], 0, 0, true),
            Err(SmpError::X2ApicEnabled)
        );
    }

    #[test]
    fn rejects_apic_ids_outside_xapic_range() {
        assert_eq!(
            validate_topology(&[cpu(0, 0), cpu(1, 256)], 0, 0, false),
            Err(SmpError::UnsupportedApicId)
        );
    }

    #[test]
    fn rejects_duplicate_processor_uids() {
        assert_eq!(
            validate_topology(&[cpu(0, 0), cpu(0, 1)], 0, 0, false),
            Err(SmpError::DuplicateProcessorUid)
        );
    }

    #[test]
    fn rejects_duplicate_non_bsp_apic_ids() {
        assert_eq!(
            validate_topology(&[cpu(0, 0), cpu(1, 2), cpu(2, 2)], 0, 0, false),
            Err(SmpError::DuplicateApicId)
        );
    }

    #[test]
    fn rejects_ambiguous_bsp_identity() {
        assert_eq!(
            validate_topology(&[cpu(0, 4), cpu(1, 4)], 4, 4, false),
            Err(SmpError::AmbiguousBootstrapProcessor)
        );
    }

    #[test]
    fn rejects_missing_or_mismatched_bsp_identity() {
        assert_eq!(
            validate_topology(&[cpu(1, 1), cpu(2, 2)], 3, 3, false),
            Err(SmpError::MissingBootstrapProcessor)
        );
        assert_eq!(
            validate_topology(&[cpu(1, 1)], 1, 2, false),
            Err(SmpError::BootstrapIdentityMismatch)
        );
    }

    #[test]
    fn rejects_null_or_misaligned_cpu_array() {
        assert_eq!(
            validate_cpu_array_pointer(true, true),
            Err(SmpError::NullCpuArray)
        );
        assert_eq!(
            validate_cpu_array_pointer(false, false),
            Err(SmpError::NullCpuArray)
        );
    }

    #[test]
    fn rejects_null_or_misaligned_cpu_records() {
        assert_eq!(
            validate_cpu_record_pointer(true, true),
            Err(SmpError::NullCpuRecord)
        );
        assert_eq!(
            validate_cpu_record_pointer(false, false),
            Err(SmpError::NullCpuRecord)
        );
    }

    #[test]
    fn validates_madt_identity_and_enabled_state() {
        assert!(madt_processor_matches(5, 9, 5, 9, 1));
        assert!(madt_processor_matches(5, 9, 5, 9, 2));
        assert!(!madt_processor_matches(5, 9, 6, 9, 1));
        assert!(!madt_processor_matches(5, 9, 5, 10, 1));
        assert!(!madt_processor_matches(5, 9, 5, 9, 0));
    }

    #[test]
    fn local_reschedule_uses_pending_flag_without_self_ipi() {
        assert!(!should_send_reschedule_ipi(Some(1), 1));
    }

    #[test]
    fn remote_reschedule_requires_ipi_delivery() {
        assert!(should_send_reschedule_ipi(Some(0), 1));
        assert!(should_send_reschedule_ipi(None, 1));
    }

    #[test]
    fn enforces_ap_lifecycle_and_terminal_failure() {
        assert!(is_valid_transition(
            CpuState::Discovered,
            CpuState::Starting
        ));
        assert!(is_valid_transition(CpuState::Starting, CpuState::Online));
        assert!(is_valid_transition(CpuState::Starting, CpuState::Failed));
        assert!(is_valid_transition(CpuState::Online, CpuState::Failed));
        assert!(is_valid_transition(CpuState::Discovered, CpuState::Failed));
        assert!(!is_valid_transition(CpuState::Failed, CpuState::Starting));
        assert!(!is_valid_transition(CpuState::Failed, CpuState::Online));
        assert!(!is_valid_transition(CpuState::Online, CpuState::Starting));
        assert!(!is_valid_transition(CpuState::Empty, CpuState::Online));
    }
}


#[cfg(test)]
mod spinlock_tests {
    use super::spinlock::SpinLock;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn serializes_concurrent_mutations() {
        const THREADS: usize = 8;
        const ITERATIONS: usize = 20_000;

        let value = Arc::new(SpinLock::new(0usize));
        let workers: Vec<_> = (0..THREADS)
            .map(|_| {
                let value = Arc::clone(&value);
                thread::spawn(move || {
                    for _ in 0..ITERATIONS {
                        *value.lock() += 1;
                    }
                })
            })
            .collect();

        for worker in workers {
            worker.join().expect("spinlock worker panicked");
        }

        assert_eq!(*value.lock(), THREADS * ITERATIONS);
    }
}
