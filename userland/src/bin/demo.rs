#![no_std]
#![no_main]

use core::slice;

use shinu_userland::graphics::Canvas;
use shinu_userland::input::{INPUT_EVENT_KEY, INPUT_EVENT_PRESSED, InputEvent};
use shinu_userland::{
    IPC_RECEIVE_NONBLOCK, SHM_RIGHT_READ, WAIT_ANY_IPC, WindowMessage, WindowMessageKind,
    ipc_receive, ipc_send, shm_close, shm_create, shm_grant, shm_map, shm_revoke, shm_unmap,
    wait_any, write_all,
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
    title_sequence: u64,
    local_handle: u64,
    shared_base: u64,
    width: u32,
    height: u32,
    buffer_generation: u64,
}

fn message_bytes(message: &WindowMessage) -> &[u8] {
    unsafe {
        slice::from_raw_parts(
            message as *const WindowMessage as *const u8,
            core::mem::size_of::<WindowMessage>(),
        )
    }
}

fn set_window_title(window: &mut Window, title: &[u8]) -> i64 {
    if title.is_empty()
        || title.len() > shinu_userland::window_abi::MAX_TITLE_BYTES
        || title.contains(&0)
        || core::str::from_utf8(title).is_err()
    {
        return -22;
    }
    let Some(sequence) = window.title_sequence.checked_add(1) else {
        return -75;
    };
    for offset in (0..title.len()).step_by(shinu_userland::window_abi::WINDOW_TITLE_CHUNK_BYTES) {
        let chunk_length =
            (title.len() - offset).min(shinu_userland::window_abi::WINDOW_TITLE_CHUNK_BYTES);
        let mut message = WindowMessage::empty(WindowMessageKind::SetTitle);
        message.window_id = window.id;
        message.generation = window.generation;
        message.sequence = sequence;
        message.payload[0] = title.len() as u8;
        message.payload[1] = offset as u8;
        message.payload[2..2 + chunk_length].copy_from_slice(&title[offset..offset + chunk_length]);
        let sent = ipc_send(window.server_pid, message_bytes(&message));
        if sent < 0 {
            return sent;
        }
    }
    window.title_sequence = sequence;
    0
}

fn parse_u64(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    let mut value = 0u64;
    for byte in bytes {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value
            .checked_mul(10)?
            .checked_add(u64::from(*byte - b'0'))?;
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
    if sent < 0 {
        return Err(sent);
    }

    loop {
        let mut bytes = [0u8; 64];
        let mut sender = 0u64;
        let received = ipc_receive(&mut bytes, Some(&mut sender), 0);
        if received < 0 {
            return Err(received);
        }
        if sender != server_pid || received as usize != 64 {
            continue;
        }
        let ack = unsafe { (bytes.as_ptr() as *const WindowMessage).read_unaligned() };
        if ack.header_valid() && ack.kind != WindowMessageKind::FrameAck as u16 {
            let mut poll = WindowMessage::empty(WindowMessageKind::FrameAckPoll);
            poll.window_id = ack.window_id;
            poll.generation = ack.generation;
            let _ = ipc_send(server_pid, message_bytes(&poll));
        }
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

fn render(canvas: &mut Canvas, focused: bool, input_count: u64) {
    canvas.clear(0x0010_1113);
    canvas.fill_rect(16, 16, 328, 48, 0x001C_1E22);
    canvas.draw_text(28, 28, "SHINU OS", 0x00E6_B566);
    canvas.draw_text(28, 48, "Independent user process", 0x00B8_B0A3);
    canvas.draw_text(20, 92, "Desktop compositor demo", 0x00E6_B566);
    canvas.draw_text(20, 122, "This window has its own PID", 0x00E7_E1D5);
    canvas.draw_text(20, 146, "and a private shared frame buffer.", 0x00E7_E1D5);
    canvas.draw_text(20, 182, "Input events received:", 0x00B8_B0A3);
    let mut number = [0u8; 20];
    let mut value = input_count;
    let mut cursor = number.len();
    loop {
        cursor -= 1;
        number[cursor] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    let count = core::str::from_utf8(&number[cursor..]).unwrap_or("0");
    canvas.draw_text(176, 182, count, 0x00E6_B566);
    canvas.draw_text(
        20,
        210,
        if focused {
            "FOCUSED - press keys"
        } else {
            "Background window"
        },
        if focused { 0x00E6_B566 } else { 0x00B8_B0A3 },
    );
}

fn copy_canvas_to_shared(canvas: &Canvas, shared_base: u64) {
    unsafe {
        core::ptr::copy_nonoverlapping(
            canvas.pixels().as_ptr(),
            shared_base as *mut u32,
            canvas.width() * canvas.height(),
        );
    }
}

fn poll_frame_ack(window: &Window) {
    let mut poll = WindowMessage::empty(WindowMessageKind::FrameAckPoll);
    poll.window_id = window.id;
    poll.generation = window.generation;
    poll.sequence = window.sequence;
    let _ = ipc_send(window.server_pid, message_bytes(&poll));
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
    message.payload[8..12].copy_from_slice(&window.width.to_le_bytes());
    message.payload[12..16].copy_from_slice(&window.height.to_le_bytes());
    message.payload[16..24].copy_from_slice(&window.buffer_generation.to_le_bytes());
    let result = ipc_send(window.server_pid, message_bytes(&message));
    if result >= 0 {
        window.sequence = next;
    }
    result
}

fn try_publish_frame(
    window: &mut Window,
    canvas: &Canvas,
    frame_pending: &mut bool,
    frame_dirty: &mut bool,
) {
    if *frame_pending {
        *frame_dirty = true;
        return;
    }
    copy_canvas_to_shared(canvas, window.shared_base);
    if send_present(window) >= 0 {
        *frame_pending = true;
        *frame_dirty = false;
    } else {
        *frame_dirty = true;
    }
}

fn send_resize_failure(window: &Window) {
    let mut message = WindowMessage::empty(WindowMessageKind::ResizeAck);
    message.window_id = window.id;
    message.generation = window.generation;
    message.sequence = window.sequence.saturating_add(1);
    message.payload[0..8].copy_from_slice(&0u64.to_le_bytes());
    message.payload[8..16].copy_from_slice(&window.buffer_generation.to_le_bytes());
    let _ = ipc_send(window.server_pid, message_bytes(&message));
}

fn resize_window(
    window: &mut Window,
    canvas: &mut Canvas,
    width: u32,
    height: u32,
    focused: bool,
    input_count: u64,
) -> Result<(), i64> {
    if width < shinu_userland::window_abi::MIN_WINDOW_WIDTH
        || height < shinu_userland::window_abi::MIN_WINDOW_HEIGHT
    {
        return Err(-22);
    }
    let pixel_count = (width as usize)
        .checked_mul(height as usize)
        .ok_or(-75i64)?;
    let byte_count = pixel_count.checked_mul(4).ok_or(-75i64)?;
    if byte_count > shinu_userland::window_abi::MAX_WINDOW_BYTES {
        return Err(-12);
    }
    let next_generation = window.buffer_generation.checked_add(1).ok_or(-75i64)?;
    let next_sequence = window.sequence.checked_add(1).ok_or(-75i64)?;
    let handle = shm_create(byte_count);
    if handle < 0 {
        return Err(handle);
    }
    let handle = handle as u64;
    let mut base = 0u64;
    let mut mapped_size = 0u64;
    if shm_map(handle, &mut base, &mut mapped_size) < 0
        || base == 0
        || mapped_size < byte_count as u64
    {
        let _ = shm_unmap(handle);
        let _ = shm_close(handle);
        return Err(-12);
    }
    let grant = shm_grant(window.server_pid, handle, SHM_RIGHT_READ);
    if grant <= 0 {
        let _ = shm_unmap(handle);
        let _ = shm_close(handle);
        return Err(grant);
    }
    let mut replacement = match Canvas::new(
        width as usize,
        height as usize,
        shinu_userland::window_abi::MAX_WINDOW_BYTES,
    ) {
        Ok(canvas) => canvas,
        Err(error) => {
            let _ = shm_revoke(handle);
            let _ = shm_unmap(handle);
            let _ = shm_close(handle);
            return Err(error);
        }
    };
    render(&mut replacement, focused, input_count);
    copy_canvas_to_shared(&replacement, base);
    let mut ack = WindowMessage::empty(WindowMessageKind::ResizeAck);
    ack.window_id = window.id;
    ack.generation = window.generation;
    ack.sequence = next_sequence;
    ack.payload[0..8].copy_from_slice(&(grant as u64).to_le_bytes());
    ack.payload[8..16].copy_from_slice(&next_generation.to_le_bytes());
    ack.payload[16..20].copy_from_slice(&width.to_le_bytes());
    ack.payload[20..24].copy_from_slice(&height.to_le_bytes());
    if ipc_send(window.server_pid, message_bytes(&ack)) < 0 {
        let _ = shm_revoke(handle);
        let _ = shm_unmap(handle);
        let _ = shm_close(handle);
        return Err(-5);
    }
    loop {
        let mut bytes = [0u8; 64];
        let mut sender = 0u64;
        let received = ipc_receive(&mut bytes, Some(&mut sender), 0);
        if received < 0 {
            let _ = shm_revoke(handle);
            let _ = shm_unmap(handle);
            let _ = shm_close(handle);
            return Err(received);
        }
        if sender != window.server_pid || received as usize != 64 {
            continue;
        }
        let response = unsafe { (bytes.as_ptr() as *const WindowMessage).read_unaligned() };
        if response.header_valid() && response.kind != WindowMessageKind::FrameAck as u16 {
            poll_frame_ack(window);
            continue;
        }
        if response.header_valid()
            && response.kind == WindowMessageKind::FrameAck as u16
            && response.sequence != next_sequence
        {
            poll_frame_ack(window);
            continue;
        }
        if response.header_valid()
            && response.kind == WindowMessageKind::FrameAck as u16
            && response.window_id == window.id
            && response.generation == window.generation
            && response.sequence == next_sequence
        {
            break;
        }
        if response.header_valid()
            && response.kind == WindowMessageKind::FrameAck as u16
            && response.sequence == 0
        {
            let _ = shm_revoke(handle);
            let _ = shm_unmap(handle);
            let _ = shm_close(handle);
            return Err(-22);
        }
    }
    let old_handle = window.local_handle;
    window.local_handle = handle;
    window.shared_base = base;
    window.width = width;
    window.height = height;
    window.buffer_generation = next_generation;
    window.sequence = next_sequence;
    *canvas = replacement;
    let _ = shm_revoke(old_handle);
    let _ = shm_unmap(old_handle);
    let _ = shm_close(old_handle);
    Ok(())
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
        if received < 0 {
            break;
        }
        if sender == window.server_pid && received as usize == 64 {
            let ack = unsafe { (bytes.as_ptr() as *const WindowMessage).read_unaligned() };
            if ack.header_valid()
                && ack.kind == WindowMessageKind::FrameAck as u16
                && ack.sequence == close.sequence
            {
                break;
            }
            poll_frame_ack(window);
        }
    }
}

fn run(server_pid: u64) -> i64 {
    if shinu_userland::ipc_allow(server_pid) < 0 {
        return -13;
    }
    let local_handle = shm_create(PIXEL_BYTES);
    if local_handle < 0 {
        return local_handle;
    }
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
        title_sequence: 0,
        local_handle,
        shared_base,
        width: WIDTH as u32,
        height: HEIGHT as u32,
        buffer_generation: BUFFER_GENERATION,
    };
    #[cfg(feature = "qemu-self-test")]
    let _ = write_all(shinu_userland::STDERR, b"SHINU_DESK03_SECOND_APP_READY\n");
    let title_result = set_window_title(&mut window, b"System Monitor");
    if title_result < 0 {
        return title_result;
    }
    let mut canvas = match Canvas::new(WIDTH, HEIGHT, shinu_userland::window_abi::MAX_WINDOW_BYTES)
    {
        Ok(canvas) => canvas,
        Err(error) => return error,
    };
    let mut focused = false;
    let mut input_count = 0u64;
    let mut frame_pending = false;
    let mut frame_dirty = false;
    render(&mut canvas, focused, input_count);
    try_publish_frame(&mut window, &canvas, &mut frame_pending, &mut frame_dirty);
    let mut close_requested = false;
    loop {
        let ready = wait_any(WAIT_ANY_IPC, None);
        if ready < 0 {
            break;
        }
        loop {
            let mut bytes = [0u8; 64];
            let mut sender = 0u64;
            let received = ipc_receive(&mut bytes, Some(&mut sender), IPC_RECEIVE_NONBLOCK);
            if received == -11 {
                break;
            }
            if received < 0 {
                break;
            }
            if sender != server_pid {
                continue;
            }
            if received as usize == 64 {
                let message = unsafe { (bytes.as_ptr() as *const WindowMessage).read_unaligned() };
                if !message.header_valid()
                    || !message.valid_for(server_pid, server_pid, window.id, window.generation)
                {
                    continue;
                }
                if message.kind == WindowMessageKind::FrameAck as u16 {
                    if frame_pending && message.sequence == window.sequence {
                        frame_pending = false;
                        if frame_dirty {
                            try_publish_frame(
                                &mut window,
                                &canvas,
                                &mut frame_pending,
                                &mut frame_dirty,
                            );
                        }
                    }
                } else if message.kind == WindowMessageKind::Close as u16 {
                    close_requested = true;
                    break;
                }
                if message.kind == WindowMessageKind::Resize as u16 {
                    let width =
                        u32::from_le_bytes(message.payload[0..4].try_into().unwrap_or([0; 4]));
                    let height =
                        u32::from_le_bytes(message.payload[4..8].try_into().unwrap_or([0; 4]));
                    if message.sequence == window.sequence.saturating_add(1) {
                        if resize_window(
                            &mut window,
                            &mut canvas,
                            width,
                            height,
                            focused,
                            input_count,
                        )
                        .is_ok()
                        {
                            render(&mut canvas, focused, input_count);
                            frame_pending = false;
                            frame_dirty = false;
                            try_publish_frame(
                                &mut window,
                                &canvas,
                                &mut frame_pending,
                                &mut frame_dirty,
                            );
                        } else {
                            send_resize_failure(&window);
                        }
                    } else {
                        send_resize_failure(&window);
                    }
                }
                if message.kind == WindowMessageKind::Focus as u16 {
                    focused = message.payload[0] != 0;
                    #[cfg(feature = "qemu-self-test")]
                    if focused {
                        let _ = write_all(shinu_userland::STDERR, b"SHINU_DESK03_DEMO_FOCUS_OK\n");
                    }
                    render(&mut canvas, focused, input_count);
                    try_publish_frame(&mut window, &canvas, &mut frame_pending, &mut frame_dirty);
                }
            } else if received as usize == core::mem::size_of::<InputEvent>() {
                let event = unsafe { (bytes.as_ptr() as *const InputEvent).read_unaligned() };
                if event.kind == INPUT_EVENT_KEY && event.flags & INPUT_EVENT_PRESSED != 0 {
                    #[cfg(feature = "qemu-self-test")]
                    let _ = write_all(
                        shinu_userland::STDERR,
                        b"SHINU_DESK03_DEMO_KEY_RECEIVED\n",
                    );
                    input_count = input_count.saturating_add(1);
                    render(&mut canvas, focused, input_count);
                    try_publish_frame(&mut window, &canvas, &mut frame_pending, &mut frame_dirty);
                }
            }
        }
        poll_frame_ack(&window);
        if close_requested {
            break;
        }
    }

    close_window(&window);
    let _ = shm_revoke(window.local_handle);
    let _ = shm_unmap(window.local_handle);
    let _ = shm_close(window.local_handle);
    0
}

#[unsafe(no_mangle)]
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
    let Some(server_pid) = parse_u64(unsafe { slice::from_raw_parts(server_argument, length) })
    else {
        return -22;
    };
    run(server_pid)
}
