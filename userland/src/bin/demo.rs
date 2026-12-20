#![no_std]
#![no_main]

use core::slice;

use shinu_userland::graphics::Canvas;
use shinu_userland::input::{InputEvent, INPUT_EVENT_KEY, INPUT_EVENT_PRESSED};
use shinu_userland::{
    ipc_receive, ipc_send, shm_close, shm_create, shm_grant, shm_map, shm_revoke, shm_unmap,
    wait_any, write_all, WindowMessage, WindowMessageKind,
    IPC_RECEIVE_NONBLOCK, SHM_RIGHT_READ, WAIT_ANY_IPC,
};

const WIDTH: usize = 360;
const HEIGHT: usize = 200;
const PIXEL_BYTES: usize = WIDTH * HEIGHT * 4;
const BUFFER_GENERATION: u64 = 1;

struct Window {
    server_pid: u64,
    id: u64,
    generation: u64,
    sequence: u64,
    local_handle: u64,
    shared_base: u64,
}

fn message_bytes(message: &WindowMessage) -> &[u8] {
    unsafe {
        slice::from_raw_parts(
            message as *const WindowMessage as *const u8,
            core::mem::size_of::<WindowMessage>(),
        )
    }
}

fn parse_u64(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() { return None; }
    let mut value = 0u64;
    for byte in bytes {
        if !byte.is_ascii_digit() { return None; }
        value = value.checked_mul(10)?.checked_add(u64::from(*byte - b'0'))?;
    }
    (value != 0 && value <= i64::MAX as u64).then_some(value)
}

fn create_window(server_pid: u64, grant_handle: u64) -> Result<(u64, u64), i64> {
    let mut create = WindowMessage::empty(WindowMessageKind::Create);
    create.sequence = grant_handle;
    create.generation = BUFFER_GENERATION;
    create.payload[0..4].copy_from_slice(&440i32.to_le_bytes());
    create.payload[4..8].copy_from_slice(&560i32.to_le_bytes());
    create.payload[8..12].copy_from_slice(&(WIDTH as u32).to_le_bytes());
    create.payload[12..16].copy_from_slice(&(HEIGHT as u32).to_le_bytes());
    let sent = ipc_send(server_pid, message_bytes(&create));
    if sent < 0 { return Err(sent); }

    loop {
        let mut bytes = [0u8; 64];
        let mut sender = 0u64;
        let received = ipc_receive(&mut bytes, Some(&mut sender), 0);
        if received < 0 { return Err(received); }
        if sender != server_pid || received as usize != 64 { continue; }
        let ack = unsafe { (bytes.as_ptr() as *const WindowMessage).read_unaligned() };
        if ack.header_valid()
            && ack.kind == WindowMessageKind::FrameAck as u16
            && ack.window_id != 0
            && ack.generation != 0
            && ack.sequence == 0
        {
            return Ok((ack.window_id, ack.generation));
        }
    }
}

fn render(canvas: &mut Canvas, shared_base: u64, focused: bool, input_count: u64) {
    canvas.clear(0x0018_202B);
    canvas.fill_rect(16, 16, 328, 48, 0x0024_3548);
    canvas.draw_text(28, 28, "SHINU OS", 0x00F2_F5F8);
    canvas.draw_text(28, 48, "Independent user process", 0x00A9_B8C8);
    canvas.draw_text(20, 92, "Desktop compositor demo", 0x007D_DADA);
    canvas.draw_text(20, 122, "This window has its own PID", 0x00E1_E7EE);
    canvas.draw_text(20, 146, "and a private shared frame buffer.", 0x00E1_E7EE);
    canvas.draw_text(20, 184, "Input events received:", 0x00A9_B8C8);
    let mut number = [0u8; 20];
    let mut value = input_count;
    let mut cursor = number.len();
    loop {
        cursor -= 1;
        number[cursor] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 { break; }
    }
    let count = core::str::from_utf8(&number[cursor..]).unwrap_or("0");
    canvas.draw_text(176, 184, count, 0x00FFFFFF);
    canvas.draw_text(
        20,
        212,
        if focused { "FOCUSED - press keys" } else { "Background window" },
        if focused { 0x008B_DD8E } else { 0x00A9_B8C8 },
    );
    unsafe {
        core::ptr::copy_nonoverlapping(
            canvas.pixels().as_ptr(),
            shared_base as *mut u32,
            WIDTH * HEIGHT,
        );
    }
}

fn send_present(window: &mut Window) -> i64 {
    let next = match window.sequence.checked_add(1) {
        Some(next) => next,
        None => return -75,
    };
    let mut message = WindowMessage::empty(WindowMessageKind::Present);
    message.window_id = window.id;
    message.generation = window.generation;
    message.sequence = next;
    message.payload[0..4].copy_from_slice(&0u32.to_le_bytes());
    message.payload[4..8].copy_from_slice(&0u32.to_le_bytes());
    message.payload[8..12].copy_from_slice(&(WIDTH as u32).to_le_bytes());
    message.payload[12..16].copy_from_slice(&(HEIGHT as u32).to_le_bytes());
    message.payload[16..24].copy_from_slice(&BUFFER_GENERATION.to_le_bytes());
    let result = ipc_send(window.server_pid, message_bytes(&message));
    if result >= 0 { window.sequence = next; }
    result
}

fn close_window(window: &Window) {
    let mut close = WindowMessage::empty(WindowMessageKind::Close);
    close.window_id = window.id;
    close.generation = window.generation;
    close.sequence = window.sequence.saturating_add(1);
    let _ = ipc_send(window.server_pid, message_bytes(&close));
    loop {
        let mut bytes = [0u8; 64];
        let mut sender = 0u64;
        let received = ipc_receive(&mut bytes, Some(&mut sender), 0);
        if received < 0 { break; }
        if sender == window.server_pid && received as usize == 64 {
            let ack = unsafe { (bytes.as_ptr() as *const WindowMessage).read_unaligned() };
            if ack.header_valid()
                && ack.kind == WindowMessageKind::FrameAck as u16
                && ack.sequence == close.sequence
            {
                break;
            }
        }
    }
}

fn run(server_pid: u64) -> i64 {
    if shinu_userland::ipc_allow(server_pid) < 0 {
        return -13;
    }
    let local_handle = shm_create(PIXEL_BYTES);
    if local_handle < 0 { return local_handle; }
    let local_handle = local_handle as u64;
    let mut shared_base = 0u64;
    let mut mapped_size = 0u64;
    if shm_map(local_handle, &mut shared_base, &mut mapped_size) < 0
        || shared_base == 0
        || mapped_size < PIXEL_BYTES as u64
    {
        let _ = shm_close(local_handle);
        return -12;
    }
    let grant_handle = shm_grant(server_pid, local_handle, SHM_RIGHT_READ);
    if grant_handle <= 0 {
        let _ = shm_unmap(local_handle);
        let _ = shm_close(local_handle);
        return grant_handle;
    }
    let (id, generation) = match create_window(server_pid, grant_handle as u64) {
        Ok(identity) => identity,
        Err(error) => {
            let _ = shm_revoke(local_handle);
            let _ = shm_unmap(local_handle);
            let _ = shm_close(local_handle);
            return error;
        }
    };
    let mut window = Window {
        server_pid,
        id,
        generation,
        sequence: 0,
        local_handle,
        shared_base,
    };
    #[cfg(feature = "qemu-self-test")]
    let _ = write_all(shinu_userland::STDERR, b"SHINU_DESK03_SECOND_APP_READY\n");
    let title = b"System Monitor";
    let mut title_message = WindowMessage::empty(WindowMessageKind::SetTitle);
    title_message.window_id = id;
    title_message.generation = generation;
    title_message.payload[0] = title.len() as u8;
    title_message.payload[1..1 + title.len()].copy_from_slice(title);
    let _ = ipc_send(server_pid, message_bytes(&title_message));
    let mut canvas = match Canvas::new(WIDTH, HEIGHT, 4 * 1024 * 1024) {
        Ok(canvas) => canvas,
        Err(error) => return error,
    };
    let mut focused = false;
    let mut input_count = 0u64;
    render(&mut canvas, shared_base, focused, input_count);
    let _ = send_present(&mut window);
    let mut close_requested = false;
    loop {
        let ready = wait_any(WAIT_ANY_IPC, None);
        if ready < 0 { break; }
        loop {
            let mut bytes = [0u8; 64];
            let mut sender = 0u64;
            let received = ipc_receive(&mut bytes, Some(&mut sender), IPC_RECEIVE_NONBLOCK);
            if received == -11 { break; }
            if received < 0 { break; }
            if sender != server_pid { continue; }
            if received as usize == 64 {
                let message = unsafe { (bytes.as_ptr() as *const WindowMessage).read_unaligned() };
                if !message.header_valid()
                    || !message.valid_for(server_pid, server_pid, window.id, window.generation)
                {
                    continue;
                }
                if message.kind == WindowMessageKind::Close as u16 {
                    close_requested = true;
                    break;
                }
                if message.kind == WindowMessageKind::Focus as u16 {
                    focused = message.payload[0] != 0;
                    render(&mut canvas, shared_base, focused, input_count);
                    let _ = send_present(&mut window);
                }
            } else if received as usize == core::mem::size_of::<InputEvent>() {
                let event = unsafe { (bytes.as_ptr() as *const InputEvent).read_unaligned() };
                if event.kind == INPUT_EVENT_KEY && event.flags & INPUT_EVENT_PRESSED != 0 {
                    input_count = input_count.saturating_add(1);
                    render(&mut canvas, shared_base, focused, input_count);
                    let _ = send_present(&mut window);
                }
            }
        }
        if close_requested { break; }
    }

    close_window(&window);
    let _ = shm_revoke(window.local_handle);
    let _ = shm_unmap(window.local_handle);
    let _ = shm_close(window.local_handle);
    0
}

#[no_mangle]
pub extern "C" fn shinu_main(argc: usize, argv: *const *const u8) -> i64 {
    if argc < 2 || argv.is_null() {
        return -22;
    }
    let server_argument = unsafe { *argv.add(1) };
    if server_argument.is_null() {
        return -22;
    }
    let mut length = 0usize;
    while length < 20 && unsafe { *server_argument.add(length) } != 0 {
        length += 1;
    }
    let Some(server_pid) = parse_u64(unsafe { slice::from_raw_parts(server_argument, length) }) else {
        return -22;
    };
    run(server_pid)
}
