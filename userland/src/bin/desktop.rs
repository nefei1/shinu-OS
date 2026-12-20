#![no_std]
#![no_main]

use core::slice;

use shinu_userland::graphics::Surface;
use shinu_userland::input::{INPUT_EVENT_KEY, INPUT_EVENT_POINTER, INPUT_EVENT_PRESSED, INPUT_EVENT_RELEASED, INPUT_POINTER_BUTTON_LEFT};

use shinu_userland::{
    display_info, input, ipc_receive, ipc_send, shm_close, shm_map, shm_unmap,
    wait, wait_any, WindowManager, WindowMessage, WindowMessageKind, WindowRect,
    WAIT_ANY_CHILD, WAIT_ANY_INPUT, WAIT_ANY_IPC, IPC_RECEIVE_NONBLOCK, STDERR, write_all,
};

struct ClientWindow {
    process_id: u64,
    id: shinu_userland::WindowId,
    shared_handle: u64,
    shared_base: u64,
    shared_size: u64,
    buffer_generation: u64,
    width: u32,
    height: u32,
}

fn message_bytes(message: &WindowMessage) -> &[u8] {
    unsafe {
        slice::from_raw_parts(
            message as *const WindowMessage as *const u8,
            core::mem::size_of::<WindowMessage>(),
        )
    }
}

fn send_ack(process_id: u64, kind: WindowMessageKind, id: u64, generation: u64, sequence: u64) {
    let mut ack = WindowMessage::empty(kind);
    ack.window_id = id;
    ack.generation = generation;
    ack.sequence = sequence;
    let _ = ipc_send(process_id, message_bytes(&ack));
}

fn read_u32(payload: &[u8; 32], offset: usize) -> u32 {
    u32::from_le_bytes([
        payload[offset],
        payload[offset + 1],
        payload[offset + 2],
        payload[offset + 3],
    ])
}

fn render(manager: &WindowManager, surface: &mut Surface) -> bool {
    manager.composite(surface.canvas_mut());
    surface.present().is_ok()
}

fn handle_message(
    bytes: &[u8; 64],
    sender: u64,
    manager: &mut WindowManager,
    surface: &mut Surface,
    client: &mut Option<ClientWindow>,
) -> bool {
    let message = unsafe {
        (bytes.as_ptr() as *const WindowMessage).read_unaligned()
    };
    if !message.header_valid() {
        return false;
    }

    if message.kind == WindowMessageKind::Create as u16 {
        if client.is_some() || sender == 0 || message.sequence == 0 || message.generation == 0 {
            return false;
        }
        let x = read_u32(&message.payload, 0) as i32;
        let y = read_u32(&message.payload, 4) as i32;
        let width = read_u32(&message.payload, 8);
        let height = read_u32(&message.payload, 12);
        let Some(pixel_count) = (width as usize).checked_mul(height as usize) else {
            return false;
        };
        let Some(byte_count) = pixel_count.checked_mul(4) else {
            return false;
        };
        if width == 0 || height == 0 {
            return false;
        }
        let rect = WindowRect { x, y, width, height };
        if rect.pixel_bytes().is_none() {
            return false;
        }

        let mut base = 0u64;
        let mut mapped_size = 0u64;
        if shm_map(message.sequence, &mut base, &mut mapped_size) < 0
            || base == 0
            || mapped_size < byte_count as u64
        {
            let _ = shm_close(message.sequence);
            return false;
        }
        let id = match manager.create_for_process(sender, rect, b"Terminal") {
            Ok(id) => id,
            Err(_) => {
                let _ = shm_unmap(message.sequence);
                let _ = shm_close(message.sequence);
                return false;
            }
        };
        #[cfg(feature = "qemu-self-test")]
        let _ = write_all(STDERR, b"SHINU_DESK03_WINDOW_READY\n");
        *client = Some(ClientWindow {
            process_id: sender,
            id,
            shared_handle: message.sequence,
            shared_base: base,
            shared_size: mapped_size,
            buffer_generation: message.generation,
            width,
            height,
        });
        send_ack(sender, WindowMessageKind::FrameAck, id.raw(), id.generation() as u64, 0);
        return render(manager, surface);
    }

    let Some(active) = client.as_ref() else {
        return false;
    };
    if !message.valid_for(
        sender,
        active.process_id,
        active.id.raw(),
        active.id.generation() as u64,
    ) {
        return false;
    }

    if message.kind == WindowMessageKind::Present as u16 {
        let Some(damage) = message.present_damage(
            active.width,
            active.height,
            active.buffer_generation,
        ) else {
            return false;
        };
        let pixel_count = active.width as usize * active.height as usize;
        let pixels = unsafe {
            slice::from_raw_parts(active.shared_base as *const u32, pixel_count)
        };
        if manager.present_for_process(
            sender,
            active.id,
            message.sequence,
            pixels,
            damage,
        ).is_err() {
            return false;
        }
        send_ack(sender, WindowMessageKind::FrameAck, active.id.raw(), active.id.generation() as u64, message.sequence);
        return render(manager, surface);
    }

    if message.kind == WindowMessageKind::Close as u16 {
        let active = client.take().unwrap();
        let _ = manager.close_owned(sender, active.id);
        let _ = shm_unmap(active.shared_handle);
        let _ = shm_close(active.shared_handle);
        send_ack(sender, WindowMessageKind::FrameAck, active.id.raw(), active.id.generation() as u64, message.sequence);
        return render(manager, surface);
    }
    false
}

fn start_terminal(server_pid: u64) -> i64 {
    let path = b"/bin/terminal.elf";
    let mut pid_text = [0u8; 21];
    let mut value = server_pid;
    let mut cursor = pid_text.len() - 1;
    loop {
        cursor -= 1;
        pid_text[cursor] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 { break; }
    }
    let name = b"terminal\0";
    let argv = [name.as_ptr(), pid_text[cursor..].as_ptr()];
    shinu_userland::spawn(path, &argv)
}

fn run() -> i64 {
    let info = match display_info() {
        Ok(info) => info,
        Err(error) => return error,
    };
    if info.width == 0 || info.height == 0 {
        return -19;
    }
    let mut surface = match Surface::create(info.width, info.height, 0, 0) {
        Ok(surface) => surface,
        Err(error) => return error,
    };
    let manager = &mut WindowManager::new();
    if !render(manager, &mut surface) {
        return -5;
    }

    let server_pid = shinu_userland::getpid();
    if server_pid <= 0 {
        return -5;
    }
    let terminal_pid = start_terminal(server_pid as u64);
    if terminal_pid <= 0 {
        return terminal_pid;
    }
    let terminal_pid = terminal_pid as u64;
    if shinu_userland::ipc_allow(terminal_pid) < 0
        || input::set_focus(server_pid as u64) < 0
    {
        let _ = shinu_userland::terminate_child(terminal_pid);
        let mut status = 0;
        let _ = wait(terminal_pid, &mut status);
        return -13;
    }

    #[cfg(feature = "qemu-self-test")]
    let _ = write_all(STDERR, b"SHINU_DESK03_SERVER_READY\n");
    let mut client = None;
    let mut drag: Option<(WindowId, i32, i32)> = None;
    loop {
        let ready = wait_any(WAIT_ANY_IPC | WAIT_ANY_INPUT | WAIT_ANY_CHILD, None);
        if ready < 0 {
            return ready;
        }

        if ready as u64 & WAIT_ANY_IPC != 0 {
            loop {
                let mut bytes = [0u8; 64];
                let mut sender = 0u64;
                let received = ipc_receive(&mut bytes, Some(&mut sender), IPC_RECEIVE_NONBLOCK);
                if received == -11 {
                    break;
                }
                if received < 0 {
                    return received;
                }
                if received as usize != bytes.len() {
                    continue;
                }
                let _ = handle_message(&bytes, sender, manager, &mut surface, &mut client);
            }
        }

        if ready as u64 & WAIT_ANY_INPUT != 0 {
            loop {
                let event = match input::read_event(true) {
                    Ok(event) => event,
                    Err(-11) => break,
                    Err(_) => break,
                };
                if event.kind == INPUT_EVENT_POINTER {
                    if event.flags & INPUT_EVENT_RELEASED != 0 {
                        drag = None;
                    } else if event.flags & INPUT_EVENT_PRESSED != 0
                        && event.buttons & INPUT_POINTER_BUTTON_LEFT != 0
                    {
                        if let Some(id) = manager.hit_test(event.pointer_x, event.pointer_y) {
                            if manager.focus(id).is_ok() {
                                if let Ok(rect) = manager.rect(id) {
                                    let title_bottom = rect.y.saturating_add(22);
                                    let close_left = rect.x.saturating_add(rect.width as i32).saturating_sub(22);
                                    if event.pointer_y < title_bottom && event.pointer_x >= close_left {
                                        let mut close_request = WindowMessage::empty(WindowMessageKind::Close);
                                        close_request.window_id = id.raw();
                                        close_request.generation = id.generation() as u64;
                                        let _ = ipc_send(terminal_pid, message_bytes(&close_request));
                                        drag = None;
                                    } else if event.pointer_y < title_bottom {
                                        drag = Some((
                                            id,
                                            rect.x.saturating_sub(event.pointer_x),
                                            rect.y.saturating_sub(event.pointer_y),
                                        ));
                                    }
                                }
                                let _ = render(manager, &mut surface);
                            }
                        }
                    } else if event.buttons & INPUT_POINTER_BUTTON_LEFT != 0 {
                        if let Some((id, offset_x, offset_y)) = drag {
                            let _ = manager.move_clamped(
                                id,
                                event.pointer_x.saturating_add(offset_x),
                                event.pointer_y.saturating_add(offset_y),
                                info.width,
                                info.height,
                            );
                            let _ = render(manager, &mut surface);
                        }
                    }
                } else if event.kind == INPUT_EVENT_KEY {
                    let bytes = unsafe {
                        slice::from_raw_parts(
                            &event as *const _ as *const u8,
                            core::mem::size_of_val(&event),
                        )
                    };
                    let _ = ipc_send(terminal_pid, bytes);
                }
            }
        }

        if ready as u64 & WAIT_ANY_CHILD != 0 {
            let mut status = 0i64;
            let result = wait(terminal_pid, &mut status);
            #[cfg(feature = "qemu-self-test")]
            let _ = write_all(STDERR, b"SHINU_DESK03_SESSION_EXIT_OK\n");
            let _ = input::set_focus(0);
            if let Some(active) = client.take() {
                let _ = manager.close_owned(active.process_id, active.id);
                let _ = shm_unmap(active.shared_handle);
                let _ = shm_close(active.shared_handle);
            }
            return if result < 0 { result } else { status };
        }
    }
}

#[no_mangle]
pub extern "C" fn shinu_main(_argc: usize, _argv: *const *const u8) -> i64 {
    run()
}
