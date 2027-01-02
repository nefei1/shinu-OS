#![no_std]
#![no_main]

use core::{
    arch::asm,
    cell::Cell,
    hint::black_box,
    slice,
    sync::atomic::{AtomicU64, Ordering},
};

use shinu_userland::{Box, String, Vec};

use shinu_userland::{write_all, STDERR, STDOUT};

// Below the ELF loader's minimum user address, independent of stack layout.
const UNMAPPED_USER_ADDRESS: u64 = 0x0000_0000_0000_1000;

/// Issues a raw syscall so the kernel, rather than the safe runtime wrapper,
/// validates the deliberately unmapped user address.
fn raw_syscall4(number: u64, first: u64, second: u64, third: u64, fourth: u64) -> i64 {
    let result: u64;
    unsafe {
        asm!(
            "int 0x80",
            inlateout("rax") number => result,
            in("rdi") first,
            in("rsi") second,
            in("rdx") third,
            in("rcx") fourth,
            options(nostack),
        );
    }
    result as i64
}

fn raw_syscall(number: u64, first: u64, second: u64) -> i64 {
    raw_syscall4(number, first, second, 0, 0)
}



#[repr(align(4096))]
struct PageAlignedByte(u8);


fn heap_limit_child() -> i64 {
    let base = match shinu_userland::heap_extend(2048) {
        Ok(base) => base,
        Err(_) => return 174,
    };
    let extra = match shinu_userland::heap_extend(1) {
        Ok(extra) => extra,
        Err(_) => return 175,
    };
    if base.as_ptr() as usize & 4095 != 0
        || extra.as_ptr() as usize != base.as_ptr() as usize + 8 * 1024 * 1024
        || unsafe {
            base.as_ptr().read_volatile() != 0
                || base.as_ptr().add(8 * 1024 * 1024 - 1).read_volatile() != 0
                || extra.as_ptr().read_volatile() != 0
                || extra.as_ptr().add(4095).read_volatile() != 0
        }
        || shinu_userland::heap_extend(4_194_305) != Err(-12)
    {
        return 175;
    }
    0
}

fn heap_child_process(expected_box_address: usize) -> i64 {
    let boxed = Box::new(Cell::new(0x4845_4150_4348_494Cu64));
    let actual_box_address = (&*boxed as *const Cell<u64>) as usize;
    if actual_box_address != expected_box_address
        || boxed.get() != 0x4845_4150_4348_494C
    {
        return 171;
    }
    let mut values = Vec::with_capacity(8);
    for index in 0..8192u64 {
        values.push(index ^ 0xA55A_1234);
    }
    let mut message = String::new();
    for _ in 0..256 {
        message.push_str("child-heap-");
    }
    if values.len() != 8192
        || values[8191] != (8191u64 ^ 0xA55A_1234)
        || message.len() != 11 * 256
    {
        return 172;
    }
    boxed.set(0x4348_494C_445F_4845);
    0
}

fn run_user_heap_self_test() -> bool {
    let boxed = Box::new(Cell::new(0x5348_494E_5550_4845u64));
    let parent_box_address = (&*boxed as *const Cell<u64>) as usize;
    if boxed.get() != 0x5348_494E_5550_4845 {
        return false;
    }

    let first_extra = match shinu_userland::heap_extend(1) {
        Ok(page) => page,
        Err(_) => return false,
    };
    let second_extra = match shinu_userland::heap_extend(1) {
        Ok(page) => page,
        Err(_) => return false,
    };
    if first_extra.as_ptr() as usize & 4095 != 0
        || second_extra.as_ptr() as usize != first_extra.as_ptr() as usize + 4096
        || unsafe {
            first_extra.as_ptr().read_volatile() != 0
                || first_extra.as_ptr().add(4095).read_volatile() != 0
                || second_extra.as_ptr().read_volatile() != 0
                || second_extra.as_ptr().add(4095).read_volatile() != 0
        }
    {
        return false;
    }

    if shinu_userland::heap_extend(0) != Err(-22)
        || shinu_userland::heap_extend(usize::MAX) != Err(-22)
        || shinu_userland::heap_extend(2049).is_err()
        || shinu_userland::heap_extend(4_194_305) != Err(-12)
    {
        return false;
    }

    let aligned = Box::new(PageAlignedByte(0x5A));
    if (&*aligned as *const PageAlignedByte as usize) & 4095 != 0
        || aligned.0 != 0x5A
    {
        return false;
    }

    let mut values = Vec::with_capacity(4);
    for index in 0..12_000u64 {
        values.push(index ^ 0xA55A_1234);
    }
    if values.len() != 12_000
        || values.capacity() <= 4
        || values.iter().enumerate()
            .any(|(index, value)| *value != (index as u64 ^ 0xA55A_1234))
    {
        return false;
    }

    let mut message = String::new();
    for _ in 0..512 {
        message.push_str("userland-heap-");
    }
    if message.len() != 14 * 512 || !message.starts_with("userland-heap-") {
        return false;
    }

    let reusable = Vec::<u8>::with_capacity(6000);
    let _ = black_box(reusable.as_ptr());
    let growth_after_first = shinu_userland::heap_growth_calls();
    drop(reusable);
    let reused = Vec::<u8>::with_capacity(6000);
    let _ = black_box(reused.as_ptr());
    let reused_without_growth = shinu_userland::heap_growth_calls() == growth_after_first;
    drop(reused);
    if !reused_without_growth {
        return false;
    }

    let mut parent_argument_address = [0u8; 21];
    write_pid_argument(parent_box_address as u64, &mut parent_argument_address);
    let child_arguments = [
        b"test.elf\0".as_ptr(),
        b"heap-child\0".as_ptr(),
        parent_argument_address.as_ptr(),
    ];

    let limit_child_arguments = [b"test.elf\0".as_ptr(), b"heap-limit-child\0".as_ptr()];
    for _ in 0..4 {
        let child_pid = shinu_userland::spawn(b"/bin/test.elf", &limit_child_arguments);
        if child_pid <= 0 {
            return false;
        }
        let mut child_status = -1i64;
        if shinu_userland::wait(child_pid as u64, &mut child_status) != 0 || child_status != 0 {
            return false;
        }
    }

    for _ in 0..4 {
        let child_pid = shinu_userland::spawn(b"/bin/test.elf", &child_arguments);
        if child_pid <= 0 {
            return false;
        }
        let mut child_status = -1i64;
        if shinu_userland::wait(child_pid as u64, &mut child_status) != 0
            || child_status != 0
            || boxed.get() != 0x5348_494E_5550_4845
        {
            return false;
        }
    }

    boxed.get() == 0x5348_494E_5550_4845
        && values[0] == 0xA55A_1234
        && black_box(parent_box_address) == parent_box_address
}


fn vm_readonly_fault_child() -> i64 {
    let base = match shinu_userland::vm_map(4096, shinu_userland::VM_READ) {
        Ok(base) => base,
        Err(_) => return 181,
    };
    unsafe { base.as_ptr().write_volatile(0xA5); }
    182
}

fn vm_nx_fault_child() -> i64 {
    let base = match shinu_userland::vm_map(
        4096,
        shinu_userland::VM_READ | shinu_userland::VM_WRITE,
    ) {
        Ok(base) => base,
        Err(_) => return 183,
    };
    unsafe {
        base.as_ptr().write_volatile(0xC3);
        let entry: unsafe extern "C" fn() = core::mem::transmute(base.as_ptr());
        entry();
    }
    184
}

fn vm_isolation_child(expected_base: u64) -> i64 {
    let base = match shinu_userland::vm_map(
        4096,
        shinu_userland::VM_READ | shinu_userland::VM_WRITE,
    ) {
        Ok(base) => base,
        Err(_) => return 185,
    };
    if base.as_ptr() as u64 != expected_base {
        return 186;
    }
    unsafe { base.as_ptr().write_volatile(0x22); }
    0
}



fn vm_send_message(target_pid: u64, message: &[u8]) -> bool {
    for _ in 0..100_000 {
        if shinu_userland::ipc_send(target_pid, message) == message.len() as i64 {
            return true;
        }
        core::hint::spin_loop();
    }
    false
}

fn vm_wait_for_message(expected: &[u8]) -> bool {
    let mut message = [0u8; 16];
    let received = shinu_userland::ipc_receive(&mut message, None, 0);
    received == expected.len() as i64 && &message[..expected.len()] == expected
}

fn vm_wait_for_release() -> bool {
    vm_wait_for_message(b"release")
}

fn spawn_mapping_children(child_mode: &[u8], child_count: usize) -> ([u64; 4], bool) {
    let parent_pid = shinu_userland::getpid();
    if parent_pid <= 0 || child_count > 4 {
        return ([0; 4], false);
    }
    let mut parent_argument = [0u8; 21];
    write_pid_argument(parent_pid as u64, &mut parent_argument);
    let arguments = [
        b"test.elf\0".as_ptr(),
        child_mode.as_ptr(),
        parent_argument.as_ptr(),
    ];
    let mut process_ids = [0u64; 4];
    let mut receive_allowed = [false; 4];
    let mut all_ready = true;
    for index in 0..child_count {
        let process_id = shinu_userland::spawn(b"/bin/test.elf", &arguments);
        if process_id <= 0 {
            let _ = write_all(STDOUT, b"SHINU_VM_CHILD_SPAWN_FAILED\n");
            all_ready = false;
            continue;
        }
        let _ = write_all(STDOUT, b"SHINU_VM_CHILD_SPAWNED\n");
        process_ids[index] = process_id as u64;
        // spawn() grants the child permission to send to its parent.
        let _ = write_all(STDOUT, b"SHINU_VM_CHILD_AUTO_ALLOWED\n");
        receive_allowed[index] = true;
    }

    let mut seen = [false; 4];
    for _ in 0..receive_allowed.iter().take(child_count).filter(|allowed| **allowed).count() {
        let mut message = [0u8; 16];
        let mut sender = 0u64;
        let received = shinu_userland::ipc_receive(&mut message, Some(&mut sender), 0);
        let Some(index) = process_ids.iter().position(|process_id| *process_id == sender) else {
            all_ready = false;
            continue;
        };
        if seen[index] {
            all_ready = false;
            continue;
        }
        seen[index] = true;
        if received == 9 && &message[..9] == b"map-ready" {
            let _ = write_all(STDOUT, b"SHINU_VM_CHILD_READY\n");
        } else if received == 8 && &message[..8] == b"map-fail" {
            let _ = write_all(STDOUT, b"SHINU_VM_CHILD_MAP_FAILED\n");
            all_ready = false;
        } else if received == 9 && &message[..9] == b"heap-fail" {
            let _ = write_all(STDOUT, b"SHINU_VM_CHILD_HEAP_FAILED\n");
            all_ready = false;
        } else {
            let _ = write_all(STDOUT, b"SHINU_VM_CHILD_MESSAGE_INVALID\n");
            all_ready = false;
        }
    }
    (process_ids, all_ready)
}

fn finish_mapping_children(process_ids: &[u64; 4], child_count: usize) -> bool {
    for process_id in process_ids.iter().take(child_count).copied() {
        if process_id != 0 {
            let _ = shinu_userland::ipc_send(process_id, b"release");
        }
    }
    let mut all_exited = true;
    for process_id in process_ids.iter().take(child_count).copied() {
        if process_id == 0 {
            continue;
        }
        let mut status = -1i64;
        if shinu_userland::wait(process_id, &mut status) != 0 || status != 0 {
            all_exited = false;
        }
    }
    all_exited
}

fn vm_aggregate_parent() -> i64 {
    if shinu_userland::heap_extend(2048).is_err() {
        return 202;
    }
    let mapping = match shinu_userland::vm_map(
        4 * 1024 * 1024,
        shinu_userland::VM_READ | shinu_userland::VM_WRITE,
    ) {
        Ok(mapping) => mapping,
        Err(_) => return 203,
    };
    let first = shinu_userland::shm_create(16 * 1024 * 1024);
    let second = if first > 0 {
        shinu_userland::shm_create(16 * 1024 * 1024)
    } else {
        -12
    };
    if first <= 0 || second <= 0 {
        if first > 0 { let _ = shinu_userland::shm_close(first as u64); }
        let _ = shinu_userland::vm_unmap(mapping, 4 * 1024 * 1024);
        return 204;
    }
    // A small additional object must remain valid above the old 32 MiB
    // prototype quota. Reject only objects larger than the 512 MiB policy cap.
    let extra_shared = shinu_userland::shm_create(1);
    let extra_shared_closed = extra_shared > 0
        && shinu_userland::shm_close(extra_shared as u64) == 0;
    let oversized_shared = shinu_userland::shm_create(
        shinu_userland::SHM_MAX_OBJECT_SIZE + 1,
    );
    let shared_object_limit_enforced = extra_shared_closed && oversized_shared == -22;
    if oversized_shared > 0 {
        let _ = shinu_userland::shm_close(oversized_shared as u64);
    }
    let _ = write_all(STDOUT, if shared_object_limit_enforced {
        b"SHINU_VM_SHARED_OBJECT_LIMIT_OK\n"
    } else {
        b"SHINU_VM_SHARED_OBJECT_LIMIT_FAILED\n"
    });

    let (mapper, mapper_ready) =
        spawn_mapping_children(b"vm-aggregate-map-child\0", 1);
    if !mapper_ready {
        let _ = finish_mapping_children(&mapper, 1);
        let _ = shinu_userland::shm_close(first as u64);
        let _ = shinu_userland::shm_close(second as u64);
        let _ = shinu_userland::vm_unmap(mapping, 4 * 1024 * 1024);
        return 205;
    }
    let (probe, probe_ready) =
        spawn_mapping_children(b"vm-aggregate-probe-child\0", 1);
    if !probe_ready {
        let children = [mapper[0], probe[0], 0, 0];
        let _ = finish_mapping_children(&children, 2);
        let _ = shinu_userland::shm_close(first as u64);
        let _ = shinu_userland::shm_close(second as u64);
        let _ = shinu_userland::vm_unmap(mapping, 4 * 1024 * 1024);
        return 206;
    }

    let probe_started = shinu_userland::ipc_send(probe[0], b"probe") == 5;
    let mut message = [0u8; 16];
    let mut sender = 0u64;
    let quota_enforced = probe_started
        && shinu_userland::ipc_receive(&mut message, Some(&mut sender), 0) == 8
        && sender == probe[0]
        && &message[..8] == b"quota-ok";
    let _ = write_all(STDOUT, if quota_enforced {
        b"SHINU_VM_PROCESS_QUOTA_OK\n"
    } else {
        b"SHINU_VM_PROCESS_QUOTA_FAILED\n"
    });

    let children = [mapper[0], probe[0], 0, 0];
    let children_exited = finish_mapping_children(&children, 2);
    let first_closed = shinu_userland::shm_close(first as u64) == 0;
    let second_closed = shinu_userland::shm_close(second as u64) == 0;
    let mapping_unmapped =
        shinu_userland::vm_unmap(mapping, 4 * 1024 * 1024) == Ok(());
    if shared_object_limit_enforced && quota_enforced && children_exited
        && first_closed && second_closed && mapping_unmapped
    {
        0
    } else {
        207
    }
}

fn vm_aggregate_map_child(parent_pid: u64) -> i64 {
    let heap = shinu_userland::heap_extend(2048);
    let mapping = shinu_userland::vm_map(
        4 * 1024 * 1024,
        shinu_userland::VM_READ | shinu_userland::VM_WRITE,
    );
    if shinu_userland::ipc_allow(parent_pid) != 0 {
        let _ = vm_send_message(parent_pid, b"map-fail");
        return 208;
    }
    if heap.is_err() || mapping.is_err() {
        let _ = vm_send_message(parent_pid, b"map-fail");
        return 209;
    }
    if !vm_send_message(parent_pid, b"map-ready") {
        return 210;
    }
    if vm_wait_for_release() { 0 } else { 211 }
}

fn vm_aggregate_probe_child(parent_pid: u64) -> i64 {
    let heap = shinu_userland::heap_extend(2048);
    if shinu_userland::ipc_allow(parent_pid) != 0 {
        let _ = vm_send_message(parent_pid, b"heap-fail");
        return 212;
    }
    if heap.is_err() {
        let _ = vm_send_message(parent_pid, b"heap-fail");
        return 213;
    }
    if !vm_send_message(parent_pid, b"map-ready") || !vm_wait_for_message(b"probe") {
        return 214;
    }
    let heap_quota_enforced = shinu_userland::heap_extend(4_194_305) == Err(-12);
    let mapping_quota_enforced = shinu_userland::vm_map(
        (1usize << 30) + 4096,
        shinu_userland::VM_READ,
    ) == Err(-12);
    let quota_enforced = heap_quota_enforced && mapping_quota_enforced;
    let response: &[u8] = if quota_enforced { b"quota-ok" } else { b"quota-fail" };
    if !vm_send_message(parent_pid, response) {
        return 215;
    }
    if vm_wait_for_release() && quota_enforced { 0 } else { 216 }
}

fn run_user_mapping_self_test() -> bool {
    use core::ptr::NonNull;

    if shinu_userland::vm_map(0, shinu_userland::VM_READ) != Err(-22)
        || shinu_userland::vm_map(1, 0) != Err(-22)
        || shinu_userland::vm_map(1, shinu_userland::VM_WRITE) != Err(-22)
        || shinu_userland::vm_map(1, shinu_userland::VM_READ | 4) != Err(-22)
        || shinu_userland::vm_map(usize::MAX, shinu_userland::VM_READ) != Err(-22)
    {
        return false;
    }

    let _ = write_all(STDOUT, b"SHINU_VM_STEP_01\n");
    let first = match shinu_userland::vm_map(
        1,
        shinu_userland::VM_READ | shinu_userland::VM_WRITE,
    ) {
        Ok(base) => base,
        Err(_) => return false,
    };
    if first.as_ptr() as usize & 4095 != 0
        || unsafe { first.as_ptr().read_volatile() != 0 }
    {
        return false;
    }
    unsafe { first.as_ptr().write_volatile(0x11); }

    let second = match shinu_userland::vm_map(4097, shinu_userland::VM_READ) {
        Ok(base) => base,
        Err(_) => return false,
    };
    if second.as_ptr() as usize != first.as_ptr() as usize + 4096
        || unsafe {
            second.as_ptr().read_volatile() != 0
                || second.as_ptr().add(8191).read_volatile() != 0
        }
        || shinu_userland::vm_unmap(first, 4097) != Err(-22)
        || shinu_userland::vm_unmap(
            unsafe { NonNull::new_unchecked(first.as_ptr().add(1)) },
            1,
        ) != Err(-22)
        || shinu_userland::vm_unmap(first, 1) != Ok(())
        || shinu_userland::vm_unmap(first, 1) != Err(-22)
    {
        return false;
    }

    let _ = write_all(STDOUT, b"SHINU_VM_STEP_02\n");
    let reused = match shinu_userland::vm_map(4096, shinu_userland::VM_READ) {
        Ok(base) => base,
        Err(error) => {
            write_debug_i64(b"SHINU_VM_REUSE_MAP_ERROR_", error);
            return false;
        }
    };
    write_debug_i64(b"SHINU_VM_FIRST_ADDRESS_", first.as_ptr() as i64);
    write_debug_i64(b"SHINU_VM_REUSED_ADDRESS_", reused.as_ptr() as i64);
    if reused != first {
        let _ = write_all(STDERR, b"SHINU_VM_REUSE_ADDRESS_MISMATCH\n");
        return false;
    }
    if let Err(error) = shinu_userland::vm_unmap(reused, 4096) {
        write_debug_i64(b"SHINU_VM_REUSED_UNMAP_ERROR_", error);
        return false;
    }
    if let Err(error) = shinu_userland::vm_unmap(second, 4097) {
        write_debug_i64(b"SHINU_VM_SECOND_UNMAP_ERROR_", error);
        return false;
    }
    let _ = write_all(STDOUT, b"SHINU_VM_REUSE_AND_UNMAP_OK\n");

    let mut descriptors = [None; shinu_userland::MAX_USER_MAPPINGS];
    for descriptor in &mut descriptors {
        *descriptor = match shinu_userland::vm_map(4096, shinu_userland::VM_READ) {
            Ok(base) => Some(base),
            Err(_) => return false,
        };
    }
    if shinu_userland::vm_map(1, shinu_userland::VM_READ) != Err(-12) {
        return false;
    }
    for descriptor in descriptors.into_iter().flatten() {
        if shinu_userland::vm_unmap(descriptor, 4096) != Ok(()) {
            return false;
        }
    }

    let _ = write_all(STDOUT, b"SHINU_VM_STEP_03\n");
    // The logical per-process ceiling is 1 GiB. Exercise rejection above
    // that ceiling without attempting to commit the full 1 GiB on small QEMU RAM.
    if shinu_userland::vm_map(
        (1usize << 30) + 4096,
        shinu_userland::VM_READ | shinu_userland::VM_WRITE,
    ) != Err(-12)
    {
        return false;
    }

    let _ = write_all(STDOUT, b"SHINU_VM_STEP_04\n");
    let parent = match shinu_userland::vm_map(
        4096,
        shinu_userland::VM_READ | shinu_userland::VM_WRITE,
    ) {
        Ok(base) => base,
        Err(_) => return false,
    };
    unsafe { parent.as_ptr().write_volatile(0x11); }
    let mut expected_address = [0u8; 21];
    write_pid_argument(parent.as_ptr() as u64, &mut expected_address);
    let isolation_arguments = [
        b"test.elf\0".as_ptr(),
        b"vm-isolation-child\0".as_ptr(),
        expected_address.as_ptr(),
    ];
    for _ in 0..4 {
        let child_pid = shinu_userland::spawn(b"/bin/test.elf", &isolation_arguments);
        if child_pid <= 0 {
            return false;
        }
        let mut child_status = -1i64;
        if shinu_userland::wait(child_pid as u64, &mut child_status) != 0
            || child_status != 0
            || unsafe { parent.as_ptr().read_volatile() != 0x11 }
        {
            return false;
        }
    }
    if shinu_userland::vm_unmap(parent, 4096) != Ok(()) {
        return false;
    }

    let _ = write_all(STDOUT, b"SHINU_VM_STEP_05\n");
    let readonly_arguments = [b"test.elf\0".as_ptr(), b"vm-readonly-fault\0".as_ptr()];
    let readonly_pid = shinu_userland::spawn(b"/bin/test.elf", &readonly_arguments);
    if readonly_pid <= 0 {
        return false;
    }
    let mut readonly_status = 0i64;
    if shinu_userland::wait(readonly_pid as u64, &mut readonly_status) != 0
        || readonly_status != -15
    {
        return false;
    }

    let _ = write_all(STDOUT, b"SHINU_VM_STEP_06\n");
    let nx_arguments = [b"test.elf\0".as_ptr(), b"vm-nx-fault\0".as_ptr()];
    let nx_pid = shinu_userland::spawn(b"/bin/test.elf", &nx_arguments);
    if nx_pid <= 0 {
        return false;
    }
    let mut nx_status = 0i64;
    if shinu_userland::wait(nx_pid as u64, &mut nx_status) != 0 || nx_status != -15 {
        return false;
    }

    let _ = write_all(STDOUT, b"SHINU_VM_STEP_07\n");
    let aggregate_arguments = [
        b"test.elf\0".as_ptr(),
        b"vm-aggregate-parent\0".as_ptr(),
    ];
    let aggregate_pid = shinu_userland::spawn(b"/bin/test.elf", &aggregate_arguments);
    if aggregate_pid <= 0 {
        return false;
    }
    let mut aggregate_status = -1i64;
    shinu_userland::wait(aggregate_pid as u64, &mut aggregate_status) == 0
        && aggregate_status == 0
}

fn write_debug_i64(label: &[u8], value: i64) {
    let mut buffer = [0u8; 48];
    let mut length = 0usize;
    for byte in label {
        if length == buffer.len() { break; }
        buffer[length] = *byte;
        length += 1;
    }
    let mut magnitude = value.unsigned_abs();
    if value < 0 && length < buffer.len() {
        buffer[length] = b'-';
        length += 1;
    }
    let mut reverse = [0u8; 20];
    let mut digits = 0usize;
    loop {
        reverse[digits] = b'0' + (magnitude % 10) as u8;
        digits += 1;
        magnitude /= 10;
        if magnitude == 0 { break; }
    }
    for index in 0..digits {
        if length == buffer.len() { break; }
        buffer[length] = reverse[digits - index - 1];
        length += 1;
    }
    if length < buffer.len() {
        buffer[length] = b'\n';
        length += 1;
    }
    let _ = write_all(STDERR, &buffer[..length]);
}

fn write_pid_argument(process_id: u64, output: &mut [u8; 21]) {
    let mut value = process_id;
    let mut reverse = [0u8; 20];
    let mut length = 0usize;
    loop {
        reverse[length] = b'0' + (value % 10) as u8;
        length += 1;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    for index in 0..length {
        output[index] = reverse[length - index - 1];
    }
    output[length] = 0;
}

fn parse_pid_argument(pointer: *const u8) -> Option<u64> {
    if pointer.is_null() {
        return None;
    }
    let mut value = 0u64;
    for index in 0..20usize {
        let byte = unsafe { pointer.add(index).read() };
        if byte == 0 {
            return (index != 0).then_some(value);
        }
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add((byte - b'0') as u64)?;
    }
    None
}

fn ipc_hold_process(parent_pid: u64, main_pid: u64) -> i64 {
    if shinu_userland::ipc_allow(main_pid) != 0
        || shinu_userland::ipc_send(parent_pid, b"hold-ready") != 10 {
        return 109;
    }
    let mut message = [0u8; 16];
    let mut sender = 0u64;
    let length = shinu_userland::ipc_receive(&mut message, Some(&mut sender), 0);
    if length != 7 || sender != main_pid || &message[..7] != b"release" {
        return 110;
    }
    0
}

fn ipc_slot_owner_process(main_pid: u64) -> i64 {
    if shinu_userland::ipc_allow(main_pid) != 0
        || shinu_userland::ipc_send(main_pid, b"slot-ready") != 10 {
        return 169;
    }
    0
}

fn ipc_deny_parent_process(main_pid: u64, revoke_first: bool) -> i64 {
    if revoke_first
        && (shinu_userland::ipc_allow(main_pid) != 0
            || shinu_userland::ipc_deny(main_pid) != 0) {
        return 167;
    }
    let parent_pid = shinu_userland::getpid();
    if parent_pid <= 0 {
        return 157;
    }
    let mut parent_argument = [0u8; 21];
    let mut main_argument = [0u8; 21];
    write_pid_argument(parent_pid as u64, &mut parent_argument);
    write_pid_argument(main_pid, &mut main_argument);
    let helper_arguments = [
        b"test.elf\0".as_ptr(),
        b"ipc-deny-helper\0".as_ptr(),
        parent_argument.as_ptr(),
        main_argument.as_ptr(),
    ];
    let helper_pid = shinu_userland::spawn(b"/bin/test.elf", &helper_arguments);
    if helper_pid <= 0 {
        return 158;
    }
    let mut helper_ready = [0u8; 19];
    let mut sender = 0u64;
    if shinu_userland::ipc_receive(&mut helper_ready, Some(&mut sender), 0) != 19
        || &helper_ready != b"helper-parent-ready"
        || sender != helper_pid as u64 {
        return 159;
    }
    if shinu_userland::ipc_send(main_pid, &(helper_pid as u64).to_le_bytes()) != 8 {
        return 160;
    }

    let mut finished = [0u8; 8];
    if shinu_userland::ipc_receive(&mut finished, Some(&mut sender), 0) != 6
        || &finished[..6] != b"finish"
        || sender != helper_pid as u64 {
        return 160;
    }
    let mut helper_status = -1i64;
    if shinu_userland::wait(helper_pid as u64, &mut helper_status) != 0
        || helper_status != 0 {
        return 161;
    }
    0
}

fn ipc_deny_helper_process(parent_pid: u64, main_pid: u64) -> i64 {
    if shinu_userland::ipc_allow(main_pid) != 0 {
        return 162;
    }
    if shinu_userland::ipc_send(parent_pid, b"helper-parent-ready") != 19 {
        return 163;
    }
    let mut command = [0u8; 16];
    let mut sender = 0u64;
    if shinu_userland::ipc_receive(&mut command, Some(&mut sender), 0) != 5
        || sender != main_pid
        || &command[..5] != b"start" {
        return 164;
    }
    if shinu_userland::ipc_send(main_pid, b"helper-ready") != 12 {
        return 165;
    }
    if shinu_userland::ipc_receive(&mut command, Some(&mut sender), 0) != 7
        || sender != main_pid
        || &command[..7] != b"release" {
        return 166;
    }
    if shinu_userland::ipc_send(parent_pid, b"finish") != 6 {
        return 167;
    }
    0
}

fn run_ipc_denied_sender_self_test(
    main_argument: &[u8; 21],
    mode: &[u8],
) -> bool {
    let arguments = [
        b"test.elf\0".as_ptr(),
        mode.as_ptr(),
        main_argument.as_ptr(),
    ];
    let denied_pid = shinu_userland::spawn(b"/bin/test.elf", &arguments);
    if denied_pid <= 0 {
        return false;
    }

    let mut helper_pid_bytes = [0u8; 8];
    let mut sender = 0u64;
    if shinu_userland::ipc_receive(
        &mut helper_pid_bytes,
        Some(&mut sender),
        0,
    ) != 8 {
        return false;
    }
    let helper_pid = u64::from_le_bytes(helper_pid_bytes);
    if helper_pid == 0
        || sender != denied_pid as u64
        || shinu_userland::ipc_allow(helper_pid) != 0
        || shinu_userland::ipc_send(helper_pid, b"start") != 5
    {
        return false;
    }

    let mut helper_ready = [0u8; 12];
    if shinu_userland::ipc_receive(&mut helper_ready, Some(&mut sender), 0) != 12
        || &helper_ready != b"helper-ready"
        || sender != helper_pid
        || shinu_userland::ipc_send(denied_pid as u64, b"blocked") != -13
        || shinu_userland::ipc_send(helper_pid, b"release") != 7
    {
        return false;
    }

    let mut denied_status = -1i64;
    shinu_userland::wait(denied_pid as u64, &mut denied_status) == 0
        && denied_status == 0
}

fn ipc_sender_process(parent_pid: u64) -> i64 {
    let mut empty = [0u8; 8];
    if shinu_userland::ipc_receive(
        &mut empty,
        None,
        shinu_userland::IPC_RECEIVE_NONBLOCK,
    ) != -11
    {
        return 120;
    }
    if shinu_userland::ipc_send(parent_pid, b"sender-exited") != 13 {
        return 121;
    }
    0
}

fn ipc_server_process(parent_pid: u64) -> i64 {
    if shinu_userland::ipc_allow(parent_pid) != 0 {
        return 126;
    }
    let mut scratch = [0u8; 8];
    if shinu_userland::ipc_receive(
        &mut scratch,
        None,
        shinu_userland::IPC_RECEIVE_NONBLOCK,
    ) != -11
    {
        return 111;
    }

    let mut parent_argument = [0u8; 21];
    write_pid_argument(parent_pid, &mut parent_argument);
    let server_pid = shinu_userland::getpid();
    if server_pid <= 0 {
        return 127;
    }
    let mut server_argument = [0u8; 21];
    write_pid_argument(server_pid as u64, &mut server_argument);
    let hold_arguments = [
        b"test.elf\0".as_ptr(),
        b"ipc-hold\0".as_ptr(),
        server_argument.as_ptr(),
        parent_argument.as_ptr(),
    ];
    let hold_pid = shinu_userland::spawn(b"/bin/test.elf", &hold_arguments);
    if hold_pid <= 0 {
        return 112;
    }

    let mut hold_ready = [0u8; 10];
    let mut hold_sender = 0u64;
    if shinu_userland::ipc_receive(&mut hold_ready, Some(&mut hold_sender), 0) != 10
        || &hold_ready != b"hold-ready"
        || hold_sender != hold_pid as u64 {
        return 128;
    }

    let ready = (hold_pid as u64).to_le_bytes();
    if shinu_userland::ipc_send(parent_pid, &ready) != ready.len() as i64 {
        return 113;
    }

    let mut child_status = -1i64;
    if shinu_userland::wait(hold_pid as u64, &mut child_status) != 0 || child_status != 0 {
        return 114;
    }

    let mut expected = [0u8; 1];
    let mut sender = 0u64;
    for index in 0..shinu_userland::MAX_IPC_MESSAGES as u8 {
        let received = shinu_userland::ipc_receive(&mut expected, Some(&mut sender), 0);
        if received != 1 || expected[0] != index || sender != parent_pid {
            return 115;
        }
    }

    if shinu_userland::ipc_send(parent_pid, b"queue-ok") != 8 {
        return 116;
    }
    0
}

fn ipc_tty_waiter_process(parent_pid: u64) -> i64 {
    if shinu_userland::ipc_send(parent_pid, b"tty-ready") != 9 {
        return 123;
    }
    let mut line = [0u8; 2];
    let length = shinu_userland::read(0, &mut line);
    if length != 2 || line != *b"x\n" {
        return 124;
    }
    0
}

fn run_ipc_slot_reuse_self_test(main_argument: &[u8; 21]) -> bool {
    let owner_arguments = [
        b"test.elf\0".as_ptr(),
        b"ipc-slot-owner\0".as_ptr(),
        main_argument.as_ptr(),
    ];
    let owner_pid = shinu_userland::spawn(b"/bin/test.elf", &owner_arguments);
    if owner_pid <= 0 {
        return false;
    }
    let mut ready = [0u8; 10];
    let mut sender = 0u64;
    if shinu_userland::ipc_receive(&mut ready, Some(&mut sender), 0) != 10
        || &ready != b"slot-ready"
        || sender != owner_pid as u64 {
        return false;
    }
    let mut status = -1i64;
    if shinu_userland::wait(owner_pid as u64, &mut status) != 0 || status != 0 {
        return false;
    }

    // The next child should reuse the released task slot, but must not inherit
    // the previous receiver's permission to accept messages from this parent.
    run_ipc_denied_sender_self_test(main_argument, b"ipc-deny-parent\0")
}

fn run_ipc_message_self_test(parent_pid: u64, parent_argument: &[u8; 21]) -> bool {
    if !run_ipc_slot_reuse_self_test(parent_argument) {
        return false;
    }
    if !run_ipc_denied_sender_self_test(parent_argument, b"ipc-revoke-parent\0") {
        return false;
    }
    let server_arguments = [
        b"test.elf\0".as_ptr(),
        b"ipc-server\0".as_ptr(),
        parent_argument.as_ptr(),
    ];
    let server_pid = shinu_userland::spawn(b"/bin/test.elf", &server_arguments);
    if server_pid <= 0 {
        return false;
    }
    if shinu_userland::ipc_allow(0) != -22
        || shinu_userland::ipc_allow(parent_pid) != -22
        || shinu_userland::ipc_allow(u64::MAX) != -22
        || shinu_userland::ipc_allow(i64::MAX as u64) != -3
        || shinu_userland::ipc_deny(0) != -22
        || shinu_userland::ipc_deny(parent_pid) != -22
        || shinu_userland::ipc_deny(u64::MAX) != -22
        || shinu_userland::ipc_deny(i64::MAX as u64) != 0 {
        return false;
    }

    let mut ready = [0u8; 8];
    let mut sender = 0u64;
    let ready_address = ready.as_mut_ptr() as u64;
    if raw_syscall4(20, 0x0000_7FFF_FFFF_EFFF, 2, 0, 1) != -14
        || raw_syscall4(20, 0x1000, 8, 0, 1) != -14
        || raw_syscall4(20, 0xFFFF_8000_0000_0000, 8, 0, 1) != -14
        || raw_syscall4(20, u64::MAX - 1, 4, 0, 1) != -14
        || raw_syscall4(20, ready_address, 8, 0, 2) != -22
        || raw_syscall4(20, ready_address, 0, 0, 1) != -22
        || raw_syscall4(20, ready_address, 65, 0, 1) != -22
    {
        return false;
    }

    let mut too_small = [0u8; 1];
    if shinu_userland::ipc_receive(&mut too_small, None, 0) != -90 {
        return false;
    }
    if raw_syscall4(20, ready_address, 8, 0x1000, 0) != -14 {
        return false;
    }
    if shinu_userland::ipc_receive(&mut ready, Some(&mut sender), 0) != 8
        || sender != server_pid as u64
    {
        return false;
    }
    let hold_pid = u64::from_le_bytes(ready);
    if hold_pid == 0 || hold_pid == server_pid as u64
        || shinu_userland::ipc_allow(server_pid as u64) != 0 {
        return false;
    }
    if shinu_userland::ipc_receive(
        &mut ready,
        None,
        shinu_userland::IPC_RECEIVE_NONBLOCK,
    ) != -11
    {
        return false;
    }

    if raw_syscall4(19, server_pid as u64, 0x1000, 1, 0) != -14
        || raw_syscall4(19, server_pid as u64, 0x0000_7FFF_FFFF_EFFF, 2, 0) != -14
        || raw_syscall4(19, server_pid as u64, 0xFFFF_8000_0000_0000, 1, 0) != -14
        || raw_syscall4(19, server_pid as u64, u64::MAX - 1, 4, 0) != -14
        || raw_syscall4(19, server_pid as u64, 0, 1, 0) != -14
        || shinu_userland::ipc_send(u64::MAX, b"x") != -3
        || shinu_userland::ipc_send(server_pid as u64, &[]) != -22
        || shinu_userland::ipc_send(server_pid as u64, &[0; 65]) != -22
    {
        return false;
    }

    for index in 0..shinu_userland::MAX_IPC_MESSAGES as u8 {
        if shinu_userland::ipc_send(server_pid as u64, &[index]) != 1 {
        return false;
        }
    }
    if shinu_userland::ipc_send(server_pid as u64, b"overflow") != -11 {
        return false;
    }
    if shinu_userland::ipc_send(hold_pid, b"release") != 7 {
        return false;
    }

    let mut response = [0u8; 8];
    if shinu_userland::ipc_receive(&mut response, Some(&mut sender), 0) != 8
        || &response != b"queue-ok"
        || sender != server_pid as u64
    {
        return false;
    }
    if shinu_userland::ipc_receive(
        &mut response,
        None,
        shinu_userland::IPC_RECEIVE_NONBLOCK,
    ) != -11
    {
        return false;
    }

    let mut server_status = -1i64;
    if shinu_userland::wait(server_pid as u64, &mut server_status) != 0 || server_status != 0 {
        return false;
    }
    if shinu_userland::ipc_deny(server_pid as u64) != 0
        || shinu_userland::ipc_deny(server_pid as u64) != 0
        || shinu_userland::ipc_send(server_pid as u64, b"x") != -3
        || shinu_userland::ipc_send(hold_pid, b"x") != -3
    {
        return false;
    }

    let sender_arguments = [
        b"test.elf\0".as_ptr(),
        b"ipc-sender\0".as_ptr(),
        parent_argument.as_ptr(),
    ];
    let sender_pid = shinu_userland::spawn(b"/bin/test.elf", &sender_arguments);
    if sender_pid <= 0 {
        return false;
    }
    let mut sender_status = -1i64;
    if shinu_userland::wait(sender_pid as u64, &mut sender_status) != 0 || sender_status != 0 {
        return false;
    }
    let mut exited_sender_message = [0u8; 13];
    if shinu_userland::ipc_receive(&mut exited_sender_message, Some(&mut sender), 0) != 13
        || &exited_sender_message != b"sender-exited"
        || sender != sender_pid as u64
        || shinu_userland::ipc_send(sender_pid as u64, b"x") != -3
        || shinu_userland::ipc_allow(sender_pid as u64) != -3
        || shinu_userland::ipc_deny(sender_pid as u64) != 0
    {
        return false;
    }
    true
}

fn run_ipc_self_test() -> bool {
    let parent_pid = shinu_userland::getpid();
    if parent_pid <= 0 {
        return false;
    }
    let mut parent_argument = [0u8; 21];
    write_pid_argument(parent_pid as u64, &mut parent_argument);

    let tty_arguments = [
        b"test.elf\0".as_ptr(),
        b"ipc-tty\0".as_ptr(),
        parent_argument.as_ptr(),
    ];
    let tty_pid = shinu_userland::spawn(b"/bin/test.elf", &tty_arguments);
    if tty_pid <= 0 {
        return false;
    }
    let mut tty_ready = [0u8; 9];
    let mut tty_sender = 0u64;
    if shinu_userland::ipc_receive(&mut tty_ready, Some(&mut tty_sender), 0) != 9
        || &tty_ready != b"tty-ready"
        || tty_sender != tty_pid as u64
    {
        return false;
    }
    let _ = write_all(STDOUT, b"SHINU_IPC_TTY_WAITER_READY\n");

    let ipc_passed = run_ipc_message_self_test(parent_pid as u64, &parent_argument);
    let _ = write_all(STDOUT, b"SHINU_IPC_TTY_RELEASE\n");
    let mut tty_status = -1i64;
    let tty_passed =
        shinu_userland::wait(tty_pid as u64, &mut tty_status) == 0 && tty_status == 0;
    ipc_passed && tty_passed
}

const MAX_SMP_WORKERS: usize = 3;

#[repr(C, align(8))]
struct SmpConcurrencyState {
    worker_count: AtomicU64,
    started: AtomicU64,
    finished: AtomicU64,
    revoke_requested: AtomicU64,
    revoke_complete: AtomicU64,
    syscall_started: AtomicU64,
    cpu_ids: [AtomicU64; MAX_SMP_WORKERS],
}

impl SmpConcurrencyState {
    const fn new() -> Self {
        Self {
            worker_count: AtomicU64::new(0),
            started: AtomicU64::new(0),
            finished: AtomicU64::new(0),
            revoke_requested: AtomicU64::new(0),
            revoke_complete: AtomicU64::new(0),
            syscall_started: AtomicU64::new(0),
            cpu_ids: [
                AtomicU64::new(u64::MAX),
                AtomicU64::new(u64::MAX),
                AtomicU64::new(u64::MAX),
            ],
        }
    }
}

fn abort_smp_workers(worker_pids: &[i64; MAX_SMP_WORKERS], count: usize) {
    let abort = 0u64.to_le_bytes();
    for &pid in worker_pids.iter().take(count) {
        if pid > 0 {
            let _ = shinu_userland::ipc_send(pid as u64, &abort);
        }
    }
    for &pid in worker_pids.iter().take(count) {
        if pid > 0 {
            let mut status = -1i64;
            let _ = shinu_userland::wait(pid as u64, &mut status);
        }
    }
}

fn smp_concurrency_worker(parent_pid: u64, index: u64) -> i64 {
    if index >= MAX_SMP_WORKERS as u64 || shinu_userland::ipc_allow(parent_pid) != 0 {
        return 220;
    }
    let ready = [b'R', index as u8];
    if shinu_userland::ipc_send(parent_pid, &ready) != ready.len() as i64 {
        return 221;
    }

    let mut handle_message = [0u8; 8];
    let mut sender = 0u64;
    if shinu_userland::ipc_receive(
        &mut handle_message,
        Some(&mut sender),
        0,
    ) != handle_message.len() as i64
        || sender != parent_pid
    {
        return 222;
    }
    let handle = u64::from_le_bytes(handle_message);
    if handle == 0 {
        return 223;
    }

    let mut base = 0u64;
    let mut mapped_size = 0u64;
    if shinu_userland::shm_map(handle, &mut base, &mut mapped_size) != 0
        || mapped_size < core::mem::size_of::<SmpConcurrencyState>() as u64
    {
        return 224;
    }
    let shared = unsafe { &*(base as *const SmpConcurrencyState) };
    let worker_count = usize::try_from(shared.worker_count.load(Ordering::Acquire)).unwrap_or(0);
    if worker_count < 2
        || worker_count > MAX_SMP_WORKERS
        || index as usize >= worker_count
    {
        return 225;
    }
    let cpu_id = shinu_userland::current_cpu_id();
    if cpu_id < 0 {
        return 226;
    }
    let bit = 1u64 << index;
    let required_mask = (1u64 << worker_count) - 1;
    shared.cpu_ids[index as usize].store(cpu_id as u64, Ordering::Release);
    shared.started.fetch_or(bit, Ordering::AcqRel);

    let mut spins = 0u64;
    while shared.started.load(Ordering::Acquire) & required_mask != required_mask {
        spins = spins.wrapping_add(1);
        if spins >= 100_000_000 {
            return 227;
        }
        core::hint::spin_loop();
    }

    let mut checksum = 0u64;
    for value in 0..2_000_000u64 {
        checksum = checksum.wrapping_add(value.wrapping_mul(index + 1));
    }
    black_box(checksum);
    if shinu_userland::current_cpu_id() != cpu_id {
        return 228;
    }

    shared.finished.fetch_or(bit, Ordering::Release);
    let pipe_message = [b'W', index as u8];
    if shinu_userland::write(1, &pipe_message) != pipe_message.len() as i64 {
        return 229;
    }

    let mut revoke_wait_spins = 0u64;
    while shared.revoke_requested.load(Ordering::Acquire) == 0 {
        revoke_wait_spins = revoke_wait_spins.wrapping_add(1);
        if revoke_wait_spins >= 100_000_000 {
            return 230;
        }
        core::hint::spin_loop();
    }

    // Repeated syscall entry deliberately contends on the global kernel lock
    // while the parent revokes this mapping. The syscall wait path must still
    // service the remote TLB IPI without acquiring that lock.
    shared.syscall_started.fetch_or(bit, Ordering::Release);
    let mut syscall_wait_spins = 0u64;
    while shared.revoke_complete.load(Ordering::Acquire) == 0 {
        if shinu_userland::getpid() <= 0 {
            return 232;
        }
        syscall_wait_spins = syscall_wait_spins.wrapping_add(1);
        if syscall_wait_spins >= 100_000_000 {
            return 230;
        }
        core::hint::spin_loop();
    }
    // Keep touching the mapped page after the revocation handshake. Without
    // a serviced remote TLB IPI, stale translations remain usable and this
    // bounded loop completes instead of hanging the QEMU test forever.
    for _ in 0..20_000_000 {
        black_box(unsafe { core::ptr::read_volatile(base as *const u8) });
    }
    231
}

fn run_smp_ring3_concurrency_self_test(require_full_cpu_coverage: bool) -> bool {
    let online_cpus = shinu_userland::smp_online_cpu_count();
    let online_cpu_mask = shinu_userland::smp_online_cpu_mask();
    if online_cpus < 2 {
        let _ = write_all(STDOUT, b"SHINU_SMP_RING3_CONCURRENCY_SKIPPED\n");
        return true;
    }

    if online_cpu_mask.count_ones() as usize != online_cpus {
        return false;
    }

    // Four kernel task slots (the bootstrap/recovery context, two scheduler
    // workers, and the BSP firmware worker) remain BSP-only. The user shell,
    // test process, and up to three workers fit the fixed nine-slot task table.
    let worker_count = online_cpus.saturating_sub(1).max(2).min(MAX_SMP_WORKERS);
    let required_mask = (1u64 << worker_count) - 1;
    let parent_pid = shinu_userland::getpid();
    if parent_pid <= 0 {
        return false;
    }
    let creator_handle = shinu_userland::shm_create(4096);
    if creator_handle <= 0 {
        return false;
    }
    let mut base = 0u64;
    let mut mapped_size = 0u64;
    if shinu_userland::shm_map(creator_handle as u64, &mut base, &mut mapped_size) != 0
        || mapped_size < core::mem::size_of::<SmpConcurrencyState>() as u64
    {
        let _ = shinu_userland::shm_close(creator_handle as u64);
        return false;
    }
    unsafe {
        (base as *mut SmpConcurrencyState).write(SmpConcurrencyState::new());
    }
    let shared = unsafe { &*(base as *const SmpConcurrencyState) };
    shared.worker_count.store(worker_count as u64, Ordering::Release);

    let (pipe_read, pipe_write) = match shinu_userland::pipe_create() {
        Ok(descriptors) => descriptors,
        Err(_) => {
            let _ = shinu_userland::shm_unmap(creator_handle as u64);
            let _ = shinu_userland::shm_close(creator_handle as u64);
            return false;
        }
    };

    let mut parent_argument = [0u8; 21];
    write_pid_argument(parent_pid as u64, &mut parent_argument);
    let worker_index_arguments = [b"0\0".as_ptr(), b"1\0".as_ptr(), b"2\0".as_ptr()];
    let mut worker_pids = [0i64; MAX_SMP_WORKERS];

    // Wait for each child to authorize the parent before creating the next one.
    // Waiting children still count as assigned load, which gives deterministic
    // round-robin placement across every scheduler-online CPU.
    for index in 0..worker_count {
        let arguments = [
            b"test.elf\0".as_ptr(),
            b"smp-worker\0".as_ptr(),
            parent_argument.as_ptr(),
            worker_index_arguments[index],
        ];
        let pid = shinu_userland::spawn_with_stdio(
            b"/bin/test.elf",
            &arguments,
            None,
            Some(pipe_write),
        );
        if pid <= 0 {
            abort_smp_workers(&worker_pids, index);
            let _ = shinu_userland::close(pipe_read);
            let _ = shinu_userland::close(pipe_write);
            let _ = shinu_userland::shm_unmap(creator_handle as u64);
            let _ = shinu_userland::shm_close(creator_handle as u64);
            return false;
        }
        worker_pids[index] = pid;

        let mut ready = [0u8; 2];
        let mut sender = 0u64;
        if shinu_userland::ipc_receive(&mut ready, Some(&mut sender), 0) != 2
            || ready != [b'R', index as u8]
            || sender != pid as u64
        {
            abort_smp_workers(&worker_pids, index + 1);
            let _ = shinu_userland::close(pipe_read);
            let _ = shinu_userland::close(pipe_write);
            let _ = shinu_userland::shm_unmap(creator_handle as u64);
            let _ = shinu_userland::shm_close(creator_handle as u64);
            return false;
        }
    }

    let parent_write_closed = shinu_userland::close(pipe_write) == 0;
    let rights = shinu_userland::SHM_RIGHT_READ | shinu_userland::SHM_RIGHT_WRITE;
    let mut grants_sent = 0usize;
    for index in 0..worker_count {
        let handle = shinu_userland::shm_grant(
            worker_pids[index] as u64,
            creator_handle as u64,
            rights,
        );
        if handle <= 0 {
            break;
        }
        let message = (handle as u64).to_le_bytes();
        if shinu_userland::ipc_send(worker_pids[index] as u64, &message)
            != message.len() as i64
        {
            break;
        }
        grants_sent += 1;
    }
    if grants_sent == worker_count {
        let _ = write_all(STDOUT, b"SHINU_SMP_RING3_IPC_OK\n");
    } else {
        let abort = 0u64.to_le_bytes();
        for &pid in worker_pids.iter().take(worker_count) {
            let _ = shinu_userland::ipc_send(pid as u64, &abort);
        }
    }

    let pipe_length = worker_count * 2;
    let mut pipe_output = [0u8; MAX_SMP_WORKERS * 2];
    let mut pipe_offset = 0usize;
    while pipe_offset < pipe_length {
        let read = shinu_userland::read(pipe_read, &mut pipe_output[pipe_offset..pipe_length]);
        if read <= 0 {
            break;
        }
        pipe_offset += read as usize;
    }
    let pipe_read_closed = shinu_userland::close(pipe_read) == 0;

    let mut finish_wait_spins = 0u64;
    while shared.finished.load(Ordering::Acquire) & required_mask != required_mask {
        finish_wait_spins = finish_wait_spins.wrapping_add(1);
        if finish_wait_spins >= 100_000_000 {
            break;
        }
        core::hint::spin_loop();
    }
    let workers_finished_before_revoke =
        shared.finished.load(Ordering::Acquire) & required_mask == required_mask;

    let parent_cpu = shinu_userland::current_cpu_id();
    let remote_worker_index = (0..worker_count).find(|&index| {
        parent_cpu < 0
            || shared.cpu_ids[index].load(Ordering::Acquire) != parent_cpu as u64
    });
    let remote_worker_bit = remote_worker_index.map_or(0, |index| 1u64 << index);
    shared.revoke_requested.store(1, Ordering::Release);
    let mut syscall_start_spins = 0u64;
    while remote_worker_bit != 0
        && shared.syscall_started.load(Ordering::Acquire) & remote_worker_bit == 0
    {
        syscall_start_spins = syscall_start_spins.wrapping_add(1);
        if syscall_start_spins >= 100_000_000 {
            break;
        }
        core::hint::spin_loop();
    }
    let remote_syscall_started = remote_worker_bit != 0
        && shared.syscall_started.load(Ordering::Acquire) & remote_worker_bit != 0;
    let revoked_handles = shinu_userland::shm_revoke(creator_handle as u64);
    shared.revoke_complete.store(1, Ordering::Release);

    let mut worker_statuses = [-1i64; MAX_SMP_WORKERS];
    let mut waited_mask = 0u64;
    for index in 0..worker_count {
        if shinu_userland::wait(worker_pids[index] as u64, &mut worker_statuses[index]) == 0 {
            waited_mask |= 1u64 << index;
        }
    }

    let exit_worker_arguments = [
        b"test.elf\0".as_ptr(),
        b"ipc-exit-worker\0".as_ptr(),
        parent_argument.as_ptr(),
    ];
    let exit_worker = shinu_userland::spawn(b"/bin/test.elf", &exit_worker_arguments);
    let mut ready_message = [0u8; 1];
    let mut ready_sender = 0u64;
    let ready_received = exit_worker > 0
        && shinu_userland::ipc_receive(
            &mut ready_message,
            Some(&mut ready_sender),
            0,
        ) == 1
        && ready_message[0] == b'E'
        && ready_sender == exit_worker as u64;
    let mut unexpected_message = [0u8; 1];
    let mut unexpected_sender = 0u64;
    let receive_after_sender_exit = if ready_received {
        shinu_userland::ipc_receive(
            &mut unexpected_message,
            Some(&mut unexpected_sender),
            0,
        )
    } else {
        0
    };
    let mut exit_worker_status = -1i64;
    let waited_exit_worker = exit_worker > 0
        && shinu_userland::wait(exit_worker as u64, &mut exit_worker_status) == 0;
    let ipc_sender_exit_passed = ready_received
        && receive_after_sender_exit == -3
        && waited_exit_worker
        && exit_worker_status == 0;
    if ipc_sender_exit_passed {
        let _ = write_all(STDOUT, b"SHINU_SMP_IPC_SENDER_EXIT_OK\n");
    }

    let started = shared.started.load(Ordering::Acquire);
    let finished = shared.finished.load(Ordering::Acquire);
    let mut worker_cpu_mask = 0u64;
    let mut worker_cpu_ids_valid = true;
    let mut worker_cpus_unique = true;
    for index in 0..worker_count {
        let cpu = shared.cpu_ids[index].load(Ordering::Acquire);
        if cpu == u64::MAX || cpu >= 64 || online_cpu_mask & (1u64 << cpu) == 0 {
            worker_cpu_ids_valid = false;
            continue;
        }
        let bit = 1u64 << cpu;
        if worker_cpu_mask & bit != 0 {
            worker_cpus_unique = false;
        }
        worker_cpu_mask |= bit;
    }
    let parent_cpu_valid = parent_cpu >= 0
        && parent_cpu < 64
        && online_cpu_mask & (1u64 << parent_cpu as u64) != 0;
    let covered_cpus = if parent_cpu_valid {
        worker_cpu_mask | (1u64 << parent_cpu as u64)
    } else {
        worker_cpu_mask
    };
    let expected_cpu_mask = online_cpu_mask;
    // The first pass proves placement across every online CPU. Repeated passes
    // retain the cross-CPU requirement without assuming the scheduler will
    // repack every worker onto a distinct CPU after the previous tasks exit.
    let cpu_coverage_valid = worker_cpu_ids_valid
        && parent_cpu_valid
        && if require_full_cpu_coverage {
            worker_cpus_unique && covered_cpus == expected_cpu_mask
        } else {
            remote_worker_index.is_some() && covered_cpus.count_ones() >= 2
        };

    let mut pipe_mask = 0u64;
    let mut pipe_messages_valid = pipe_offset == pipe_length;
    for message in pipe_output[..pipe_offset].chunks_exact(2) {
        if message[0] != b'W' || message[1] as usize >= worker_count {
            pipe_messages_valid = false;
            continue;
        }
        let bit = 1u64 << message[1];
        if pipe_mask & bit != 0 {
            pipe_messages_valid = false;
        }
        pipe_mask |= bit;
    }
    pipe_messages_valid &= pipe_mask == required_mask;

    let unmap_result = shinu_userland::shm_unmap(creator_handle as u64);
    let close_result = shinu_userland::shm_close(creator_handle as u64);
    let worker_statuses_valid = worker_statuses
        .iter()
        .take(worker_count)
        .all(|&status| status == -15);
    if !parent_write_closed { let _ = write_all(STDERR, b"SHINU_SMP_DIAG_PARENT_PIPE_CLOSE_FAILED\n"); }
    if !pipe_read_closed { let _ = write_all(STDERR, b"SHINU_SMP_DIAG_READER_PIPE_CLOSE_FAILED\n"); }
    if grants_sent != worker_count { let _ = write_all(STDERR, b"SHINU_SMP_DIAG_HANDLE_GRANTS_FAILED\n"); }
    if !pipe_messages_valid { let _ = write_all(STDERR, b"SHINU_SMP_DIAG_PIPE_MESSAGES_FAILED\n"); }
    if waited_mask != required_mask { let _ = write_all(STDERR, b"SHINU_SMP_DIAG_CHILD_WAIT_FAILED\n"); }
    if !worker_statuses_valid { let _ = write_all(STDERR, b"SHINU_SMP_DIAG_CHILD_STATUS_FAILED\n"); }
    for index in 0..worker_count {
        write_debug_i64(b"SHINU_SMP_DIAG_CHILD_STATUS_", worker_statuses[index]);
    }
    write_debug_i64(b"SHINU_SMP_DIAG_REVOKED_HANDLES_", revoked_handles);
    if !ipc_sender_exit_passed { let _ = write_all(STDERR, b"SHINU_SMP_DIAG_IPC_EXIT_FAILED\n"); }
    if started != required_mask { let _ = write_all(STDERR, b"SHINU_SMP_DIAG_WORKERS_NOT_STARTED\n"); }
    if finished != required_mask { let _ = write_all(STDERR, b"SHINU_SMP_DIAG_WORKERS_NOT_FINISHED\n"); }
    if !workers_finished_before_revoke { let _ = write_all(STDERR, b"SHINU_SMP_DIAG_WORKERS_FINISH_TIMEOUT\n"); }
    if !cpu_coverage_valid { let _ = write_all(STDERR, b"SHINU_SMP_DIAG_CPU_COVERAGE_FAILED\n"); }
    if !remote_syscall_started { let _ = write_all(STDERR, b"SHINU_SMP_DIAG_REMOTE_SYSCALL_NOT_STARTED\n"); }
    if revoked_handles != worker_count as i64 { let _ = write_all(STDERR, b"SHINU_SMP_DIAG_REVOKED_HANDLE_COUNT_FAILED\n"); }
    if unmap_result != 0 { let _ = write_all(STDERR, b"SHINU_SMP_DIAG_PARENT_UNMAP_FAILED\n"); }
    if close_result != 0 { let _ = write_all(STDERR, b"SHINU_SMP_DIAG_PARENT_CLOSE_FAILED\n"); }

    let passed = parent_write_closed
        && pipe_read_closed
        && grants_sent == worker_count
        && pipe_messages_valid
        && waited_mask == required_mask
        && worker_statuses_valid
        && ipc_sender_exit_passed
        && started == required_mask
        && finished == required_mask
        && workers_finished_before_revoke
        && cpu_coverage_valid
        && remote_syscall_started
        && revoked_handles == worker_count as i64
        && unmap_result == 0
        && close_result == 0;
    if passed {
        let _ = write_all(STDOUT, b"SHINU_SMP_RING3_PIPE_OK\n");
        let _ = write_all(STDOUT, b"SHINU_SMP_RING3_SHARED_MEMORY_OK\n");
        let _ = write_all(STDOUT, b"SHINU_SMP_RING3_TLB_SHOOTDOWN_OK\n");
        let _ = write_all(STDOUT, b"SHINU_SMP_RING3_SYSCALL_IPI_FORWARD_PROGRESS_OK\n");
        let _ = write_all(STDOUT, b"SHINU_SMP_RING3_CPU_COVERAGE_OK\n");
        let _ = write_all(STDOUT, b"SHINU_SMP_RING3_WORKERS_OK\n");
        let _ = write_all(STDOUT, b"SHINU_SMP_RING3_CONCURRENCY_OK\n");
    }
    passed
}

const SHM_TEST_SIZE: usize = 2 * 1024 * 1024 + 1;
const SHM_TEST_MAPPED_SIZE: u64 = 2 * 1024 * 1024 + 4096;

fn shared_memory_child(parent_pid: u64) -> i64 {
    if shinu_userland::ipc_allow(parent_pid) != 0
        || shinu_userland::ipc_send(parent_pid, b"shm-ready") != 9 {
        return 127;
    }
    let mut message = [0u8; 24];
    let mut sender = 0u64;
    if shinu_userland::ipc_receive(&mut message, Some(&mut sender), 0) != 24 || sender != parent_pid {
        return 130;
    }
    let writable_handle = u64::from_le_bytes(message[..8].try_into().unwrap());
    let readonly_handle = u64::from_le_bytes(message[8..16].try_into().unwrap());
    let creator_handle = u64::from_le_bytes(message[16..].try_into().unwrap());
    if writable_handle == 0 || readonly_handle == 0 || creator_handle == 0 {
        return 131;
    }

    let mut rejected_base = 0u64;
    let mut rejected_size = 0u64;
    if shinu_userland::shm_map(0, &mut rejected_base, &mut rejected_size) != -9
        || shinu_userland::shm_unmap(0) != -9
        || shinu_userland::shm_close(0) != -9
        || shinu_userland::shm_revoke(0) != -9
        || shinu_userland::shm_grant(parent_pid, 0, shinu_userland::SHM_RIGHT_READ) != -9
        || shinu_userland::shm_grant(0, writable_handle, shinu_userland::SHM_RIGHT_READ) != -3
        || shinu_userland::shm_grant(parent_pid, writable_handle, shinu_userland::SHM_RIGHT_WRITE) != -22
        || shinu_userland::shm_map(creator_handle, &mut rejected_base, &mut rejected_size) != -9
        || shinu_userland::shm_grant(parent_pid, readonly_handle, shinu_userland::SHM_RIGHT_READ) != -13 {
        return 132;
    }

    let mut writable_base = 0u64;
    let mut writable_size = 0u64;
    if shinu_userland::shm_map(writable_handle, &mut writable_base, &mut writable_size) != 0
        || writable_size != SHM_TEST_MAPPED_SIZE || writable_base == 0
        || writable_base & ((2 * 1024 * 1024) - 1) != 0 {
        return 133;
    }
    let initial = unsafe { core::slice::from_raw_parts(writable_base as *const u8, writable_size as usize) };
    if initial.iter().any(|byte| *byte != 0) {
        return 134;
    }
    let marker = b"shared-buffer-ok";
    unsafe { core::ptr::copy_nonoverlapping(marker.as_ptr(), writable_base as *mut u8, marker.len()); }

    let mut readonly_base = 0u64;
    let mut readonly_size = 0u64;
    if shinu_userland::shm_map(readonly_handle, &mut readonly_base, &mut readonly_size) != 0
        || readonly_size != SHM_TEST_MAPPED_SIZE || readonly_base == writable_base
        || readonly_base & ((2 * 1024 * 1024) - 1) != 0 {
        return 135;
    }
    if unsafe { core::slice::from_raw_parts(readonly_base as *const u8, marker.len()) } != marker {
        return 136;
    }

    let mut bases = [0u8; 16];
    bases[..8].copy_from_slice(&writable_base.to_le_bytes());
    bases[8..].copy_from_slice(&readonly_base.to_le_bytes());
    if shinu_userland::ipc_send(parent_pid, &bases) != 16 {
        return 137;
    }
    let mut command = [0u8; 16];
    if shinu_userland::ipc_receive(&mut command, Some(&mut sender), 0) != 8
        || sender != parent_pid || &command[..8] != b"write-ro" {
        return 138;
    }

    // The hardware must reject this write because the READ-only PTE has R/W clear.
    unsafe { (readonly_base as *mut u8).write_volatile(b'X'); }
    let _ = shinu_userland::ipc_send(parent_pid, b"readonly-write-was-allowed");
    139
}

fn shared_memory_revoke_child(parent_pid: u64) -> i64 {
    if shinu_userland::ipc_allow(parent_pid) != 0
        || shinu_userland::ipc_send(parent_pid, b"revoke-ready") != 12 {
        return 147;
    }
    let mut message = [0u8; 16];
    let mut sender = 0u64;
    if shinu_userland::ipc_receive(&mut message, Some(&mut sender), 0) != 16 || sender != parent_pid {
        return 140;
    }
    let handle = u64::from_le_bytes(message[..8].try_into().unwrap());
    let creator_handle = u64::from_le_bytes(message[8..].try_into().unwrap());
    let mut rejected_base = 0u64;
    let mut rejected_size = 0u64;
    if shinu_userland::shm_map(creator_handle, &mut rejected_base, &mut rejected_size) != -9 {
        return 141;
    }

    let mut base = 0u64;
    let mut size = 0u64;
    if shinu_userland::shm_map(handle, &mut base, &mut size) != 0 || size != SHM_TEST_MAPPED_SIZE {
        return 142;
    }
    unsafe { (base as *mut u8).write_volatile(b'R'); }
    if shinu_userland::ipc_send(parent_pid, &base.to_le_bytes()) != 8 {
        return 143;
    }

    // Keep using the mapping while the parent revokes it. On a different CPU,
    // the kernel must complete a remote TLB shootdown before returning.
    loop {
        unsafe { core::ptr::read_volatile(base as *const u8); }
        core::hint::spin_loop();
    }
}

#[cfg(feature = "qemu-self-test")]
fn tlb_ack_timeout_child(parent_pid: u64) -> i64 {
    if shinu_userland::ipc_allow(parent_pid) != 0
        || shinu_userland::ipc_send(parent_pid, b"tlb-ready") != 9 { return 246; }
    let mut message = [0u8; 8];
    let mut sender = 0u64;
    if shinu_userland::ipc_receive(&mut message, Some(&mut sender), 0) != 8
        || sender != parent_pid { return 247; }
    let handle = u64::from_le_bytes(message);
    let mut base = 0u64;
    let mut size = 0u64;
    if shinu_userland::shm_map(handle, &mut base, &mut size) != 0 || size != 4096 { return 248; }
    unsafe { (base as *mut u8).write_volatile(b'T'); }
    let cpu_id = shinu_userland::current_cpu_id();
    if cpu_id < 0 { return 249; }
    let mut response = [0u8; 16];
    response[..8].copy_from_slice(&base.to_le_bytes());
    response[8..].copy_from_slice(&(cpu_id as u64).to_le_bytes());
    if shinu_userland::ipc_send(parent_pid, &response) != 16 { return 250; }
    loop {
        black_box(unsafe { core::ptr::read_volatile(base as *const u8) });
        let mut command = [0u8; 8];
        if shinu_userland::ipc_receive(&mut command, None, 1) == 4
            && &command[..4] == b"exit"
        {
            return -15;
        }
        core::hint::spin_loop();
    }
}

#[cfg(feature = "qemu-self-test")]
fn run_tlb_ack_timeout_self_test() -> i64 {
    let parent_pid = shinu_userland::getpid();
    let parent_cpu = shinu_userland::current_cpu_id();
    if parent_pid <= 0 || parent_cpu < 0 { return 251; }
    let handle = shinu_userland::shm_create(4096);
    if handle <= 0 { return 252; }
    // The failed CPU must not own the invoking shell's stack. Reserve a
    // healthy AP distinct from this command process.
    if raw_syscall(35, 3, 0) != 0 { return 262; }
    let mut parent_argument = [0u8; 21];
    write_pid_argument(parent_pid as u64, &mut parent_argument);
    let arguments = [b"test.elf\0".as_ptr(), b"shm-tlb-timeout-child\0".as_ptr(), parent_argument.as_ptr()];
    let child_pid = shinu_userland::spawn(b"/bin/test.elf", &arguments);
    if child_pid <= 0 { return 253; }
    let mut ready = [0u8; 9];
    let mut sender = 0u64;
    if shinu_userland::ipc_receive(&mut ready, Some(&mut sender), 0) != 9
        || sender != child_pid as u64 || &ready != b"tlb-ready" { return 254; }
    let child_handle = shinu_userland::shm_grant(
        child_pid as u64, handle as u64,
        shinu_userland::SHM_RIGHT_READ | shinu_userland::SHM_RIGHT_WRITE,
    );
    if child_handle <= 0
        || shinu_userland::ipc_send(child_pid as u64, &(child_handle as u64).to_le_bytes()) != 8 {
        return 255;
    }
    let mut response = [0u8; 16];
    if shinu_userland::ipc_receive(&mut response, Some(&mut sender), 0) != 16
        || sender != child_pid as u64 { return 256; }
    let child_base = u64::from_le_bytes(response[..8].try_into().unwrap());
    let child_cpu = u64::from_le_bytes(response[8..].try_into().unwrap());
    if child_base == 0 || child_cpu == parent_cpu as u64 { return 257; }
    if raw_syscall(35, 1, 0) != 0 { return 258; }
    if shinu_userland::shm_revoke(handle as u64) != -5 { return 259; }
    // The failed AP is fail-stopped by the shootdown handler. Its address
    // space and backing frames remain quarantined and cannot be reused.
    if raw_syscall(35, 2, 0) != 0 { return 261; }
    // Consume the failed AP child's completion before the test process exits.
    // Otherwise it becomes an orphan and can strand the shell on the BSP.
    let mut child_status = 0i64;
    if shinu_userland::wait(child_pid as u64, &mut child_status) != 0 || child_status != -255 {
        return 262;
    }
    let _ = write_all(STDOUT, b"SHINU_SMP_TLB_ACK_TIMEOUT_QUARANTINE_OK\n");
    0
}

fn shared_memory_hold_object(parent_pid: u64) -> i64 {
    if shinu_userland::ipc_allow(parent_pid) != 0 {
        return 156;
    }
    let creator_handle = shinu_userland::shm_create(4096);
    if creator_handle <= 0 {
        return 150;
    }
    if shinu_userland::ipc_send(parent_pid, b"created") != 7 {
        return 151;
    }
    let mut command = [0u8; 16];
    let mut sender = 0u64;
    if shinu_userland::ipc_receive(&mut command, Some(&mut sender), 0) != 5
        || sender != parent_pid || &command[..5] != b"grant" {
        return 152;
    }
    let recipient_handle = shinu_userland::shm_grant(
        parent_pid, creator_handle as u64, shinu_userland::SHM_RIGHT_READ,
    );
    if recipient_handle <= 0 {
        return 153;
    }
    if shinu_userland::ipc_send(parent_pid, &(recipient_handle as u64).to_le_bytes()) != 8 {
        return 154;
    }
    if shinu_userland::ipc_receive(&mut command, Some(&mut sender), 0) != 7
        || sender != parent_pid || &command[..7] != b"release" {
        return 155;
    }
    0
}

fn run_shared_memory_self_test() -> bool {
    if shinu_userland::shm_create(0) != -22
        || shinu_userland::shm_create(shinu_userland::SHM_MAX_OBJECT_SIZE + 1) != -22 {
        return false;
    }
    let parent_pid = shinu_userland::getpid();
    if parent_pid <= 0 { return false; }

    // Occupy the first 2 MiB-aligned arena slot so the main object must be
    // placed at another base in this address space.
    let dummy_handle = shinu_userland::shm_create(4096);
    if dummy_handle <= 0 { return false; }
    let mut dummy_base = 0u64;
    let mut dummy_size = 0u64;
    if shinu_userland::shm_map(dummy_handle as u64, &mut dummy_base, &mut dummy_size) != 0
        || dummy_size != 4096 {
        return false;
    }

    let handle = shinu_userland::shm_create(SHM_TEST_SIZE);
    if handle <= 0 { return false; }
    let mut parent_argument = [0u8; 21];
    write_pid_argument(parent_pid as u64, &mut parent_argument);
    let child_arguments = [
        b"test.elf\0".as_ptr(),
        b"shm-child\0".as_ptr(),
        parent_argument.as_ptr(),
    ];
    let child_pid = shinu_userland::spawn(b"/bin/test.elf", &child_arguments);
    if child_pid <= 0 { return false; }
    let mut shm_ready = [0u8; 9];
    let mut sender = 0u64;
    if shinu_userland::ipc_receive(&mut shm_ready, Some(&mut sender), 0) != 9
        || &shm_ready != b"shm-ready" || sender != child_pid as u64 {
        return false;
    }

    let mut child_handles = [0u64; shinu_userland::SHM_MAX_HANDLES];
    child_handles[0] = shinu_userland::shm_grant(
        child_pid as u64, handle as u64,
        shinu_userland::SHM_RIGHT_READ | shinu_userland::SHM_RIGHT_WRITE,
    ) as u64;
    child_handles[1] = shinu_userland::shm_grant(
        child_pid as u64, handle as u64, shinu_userland::SHM_RIGHT_READ,
    ) as u64;
    if child_handles[0] == 0 || child_handles[0] > i64::MAX as u64
        || child_handles[1] == 0 || child_handles[1] > i64::MAX as u64 {
        return false;
    }
    for slot in 2..child_handles.len() {
        let granted = shinu_userland::shm_grant(
            child_pid as u64, handle as u64, shinu_userland::SHM_RIGHT_READ,
        );
        if granted <= 0 { return false; }
        child_handles[slot] = granted as u64;
    }
    if shinu_userland::shm_grant(
        child_pid as u64, handle as u64, shinu_userland::SHM_RIGHT_READ,
    ) != -24 {
        return false;
    }

    let mut transfer = [0u8; 24];
    transfer[..8].copy_from_slice(&child_handles[0].to_le_bytes());
    transfer[8..16].copy_from_slice(&child_handles[1].to_le_bytes());
    transfer[16..].copy_from_slice(&(handle as u64).to_le_bytes());
    if shinu_userland::ipc_send(child_pid as u64, &transfer) != 24 {
        return false;
    }

    let mut response = [0u8; 16];
    let mut sender = 0u64;
    if shinu_userland::ipc_receive(&mut response, Some(&mut sender), 0) != 16
        || sender != child_pid as u64 {
        return false;
    }
    let child_writable_base = u64::from_le_bytes(response[..8].try_into().unwrap());
    let child_readonly_base = u64::from_le_bytes(response[8..].try_into().unwrap());

    // Invalid output pointers must not publish a mapping.
    let valid_output = 0x0000_7FFF_FFFF_E000;
    if raw_syscall4(23, handle as u64, 0x1000, valid_output, 0) != -14
        || raw_syscall4(23, handle as u64, 0, valid_output, 0) != -14
        || raw_syscall4(23, handle as u64, 0xFFFF_8000_0000_0000, valid_output, 0) != -14
        || raw_syscall4(23, handle as u64, u64::MAX - 3, valid_output, 0) != -14
        || raw_syscall4(23, handle as u64, valid_output, 0, 0) != -14
        || raw_syscall4(23, handle as u64, valid_output, 0xFFFF_8000_0000_0000, 0) != -14
        || raw_syscall4(23, handle as u64, valid_output, u64::MAX - 3, 0) != -14
        || raw_syscall4(23, handle as u64, valid_output, valid_output + 4, 0) != -14 {
        return false;
    }

    let mut base = 0u64;
    let mut size = 0u64;
    if shinu_userland::shm_map(handle as u64, &mut base, &mut size) != 0
        || size != SHM_TEST_MAPPED_SIZE || base == 0
        || base & ((2 * 1024 * 1024) - 1) != 0
        || base == child_writable_base || child_writable_base == child_readonly_base {
        return false;
    }
    if shinu_userland::shm_map(handle as u64, &mut base, &mut size) != -16 {
        return false;
    }
    if unsafe { core::slice::from_raw_parts(base as *const u8, 16) } != b"shared-buffer-ok" {
        return false;
    }
    if shinu_userland::ipc_send(child_pid as u64, b"write-ro") != 8 {
        return false;
    }
    let mut child_status = -1i64;
    if shinu_userland::wait(child_pid as u64, &mut child_status) != 0 || child_status != -15 {
        return false;
    }
    if unsafe { core::slice::from_raw_parts(base as *const u8, 16) } != b"shared-buffer-ok" {
        return false;
    }

    // A second child is revoked while its mapping is installed and blocked in
    // IPC. Its stale virtual address must fault after the next CR3 switch.
    let revoke_arguments = [
        b"test.elf\0".as_ptr(),
        b"shm-revoke-child\0".as_ptr(),
        parent_argument.as_ptr(),
    ];
    let revoke_pid = shinu_userland::spawn(b"/bin/test.elf", &revoke_arguments);
    if revoke_pid <= 0 { return false; }
    let mut revoke_ready = [0u8; 12];
    if shinu_userland::ipc_receive(&mut revoke_ready, Some(&mut sender), 0) != 12
        || &revoke_ready != b"revoke-ready" || sender != revoke_pid as u64 {
        return false;
    }
    let mut revoke_handles = [0u64; 8];
    for slot in 0..revoke_handles.len() {
        let rights = if slot == 0 {
            shinu_userland::SHM_RIGHT_READ | shinu_userland::SHM_RIGHT_WRITE
        } else {
            shinu_userland::SHM_RIGHT_READ
        };
        let granted = shinu_userland::shm_grant(revoke_pid as u64, handle as u64, rights);
        if granted <= 0 { return false; }
        revoke_handles[slot] = granted as u64;
    }
    let mut revoke_transfer = [0u8; 16];
    revoke_transfer[..8].copy_from_slice(&revoke_handles[0].to_le_bytes());
    revoke_transfer[8..].copy_from_slice(&(handle as u64).to_le_bytes());
    if shinu_userland::ipc_send(revoke_pid as u64, &revoke_transfer) != 16 {
        return false;
    }
    let mut revoke_base_bytes = [0u8; 8];
    if shinu_userland::ipc_receive(&mut revoke_base_bytes, Some(&mut sender), 0) != 8
        || sender != revoke_pid as u64 {
        return false;
    }
    let revoke_base = u64::from_le_bytes(revoke_base_bytes);
    if revoke_base == base {
        return false;
    }
    if shinu_userland::shm_revoke(handle as u64) != 8 {
        return false;
    }
    // The child is actively touching its mapping; revoke must invalidate the
    // remote CPU's TLB before the backing frames can be released.
    child_status = -1;
    if shinu_userland::wait(revoke_pid as u64, &mut child_status) != 0 || child_status != -15 {
        return false;
    }
    if unsafe { (base as *const u8).read_volatile() } != b'R' {
        return false;
    }

    // Reuse the same virtual range for a distinct, zeroed object. Mapping
    // itself does not invalidate TLB entries, so observing the new frame here
    // proves that the local unmap issued INVLPG before the range was reused.
    let local_base = base;
    if shinu_userland::shm_unmap(handle as u64) != 0 {
        return false;
    }
    let local_probe = shinu_userland::shm_create(4096);
    if local_probe <= 0 {
        return false;
    }
    let mut local_probe_base = 0u64;
    let mut local_probe_size = 0u64;
    if shinu_userland::shm_map(
        local_probe as u64,
        &mut local_probe_base,
        &mut local_probe_size,
    ) != 0
        || local_probe_base != local_base
        || local_probe_size != 4096
        || unsafe { (local_probe_base as *const u8).read_volatile() } != 0
    {
        return false;
    }
    unsafe {
        (local_probe_base as *mut u8).write_volatile(b'L');
    }
    if unsafe { (local_probe_base as *const u8).read_volatile() } != b'L'
        || shinu_userland::shm_unmap(local_probe as u64) != 0
        || shinu_userland::shm_close(local_probe as u64) != 0
        || shinu_userland::shm_map(handle as u64, &mut base, &mut size) != 0
        || base != local_base
        || size != SHM_TEST_MAPPED_SIZE
        || unsafe { (base as *const u8).read_volatile() } != b'R'
        || shinu_userland::shm_close(handle as u64) != 0
        || shinu_userland::shm_map(handle as u64, &mut base, &mut size) != -9
        || shinu_userland::shm_close(dummy_handle as u64) != 0
        || shinu_userland::shm_map(dummy_handle as u64, &mut dummy_base, &mut dummy_size) != -9
    {
        return false;
    }
    let _ = write_all(STDOUT, b"SHINU_SMP_RING3_TLB_LOCAL_INVALIDATION_OK\n");

    // Validate the shared quota arithmetic without attempting multi-gigabyte
    // allocations in a small QEMU guest. The kernel uses this same ABI helper.
    let total_pages = shinu_userland::SHM_MAX_TOTAL_SIZE / shinu_userland::SHM_PAGE_SIZE;
    if !shinu_userland::shm_quota_allows(0, total_pages)
        || !shinu_userland::shm_quota_allows(total_pages - 1, 1)
        || shinu_userland::shm_quota_allows(total_pages, 1)
        || shinu_userland::shm_quota_allows(usize::MAX, 1)
    {
        return false;
    }
    let quota_probe = shinu_userland::shm_create(4096);
    if quota_probe <= 0 || shinu_userland::shm_close(quota_probe as u64) != 0 {
        return false;
    }

    // Fill the global object table from two processes. The child owns the
    // final object, so the next parent allocation must fail atomically.
    let mut held_handles = [0u64; shinu_userland::SHM_MAX_OBJECTS - 1];
    for slot in 0..held_handles.len() {
        let created = shinu_userland::shm_create(4096);
        if created <= 0 { return false; }
        held_handles[slot] = created as u64;
    }
    let hold_arguments = [
        b"test.elf\0".as_ptr(),
        b"shm-hold-object\0".as_ptr(),
        parent_argument.as_ptr(),
    ];
    let hold_pid = shinu_userland::spawn(b"/bin/test.elf", &hold_arguments);
    if hold_pid <= 0 { return false; }
    let mut created_message = [0u8; 8];
    if shinu_userland::ipc_receive(&mut created_message, Some(&mut sender), 0) != 7
        || sender != hold_pid as u64 || &created_message[..7] != b"created"
        || shinu_userland::shm_create(4096) != -24 {
        return false;
    }
    if shinu_userland::ipc_send(hold_pid as u64, b"grant") != 5 {
        return false;
    }
    let mut old_handle_bytes = [0u8; 8];
    if shinu_userland::ipc_receive(&mut old_handle_bytes, Some(&mut sender), 0) != 8
        || sender != hold_pid as u64 {
        return false;
    }
    let old_handle = u64::from_le_bytes(old_handle_bytes);
    if shinu_userland::ipc_send(hold_pid as u64, b"release") != 7 {
        return false;
    }
    child_status = -1;
    if shinu_userland::wait(hold_pid as u64, &mut child_status) != 0 || child_status != 0 {
        return false;
    }
    if shinu_userland::shm_close(old_handle) != 0 {
        return false;
    }
    for held in held_handles {
        if shinu_userland::shm_close(held) != 0 { return false; }
    }
    let recovered_slot = shinu_userland::shm_create(4096);
    let mut stale_base = 0u64;
    let mut stale_size = 0u64;
    if recovered_slot <= 0
        || shinu_userland::shm_map(old_handle, &mut stale_base, &mut stale_size) != -9
        || shinu_userland::shm_close(recovered_slot as u64) != 0 {
        return false;
    }
    true
}


fn pipe_producer() -> i64 {
    let payload = [0xA5u8; 256];
    for _ in 0..24 {
        if write_all(STDOUT, &payload) != payload.len() as i64 { return 201; }
    }
    0
}

fn pipe_stdin_line() -> i64 {
    const EXPECTED: &[u8] = b"desk03_pipeline_stdin_ok";
    let mut line = [0u8; 64];
    let mut length = 0usize;
    loop {
        let mut chunk = [0u8; 32];
        let count = shinu_userland::read(shinu_userland::STDIN, &mut chunk);
        if count <= 0 {
            return if count < 0 { count } else { 211 };
        }
        for byte in chunk[..count as usize].iter().copied() {
            if byte == b'\n' {
                if &line[..length] != EXPECTED {
                    return 212;
                }
                let marker = b"SHINU_DESK03_PIPELINE_STDIN_OK\n";
                return if write_all(STDOUT, marker) == marker.len() as i64 {
                    0
                } else {
                    213
                };
            }
            if length == line.len() {
                return 214;
            }
            line[length] = byte;
            length += 1;
        }
    }
}

fn pipe_copy() -> i64 {
    let mut buffer = [0u8; 256];
    loop {
        let count = shinu_userland::read(shinu_userland::STDIN, &mut buffer);
        if count < 0 { return 202; }
        if count == 0 { return 0; }
        if write_all(STDOUT, &buffer[..count as usize]) != count { return 203; }
    }
}

fn pipe_consumer() -> i64 {
    let mut buffer = [0u8; 256];
    let mut total = 0usize;
    loop {
        let count = shinu_userland::read(shinu_userland::STDIN, &mut buffer);
        if count < 0 { return 204; }
        if count == 0 { break; }
        let count = count as usize;
        if buffer[..count].iter().any(|byte| *byte != 0xA5) { return 205; }
        total = match total.checked_add(count) { Some(total) => total, None => return 206 };
    }
    if total != 6144 { return 207; }
    let _ = write_all(STDOUT, b"SHINU_PIPELINE_CONSUMER_OK\n");
    0
}

fn pipe_early_consumer() -> i64 {
    let mut byte = [0u8; 1];
    let count = shinu_userland::read(shinu_userland::STDIN, &mut byte);
    if count != 1 || byte[0] != 0xA5 { return 208; }
    let _ = write_all(STDOUT, b"SHINU_PIPE_EARLY_CLOSE_OK\n");
    0
}

fn pipe_epipe_producer() -> i64 {
    let payload = [0xA5u8; 256];
    loop {
        let result = write_all(STDOUT, &payload);
        if result == payload.len() as i64 { continue; }
        if result == -32 {
            let _ = write_all(STDERR, b"SHINU_PIPE_EPIPE_OK\n");
            return 0;
        }
        return 209;
    }
}

fn pipe_resource_self_test() -> i64 {
    if raw_syscall4(32, 0, 0, 0, 0) != -14 { return 210; }
    let invalid_options = [0u64; 7];
    if raw_syscall4(33, invalid_options.as_ptr() as u64, 0, 0, 0) != -22 { return 222; }

    let child_arguments = [b"test.elf\0".as_ptr(), b"pipe-consumer\0".as_ptr()];
    let (read_fd, write_fd) = match shinu_userland::pipe_create() {
        Ok(pair) => pair,
        Err(_) => return 211,
    };
    let mut byte = [0u8; 1];
    let result = shinu_userland::read(write_fd, &mut byte);
    if result != -22 {
        write_debug_i64(b"pipe-selftest read(write_fd)=", result);
        return 212;
    }
    let result = shinu_userland::write(read_fd, b"x");
    if result != -22 {
        write_debug_i64(b"pipe-selftest write(read_fd)=", result);
        return 226;
    }
    let result = shinu_userland::spawn_with_stdio(
        b"/bin/test.elf", &child_arguments, Some(write_fd), None,
    );
    if result != -22 {
        write_debug_i64(b"pipe-selftest spawn(stdin=write_fd)=", result);
        return 227;
    }
    let result = shinu_userland::spawn_with_stdio(
        b"/bin/test.elf", &child_arguments, None, Some(read_fd),
    );
    if result != -22 {
        write_debug_i64(b"pipe-selftest spawn(stdout=read_fd)=", result);
        return 228;
    }
    let result = shinu_userland::close(read_fd);
    if result != 0 {
        write_debug_i64(b"pipe-selftest close(read_fd)=", result);
        return 229;
    }
    let result = shinu_userland::write(write_fd, b"x");
    if result != -32 {
        write_debug_i64(b"pipe-selftest write(after reader close)=", result);
        return 230;
    }
    let result = shinu_userland::close(write_fd);
    if result != 0 {
        write_debug_i64(b"pipe-selftest close(write_fd)=", result);
        return 231;
    }

    let (read_fd, write_fd) = match shinu_userland::pipe_create() {
        Ok(pair) => pair,
        Err(_) => return 213,
    };
    if shinu_userland::close(write_fd) != 0
        || shinu_userland::read(read_fd, &mut byte) != 0
        || shinu_userland::close(read_fd) != 0
    { return 214; }

    let mut full_pipe_set = [(0u64, 0u64); 4];
    for index in 0..full_pipe_set.len() {
        match shinu_userland::pipe_create() {
            Ok(pair) => full_pipe_set[index] = pair,
            Err(_) => {
                for (read_fd, write_fd) in full_pipe_set.iter().copied() {
                    if read_fd != 0 { let _ = shinu_userland::close(read_fd); }
                    if write_fd != 0 { let _ = shinu_userland::close(write_fd); }
                }
                return 216;
            }
        }
    }
    if shinu_userland::pipe_create() != Err(-12) {
        for (read_fd, write_fd) in full_pipe_set {
            let _ = shinu_userland::close(read_fd);
            let _ = shinu_userland::close(write_fd);
        }
        return 217;
    }
    for (read_fd, write_fd) in full_pipe_set {
        if shinu_userland::close(read_fd) != 0 || shinu_userland::close(write_fd) != 0 {
            return 218;
        }
    }

    let child_arguments = [b"test.elf\0".as_ptr(), b"pipe-consumer\0".as_ptr()];
    for _ in 0..4 {
        let (read_fd, write_fd) = match shinu_userland::pipe_create() {
            Ok(pair) => pair,
            Err(_) => return 219,
        };
        if shinu_userland::close(read_fd) != 0 { return 220; }
        let result = shinu_userland::spawn_with_stdio(
            b"/bin/test.elf", &child_arguments, Some(read_fd), None,
        );
        if result != -9 || shinu_userland::close(write_fd) != 0 { return 221; }
    }

    // Reserve two descriptor slots for a pipe, then use the remaining slots
    // for regular files. Some launch paths already have descriptors in the
    // process table, so fill dynamically rather than assuming all eight slots
    // are initially free.
    let pressure_pipe = match shinu_userland::pipe_create() {
        Ok(pair) => pair,
        Err(error) => {
            write_debug_i64(b"pipe-selftest descriptor-pressure pipe=", error);
            return 223;
        }
    };
    let mut file_descriptors = [0u64; shinu_userland::MAX_USER_FILE_DESCRIPTORS];
    let mut file_count = 0usize;
    let mut open_error = 0i64;
    for descriptor in &mut file_descriptors {
        let opened = shinu_userland::open(b"/readme.txt", shinu_userland::OPEN_READ);
        if opened < 3 {
            open_error = opened;
            break;
        }
        *descriptor = opened as u64;
        file_count += 1;
    }
    if file_count == 0 || (open_error < 0 && open_error != -24) {
        write_debug_i64(b"pipe-selftest descriptor-pressure open=", open_error);
        for descriptor in file_descriptors.iter().copied().take(file_count) {
            let _ = shinu_userland::close(descriptor);
        }
        let _ = shinu_userland::close(pressure_pipe.0);
        let _ = shinu_userland::close(pressure_pipe.1);
        return 224;
    }

    let extra_pipe = shinu_userland::pipe_create();
    if extra_pipe != Err(-12) {
        if let Ok((read_fd, write_fd)) = extra_pipe {
            let _ = shinu_userland::close(read_fd);
            let _ = shinu_userland::close(write_fd);
        }
        for descriptor in file_descriptors.iter().copied().take(file_count) {
            let _ = shinu_userland::close(descriptor);
        }
        let _ = shinu_userland::close(pressure_pipe.0);
        let _ = shinu_userland::close(pressure_pipe.1);
        return 225;
    }

    for descriptor in file_descriptors.iter().copied().take(file_count) {
        if shinu_userland::close(descriptor) != 0 {
            return 226;
        }
    }
    if shinu_userland::close(pressure_pipe.0) != 0
        || shinu_userland::close(pressure_pipe.1) != 0
    {
        return 227;
    }

    let _ = write_all(STDOUT, b"SHINU_PIPE_RESOURCE_SELFTEST_OK\n");
    0
}

/// Repeated read-only VFS requests from separate processes exercise the
/// serialized VirtIO request path while timer and completion IRQs remain live.
fn virtio_io_worker() -> i64 {
    let mut buffer = [0u8; 128];
    for _ in 0..16 {
        let descriptor = shinu_userland::open(
            b"/readme.txt",
            shinu_userland::OPEN_READ,
        );
        if descriptor < 3 {
            return 241;
        }
        let read = shinu_userland::read(descriptor as u64, &mut buffer);
        let close = shinu_userland::close(descriptor as u64);
        if read <= 0 {
            return 242;
        }
        if close != 0 {
            return 243;
        }
        if shinu_userland::sleep_millis(1) < 0 {
            return 244;
        }
    }
    0
}

fn virtio_io_stress_self_test() -> i64 {
    const MAX_WORKERS: usize = 3;
    let worker_count = if shinu_userland::smp_online_cpu_count() > 1 {
        MAX_WORKERS
    } else {
        2
    };
    let argv = [b"test.elf\0".as_ptr(), b"virtio-io-worker\0".as_ptr()];
    let mut process_ids = [0i64; MAX_WORKERS];

    for index in 0..worker_count {
        let process_id = shinu_userland::spawn(b"/bin/test.elf", &argv);
        if process_id <= 0 {
            for previous in process_ids.iter().copied().take(index) {
                let mut status = -1i64;
                let _ = shinu_userland::wait(previous as u64, &mut status);
            }
            return 245;
        }
        process_ids[index] = process_id;
    }

    for process_id in process_ids.iter().copied().take(worker_count) {
        let mut status = -1i64;
        let result = shinu_userland::wait(process_id as u64, &mut status);
        if result != 0 || status != 0 {
            let _ = write_all(STDERR, b"virtio-io-stress: worker wait/status mismatch\n");
            return 246;
        }
    }

    let _ = write_all(STDOUT, b"SHINU_VIRTIO_IRQ_TIMER_IO_STRESS_OK\n");
    0
}

fn argument_equals(pointer: *const u8, expected: &[u8]) -> bool {
    if pointer.is_null() {
        return false;
    }
    for (index, expected_byte) in expected.iter().enumerate() {
        if unsafe { pointer.add(index).read() } != *expected_byte {
            return false;
        }
    }
    unsafe { pointer.add(expected.len()).read() == 0 }
}


fn process_supervision_pid_argument(buffer: &mut [u8; 21], mut value: u64) -> *const u8 {
    let mut cursor = buffer.len() - 1;
    buffer[cursor] = 0;
    loop {
        cursor -= 1;
        buffer[cursor] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 { break; }
    }
    unsafe { buffer.as_ptr().add(cursor) }
}

fn process_supervision_spawn(
    mode: &'static [u8],
    parent_pid: Option<u64>,
    stdin_fd: Option<u64>,
    stdout_fd: Option<u64>,
) -> i64 {
    let argv0 = b"test.elf\0";
    let mut pid_buffer = [0u8; 21];
    let mut argv = [argv0.as_ptr(), mode.as_ptr(), core::ptr::null()];
    let argc = if let Some(parent_pid) = parent_pid {
        argv[2] = process_supervision_pid_argument(&mut pid_buffer, parent_pid);
        3
    } else {
        2
    };
    shinu_userland::spawn_with_stdio(
        b"/bin/test.elf",
        &argv[..argc],
        stdin_fd,
        stdout_fd,
    )
}

fn process_supervision_spawn_with_two_ids(
    mode: &'static [u8],
    first_id: u64,
    second_id: u64,
) -> i64 {
    let argv0 = b"test.elf\0";
    let mut first_buffer = [0u8; 21];
    let mut second_buffer = [0u8; 21];
    let argv = [
        argv0.as_ptr(),
        mode.as_ptr(),
        process_supervision_pid_argument(&mut first_buffer, first_id),
        process_supervision_pid_argument(&mut second_buffer, second_id),
    ];
    shinu_userland::spawn_with_stdio(b"/bin/test.elf", &argv, None, None)
}

fn process_supervision_child_state(process_id: u64) -> Option<(u32, u32)> {
    let mut snapshot = shinu_userland::ProcessSnapshot::empty();
    let result = shinu_userland::process_snapshot(&mut snapshot);
    if result < 0 || snapshot.count as usize > snapshot.records.len() {
        return None;
    }
    snapshot.records.iter()
        .take(snapshot.count as usize)
        .find(|record| record.process_id == process_id)
        .map(|record| (record.state, record.owner_cpu))
}

fn process_supervision_wait_state(process_id: u64, states: &[u32]) -> Option<u32> {
    // Yield between bounded polls so a child pinned to this same CPU can run
    // and enter the requested Sleeping/Blocked state before the deadline.
    for _ in 0..500 {
        if let Some((state, owner_cpu)) = process_supervision_child_state(process_id) {
            if states.contains(&state) {
                return Some(owner_cpu);
            }
        }
        if shinu_userland::sleep_millis(1) < 0 {
            return None;
        }
    }
    None
}

fn process_supervision_wait_marker(process_id: u64, marker: u8) -> bool {
    let mut message = [0u8; 64];
    let mut sender = 0u64;
    // Poll non-blockingly so a broken child fixture reports a bounded failure
    // instead of leaving the integration parent parked forever.
    for _ in 0..500 {
        let length = shinu_userland::ipc_receive(&mut message, Some(&mut sender), 1);
        if length == 1 {
            return sender == process_id && message[0] == marker;
        }
        if length != -11 || shinu_userland::sleep_millis(1) < 0 {
            return false;
        }
    }
    false
}

fn process_supervision_cancel_and_wait(process_id: u64) -> bool {
    if shinu_userland::terminate_child(process_id) < 0 {
        return false;
    }
    let mut status = 0i64;
    shinu_userland::wait(process_id, &mut status) == 0 && status == -125
}

fn process_supervision_notify_parent(parent_pid: u64, marker: &[u8]) -> bool {
    // The receiver may need a scheduling opportunity to publish ipc_allow().
    // Yield instead of exhausting a short spin budget on another CPU.
    for _ in 0..500 {
        if shinu_userland::ipc_send(parent_pid, marker) == marker.len() as i64 {
            return true;
        }
        if shinu_userland::sleep_millis(1) < 0 {
            return false;
        }
    }
    false
}

fn process_supervision_abi_selftest() -> bool {
    use shinu_userland::{
        ProcessSnapshot, SpawnOptions, PROCESS_ABI_VERSION, SPAWN_OPTIONS_VERSION,
        SPAWN_STDIN_AT_EOF,
    };

    fn fail(stage: u8) -> bool {
        let marker = match stage {
            1 => &b"SHINU_PROCESS_ABI_SELFTEST_STAGE_01\n"[..],
            2 => &b"SHINU_PROCESS_ABI_SELFTEST_STAGE_02\n"[..],
            3 => &b"SHINU_PROCESS_ABI_SELFTEST_STAGE_03\n"[..],
            4 => &b"SHINU_PROCESS_ABI_SELFTEST_STAGE_04\n"[..],
            5 => &b"SHINU_PROCESS_ABI_SELFTEST_STAGE_05\n"[..],
            6 => &b"SHINU_PROCESS_ABI_SELFTEST_STAGE_06\n"[..],
            7 => &b"SHINU_PROCESS_ABI_SELFTEST_STAGE_07\n"[..],
            8 => &b"SHINU_PROCESS_ABI_SELFTEST_STAGE_08\n"[..],
            9 => &b"SHINU_PROCESS_ABI_SELFTEST_STAGE_09\n"[..],
            10 => &b"SHINU_PROCESS_ABI_SELFTEST_STAGE_10\n"[..],
            11 => &b"SHINU_PROCESS_ABI_SELFTEST_STAGE_11\n"[..],
            _ => &b"SHINU_PROCESS_ABI_SELFTEST_STAGE_12\n"[..],
        };
        let _ = write_all(STDERR, marker);
        false
    }

    let size = core::mem::size_of::<ProcessSnapshot>();
    if raw_syscall4(36, 0, size as u64, 0, 0) != -14 {
        return fail(1);
    }
    let readonly = b"not writable";
    if raw_syscall4(36, readonly.as_ptr() as u64, size as u64, 0, 0) != -14 {
        return fail(2);
    }
    #[repr(align(8))]
    struct AlignedBuffer([u8; 281]);
    let mut misaligned = AlignedBuffer([0u8; 281]);
    let misaligned_address = misaligned.0.as_mut_ptr() as u64 + 1;
    if misaligned_address & 7 == 0 {
        let _ = write_all(STDERR, b"SHINU_PROCESS_ABI_SELFTEST_POINTER_ALIGNED\n");
        return fail(3);
    }
    let misaligned_result = raw_syscall4(36, misaligned_address, size as u64, 0, 0);
    if misaligned_result != -14 {
        let _ = write_all(
            STDERR,
            if misaligned_result == -22 {
                b"SHINU_PROCESS_ABI_SELFTEST_MISALIGNED_RETURNED_EINVAL\n"
            } else if misaligned_result == 0 {
                b"SHINU_PROCESS_ABI_SELFTEST_MISALIGNED_ACCEPTED\n"
            } else {
                b"SHINU_PROCESS_ABI_SELFTEST_MISALIGNED_OTHER_ERROR\n"
            },
        );
        return fail(3);
    }
    let mut bad_version = ProcessSnapshot::empty();
    bad_version.version = PROCESS_ABI_VERSION + 1;
    if raw_syscall4(36, &mut bad_version as *mut _ as u64, size as u64, 0, 0) != -22 {
        return fail(4);
    }
    let mut bad_size = ProcessSnapshot::empty();
    bad_size.size -= 8;
    if raw_syscall4(36, &mut bad_size as *mut _ as u64, size as u64, 0, 0) != -22 {
        return fail(5);
    }
    let mut bad_record_size = ProcessSnapshot::empty();
    bad_record_size.record_size = 24;
    if raw_syscall4(36, &mut bad_record_size as *mut _ as u64, size as u64, 0, 0) != -22 {
        return fail(6);
    }

    if raw_syscall4(38, 0, 0, 0, 0) != -14 {
        return fail(7);
    }

    let path = b"/bin/test.elf";
    let argv0 = b"test.elf\0";
    let argv1 = b"background-quick\0";
    let argv = [argv0.as_ptr(), argv1.as_ptr()];
    let valid = SpawnOptions {
        version: SPAWN_OPTIONS_VERSION,
        size: core::mem::size_of::<SpawnOptions>() as u64,
        flags: 2,
        path_ptr: path.as_ptr() as u64,
        path_len: path.len() as u64,
        argv_ptr: argv.as_ptr() as u64,
        argc: argv.len() as u64,
        stdin_read_fd: u64::MAX,
        stdout_write_fd: u64::MAX,
    };
    if raw_syscall4(38, &valid as *const _ as u64, 0, 0, 0) != -22 {
        return fail(8);
    }
    let invalid_stdin = SpawnOptions {
        flags: SPAWN_STDIN_AT_EOF,
        stdin_read_fd: 3,
        ..valid
    };
    if raw_syscall4(38, &invalid_stdin as *const _ as u64, 0, 0, 0) != -22 {
        return fail(9);
    }
    let invalid_pipe = SpawnOptions {
        flags: 0,
        stdin_read_fd: 3,
        ..valid
    };
    if raw_syscall4(38, &invalid_pipe as *const _ as u64, 0, 0, 0) >= 0 {
        return fail(10);
    }
    let mut after_invalid_spawn = ProcessSnapshot::empty();
    if shinu_userland::process_snapshot(&mut after_invalid_spawn) != 0
        || after_invalid_spawn.count != 0
    {
        return fail(11);
    }
    if shinu_userland::terminate_child(shinu_userland::getpid() as u64) == -10 {
        true
    } else {
        fail(12)
    }
}

fn process_supervision_cancellation_selftest() -> bool {
    use shinu_userland::PublicProcessState as State;

    let parent_pid = shinu_userland::getpid() as u64;
    let parent_cpu = shinu_userland::current_cpu_id();
    let mut remote_owner_seen = false;

    let sibling = process_supervision_spawn(b"background-spin\0", None, None, None);
    if sibling <= 0 { let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_STAGE_01\n"); return false; }
    let authorization_child = process_supervision_spawn_with_two_ids(
        b"authorization-child\0",
        parent_pid,
        sibling as u64,
    );
    if authorization_child <= 0 {
        let _ = write_all(STDERR, b"SHINU_PROCESS_AUTH_SPAWN_FAILED\n");
        let _ = process_supervision_cancel_and_wait(sibling as u64);
        return false;
    }
    if shinu_userland::ipc_allow(authorization_child as u64) != 0 {
        let _ = write_all(STDERR, b"SHINU_PROCESS_AUTH_ALLOW_FAILED\n");
        let _ = process_supervision_cancel_and_wait(authorization_child as u64);
        let _ = process_supervision_cancel_and_wait(sibling as u64);
        return false;
    }
    // The child authorizes its parent, then announces that it is about to
    // receive. The parent must wait for this rendezvous before sending G:
    // ipc_allow(child) only authorizes child -> parent and does not make the
    // parent's send legal. Sending before the child runs its ipc_allow(parent)
    // races (and fails deterministically when the parent is scheduled first).
    if !process_supervision_wait_marker(authorization_child as u64, b'R') {
        let _ = write_all(STDERR, b"SHINU_PROCESS_AUTH_READY_FAILED\n");
        let _ = process_supervision_cancel_and_wait(authorization_child as u64);
        let _ = process_supervision_cancel_and_wait(sibling as u64);
        return false;
    }
    if shinu_userland::ipc_send(authorization_child as u64, b"G") != 1 {
        let _ = write_all(STDERR, b"SHINU_PROCESS_AUTH_START_FAILED\n");
        let _ = process_supervision_cancel_and_wait(authorization_child as u64);
        let _ = process_supervision_cancel_and_wait(sibling as u64);
        return false;
    }
    if !process_supervision_wait_marker(authorization_child as u64, b'A') {
        let _ = write_all(STDERR, b"SHINU_PROCESS_AUTH_MARKER_FAILED\n");
        let _ = process_supervision_cancel_and_wait(authorization_child as u64);
        let _ = process_supervision_cancel_and_wait(sibling as u64);
        return false;
    }

    let mut authorization_status = 0i64;
    if shinu_userland::wait(authorization_child as u64, &mut authorization_status) != 0
        || authorization_status != 0
        || shinu_userland::terminate_child(authorization_child as u64) != -10
    {
        let _ = process_supervision_cancel_and_wait(sibling as u64);
        let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_STAGE_03\n"); return false;
    }
    let sibling_state = process_supervision_child_state(sibling as u64);
    if !sibling_state.is_some_and(|(state, _)| {
        state == State::Ready as u32 || state == State::Running as u32
    }) {
        let _ = process_supervision_cancel_and_wait(sibling as u64);
        let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_STAGE_04\n"); return false;
    }
    let replacement = process_supervision_spawn(b"background-quick\0", None, None, None);
    if replacement <= 0 || replacement as u64 == authorization_child as u64
        || shinu_userland::terminate_child(authorization_child as u64) != -10
    {
        let _ = process_supervision_cancel_and_wait(sibling as u64);
        let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_STAGE_05\n"); return false;
    }
    let mut replacement_status = 0i64;
    if shinu_userland::wait(replacement as u64, &mut replacement_status) != 0
        || replacement_status != 37
        || !process_supervision_cancel_and_wait(sibling as u64)
    {
        let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_STAGE_06\n"); return false;
    }

    let race_child = process_supervision_spawn(
        b"race-exit-child\0", Some(parent_pid), None, None,
    );
    if race_child <= 0
        || shinu_userland::ipc_allow(race_child as u64) != 0
        || !process_supervision_wait_marker(race_child as u64, b'R')
    {
        if race_child > 0 {
            let _ = process_supervision_cancel_and_wait(race_child as u64);
        }
        return false;
    }
    // The child exits naturally after publishing its marker. Depending on CPU
    // placement, kill either wins the race or observes an already-exited child.
    // Both outcomes must preserve one stable status and one cleanup.
    if shinu_userland::terminate_child(race_child as u64) != 0
        || shinu_userland::terminate_child(race_child as u64) != 0
    {
        return false;
    }
    let mut race_status = 0i64;
    if shinu_userland::wait(race_child as u64, &mut race_status) != 0
        || (race_status != 43 && race_status != -125)
        || shinu_userland::wait(race_child as u64, &mut race_status) != -10
        || shinu_userland::terminate_child(race_child as u64) != -10
    {
        return false;
    }
    let _ = write_all(STDOUT, b"SHINU_PROCESS_EXIT_KILL_RACE_OK\n");

    let running = process_supervision_spawn(b"background-spin\0", None, None, None);
    if running <= 0 { let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_STAGE_07\n"); return false; }
    let owner = process_supervision_wait_state(
        running as u64,
        &[State::Ready as u32, State::Running as u32],
    );
    remote_owner_seen |= owner.is_some_and(|cpu| cpu as i64 != parent_cpu);
    if owner.is_none() || !process_supervision_cancel_and_wait(running as u64) {
        let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_STAGE_08\n"); return false;
    }

    let sleeping = process_supervision_spawn(b"sleeping-child\0", None, None, None);
    if sleeping <= 0 { let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_STAGE_09\n"); return false; }
    let owner = process_supervision_wait_state(sleeping as u64, &[State::Sleeping as u32]);
    remote_owner_seen |= owner.is_some_and(|cpu| cpu as i64 != parent_cpu);
    if owner.is_none() || !process_supervision_cancel_and_wait(sleeping as u64) {
        let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_STAGE_10\n"); return false;
    }

    let input_blocked = process_supervision_spawn(b"blocked-input-child\0", None, None, None);
    if input_blocked <= 0 { let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_STAGE_11\n"); return false; }
    let owner = process_supervision_wait_state(input_blocked as u64, &[State::Blocked as u32]);
    remote_owner_seen |= owner.is_some_and(|cpu| cpu as i64 != parent_cpu);
    if owner.is_none() || !process_supervision_cancel_and_wait(input_blocked as u64) {
        let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_STAGE_12\n"); return false;
    }

    // wait() may reap this task directly. A second reader must still acquire
    // the canonical TTY gate after the first blocked reader was cancelled.
    let input_gate_probe = process_supervision_spawn(b"blocked-input-child\0", None, None, None);
    if input_gate_probe <= 0 {
        let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_STAGE_24\n"); return false;
    }
    let owner = process_supervision_wait_state(input_gate_probe as u64, &[State::Blocked as u32]);
    remote_owner_seen |= owner.is_some_and(|cpu| cpu as i64 != parent_cpu);
    if owner.is_none() || !process_supervision_cancel_and_wait(input_gate_probe as u64) {
        let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_STAGE_25\n"); return false;
    }
    let _ = write_all(STDOUT, b"SHINU_TTY_CANCELLED_READER_REACQUIRE_OK\n");

    let ipc_blocked = process_supervision_spawn(
        b"blocked-ipc-child\0", Some(parent_pid), None, None,
    );
    if ipc_blocked <= 0
        || shinu_userland::ipc_allow(ipc_blocked as u64) != 0
        || !process_supervision_wait_marker(ipc_blocked as u64, b'I')
    {
        let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_STAGE_13\n"); return false;
    }
    let owner = process_supervision_wait_state(ipc_blocked as u64, &[State::Blocked as u32]);
    if owner.is_none() {
        let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_IPC_STATE_TIMEOUT\n");
        let _ = process_supervision_cancel_and_wait(ipc_blocked as u64);
        return false;
    }
    remote_owner_seen |= owner.is_some_and(|cpu| cpu as i64 != parent_cpu);
    if !process_supervision_cancel_and_wait(ipc_blocked as u64) {
        let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_IPC_WAIT_FAILED\n");
        return false;
    }

    let (pipe_read, pipe_write) = match shinu_userland::pipe_create() {
        Ok(pair) => pair,
        Err(_) => return false,
    };
    let pipe_reader = process_supervision_spawn(
        b"blocked-pipe-read-child\0", None, Some(pipe_read), None,
    );
    let _ = shinu_userland::close(pipe_read);
    let owner = if pipe_reader > 0 {
        process_supervision_wait_state(pipe_reader as u64, &[State::Blocked as u32])
    } else { None };
    remote_owner_seen |= owner.is_some_and(|cpu| cpu as i64 != parent_cpu);
    if pipe_reader <= 0 || owner.is_none()
        || !process_supervision_cancel_and_wait(pipe_reader as u64)
    {
        let _ = shinu_userland::close(pipe_write);
        let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_STAGE_15\n"); return false;
    }
    if shinu_userland::close(pipe_write) != 0 { let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_STAGE_16\n"); return false; }

    let (pipe_read, pipe_write) = match shinu_userland::pipe_create() {
        Ok(pair) => pair,
        Err(_) => return false,
    };
    let pipe_writer = process_supervision_spawn(
        b"blocked-pipe-write-child\0", Some(parent_pid), None, Some(pipe_write),
    );
    let _ = shinu_userland::close(pipe_write);
    if pipe_writer <= 0
        || shinu_userland::ipc_allow(pipe_writer as u64) != 0
        || !process_supervision_wait_marker(pipe_writer as u64, b'W')
    {
        let _ = shinu_userland::close(pipe_read);
        let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_STAGE_17\n"); return false;
    }
    let owner = process_supervision_wait_state(pipe_writer as u64, &[State::Blocked as u32]);
    remote_owner_seen |= owner.is_some_and(|cpu| cpu as i64 != parent_cpu);
    if owner.is_none() || !process_supervision_cancel_and_wait(pipe_writer as u64) {
        let _ = shinu_userland::close(pipe_read);
        let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_STAGE_18\n"); return false;
    }
    if shinu_userland::close(pipe_read) != 0 { let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_STAGE_19\n"); return false; }

    // Cancelled pipe readers/writers must release their waiter references.
    let mut reclaimed_pipes = [(0u64, 0u64); 4];
    for pair in &mut reclaimed_pipes {
        match shinu_userland::pipe_create() {
            Ok(value) => *pair = value,
            Err(_) => {
                for (read_fd, write_fd) in reclaimed_pipes.iter().copied() {
                    if read_fd != 0 { let _ = shinu_userland::close(read_fd); }
                    if write_fd != 0 { let _ = shinu_userland::close(write_fd); }
                }
                let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_PIPE_WAITER_LEAK\n");
                return false;
            }
        }
    }
    for (read_fd, write_fd) in reclaimed_pipes {
        if shinu_userland::close(read_fd) != 0 || shinu_userland::close(write_fd) != 0 {
            return false;
        }
    }

    let child_waiter = process_supervision_spawn(
        b"blocked-child-wait\0", Some(parent_pid), None, None,
    );
    if child_waiter <= 0
        || shinu_userland::ipc_allow(child_waiter as u64) != 0
        || !process_supervision_wait_marker(child_waiter as u64, b'C')
    {
        let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_STAGE_20\n"); return false;
    }
    let owner = process_supervision_wait_state(child_waiter as u64, &[State::Blocked as u32]);
    remote_owner_seen |= owner.is_some_and(|cpu| cpu as i64 != parent_cpu);
    if owner.is_none() || !process_supervision_cancel_and_wait(child_waiter as u64) {
        let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_STAGE_21\n"); return false;
    }

    if shinu_userland::sleep_millis(5_000) < 0 {
        let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_STAGE_22\n"); return false;
    }
    if shinu_userland::smp_online_cpu_count() > 1 && !remote_owner_seen {
        let _ = write_all(STDERR, b"SHINU_PROCESS_CANCEL_STAGE_23\n"); return false;
    }
    if remote_owner_seen {
        let _ = write_all(STDOUT, b"SHINU_PROCESS_REMOTE_CANCELLATION_OK\n");
    }
    true
}

fn process_supervision_child_mode(argc: usize, arguments: &[*const u8]) -> Option<i64> {
    if argc == 2 && argument_equals(arguments[1], b"sigint-wait-child") {
        let _ = write_all(STDOUT, b"SHINU_SIGINT_WAIT_READY\n");
        let mut byte = [0u8; 1];
        if shinu_userland::read(0, &mut byte) != -4 {
            let _ = write_all(STDERR, b"SHINU_SIGINT_WAIT_FAILED\n");
            return Some(252);
        }
        if shinu_userland::take_signal() != shinu_userland::PROCESS_SIGNAL_SIGINT as i64 {
            let _ = write_all(STDERR, b"SHINU_SIGINT_TAKE_FAILED\n");
            return Some(253);
        }
        let _ = write_all(STDOUT, b"KeyboardInterrupt\nSHINU_SIGINT_KEYBOARD_INTERRUPT_OK\n");
        return Some(130);
    }
    if argc == 3 && argument_equals(arguments[1], b"display-surface-exit-child") {
        let Some(parent_pid) = parse_pid_argument(arguments[2]) else { return Some(296); };
        return Some(display_normal_exit_child(parent_pid));
    }
    if argc == 3 && argument_equals(arguments[1], b"display-surface-fault-child") {
        let Some(parent_pid) = parse_pid_argument(arguments[2]) else { return Some(291); };
        return Some(display_fault_child(parent_pid));
    }
    if argc == 3 && argument_equals(arguments[1], b"display-surface-child") {
        let Some(parent_pid) = parse_pid_argument(arguments[2]) else { return Some(275); };
        return Some(display_termination_child(parent_pid));
    }
    if argc == 2 && argument_equals(arguments[1], b"background-quick") {
        let _ = write_all(STDOUT, b"SHINU_BACKGROUND_QUICK_OK\n");
        let _ = write_all(STDERR, b"SHINU_BACKGROUND_STDERR_OK\n");
        return Some(37);
    }
    if argc == 2 && argument_equals(arguments[1], b"background-stdin") {
        let mut byte = [0u8; 1];
        let result = shinu_userland::read(0, &mut byte);
        if result == 0 {
            let _ = write_all(STDOUT, b"SHINU_BACKGROUND_STDIN_EOF_OK\n");
            return Some(0);
        }
        return Some(38);
    }
    if argc == 2 && argument_equals(arguments[1], b"background-spin") {
        loop { core::hint::spin_loop(); }
    }
    if argc == 3 && argument_equals(arguments[1], b"race-exit-child") {
        let Some(parent_pid) = parse_pid_argument(arguments[2]) else {
            return Some(254);
        };
        if !process_supervision_notify_parent(parent_pid, b"R") {
            return Some(255);
        }
        for _ in 0..50_000 {
            core::hint::spin_loop();
        }
        return Some(43);
    }
    if argc == 2 && argument_equals(arguments[1], b"sleeping-child") {
        let _ = shinu_userland::sleep_millis(30_000);
        return Some(0);
    }
    if argc == 2 && argument_equals(arguments[1], b"short-sleeping-child") {
        let _ = shinu_userland::sleep_millis(1_500);
        return Some(0);
    }
    if argc == 2 && argument_equals(arguments[1], b"blocked-input-child") {
        let mut byte = [0u8; 1];
        let _ = shinu_userland::read(0, &mut byte);
        return Some(0);
    }
    if argc == 2 && argument_equals(arguments[1], b"blocked-pipe-read-child") {
        let mut byte = [0u8; 1];
        let _ = shinu_userland::read(0, &mut byte);
        return Some(0);
    }
    if argc == 3 && argument_equals(arguments[1], b"blocked-ipc-child") {
        let Some(parent_pid) = parse_pid_argument(arguments[2]) else { return Some(241); };
        // ipc_receive blocks only when at least one sender is authorized.
        if shinu_userland::ipc_allow(parent_pid) != 0 { return Some(253); }
        if !process_supervision_notify_parent(parent_pid, b"I") { return Some(242); }
        let mut message = [0u8; 64];
        let _ = shinu_userland::ipc_receive(&mut message, None, 0);
        return Some(0);
    }
    if argc == 3 && argument_equals(arguments[1], b"blocked-pipe-write-child") {
        let Some(parent_pid) = parse_pid_argument(arguments[2]) else { return Some(243); };
        if !process_supervision_notify_parent(parent_pid, b"W") { return Some(244); }
        let buffer = [0xA5u8; 256];
        loop {
            if shinu_userland::write_all(STDOUT, &buffer) < 0 {
                return Some(0);
            }
        }
    }
    if argc == 4 && argument_equals(arguments[1], b"authorization-child") {
        let Some(parent_pid) = parse_pid_argument(arguments[2]) else { return Some(248); };
        let Some(sibling_pid) = parse_pid_argument(arguments[3]) else { return Some(249); };
        // Stay alive until the parent has explicitly granted the reverse IPC
        // permission. Without this rendezvous, a fast remote child can finish
        // its negative authorization checks before the parent calls ipc_allow.
        if shinu_userland::ipc_allow(parent_pid) != 0 {
            return Some(253);
        }
        // Tell the parent that the reverse permission is installed and this
        // process is ready to receive its start message.
        if !process_supervision_notify_parent(parent_pid, b"R") {
            return Some(256);
        }
        let mut start_message = [0u8; 64];
        let mut start_sender = 0u64;
        if shinu_userland::ipc_receive(&mut start_message, Some(&mut start_sender), 0) != 1
            || start_sender != parent_pid
            || start_message[0] != b'G'
        {
            return Some(254);
        }
        let mut snapshot = shinu_userland::ProcessSnapshot::empty();
        if shinu_userland::process_snapshot(&mut snapshot) != 0 || snapshot.count != 0 {
            return Some(250);
        }
        if shinu_userland::terminate_child(parent_pid) != -10
            || shinu_userland::terminate_child(sibling_pid) != -10
            || shinu_userland::terminate_child(999_999) != -10
        {
            return Some(251);
        }
        if !process_supervision_notify_parent(parent_pid, b"A") {
            return Some(252);
        }
        return Some(0);
    }
    if argc == 3 && argument_equals(arguments[1], b"blocked-child-wait") {
        let Some(parent_pid) = parse_pid_argument(arguments[2]) else { return Some(245); };
        let argv0 = b"test.elf\0";
        let mode = b"short-sleeping-child\0";
        let argv = [argv0.as_ptr(), mode.as_ptr()];
        let grandchild = shinu_userland::spawn(b"/bin/test.elf", &argv);
        if grandchild <= 0 { return Some(246); }
        if !process_supervision_notify_parent(parent_pid, b"C") { return Some(247); }
        let mut status = 0i64;
        let _ = shinu_userland::wait(grandchild as u64, &mut status);
        return Some(0);
    }
    None
}

fn temporary_owner_process() -> i64 {
    let path = b"/.shinu-temp-owner";
    let descriptor = shinu_userland::create_temporary_file(path);
    if descriptor < 0 {
        return 240;
    }
    if shinu_userland::write_all(descriptor as u64, b"owned") != 5 {
        let _ = shinu_userland::close(descriptor as u64);
        return 241;
    }
    // Keep the descriptor open: process-exit cleanup must close it before unlinking.
    let _ = write_all(STDOUT, b"SHINU_TEMP_OWNER_READY\n");
    loop {
        core::hint::spin_loop();
    }
}

fn temporary_probe_process() -> i64 {
    let path = b"/.shinu-temp-owner";
    let read = shinu_userland::open(path, shinu_userland::OPEN_READ);
    let write = shinu_userland::open(path, shinu_userland::OPEN_WRITE);
    if read != -13 || write != -13 {
        if read >= 0 { let _ = shinu_userland::close(read as u64); }
        if write >= 0 { let _ = shinu_userland::close(write as u64); }
        let _ = write_all(STDERR, b"SHINU_TEMP_OTHER_PROCESS_OPEN_FAILED\n");
        return 243;
    }
    if shinu_userland::rename(path, b"/.shinu-temp-owner-renamed") != -16
        || shinu_userland::unlink(path) != -16
        || shinu_userland::copy(path, b"/.shinu-temp-owner-copy") != -16
    {
        let _ = write_all(STDERR, b"SHINU_TEMP_OTHER_PROCESS_MUTATION_FAILED\n");
        return 244;
    }
    let mut publication = shinu_userland::TemporaryPublicationResult::empty();
    if shinu_userland::publish_temporary_file(
        path,
        b"/.shinu-temp-owner-target",
        &mut publication,
    ) != -13
    {
        let _ = write_all(STDERR, b"SHINU_TEMP_OTHER_PROCESS_PUBLICATION_FAILED\n");
        return 245;
    }
    if shinu_userland::open(b"/.shinu-temp-owner-target", shinu_userland::OPEN_READ) != -2 {
        let _ = write_all(STDERR, b"SHINU_TEMP_OTHER_PROCESS_TARGET_CREATED\n");
        return 246;
    }
    let _ = write_all(STDOUT, b"SHINU_TEMP_OTHER_PROCESS_DENIED\n");
    0
}

fn temporary_descriptor_capacity_self_test() -> i64 {
    // Build the fixture in the test itself: first-boot JFS images do not
    // contain the FAT32 fixture files used by the general userland suite.
    let fixture_path = b"/.shinu-descriptor-capacity-fixture";
    let _ = shinu_userland::unlink(fixture_path);
    let fixture = shinu_userland::open(
        fixture_path,
        shinu_userland::OPEN_WRITE | shinu_userland::OPEN_CREATE,
    );
    if fixture < 3 || shinu_userland::close(fixture as u64) != 0 {
        let _ = shinu_userland::unlink(fixture_path);
        return 250;
    }

    let mut descriptors = [0u64; shinu_userland::MAX_USER_FILE_DESCRIPTORS];
    for descriptor in &mut descriptors {
        let opened = shinu_userland::open(fixture_path, shinu_userland::OPEN_READ);
        if opened < 3 {
            for existing in descriptors.iter().copied().filter(|value| *value != 0) {
                let _ = shinu_userland::close(existing);
            }
            let _ = shinu_userland::unlink(fixture_path);
            return 250;
        }
        *descriptor = opened as u64;
    }

    let path = b"/.shinu-descriptor-capacity";
    let _ = shinu_userland::unlink(path);
    let temporary = shinu_userland::create_temporary_file(path);
    let hidden_while_full = shinu_userland::open(path, shinu_userland::OPEN_READ) == -2;
    if temporary != -24 || !hidden_while_full {
        if temporary >= 3 {
            let _ = shinu_userland::close(temporary as u64);
            let _ = shinu_userland::discard_temporary_file(path);
        }
        for descriptor in descriptors { let _ = shinu_userland::close(descriptor); }
        let _ = shinu_userland::unlink(fixture_path);
        let _ = write_all(STDERR, b"SHINU_TEMP_DESCRIPTOR_CAPACITY_FAILED\n");
        return 251;
    }

    for descriptor in descriptors {
        if shinu_userland::close(descriptor) != 0 {
            let _ = shinu_userland::unlink(fixture_path);
            return 252;
        }
    }
    if shinu_userland::unlink(fixture_path) != 0 {
        return 254;
    }

    let descriptor = shinu_userland::create_temporary_file(path);
    if descriptor < 3 || shinu_userland::close(descriptor as u64) != 0
        || shinu_userland::discard_temporary_file(path) != 0
    {
        return 253;
    }
    let _ = write_all(STDOUT, b"SHINU_TEMP_DESCRIPTOR_CAPACITY_OK\n");
    0
}

fn publication_precondition_self_test() -> i64 {
    let collision_path = b"/.shinu-temp-collision";
    let _ = shinu_userland::unlink(collision_path);
    let collision_fd = shinu_userland::open(
        collision_path,
        shinu_userland::OPEN_WRITE | shinu_userland::OPEN_CREATE,
    );
    if collision_fd < 3
        || shinu_userland::write_all(collision_fd as u64, b"keep") != 4
        || shinu_userland::close(collision_fd as u64) != 0
        || shinu_userland::create_temporary_file(collision_path) != -17
    {
        let _ = write_all(STDERR, b"SHINU_TEMP_EXCLUSIVE_CREATE_FAILED\n");
        return 254;
    }
    let collision_read = shinu_userland::open(collision_path, shinu_userland::OPEN_READ);
    let mut collision_contents = [0u8; 4];
    if collision_read < 3
        || shinu_userland::read(collision_read as u64, &mut collision_contents) != 4
        || collision_contents != *b"keep"
        || shinu_userland::close(collision_read as u64) != 0
        || shinu_userland::unlink(collision_path) != 0
    {
        let _ = write_all(STDERR, b"SHINU_TEMP_COLLISION_CONTENT_CHANGED\n");
        return 255;
    }

    let stage = b"/.shinu-precondition-stage";
    let target = b"/.shinu-precondition-target";
    let _ = shinu_userland::unlink(stage);
    let _ = shinu_userland::unlink(target);
    let stage_fd = shinu_userland::create_temporary_file(stage);
    if stage_fd < 3 { return 256; }
    let mut publication = shinu_userland::TemporaryPublicationResult::empty();
    if shinu_userland::publish_temporary_file(stage, target, &mut publication) != -16 {
        let _ = shinu_userland::close(stage_fd as u64);
        return 257;
    }
    if shinu_userland::close(stage_fd as u64) != 0
        || shinu_userland::discard_temporary_file(stage) != 0
    {
        return 258;
    }

    // Use a target created by this test rather than assuming a fixture file
    // exists in every filesystem image (notably a freshly provisioned JFS root).
    let target_seed = shinu_userland::open(
        target,
        shinu_userland::OPEN_WRITE | shinu_userland::OPEN_CREATE,
    );
    if target_seed < 3 || shinu_userland::close(target_seed as u64) != 0 {
        return 259;
    }
    let target_fd = shinu_userland::open(target, shinu_userland::OPEN_READ);
    let stage_fd = shinu_userland::create_temporary_file(stage);
    if target_fd < 3 || stage_fd < 3 {
        if target_fd >= 3 { let _ = shinu_userland::close(target_fd as u64); }
        if stage_fd >= 3 {
            let _ = shinu_userland::close(stage_fd as u64);
            let _ = shinu_userland::discard_temporary_file(stage);
        }
        let _ = shinu_userland::unlink(target);
        return 259;
    }
    if shinu_userland::close(stage_fd as u64) != 0 {
        let _ = shinu_userland::close(target_fd as u64);
        let _ = shinu_userland::discard_temporary_file(stage);
        let _ = shinu_userland::unlink(target);
        return 260;
    }
    if shinu_userland::publish_temporary_file(stage, target, &mut publication) != -16 {
        let _ = shinu_userland::close(target_fd as u64);
        let _ = shinu_userland::discard_temporary_file(stage);
        let _ = shinu_userland::unlink(target);
        return 260;
    }
    let _ = shinu_userland::close(target_fd as u64);
    if shinu_userland::discard_temporary_file(stage) != 0 {
        let _ = shinu_userland::unlink(target);
        return 261;
    }

    let stage_fd = shinu_userland::create_temporary_file(stage);
    if stage_fd < 3 { return 262; }
    if shinu_userland::publish_temporary_file(stage, b"/bin", &mut publication) != -16 {
        let _ = shinu_userland::close(stage_fd as u64);
        return 263;
    }
    let _ = shinu_userland::close(stage_fd as u64);
    if shinu_userland::discard_temporary_file(stage) != 0 { return 264; }

    if shinu_userland::publish_temporary_file(stage, target, &mut publication) != -13 {
        return 265;
    }
    let stage_fd = shinu_userland::create_temporary_file(stage);
    if stage_fd < 3 { return 266; }
    let _ = shinu_userland::close(stage_fd as u64);
    if shinu_userland::publish_temporary_file(
        stage,
        b"/bin/.shinu-precondition-target",
        &mut publication,
    ) != -13
    {
        let _ = shinu_userland::discard_temporary_file(stage);
        return 267;
    }
    if shinu_userland::discard_temporary_file(stage) != 0 { return 268; }
    if shinu_userland::unlink(target) != 0 { return 269; }
    let _ = write_all(STDOUT, b"SHINU_PUBLICATION_PRECONDITIONS_OK\n");
    0
}

fn editor_oversized_fixture() -> i64 {
    const FILE_SIZE: usize = 65_537;
    // The test ELF has a single mapped user stack page. Keep this scratch
    // buffer small enough that the fixture itself cannot overflow that stack.
    const CHUNK_SIZE: usize = 256;
    let path = b"/.shinu-editor-oversized";
    let _ = shinu_userland::unlink(path);
    let descriptor = shinu_userland::open(
        path,
        shinu_userland::OPEN_WRITE | shinu_userland::OPEN_CREATE,
    );
    if descriptor < 3 { return 269; }
    let chunk = [b'X'; CHUNK_SIZE];
    let mut remaining = FILE_SIZE;
    while remaining > 0 {
        let count = remaining.min(CHUNK_SIZE);
        if shinu_userland::write_all(descriptor as u64, &chunk[..count]) != count as i64 {
            let _ = shinu_userland::close(descriptor as u64);
            return 270;
        }
        remaining -= count;
    }
    if shinu_userland::close(descriptor as u64) != 0 { return 271; }
    let _ = write_all(STDOUT, b"SHINU_EDITOR_OVERSIZED_FIXTURE_OK\n");
    0
}

fn editor_oversized_verify() -> i64 {
    const FILE_SIZE: usize = 65_537;
    let descriptor = shinu_userland::open(b"/.shinu-editor-oversized", shinu_userland::OPEN_READ);
    if descriptor < 3 { return 272; }
    let mut buffer = [0u8; 256];
    let mut total = 0usize;
    loop {
        let count = shinu_userland::read(descriptor as u64, &mut buffer);
        if count < 0 {
            let _ = shinu_userland::close(descriptor as u64);
            return 273;
        }
        if count == 0 { break; }
        let count = count as usize;
        if buffer[..count].iter().any(|byte| *byte != b'X') {
            let _ = shinu_userland::close(descriptor as u64);
            return 274;
        }
        total += count;
        if total > FILE_SIZE {
            let _ = shinu_userland::close(descriptor as u64);
            return 275;
        }
    }
    if shinu_userland::close(descriptor as u64) != 0 || total != FILE_SIZE { return 276; }
    let _ = write_all(STDOUT, b"SHINU_EDITOR_OVERSIZED_PRESERVED_OK\n");
    0
}

fn temporary_discard_self_test() -> i64 {
    let path = b"/.shinu-temp-discard";
    let descriptor = shinu_userland::create_temporary_file(path);
    if descriptor < 0 {
        return 244;
    }
    if shinu_userland::close(descriptor as u64) < 0 {
        return 245;
    }
    if shinu_userland::discard_temporary_file(path) != 0 {
        return 246;
    }
    if shinu_userland::open(path, shinu_userland::OPEN_READ) != -2 {
        return 247;
    }
    let _ = write_all(STDOUT, b"SHINU_TEMP_DISCARD_OK\n");
    0
}

fn temporary_cleanup_probe_process() -> i64 {
    let descriptor =
        shinu_userland::open(b"/.shinu-temp-owner", shinu_userland::OPEN_READ);
    if descriptor == -2 {
        let _ = write_all(STDOUT, b"SHINU_TEMP_CLEANUP_OK\n");
        return 0;
    }
    if descriptor >= 0 {
        let _ = shinu_userland::close(descriptor as u64);
    }
    let _ = write_all(STDERR, b"SHINU_TEMP_CLEANUP_FAILED\n");
    248
}



const TEMPORARY_CAPACITY_PATHS: [&[u8]; 16] = [
    b"/.shinu-cap-00",
    b"/.shinu-cap-01",
    b"/.shinu-cap-02",
    b"/.shinu-cap-03",
    b"/.shinu-cap-04",
    b"/.shinu-cap-05",
    b"/.shinu-cap-06",
    b"/.shinu-cap-07",
    b"/.shinu-cap-08",
    b"/.shinu-cap-09",
    b"/.shinu-cap-10",
    b"/.shinu-cap-11",
    b"/.shinu-cap-12",
    b"/.shinu-cap-13",
    b"/.shinu-cap-14",
    b"/.shinu-cap-15",
];

fn temporary_capacity_child() -> i64 {
    for path in TEMPORARY_CAPACITY_PATHS {
        let _ = shinu_userland::unlink(path);
        let descriptor = shinu_userland::create_temporary_file(path);
        if descriptor < 0 {
            let _ = write_all(STDERR, b"SHINU_TEMP_CAPACITY_CREATE_FAILED\n");
            return 257;
        }
        if shinu_userland::close(descriptor as u64) < 0 {
            return 258;
        }
    }

    let overflow_path = b"/.shinu-cap-overflow";
    let overflow = shinu_userland::create_temporary_file(overflow_path);
    if overflow != -28 {
        if overflow >= 0 {
            let _ = shinu_userland::close(overflow as u64);
            let _ = shinu_userland::discard_temporary_file(overflow_path);
        }
        let _ = write_all(STDERR, b"SHINU_TEMP_CAPACITY_LIMIT_FAILED\n");
        return 259;
    }
    if shinu_userland::open(overflow_path, shinu_userland::OPEN_READ) != -2 {
        let _ = write_all(STDERR, b"SHINU_TEMP_CAPACITY_LEFT_UNREGISTERED_FILE\n");
        return 260;
    }
    let _ = write_all(STDOUT, b"SHINU_TEMP_CAPACITY_FULL_OK\n");
    0
}

fn temporary_capacity_probe() -> i64 {
    for path in TEMPORARY_CAPACITY_PATHS {
        if shinu_userland::open(path, shinu_userland::OPEN_READ) != -2 {
            let _ = write_all(STDERR, b"SHINU_TEMP_CAPACITY_CLEANUP_FAILED\n");
            return 261;
        }
    }
    if shinu_userland::open(b"/.shinu-cap-overflow", shinu_userland::OPEN_READ) != -2 {
        return 262;
    }
    let _ = write_all(STDOUT, b"SHINU_TEMP_CAPACITY_CLEANUP_OK\n");
    0
}

fn editor_newline_fixture() -> i64 {
    let path = b"/.shinu-editor-newline.txt";
    let _ = shinu_userland::unlink(path);
    let descriptor = shinu_userland::open(
        path,
        shinu_userland::OPEN_WRITE | shinu_userland::OPEN_CREATE,
    );
    if descriptor < 0 {
        return 249;
    }
    let result = shinu_userland::write_all(descriptor as u64, b"first\r\nsecond");
    let close_result = shinu_userland::close(descriptor as u64);
    if result != 13 || close_result < 0 {
        return 250;
    }
    let _ = write_all(STDOUT, b"SHINU_EDITOR_NEWLINE_FIXTURE_OK\n");
    0
}

fn editor_newline_verify() -> i64 {
    let descriptor =
        shinu_userland::open(b"/.shinu-editor-newline.txt", shinu_userland::OPEN_READ);
    if descriptor < 0 {
        return 251;
    }
    let mut buffer = [0u8; 64];
    let count = shinu_userland::read(descriptor as u64, &mut buffer);
    let close_result = shinu_userland::close(descriptor as u64);
    if count != 20
        || &buffer[..count as usize] != b"first\r\nsecond\r\nthird"
        || close_result < 0
    {
        return 252;
    }
    let _ = write_all(STDOUT, b"SHINU_EDITOR_NEWLINE_PRESERVED_OK\n");
    0
}

fn permanent_file_owner_process() -> i64 {
    let path = b"/.shinu-permanent-owner";
    let _ = shinu_userland::unlink(path);
    let descriptor = shinu_userland::open(
        path,
        shinu_userland::OPEN_WRITE | shinu_userland::OPEN_CREATE,
    );
    if descriptor < 0 {
        return 253;
    }
    if shinu_userland::write_all(descriptor as u64, b"permanent") != 9 {
        let _ = shinu_userland::close(descriptor as u64);
        return 254;
    }
    let _ = write_all(STDOUT, b"SHINU_PERMANENT_OWNER_READY\n");
    loop {
        core::hint::spin_loop();
    }
}

fn permanent_file_probe_process() -> i64 {
    let descriptor =
        shinu_userland::open(b"/.shinu-permanent-owner", shinu_userland::OPEN_READ);
    if descriptor < 0 {
        return 255;
    }
    let mut buffer = [0u8; 16];
    let count = shinu_userland::read(descriptor as u64, &mut buffer);
    let close_result = shinu_userland::close(descriptor as u64);
    if count != 9 || &buffer[..9] != b"permanent" || close_result < 0 {
        return 256;
    }
    let _ = write_all(STDOUT, b"SHINU_PERMANENT_FILE_SURVIVED_OK\n");
    0
}

fn power_probe_child() -> i64 {
    let result = shinu_userland::power_transition(true);
    if result == -13 {
        let _ = write_all(STDOUT, b"SHINU_POWER_CHILD_UNAUTHORIZED=1\n");
    } else {
        let _ = write_all(STDERR, b"SHINU_POWER_CHILD_AUTHORIZATION_FAILED\n");
        return 270;
    }
    if shinu_userland::sleep_millis(8_000) != 0 {
        let _ = write_all(STDERR, b"SHINU_POWER_CHILD_SLEEP_FAILED\n");
        return 271;
    }
    let _ = write_all(STDOUT, b"SHINU_POWER_CHILD_DONE=1\n");
    0
}

fn display_foreign_child(handle: u64) -> i64 {
    // The parent already owns its per-process maximum. A different process
    // must still be able to use its own independent quota.
    let owned = match shinu_userland::display_surface_create(1, 1, 0, 0) {
        Ok(handle) => handle,
        Err(error) => return error,
    };
    if shinu_userland::display_surface_destroy(owned) != 0 {
        return 299;
    }
    if shinu_userland::display_surface_destroy(handle) == -13 {
        let _ = write_all(STDOUT, b"SHINU_DISPLAY_FOREIGN_HANDLE_DENIED\n");
        0
    } else {
        let _ = write_all(STDERR, b"SHINU_DISPLAY_FOREIGN_HANDLE_ACCEPTED\n");
        263
    }
}

fn display_termination_child(parent_pid: u64) -> i64 {
    let info = match shinu_userland::display_info() {
        Ok(info) => info,
        Err(error) => return error,
    };
    let x = info.width as i32 - 24;
    let y = info.height as i32 - 24;
    let mut surface = match shinu_userland::graphics::Surface::create(16, 16, x, y) {
        Ok(surface) => surface,
        Err(error) => return error,
    };
    surface.canvas_mut().clear(0x0000_00FF);
    if let Err(error) = surface.present() { return error; }
    if !process_supervision_notify_parent(parent_pid, b"D") { return 270; }
    loop {
        if shinu_userland::sleep_millis(1_000) < 0 { return 271; }
    }
}

fn display_normal_exit_child(parent_pid: u64) -> i64 {
    let info = match shinu_userland::display_info() {
        Ok(info) => info,
        Err(error) => return error,
    };
    let mut surface = match shinu_userland::graphics::Surface::create(
        16, 16, info.width as i32 - 24, info.height as i32 - 24,
    ) {
        Ok(surface) => surface,
        Err(error) => return error,
    };
    surface.canvas_mut().clear(0x00FF_FF00);
    if let Err(error) = surface.present() { return error; }
    // Prove normal process teardown is authoritative even when Drop cannot
    // release the kernel-owned surface.
    core::mem::forget(surface);
    if shinu_userland::ipc_allow(parent_pid) != 0 { return 294; }
    if !process_supervision_notify_parent(parent_pid, b"N") { return 295; }

    // Keep the yellow surface committed until QMP has verified the scanout
    // pixel. The parent relays the host acknowledgement over IPC.
    let mut release = [0u8; 1];
    let mut sender = 0u64;
    if shinu_userland::ipc_receive(&mut release, Some(&mut sender), 0) != 1
        || sender != parent_pid
        || release[0] != b'G'
    {
        return 296;
    }
    0
}

fn display_fault_child(parent_pid: u64) -> i64 {
    let info = match shinu_userland::display_info() {
        Ok(info) => info,
        Err(error) => return error,
    };
    let mut surface = match shinu_userland::graphics::Surface::create(
        16, 16, info.width as i32 - 24, info.height as i32 - 24,
    ) {
        Ok(surface) => surface,
        Err(error) => return error,
    };
    surface.canvas_mut().clear(0x00FF_00FF);
    if let Err(error) = surface.present() { return error; }
    if shinu_userland::ipc_allow(parent_pid) != 0 { return 288; }
    if !process_supervision_notify_parent(parent_pid, b"F") { return 289; }

    // Keep the surface committed until the parent confirms that the host-side
    // QMP framebuffer assertion has observed it. This is a real test barrier,
    // not a timing guess: the host releases the child only after the magenta
    // pixel is present in scanout.
    let mut release = [0u8; 1];
    let mut sender = 0u64;
    if shinu_userland::ipc_receive(&mut release, Some(&mut sender), 0) != 1
        || sender != parent_pid
        || release[0] != b'G'
    {
        return 290;
    }

    // Deliberately fault this ring-3 task after its surface was visible. The
    // kernel must reclaim the surface without relying on Rust Drop.
    unsafe {
        let _ = core::ptr::read_volatile(0x0000_7FFF_FFFF_F000usize as *const u8);
    }
    291
}

fn display_no_device_self_test() -> i64 {
    if !matches!(shinu_userland::display_info(), Err(-19)) {
        return 283;
    }
    if !matches!(shinu_userland::display_surface_create(1, 1, 0, 0), Err(-19)) {
        return 284;
    }
    let pixels = [0u32; 1];
    let damage = [shinu_userland::display_abi::SurfaceDamageRect {
        x: 0,
        y: 0,
        width: 1,
        height: 1,
    }];
    if shinu_userland::display_surface_present(1, &pixels, &damage) != -19
        || shinu_userland::display_surface_destroy(1) != -19 {
        return 285;
    }
    let _ = write_all(STDOUT, b"SHINU_DISPLAY_NO_DEVICE_OK\n");
    0
}

fn display_self_test() -> i64 {
    if raw_syscall(44, 0, 40) != -14 || raw_syscall(46, 0, 0) != -14 {
        let _ = write_all(STDERR, b"SHINU_DISPLAY_INVALID_POINTER_ACCEPTED\n");
        return 264;
    }
    let info = match shinu_userland::display_info() {
        Ok(info) => info,
        Err(error) => {
            let _ = write_all(STDERR, b"SHINU_DISPLAY_INFO_FAILED\n");
            return error;
        }
    };
    if info.width < 200
        || info.height < 180
        || info.pixel_format != 1
        || info.version != shinu_userland::display_abi::DISPLAY_ABI_VERSION
    {
        let _ = write_all(STDERR, b"SHINU_DISPLAY_INFO_INVALID\n");
        return 260;
    }
    let mut info_buffer = info;
    if raw_syscall(44, &mut info_buffer as *mut _ as u64, 39) != -22
        || raw_syscall(44, &mut info_buffer as *mut _ as u64, 41) != -22
    {
        return 277;
    }
    fn make_present_request(
        handle: u64,
        buffer_ptr: u64,
        buffer_length: u64,
        damage: shinu_userland::display_abi::SurfaceDamageRect,
    ) -> shinu_userland::display_abi::SurfacePresentRequest {
        let mut damages = [
            shinu_userland::display_abi::SurfaceDamageRect::default();
            shinu_userland::display_abi::MAX_DAMAGE_RECTS
        ];
        damages[0] = damage;
        shinu_userland::display_abi::SurfacePresentRequest {
            version: shinu_userland::display_abi::DISPLAY_ABI_VERSION,
            size: core::mem::size_of::<shinu_userland::display_abi::SurfacePresentRequest>() as u32,
            handle,
            buffer_ptr,
            buffer_length,
            damage_count: 1,
            damages,
            ..shinu_userland::display_abi::SurfacePresentRequest::default()
        }
    }
    let client_pixels = [0u32; 4];
    let unit_damage = shinu_userland::display_abi::SurfaceDamageRect {
        x: 0,
        y: 0,
        width: 1,
        height: 1,
    };
    let valid_request = make_present_request(1, client_pixels.as_ptr() as u64, 16, unit_damage);
    let malformed_version = shinu_userland::display_abi::SurfacePresentRequest {
        version: 1,
        ..valid_request
    };
    if raw_syscall4(46, &malformed_version as *const _ as u64, 0, 0, 0) != -22 {
        return 278;
    }
    let malformed_size = shinu_userland::display_abi::SurfacePresentRequest {
        size: (core::mem::size_of::<shinu_userland::display_abi::SurfacePresentRequest>() - 1) as u32,
        ..valid_request
    };
    let oversized_size = shinu_userland::display_abi::SurfacePresentRequest {
        size: (core::mem::size_of::<shinu_userland::display_abi::SurfacePresentRequest>() + 1) as u32,
        ..valid_request
    };
    if raw_syscall4(46, &malformed_size as *const _ as u64, 0, 0, 0) != -22
        || raw_syscall4(46, &oversized_size as *const _ as u64, 0, 0, 0) != -22
    {
        return 279;
    }
    if !matches!(shinu_userland::display_surface_create(0, 1, 0, 0), Err(-22))
        || !matches!(
            shinu_userland::display_surface_create(u32::MAX, u32::MAX, 0, 0),
            Err(-22)
        ) {
        return 280;
    }
    let mut bottom = match shinu_userland::graphics::Surface::create(80, 60, 40, 80) {
        Ok(surface) => surface,
        Err(error) => return error,
    };
    bottom.canvas_mut().clear(0x00FF_0000);
    if let Err(error) = bottom.present() { return error; }

    let mut top = match shinu_userland::graphics::Surface::create(80, 60, 70, 100) {
        Ok(surface) => surface,
        Err(error) => return error,
    };
    top.canvas_mut().clear(0x0000_FF00);
    top.canvas_mut().draw_text(40, 10, "SHINU", 0x00FF_FFFF);
    top.canvas_mut().line(i32::MIN, i32::MIN, i32::MAX, i32::MAX, 0x00FF_FFFF);
    if let Err(error) = top.present() { return error; }

    // Two disjoint commits must preserve pixels outside each submitted region.
    top.canvas_mut().fill_rect(4, 4, 8, 8, 0x0000_00FF);
    if let Err(error) = top.present() { return error; }
    top.canvas_mut().fill_rect(60, 40, 5, 5, 0x00FF_0000);
    if let Err(error) = top.present() { return error; }

    // Force the kernel console to scroll while application surfaces remain
    // visible. The console must update its base layer without overwriting the
    // committed application pixels above it.
    for _ in 0..(info.height / 12 + 4) {
        let _ = write_all(STDOUT, b"DESK01 SCROLL REGRESSION\n");
    }
    let _ = write_all(STDOUT, b"SHINU_DISPLAY_SCROLL_STAGE_OK\n");
    let _ = write_all(STDOUT, b"SHINU_DISPLAY_STAGE_DAMAGE\n");
    if shinu_userland::sleep_millis(1_000) != 0 { return 286; }

    // A later overlapping commit must replace only its own subregion.
    top.canvas_mut().fill_rect(6, 6, 4, 4, 0x00FF_FF00);
    if let Err(error) = top.present() { return error; }
    let _ = write_all(STDOUT, b"SHINU_DISPLAY_STAGE_OVERLAP\n");
    if shinu_userland::sleep_millis(1_000) != 0 { return 287; }

    let foreign_handle = match shinu_userland::display_surface_create(2, 2, 160, 100) {
        Ok(handle) => handle, Err(error) => return error,
    };
    let committed_pixels = [0x0000_00FFu32; 4];
    let valid_initial_commit = make_present_request(
        foreign_handle,
        committed_pixels.as_ptr() as u64,
        16,
        shinu_userland::display_abi::SurfaceDamageRect {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
        },
    );
    if raw_syscall4(46, &valid_initial_commit as *const _ as u64, 0, 0, 0) != 0 {
        return 300;
    }
    let invalid_damage = make_present_request(
        foreign_handle,
        client_pixels.as_ptr() as u64,
        16,
        shinu_userland::display_abi::SurfaceDamageRect {
            x: 0,
            y: 0,
            width: 0,
            height: 1,
        },
    );
    if raw_syscall4(46, &invalid_damage as *const _ as u64, 0, 0, 0) != -22 {
        return 281;
    }
    let inaccessible_buffer = shinu_userland::display_abi::SurfacePresentRequest {
        buffer_ptr: 0x0000_7FFF_FFFF_F000,
        damages: [unit_damage; shinu_userland::display_abi::MAX_DAMAGE_RECTS],
        ..invalid_damage
    };
    if raw_syscall4(46, &inaccessible_buffer as *const _ as u64, 0, 0, 0) != -14 {
        return 282;
    }
    // Reserve and release two adjacent pages first so the one-page
    // mapping below has a guaranteed unmapped successor.
    let guard = match shinu_userland::vm_map(8192, 3) {
        Ok(guard) => guard,
        Err(error) => return error,
    };
    if shinu_userland::vm_unmap(guard, 8192).is_err() { return 303; }
    let page = match shinu_userland::vm_map(4096, 3) {
        Ok(page) => page,
        Err(error) => return error,
    };
    let crossing_page = make_present_request(
        foreign_handle,
        page.as_ptr() as u64 + 4090,
        16,
        shinu_userland::display_abi::SurfaceDamageRect {
            x: 0,
            y: 0,
            width: 1,
            height: 2,
        },
    );
    let crossing_result = raw_syscall4(46, &crossing_page as *const _ as u64, 0, 0, 0);
    let crossing_full_width = make_present_request(
        foreign_handle,
        page.as_ptr() as u64 + 4088,
        16,
        shinu_userland::display_abi::SurfaceDamageRect {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
        },
    );
    let crossing_full_width_result =
        raw_syscall4(46, &crossing_full_width as *const _ as u64, 0, 0, 0);
    if shinu_userland::vm_unmap(page, 4096).is_err()
        || crossing_result != -14
        || crossing_full_width_result != -14
    {
        return 302;
    }
    let _ = write_all(STDOUT, b"SHINU_DISPLAY_INVALID_UPDATE_REJECTED\n");
    if shinu_userland::sleep_millis(1_000) != 0 { return 301; }
    let extra = match shinu_userland::graphics::Surface::create(1, 1, 0, 0) {
        Ok(surface) => surface, Err(error) => return error,
    };
    // The display ABI advertises the authoritative per-process quota. Fill
    // the remaining slots instead of assuming that three surfaces exhaust it.
    let mut quota_handles = [0u64; 128];
    let mut quota_count = 0usize;
    loop {
        match shinu_userland::display_surface_create(1, 1, 0, 0) {
            Ok(handle) => {
                if quota_count == quota_handles.len() {
                    let _ = shinu_userland::display_surface_destroy(handle);
                    for existing in quota_handles[..quota_count].iter().copied() {
                        let _ = shinu_userland::display_surface_destroy(existing);
                    }
                    return 265;
                }
                quota_handles[quota_count] = handle;
                quota_count += 1;
            }
            Err(-28) => break,
            Err(error) => {
                for existing in quota_handles[..quota_count].iter().copied() {
                    let _ = shinu_userland::display_surface_destroy(existing);
                }
                return error;
            }
        }
    }
    let expected_quota_handles = info.max_surfaces_per_process.saturating_sub(4) as usize;
    if quota_count != expected_quota_handles {
        for existing in quota_handles[..quota_count].iter().copied() {
            let _ = shinu_userland::display_surface_destroy(existing);
        }
        return 265;
    }
    for handle in quota_handles[..quota_count].iter().copied() {
        if shinu_userland::display_surface_destroy(handle) != 0 {
            return 265;
        }
    }
    let mut handle_argument = [0u8; 21];
    write_pid_argument(foreign_handle, &mut handle_argument);
    let child_arguments = [
        b"test.elf\0".as_ptr(),
        b"display-foreign-child\0".as_ptr(),
        handle_argument.as_ptr(),
    ];
    let child = shinu_userland::spawn(b"/bin/test.elf", &child_arguments);
    if child <= 0 { return 267; }
    let mut child_status = -1i64;
    if shinu_userland::wait(child as u64, &mut child_status) != 0 || child_status != 0 {
        return 268;
    }
    if shinu_userland::display_surface_destroy(foreign_handle) != 0
        || shinu_userland::display_surface_destroy(foreign_handle) != -9 {
        return 269;
    }
    drop(extra);
    let mut quota_recovery = match shinu_userland::graphics::Surface::create(1, 1, 0, 0) {
        Ok(surface) => surface,
        Err(error) => return error,
    };
    quota_recovery.canvas_mut().put_pixel(0, 0, 0x0000_FFFF);
    if let Err(error) = quota_recovery.present() { return error; }
    if let Err(error) = quota_recovery.destroy() { return error; }

    let _ = write_all(STDOUT, b"SHINU_DISPLAY_STAGE_COMPOSED\n");
    if shinu_userland::sleep_millis(1200) != 0 { return 261; }

    if let Err(error) = top.destroy() { return error; }
    let _ = write_all(STDOUT, b"SHINU_DISPLAY_STAGE_RESTORED\n");
    if shinu_userland::sleep_millis(1200) != 0 { return 262; }

    if let Err(error) = bottom.destroy() { return error; }
    let _ = write_all(STDOUT, b"SHINU_DISPLAY_STAGE_CONSOLE\n");

    let parent_pid = shinu_userland::getpid() as u64;
    let child = process_supervision_spawn(
        b"display-surface-child\0", Some(parent_pid), None, None,
    );
    if child <= 0 || shinu_userland::ipc_allow(child as u64) != 0
        || !process_supervision_wait_marker(child as u64, b'D') {
        if child > 0 { let _ = process_supervision_cancel_and_wait(child as u64); }
        return 272;
    }
    let _ = write_all(STDOUT, b"SHINU_DISPLAY_TERMINATION_STAGE_VISIBLE\n");
    if shinu_userland::sleep_millis(1_500) != 0 { return 276; }
    if shinu_userland::terminate_child(child as u64) != 0 { return 273; }
    let mut child_status = 0i64;
    if shinu_userland::wait(child as u64, &mut child_status) != 0 || child_status != -125 {
        return 274;
    }
    let _ = write_all(STDOUT, b"SHINU_DISPLAY_TERMINATION_STAGE_RESTORED\n");

    // Hold the next display stage until the host has observed the restored
    // console. Without this barrier, the following yellow surface can be
    // presented before QMP samples the post-termination framebuffer.
    let mut termination_restore_ack = [0u8; 1];
    if shinu_userland::read(0, &mut termination_restore_ack) != 1 {
        return 318;
    }

    let child = process_supervision_spawn(
        b"display-surface-exit-child\0", Some(parent_pid), None, None,
    );
    if child <= 0 || shinu_userland::ipc_allow(child as u64) != 0
        || !process_supervision_wait_marker(child as u64, b'N') {
        if child > 0 { let _ = process_supervision_cancel_and_wait(child as u64); }
        return 297;
    }
    let _ = write_all(STDOUT, b"SHINU_DISPLAY_EXIT_STAGE_VISIBLE\n");

    // QMP returns a newline only after the host has verified the yellow
    // framebuffer pixel. Release the child only after that acknowledgement.
    let mut release = [0u8; 1];
    if shinu_userland::read(0, &mut release) != 1
        || shinu_userland::ipc_send(child as u64, b"G") != 1
    {
        return 298;
    }
    let _ = write_all(STDOUT, b"SHINU_DISPLAY_EXIT_RELEASE_SENT\n");
    let mut exit_status = -1i64;
    if shinu_userland::wait(child as u64, &mut exit_status) != 0 || exit_status != 0 {
        return 299;
    }
    let _ = write_all(STDOUT, b"SHINU_DISPLAY_EXIT_STAGE_RESTORED\n");

    // Do not let the next magenta fault surface race the host's assertion
    // that normal-exit cleanup restored the console beneath the yellow one.
    let mut restore_ack = [0u8; 1];
    if shinu_userland::read(0, &mut restore_ack) != 1 {
        return 317;
    }
    let _ = write_all(STDOUT, b"SHINU_DISPLAY_EXIT_RESTORE_RELEASE_SENT\n");

    let child = process_supervision_spawn(
        b"display-surface-fault-child\0", Some(parent_pid), None, None,
    );
    if child <= 0 || shinu_userland::ipc_allow(child as u64) != 0
        || !process_supervision_wait_marker(child as u64, b'F') {
        if child > 0 { let _ = process_supervision_cancel_and_wait(child as u64); }
        return 292;
    }
    let _ = write_all(STDOUT, b"SHINU_DISPLAY_FAULT_STAGE_VISIBLE\n");

    // QMP returns a newline only after the host has verified the framebuffer
    // pixel. Relay that acknowledgement to the child before allowing the
    // deliberate fault to proceed.
    let mut release = [0u8; 1];
    if shinu_userland::read(0, &mut release) != 1
        || shinu_userland::ipc_send(child as u64, b"G") != 1
    {
        return 293;
    }
    let _ = write_all(STDOUT, b"SHINU_DISPLAY_FAULT_RELEASE_SENT\n");

    let mut fault_status = 0i64;
    if shinu_userland::wait(child as u64, &mut fault_status) != 0 || fault_status >= 0 {
        return 295;
    }
    let _ = write_all(STDOUT, b"SHINU_DISPLAY_FAULT_STAGE_RESTORED\n");

    // Exercise the actual syscall/registry path using the current ABI limits.
    // The byte cap is checked before allocation, so this oversized request is
    // safe even though the supported per-surface budget is now 256 MiB.
    let oversized_width = info.max_surface_bytes / (4 * 1024) + 1;
    if !matches!(
        shinu_userland::display_surface_create(oversized_width, 1024, 0, 0),
        Err(-22)
    ) {
        return 309;
    }
    let large_first = match shinu_userland::display_surface_create(
        1024, 1024, 4096, 4096,
    ) {
        Ok(handle) => handle,
        Err(error) => return error,
    };
    let large_second = match shinu_userland::display_surface_create(
        1024, 1024, 4096, 4096,
    ) {
        Ok(handle) => handle,
        Err(error) => {
            let _ = shinu_userland::display_surface_destroy(large_first);
            return error;
        }
    };
    // Two 4 MiB surfaces are well below the current 1 GiB process budget.
    let small_after_large = match shinu_userland::display_surface_create(1, 1, 0, 0) {
        Ok(handle) => handle,
        Err(error) => {
            let _ = shinu_userland::display_surface_destroy(large_first);
            let _ = shinu_userland::display_surface_destroy(large_second);
            return error;
        }
    };
    if shinu_userland::display_surface_destroy(small_after_large) != 0
        || shinu_userland::display_surface_destroy(large_first) != 0
        || shinu_userland::display_surface_destroy(large_second) != 0
    {
        return 315;
    }
    let recovered = match shinu_userland::display_surface_create(1, 1, 0, 0) {
        Ok(handle) => handle,
        Err(error) => return error,
    };
    if shinu_userland::display_surface_destroy(recovered) != 0 {
        return 316;
    }
    let _ = write_all(STDOUT, b"SHINU_DISPLAY_QUOTAS_OK\n");
    0
}

fn input_focus_send_to_parent(parent_pid: u64, message: &[u8]) -> bool {
    for _ in 0..100 {
        let result = shinu_userland::ipc_send(parent_pid, message);
        if result == message.len() as i64 {
            return true;
        }
        if result != -13 && result != -11 {
            return false;
        }
        if shinu_userland::sleep_millis(1) < 0 {
            return false;
        }
    }
    false
}

fn input_focus_child_one(parent_pid: u64) -> i64 {
    use shinu_userland::input::{
        self, InputKeyCode, INPUT_EVENT_KEY, INPUT_EVENT_PRESSED,
    };
    if shinu_userland::ipc_allow(parent_pid) != 0
        || !input_focus_send_to_parent(parent_pid, b"ready")
    {
        return 300;
    }
    let mut go = [0u8; 1];
    let mut sender = 0u64;
    if shinu_userland::ipc_receive(&mut go, Some(&mut sender), 0) != 1
        || sender != parent_pid
        || go[0] != b'g'
    {
        return 301;
    }
    let event = match input::read_event(false) {
        Ok(event) => event,
        Err(error) => {
            write_debug_i64(b"SHINU_INPUT_FOCUS_CHILD1_READ_ERROR=", error);
            return 302;
        }
    };
    if event.kind != INPUT_EVENT_KEY
        || event.key_code != InputKeyCode::F2 as u16
        || event.ascii != 0
        || event.flags & INPUT_EVENT_PRESSED == 0
    {
        write_debug_i64(b"SHINU_INPUT_FOCUS_CHILD1_EVENT_KIND=", event.kind as i64);
        write_debug_i64(b"SHINU_INPUT_FOCUS_CHILD1_EVENT_KEY=", event.key_code as i64);
        write_debug_i64(b"SHINU_INPUT_FOCUS_CHILD1_EVENT_FLAGS=", event.flags as i64);
        return 303;
    }
    if shinu_userland::ipc_send(parent_pid, &event.focus_generation.to_le_bytes()) != 8 {
        write_debug_i64(b"SHINU_INPUT_FOCUS_CHILD1_SEND_GENERATION=", -1);
        return 304;
    }
    let _ = write_all(STDOUT, b"SHINU_INPUT_FOCUS_STALE_READY\n");
    if shinu_userland::ipc_send(parent_pid, b"parked") != 6 {
        return 305;
    }
    let mut resume = [0u8; 5];
    let mut resume_sender = 0u64;
    if shinu_userland::ipc_receive(&mut resume, Some(&mut resume_sender), 0) != 5
        || resume_sender != parent_pid
        || &resume != b"check"
    {
        return 306;
    }
    if input::read_event(true) != Err(-13) {
        return 307;
    }
    if shinu_userland::ipc_send(parent_pid, b"revoked") != 7 {
        return 308;
    }
    0
}

fn input_focus_child_two(parent_pid: u64) -> i64 {
    use shinu_userland::input::{
        self, InputKeyCode, INPUT_EVENT_KEY, INPUT_EVENT_PRESSED,
    };
    let process_id = shinu_userland::getpid();
    if process_id <= 0 || shinu_userland::ipc_allow(parent_pid) != 0 {
        return 311;
    }
    let focus_read = input::read_event(true);
    if focus_read != Err(-13) {
        match focus_read {
            Ok(event) => {
                write_debug_i64(b"SHINU_INPUT_FOCUS_CHILD2_READ_KIND=", event.kind as i64);
                write_debug_i64(b"SHINU_INPUT_FOCUS_CHILD2_READ_KEY=", event.key_code as i64);
            }
            Err(error) => write_debug_i64(b"SHINU_INPUT_FOCUS_CHILD2_READ_ERROR=", error),
        }
        return 312;
    }
    if !input_focus_send_to_parent(parent_pid, b"denied") {
        let _ = write_all(STDERR, b"SHINU_INPUT_FOCUS_CHILD2_DENIED_SEND_FAILED\n");
        return 312;
    }
    let mut previous_generation = [0u8; 8];
    let mut sender = 0u64;
    if shinu_userland::ipc_receive(&mut previous_generation, Some(&mut sender), 0) != 8
        || sender != parent_pid
    {
        return 313;
    }
    let previous_generation = u64::from_le_bytes(previous_generation);
    let _ = write_all(STDOUT, b"SHINU_INPUT_FOCUS_CHILD2_READY\n");
    let event = match input::read_event(false) {
        Ok(event) => event,
        Err(_) => return 314,
    };
    if event.kind != INPUT_EVENT_KEY
        || event.key_code != InputKeyCode::F4 as u16
        || event.ascii != 0
        || event.flags & INPUT_EVENT_PRESSED == 0
        || event.focus_generation <= previous_generation
    {
        return 315;
    }
    if shinu_userland::ipc_send(parent_pid, &event.focus_generation.to_le_bytes()) != 8 {
        return 316;
    }
    if input::read_event(false) != Err(-13)
        || shinu_userland::ipc_send(parent_pid, b"revoked") != 7
    {
        return 317;
    }
    let mut resume = [0u8; 5];
    let mut resume_sender = 0u64;
    if shinu_userland::ipc_receive(&mut resume, Some(&mut resume_sender), 0) != 5
        || resume_sender != parent_pid
        || &resume != b"again"
    {
        return 318;
    }
    let info = match input::info() {
        Ok(info) => info,
        Err(_) => return 319,
    };
    if info.flags & shinu_userland::input::INPUT_INFO_FOCUSED == 0
        || input::read_event(true) != Err(-11)
        || shinu_userland::ipc_send(parent_pid, b"exit") != 4
    {
        return 320;
    }
    0
}

fn input_focus_test_failed(stage: u8) -> bool {
    let digits = [b'0' + stage / 10, b'0' + stage % 10, b'\n'];
    let _ = write_all(STDOUT, b"SHINU_INPUT_FOCUS_FAIL_");
    let _ = write_all(STDOUT, &digits);
    false
}

fn run_input_focus_switch_self_test() -> bool {
    let parent_pid = shinu_userland::getpid();
    if parent_pid <= 0 { return input_focus_test_failed(1); }
    let mut parent_argument = [0u8; 21];
    write_pid_argument(parent_pid as u64, &mut parent_argument);

    // The kernel deliberately has a small fixed task table. Keep the focus
    // test within that bound by running the two independent children in
    // sequence rather than requiring two additional task slots at once.
    let child_one_arguments = [
        b"test.elf\0".as_ptr(),
        b"input-focus-child-one\0".as_ptr(),
        parent_argument.as_ptr(),
    ];
    let child_one = shinu_userland::spawn(b"/bin/test.elf", &child_one_arguments);
    if child_one <= 0 {
        write_debug_i64(b"SHINU_INPUT_FOCUS_CHILD1_SPAWN_ERROR=", child_one);
        return input_focus_test_failed(2);
    }
    if shinu_userland::ipc_allow(child_one as u64) != 0 {
        return input_focus_test_failed(3);
    }

    let mut message = [0u8; 16];
    let mut sender = 0u64;
    if shinu_userland::ipc_receive(&mut message, Some(&mut sender), 0) != 5
        || sender != child_one as u64
        || &message[..5] != b"ready"
    {
        return input_focus_test_failed(4);
    }
    if shinu_userland::input::set_focus(child_one as u64) != 0
        || shinu_userland::ipc_send(child_one as u64, b"g") != 1
    {
        return input_focus_test_failed(5);
    }
    let _ = write_all(STDOUT, b"SHINU_INPUT_FOCUS_CHILD1_READY\n");

    let mut child_one_generation = None;
    let mut child_one_parked = false;
    for _ in 0..2 {
        let mut message = [0u8; 16];
        let mut sender = 0u64;
        let length = shinu_userland::ipc_receive(&mut message, Some(&mut sender), 0);
        if sender == child_one as u64 && length == 8 {
            let mut raw = [0u8; 8];
            raw.copy_from_slice(&message[..8]);
            child_one_generation = Some(u64::from_le_bytes(raw));
        } else if sender == child_one as u64 && length == 6
            && &message[..6] == b"parked"
        {
            child_one_parked = true;
        } else {
            write_debug_i64(b"SHINU_INPUT_FOCUS_RECEIVE_LENGTH=", length);
            write_debug_i64(b"SHINU_INPUT_FOCUS_RECEIVE_SENDER=", sender as i64);
            write_debug_i64(b"SHINU_INPUT_FOCUS_EXPECTED_SENDER=", child_one as i64);
            if length > 0 && (length as usize) <= message.len() {
                let _ = write_all(STDOUT, b"SHINU_INPUT_FOCUS_RECEIVE_PAYLOAD=");
                let _ = write_all(STDOUT, &message[..length as usize]);
                let _ = write_all(STDOUT, b"\n");
            }
            return input_focus_test_failed(6);
        }
    }
    let Some(child_one_generation) = child_one_generation else {
        return input_focus_test_failed(7);
    };
    if !child_one_parked {
        return input_focus_test_failed(8);
    }

    // F3 is queued while child one owns focus. Reclaiming focus invalidates
    // that generation; child two must never observe the stale event.
    if shinu_userland::sleep_millis(500) < 0
        || shinu_userland::input::set_focus(parent_pid as u64) != 0
        || shinu_userland::ipc_send(child_one as u64, b"check") != 5
    {
        return input_focus_test_failed(9);
    }
    let mut message = [0u8; 16];
    let mut sender = 0u64;
    if shinu_userland::ipc_receive(&mut message, Some(&mut sender), 0) != 7
        || sender != child_one as u64
        || &message[..7] != b"revoked"
    {
        return input_focus_test_failed(10);
    }
    let mut child_one_status = -1i64;
    if shinu_userland::wait(child_one as u64, &mut child_one_status) != 0
        || child_one_status != 0
    {
        return input_focus_test_failed(11);
    }

    // Spawn the second child only after the first has been reaped so the
    // test does not depend on spare slots beyond the scheduler's fixed bound.
    let child_two_arguments = [
        b"test.elf\0".as_ptr(),
        b"input-focus-child-two\0".as_ptr(),
        parent_argument.as_ptr(),
    ];
    let child_two = shinu_userland::spawn(b"/bin/test.elf", &child_two_arguments);
    if child_two <= 0 { return input_focus_test_failed(12); }
    if shinu_userland::ipc_allow(child_two as u64) != 0 {
        return input_focus_test_failed(13);
    }

    let mut message = [0u8; 16];
    let mut sender = 0u64;
    let denied_length = shinu_userland::ipc_receive(&mut message, Some(&mut sender), 0);
    if denied_length != 6 || sender != child_two as u64 || &message[..6] != b"denied" {
        write_debug_i64(b"SHINU_INPUT_FOCUS_DENIED_LENGTH=", denied_length);
        write_debug_i64(b"SHINU_INPUT_FOCUS_DENIED_SENDER=", sender as i64);
        write_debug_i64(b"SHINU_INPUT_FOCUS_DENIED_CHILD=", child_two as i64);
        let mut child_status = -1i64;
        let wait_result = shinu_userland::wait_nonblocking(child_two as u64, &mut child_status);
        write_debug_i64(b"SHINU_INPUT_FOCUS_DENIED_WAIT_RESULT=", wait_result);
        write_debug_i64(b"SHINU_INPUT_FOCUS_DENIED_CHILD_STATUS=", child_status);
        return input_focus_test_failed(14);
    }
    if shinu_userland::input::set_focus(child_two as u64) != 0
        || shinu_userland::ipc_send(child_two as u64, &child_one_generation.to_le_bytes()) != 8
    {
        return input_focus_test_failed(15);
    }

    let mut message = [0u8; 16];
    let mut sender = 0u64;
    if shinu_userland::ipc_receive(&mut message, Some(&mut sender), 0) != 8
        || sender != child_two as u64
    {
        return input_focus_test_failed(16);
    }
    let mut raw = [0u8; 8];
    raw.copy_from_slice(&message[..8]);
    let child_two_generation = u64::from_le_bytes(raw);
    if child_two_generation <= child_one_generation
        || shinu_userland::input::set_focus(parent_pid as u64) != 0
    {
        return input_focus_test_failed(17);
    }

    let mut message = [0u8; 16];
    let mut sender = 0u64;
    if shinu_userland::ipc_receive(&mut message, Some(&mut sender), 0) != 7
        || sender != child_two as u64
        || &message[..7] != b"revoked"
        || shinu_userland::input::set_focus(child_two as u64) != 0
        || shinu_userland::ipc_send(child_two as u64, b"again") != 5
    {
        return input_focus_test_failed(18);
    }
    let mut message = [0u8; 16];
    let mut sender = 0u64;
    if shinu_userland::ipc_receive(&mut message, Some(&mut sender), 0) != 4
        || sender != child_two as u64
        || &message[..4] != b"exit"
    {
        return input_focus_test_failed(19);
    }

    let mut child_two_status = -1i64;
    if shinu_userland::wait(child_two as u64, &mut child_two_status) != 0
        || child_two_status != 0
    {
        return input_focus_test_failed(20);
    }
    let info = match shinu_userland::input::info() {
        Ok(info) => info,
        Err(_) => return input_focus_test_failed(21),
    };
    if info.flags & shinu_userland::input::INPUT_INFO_FOCUSED == 0 {
        return input_focus_test_failed(22);
    }
    true
}

fn input_nonfocused_child_self_test() -> i64 {
    let process_id = shinu_userland::getpid();
    if process_id <= 0 { return 271; }
    let info = match shinu_userland::input::info() {
        Ok(info) => info,
        Err(_) => return 272,
    };
    if info.flags & shinu_userland::input::INPUT_INFO_FOCUSED != 0
        || info.key_down != [0; 2]
        || info.pointer_x != 0
        || info.pointer_y != 0
    {
        return 273;
    }
    if shinu_userland::input::read_event(true) != Err(-13)
        || shinu_userland::input::set_focus(0) != -13
        || shinu_userland::input::set_focus(process_id as u64) != -13
    {
        return 274;
    }
    0
}

fn run_input_service_self_test() -> i64 {
    use shinu_userland::input::{
        self, InputKeyCode, INPUT_CAPABILITY_KEYBOARD, INPUT_CAPABILITY_POINTER,
        INPUT_EVENT_KEY, INPUT_EVENT_POINTER, INPUT_EVENT_PRESSED, INPUT_EVENT_RELEASED,
        INPUT_EVENT_REPEAT, INPUT_INFO_FOCUSED, INPUT_MODIFIER_SHIFT,
    };

    let process_id = shinu_userland::getpid();
    if process_id <= 0 { return 275; }
    let info = match input::info() {
        Ok(info) => info,
        Err(_) => return 276,
    };
    if info.flags & INPUT_INFO_FOCUSED == 0
        || info.capabilities & INPUT_CAPABILITY_KEYBOARD == 0
    {
        return 277;
    }

    // Keep focus continuously owned by this test process while exercising
    // the event stream. Releasing it to owner 0 would briefly route keyboard
    // input into the canonical TTY queue, allowing the same test keystrokes
    // to become the next shell command after this process exits.
    if input::set_focus(process_id as u64) != 0 {
        return 278;
    }

    let child_arguments = [
        b"test.elf\0".as_ptr(),
        b"input-nonfocused-child\0".as_ptr(),
    ];
    let child_pid = shinu_userland::spawn(b"/bin/test.elf", &child_arguments);
    if child_pid <= 0 { return 279; }
    let mut child_status = -1i64;
    if shinu_userland::wait(child_pid as u64, &mut child_status) != 0 || child_status != 0 {
        return 280;
    }

    let bad_user_address = UNMAPPED_USER_ADDRESS;
    let mut info_output = shinu_userland::input::InputInfo::default();
    let mut event_output = shinu_userland::input::InputEvent::default();
    if raw_syscall4(
        48, bad_user_address, core::mem::size_of_val(&info_output) as u64,
        1, 0,
    ) != -14
        || raw_syscall4(
            48, &mut info_output as *mut _ as u64,
            (core::mem::size_of_val(&info_output) - 1) as u64, 1, 0,
        ) != -22
        || raw_syscall4(
            48, &mut info_output as *mut _ as u64,
            core::mem::size_of_val(&info_output) as u64, 2, 0,
        ) != -22
        || raw_syscall4(
            49, bad_user_address, core::mem::size_of_val(&event_output) as u64,
            1, 1,
        ) != -14
        || raw_syscall4(
            49, &mut event_output as *mut _ as u64,
            (core::mem::size_of_val(&event_output) - 1) as u64, 1, 1,
        ) != -22
        || raw_syscall4(
            49, &mut event_output as *mut _ as u64,
            core::mem::size_of_val(&event_output) as u64, 1, 2,
        ) != -22
    {
        return 281;
    }

    // The shell's Enter key-up can be published after this child has
    // inherited input focus. Wait until the physical input snapshot is idle,
    // then drain those launch-transition events before asserting that the
    // test queue starts empty. The QMP driver waits for the READY marker
    // below before injecting the events that this test actually validates.
    let mut input_quiet = false;
    for _ in 0..2_000 {
        let snapshot = match input::info() {
            Ok(snapshot) => snapshot,
            Err(_) => return 282,
        };
        if snapshot.key_down == [0; 2] && snapshot.pointer_buttons == 0 {
            input_quiet = true;
            break;
        }
        if shinu_userland::sleep_millis(1) < 0 {
            return 282;
        }
    }
    if !input_quiet {
        return 282;
    }
    let mut startup_queue_empty = false;
    for _ in 0..=256 {
        match input::read_event(true) {
            Ok(_) => {}
            Err(-11) => {
                startup_queue_empty = true;
                break;
            }
            Err(_) => return 282,
        }
    }
    if !startup_queue_empty {
        return 282;
    }
    let _ = write_all(STDOUT, b"SHINU_INPUT_STARTUP_QUEUE_DRAINED\n");
    let _ = write_all(STDOUT, b"SHINU_INPUT_EVENTS_READY\n");

    let mut shift_pressed = false;
    let mut a_pressed = false;
    let mut a_repeated = false;
    let mut a_released = false;
    let mut shift_released = false;
    let mut pointer_moved = false;
    let mut button_pressed = false;
    let mut button_released = false;
    let mut previous_sequence = 0u64;
    let mut generation = None;
    let pointer_expected = info.capabilities & INPUT_CAPABILITY_POINTER != 0;
    while !(shift_pressed && a_pressed && a_repeated && a_released && shift_released
        && (!pointer_expected || (pointer_moved && button_pressed && button_released)))
    {
        let event = match input::read_event(false) {
            Ok(event) => event,
            Err(_) => return 283,
        };
        if event.sequence <= previous_sequence {
            return 284;
        }
        previous_sequence = event.sequence;
        if let Some(expected) = generation {
            if event.focus_generation != expected { return 285; }
        } else {
            generation = Some(event.focus_generation);
        }

        if event.kind == INPUT_EVENT_KEY {
            if event.key_code == InputKeyCode::LeftShift as u16
                && event.flags & INPUT_EVENT_PRESSED != 0
            {
                shift_pressed = true;
                let _ = write_all(STDOUT, b"SHINU_INPUT_SHIFT_PRESS\n");
            }
            if event.key_code == InputKeyCode::LeftShift as u16
                && event.flags & INPUT_EVENT_RELEASED != 0
            {
                shift_released = true;
                let _ = write_all(STDOUT, b"SHINU_INPUT_SHIFT_RELEASE\n");
            }
            if event.key_code == InputKeyCode::A as u16
                && event.flags & INPUT_EVENT_PRESSED != 0
                && event.modifiers & INPUT_MODIFIER_SHIFT != 0
                && event.ascii == b'A'
            {
                a_pressed = true;
                let _ = write_all(STDOUT, b"SHINU_INPUT_A_PRESS\n");
            }
            if event.key_code == InputKeyCode::A as u16
                && event.flags & INPUT_EVENT_REPEAT != 0
            {
                a_repeated = true;
                let _ = write_all(STDOUT, b"SHINU_INPUT_A_REPEAT\n");
            }
            if event.key_code == InputKeyCode::A as u16
                && event.flags & INPUT_EVENT_RELEASED != 0
            {
                a_released = true;
                let _ = write_all(STDOUT, b"SHINU_INPUT_A_RELEASE\n");
            }
        } else if event.kind == INPUT_EVENT_POINTER {
            if event.delta_x != 0 || event.delta_y != 0 {
                pointer_moved = true;
                let _ = write_all(STDOUT, b"SHINU_INPUT_POINTER_MOVE\n");
            }
            if event.buttons & 1 != 0 {
                button_pressed = true;
                let _ = write_all(STDOUT, b"SHINU_INPUT_BUTTON_PRESS\n");
            } else if button_pressed {
                button_released = true;
                let _ = write_all(STDOUT, b"SHINU_INPUT_BUTTON_RELEASE\n");
            }
        } else {
            return 286;
        }
    }

    let _ = write_all(STDOUT, b"SHINU_INPUT_EVENTS_OK\n");
    if pointer_expected && !pointer_moved {
        return 287;
    }

    // Keep consuming only the authoritative snapshot while QMP fills the
    // bounded queue. F12 is a final producer-side sentinel: seeing it down
    // proves the complete overflow burst has reached the input subsystem.
    let _ = write_all(STDOUT, b"SHINU_INPUT_OVERFLOW_READY\n");
    let f12_mask = 1u64 << (InputKeyCode::F12 as u16 % 64);
    let mut overflow_info = None;
    for _ in 0..100 {
        let current = match input::info() {
            Ok(info) => info,
            Err(_) => return 289,
        };
        if current.dropped_events != 0
            && current.key_down[InputKeyCode::F12 as usize / 64] & f12_mask != 0
        {
            overflow_info = Some(current);
            break;
        }
        if shinu_userland::sleep_millis(100) < 0 {
            return 288;
        }
    }
    if overflow_info.is_none() {
        return 290;
    }
    if input::read_event(true) != Err(-75) {
        return 291;
    }
    let resynchronized = match input::info() {
        Ok(info) => info,
        Err(_) => return 292,
    };
    let a_mask = 1u64 << (InputKeyCode::A as u16 % 64);
    let f1_mask = 1u64 << (InputKeyCode::F1 as u16 % 64);
    if resynchronized.key_down[InputKeyCode::A as usize / 64] & a_mask != 0
        || resynchronized.key_down[InputKeyCode::F1 as usize / 64] & f1_mask != 0
        || resynchronized.key_down[InputKeyCode::F12 as usize / 64] & f12_mask == 0
        || resynchronized.modifiers & INPUT_MODIFIER_SHIFT != 0
    {
        return 293;
    }

    let mut drained = 0usize;
    loop {
        match input::read_event(true) {
            Ok(event) => {
                if event.sequence <= previous_sequence {
                    return 294;
                }
                previous_sequence = event.sequence;
                drained += 1;
                if drained > 128 { return 295; }
            }
            Err(-11) => break,
            _ => return 296,
        }
    }
    let final_info = match input::info() {
        Ok(info) => info,
        Err(_) => return 297,
    };
    if final_info.dropped_events != 0
        || final_info.key_down[InputKeyCode::A as usize / 64] & a_mask != 0
        || final_info.key_down[InputKeyCode::F1 as usize / 64] & f1_mask != 0
        || final_info.key_down[InputKeyCode::F12 as usize / 64] & f12_mask == 0
    {
        return 298;
    }
    let _ = write_all(STDOUT, b"SHINU_INPUT_OVERFLOW_OK\n");
    // The QEMU producer releases the F12 sentinel after observing the marker.
    // Wait until that release reaches the input snapshot before transferring
    // focus, so the new owner cannot inherit a pre-focus key-up event.
    let mut f12_released = false;
    for _ in 0..500 {
        let current = match input::info() {
            Ok(info) => info,
            Err(_) => return 299,
        };
        if current.key_down[InputKeyCode::F12 as usize / 64] & f12_mask == 0 {
            f12_released = true;
            break;
        }
        if shinu_userland::sleep_millis(1) < 0 {
            return 299;
        }
    }
    if !f12_released {
        return 299;
    }
    let _ = write_all(STDOUT, b"SHINU_INPUT_OVERFLOW_RELEASE_DRAINED\n");
    if !run_input_focus_switch_self_test() {
        return 299;
    }
    let _ = write_all(STDOUT, b"SHINU_INPUT_FOCUS_SWITCH_OK\n");
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn shinu_main(argc: usize, argv: *const *const u8) -> i64 {
    if !(argc == 2 || argc == 3 || argc == 4) || argv.is_null() {
        let _ = write_all(STDERR, b"test: invalid argc/argv\n");
        return 90;
    }

    let arguments = unsafe { slice::from_raw_parts(argv, argc) };
    if let Some(status) = process_supervision_child_mode(argc, arguments) {
        return status;
    }
    if argc == 2 {
        if argument_equals(arguments[1], b"input-service-selftest") {
            return run_input_service_self_test();
        }
        if argument_equals(arguments[1], b"input-nonfocused-child") {
            return input_nonfocused_child_self_test();
        }
        if argument_equals(arguments[1], b"display-selftest") { return display_self_test(); }
        if argument_equals(arguments[1], b"display-no-device-selftest") {
            return display_no_device_self_test();
        }
        if argument_equals(arguments[1], b"virtio-io-worker") {
            return virtio_io_worker();
        }
        if argument_equals(arguments[1], b"virtio-io-stress") {
            return virtio_io_stress_self_test();
        }
        if argument_equals(arguments[1], b"power-probe-child") {
            return power_probe_child();
        }
        if argument_equals(arguments[1], b"process-abi-selftest") {
            if process_supervision_abi_selftest() {
                let _ = write_all(STDOUT, b"SHINU_PROCESS_ABI_SELFTEST_OK\n");
                return 0;
            }
            let _ = write_all(STDERR, b"SHINU_PROCESS_ABI_SELFTEST_FAILED\n");
            return 250;
        }
        if argument_equals(arguments[1], b"cancel-selftest") {
            if process_supervision_cancellation_selftest() {
                let _ = write_all(STDOUT, b"SHINU_PROCESS_CANCELLATION_SELFTEST_OK\n");
                return 0;
            }
            let _ = write_all(STDERR, b"SHINU_PROCESS_CANCELLATION_SELFTEST_FAILED\n");
            return 251;
        }
        #[cfg(feature = "qemu-self-test")]
        if argument_equals(arguments[1], b"tlb-timeout-selftest") {
            return run_tlb_ack_timeout_self_test();
        }
        if argument_equals(arguments[1], b"pipe-stdin-line") { return pipe_stdin_line(); }
        if argument_equals(arguments[1], b"pipe-producer") { return pipe_producer(); }
        if argument_equals(arguments[1], b"pipe-copy") { return pipe_copy(); }
        if argument_equals(arguments[1], b"pipe-consumer") { return pipe_consumer(); }
        if argument_equals(arguments[1], b"pipe-early-consumer") { return pipe_early_consumer(); }
        if argument_equals(arguments[1], b"pipe-epipe-producer") { return pipe_epipe_producer(); }
        if argument_equals(arguments[1], b"pipe-exit-0") { return 0; }
        if argument_equals(arguments[1], b"pipe-exit-23") { return 23; }
        if argument_equals(arguments[1], b"pipe-resource-selftest") { return pipe_resource_self_test(); }
        if argument_equals(arguments[1], b"temp-owner") { return temporary_owner_process(); }
        if argument_equals(arguments[1], b"temp-descriptor-capacity") { return temporary_descriptor_capacity_self_test(); }
        if argument_equals(arguments[1], b"publication-preconditions") { return publication_precondition_self_test(); }
        if argument_equals(arguments[1], b"editor-oversized-fixture") { return editor_oversized_fixture(); }
        if argument_equals(arguments[1], b"editor-oversized-verify") { return editor_oversized_verify(); }
        if argument_equals(arguments[1], b"temp-probe") { return temporary_probe_process(); }
        if argument_equals(arguments[1], b"temp-cleanup-probe") { return temporary_cleanup_probe_process(); }
        if argument_equals(arguments[1], b"temp-discard-selftest") { return temporary_discard_self_test(); }
        if argument_equals(arguments[1], b"temp-capacity-child") { return temporary_capacity_child(); }
        if argument_equals(arguments[1], b"temp-capacity-probe") { return temporary_capacity_probe(); }
        if argument_equals(arguments[1], b"editor-newline-fixture") { return editor_newline_fixture(); }
        if argument_equals(arguments[1], b"editor-newline-verify") { return editor_newline_verify(); }
        if argument_equals(arguments[1], b"permanent-file-owner") { return permanent_file_owner_process(); }
        if argument_equals(arguments[1], b"permanent-file-probe") { return permanent_file_probe_process(); }
        if argument_equals(arguments[1], b"heap-limit-child") {
            return heap_limit_child();
        }
        if argument_equals(arguments[1], b"vm-aggregate-parent") {
            return vm_aggregate_parent();
        }
        if argument_equals(arguments[1], b"vm-readonly-fault") {
            return vm_readonly_fault_child();
        }
        if argument_equals(arguments[1], b"vm-nx-fault") {
            return vm_nx_fault_child();
        }
        let _ = write_all(STDERR, b"test: unknown test mode\n");
        return 90;
    }
    if argc == 3 && argument_equals(arguments[1], b"display-foreign-child") {
        return parse_pid_argument(arguments[2]).map_or(263, display_foreign_child);
    }
    if argc == 3 && argument_equals(arguments[1], b"heap-child") {
        return parse_pid_argument(arguments[2]).map_or(173, |address| heap_child_process(address as usize));
    }
    if argc == 3 && argument_equals(arguments[1], b"vm-isolation-child") {
        return parse_pid_argument(arguments[2]).map_or(187, vm_isolation_child);
    }
    if argc == 3 && argument_equals(arguments[1], b"vm-aggregate-map-child") {
        return parse_pid_argument(arguments[2]).map_or(208, vm_aggregate_map_child);
    }
    if argc == 3 && argument_equals(arguments[1], b"vm-aggregate-probe-child") {
        return parse_pid_argument(arguments[2]).map_or(212, vm_aggregate_probe_child);
    }
    let should_run_ipc_self_test = argc == 4 && argument_equals(arguments[3], b"ipc-selftest");
    let is_smp_worker = argc == 4 && argument_equals(arguments[1], b"smp-worker");
    let is_ipc_exit_worker = argc == 3 && argument_equals(arguments[1], b"ipc-exit-worker");
    let is_ipc_hold = argc == 4 && argument_equals(arguments[1], b"ipc-hold");
    let is_ipc_deny_helper = argc == 4 && argument_equals(arguments[1], b"ipc-deny-helper");
    if argc == 4 && !(should_run_ipc_self_test || is_ipc_hold || is_ipc_deny_helper || is_smp_worker) {
        let _ = write_all(STDERR, b"test: unknown test mode\n");
        return 90;
    }
    if is_ipc_exit_worker {
        let Some(parent_pid) = parse_pid_argument(arguments[2]) else {
            return 231;
        };
        if shinu_userland::ipc_send(parent_pid, b"E") != 1 {
            return 232;
        }
        for _ in 0..50_000_000 {
            core::hint::spin_loop();
        }
        return 0;
    }
    if is_smp_worker {
        let Some(parent_pid) = parse_pid_argument(arguments[2]) else {
            return 229;
        };
        let Some(index) = parse_pid_argument(arguments[3]) else {
            return 229;
        };
        return smp_concurrency_worker(parent_pid, index);
    }
    if argc == 3 && argument_equals(arguments[1], b"input-focus-child-one") {
        return parse_pid_argument(arguments[2]).map_or(301, input_focus_child_one);
    }
    if argc == 3 && argument_equals(arguments[1], b"input-focus-child-two") {
        return parse_pid_argument(arguments[2]).map_or(311, input_focus_child_two);
    }
    if argc == 3 && argument_equals(arguments[1], b"shm-child") {
        return parse_pid_argument(arguments[2]).map_or(129, shared_memory_child);
    }
    if argc == 3 && argument_equals(arguments[1], b"shm-revoke-child") {
        return parse_pid_argument(arguments[2]).map_or(139, shared_memory_revoke_child);
    }
    #[cfg(feature = "qemu-self-test")]
    if argc == 3 && argument_equals(arguments[1], b"shm-tlb-timeout-child") {
        return parse_pid_argument(arguments[2]).map_or(262, tlb_ack_timeout_child);
    }
    if argc == 3 && argument_equals(arguments[1], b"shm-hold-object") {
        return parse_pid_argument(arguments[2]).map_or(149, shared_memory_hold_object);
    }
    if argc == 3 && argument_equals(arguments[1], b"ipc-server") {
        return parse_pid_argument(arguments[2]).map_or(117, ipc_server_process);
    }
    if argc == 3 && argument_equals(arguments[1], b"ipc-slot-owner") {
        return parse_pid_argument(arguments[2]).map_or(169, ipc_slot_owner_process);
    }
    if argc == 3 && argument_equals(arguments[1], b"ipc-deny-parent") {
        return parse_pid_argument(arguments[2]).map_or(157, |pid| ipc_deny_parent_process(pid, false));
    }
    if argc == 3 && argument_equals(arguments[1], b"ipc-revoke-parent") {
        return parse_pid_argument(arguments[2]).map_or(168, |pid| ipc_deny_parent_process(pid, true));
    }
    if argc == 4 && argument_equals(arguments[1], b"ipc-deny-helper") {
        let Some(parent_pid) = parse_pid_argument(arguments[2]) else {
            return 158;
        };
        let Some(main_pid) = parse_pid_argument(arguments[3]) else {
            return 158;
        };
        return ipc_deny_helper_process(parent_pid, main_pid);
    }
    if argc == 4 && argument_equals(arguments[1], b"ipc-hold") {
        let Some(server_pid) = parse_pid_argument(arguments[2]) else {
            return 118;
        };
        let Some(main_pid) = parse_pid_argument(arguments[3]) else {
            return 118;
        };
        return ipc_hold_process(server_pid, main_pid);
    }
    if argc == 3 && argument_equals(arguments[1], b"ipc-sender") {
        return parse_pid_argument(arguments[2]).map_or(122, ipc_sender_process);
    }
    if argc == 3 && argument_equals(arguments[1], b"ipc-tty") {
        return parse_pid_argument(arguments[2]).map_or(125, ipc_tty_waiter_process);
    }
    if !(argument_equals(arguments[0], b"test.elf")
        || argument_equals(arguments[0], b"test")
        || argument_equals(arguments[0], b"./test.elf")) {
        let _ = write_all(STDERR, b"SHINU_TEST_ARGV0_MISMATCH\n");
        return 91;
    }
    if !argument_equals(arguments[1], b"hello world") {
        let _ = write_all(STDERR, b"SHINU_TEST_ARGV1_MISMATCH\n");
        return 92;
    }
    if !argument_equals(arguments[2], b"42") {
        let _ = write_all(STDERR, b"SHINU_TEST_ARGV2_MISMATCH\n");
        return 93;
    }

    if shinu_userland::getpid() <= 0 {
        let _ = write_all(STDERR, b"test: getpid failed\n");
        return 92;
    }

    let expected_cwd = if argument_equals(arguments[0], b"test") {
        b"/" as &[u8]
    } else {
        b"/bin"
    };
    let expected_cwd_length = expected_cwd.len();
    let mut cwd = [0u8; shinu_userland::MAX_PATH_LENGTH + 1];
    let cwd_length = shinu_userland::getcwd(&mut cwd);
    if cwd_length != expected_cwd_length as i64
        || &cwd[..expected_cwd_length] != expected_cwd
        || cwd[expected_cwd_length] != 0
    {
        let _ = write_all(STDERR, b"SHINU_CWD_CHILD_INHERITANCE_FAILED\n");
        return 93;
    }
    // Keep this probe below the user ELF load window. It remains unmapped
    // regardless of the configured user-stack size or stack placement.
    let unmapped_user_address = UNMAPPED_USER_ADDRESS;
    if raw_syscall(10, unmapped_user_address, 1) != -14 {
        let _ = write_all(STDERR, b"SHINU_CWD_CHDIR_BAD_ADDRESS_FAILED\n");
        return 100;
    }
    if raw_syscall(11, unmapped_user_address, (expected_cwd_length + 1) as u64) != -14 {
        let _ = write_all(STDERR, b"SHINU_CWD_GETCWD_BAD_ADDRESS_FAILED\n");
        return 101;
    }
    let mut cwd_after_invalid_pointers = [0u8; shinu_userland::MAX_PATH_LENGTH + 1];
    let cwd_after_invalid_pointers_length = shinu_userland::getcwd(&mut cwd_after_invalid_pointers);
    if cwd_after_invalid_pointers_length != expected_cwd_length as i64
        || &cwd_after_invalid_pointers[..expected_cwd_length] != expected_cwd
        || cwd_after_invalid_pointers[expected_cwd_length] != 0
    {
        let _ = write_all(STDERR, b"SHINU_CWD_INVALID_POINTER_CHANGED_STATE\n");
        return 102;
    }
    let _ = write_all(STDOUT, b"SHINU_CWD_INVALID_USER_POINTERS_OK\n");

    let existing_path = b"/readme.txt";
    let existing_address = existing_path.as_ptr() as u64;
    let existing_length = existing_path.len() as u64;
    let output_length = core::mem::size_of::<shinu_userland::OpenHandleList>() as u64;
    if raw_syscall4(12, unmapped_user_address, 1, 0, 0) != -14
        || raw_syscall4(13, unmapped_user_address, 1, 0, 0) != -14
        || raw_syscall4(14, unmapped_user_address, 1, 0, 0) != -14
        || raw_syscall4(15, existing_address, existing_length, unmapped_user_address, 1) != -14
        || raw_syscall4(16, existing_address, existing_length, unmapped_user_address, 1) != -14
        || raw_syscall4(18, existing_address, existing_length, unmapped_user_address, output_length) != -14
    {
        let _ = write_all(STDERR, b"SHINU_FILESYSTEM_BAD_ADDRESS_FAILED\n");
        return 103;
    }
    let existing_after_bad_calls = shinu_userland::open(existing_path, shinu_userland::OPEN_READ);
    if existing_after_bad_calls < 3 || shinu_userland::close(existing_after_bad_calls as u64) != 0 {
        let _ = write_all(STDERR, b"SHINU_FILESYSTEM_BAD_ADDRESS_MUTATED_STATE\n");
        return 104;
    }
    let _ = write_all(STDOUT, b"SHINU_FILESYSTEM_INVALID_POINTERS_OK\n");

    let relative_executable = if expected_cwd_length == 1 {
        b"bin/test.elf" as &[u8]
    } else {
        b"test.elf"
    };
    let relative_file = shinu_userland::open(relative_executable, shinu_userland::OPEN_READ);
    if relative_file < 3 || shinu_userland::close(relative_file as u64) != 0 {
        let _ = write_all(STDERR, b"SHINU_CWD_RELATIVE_OPEN_FAILED\n");
        return 94;
    }
    let parent_relative_file = shinu_userland::open(b"../readme.txt", shinu_userland::OPEN_READ);
    if parent_relative_file < 3 || shinu_userland::close(parent_relative_file as u64) != 0 {
        let _ = write_all(STDERR, b"SHINU_CWD_PARENT_COMPONENT_FAILED\n");
        return 95;
    }
    let mut short_buffer = [0xA5u8; 1];
    if shinu_userland::chdir(b"../readme.txt") != -20
        || shinu_userland::chdir(b"/missing-directory") != -2
        || shinu_userland::chdir(b"") != -22
        || shinu_userland::chdir(b"bad\0path") != -22
        || shinu_userland::getcwd(&mut short_buffer) != -34
        || short_buffer != [0xA5u8; 1]
        || shinu_userland::getcwd(&mut []) != -22
    {
        let _ = write_all(STDERR, b"SHINU_CWD_ERROR_SEMANTICS_FAILED\n");
        return 96;
    }
    let mut unchanged = [0u8; shinu_userland::MAX_PATH_LENGTH + 1];
    let unchanged_length = shinu_userland::getcwd(&mut unchanged);
    if unchanged_length != expected_cwd_length as i64
        || &unchanged[..expected_cwd_length] != expected_cwd
        || unchanged[expected_cwd_length] != 0
    {
        let _ = write_all(STDERR, b"SHINU_CWD_FAILED_CHDIR_CHANGED_STATE\n");
        return 97;
    }
    if shinu_userland::chdir(b"/bin/nested") != 0 {
        let _ = write_all(STDERR, b"SHINU_CWD_CHILD_CHDIR_FAILED\n");
        return 98;
    }
    let mut child_directory = [0u8; shinu_userland::MAX_PATH_LENGTH + 1];
    if shinu_userland::getcwd(&mut child_directory) != 11
        || &child_directory[..12] != b"/bin/nested\0"
    {
        let _ = write_all(STDERR, b"SHINU_CWD_CHILD_DIRECTORY_FAILED\n");
        return 99;
    }

    let directory = shinu_userland::open(b"/bin", shinu_userland::OPEN_READ | shinu_userland::OPEN_DIRECTORY);
    if directory < 3 {
        let _ = write_all(STDERR, b"SHINU_ZERO_IO_DIRECTORY_OPEN_FAILED\n");
        return 94;
    }
    let mut empty_read = [];
    if shinu_userland::read(directory as u64, &mut empty_read) != -21
        || shinu_userland::write(directory as u64, &[]) != -21
    {
        let _ = write_all(STDERR, b"SHINU_ZERO_IO_DIRECTORY_TYPE_CHECK_FAILED\n");
        return 95;
    }
    if shinu_userland::close(directory as u64) != 0 {
        let _ = write_all(STDERR, b"SHINU_ZERO_IO_DIRECTORY_CLOSE_FAILED\n");
        return 96;
    }

    let file = shinu_userland::open(b"/readme.txt", shinu_userland::OPEN_READ);
    if file < 3 {
        let _ = write_all(STDERR, b"SHINU_ZERO_IO_FILE_OPEN_FAILED\n");
        return 97;
    }
    if shinu_userland::read(file as u64, &mut empty_read) != 0
        || shinu_userland::write(file as u64, &[]) != 0
    {
        let _ = write_all(STDERR, b"SHINU_ZERO_IO_FILE_BEHAVIOR_CHANGED\n");
        return 98;
    }
    if shinu_userland::close(file as u64) != 0 {
        let _ = write_all(STDERR, b"SHINU_ZERO_IO_FILE_CLOSE_FAILED\n");
        return 99;
    }
    let _ = write_all(STDOUT, b"SHINU_ZERO_LENGTH_DESCRIPTOR_IO_OK\n");
    let _ = write_all(STDOUT, b"SHINU_CWD_PROCESS_RELATIVE_OK\n");

    if should_run_ipc_self_test {
        let concurrency_repeats = if shinu_userland::smp_online_cpu_count() > 1 {
            2
        } else {
            1
        };
        for iteration in 0..concurrency_repeats {
            if !run_smp_ring3_concurrency_self_test(iteration == 0) {
                let _ = write_all(STDERR, b"SHINU_SMP_RING3_CONCURRENCY_FAILED\n");
                return 230;
            }
        }
        if concurrency_repeats > 1 {
            let _ = write_all(STDOUT, b"SHINU_SMP_RING3_CONCURRENCY_REPEAT_OK\n");
        }
        let local_repeats = if shinu_userland::smp_online_cpu_count() == 1 {
            2
        } else {
            1
        };
        for iteration in 0..local_repeats {
            if !run_ipc_self_test() {
                let _ = write_all(STDERR, b"SHINU_IPC_SELFTEST_FAILED\n");
                return 119;
            }
            let _ = write_all(STDOUT, b"SHINU_IPC_SELFTEST_OK\n");
            if !run_shared_memory_self_test() {
                let _ = write_all(STDERR, b"SHINU_SHM_SELFTEST_FAILED\n");
                return 126;
            }
            let _ = write_all(STDOUT, b"SHINU_SHM_SELFTEST_OK\n");

            // Mapping and heap quota probes deliberately retain allocator
            // regions in this process until exit. Run those one-shot probes
            // once, while repeating the local IPC/shared-memory/pipe lifecycle
            // that can be safely reclaimed and exercised again in-process.
            if iteration == 0 {
                if !run_user_mapping_self_test() {
                    let _ = write_all(STDERR, b"SHINU_USER_MAPPING_SELFTEST_FAILED\n");
                    return 188;
                }
                let _ = write_all(STDOUT, b"SHINU_USER_MAPPING_SELFTEST_OK\n");
                if !run_user_heap_self_test() {
                    let _ = write_all(STDERR, b"SHINU_USER_HEAP_SELFTEST_FAILED\n");
                    return 172;
                }
                let _ = write_all(STDOUT, b"SHINU_USER_HEAP_SELFTEST_OK\n");
            }
            if pipe_resource_self_test() != 0 {
                let _ = write_all(STDERR, b"SHINU_PIPE_RESOURCE_SELFTEST_FAILED\n");
                return 215;
            }
        }
        if local_repeats > 1 {
            let _ = write_all(STDOUT, b"SHINU_RING3_LOCAL_LIFECYCLE_REPEAT_OK\n");
        }
    }
    let _ = write_all(STDOUT, b"SHINU_USERLAND_CHILD_ARGS_OK\n");
    23
}
