use core::sync::atomic::{AtomicU64, Ordering};

use crate::{
    interrupts, open_handle_abi::OpenHandleList, paging, process, scheduler, serial_write, tty,
    vfs::VfsError,
};
use scheduler::SchedulerError;

const SYSCALL_EXIT: u64 = 0;
const SYSCALL_WRITE: u64 = 1;
const SYSCALL_OPEN: u64 = 2;
const SYSCALL_READ: u64 = 3;
const SYSCALL_CLOSE: u64 = 4;
const SYSCALL_FILE_WRITE: u64 = 5;
const SYSCALL_SPAWN: u64 = 6;
const SYSCALL_WAIT: u64 = 7;
const SYSCALL_GETPID: u64 = 8;
const SYSCALL_GETDENTS: u64 = 9;
const SYSCALL_CHDIR: u64 = 10;
const SYSCALL_GETCWD: u64 = 11;
const SYSCALL_MKDIR: u64 = 12;
const SYSCALL_UNLINK: u64 = 13;
const SYSCALL_RMDIR: u64 = 14;
const SYSCALL_RENAME: u64 = 15;
const SYSCALL_COPY: u64 = 16;
const SYSCALL_FTRUNCATE: u64 = 17;
const SYSCALL_LSOF: u64 = 18;

const SYSCALL_IPC_SEND: u64 = 19;
const SYSCALL_IPC_RECEIVE: u64 = 20;

const SYSCALL_SHM_CREATE: u64 = 21;
const SYSCALL_SHM_GRANT: u64 = 22;
const SYSCALL_SHM_MAP: u64 = 23;
const SYSCALL_SHM_UNMAP: u64 = 24;
const SYSCALL_SHM_CLOSE: u64 = 25;
const SYSCALL_SHM_REVOKE: u64 = 26;
const SYSCALL_IPC_ALLOW: u64 = 27;
const SYSCALL_IPC_DENY: u64 = 28;
const SYSCALL_HEAP_EXTEND: u64 = 29;
const SYSCALL_VM_MAP: u64 = 30;
const SYSCALL_VM_UNMAP: u64 = 31;
const SYSCALL_PIPE: u64 = 32;
const SYSCALL_SPAWN_WITH_STDIO: u64 = 33;
const SYSCALL_SMP_INFO: u64 = 34;
const SYSCALL_PROCESS_SNAPSHOT: u64 = 36;
const SYSCALL_PROCESS_TERMINATE: u64 = 37;
const SYSCALL_SPAWN_OPTIONS: u64 = 38;
const SYSCALL_SLEEP: u64 = 39;
const SYSCALL_TEMPORARY_CREATE: u64 = 40;
const SYSCALL_TEMPORARY_PUBLISH: u64 = 41;
const SYSCALL_TEMPORARY_DISCARD: u64 = 42;
const SYSCALL_POWER_TRANSITION: u64 = 43;
const SYSCALL_DISPLAY_INFO: u64 = 44;
const SYSCALL_SURFACE_CREATE: u64 = 45;
const SYSCALL_SURFACE_PRESENT: u64 = 46;
const SYSCALL_SURFACE_DESTROY: u64 = 47;
const SYSCALL_WAIT_ANY: u64 = 51;
const SYSCALL_WAIT_NONBLOCK: u64 = 52;
const SYSCALL_UPTIME_MILLIS: u64 = 54;
const SYSCALL_PROCESS_SIGNAL: u64 = 55;
const SYSCALL_PROCESS_TAKE_SIGNAL: u64 = 56;
const SYSCALL_UPTIME_NANOS: u64 = 57;
const SYSCALL_CLOCK_HIGH_RES: u64 = 58;
const SYSCALL_PERF_COUNTER_NANOS: u64 = 59;
const SYSCALL_DISPLAY_PERF_COUNTERS: u64 = 60;
#[cfg(feature = "smp-test-hooks")]
const SYSCALL_SMP_TEST_HOOK: u64 = 35;

const MAX_WRITE_LENGTH: u64 = 256;
const MAX_PATH_LENGTH: u64 = 255;
const MAX_READ_LENGTH: u64 = 256;
const MAX_FILE_WRITE_LENGTH: u64 = 256;
const MAX_GETDENTS_LENGTH: u64 = crate::directory_abi::MAX_BUFFER_SIZE as u64;
const MAX_IPC_MESSAGE_LENGTH: usize = crate::ipc::MAX_MESSAGE_LENGTH;
const IPC_RECEIVE_NONBLOCK: u64 = 1;
const INPUT_WAIT_NONBLOCK: u64 = crate::input_abi::INPUT_READ_NONBLOCK;
const READ_NONBLOCK: u64 = 1;
const MAX_PROCESS_PATH_LENGTH: usize = 255;
const ERROR_INVALID_ARGUMENT: u64 = (-22i64) as u64;
const ERROR_BAD_ADDRESS: u64 = (-14i64) as u64;
const ERROR_BAD_FILE_DESCRIPTOR: u64 = (-9i64) as u64;
const ERROR_TOO_MANY_FILES: u64 = (-24i64) as u64;
const ERROR_PERMISSION_DENIED: u64 = (-13i64) as u64;
const ERROR_FILE_EXISTS: u64 = (-17i64) as u64;
const ERROR_NO_SPACE: u64 = (-28i64) as u64;
const ERROR_IO: u64 = (-5i64) as u64;
const ERROR_INTERRUPTED: u64 = (-4i64) as u64;
const ERROR_NOT_PERMITTED: u64 = (-1i64) as u64;
const ERROR_NOT_IMPLEMENTED: u64 = (-38i64) as u64;
const ERROR_NO_DEVICE: u64 = (-19i64) as u64;
const ERROR_BUSY: u64 = (-16i64) as u64;
const ERROR_NO_CHILD: u64 = (-10i64) as u64;
const ERROR_NO_MEMORY: u64 = (-12i64) as u64;
const ERROR_NO_EXECUTABLE: u64 = (-8i64) as u64;
const ERROR_TOO_MANY_ARGUMENTS: u64 = (-7i64) as u64;
const ERROR_TOO_MANY_TRIES: u64 = (-11i64) as u64;
const ERROR_IS_DIRECTORY: u64 = (-21i64) as u64;
const ERROR_NOT_DIRECTORY: u64 = (-20i64) as u64;
const ERROR_FILE_TOO_LARGE: u64 = (-27i64) as u64;
const ERROR_RANGE: u64 = (-34i64) as u64;
const ERROR_OVERFLOW: u64 = (-75i64) as u64;
const ERROR_NAME_TOO_LONG: u64 = (-36i64) as u64;
const ERROR_NO_SUCH_PROCESS: u64 = (-3i64) as u64;
const ERROR_TRY_AGAIN: u64 = (-11i64) as u64;
const ERROR_MESSAGE_TOO_LARGE: u64 = (-90i64) as u64;
const ERROR_DIRECTORY_NOT_EMPTY: u64 = (-39i64) as u64;
const ERROR_BROKEN_PIPE: u64 = (-32i64) as u64;

static USER_WRITE_BYTES: AtomicU64 = AtomicU64::new(0);
static USER_WRITE_CALLS: AtomicU64 = AtomicU64::new(0);

/// Dispatches the stable user syscall ABI for exit, console I/O, and VFS files.
///
/// Register ABI: RAX = syscall number, RDI = first argument, RSI = second
/// argument. RAX receives the return value. The interrupt frame is placed on
/// the current task's kernel stack through TSS.RSP0 during a CPL3 transition.
pub extern "C" fn dispatch(frame: *const u64) {
    if frame.is_null() {
        return;
    }
    let frame = frame as *mut u64;

    // r15..rax, vector, error, RIP, CS, RFLAGS, RSP, SS.
    let code_segment = unsafe { frame.add(18).read_volatile() };
    if code_segment & 0x3 != 0x3 {
        unsafe {
            frame.add(14).write_volatile(ERROR_INVALID_ARGUMENT);
        }
        return;
    }

    // Power requests must enter their own lock-safe handoff path. Acquiring
    // the global lock here would make the request recursively contend with itself.
    let number = unsafe { frame.add(14).read_volatile() };
    if number == SYSCALL_POWER_TRANSITION {
        let action = unsafe { frame.add(9).read_volatile() };
        interrupts::enable();
        let result = match action {
            1 => crate::power::request_user(true).map_or_else(|error| error as i64 as u64, |_| 0),
            2 => crate::power::request_user(false).map_or_else(|error| error as i64 as u64, |_| 0),
            _ => ERROR_INVALID_ARGUMENT,
        };
        unsafe {
            frame.add(14).write_volatile(result);
        }
        return;
    }

    let _kernel_lock = match crate::kernel_lock::acquire() {
        Ok(guard) => guard,
        Err(_) => {
            unsafe {
                frame.add(14).write_volatile(ERROR_BUSY);
            }
            return;
        }
    };
    crate::scheduler::reap_terminated_tasks();

    let number = unsafe { frame.add(14).read_volatile() };
    let first_argument = unsafe { frame.add(9).read_volatile() };
    let second_argument = unsafe { frame.add(10).read_volatile() };
    let third_argument = unsafe { frame.add(11).read_volatile() };
    let fourth_argument = unsafe { frame.add(12).read_volatile() };

    match number {
        SYSCALL_EXIT => scheduler::exit_current_with_code(first_argument as i64),
        SYSCALL_WRITE => {
            let result = write_user_buffer(first_argument, second_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_OPEN => {
            let result = open_user_file(first_argument, second_argument, third_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_READ => {
            let result = read_user_descriptor(
                first_argument,
                second_argument,
                third_argument,
                fourth_argument,
            );
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_CLOSE => {
            let result = close_user_file(first_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_FILE_WRITE => {
            let result = write_user_descriptor(first_argument, second_argument, third_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_SPAWN => {
            // int 0x80 is an interrupt gate. Allow scheduling and blocking VFS
            // I/O while the kernel copies and loads the executable.
            interrupts::enable();
            let result = spawn_user_process(
                first_argument,
                second_argument,
                third_argument,
                fourth_argument,
            );
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_SPAWN_WITH_STDIO => {
            interrupts::enable();
            let result = spawn_user_process_with_stdio(first_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_PROCESS_SNAPSHOT => {
            let result = snapshot_user_processes(first_argument, second_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_PROCESS_TERMINATE => {
            let result = scheduler::ProcessId::from_raw(first_argument)
                .ok_or(scheduler::WaitError::InvalidTaskId)
                .and_then(scheduler::request_child_termination)
                .map_or_else(map_wait_error, |_| 0);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_SPAWN_OPTIONS => {
            interrupts::enable();
            let result = spawn_user_process_with_options(first_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_WAIT => {
            interrupts::enable();
            let result = wait_for_user_child(first_argument, second_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_SLEEP => {
            interrupts::enable();
            let result =
                scheduler::sleep_millis(first_argument).map_or_else(map_sleep_error, |_| 0);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_GETPID => {
            let result = scheduler::current_process_id()
                .map_or(ERROR_NOT_PERMITTED, |process_id| process_id.as_raw());
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_GETDENTS => {
            let result = getdents_user_directory(first_argument, second_argument, third_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_CHDIR => {
            let result = change_user_directory(first_argument, second_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_GETCWD => {
            let result = get_user_working_directory(first_argument, second_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_IPC_SEND => {
            let result = send_ipc_message(first_argument, second_argument, third_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_IPC_RECEIVE => {
            let result = receive_ipc_message(
                first_argument,
                second_argument,
                third_argument,
                fourth_argument,
            );
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_IPC_ALLOW => {
            let result = scheduler::ipc_allow_sender(first_argument)
                .map_or_else(map_ipc_permission_error, |_| 0);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_IPC_DENY => {
            let result = scheduler::ipc_deny_sender(first_argument)
                .map_or_else(map_ipc_permission_error, |_| 0);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_HEAP_EXTEND => {
            let result =
                usize::try_from(first_argument)
                    .ok()
                    .map_or(ERROR_INVALID_ARGUMENT, |page_count| {
                        scheduler::extend_user_heap(page_count)
                            .map_or_else(map_user_heap_error, |base| base)
                    });
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_VM_MAP => {
            interrupts::enable();
            let result =
                usize::try_from(first_argument)
                    .ok()
                    .map_or(ERROR_INVALID_ARGUMENT, |length| {
                        scheduler::map_user_memory(length, second_argument)
                            .map_or_else(map_user_mapping_error, |base| base)
                    });
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_VM_UNMAP => {
            interrupts::enable();
            let result =
                usize::try_from(second_argument)
                    .ok()
                    .map_or(ERROR_INVALID_ARGUMENT, |length| {
                        scheduler::unmap_user_memory(first_argument, length)
                            .map_or_else(map_user_mapping_error, |_| 0)
                    });
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_PIPE => {
            let result = create_user_pipe(first_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_TEMPORARY_CREATE => {
            let result = create_user_temporary_file(first_argument, second_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_TEMPORARY_PUBLISH => {
            let result = publish_user_temporary_file(first_argument, second_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_TEMPORARY_DISCARD => {
            let result = mutate_user_path(
                first_argument,
                second_argument,
                scheduler::discard_user_temporary_file,
            );
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_SHM_CREATE => {
            interrupts::enable();
            let result =
                usize::try_from(first_argument)
                    .ok()
                    .map_or(ERROR_INVALID_ARGUMENT, |size| {
                        scheduler::shared_memory_create(size)
                            .map_or_else(map_shared_error, |token| token)
                    });
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_SHM_GRANT => {
            interrupts::enable();
            let result = scheduler::ProcessId::from_raw(first_argument)
                .ok_or(scheduler::SharedMemoryError::TargetNotFound)
                .and_then(|pid| {
                    scheduler::shared_memory_grant(pid, second_argument, third_argument)
                })
                .map_or_else(map_shared_error, |token| token);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_SHM_MAP => {
            interrupts::enable();
            let result = map_shared_memory(second_argument, third_argument, first_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_SHM_UNMAP => {
            interrupts::enable();
            let result =
                scheduler::shared_memory_unmap(first_argument).map_or_else(map_shared_error, |_| 0);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_SHM_CLOSE => {
            interrupts::enable();
            let result =
                scheduler::shared_memory_close(first_argument).map_or_else(map_shared_error, |_| 0);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_SHM_REVOKE => {
            interrupts::enable();
            let result = scheduler::shared_memory_revoke(first_argument)
                .map_or_else(map_shared_error, |count| count as u64);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_MKDIR => {
            let result =
                mutate_user_path(first_argument, second_argument, scheduler::mkdir_user_path);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_UNLINK => {
            let result =
                mutate_user_path(first_argument, second_argument, scheduler::unlink_user_path);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_RMDIR => {
            let result =
                mutate_user_path(first_argument, second_argument, scheduler::rmdir_user_path);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_RENAME => {
            let result = mutate_user_two_paths(
                first_argument,
                second_argument,
                third_argument,
                fourth_argument,
                scheduler::rename_user_path,
            );
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_COPY => {
            let result = copy_user_two_paths(
                first_argument,
                second_argument,
                third_argument,
                fourth_argument,
            );
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_FTRUNCATE => {
            let result = if scheduler::current_user_task_id().is_none() {
                ERROR_NOT_PERMITTED
            } else {
                scheduler::truncate_user_file(first_argument, second_argument)
                    .map_or_else(map_user_file_error, |_| 0)
            };
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_LSOF => {
            let result = list_user_open_handles(
                first_argument,
                second_argument,
                third_argument,
                fourth_argument,
            );
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_SMP_INFO => {
            let result = match first_argument {
                0 => crate::smp::current_cpu_index().map_or(ERROR_NOT_PERMITTED, |cpu| cpu as u64),
                1 => crate::smp::scheduler_online_cpu_count() as u64,
                2 => crate::smp::scheduler_online_cpu_mask(),
                _ => ERROR_INVALID_ARGUMENT,
            };
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        #[cfg(feature = "smp-test-hooks")]
        SYSCALL_SMP_TEST_HOOK => {
            let result = match first_argument {
                1 => {
                    if crate::smp::arm_tlb_ack_timeout_test() {
                        0
                    } else {
                        ERROR_NOT_PERMITTED
                    }
                }
                2 => {
                    if crate::smp::tlb_ack_timeout_test_suppressed()
                        && scheduler::tlb_ack_timeout_quarantine_valid()
                    {
                        0
                    } else {
                        ERROR_IO
                    }
                }
                3 => {
                    if scheduler::arm_next_user_spawn_on_remote_cpu() {
                        0
                    } else {
                        ERROR_NOT_PERMITTED
                    }
                }
                4 => {
                    if scheduler::arm_next_user_spawn_on_current_cpu() {
                        0
                    } else {
                        ERROR_NOT_PERMITTED
                    }
                }
                _ => ERROR_INVALID_ARGUMENT,
            };
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_DISPLAY_INFO => {
            let result = display_info(first_argument, second_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_SURFACE_CREATE => {
            let result = create_display_surface(
                first_argument,
                second_argument,
                third_argument as i64,
                fourth_argument as i64,
            );
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_SURFACE_PRESENT => {
            let result = present_display_surface(first_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_SURFACE_DESTROY => {
            let result = destroy_display_surface(first_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        crate::input_abi::SYSCALL_INPUT_INFO => {
            let result = input_info(first_argument, second_argument, third_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        crate::input_abi::SYSCALL_INPUT_READ_EVENT => {
            let result = input_read_event(
                first_argument,
                second_argument,
                third_argument,
                fourth_argument,
            );
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        crate::input_abi::SYSCALL_INPUT_SET_FOCUS => {
            let result = input_set_focus(first_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_WAIT_ANY => {
            let result = scheduler::wait_any(first_argument, second_argument)
                .map_or_else(map_wait_any_error, |ready| ready);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_WAIT_NONBLOCK => {
            interrupts::enable();
            let result = try_wait_for_user_child(first_argument, second_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_UPTIME_MILLIS => {
            let result = crate::clock::uptime_millis();
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_UPTIME_NANOS => {
            let result = crate::clock::now_nanos();
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_CLOCK_HIGH_RES => {
            let result = if crate::clock::performance_counter_available() { 1 } else { 0 };
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_PERF_COUNTER_NANOS => {
            let result = crate::clock::performance_counter_nanos().unwrap_or(ERROR_NOT_PERMITTED);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_DISPLAY_PERF_COUNTERS => {
            let result = display_perf_counters(first_argument, second_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_PROCESS_SIGNAL => {
            let result = if second_argument != crate::process_abi::PROCESS_SIGNAL_SIGINT {
                ERROR_INVALID_ARGUMENT
            } else {
                scheduler::ProcessId::from_raw(first_argument)
                    .ok_or(scheduler::WaitError::InvalidTaskId)
                    .and_then(scheduler::request_child_sigint)
                    .map_or_else(map_wait_error, |_| 0)
            };
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_PROCESS_TAKE_SIGNAL => {
            let result = scheduler::take_pending_sigint().map_or_else(map_wait_error, |pending| {
                if pending {
                    crate::process_abi::PROCESS_SIGNAL_SIGINT
                } else {
                    0
                }
            });
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        _ => unsafe {
            frame.add(14).write_volatile(ERROR_NOT_IMPLEMENTED);
        },
    }
}

fn map_display_error(error: crate::display::DisplayError) -> u64 {
    match error {
        crate::display::DisplayError::Unavailable => ERROR_NO_DEVICE,
        crate::display::DisplayError::InvalidArgument => ERROR_INVALID_ARGUMENT,
        crate::display::DisplayError::InvalidHandle => ERROR_BAD_FILE_DESCRIPTOR,
        crate::display::DisplayError::PermissionDenied => ERROR_PERMISSION_DENIED,
        crate::display::DisplayError::BadAddress => ERROR_BAD_ADDRESS,
        crate::display::DisplayError::NoMemory => ERROR_NO_MEMORY,
        crate::display::DisplayError::NoSpace => ERROR_NO_SPACE,
        crate::display::DisplayError::TokenExhausted => ERROR_TOO_MANY_TRIES,
    }
}

fn input_info(output: u64, size: u64, version: u64) -> u64 {
    if scheduler::current_user_task_id().is_none() {
        return ERROR_NOT_PERMITTED;
    }
    let expected = core::mem::size_of::<crate::input_abi::InputInfo>();
    if size != expected as u64
        || version != crate::input_abi::INPUT_ABI_VERSION as u64
        || output as usize % core::mem::align_of::<crate::input_abi::InputInfo>() != 0
    {
        return ERROR_INVALID_ARGUMENT;
    }
    if !paging::current_user_range_writable(output, expected) {
        return ERROR_BAD_ADDRESS;
    }
    let Some(caller) = scheduler::current_process_id() else {
        return ERROR_NOT_PERMITTED;
    };
    let info = crate::input::info(caller.as_raw());
    unsafe {
        core::ptr::write_unaligned(output as *mut crate::input_abi::InputInfo, info);
    }
    0
}

fn input_wait_ready(caller: u64) -> bool {
    crate::input::read_ready(caller)
}

fn input_read_event(output: u64, size: u64, flags: u64, version: u64) -> u64 {
    if scheduler::current_user_task_id().is_none() {
        return ERROR_NOT_PERMITTED;
    }
    let expected = core::mem::size_of::<crate::input_abi::InputEvent>();
    if size != expected as u64
        || version != crate::input_abi::INPUT_ABI_VERSION as u64
        || flags & !INPUT_WAIT_NONBLOCK != 0
        || output as usize % core::mem::align_of::<crate::input_abi::InputEvent>() != 0
    {
        return ERROR_INVALID_ARGUMENT;
    }
    if !paging::current_user_range_writable(output, expected) {
        return ERROR_BAD_ADDRESS;
    }
    let Some(caller) = scheduler::current_process_id() else {
        return ERROR_NOT_PERMITTED;
    };

    loop {
        match crate::input::read_event(caller.as_raw()) {
            Ok(Some(event)) => {
                unsafe {
                    core::ptr::write_unaligned(output as *mut crate::input_abi::InputEvent, event);
                }
                return 0;
            }
            Ok(None) if flags & INPUT_WAIT_NONBLOCK != 0 => return ERROR_TRY_AGAIN,
            Ok(None) => {
                let wait_result = scheduler::wait_for_input(input_wait_ready, caller.as_raw());
                if wait_result.is_err() {
                    return ERROR_IO;
                }
            }
            Err(crate::input::InputReadError::NotFocused) => return ERROR_PERMISSION_DENIED,
            Err(crate::input::InputReadError::NoDevice) => return ERROR_NO_DEVICE,
            Err(crate::input::InputReadError::Overflow) => return ERROR_OVERFLOW,
        }
    }
}

fn input_set_focus(target_process_id: u64) -> u64 {
    let current_owner = crate::input::focus_snapshot().0;
    match scheduler::authorize_input_focus(target_process_id, current_owner) {
        Ok(()) => {
            crate::input::set_focus(target_process_id);
            0
        }
        Err(scheduler::InputFocusError::NotUserTask) => ERROR_NOT_PERMITTED,
        Err(scheduler::InputFocusError::InvalidProcessId) => ERROR_INVALID_ARGUMENT,
        Err(scheduler::InputFocusError::NoSuchProcess) => ERROR_NO_SUCH_PROCESS,
        Err(scheduler::InputFocusError::PermissionDenied) => ERROR_PERMISSION_DENIED,
    }
}

fn display_perf_counters(output: u64, size: u64) -> u64 {
    let expected = core::mem::size_of::<crate::display::DisplayPerfCounters>();
    if size as usize != expected {
        return ERROR_INVALID_ARGUMENT;
    }
    if !paging::current_user_range_writable(output, expected) {
        return ERROR_BAD_ADDRESS;
    }
    if !scheduler::display_syscall_allowed() {
        return ERROR_PERMISSION_DENIED;
    }
    let counters = crate::display::take_perf_counters();
    // SAFETY: the complete output range was validated as writable in the
    // current user address space immediately above.
    unsafe {
        core::ptr::write_unaligned(
            output as *mut crate::display::DisplayPerfCounters,
            counters,
        );
    }
    0
}

fn display_info(output: u64, size: u64) -> u64 {
    // Report an unavailable display consistently, even to processes that do
    // not own the active desktop display capability.
    let info = match crate::display::info() {
        Ok(info) => info,
        Err(error) => return map_display_error(error),
    };
    let expected = core::mem::size_of::<crate::display::DisplayInfo>();
    if size as usize != expected {
        return ERROR_INVALID_ARGUMENT;
    }
    if !paging::current_user_range_writable(output, expected) {
        return ERROR_BAD_ADDRESS;
    }
    if !scheduler::display_syscall_allowed() {
        return ERROR_PERMISSION_DENIED;
    }
    unsafe {
        core::ptr::write_unaligned(output as *mut crate::display::DisplayInfo, info);
    }
    0
}

fn create_display_surface(width: u64, height: u64, x: i64, y: i64) -> u64 {
    if let Err(error) = crate::display::info() {
        return map_display_error(error);
    }
    if !scheduler::display_syscall_allowed() {
        return ERROR_PERMISSION_DENIED;
    }
    let Some(owner) = scheduler::current_process_id() else {
        return ERROR_NOT_PERMITTED;
    };
    crate::display::create(owner, width, height, x, y)
        .map_or_else(map_display_error, |handle| handle)
}

fn present_display_surface(request_address: u64) -> u64 {
    if let Err(error) = crate::display::info() {
        return map_display_error(error);
    }
    let size = core::mem::size_of::<crate::display::SurfacePresentRequest>();
    if !paging::current_user_range_accessible(request_address, size) {
        return ERROR_BAD_ADDRESS;
    }
    let request = unsafe {
        core::ptr::read_unaligned(request_address as *const crate::display::SurfacePresentRequest)
    };
    if !crate::display::present_request_header_valid(&request) {
        return ERROR_INVALID_ARGUMENT;
    }
    if !scheduler::display_syscall_allowed() {
        return ERROR_PERMISSION_DENIED;
    }
    let Some(owner) = scheduler::current_process_id() else {
        return ERROR_NOT_PERMITTED;
    };
    crate::display::present(owner, request).map_or_else(map_display_error, |_| 0)
}

fn destroy_display_surface(handle: u64) -> u64 {
    if let Err(error) = crate::display::info() {
        return map_display_error(error);
    }
    if !scheduler::display_syscall_allowed() {
        return ERROR_PERMISSION_DENIED;
    }
    let Some(owner) = scheduler::current_process_id() else {
        return ERROR_NOT_PERMITTED;
    };
    crate::display::destroy(owner, handle).map_or_else(map_display_error, |_| 0)
}

fn map_user_mapping_error(error: scheduler::UserMappingError) -> u64 {
    match error {
        scheduler::UserMappingError::NotUserTask => ERROR_NOT_PERMITTED,
        scheduler::UserMappingError::InvalidArgument => ERROR_INVALID_ARGUMENT,
        scheduler::UserMappingError::OutOfMemory => ERROR_NO_MEMORY,
        scheduler::UserMappingError::MappingFailed => ERROR_IO,
    }
}

fn map_user_heap_error(error: scheduler::UserHeapError) -> u64 {
    match error {
        scheduler::UserHeapError::NotUserTask => ERROR_NOT_PERMITTED,
        scheduler::UserHeapError::InvalidArgument => ERROR_INVALID_ARGUMENT,
        scheduler::UserHeapError::OutOfMemory => ERROR_NO_MEMORY,
        scheduler::UserHeapError::MappingFailed => ERROR_IO,
    }
}

fn map_shared_error(error: scheduler::SharedMemoryError) -> u64 {
    match error {
        scheduler::SharedMemoryError::NotUserTask => ERROR_NOT_PERMITTED,
        scheduler::SharedMemoryError::InvalidArgument => ERROR_INVALID_ARGUMENT,
        scheduler::SharedMemoryError::InvalidHandle => ERROR_BAD_FILE_DESCRIPTOR,
        scheduler::SharedMemoryError::HandleTableFull
        | scheduler::SharedMemoryError::ObjectTableFull => ERROR_TOO_MANY_FILES,
        scheduler::SharedMemoryError::OutOfMemory => ERROR_NO_MEMORY,
        scheduler::SharedMemoryError::TokenExhausted => ERROR_TOO_MANY_TRIES,
        scheduler::SharedMemoryError::TargetNotFound => ERROR_NO_SUCH_PROCESS,
        scheduler::SharedMemoryError::PermissionDenied => ERROR_PERMISSION_DENIED,
        scheduler::SharedMemoryError::AlreadyMapped => ERROR_BUSY,
        scheduler::SharedMemoryError::NotMapped => ERROR_INVALID_ARGUMENT,
        scheduler::SharedMemoryError::Paging(
            crate::paging::PagingError::OutOfMemory | crate::paging::PagingError::NoVirtualRegion,
        ) => ERROR_NO_MEMORY,
        scheduler::SharedMemoryError::Paging(_)
        | scheduler::SharedMemoryError::MappingInconsistent => ERROR_IO,
    }
}

fn map_shared_memory(base_output: u64, size_output: u64, handle: u64) -> u64 {
    if scheduler::current_user_task_id().is_none() {
        return ERROR_NOT_PERMITTED;
    }
    // Keep mapping publication and copy-out in one non-preemptible operation.
    // Otherwise a GRANT holder could revoke the handle after the PTEs are
    // installed but before this process receives the returned virtual address.
    let _preemption = scheduler::PreemptionGuard::new();
    // The guard's depth counter prevents context switches, so IRQ delivery can
    // resume while the mapping and its output pointers are handled atomically.
    interrupts::enable();
    if !paging::current_user_range_writable(base_output, core::mem::size_of::<u64>())
        || !paging::current_user_range_writable(size_output, core::mem::size_of::<u64>())
    {
        return ERROR_BAD_ADDRESS;
    }
    let Some(base_end) = base_output.checked_add(8) else {
        return ERROR_BAD_ADDRESS;
    };
    let Some(size_end) = size_output.checked_add(8) else {
        return ERROR_BAD_ADDRESS;
    };
    if base_output < size_end && size_output < base_end {
        return ERROR_BAD_ADDRESS;
    }
    match scheduler::shared_memory_map(handle) {
        Ok((base, size)) => unsafe {
            core::ptr::write_unaligned(base_output as *mut u64, base);
            core::ptr::write_unaligned(size_output as *mut u64, size);
            0
        },
        Err(error) => map_shared_error(error),
    }
}

fn map_ipc_error(error: scheduler::IpcError) -> u64 {
    match error {
        scheduler::IpcError::NotUserTask => ERROR_NOT_PERMITTED,
        scheduler::IpcError::TargetNotFound => ERROR_NO_SUCH_PROCESS,
        scheduler::IpcError::PermissionDenied => ERROR_PERMISSION_DENIED,
        scheduler::IpcError::QueueFull => ERROR_TRY_AGAIN,
        scheduler::IpcError::InvalidMessage => ERROR_INVALID_ARGUMENT,
    }
}

fn map_ipc_permission_error(error: scheduler::IpcPermissionError) -> u64 {
    match error {
        scheduler::IpcPermissionError::NotUserTask => ERROR_NOT_PERMITTED,
        scheduler::IpcPermissionError::InvalidProcessId => ERROR_INVALID_ARGUMENT,
        scheduler::IpcPermissionError::TargetNotFound => ERROR_NO_SUCH_PROCESS,
        scheduler::IpcPermissionError::PermissionListFull => ERROR_NO_SPACE,
    }
}

fn send_ipc_message(raw_target_pid: u64, address: u64, raw_length: u64) -> u64 {
    if scheduler::current_user_task_id().is_none() {
        return ERROR_NOT_PERMITTED;
    }
    let Some(target_pid) = scheduler::ProcessId::from_raw(raw_target_pid) else {
        return ERROR_NO_SUCH_PROCESS;
    };
    let Ok(length) = usize::try_from(raw_length) else {
        return ERROR_INVALID_ARGUMENT;
    };
    if length == 0 || length > MAX_IPC_MESSAGE_LENGTH {
        return ERROR_INVALID_ARGUMENT;
    }
    if !paging::current_user_range_accessible(address, length) {
        return ERROR_BAD_ADDRESS;
    }

    let mut payload = [0u8; MAX_IPC_MESSAGE_LENGTH];
    unsafe {
        core::ptr::copy_nonoverlapping(address as *const u8, payload.as_mut_ptr(), length);
    }
    scheduler::send_ipc(target_pid, &payload[..length])
        .map_or_else(map_ipc_error, |_| length as u64)
}

fn map_ipc_wait_error(error: scheduler::IpcWaitError) -> u64 {
    match error {
        scheduler::IpcWaitError::NotUserTask => ERROR_NOT_PERMITTED,
        scheduler::IpcWaitError::NoAuthorizedSenders => ERROR_NO_SUCH_PROCESS,
        scheduler::IpcWaitError::SchedulerInactive
        | scheduler::IpcWaitError::InvalidCurrentTask => ERROR_IO,
    }
}

fn receive_ipc_message(
    address: u64,
    raw_capacity: u64,
    sender_pid_address: u64,
    flags: u64,
) -> u64 {
    if scheduler::current_user_task_id().is_none() {
        return ERROR_NOT_PERMITTED;
    }
    if flags & !IPC_RECEIVE_NONBLOCK != 0 {
        return ERROR_INVALID_ARGUMENT;
    }
    let Ok(capacity) = usize::try_from(raw_capacity) else {
        return ERROR_INVALID_ARGUMENT;
    };
    if capacity == 0 || capacity > MAX_IPC_MESSAGE_LENGTH {
        return ERROR_INVALID_ARGUMENT;
    }
    if !paging::current_user_range_writable(address, capacity) {
        return ERROR_BAD_ADDRESS;
    }
    if sender_pid_address != 0 {
        if !paging::current_user_range_writable(sender_pid_address, core::mem::size_of::<u64>()) {
            return ERROR_BAD_ADDRESS;
        }
        let Some(output_end) = address.checked_add(capacity as u64) else {
            return ERROR_BAD_ADDRESS;
        };
        let Some(sender_end) = sender_pid_address.checked_add(core::mem::size_of::<u64>() as u64)
        else {
            return ERROR_BAD_ADDRESS;
        };
        if address < sender_end && sender_pid_address < output_end {
            return ERROR_INVALID_ARGUMENT;
        }
    }

    loop {
        let message = match scheduler::peek_current_ipc() {
            Ok(Some(message)) => message,
            Ok(None) if flags & IPC_RECEIVE_NONBLOCK != 0 => return ERROR_TRY_AGAIN,
            Ok(None) => match scheduler::wait_for_ipc() {
                Ok(()) => continue,
                Err(error) => return map_ipc_wait_error(error),
            },
            Err(error) => return map_ipc_error(error),
        };

        if capacity < message.len() {
            return ERROR_MESSAGE_TOO_LARGE;
        }

        unsafe {
            core::ptr::copy_nonoverlapping(
                message.payload().as_ptr(),
                address as *mut u8,
                message.len(),
            );
            if sender_pid_address != 0 {
                core::ptr::write_unaligned(sender_pid_address as *mut u64, message.sender_pid);
            }
        }
        match scheduler::consume_current_ipc() {
            Ok(Some(consumed)) if consumed == message => return message.len() as u64,
            Ok(_) => return ERROR_IO,
            Err(error) => return map_ipc_error(error),
        }
    }
}

fn map_process_error(error: process::ProcessError) -> u64 {
    match error {
        process::ProcessError::InvalidPath | process::ProcessError::InvalidArguments => {
            ERROR_INVALID_ARGUMENT
        }
        process::ProcessError::NameTooLong => ERROR_NAME_TOO_LONG,
        process::ProcessError::TooManyArguments => ERROR_TOO_MANY_ARGUMENTS,
        process::ProcessError::NotUserTask => ERROR_NOT_PERMITTED,
        process::ProcessError::PermissionDenied
        | process::ProcessError::Vfs(VfsError::PermissionDenied) => ERROR_PERMISSION_DENIED,
        process::ProcessError::NotFound => (-2i64) as u64,
        process::ProcessError::IsDirectory => ERROR_IS_DIRECTORY,
        process::ProcessError::ExecutableTooLarge => ERROR_FILE_TOO_LARGE,
        process::ProcessError::InvalidExecutable => ERROR_NO_EXECUTABLE,
        process::ProcessError::OutOfMemory => ERROR_NO_MEMORY,
        process::ProcessError::Io => ERROR_IO,
        process::ProcessError::Vfs(VfsError::TooManyOpenFiles) => ERROR_TOO_MANY_FILES,
        process::ProcessError::Vfs(VfsError::Busy) => ERROR_BUSY,
        process::ProcessError::Vfs(VfsError::NotMounted) => ERROR_NO_DEVICE,
        process::ProcessError::Vfs(_) => ERROR_IO,
        process::ProcessError::Scheduler(SchedulerError::TaskCapacityReached)
        | process::ProcessError::Scheduler(SchedulerError::TaskGenerationExhausted)
        | process::ProcessError::Scheduler(SchedulerError::ProcessIdExhausted) => {
            ERROR_TOO_MANY_TRIES
        }
        process::ProcessError::Scheduler(SchedulerError::OutOfMemory)
        | process::ProcessError::Scheduler(SchedulerError::AddressSpaceCreationFailed)
        | process::ProcessError::Scheduler(SchedulerError::Paging(
            crate::paging::PagingError::OutOfMemory,
        )) => ERROR_NO_MEMORY,
        process::ProcessError::Scheduler(SchedulerError::NotUserTask) => ERROR_NOT_PERMITTED,
        process::ProcessError::Scheduler(SchedulerError::DisplayServiceBusy) => ERROR_BUSY,
        process::ProcessError::Scheduler(SchedulerError::SessionClosed) => ERROR_BUSY,
        process::ProcessError::Scheduler(SchedulerError::InvalidPipeDescriptor) => {
            ERROR_BAD_FILE_DESCRIPTOR
        }
        process::ProcessError::Scheduler(SchedulerError::PipeDirectionMismatch) => {
            ERROR_INVALID_ARGUMENT
        }
        process::ProcessError::Scheduler(SchedulerError::PipeInvariant) => ERROR_IO,
        process::ProcessError::Scheduler(SchedulerError::IpcPermissionCapacity) => ERROR_NO_SPACE,
        process::ProcessError::Scheduler(SchedulerError::Elf(_))
        | process::ProcessError::Scheduler(SchedulerError::InvalidUserProgram)
        | process::ProcessError::Scheduler(SchedulerError::UserProgramTooLarge) => {
            ERROR_NO_EXECUTABLE
        }
        process::ProcessError::Scheduler(_) => ERROR_IO,
    }
}

/// Copies a bounded NUL-terminated string while validating each user page
/// before its first dereference. The returned bytes exclude the terminator.
fn copy_user_string(address: u64, destination: &mut [u8; 256]) -> Result<usize, u64> {
    let mut checked_page = u64::MAX;
    for index in 0..destination.len() {
        let current = address.checked_add(index as u64).ok_or(ERROR_BAD_ADDRESS)?;
        let page = current & !((crate::memory::PAGE_SIZE as u64) - 1);
        if page != checked_page {
            if !paging::current_user_range_accessible(current, 1) {
                return Err(ERROR_BAD_ADDRESS);
            }
            checked_page = page;
        }

        let byte = unsafe { (current as *const u8).read_volatile() };
        if byte == 0 {
            return Ok(index);
        }
        if index == scheduler::MAX_PROCESS_ARGUMENT_LENGTH {
            return Err(ERROR_TOO_MANY_ARGUMENTS);
        }
        destination[index] = byte;
    }

    Err(ERROR_TOO_MANY_ARGUMENTS)
}

fn spawn_user_process(
    path_address: u64,
    raw_path_length: u64,
    argv_address: u64,
    raw_argc: u64,
) -> u64 {
    spawn_user_process_with_bindings(
        path_address,
        raw_path_length,
        argv_address,
        raw_argc,
        crate::pipe_abi::NO_PIPE_DESCRIPTOR,
        crate::pipe_abi::NO_PIPE_DESCRIPTOR,
        crate::pipe_abi::NO_PIPE_DESCRIPTOR,
        false,
        false,
        false,
        false,
    )
}

fn spawn_user_process_with_stdio(options_address: u64) -> u64 {
    if scheduler::current_user_task_id().is_none() {
        return ERROR_NOT_PERMITTED;
    }
    let options_size = core::mem::size_of::<crate::pipe_abi::SpawnWithStdioOptions>();
    if !paging::current_user_range_accessible(options_address, options_size) {
        return ERROR_BAD_ADDRESS;
    }
    let options = unsafe {
        (options_address as *const crate::pipe_abi::SpawnWithStdioOptions).read_unaligned()
    };
    if !options.version_valid() {
        return ERROR_INVALID_ARGUMENT;
    }
    spawn_user_process_with_bindings(
        options.path_ptr,
        options.path_len,
        options.argv_ptr,
        options.argc,
        options.stdin_read_fd,
        options.stdout_write_fd,
        crate::pipe_abi::NO_PIPE_DESCRIPTOR,
        false,
        false,
        false,
        false,
    )
}

fn spawn_user_process_with_bindings(
    path_address: u64,
    raw_path_length: u64,
    argv_address: u64,
    raw_argc: u64,
    stdin_read_fd: u64,
    stdout_write_fd: u64,
    stderr_write_fd: u64,
    stdin_at_eof: bool,
    inherit_stdio: bool,
    take_input_focus: bool,
    display_service: bool,
) -> u64 {
    // Reject kernel-owned ring-3 workers before allocating the large bounded
    // argument-capture buffers or touching any user-supplied pointer.
    if scheduler::current_user_task_id().is_none() {
        return ERROR_NOT_PERMITTED;
    }

    let Ok(argc) = usize::try_from(raw_argc) else {
        return ERROR_INVALID_ARGUMENT;
    };
    if argc == 0 {
        return ERROR_INVALID_ARGUMENT;
    }
    if argc > scheduler::MAX_PROCESS_ARGUMENTS {
        return ERROR_TOO_MANY_ARGUMENTS;
    }
    let Ok(path_length) = usize::try_from(raw_path_length) else {
        return ERROR_INVALID_ARGUMENT;
    };
    if path_length == 0 || path_length > MAX_PROCESS_PATH_LENGTH {
        return ERROR_INVALID_ARGUMENT;
    }
    if !paging::current_user_range_accessible(path_address, path_length) {
        return ERROR_BAD_ADDRESS;
    }

    // Capture the path into kernel-owned storage before any VFS operation.
    // The parent cannot mutate or invalidate process metadata after validation.
    let mut path_storage = [0u8; MAX_PROCESS_PATH_LENGTH];
    unsafe {
        core::ptr::copy_nonoverlapping(
            path_address as *const u8,
            path_storage.as_mut_ptr(),
            path_length,
        );
    }
    if path_storage[..path_length].contains(&0) {
        return ERROR_INVALID_ARGUMENT;
    }

    let Some(table_length) = argc.checked_mul(core::mem::size_of::<u64>()) else {
        return ERROR_INVALID_ARGUMENT;
    };
    if !paging::current_user_range_accessible(argv_address, table_length) {
        return ERROR_BAD_ADDRESS;
    }

    // The maximum fixed capture is 16 * 256 bytes. No VFS or scheduler work
    // begins until every argument has been copied into kernel-owned storage.
    let mut argument_storage = [[0u8; 256]; scheduler::MAX_PROCESS_ARGUMENTS];
    let mut argument_lengths = [0usize; scheduler::MAX_PROCESS_ARGUMENTS];
    let mut total_bytes = 0usize;

    for index in 0..argc {
        let Some(pointer_offset) = index.checked_mul(core::mem::size_of::<u64>()) else {
            return ERROR_INVALID_ARGUMENT;
        };
        let Some(pointer_address) = argv_address.checked_add(pointer_offset as u64) else {
            return ERROR_BAD_ADDRESS;
        };
        let argument_address = unsafe { (pointer_address as *const u64).read_unaligned() };
        let length = match copy_user_string(argument_address, &mut argument_storage[index]) {
            Ok(length) => length,
            Err(error) => return error,
        };
        if index == 0 && length == 0 {
            return ERROR_INVALID_ARGUMENT;
        }
        let Some(argument_size) = length.checked_add(1) else {
            return ERROR_INVALID_ARGUMENT;
        };
        let Some(new_total) = total_bytes.checked_add(argument_size) else {
            return ERROR_INVALID_ARGUMENT;
        };
        if new_total > scheduler::MAX_PROCESS_ARGUMENT_BYTES {
            return ERROR_TOO_MANY_ARGUMENTS;
        }
        total_bytes = new_total;
        argument_lengths[index] = length;
    }

    let argument_slices: [&[u8]; scheduler::MAX_PROCESS_ARGUMENTS] =
        core::array::from_fn(|index| &argument_storage[index][..argument_lengths[index]]);

    let spawned = if display_service {
        process::spawn_display_service_with_options(
            &path_storage[..path_length],
            &argument_slices[..argc],
            stdin_read_fd,
            stdout_write_fd,
            stdin_at_eof,
        )
    } else {
        process::spawn_with_options_v2(
            &path_storage[..path_length],
            &argument_slices[..argc],
            stdin_read_fd,
            stdout_write_fd,
            stderr_write_fd,
            stdin_at_eof,
            inherit_stdio,
            take_input_focus,
        )
    };
    spawned.map_or_else(map_process_error, |pid| pid.as_raw())
}

fn spawn_user_process_with_options(options_address: u64) -> u64 {
    if scheduler::current_user_task_id().is_none() {
        return ERROR_NOT_PERMITTED;
    }
    let header_size = core::mem::size_of::<[u64; 2]>();
    if !paging::current_user_range_accessible(options_address, header_size) {
        return ERROR_BAD_ADDRESS;
    }
    let header = unsafe { (options_address as *const [u64; 2]).read_unaligned() };
    match (header[0], header[1]) {
        (crate::process_abi::SPAWN_OPTIONS_VERSION, size)
            if size == core::mem::size_of::<crate::process_abi::SpawnOptions>() as u64 =>
        {
            let options_size = core::mem::size_of::<crate::process_abi::SpawnOptions>();
            if !paging::current_user_range_accessible(options_address, options_size) {
                return ERROR_BAD_ADDRESS;
            }
            let options = unsafe {
                (options_address as *const crate::process_abi::SpawnOptions).read_unaligned()
            };
            if !options.valid_header()
                || (options.flags & crate::process_abi::SPAWN_STDIN_AT_EOF != 0
                    && options.stdin_read_fd != crate::pipe_abi::NO_PIPE_DESCRIPTOR)
            {
                return ERROR_INVALID_ARGUMENT;
            }
            spawn_user_process_with_bindings(
                options.path_ptr,
                options.path_len,
                options.argv_ptr,
                options.argc,
                options.stdin_read_fd,
                options.stdout_write_fd,
                crate::pipe_abi::NO_PIPE_DESCRIPTOR,
                options.flags & crate::process_abi::SPAWN_STDIN_AT_EOF != 0,
                false,
                false,
                false,
            )
        }
        (crate::process_abi::SPAWN_OPTIONS_V2_VERSION, size)
            if size == core::mem::size_of::<crate::process_abi::SpawnOptionsV2>() as u64 =>
        {
            let options_size = core::mem::size_of::<crate::process_abi::SpawnOptionsV2>();
            if !paging::current_user_range_accessible(options_address, options_size) {
                return ERROR_BAD_ADDRESS;
            }
            let options = unsafe {
                (options_address as *const crate::process_abi::SpawnOptionsV2).read_unaligned()
            };
            if !options.valid_header()
                || (options.flags & crate::process_abi::SPAWN_STDIN_AT_EOF != 0
                    && options.stdin_read_fd != crate::pipe_abi::NO_PIPE_DESCRIPTOR)
            {
                return ERROR_INVALID_ARGUMENT;
            }
            spawn_user_process_with_bindings(
                options.path_ptr,
                options.path_len,
                options.argv_ptr,
                options.argc,
                options.stdin_read_fd,
                options.stdout_write_fd,
                options.stderr_write_fd,
                options.flags & crate::process_abi::SPAWN_STDIN_AT_EOF != 0,
                options.flags & crate::process_abi::SPAWN_INHERIT_STDIO != 0,
                options.flags & crate::process_abi::SPAWN_TAKE_INPUT_FOCUS != 0,
                options.flags & crate::process_abi::SPAWN_DISPLAY_SERVICE != 0,
            )
        }
        _ => ERROR_INVALID_ARGUMENT,
    }
}
fn snapshot_user_processes(address: u64, raw_size: u64) -> u64 {
    if scheduler::current_user_task_id().is_none() {
        return ERROR_NOT_PERMITTED;
    }
    let size = core::mem::size_of::<crate::process_abi::ProcessSnapshot>();
    if raw_size != size as u64 {
        return ERROR_INVALID_ARGUMENT;
    }
    if address & 7 != 0 || !paging::current_user_range_writable(address, size) {
        return ERROR_BAD_ADDRESS;
    }
    let requested =
        unsafe { (address as *const crate::process_abi::ProcessSnapshot).read_unaligned() };
    if requested.version != crate::process_abi::PROCESS_ABI_VERSION
        || requested.size != size as u64
        || requested.record_size != core::mem::size_of::<crate::process_abi::ProcessRecord>() as u32
    {
        return ERROR_INVALID_ARGUMENT;
    }
    match scheduler::snapshot_direct_children() {
        Ok(snapshot) => {
            unsafe {
                core::ptr::write_unaligned(
                    address as *mut crate::process_abi::ProcessSnapshot,
                    snapshot,
                );
            }
            snapshot.count as u64
        }
        Err(error) => map_wait_error(error),
    }
}

fn map_wait_any_error(error: scheduler::WaitAnyError) -> u64 {
    match error {
        scheduler::WaitAnyError::SchedulerInactive
        | scheduler::WaitAnyError::InvalidCurrentTask => ERROR_IO,
        scheduler::WaitAnyError::NotUserTask => ERROR_NOT_PERMITTED,
        scheduler::WaitAnyError::InvalidMask => ERROR_INVALID_ARGUMENT,
        scheduler::WaitAnyError::InvalidPipeDescriptor => ERROR_BAD_FILE_DESCRIPTOR,
    }
}

fn map_sleep_error(error: scheduler::SleepError) -> u64 {
    match error {
        scheduler::SleepError::Interrupted => ERROR_INTERRUPTED,
        _ => ERROR_IO,
    }
}

fn map_wait_error(error: scheduler::WaitError) -> u64 {
    match error {
        scheduler::WaitError::NotUserTask => ERROR_NOT_PERMITTED,
        scheduler::WaitError::SchedulerInactive
        | scheduler::WaitError::InterruptsDisabled
        | scheduler::WaitError::InvalidCurrentTask
        | scheduler::WaitError::MissingExitCode => ERROR_IO,
        scheduler::WaitError::Interrupted => ERROR_INTERRUPTED,
        scheduler::WaitError::InvalidTaskId
        | scheduler::WaitError::SelfWait
        | scheduler::WaitError::NotChild => ERROR_NO_CHILD,
    }
}

fn wait_for_user_child(raw_process_id: u64, status_address: u64) -> u64 {
    if scheduler::current_user_task_id().is_none() {
        return ERROR_NOT_PERMITTED;
    }

    let Some(process_id) = scheduler::ProcessId::from_raw(raw_process_id) else {
        return ERROR_NO_CHILD;
    };
    if status_address != 0
        && !paging::current_user_range_writable(status_address, core::mem::size_of::<i64>())
    {
        return ERROR_BAD_ADDRESS;
    }

    match scheduler::wait_for_child(process_id) {
        Ok(exit_code) => {
            if status_address != 0 {
                unsafe {
                    core::ptr::write_unaligned(status_address as *mut i64, exit_code);
                }
            }
            0
        }
        Err(error) => map_wait_error(error),
    }
}

fn try_wait_for_user_child(raw_process_id: u64, status_address: u64) -> u64 {
    if scheduler::current_user_task_id().is_none() {
        return ERROR_NOT_PERMITTED;
    }
    let Some(process_id) = scheduler::ProcessId::from_raw(raw_process_id) else {
        return ERROR_NO_CHILD;
    };
    if status_address != 0
        && !paging::current_user_range_writable(status_address, core::mem::size_of::<i64>())
    {
        return ERROR_BAD_ADDRESS;
    }
    match scheduler::try_wait_for_child(process_id) {
        Ok(Some(exit_code)) => {
            if status_address != 0 {
                unsafe {
                    core::ptr::write_unaligned(status_address as *mut i64, exit_code);
                }
            }
            0
        }
        Ok(None) => ERROR_TRY_AGAIN,
        Err(error) => map_wait_error(error),
    }
}

/// Verifies explicit EACCES mapping at both process-execution and file APIs.
pub fn process_permission_mapping_self_test() -> bool {
    map_process_error(process::ProcessError::PermissionDenied) == ERROR_PERMISSION_DENIED
        && map_process_error(process::ProcessError::Vfs(VfsError::PermissionDenied))
            == ERROR_PERMISSION_DENIED
        && map_user_file_error(scheduler::UserFileError::PermissionDenied)
            == ERROR_PERMISSION_DENIED
}

fn map_user_file_error(error: scheduler::UserFileError) -> u64 {
    match error {
        scheduler::UserFileError::NotUserTask => ERROR_NOT_PERMITTED,
        scheduler::UserFileError::InvalidDescriptor => ERROR_BAD_FILE_DESCRIPTOR,
        scheduler::UserFileError::DescriptorTableFull => ERROR_TOO_MANY_FILES,
        scheduler::UserFileError::InvalidFlags | scheduler::UserFileError::InvalidPath => {
            ERROR_INVALID_ARGUMENT
        }
        scheduler::UserFileError::NameTooLong => ERROR_NAME_TOO_LONG,
        scheduler::UserFileError::PermissionDenied => ERROR_PERMISSION_DENIED,
        scheduler::UserFileError::IsDirectory => ERROR_IS_DIRECTORY,
        scheduler::UserFileError::NotDirectory => ERROR_NOT_DIRECTORY,
        scheduler::UserFileError::DirectoryBufferTooSmall => ERROR_INVALID_ARGUMENT,
        scheduler::UserFileError::BrokenPipe => ERROR_BROKEN_PIPE,
        scheduler::UserFileError::Interrupted => ERROR_INTERRUPTED,
        scheduler::UserFileError::PipeInvariant => ERROR_IO,
        scheduler::UserFileError::PipeTableFull => ERROR_NO_MEMORY,
        scheduler::UserFileError::PipeGenerationExhausted => (-11i64) as u64,
        scheduler::UserFileError::PipeDirectionMismatch => ERROR_INVALID_ARGUMENT,
        scheduler::UserFileError::Vfs(crate::vfs::VfsError::NotMounted) => ERROR_NO_DEVICE,
        scheduler::UserFileError::Vfs(crate::vfs::VfsError::PermissionDenied) => {
            ERROR_PERMISSION_DENIED
        }
        scheduler::UserFileError::Vfs(crate::vfs::VfsError::TooManyOpenFiles) => {
            ERROR_TOO_MANY_FILES
        }
        scheduler::UserFileError::Vfs(crate::vfs::VfsError::TemporaryRegistryFull) => {
            ERROR_NO_SPACE
        }
        scheduler::UserFileError::Vfs(crate::vfs::VfsError::TemporaryPathTooLong) => {
            ERROR_NAME_TOO_LONG
        }
        scheduler::UserFileError::Vfs(crate::vfs::VfsError::DirectoryBufferTooSmall) => {
            ERROR_INVALID_ARGUMENT
        }
        scheduler::UserFileError::Vfs(crate::vfs::VfsError::Fat32(
            crate::fat32::Fat32Error::InvalidPath,
        )) => ERROR_INVALID_ARGUMENT,
        scheduler::UserFileError::Vfs(crate::vfs::VfsError::Jfs(crate::jfs::Error::NotFound)) => {
            (-2i64) as u64
        }
        scheduler::UserFileError::Vfs(crate::vfs::VfsError::Fat32(
            crate::fat32::Fat32Error::NotFound,
        )) => (-2i64) as u64,
        scheduler::UserFileError::Vfs(crate::vfs::VfsError::Fat32(
            crate::fat32::Fat32Error::NotDirectory,
        )) => ERROR_NOT_DIRECTORY,
        scheduler::UserFileError::Vfs(crate::vfs::VfsError::Fat32(
            crate::fat32::Fat32Error::IsDirectory,
        )) => ERROR_IS_DIRECTORY,
        scheduler::UserFileError::Vfs(crate::vfs::VfsError::Fat32(
            crate::fat32::Fat32Error::AlreadyExists,
        ))
        | scheduler::UserFileError::Vfs(crate::vfs::VfsError::Jfs(
            crate::jfs::Error::AlreadyExists,
        )) => ERROR_FILE_EXISTS,
        scheduler::UserFileError::Vfs(crate::vfs::VfsError::Fat32(
            crate::fat32::Fat32Error::NoSpace,
        ))
        | scheduler::UserFileError::Vfs(crate::vfs::VfsError::Jfs(crate::jfs::Error::NoSpace)) => {
            ERROR_NO_SPACE
        }
        scheduler::UserFileError::Vfs(crate::vfs::VfsError::Jfs(
            crate::jfs::Error::DirectoryNotEmpty,
        )) => ERROR_DIRECTORY_NOT_EMPTY,
        scheduler::UserFileError::Vfs(crate::vfs::VfsError::Jfs(
            crate::jfs::Error::FileTooLarge,
        )) => ERROR_FILE_TOO_LARGE,
        scheduler::UserFileError::Vfs(crate::vfs::VfsError::Jfs(
            crate::jfs::Error::IsDirectory,
        )) => ERROR_IS_DIRECTORY,
        scheduler::UserFileError::Vfs(crate::vfs::VfsError::Jfs(
            crate::jfs::Error::NotDirectory,
        )) => ERROR_NOT_DIRECTORY,
        scheduler::UserFileError::Vfs(crate::vfs::VfsError::Jfs(crate::jfs::Error::ReadOnly)) => {
            ERROR_PERMISSION_DENIED
        }
        scheduler::UserFileError::Vfs(crate::vfs::VfsError::Busy) => ERROR_BUSY,
        scheduler::UserFileError::Vfs(crate::vfs::VfsError::Fat32(
            crate::fat32::Fat32Error::DirectoryNotEmpty,
        )) => ERROR_DIRECTORY_NOT_EMPTY,
        scheduler::UserFileError::Vfs(crate::vfs::VfsError::Fat32(
            crate::fat32::Fat32Error::FileTooLarge,
        )) => ERROR_FILE_TOO_LARGE,
        scheduler::UserFileError::Vfs(_) => ERROR_IO,
    }
}

fn publish_user_temporary_file(request_address: u64, raw_request_length: u64) -> u64 {
    if scheduler::current_user_task_id().is_none() {
        return ERROR_NOT_PERMITTED;
    }
    let expected_request_size =
        core::mem::size_of::<crate::temporary_file_abi::TemporaryPublicationRequest>();
    if raw_request_length != expected_request_size as u64
        || !paging::current_user_range_accessible(request_address, expected_request_size)
    {
        return if raw_request_length != expected_request_size as u64 {
            ERROR_INVALID_ARGUMENT
        } else {
            ERROR_BAD_ADDRESS
        };
    }
    let request = unsafe {
        core::ptr::read_unaligned(
            request_address as *const crate::temporary_file_abi::TemporaryPublicationRequest,
        )
    };
    if request.version != crate::temporary_file_abi::TEMPORARY_FILE_ABI_VERSION
        || request.size as usize != expected_request_size
        || request.result_size
            != core::mem::size_of::<crate::temporary_file_abi::TemporaryPublicationResult>() as u64
    {
        return ERROR_INVALID_ARGUMENT;
    }
    let result_size = core::mem::size_of::<crate::temporary_file_abi::TemporaryPublicationResult>();
    if !paging::current_user_range_writable(request.result_ptr, result_size) {
        return ERROR_BAD_ADDRESS;
    }
    let (temporary_path, temporary_length, target_path, target_length) =
        match capture_user_two_paths(
            request.temporary_path_ptr,
            request.temporary_path_length,
            request.target_path_ptr,
            request.target_path_length,
        ) {
            Ok(paths) => paths,
            Err(error) => return error,
        };
    let mut result = crate::temporary_file_abi::TemporaryPublicationResult::empty();
    if let Err(error) = scheduler::publish_user_temporary_file(
        &temporary_path[..temporary_length],
        &target_path[..target_length],
        &mut result,
    ) {
        return map_user_file_error(error);
    }
    unsafe {
        core::ptr::write_unaligned(
            request.result_ptr as *mut crate::temporary_file_abi::TemporaryPublicationResult,
            result,
        );
    }
    result.outcome as u64
}

fn create_user_temporary_file(address: u64, raw_length: u64) -> u64 {
    if scheduler::current_user_task_id().is_none() {
        return ERROR_NOT_PERMITTED;
    }
    let mut path = [0u8; MAX_PROCESS_PATH_LENGTH];
    let length = match copy_user_path(address, raw_length, &mut path) {
        Ok(length) => length,
        Err(error) => return error,
    };
    scheduler::create_user_temporary_file(&path[..length])
        .map_or_else(map_user_file_error, |descriptor| descriptor)
}

/// Copies and validates a complete path into fixed kernel-owned storage.
fn copy_user_path(
    address: u64,
    raw_length: u64,
    destination: &mut [u8; MAX_PROCESS_PATH_LENGTH],
) -> Result<usize, u64> {
    let length = usize::try_from(raw_length).map_err(|_| ERROR_INVALID_ARGUMENT)?;
    if length == 0 || length > MAX_PROCESS_PATH_LENGTH {
        return Err(ERROR_INVALID_ARGUMENT);
    }
    if !paging::current_user_range_accessible(address, length) {
        return Err(ERROR_BAD_ADDRESS);
    }
    unsafe {
        core::ptr::copy_nonoverlapping(address as *const u8, destination.as_mut_ptr(), length);
    }
    if destination[..length].contains(&0) {
        return Err(ERROR_INVALID_ARGUMENT);
    }
    Ok(length)
}

fn mutate_user_path(
    address: u64,
    raw_length: u64,
    operation: fn(&[u8]) -> Result<(), scheduler::UserFileError>,
) -> u64 {
    if scheduler::current_user_task_id().is_none() {
        return ERROR_NOT_PERMITTED;
    }
    let mut path = [0u8; MAX_PROCESS_PATH_LENGTH];
    let length = match copy_user_path(address, raw_length, &mut path) {
        Ok(length) => length,
        Err(error) => return error,
    };
    operation(&path[..length]).map_or_else(map_user_file_error, |_| 0)
}

/// Captures both operands completely before the scheduler can mutate the volume.
fn capture_user_two_paths(
    first_address: u64,
    first_length: u64,
    second_address: u64,
    second_length: u64,
) -> Result<
    (
        [u8; MAX_PROCESS_PATH_LENGTH],
        usize,
        [u8; MAX_PROCESS_PATH_LENGTH],
        usize,
    ),
    u64,
> {
    let mut first = [0u8; MAX_PROCESS_PATH_LENGTH];
    let first_length = copy_user_path(first_address, first_length, &mut first)?;
    let mut second = [0u8; MAX_PROCESS_PATH_LENGTH];
    let second_length = copy_user_path(second_address, second_length, &mut second)?;
    Ok((first, first_length, second, second_length))
}

fn mutate_user_two_paths(
    first_address: u64,
    first_length: u64,
    second_address: u64,
    second_length: u64,
    operation: fn(&[u8], &[u8]) -> Result<(), scheduler::UserFileError>,
) -> u64 {
    if scheduler::current_user_task_id().is_none() {
        return ERROR_NOT_PERMITTED;
    }
    let (first, first_length, second, second_length) =
        match capture_user_two_paths(first_address, first_length, second_address, second_length) {
            Ok(paths) => paths,
            Err(error) => return error,
        };
    operation(&first[..first_length], &second[..second_length])
        .map_or_else(map_user_file_error, |_| 0)
}

fn copy_user_two_paths(
    first_address: u64,
    first_length: u64,
    second_address: u64,
    second_length: u64,
) -> u64 {
    if scheduler::current_user_task_id().is_none() {
        return ERROR_NOT_PERMITTED;
    }
    let (first, first_length, second, second_length) =
        match capture_user_two_paths(first_address, first_length, second_address, second_length) {
            Ok(paths) => paths,
            Err(error) => return error,
        };
    scheduler::copy_user_path(&first[..first_length], &second[..second_length])
        .map_or_else(map_user_file_error, |copied| copied)
}

fn list_user_open_handles(
    path_address: u64,
    raw_path_length: u64,
    output_address: u64,
    raw_output_length: u64,
) -> u64 {
    if scheduler::current_user_task_id().is_none() {
        return ERROR_NOT_PERMITTED;
    }
    let expected_length = core::mem::size_of::<OpenHandleList>();
    if raw_output_length != expected_length as u64 {
        return ERROR_INVALID_ARGUMENT;
    }
    if !paging::current_user_range_writable(output_address, expected_length) {
        return ERROR_BAD_ADDRESS;
    }
    let mut path = [0u8; MAX_PROCESS_PATH_LENGTH];
    let path_length = match copy_user_path(path_address, raw_path_length, &mut path) {
        Ok(length) => length,
        Err(error) => return error,
    };
    let mut output = OpenHandleList::empty();
    if let Err(error) = scheduler::list_user_open_handles(&path[..path_length], &mut output) {
        return map_user_file_error(error);
    }
    unsafe {
        core::ptr::write_unaligned(output_address as *mut OpenHandleList, output);
    }
    output.written as u64
}

/// Maps process CWD errors to stable negative errno values.
fn map_cwd_error(error: scheduler::CwdError) -> u64 {
    match error {
        scheduler::CwdError::NotUserTask => ERROR_NOT_PERMITTED,
        scheduler::CwdError::InvalidPath => ERROR_INVALID_ARGUMENT,
        scheduler::CwdError::NameTooLong => ERROR_NAME_TOO_LONG,
        scheduler::CwdError::NotDirectory => ERROR_NOT_DIRECTORY,
        scheduler::CwdError::BufferTooSmall => ERROR_RANGE,
        scheduler::CwdError::Vfs(VfsError::NotMounted) => ERROR_NO_DEVICE,
        scheduler::CwdError::Vfs(VfsError::PermissionDenied) => ERROR_PERMISSION_DENIED,
        scheduler::CwdError::Vfs(VfsError::Fat32(crate::fat32::Fat32Error::InvalidPath)) => {
            ERROR_INVALID_ARGUMENT
        }
        scheduler::CwdError::Vfs(VfsError::Fat32(crate::fat32::Fat32Error::NotFound)) => {
            (-2i64) as u64
        }
        scheduler::CwdError::Vfs(VfsError::Fat32(crate::fat32::Fat32Error::NotDirectory)) => {
            ERROR_NOT_DIRECTORY
        }
        scheduler::CwdError::Vfs(_) => ERROR_IO,
    }
}

fn change_user_directory(address: u64, raw_length: u64) -> u64 {
    if scheduler::current_user_task_id().is_none() {
        return ERROR_NOT_PERMITTED;
    }
    let Ok(length) = usize::try_from(raw_length) else {
        return ERROR_INVALID_ARGUMENT;
    };
    if length == 0 || length > MAX_PROCESS_PATH_LENGTH {
        return ERROR_INVALID_ARGUMENT;
    }
    if !paging::current_user_range_accessible(address, length) {
        return ERROR_BAD_ADDRESS;
    }

    let mut path = [0u8; MAX_PROCESS_PATH_LENGTH];
    unsafe {
        core::ptr::copy_nonoverlapping(address as *const u8, path.as_mut_ptr(), length);
    }
    if path[..length].contains(&0) {
        return ERROR_INVALID_ARGUMENT;
    }
    scheduler::change_directory(&path[..length]).map_or_else(map_cwd_error, |_| 0)
}

fn get_user_working_directory(address: u64, raw_length: u64) -> u64 {
    if scheduler::current_user_task_id().is_none() {
        return ERROR_NOT_PERMITTED;
    }
    let Ok(length) = usize::try_from(raw_length) else {
        return ERROR_INVALID_ARGUMENT;
    };
    if length == 0 || length > MAX_PROCESS_PATH_LENGTH + 1 {
        return ERROR_INVALID_ARGUMENT;
    }
    if !paging::current_user_range_writable(address, length) {
        return ERROR_BAD_ADDRESS;
    }

    let output = unsafe { core::slice::from_raw_parts_mut(address as *mut u8, length) };
    scheduler::copy_current_working_directory(output)
        .map_or_else(map_cwd_error, |written| written as u64)
}

fn open_user_file(address: u64, raw_length: u64, flags: u64) -> u64 {
    if raw_length == 0 || raw_length > MAX_PATH_LENGTH {
        return ERROR_INVALID_ARGUMENT;
    }
    let length = raw_length as usize;
    if !paging::current_user_range_accessible(address, length) {
        return ERROR_BAD_ADDRESS;
    }

    let path = unsafe { core::slice::from_raw_parts(address as *const u8, length) };
    if path.contains(&0) {
        return ERROR_INVALID_ARGUMENT;
    }
    scheduler::open_user_file(path, flags).unwrap_or_else(map_user_file_error)
}

fn getdents_user_directory(descriptor: u64, address: u64, raw_length: u64) -> u64 {
    if raw_length == 0 || raw_length > MAX_GETDENTS_LENGTH {
        return ERROR_INVALID_ARGUMENT;
    }
    let length = raw_length as usize;
    // Validate the entire destination before the VFS cursor is even inspected.
    if !paging::current_user_range_writable(address, length) {
        return ERROR_BAD_ADDRESS;
    }
    let output = unsafe { core::slice::from_raw_parts_mut(address as *mut u8, length) };
    scheduler::getdents_user_directory(descriptor, output)
        .map_or_else(map_user_file_error, |written| written as u64)
}

fn read_user_descriptor(descriptor: u64, address: u64, raw_length: u64, flags: u64) -> u64 {
    if raw_length > MAX_READ_LENGTH || flags & !READ_NONBLOCK != 0 {
        return ERROR_INVALID_ARGUMENT;
    }
    let nonblocking = flags & READ_NONBLOCK != 0;
    // Standard output and error are never readable, including zero-byte reads.
    if descriptor == 1 || descriptor == 2 {
        return ERROR_BAD_FILE_DESCRIPTOR;
    }
    let length = raw_length as usize;
    if length == 0 {
        if descriptor == 0 {
            return 0;
        }
        return scheduler::read_user_file(descriptor, &mut [])
            .map_or_else(map_user_file_error, |read| read as u64);
    }
    // Validate the complete destination before either TTY blocking or VFS I/O.
    if !paging::current_user_range_writable(address, length) {
        return ERROR_BAD_ADDRESS;
    }

    let output = unsafe { core::slice::from_raw_parts_mut(address as *mut u8, length) };
    match descriptor {
        0 => match scheduler::current_stdin_pipe() {
            Some(identity) if nonblocking => crate::pipes::try_read(identity, output)
                .map_or_else(map_pipe_io_error, |read| {
                    read.map_or(ERROR_TRY_AGAIN, |count| count as u64)
                }),
            Some(identity) => crate::pipes::read(identity, output)
                .map_or_else(map_pipe_io_error, |read| read as u64),
            None if scheduler::current_stdin_at_eof() => 0,
            None if nonblocking => ERROR_TRY_AGAIN,
            None => tty::read(output).map_or_else(map_tty_error, |read| read as u64),
        },
        1 | 2 => ERROR_BAD_FILE_DESCRIPTOR,
        _ if nonblocking => scheduler::read_user_file_nonblocking(descriptor, output)
            .map_or_else(map_user_file_error, |read| {
                read.map_or(ERROR_TRY_AGAIN, |count| count as u64)
            }),
        _ => match scheduler::read_user_file(descriptor, output) {
            Ok(read) => read as u64,
            Err(error) => map_user_file_error(error),
        },
    }
}

fn map_tty_error(error: tty::TtyError) -> u64 {
    match error {
        tty::TtyError::DeviceUnavailable => ERROR_NO_DEVICE,
        tty::TtyError::ReaderBusy => ERROR_BUSY,
        tty::TtyError::SchedulerUnavailable => ERROR_IO,
    }
}

fn write_user_descriptor(descriptor: u64, address: u64, raw_length: u64) -> u64 {
    if raw_length > MAX_FILE_WRITE_LENGTH {
        return ERROR_INVALID_ARGUMENT;
    }
    // stdin is read-only even when the requested write length is zero.
    if descriptor == 0 {
        return ERROR_BAD_FILE_DESCRIPTOR;
    }
    let length = raw_length as usize;
    if length == 0 {
        if descriptor == 1 || descriptor == 2 {
            return 0;
        }
        return scheduler::write_user_file(descriptor, &[])
            .map_or_else(map_user_file_error, |written| written as u64);
    }
    if !paging::current_user_range_accessible(address, length) {
        return ERROR_BAD_ADDRESS;
    }

    let input = unsafe { core::slice::from_raw_parts(address as *const u8, length) };
    match descriptor {
        1 => match scheduler::current_stdout_pipe() {
            Some(identity) => crate::pipes::write(identity, input)
                .map_or_else(map_pipe_io_error, |written| written as u64),
            None => {
                serial_write(input);
                length as u64
            }
        },
        2 => match scheduler::current_stderr_pipe() {
            Some(identity) => crate::pipes::write(identity, input)
                .map_or_else(map_pipe_io_error, |written| written as u64),
            None => {
                serial_write(input);
                length as u64
            }
        },
        _ => match scheduler::write_user_file(descriptor, input) {
            Ok(written) => written as u64,
            Err(error) => map_user_file_error(error),
        },
    }
}

fn map_pipe_io_error(error: crate::pipes::PipeIoError) -> u64 {
    match error {
        crate::pipes::PipeIoError::InvalidDescriptor => ERROR_BAD_FILE_DESCRIPTOR,
        crate::pipes::PipeIoError::DirectionMismatch => ERROR_INVALID_ARGUMENT,
        crate::pipes::PipeIoError::InvalidWriteSize => ERROR_INVALID_ARGUMENT,
        crate::pipes::PipeIoError::BrokenPipe => ERROR_BROKEN_PIPE,
        crate::pipes::PipeIoError::Interrupted => ERROR_INTERRUPTED,
        crate::pipes::PipeIoError::Invariant | crate::pipes::PipeIoError::SchedulerUnavailable => {
            ERROR_IO
        }
        crate::pipes::PipeIoError::NoCapacity => ERROR_NO_MEMORY,
        crate::pipes::PipeIoError::GenerationExhausted => (-11i64) as u64,
    }
}

fn create_user_pipe(address: u64) -> u64 {
    if scheduler::current_user_task_id().is_none() {
        return ERROR_NOT_PERMITTED;
    }
    if address & 7 != 0 || !paging::current_user_range_writable(address, 16) {
        return ERROR_BAD_ADDRESS;
    }
    let (read_fd, write_fd) = match scheduler::create_user_pipe() {
        Ok(pair) => pair,
        Err(error) => return map_user_file_error(error),
    };
    unsafe {
        (address as *mut u64).write_unaligned(read_fd);
        (address.wrapping_add(8) as *mut u64).write_unaligned(write_fd);
    }
    0
}

fn close_user_file(descriptor: u64) -> u64 {
    if descriptor < 3 {
        return ERROR_BAD_FILE_DESCRIPTOR;
    }
    scheduler::close_user_file(descriptor).map_or_else(map_user_file_error, |_| 0)
}

fn write_user_buffer(address: u64, raw_length: u64) -> u64 {
    if raw_length > MAX_WRITE_LENGTH {
        return ERROR_INVALID_ARGUMENT;
    }
    let length = raw_length as usize;
    if length == 0 {
        return 0;
    }
    if !paging::current_user_range_accessible(address, length) {
        return ERROR_BAD_ADDRESS;
    }

    // The bounded page-table check proves the complete buffer is user-mapped.
    // Supervisor reads are permitted for U/S user pages in the active address space.
    let bytes = unsafe { core::slice::from_raw_parts(address as *const u8, length) };
    serial_write(bytes);
    USER_WRITE_BYTES.fetch_add(length as u64, Ordering::Relaxed);
    USER_WRITE_CALLS.fetch_add(1, Ordering::Release);
    length as u64
}

pub fn user_write_bytes() -> u64 {
    USER_WRITE_BYTES.load(Ordering::Acquire)
}

pub fn user_write_calls() -> u64 {
    USER_WRITE_CALLS.load(Ordering::Acquire)
}
