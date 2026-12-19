//! Safe, allocation-free wrappers for the kernel-owned input event service.

use super::{input_abi, syscall4};

pub use input_abi::{
    InputEvent, InputInfo, InputKeyCode, INPUT_ABI_VERSION, INPUT_CAPABILITY_KEYBOARD,
    INPUT_CAPABILITY_POINTER, INPUT_EVENT_KEY, INPUT_EVENT_POINTER,
    INPUT_EVENT_PRESSED, INPUT_EVENT_RELEASED, INPUT_EVENT_REPEAT,
    INPUT_INFO_FOCUSED, INPUT_MODIFIER_ALT, INPUT_MODIFIER_CAPS_LOCK,
    INPUT_POINTER_BUTTON_LEFT, INPUT_POINTER_BUTTON_MIDDLE, INPUT_POINTER_BUTTON_RIGHT,
    INPUT_MODIFIER_CONTROL, INPUT_MODIFIER_SHIFT, INPUT_READ_NONBLOCK,
};

/// Returns device capabilities and, for the focused process, the current
/// key/modifier/pointer state snapshot.
pub fn info() -> Result<InputInfo, i64> {
    let mut output = InputInfo::default();
    let result = syscall4(
        input_abi::SYSCALL_INPUT_INFO,
        &mut output as *mut InputInfo as u64,
        core::mem::size_of::<InputInfo>() as u64,
        INPUT_ABI_VERSION as u64,
        0,
    );
    if result < 0 {
        Err(result)
    } else if output.version != INPUT_ABI_VERSION
        || output.size as usize != core::mem::size_of::<InputInfo>()
    {
        Err(-71)
    } else {
        Ok(output)
    }
}

/// Reads the oldest keyboard or pointer event for the focused process.
/// Blocking mode waits without polling; nonblocking mode returns -EAGAIN.
pub fn read_event(nonblocking: bool) -> Result<InputEvent, i64> {
    let mut output = InputEvent::default();
    let flags = if nonblocking { INPUT_READ_NONBLOCK } else { 0 };
    let result = syscall4(
        input_abi::SYSCALL_INPUT_READ_EVENT,
        &mut output as *mut InputEvent as u64,
        core::mem::size_of::<InputEvent>() as u64,
        flags,
        INPUT_ABI_VERSION as u64,
    );
    if result < 0 {
        Err(result)
    } else if output.version != INPUT_ABI_VERSION
        || output.size as usize != core::mem::size_of::<InputEvent>()
    {
        Err(-71)
    } else {
        Ok(output)
    }
}

/// Transfers focus to the caller itself or one of its live direct children.
/// Passing zero revokes application focus and returns input to the TTY.
pub fn set_focus(process_id: u64) -> i64 {
    syscall4(input_abi::SYSCALL_INPUT_SET_FOCUS, process_id, 0, 0, 0)
}
