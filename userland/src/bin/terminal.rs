#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use core::slice;
#[cfg(feature = "qemu-self-test")]
use core::sync::atomic::{AtomicU64, Ordering};

use shinu_userland::{
    IPC_RECEIVE_NONBLOCK, SHM_RIGHT_READ, WAIT_ANY_CHILD, WAIT_ANY_IPC, WAIT_ANY_PIPE_READ,
    WindowMessage, WindowMessageKind, close,
    graphics::Canvas,
    input::{
        INPUT_EVENT_KEY, INPUT_EVENT_POINTER, INPUT_EVENT_PRESSED, INPUT_EVENT_REPEAT,
        INPUT_MODIFIER_CONTROL, INPUT_MODIFIER_SHIFT, INPUT_POINTER_BUTTON_LEFT,
        INPUT_POINTER_BUTTON_RIGHT, InputEvent, InputKeyCode,
    },
    ipc_receive, ipc_send,
    keyboard_layout::{self, KeyboardLayout},
    pipe_create, read_nonblocking, shm_close, shm_create, shm_grant, shm_map, shm_revoke,
    shm_unmap, spawn_with_stdio_v2,
    terminal::{
        AnsiParser, EditKey, PasteDecision, PastePreview, Scrollback, TERMINAL_CLIPBOARD_MAX_BYTES,
        TERMINAL_COLUMNS_MAX, TERMINAL_ROWS_MAX, TerminalAction, TerminalCell, TerminalEditor,
        TerminalScreen, TextSelection,
    },
    wait, wait_any, write_all,
};

#[cfg(feature = "qemu-self-test")]
use shinu_userland::{STDERR, performance_counter_micros, uptime_millis};

const WIDTH: usize = 800;
const HEIGHT: usize = 480;
const PIXEL_BYTES: usize = WIDTH * HEIGHT * 4;
const BUFFER_GENERATION: u64 = 1;
const LEFT_MARGIN: i32 = 12;
const TOP_MARGIN: i32 = 12;
// Keep a bounded staging area for two full IPC mailbox windows while a
// synchronous clipboard/resize handshake temporarily owns the receive path.
const MAX_DEFERRED_IPC_MESSAGES: usize = 2 * shinu_userland::window_abi::WINDOW_IPC_LIMIT;

#[cfg(feature = "qemu-self-test")]
static TERMINAL_PERF_LAST_REPORT_MS: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qemu-self-test")]
static TERMINAL_PERF_RENDER_CALLS: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qemu-self-test")]
static TERMINAL_PERF_RENDER_US: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qemu-self-test")]
static TERMINAL_PERF_TEXT_GLYPHS: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qemu-self-test")]
static TERMINAL_PERF_TEXT_PIXELS: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qemu-self-test")]
static TERMINAL_PERF_TEXT_RENDER_US: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qemu-self-test")]
static TERMINAL_PERF_TEXT_RENDER_CALLS: AtomicU64 = AtomicU64::new(0);

#[cfg(feature = "qemu-self-test")]
fn append_perf_bytes(output: &mut [u8; 256], length: &mut usize, value: &[u8]) {
    let count = value.len().min(output.len().saturating_sub(*length));
    output[*length..*length + count].copy_from_slice(&value[..count]);
    *length += count;
}

#[cfg(feature = "qemu-self-test")]
fn append_perf_u64(output: &mut [u8; 256], length: &mut usize, value: u64) {
    let mut digits = [0u8; 20];
    let mut cursor = digits.len();
    let mut remaining = value;
    loop {
        cursor -= 1;
        digits[cursor] = b'0' + (remaining % 10) as u8;
        remaining /= 10;
        if remaining == 0 {
            break;
        }
    }
    append_perf_bytes(output, length, &digits[cursor..]);
}

#[cfg(feature = "qemu-self-test")]
fn report_terminal_perf_if_due() {
    let now = uptime_millis();
    let previous = TERMINAL_PERF_LAST_REPORT_MS.load(Ordering::Relaxed);
    if previous == 0 {
        TERMINAL_PERF_LAST_REPORT_MS.store(now.max(1), Ordering::Relaxed);
        return;
    }
    let interval_ms = now.saturating_sub(previous);
    if interval_ms < 1_000
        || TERMINAL_PERF_LAST_REPORT_MS
            .compare_exchange(previous, now.max(1), Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }

    let render_calls = TERMINAL_PERF_RENDER_CALLS.swap(0, Ordering::Relaxed);
    let render_us = TERMINAL_PERF_RENDER_US.swap(0, Ordering::Relaxed);
    let text_glyphs = TERMINAL_PERF_TEXT_GLYPHS.swap(0, Ordering::Relaxed);
    let text_pixels = TERMINAL_PERF_TEXT_PIXELS.swap(0, Ordering::Relaxed);
    let text_render_us = TERMINAL_PERF_TEXT_RENDER_US.swap(0, Ordering::Relaxed);
    let text_render_calls = TERMINAL_PERF_TEXT_RENDER_CALLS.swap(0, Ordering::Relaxed);
    let mut line = [0u8; 256];
    let mut length = 0usize;
    append_perf_bytes(&mut line, &mut length, b"SHINU_PERF_TERMINAL interval_ms=");
    append_perf_u64(&mut line, &mut length, interval_ms);
    append_perf_bytes(&mut line, &mut length, b" render_calls=");
    append_perf_u64(&mut line, &mut length, render_calls);
    append_perf_bytes(&mut line, &mut length, b" render_us=");
    append_perf_u64(&mut line, &mut length, render_us);
    append_perf_bytes(&mut line, &mut length, b" text_glyphs=");
    append_perf_u64(&mut line, &mut length, text_glyphs);
    append_perf_bytes(&mut line, &mut length, b" text_pixels=");
    append_perf_u64(&mut line, &mut length, text_pixels);
    append_perf_bytes(&mut line, &mut length, b" text_render_us=");
    append_perf_u64(&mut line, &mut length, text_render_us);
    append_perf_bytes(&mut line, &mut length, b" text_render_calls=");
    append_perf_u64(&mut line, &mut length, text_render_calls);
    append_perf_bytes(&mut line, &mut length, b"\n");
    let _ = write_all(STDERR, &line[..length]);
}

#[derive(Clone, Copy)]
struct DeferredIpcMessage {
    sender_pid: u64,
    length: usize,
    bytes: [u8; 64],
}

fn defer_ipc_message(
    pending: &mut Vec<DeferredIpcMessage>,
    sender_pid: u64,
    bytes: &[u8; 64],
    length: usize,
) -> Result<(), i64> {
    if pending.len() >= MAX_DEFERRED_IPC_MESSAGES {
        return Err(-105);
    }
    let mut message = DeferredIpcMessage {
        sender_pid,
        length,
        bytes: [0; 64],
    };
    message.bytes.copy_from_slice(bytes);
    pending.push(message);
    Ok(())
}

#[cfg(feature = "qemu-self-test")]
fn contains_streamed_pattern(window: &[u8], previous_length: usize, pattern: &[u8]) -> bool {
    !pattern.is_empty()
        && window
            .windows(pattern.len())
            .enumerate()
            .any(|(start, candidate)| {
                start + pattern.len() > previous_length && candidate == pattern
            })
}

#[cfg(feature = "qemu-self-test")]
fn contains_streamed_pattern_after(
    window: &[u8],
    previous_length: usize,
    first: &[u8],
    second: &[u8],
) -> bool {
    if first.is_empty() || second.is_empty() {
        return false;
    }
    window
        .windows(first.len())
        .enumerate()
        .any(|(first_start, candidate)| {
            if first_start + first.len() <= previous_length || candidate != first {
                return false;
            }
            let second_start = first_start + first.len();
            window[second_start..]
                .windows(second.len())
                .enumerate()
                .any(|(offset, candidate)| {
                    let start = second_start + offset;
                    start + second.len() > previous_length && candidate == second
                })
        })
}

struct Window {
    server_pid: u64,
    id: u64,
    generation: u64,
    sequence: u64,
    local_handle: u64,
    shared_base: u64,
    clipboard_sequence: u64,
    title_sequence: u64,
    width: u32,
    height: u32,
    buffer_generation: u64,
    force_full_frame: bool,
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

fn send_create(server_pid: u64, grant_handle: u64) -> Result<(u64, u64), i64> {
    let mut message = WindowMessage::empty(WindowMessageKind::Create);
    message.sequence = grant_handle;
    message.generation = BUFFER_GENERATION;
    message.payload[0..4].copy_from_slice(&80i32.to_le_bytes());
    message.payload[4..8].copy_from_slice(&72i32.to_le_bytes());
    message.payload[8..12].copy_from_slice(&(WIDTH as u32).to_le_bytes());
    message.payload[12..16].copy_from_slice(&(HEIGHT as u32).to_le_bytes());
    let sent = ipc_send(server_pid, message_bytes(&message));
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
        if sender != server_pid || received as usize != core::mem::size_of::<WindowMessage>() {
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

fn color(index: u8, bold: bool) -> u32 {
    const COLORS: [u32; 16] = [
        0x0018_1B22,
        0x00E0_5A5A,
        0x0076_CB7A,
        0x00E0_C46A,
        0x006D_A9E8,
        0x00C5_83D6,
        0x005B_C8C8,
        0x00D6_DAE2,
        0x0065_6B78,
        0x00FF_7777,
        0x008B_DD8E,
        0x00F2_D27A,
        0x0088_BDFF,
        0x00D9_9BEA,
        0x007D_DADA,
        0x00FF_FFFF,
    ];
    let value = COLORS[(index & 15) as usize];
    if bold { value | 0x0020_2020 } else { value }
}

fn draw_terminal_row_text(canvas: &mut Canvas, cells: &[TerminalCell], x: i32, y: i32) {
    let mut start = 0usize;
    while start < cells.len() {
        let style = cells[start].style;
        let text_color = color(style.foreground, style.bold);
        let mut end = start + 1;
        while end < cells.len()
            && cells[end].style.foreground == style.foreground
            && cells[end].style.bold == style.bold
        {
            end += 1;
        }

        // Terminal rows are bounded to TERMINAL_COLUMNS_MAX cells. Encoding
        // into this stack buffer avoids allocating a String for every row.
        let mut encoded = [0u8; TERMINAL_COLUMNS_MAX * 4];
        let mut length = 0usize;
        for cell in &cells[start..end] {
            let character = cell.character.encode_utf8(&mut encoded[length..]);
            length += character.len();
        }
        let text = core::str::from_utf8(&encoded[..length]).unwrap_or("");
        canvas.draw_text(
            x.saturating_add((start as i32).saturating_mul(6)),
            y,
            text,
            text_color,
        );
        start = end;
    }
}

fn render(
    canvas: &mut Canvas,
    scrollback: &Scrollback,
    screen: &TerminalScreen,
    editor: &TerminalEditor,
    selection: Option<TextSelection>,
    paste_preview: &PastePreview,
    layout: KeyboardLayout,
    light_palette: bool,
    context_menu: Option<(i32, i32)>,
) {
    #[cfg(feature = "qemu-self-test")]
    canvas.reset_text_render_stats_with_timing();
    #[cfg(feature = "qemu-self-test")]
    let render_started = performance_counter_micros();
    let width = canvas.width();
    let height = canvas.height();
    let background = if light_palette {
        0x00F3_F0E8
    } else {
        0x0010_1113
    };
    let foreground = if light_palette {
        0x0024_231F
    } else {
        0x00E7_E1D5
    };
    let accent = if light_palette {
        0x008B_5E22
    } else {
        0x00E6_B566
    };
    let selection_color = if light_palette {
        0x00E9_D7B5
    } else {
        0x004B_3A25
    };
    let divider_color = if light_palette {
        0x00D6_CEBF
    } else {
        0x003B_3933
    };
    let overlay_background = if light_palette {
        0x00FF_FCF5
    } else {
        0x001C_1E22
    };
    canvas.clear(background);
    let layout_label = if layout == KeyboardLayout::Us {
        "US"
    } else {
        "RU"
    };
    let palette_label = if light_palette { "LIGHT" } else { "DARK" };
    canvas.draw_text(width as i32 - 64, 8, palette_label, accent);
    canvas.draw_text(width as i32 - 20, 20, layout_label, accent);
    let visible_rows = height
        .saturating_sub(78)
        .div_ceil(10)
        .min(TERMINAL_ROWS_MAX)
        .max(1);
    let visible_columns = width
        .saturating_sub(24)
        .div_ceil(6)
        .min(TERMINAL_COLUMNS_MAX);
    let selected_range = selection.map(TextSelection::ordered);
    for row in 0..visible_rows {
        let offset = scrollback
            .view_offset()
            .saturating_add(visible_rows.saturating_sub(row + 1));
        let Some(cells) = scrollback.line_from_bottom(offset) else {
            continue;
        };
        let line_key = u16::MAX.saturating_sub(offset.min(u16::MAX as usize) as u16);
        let row_y = TOP_MARGIN + row as i32 * 10;
        let row_cells = &cells[..cells.len().min(visible_columns)];
        for (column, cell) in row_cells.iter().enumerate() {
            let selected = selected_range.is_some_and(|(start, end)| {
                line_key >= start.0
                    && line_key <= end.0
                    && column
                        >= if line_key == start.0 {
                            start.1 as usize
                        } else {
                            0
                        }
                    && column
                        < if line_key == end.0 {
                            end.1 as usize
                        } else {
                            cells.len()
                        }
            });
            let x = LEFT_MARGIN + column as i32 * 6;
            if cell.style.background != 0 {
                canvas.fill_rect(
                    x,
                    row_y,
                    6,
                    10,
                    color(cell.style.background.saturating_sub(1), false),
                );
            }
            if selected {
                canvas.fill_rect(x, row_y, 6, 10, selection_color);
            }
        }
        draw_terminal_row_text(canvas, row_cells, LEFT_MARGIN, row_y);
    }
    if scrollback.view_offset() == 0 {
        let (cursor_row, cursor_column) = screen.cursor();
        if cursor_row < visible_rows {
            let cursor_column = cursor_column.min(visible_columns.saturating_sub(1));
            let cursor_x = LEFT_MARGIN + cursor_column as i32 * 6;
            let cursor_y = TOP_MARGIN + cursor_row as i32 * 10;
            canvas.fill_rect(cursor_x, cursor_y, 2, 9, accent);
        }
    }
    let divider_y = height.saturating_sub(48) as i32;
    canvas.fill_rect(
        8,
        divider_y,
        width.saturating_sub(16) as u32,
        1,
        divider_color,
    );
    let input_y = height.saturating_sub(36) as i32;
    canvas.draw_text(LEFT_MARGIN, input_y, "> ", accent);
    let line = editor.text();
    let input_columns = width.saturating_sub(48).div_ceil(6).max(1);
    let cursor_column = editor.cursor_column();
    let start_column = cursor_column.saturating_sub(input_columns.saturating_sub(1));
    let end_column = start_column.saturating_add(input_columns);
    let start_byte = line
        .char_indices()
        .nth(start_column)
        .map_or(line.len(), |(index, _)| index);
    let end_byte = line
        .char_indices()
        .nth(end_column)
        .map_or(line.len(), |(index, _)| index);
    canvas.draw_text(
        LEFT_MARGIN + 12,
        input_y,
        &line[start_byte..end_byte],
        foreground,
    );
    let cursor_x = LEFT_MARGIN + 12 + cursor_column.saturating_sub(start_column) as i32 * 6;
    canvas.fill_rect(cursor_x, input_y - 1, 2, 9, foreground);
    if let Some((menu_x, menu_y)) = context_menu {
        let menu_width = 112i32;
        let menu_height = 66i32;
        let x = menu_x.clamp(0, (width as i32 - menu_width).max(0));
        let y = menu_y.clamp(0, (height as i32 - menu_height).max(0));
        canvas.fill_rect(
            x,
            y,
            menu_width as u32,
            menu_height as u32,
            overlay_background,
        );
        canvas.fill_rect(x, y, menu_width as u32, 1, accent);
        canvas.draw_text(x + 8, y + 8, "Copy", foreground);
        canvas.draw_text(x + 8, y + 28, "Paste", foreground);
        canvas.draw_text(x + 8, y + 48, "Cancel", foreground);
    }
    if paste_preview.decision() == PasteDecision::PendingReview {
        let overlay_y = height.saturating_sub(72) as i32;
        canvas.fill_rect(
            8,
            overlay_y,
            width.saturating_sub(16) as u32,
            58,
            overlay_background,
        );
        canvas.draw_text(16, overlay_y + 8, "PASTE REVIEW", foreground);
        let mut preview_lines = paste_preview.text().split('\n');
        let first_line = preview_lines.next().unwrap_or("").trim_end_matches('\r');
        let second_line = preview_lines.next().unwrap_or("").trim_end_matches('\r');
        canvas.draw_text(16, overlay_y + 22, first_line, foreground);
        canvas.draw_text(16, overlay_y + 34, second_line, foreground);
        canvas.draw_text(
            16,
            overlay_y + 46,
            "Enter: one line | Ctrl+Enter: submit | Esc: cancel",
            accent,
        );
    }

    #[cfg(feature = "qemu-self-test")]
    {
        let render_elapsed_us = performance_counter_micros().saturating_sub(render_started);
        let (text_glyphs, text_pixels, text_render_us, text_render_calls) =
            canvas.take_text_render_stats();
        TERMINAL_PERF_RENDER_CALLS.fetch_add(1, Ordering::Relaxed);
        TERMINAL_PERF_RENDER_US.fetch_add(render_elapsed_us, Ordering::Relaxed);
        TERMINAL_PERF_TEXT_GLYPHS.fetch_add(text_glyphs, Ordering::Relaxed);
        TERMINAL_PERF_TEXT_PIXELS.fetch_add(text_pixels, Ordering::Relaxed);
        TERMINAL_PERF_TEXT_RENDER_US.fetch_add(text_render_us, Ordering::Relaxed);
        TERMINAL_PERF_TEXT_RENDER_CALLS.fetch_add(text_render_calls, Ordering::Relaxed);
        report_terminal_perf_if_due();
    }
}

fn changed_bounds(
    current: &[u32],
    previous: &[u32],
    width: usize,
    height: usize,
) -> Option<(usize, usize, usize, usize)> {
    let pixel_count = width.checked_mul(height)?;
    if current.len() != pixel_count || previous.len() != pixel_count {
        return None;
    }

    let mut left = width;
    let mut top = height;
    let mut right = 0usize;
    let mut bottom = 0usize;
    for y in 0..height {
        let row_start = y * width;
        for x in 0..width {
            let index = row_start + x;
            if current[index] != previous[index] {
                left = left.min(x);
                top = top.min(y);
                right = right.max(x + 1);
                bottom = bottom.max(y + 1);
            }
        }
    }
    (left < right && top < bottom).then_some((left, top, right, bottom))
}

fn copy_canvas_to_shared(canvas: &Canvas, shared_base: u64) {
    let pixel_count = canvas.width() * canvas.height();
    unsafe {
        core::ptr::copy_nonoverlapping(
            canvas.pixels().as_ptr(),
            shared_base as *mut u32,
            pixel_count,
        );
    }
}

fn copy_canvas_changes_to_shared(
    canvas: &Canvas,
    shared_base: u64,
) -> Option<(u32, u32, u32, u32)> {
    let width = canvas.width();
    let height = canvas.height();
    let pixels = canvas.pixels();
    // Safety: the live shm_map mapping covers this checked frame size, and the
    // caller invokes this only after the previous FRAME_ACK released the buffer.
    let previous = unsafe { slice::from_raw_parts(shared_base as *const u32, pixels.len()) };
    let (left, top, right, bottom) = changed_bounds(pixels, previous, width, height)?;
    for y in top..bottom {
        let start = y * width + left;
        let length = right - left;
        unsafe {
            core::ptr::copy_nonoverlapping(
                pixels.as_ptr().add(start),
                (shared_base as *mut u32).add(start),
                length,
            );
        }
    }
    Some((
        left as u32,
        top as u32,
        (right - left) as u32,
        (bottom - top) as u32,
    ))
}

fn poll_frame_ack(window: &Window) {
    let mut poll = WindowMessage::empty(WindowMessageKind::FrameAckPoll);
    poll.window_id = window.id;
    poll.generation = window.generation;
    poll.sequence = window.sequence;
    let _ = ipc_send(window.server_pid, message_bytes(&poll));
}

fn present(window: &mut Window, damage: (u32, u32, u32, u32)) -> i64 {
    let next_sequence = match window.sequence.checked_add(1) {
        Some(sequence) => sequence,
        None => return -75,
    };
    let mut message = WindowMessage::empty(WindowMessageKind::Present);
    message.window_id = window.id;
    message.generation = window.generation;
    message.sequence = next_sequence;
    message.payload[0..4].copy_from_slice(&damage.0.to_le_bytes());
    message.payload[4..8].copy_from_slice(&damage.1.to_le_bytes());
    message.payload[8..12].copy_from_slice(&damage.2.to_le_bytes());
    message.payload[12..16].copy_from_slice(&damage.3.to_le_bytes());
    message.payload[16..24].copy_from_slice(&window.buffer_generation.to_le_bytes());
    let sent = ipc_send(window.server_pid, message_bytes(&message));
    if sent >= 0 {
        window.sequence = next_sequence;
    }
    sent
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

    let damage = if window.force_full_frame {
        copy_canvas_to_shared(canvas, window.shared_base);
        Some((0, 0, window.width, window.height))
    } else {
        copy_canvas_changes_to_shared(canvas, window.shared_base)
    };
    let Some(damage) = damage else {
        *frame_dirty = false;
        return;
    };

    if present(window, damage) >= 0 {
        *frame_pending = true;
        *frame_dirty = false;
        window.force_full_frame = false;
    } else {
        // The shared buffer may already contain the copied pixels even though
        // IPC submission failed. Force a complete resynchronization next time.
        *frame_dirty = true;
        window.force_full_frame = true;
    }
}

fn render_or_defer_frame(
    canvas: &mut Canvas,
    scrollback: &Scrollback,
    screen: &TerminalScreen,
    editor: &TerminalEditor,
    selection: Option<TextSelection>,
    paste_preview: &PastePreview,
    layout: KeyboardLayout,
    light_palette: bool,
    context_menu: Option<(i32, i32)>,
    window: &mut Window,
    frame_pending: &mut bool,
    frame_dirty: &mut bool,
) {
    // A submitted shared frame is immutable until FRAME_ACK. Keep processing
    // input/output state while it is in flight, but rasterize only the newest
    // state once the server has released the previous frame buffer.
    if *frame_pending {
        *frame_dirty = true;
        return;
    }
    render(
        canvas,
        scrollback,
        screen,
        editor,
        selection,
        paste_preview,
        layout,
        light_palette,
        context_menu,
    );
    try_publish_frame(window, canvas, frame_pending, frame_dirty);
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

fn selected_text(scrollback: &Scrollback, selection: TextSelection) -> Result<Vec<u8>, i64> {
    let ((start_line, start_column), (end_line, end_column)) = selection.ordered();
    let mut output = Vec::new();
    output
        .try_reserve_exact(TERMINAL_CLIPBOARD_MAX_BYTES)
        .map_err(|_| -12i64)?;
    let mut line_key = start_line;
    loop {
        let offset = u16::MAX.saturating_sub(line_key) as usize;
        if let Some(cells) = scrollback.line_from_bottom(offset) {
            let start = if line_key == start_line {
                start_column as usize
            } else {
                0
            };
            let end = if line_key == end_line {
                (end_column as usize).min(cells.len())
            } else {
                cells.len()
            };
            for cell in cells
                .iter()
                .skip(start.min(cells.len()))
                .take(end.saturating_sub(start))
            {
                let mut encoded = [0u8; 4];
                output.extend_from_slice(cell.character.encode_utf8(&mut encoded).as_bytes());
                if output.len() >= TERMINAL_CLIPBOARD_MAX_BYTES {
                    return Err(-7);
                }
            }
        }
        if line_key == end_line {
            break;
        }
        output.push(b'\n');
        line_key = line_key.checked_add(1).ok_or(-75i64)?;
    }
    Ok(output)
}

fn send_clipboard_set(
    window: &mut Window,
    text: &[u8],
    canvas: &Canvas,
    frame_pending: &mut bool,
    frame_dirty: &mut bool,
    deferred_ipc: &mut Vec<DeferredIpcMessage>,
) -> i64 {
    if text.is_empty() || text.len() > TERMINAL_CLIPBOARD_MAX_BYTES {
        #[cfg(feature = "qemu-self-test")]
        let _ = write_all(
            shinu_userland::STDERR,
            b"SHINU_CLIPBOARD_COPY_INVALID_LENGTH\n",
        );
        return -22;
    }
    #[cfg(feature = "qemu-self-test")]
    let _ = write_all(shinu_userland::STDERR, b"SHINU_CLIPBOARD_COPY_BEGIN\n");
    let handle = shm_create(text.len());
    if handle < 0 {
        return handle;
    }
    let handle = handle as u64;
    let mut base = 0u64;
    let mut mapped_size = 0u64;
    if shm_map(handle, &mut base, &mut mapped_size) < 0
        || base == 0
        || mapped_size < text.len() as u64
    {
        let _ = shm_unmap(handle);
        let _ = shm_close(handle);
        return -12;
    }
    unsafe {
        core::ptr::copy_nonoverlapping(text.as_ptr(), base as *mut u8, text.len());
    }
    #[cfg(feature = "qemu-self-test")]
    let _ = write_all(
        shinu_userland::STDERR,
        b"SHINU_CLIPBOARD_COPY_BUFFER_READY\n",
    );
    let grant = shm_grant(window.server_pid, handle, SHM_RIGHT_READ);
    if grant <= 0 {
        let _ = shm_unmap(handle);
        let _ = shm_close(handle);
        return grant;
    }
    let request_id = match window.clipboard_sequence.checked_add(1) {
        Some(id) => id,
        None => {
            let _ = shm_revoke(handle);
            let _ = shm_unmap(handle);
            let _ = shm_close(handle);
            return -75;
        }
    };
    window.clipboard_sequence = request_id;
    #[cfg(feature = "qemu-self-test")]
    let _ = write_all(
        shinu_userland::STDERR,
        b"SHINU_CLIPBOARD_COPY_GRANT_READY\n",
    );
    let mut message = WindowMessage::empty(WindowMessageKind::ClipboardSet);
    message.window_id = window.id;
    message.generation = window.generation;
    message.sequence = request_id;
    message.payload[0..8].copy_from_slice(&(grant as u64).to_le_bytes());
    message.payload[8..12].copy_from_slice(&(text.len() as u32).to_le_bytes());
    let sent = ipc_send(window.server_pid, message_bytes(&message));
    if sent < 0 {
        let _ = shm_revoke(handle);
        let _ = shm_unmap(handle);
        let _ = shm_close(handle);
        return sent;
    }
    #[cfg(feature = "qemu-self-test")]
    let _ = write_all(
        shinu_userland::STDERR,
        b"SHINU_CLIPBOARD_COPY_REQUEST_SENT\n",
    );

    let mut status: i64;
    loop {
        let mut bytes = [0u8; 64];
        let mut sender = 0u64;
        let received = ipc_receive(&mut bytes, Some(&mut sender), 0);
        if received < 0 {
            status = received;
            break;
        }
        if sender != window.server_pid {
            continue;
        }
        let close_requested = if received as usize == 64 {
            let response = unsafe { (bytes.as_ptr() as *const WindowMessage).read_unaligned() };
            response.header_valid()
                && response.kind == WindowMessageKind::Close as u16
                && response.valid_for(
                    window.server_pid,
                    window.server_pid,
                    window.id,
                    window.generation,
                )
        } else {
            false
        };
        if received as usize == 64 {
            let response = unsafe { (bytes.as_ptr() as *const WindowMessage).read_unaligned() };
            if response.header_valid()
                && response.kind == WindowMessageKind::FrameAck as u16
                && response.valid_for(
                    window.server_pid,
                    window.server_pid,
                    window.id,
                    window.generation,
                )
                && *frame_pending
                && response.sequence == window.sequence
            {
                *frame_pending = false;
                if *frame_dirty {
                    try_publish_frame(window, canvas, frame_pending, frame_dirty);
                }
                continue;
            }
            if response.header_valid()
                && response.kind == WindowMessageKind::ClipboardAck as u16
                && response.valid_for(
                    window.server_pid,
                    window.server_pid,
                    window.id,
                    window.generation,
                )
                && response.sequence == request_id
            {
                let generation =
                    u64::from_le_bytes(response.payload[0..8].try_into().unwrap_or([0; 8]));
                #[cfg(feature = "qemu-self-test")]
                let _ = write_all(
                    shinu_userland::STDERR,
                    if generation == 0 {
                        b"SHINU_CLIPBOARD_COPY_ACK_EMPTY\n"
                    } else {
                        b"SHINU_CLIPBOARD_COPY_ACK_OK\n"
                    },
                );
                status = if generation == 0 { -5 } else { 0 };
                break;
            }
        }
        if let Err(error) = defer_ipc_message(deferred_ipc, sender, &bytes, received as usize) {
            #[cfg(feature = "qemu-self-test")]
            let _ = write_all(
                shinu_userland::STDERR,
                b"SHINU_CLIPBOARD_COPY_DEFER_FAILED\n",
            );
            status = error;
            break;
        }
        if close_requested {
            status = -125;
            break;
        }
    }
    poll_frame_ack(window);
    let _ = shm_revoke(handle);
    let _ = shm_unmap(handle);
    let _ = shm_close(handle);
    status
}

fn request_clipboard(
    window: &mut Window,
    canvas: &Canvas,
    frame_pending: &mut bool,
    frame_dirty: &mut bool,
    deferred_ipc: &mut Vec<DeferredIpcMessage>,
) -> Result<Vec<u8>, i64> {
    let request_id = window.clipboard_sequence.checked_add(1).ok_or(-75i64)?;
    window.clipboard_sequence = request_id;
    let mut request = WindowMessage::empty(WindowMessageKind::ClipboardGet);
    request.window_id = window.id;
    request.generation = window.generation;
    request.sequence = request_id;
    let sent = ipc_send(window.server_pid, message_bytes(&request));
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
        if sender != window.server_pid {
            continue;
        }
        let close_requested = if received as usize == 64 {
            let response = unsafe { (bytes.as_ptr() as *const WindowMessage).read_unaligned() };
            response.header_valid()
                && response.kind == WindowMessageKind::Close as u16
                && response.valid_for(
                    window.server_pid,
                    window.server_pid,
                    window.id,
                    window.generation,
                )
        } else {
            false
        };
        if received as usize == 64 {
            let response = unsafe { (bytes.as_ptr() as *const WindowMessage).read_unaligned() };
            if response.header_valid()
                && response.kind == WindowMessageKind::FrameAck as u16
                && response.valid_for(
                    window.server_pid,
                    window.server_pid,
                    window.id,
                    window.generation,
                )
                && *frame_pending
                && response.sequence == window.sequence
            {
                *frame_pending = false;
                if *frame_dirty {
                    try_publish_frame(window, canvas, frame_pending, frame_dirty);
                }
                continue;
            }
            if response.header_valid()
                && response.kind == WindowMessageKind::ClipboardData as u16
                && response.valid_for(
                    window.server_pid,
                    window.server_pid,
                    window.id,
                    window.generation,
                )
                && response.sequence == request_id
            {
                poll_frame_ack(window);
                let token = u64::from_le_bytes(response.payload[0..8].try_into().unwrap_or([0; 8]));
                let length =
                    u32::from_le_bytes(response.payload[8..12].try_into().unwrap_or([0; 4]))
                        as usize;
                if token == 0 || length == 0 {
                    if token != 0 {
                        let _ = shm_close(token);
                    }
                    return Ok(Vec::new());
                }
                if length > TERMINAL_CLIPBOARD_MAX_BYTES {
                    let _ = shm_close(token);
                    return Err(-22);
                }
                let mut base = 0u64;
                let mut mapped_size = 0u64;
                if shm_map(token, &mut base, &mut mapped_size) < 0
                    || base == 0
                    || mapped_size < length as u64
                {
                    let _ = shm_unmap(token);
                    let _ = shm_close(token);
                    return Err(-12);
                }
                let mut text = Vec::new();
                if text.try_reserve_exact(length).is_err() {
                    let _ = shm_unmap(token);
                    let _ = shm_close(token);
                    return Err(-12);
                }
                let bytes = unsafe { slice::from_raw_parts(base as *const u8, length) };
                text.extend_from_slice(bytes);
                let _ = shm_unmap(token);
                let _ = shm_close(token);
                return Ok(text);
            }
        }
        if let Err(error) = defer_ipc_message(deferred_ipc, sender, &bytes, received as usize) {
            return Err(error);
        }
        if close_requested {
            return Err(-125);
        }
    }
}

#[cfg(feature = "qemu-self-test")]
fn write_test_number(mut value: usize) {
    let mut digits = [0u8; 20];
    let mut cursor = digits.len();
    loop {
        cursor -= 1;
        digits[cursor] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    let _ = write_all(shinu_userland::STDERR, &digits[cursor..]);
}

#[cfg(feature = "qemu-self-test")]
fn visible_text_position(
    scrollback: &Scrollback,
    canvas: &Canvas,
    needle: &[u8],
) -> Option<(usize, usize)> {
    if needle.is_empty() {
        return None;
    }
    let visible_rows = canvas
        .height()
        .saturating_sub(78)
        .div_ceil(10)
        .min(TERMINAL_ROWS_MAX)
        .max(1);
    for row in 0..visible_rows {
        let offset = scrollback
            .view_offset()
            .saturating_add(visible_rows.saturating_sub(row + 1));
        let Some(cells) = scrollback.line_from_bottom(offset) else {
            continue;
        };
        if cells.len() < needle.len() {
            continue;
        }
        for column in 0..=cells.len() - needle.len() {
            if cells[column..column + needle.len()]
                .iter()
                .zip(needle)
                .all(|(cell, byte)| cell.character as u32 == u32::from(*byte))
            {
                return Some((column, row));
            }
        }
    }
    None
}

fn pointer_position(
    event: InputEvent,
    canvas: &Canvas,
    scrollback: &Scrollback,
) -> Option<(u16, u16)> {
    if event.pointer_x < LEFT_MARGIN || event.pointer_y < TOP_MARGIN {
        return None;
    }
    let visible_rows = canvas
        .height()
        .saturating_sub(78)
        .div_ceil(10)
        .min(TERMINAL_ROWS_MAX)
        .max(1);
    let row = ((event.pointer_y - TOP_MARGIN) as usize) / 10;
    if row >= visible_rows {
        return None;
    }
    let column = ((event.pointer_x - LEFT_MARGIN) as usize / 6).min(TERMINAL_COLUMNS_MAX - 1);
    let offset = scrollback
        .view_offset()
        .saturating_add(visible_rows.saturating_sub(row + 1))
        .min(u16::MAX as usize) as u16;
    Some((u16::MAX.saturating_sub(offset), column as u16))
}

fn handle_pointer(
    event: InputEvent,
    canvas: &Canvas,
    scrollback: &Scrollback,
    selection: &mut Option<TextSelection>,
    selecting: &mut bool,
) {
    if event.kind != INPUT_EVENT_POINTER {
        return;
    }
    #[cfg(feature = "qemu-self-test")]
    if event.buttons & INPUT_POINTER_BUTTON_LEFT != 0
        || event.flags & (INPUT_EVENT_PRESSED | shinu_userland::input::INPUT_EVENT_RELEASED) != 0
    {
        let _ = write_all(shinu_userland::STDERR, b"SHINU_DESK03_TERMINAL_POINTER x=");
        write_test_number(event.pointer_x.max(0) as usize);
        let _ = write_all(shinu_userland::STDERR, b" y=");
        write_test_number(event.pointer_y.max(0) as usize);
        let _ = write_all(shinu_userland::STDERR, b" flags=");
        write_test_number(event.flags as usize);
        let _ = write_all(shinu_userland::STDERR, b" buttons=");
        write_test_number(event.buttons as usize);
        let _ = write_all(shinu_userland::STDERR, b" selecting=");
        write_test_number(if *selecting { 1 } else { 0 });
        let _ = write_all(shinu_userland::STDERR, b"\n");
    }
    let Some(position) = pointer_position(event, canvas, scrollback) else {
        #[cfg(feature = "qemu-self-test")]
        if event.flags & shinu_userland::input::INPUT_EVENT_RELEASED != 0 {
            let _ = write_all(
                shinu_userland::STDERR,
                b"SHINU_DESK03_POINTER_RELEASE_OUTSIDE_CONTENT\n",
            );
        }
        if event.flags & shinu_userland::input::INPUT_EVENT_RELEASED != 0 {
            *selecting = false;
        }
        return;
    };
    if event.flags & INPUT_EVENT_PRESSED != 0 && event.buttons & INPUT_POINTER_BUTTON_LEFT != 0 {
        *selection = Some(TextSelection::new(position, position));
        *selecting = true;
        #[cfg(feature = "qemu-self-test")]
        let _ = write_all(
            shinu_userland::STDERR,
            b"SHINU_DESK03_SELECTION_PRESS_RECEIVED\n",
        );
    } else if event.buttons & INPUT_POINTER_BUTTON_LEFT != 0 && *selecting {
        if let Some(active) = selection.as_mut() {
            active.extent = position;
        }
    } else if event.flags & shinu_userland::input::INPUT_EVENT_RELEASED != 0 {
        if let Some(active) = selection.as_mut() {
            active.extent = position;
        }
        #[cfg(feature = "qemu-self-test")]
        if *selecting {
            let _ = write_all(shinu_userland::STDERR, b"SHINU_DESK03_SELECTION_RELEASED\n");
        }
        *selecting = false;
    }
}

fn resize_window(
    window: &mut Window,
    canvas: &mut Canvas,
    width: u32,
    height: u32,
    scrollback: &Scrollback,
    screen: &TerminalScreen,
    editor: &TerminalEditor,
    selection: Option<TextSelection>,
    paste_preview: &PastePreview,
    layout: KeyboardLayout,
    light_palette: bool,
    context_menu: Option<(i32, i32)>,
    deferred_ipc: &mut Vec<DeferredIpcMessage>,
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
    render(
        &mut replacement,
        scrollback,
        screen,
        editor,
        selection,
        paste_preview,
        layout,
        light_palette,
        context_menu,
    );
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
        if sender != window.server_pid {
            continue;
        }
        let close_requested = if received as usize == 64 {
            let response = unsafe { (bytes.as_ptr() as *const WindowMessage).read_unaligned() };
            response.header_valid()
                && response.kind == WindowMessageKind::Close as u16
                && response.valid_for(
                    window.server_pid,
                    window.server_pid,
                    window.id,
                    window.generation,
                )
        } else {
            false
        };
        if received as usize == 64 {
            let response = unsafe { (bytes.as_ptr() as *const WindowMessage).read_unaligned() };
            if response.header_valid()
                && response.kind == WindowMessageKind::FrameAck as u16
                && response.valid_for(
                    window.server_pid,
                    window.server_pid,
                    window.id,
                    window.generation,
                )
                && response.sequence == 0
            {
                let _ = shm_revoke(handle);
                let _ = shm_unmap(handle);
                let _ = shm_close(handle);
                return Err(-22);
            }
            if response.header_valid()
                && response.kind == WindowMessageKind::FrameAck as u16
                && response.valid_for(
                    window.server_pid,
                    window.server_pid,
                    window.id,
                    window.generation,
                )
                && response.sequence == next_sequence
            {
                break;
            }
        }
        if let Err(error) = defer_ipc_message(deferred_ipc, sender, &bytes, received as usize) {
            let _ = shm_revoke(handle);
            let _ = shm_unmap(handle);
            let _ = shm_close(handle);
            return Err(error);
        }
        if close_requested {
            let _ = shm_revoke(handle);
            let _ = shm_unmap(handle);
            let _ = shm_close(handle);
            return Err(-125);
        }
    }
    let old_handle = window.local_handle;
    window.local_handle = handle;
    window.shared_base = base;
    window.width = width;
    window.height = height;
    window.buffer_generation = next_generation;
    window.sequence = next_sequence;
    window.force_full_frame = true;
    *canvas = replacement;
    let _ = shm_revoke(old_handle);
    let _ = shm_unmap(old_handle);
    let _ = shm_close(old_handle);
    Ok(())
}

fn feed_output(
    bytes: &[u8],
    parser: &mut AnsiParser,
    screen: &mut TerminalScreen,
    scrollback: &mut Scrollback,
) {
    for byte in bytes {
        for action in parser.push(*byte).into_iter().flatten() {
            match action {
                TerminalAction::Print(character) => {
                    #[cfg(feature = "qemu-self-test")]
                    if ('\u{0400}'..='\u{04FF}').contains(&character) {
                        let _ =
                            write_all(shinu_userland::STDERR, b"SHINU_DESK03_CYRILLIC_OUTPUT_OK\n");
                    }
                    screen.print(character, parser.style(), scrollback);
                }
                TerminalAction::NewLine => screen.line_feed(scrollback),
                TerminalAction::CarriageReturn => screen.carriage_return(),
                TerminalAction::Backspace => screen.backspace(scrollback),
                TerminalAction::Tab => screen.tab(scrollback),
                TerminalAction::ClearScreen => screen.clear(scrollback),
                TerminalAction::MoveCursor { row, column } => screen.move_cursor(row, column),
                TerminalAction::EraseLine(mode) => screen.erase_line(mode, scrollback),
                TerminalAction::Style(_) => {}
            }
        }
    }
}

fn submit_line(editor: &mut TerminalEditor, input_write: u64) {
    let Some(text) = editor.apply(EditKey::Enter) else {
        return;
    };
    if write_all(input_write, text.as_bytes()) < 0 {
        return;
    }
    if write_all(input_write, b"\n") < 0 {
        return;
    }
    editor.clear_after_submit();
}

fn handle_key(
    event: InputEvent,
    editor: &mut TerminalEditor,
    layout: &mut KeyboardLayout,
    layout_chord_active: &mut bool,
    layout_chord_used: &mut bool,
    light_palette: &mut bool,
    input_write: u64,
    scrollback: &mut Scrollback,
) {
    if event.kind != INPUT_EVENT_KEY || event.key_code > 99 {
        return;
    }
    let key: InputKeyCode = unsafe { core::mem::transmute(event.key_code) };
    let pressed = event.flags & INPUT_EVENT_PRESSED != 0;

    if keyboard_layout::handle_layout_shortcut(
        layout,
        layout_chord_active,
        layout_chord_used,
        key,
        event.modifiers,
        pressed,
        event.flags & INPUT_EVENT_REPEAT != 0,
    ) {
        #[cfg(feature = "qemu-self-test")]
        let _ = write_all(shinu_userland::STDERR, b"SHINU_DESK03_LAYOUT_TOGGLE_OK\n");
        return;
    }
    if !pressed {
        return;
    }

    if key == InputKeyCode::PageUp {
        scrollback.page_up(20);
        return;
    }
    if key == InputKeyCode::PageDown {
        scrollback.page_down(20);
        return;
    }

    if event.modifiers & INPUT_MODIFIER_CONTROL != 0
        && event.modifiers & INPUT_MODIFIER_SHIFT != 0
        && key == InputKeyCode::P
    {
        *light_palette = !*light_palette;
        #[cfg(feature = "qemu-self-test")]
        let _ = write_all(shinu_userland::STDERR, b"SHINU_DESK03_THEME_TOGGLE_OK\n");
        return;
    }

    if event.modifiers & INPUT_MODIFIER_CONTROL != 0 && key == InputKeyCode::L {
        let _ = write_all(input_write, b"\x0C");
        return;
    }

    match key {
        InputKeyCode::Enter => submit_line(editor, input_write),
        InputKeyCode::Backspace => {
            editor.apply(EditKey::Backspace);
        }
        InputKeyCode::Delete => {
            editor.apply(EditKey::Delete);
        }
        InputKeyCode::Left => {
            editor.apply(EditKey::Left);
        }
        InputKeyCode::Right => {
            editor.apply(EditKey::Right);
        }
        InputKeyCode::Home => {
            editor.apply(EditKey::Home);
        }
        InputKeyCode::End => {
            editor.apply(EditKey::End);
        }
        InputKeyCode::Up => {
            editor.apply(EditKey::Up);
        }
        InputKeyCode::Down => {
            editor.apply(EditKey::Down);
        }
        InputKeyCode::Tab => {
            for _ in 0..4 {
                editor.apply(EditKey::Insert(' '));
            }
        }
        _ => {
            if let Some(character) = keyboard_layout::translate(*layout, key, event.modifiers) {
                #[cfg(feature = "qemu-self-test")]
                if *layout == KeyboardLayout::Russian && key == InputKeyCode::Q {
                    match character {
                        'й' => {
                            let _ = write_all(
                                shinu_userland::STDERR,
                                b"SHINU_DESK03_RUSSIAN_INPUT_OK\nSHINU_DESK03_RUSSIAN_LOWERCASE_OK\n",
                            );
                        }
                        'Й' => {
                            let _ = write_all(
                                shinu_userland::STDERR,
                                b"SHINU_DESK03_RUSSIAN_UPPERCASE_OK\n",
                            );
                        }
                        _ => {}
                    }
                }
                editor.apply(EditKey::Insert(character));
            }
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
    let (window_id, generation) = match send_create(server_pid, grant_handle as u64) {
        Ok(identity) => identity,
        Err(error) => {
            let _ = shm_revoke(local_handle);
            let _ = shm_unmap(local_handle);
            let _ = shm_close(local_handle);
            return error;
        }
    };

    #[cfg(feature = "qemu-self-test")]
    let _ = write_all(shinu_userland::STDERR, b"SHINU_DESK03_TERMINAL_READY\n");
    #[cfg(feature = "qemu-self-test")]
    match shinu_userland::display_surface_create(32, 32, 0, 0) {
        Err(-13) => {
            let _ = write_all(
                shinu_userland::STDERR,
                b"SHINU_DESK03_DISPLAY_CAPABILITY_DENIED_OK\n",
            );
        }
        Ok(handle) => {
            let _ = shinu_userland::display_surface_destroy(handle);
            let _ = write_all(
                shinu_userland::STDERR,
                b"SHINU_DESK03_DISPLAY_CAPABILITY_BROKEN\n",
            );
        }
        Err(_) => {
            let _ = write_all(
                shinu_userland::STDERR,
                b"SHINU_DESK03_DISPLAY_CAPABILITY_TEST_FAILED\n",
            );
        }
    }
    let mut window = Window {
        server_pid,
        id: window_id,
        generation,
        sequence: 0,
        local_handle,
        shared_base,
        clipboard_sequence: 0,
        title_sequence: 0,
        width: WIDTH as u32,
        height: HEIGHT as u32,
        buffer_generation: BUFFER_GENERATION,
        force_full_frame: true,
    };
    let title_result = set_window_title(&mut window, b"Terminal");
    if title_result < 0 {
        return title_result;
    }
    let mut canvas = match Canvas::new(WIDTH, HEIGHT, shinu_userland::window_abi::MAX_WINDOW_BYTES)
    {
        Ok(canvas) => canvas,
        Err(error) => return error,
    };
    let mut scrollback = match Scrollback::new() {
        Ok(scrollback) => scrollback,
        Err(error) => return error,
    };
    let mut screen = TerminalScreen::new();
    screen.set_columns(
        WIDTH
            .saturating_sub(24)
            .div_ceil(6)
            .min(TERMINAL_COLUMNS_MAX),
    );
    screen.initialize(&mut scrollback);
    let mut parser = AnsiParser::new();
    let mut editor = match TerminalEditor::new() {
        Ok(editor) => editor,
        Err(error) => return error,
    };
    let mut layout = KeyboardLayout::Us;
    let mut layout_chord_active = false;
    let mut layout_chord_used = false;
    let mut light_palette = false;
    let mut context_menu: Option<(i32, i32)> = None;
    let mut selection: Option<TextSelection> = None;
    let mut pointer_selecting = false;
    let mut paste_preview = PastePreview::new();
    let mut deferred_ipc: Vec<DeferredIpcMessage> = Vec::new();
    if deferred_ipc
        .try_reserve_exact(MAX_DEFERRED_IPC_MESSAGES)
        .is_err()
    {
        return -12;
    }

    let (input_read, input_write) = match pipe_create() {
        Ok(pair) => pair,
        Err(error) => return error,
    };
    let (output_read, output_write) = match pipe_create() {
        Ok(pair) => pair,
        Err(error) => {
            let _ = close(input_read);
            let _ = close(input_write);
            return error;
        }
    };
    let shell_path = b"/bin/sh.elf";
    let shell_name = b"sh\0";
    let shell_input_mode = b"--terminal-managed-input\0";
    let shell_argv = [shell_name.as_ptr(), shell_input_mode.as_ptr()];
    let shell_pid = spawn_with_stdio_v2(
        shell_path,
        &shell_argv,
        Some(input_read),
        Some(output_write),
        Some(output_write),
        false,
        true,
    );
    let _ = close(input_read);
    let _ = close(output_write);
    if shell_pid <= 0 {
        let _ = close(input_write);
        let _ = close(output_read);
        return shell_pid;
    }
    let shell_pid = shell_pid as u64;

    let mut frame_pending = false;
    let mut frame_dirty = false;
    render(
        &mut canvas,
        &scrollback,
        &screen,
        &editor,
        selection,
        &paste_preview,
        layout,
        light_palette,
        context_menu,
    );
    try_publish_frame(&mut window, &canvas, &mut frame_pending, &mut frame_dirty);

    let mut output = [0u8; 256];
    #[cfg(feature = "qemu-self-test")]
    let mut shell_output_reported = false;
    #[cfg(feature = "qemu-self-test")]
    let mut frame_ack_reported = false;
    #[cfg(feature = "qemu-self-test")]
    let mut wait_any_reported = false;
    #[cfg(feature = "qemu-self-test")]
    let mut input_routing_reported = false;
    #[cfg(feature = "qemu-self-test")]
    let mut resize_input_ready_pending = false;
    #[cfg(feature = "qemu-self-test")]
    let mut shell_output_history = [0u8; 64];
    #[cfg(feature = "qemu-self-test")]
    let mut shell_output_history_len = 0usize;
    #[cfg(feature = "qemu-self-test")]
    let mut input_output_seen = false;
    #[cfg(feature = "qemu-self-test")]
    let mut input_prompt_reported = false;
    #[cfg(feature = "qemu-self-test")]
    let mut external_command_seen = false;
    #[cfg(feature = "qemu-self-test")]
    let mut external_command_prompt_reported = false;
    #[cfg(feature = "qemu-self-test")]
    let mut multiline_first_seen = false;
    #[cfg(feature = "qemu-self-test")]
    let mut multiline_second_seen = false;
    #[cfg(feature = "qemu-self-test")]
    let mut multiline_submit_prompt_reported = false;
    #[cfg(feature = "qemu-self-test")]
    let mut stderr_spawn_failure_seen = false;
    #[cfg(feature = "qemu-self-test")]
    let mut stderr_spawn_failure_prompt_reported = false;
    #[cfg(feature = "qemu-self-test")]
    let mut clipboard_output_occurrences = 0u8;
    #[cfg(feature = "qemu-self-test")]
    let mut clipboard_source_reported = false;
    #[cfg(feature = "qemu-self-test")]
    let mut clipboard_position_reported = false;
    #[cfg(feature = "qemu-self-test")]
    let mut clipboard_roundtrip_reported = false;
    #[cfg(feature = "qemu-self-test")]
    let mut prompt_interrupt_seen = false;
    #[cfg(feature = "qemu-self-test")]
    let mut prompt_interrupt_reported = false;
    #[cfg(feature = "qemu-self-test")]
    let mut sigint_wait_ready_reported = false;
    #[cfg(feature = "qemu-self-test")]
    let mut sigint_delivery_reported = false;
    #[cfg(feature = "qemu-self-test")]
    let mut sigint_exit_seen = false;
    #[cfg(feature = "qemu-self-test")]
    let mut sigint_exit_reported = false;
    loop {
        #[cfg(feature = "qemu-self-test")]
        // Resize waits can defer unrelated window IPC. Report readiness only
        // after those queued messages have been dispatched, otherwise input
        // sent immediately after this marker can race the deferred backlog.
        if resize_input_ready_pending && deferred_ipc.is_empty() {
            let _ = write_all(shinu_userland::STDERR, b"SHINU_DESK03_RESIZE_INPUT_READY\n");
            resize_input_ready_pending = false;
        }
        let ready = if deferred_ipc.is_empty() {
            wait_any(
                WAIT_ANY_IPC | WAIT_ANY_PIPE_READ | WAIT_ANY_CHILD,
                Some(output_read),
            )
        } else {
            WAIT_ANY_IPC as i64
        };
        if ready < 0 {
            let _ = shinu_userland::terminate_child(shell_pid);
            let mut status = 0;
            let _ = wait(shell_pid, &mut status);
            break;
        }
        let ready = ready as u64;
        #[cfg(feature = "qemu-self-test")]
        if !wait_any_reported {
            let _ = write_all(shinu_userland::STDERR, b"SHINU_DESK03_WAIT_ANY_OK\n");
            wait_any_reported = true;
        }

        if ready & WAIT_ANY_PIPE_READ != 0 {
            loop {
                let count = read_nonblocking(output_read, &mut output);
                if count == -11 {
                    break;
                }
                if count == 0 {
                    if let Some(TerminalAction::Print(character)) = parser.finish() {
                        screen.print(character, parser.style(), &mut scrollback);
                        render_or_defer_frame(
                            &mut canvas,
                            &scrollback,
                            &screen,
                            &editor,
                            selection,
                            &paste_preview,
                            layout,
                            light_palette,
                            context_menu,
                            &mut window,
                            &mut frame_pending,
                            &mut frame_dirty,
                        );
                    }
                    break;
                }
                if count < 0 {
                    break;
                }
                #[cfg(feature = "qemu-self-test")]
                let mut shell_output_window = [0u8; 320];
                #[cfg(feature = "qemu-self-test")]
                let shell_output_window_len = {
                    let current_length = count as usize;
                    shell_output_window[..shell_output_history_len]
                        .copy_from_slice(&shell_output_history[..shell_output_history_len]);
                    shell_output_window
                        [shell_output_history_len..shell_output_history_len + current_length]
                        .copy_from_slice(&output[..current_length]);
                    shell_output_history_len + current_length
                };
                #[cfg(feature = "qemu-self-test")]
                let shell_output = &shell_output_window[..shell_output_window_len];
                #[cfg(feature = "qemu-self-test")]
                if !shell_output_reported {
                    let _ = write_all(shinu_userland::STDERR, b"SHINU_DESK03_SHELL_PIPE_OK\n");
                    shell_output_reported = true;
                }
                #[cfg(feature = "qemu-self-test")]
                if contains_streamed_pattern(
                    shell_output,
                    shell_output_history_len,
                    b"SHINU_DESK03_PIPELINE_STDIN_READY",
                ) {
                    let _ = write_all(
                        shinu_userland::STDERR,
                        b"SHINU_DESK03_PIPELINE_STDIN_READY_ROUTING_OK\n",
                    );
                }
                #[cfg(feature = "qemu-self-test")]
                if contains_streamed_pattern(
                    shell_output,
                    shell_output_history_len,
                    b"SHINU_DESK03_PIPELINE_STDIN_OK",
                ) {
                    let _ = write_all(
                        shinu_userland::STDERR,
                        b"SHINU_DESK03_PIPELINE_STDIN_ROUTING_OK\n",
                    );
                }
                #[cfg(feature = "qemu-self-test")]
                if !multiline_first_seen
                    && contains_streamed_pattern(
                        shell_output,
                        shell_output_history_len,
                        b"desk03_paste_one",
                    )
                {
                    multiline_first_seen = true;
                    let _ = write_all(
                        shinu_userland::STDERR,
                        b"SHINU_DESK03_MULTILINE_LINE_ONE_OK\n",
                    );
                }
                #[cfg(feature = "qemu-self-test")]
                if !multiline_second_seen
                    && contains_streamed_pattern(
                        shell_output,
                        shell_output_history_len,
                        b"desk03_paste_two",
                    )
                {
                    multiline_second_seen = true;
                    let _ = write_all(
                        shinu_userland::STDERR,
                        b"SHINU_DESK03_MULTILINE_LINE_TWO_OK\n",
                    );
                }
                #[cfg(feature = "qemu-self-test")]
                if multiline_first_seen
                    && multiline_second_seen
                    && !multiline_submit_prompt_reported
                    && contains_streamed_pattern(shell_output, shell_output_history_len, b"shinu$ ")
                {
                    let _ = write_all(
                        shinu_userland::STDERR,
                        b"SHINU_DESK03_MULTILINE_SUBMIT_PROMPT_READY\n",
                    );
                    multiline_submit_prompt_reported = true;
                }
                #[cfg(feature = "qemu-self-test")]
                let external_command_seen_before = external_command_seen;
                #[cfg(feature = "qemu-self-test")]
                if contains_streamed_pattern(
                    shell_output,
                    shell_output_history_len,
                    b"SHINU_DESK03_TERMINAL_MANAGED_INPUT_OK",
                ) {
                    external_command_seen = true;
                    let _ = write_all(
                        shinu_userland::STDERR,
                        b"SHINU_DESK03_EXTERNAL_COMMAND_INPUT_ROUTING_OK\n",
                    );
                }
                #[cfg(feature = "qemu-self-test")]
                if !external_command_prompt_reported
                    && ((external_command_seen_before
                        && contains_streamed_pattern(
                            shell_output,
                            shell_output_history_len,
                            b"shinu$ ",
                        ))
                        || contains_streamed_pattern_after(
                            shell_output,
                            shell_output_history_len,
                            b"SHINU_DESK03_TERMINAL_MANAGED_INPUT_OK",
                            b"shinu$ ",
                        ))
                {
                    let _ = write_all(
                        shinu_userland::STDERR,
                        b"SHINU_DESK03_EXTERNAL_COMMAND_PROMPT_READY\n",
                    );
                    external_command_prompt_reported = true;
                }
                #[cfg(feature = "qemu-self-test")]
                if contains_streamed_pattern(
                    shell_output,
                    shell_output_history_len,
                    b"desk03_input_ok",
                ) {
                    input_output_seen = true;
                    let _ = write_all(shinu_userland::STDERR, b"SHINU_DESK03_KEYBOARD_PIPE_OK\n");
                }
                #[cfg(feature = "qemu-self-test")]
                if input_output_seen
                    && !input_prompt_reported
                    && contains_streamed_pattern(shell_output, shell_output_history_len, b"shinu$ ")
                {
                    let _ = write_all(shinu_userland::STDERR, b"SHINU_DESK03_INPUT_PROMPT_READY\n");
                    input_prompt_reported = true;
                }
                #[cfg(feature = "qemu-self-test")]
                if contains_streamed_pattern(
                    shell_output,
                    shell_output_history_len,
                    b"sh: spawn failed",
                ) {
                    stderr_spawn_failure_seen = true;
                    let _ = write_all(shinu_userland::STDERR, b"SHINU_DESK03_STDERR_PIPE_OK\n");
                }
                #[cfg(feature = "qemu-self-test")]
                if stderr_spawn_failure_seen
                    && !stderr_spawn_failure_prompt_reported
                    && contains_streamed_pattern(shell_output, shell_output_history_len, b"shinu$ ")
                {
                    let _ = write_all(
                        shinu_userland::STDERR,
                        b"SHINU_DESK03_STDERR_PIPE_PROMPT_READY\n",
                    );
                    stderr_spawn_failure_prompt_reported = true;
                }
                #[cfg(feature = "qemu-self-test")]
                if contains_streamed_pattern(
                    shell_output,
                    shell_output_history_len,
                    b"desk03_clipboard_ok",
                ) {
                    clipboard_output_occurrences = clipboard_output_occurrences.saturating_add(1);
                }
                #[cfg(feature = "qemu-self-test")]
                if clipboard_output_occurrences >= 1
                    && !clipboard_source_reported
                    && contains_streamed_pattern(shell_output, shell_output_history_len, b"shinu$ ")
                {
                    let _ = write_all(
                        shinu_userland::STDERR,
                        b"SHINU_DESK03_CLIPBOARD_SOURCE_READY\n",
                    );
                    clipboard_source_reported = true;
                }
                #[cfg(feature = "qemu-self-test")]
                if clipboard_output_occurrences >= 2
                    && !clipboard_roundtrip_reported
                    && contains_streamed_pattern(shell_output, shell_output_history_len, b"shinu$ ")
                {
                    let _ = write_all(
                        shinu_userland::STDERR,
                        b"SHINU_DESK03_CLIPBOARD_ROUNDTRIP_OK\n",
                    );
                    clipboard_roundtrip_reported = true;
                }
                #[cfg(feature = "qemu-self-test")]
                if !prompt_interrupt_seen
                    && contains_streamed_pattern(
                        shell_output,
                        shell_output_history_len,
                        b"SHINU_SHELL_PROMPT_INTERRUPT_OK",
                    )
                {
                    prompt_interrupt_seen = true;
                }
                #[cfg(feature = "qemu-self-test")]
                if prompt_interrupt_seen
                    && !prompt_interrupt_reported
                    && contains_streamed_pattern(shell_output, shell_output_history_len, b"shinu$ ")
                {
                    let _ = write_all(
                        shinu_userland::STDERR,
                        b"SHINU_DESK03_PROMPT_INTERRUPT_OK\n",
                    );
                    prompt_interrupt_reported = true;
                }
                #[cfg(feature = "qemu-self-test")]
                if !sigint_wait_ready_reported
                    && contains_streamed_pattern(
                        shell_output,
                        shell_output_history_len,
                        b"SHINU_SIGINT_WAIT_READY",
                    )
                {
                    let _ = write_all(shinu_userland::STDERR, b"SHINU_DESK03_SIGINT_WAIT_READY\n");
                    sigint_wait_ready_reported = true;
                }
                #[cfg(feature = "qemu-self-test")]
                if !sigint_delivery_reported
                    && contains_streamed_pattern(
                        shell_output,
                        shell_output_history_len,
                        b"SHINU_SIGINT_KEYBOARD_INTERRUPT_OK",
                    )
                {
                    let _ = write_all(shinu_userland::STDERR, b"SHINU_DESK03_SIGINT_DELIVERY_OK\n");
                    sigint_delivery_reported = true;
                }
                #[cfg(feature = "qemu-self-test")]
                if !sigint_exit_seen
                    && contains_streamed_pattern(
                        shell_output,
                        shell_output_history_len,
                        b"exit status: 130",
                    )
                {
                    sigint_exit_seen = true;
                }
                #[cfg(feature = "qemu-self-test")]
                if sigint_exit_seen
                    && !sigint_exit_reported
                    && contains_streamed_pattern(shell_output, shell_output_history_len, b"shinu$ ")
                {
                    let _ = write_all(shinu_userland::STDERR, b"SHINU_DESK03_SIGINT_EXIT_OK\n");
                    sigint_exit_reported = true;
                }
                #[cfg(feature = "qemu-self-test")]
                {
                    let keep = shell_output_window_len.min(shell_output_history.len());
                    shell_output_history[..keep].copy_from_slice(
                        &shell_output_window
                            [shell_output_window_len - keep..shell_output_window_len],
                    );
                    shell_output_history_len = keep;
                }
                feed_output(
                    &output[..count as usize],
                    &mut parser,
                    &mut screen,
                    &mut scrollback,
                );
                #[cfg(feature = "qemu-self-test")]
                if clipboard_source_reported && !clipboard_position_reported {
                    if let Some((column, row)) =
                        visible_text_position(&scrollback, &canvas, b"desk03_clipboard_ok")
                    {
                        let _ = write_all(
                            shinu_userland::STDERR,
                            b"SHINU_DESK03_CLIPBOARD_TEXT_POSITION=",
                        );
                        write_test_number(column);
                        let _ = write_all(shinu_userland::STDERR, b",");
                        write_test_number(row);
                        let _ = write_all(shinu_userland::STDERR, b"\n");
                    } else {
                        let _ = write_all(
                            shinu_userland::STDERR,
                            b"SHINU_DESK03_CLIPBOARD_TEXT_POSITION_NOT_FOUND\n",
                        );
                    }
                    clipboard_position_reported = true;
                }
                render_or_defer_frame(
                    &mut canvas,
                    &scrollback,
                    &screen,
                    &editor,
                    selection,
                    &paste_preview,
                    layout,
                    light_palette,
                    context_menu,
                    &mut window,
                    &mut frame_pending,
                    &mut frame_dirty,
                );
            }
        }

        if ready & WAIT_ANY_IPC != 0 {
            loop {
                let mut bytes = [0u8; 64];
                let mut sender = 0u64;
                let received = if deferred_ipc.is_empty() {
                    ipc_receive(&mut bytes, Some(&mut sender), IPC_RECEIVE_NONBLOCK)
                } else {
                    let message = deferred_ipc.remove(0);
                    bytes = message.bytes;
                    sender = message.sender_pid;
                    message.length as i64
                };
                if received == -11 {
                    break;
                }
                if received < 0 {
                    break;
                }
                if sender != server_pid {
                    continue;
                }
                if received as usize == core::mem::size_of::<WindowMessage>() {
                    let request =
                        unsafe { (bytes.as_ptr() as *const WindowMessage).read_unaligned() };
                    if !request.header_valid()
                        || !request.valid_for(server_pid, server_pid, window.id, window.generation)
                    {
                        continue;
                    }
                    if request.kind == WindowMessageKind::FrameAck as u16 {
                        if frame_pending && request.sequence == window.sequence {
                            frame_pending = false;
                            #[cfg(feature = "qemu-self-test")]
                            if !frame_ack_reported {
                                let _ = write_all(
                                    shinu_userland::STDERR,
                                    b"SHINU_DESK03_FRAME_ACK_OK\n",
                                );
                                frame_ack_reported = true;
                            }
                            if frame_dirty {
                                frame_dirty = false;
                                render(
                                    &mut canvas,
                                    &scrollback,
                                    &screen,
                                    &editor,
                                    selection,
                                    &paste_preview,
                                    layout,
                                    light_palette,
                                    context_menu,
                                );
                                try_publish_frame(
                                    &mut window,
                                    &canvas,
                                    &mut frame_pending,
                                    &mut frame_dirty,
                                );
                            }
                        }
                    } else if request.kind == WindowMessageKind::Close as u16 {
                        let _ = shinu_userland::terminate_child(shell_pid);
                    } else if request.kind == WindowMessageKind::ClipboardData as u16 {
                        // A clipboard response can arrive after a bounded handshake
                        // abort. Release its transferred handle instead of leaking it.
                        let token =
                            u64::from_le_bytes(request.payload[0..8].try_into().unwrap_or([0; 8]));
                        if token != 0 {
                            let _ = shm_close(token);
                        }
                    } else if request.kind == WindowMessageKind::Focus as u16 {
                        #[cfg(feature = "qemu-self-test")]
                        if request.payload[0] != 0 {
                            let _ = write_all(
                                shinu_userland::STDERR,
                                b"SHINU_DESK03_TERMINAL_FOCUS_OK\n",
                            );
                        }
                        let buttons = u32::from_le_bytes(
                            request.payload[14..18].try_into().unwrap_or([0; 4]),
                        ) as u8;
                        let pointer_x = i32::from_le_bytes(
                            request.payload[22..26].try_into().unwrap_or([0; 4]),
                        );
                        let pointer_y = i32::from_le_bytes(
                            request.payload[26..30].try_into().unwrap_or([0; 4]),
                        );
                        if buttons & INPUT_POINTER_BUTTON_LEFT != 0 && !pointer_selecting {
                            let snapshot = InputEvent {
                                kind: INPUT_EVENT_POINTER,
                                flags: INPUT_EVENT_PRESSED,
                                buttons,
                                pointer_x,
                                pointer_y,
                                ..InputEvent::default()
                            };
                            handle_pointer(
                                snapshot,
                                &canvas,
                                &scrollback,
                                &mut selection,
                                &mut pointer_selecting,
                            );
                        } else if buttons & INPUT_POINTER_BUTTON_LEFT == 0 {
                            pointer_selecting = false;
                        }
                    } else if request.kind == WindowMessageKind::Resize as u16 {
                        let width =
                            u32::from_le_bytes(request.payload[0..4].try_into().unwrap_or([0; 4]));
                        let height =
                            u32::from_le_bytes(request.payload[4..8].try_into().unwrap_or([0; 4]));
                        if request.sequence == window.sequence.saturating_add(1)
                            && resize_window(
                                &mut window,
                                &mut canvas,
                                width,
                                height,
                                &scrollback,
                                &screen,
                                &editor,
                                selection,
                                &paste_preview,
                                layout,
                                light_palette,
                                context_menu,
                                &mut deferred_ipc,
                            )
                            .is_ok()
                        {
                            screen.set_columns(
                                (width as usize)
                                    .saturating_sub(24)
                                    .div_ceil(6)
                                    .min(TERMINAL_COLUMNS_MAX),
                            );
                            let visible_rows = (height as usize)
                                .saturating_sub(78)
                                .div_ceil(10)
                                .min(TERMINAL_ROWS_MAX)
                                .max(1);
                            screen.set_rows(visible_rows);
                            scrollback.set_viewport_rows(visible_rows);
                            render(
                                &mut canvas,
                                &scrollback,
                                &screen,
                                &editor,
                                selection,
                                &paste_preview,
                                layout,
                                light_palette,
                                context_menu,
                            );
                            frame_pending = false;
                            frame_dirty = false;
                            try_publish_frame(
                                &mut window,
                                &canvas,
                                &mut frame_pending,
                                &mut frame_dirty,
                            );
                            #[cfg(feature = "qemu-self-test")]
                            {
                                let _ =
                                    write_all(shinu_userland::STDERR, b"SHINU_DESK03_RESIZE_OK\n");
                                resize_input_ready_pending = true;
                            }
                        } else {
                            send_resize_failure(&window);
                        }
                    }
                    continue;
                }
                if received as usize != core::mem::size_of::<InputEvent>() {
                    continue;
                }
                let event = unsafe { (bytes.as_ptr() as *const InputEvent).read_unaligned() };
                if event.kind == INPUT_EVENT_POINTER {
                    if event.flags & INPUT_EVENT_PRESSED != 0
                        && event.buttons & INPUT_POINTER_BUTTON_RIGHT != 0
                    {
                        #[cfg(feature = "qemu-self-test")]
                        let _ = write_all(
                            shinu_userland::STDERR,
                            b"SHINU_DESK03_TERMINAL_RIGHT_BUTTON_RECEIVED\n",
                        );
                        context_menu = Some((event.pointer_x, event.pointer_y));
                        #[cfg(feature = "qemu-self-test")]
                        let _ =
                            write_all(shinu_userland::STDERR, b"SHINU_DESK03_CONTEXT_MENU_OK\n");
                    } else if event.flags & INPUT_EVENT_PRESSED != 0
                        && event.buttons & INPUT_POINTER_BUTTON_LEFT != 0
                    {
                        if let Some((menu_x, menu_y)) = context_menu.take() {
                            let menu_left = menu_x.clamp(0, (canvas.width() as i32 - 112).max(0));
                            let menu_top = menu_y.clamp(0, (canvas.height() as i32 - 66).max(0));
                            let local_x = event.pointer_x.saturating_sub(menu_left);
                            let local_y = event.pointer_y.saturating_sub(menu_top);
                            if (0..112).contains(&local_x) && (0..66).contains(&local_y) {
                                match local_y / 22 {
                                    0 => {
                                        let copied = if let Some(active) =
                                            selection.filter(|active| !active.is_empty())
                                        {
                                            selected_text(&scrollback, active)
                                        } else {
                                            let mut text = Vec::new();
                                            text.extend_from_slice(editor.text().as_bytes());
                                            Ok(text)
                                        };
                                        if let Ok(text) = copied {
                                            let _ = send_clipboard_set(
                                                &mut window,
                                                &text,
                                                &canvas,
                                                &mut frame_pending,
                                                &mut frame_dirty,
                                                &mut deferred_ipc,
                                            );
                                        }
                                    }
                                    1 => {
                                        if let Ok(text) = request_clipboard(
                                            &mut window,
                                            &canvas,
                                            &mut frame_pending,
                                            &mut frame_dirty,
                                            &mut deferred_ipc,
                                        ) {
                                            if paste_preview.begin(&text).is_ok()
                                                && paste_preview.decision()
                                                    == PasteDecision::InsertAsOneLine
                                            {
                                                let _ = editor
                                                    .insert_paste_as_one_line(paste_preview.text());
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            } else {
                                handle_pointer(
                                    event,
                                    &canvas,
                                    &scrollback,
                                    &mut selection,
                                    &mut pointer_selecting,
                                );
                            }
                        } else {
                            handle_pointer(
                                event,
                                &canvas,
                                &scrollback,
                                &mut selection,
                                &mut pointer_selecting,
                            );
                        }
                    } else {
                        handle_pointer(
                            event,
                            &canvas,
                            &scrollback,
                            &mut selection,
                            &mut pointer_selecting,
                        );
                    }
                    render_or_defer_frame(
                        &mut canvas,
                        &scrollback,
                        &screen,
                        &editor,
                        selection,
                        &paste_preview,
                        layout,
                        light_palette,
                        context_menu,
                        &mut window,
                        &mut frame_pending,
                        &mut frame_dirty,
                    );
                    continue;
                }
                // Track key-up transitions: the layout switch commits only
                // when a modifier-only Shift+Alt chord is released.
                if event.kind == INPUT_EVENT_KEY && event.flags & INPUT_EVENT_PRESSED == 0 {
                    let previous_layout = layout;
                    handle_key(
                        event,
                        &mut editor,
                        &mut layout,
                        &mut layout_chord_active,
                        &mut layout_chord_used,
                        &mut light_palette,
                        input_write,
                        &mut scrollback,
                    );
                    if layout != previous_layout {
                        render_or_defer_frame(
                            &mut canvas,
                            &scrollback,
                            &screen,
                            &editor,
                            selection,
                            &paste_preview,
                            layout,
                            light_palette,
                            context_menu,
                            &mut window,
                            &mut frame_pending,
                            &mut frame_dirty,
                        );
                    }
                    continue;
                }
                if event.kind == INPUT_EVENT_KEY && event.flags & INPUT_EVENT_PRESSED != 0 {
                    #[cfg(feature = "qemu-self-test")]
                    if !input_routing_reported {
                        let _ =
                            write_all(shinu_userland::STDERR, b"SHINU_DESK03_INPUT_ROUTING_OK\n");
                        input_routing_reported = true;
                    }
                    if event.key_code <= 99 {
                        let key: InputKeyCode = unsafe { core::mem::transmute(event.key_code) };
                        #[cfg(feature = "qemu-self-test")]
                        if key == InputKeyCode::M
                            && event.modifiers & INPUT_MODIFIER_CONTROL != 0
                            && event.modifiers & INPUT_MODIFIER_SHIFT != 0
                        {
                            let payload = b"echo desk03_paste_one\necho desk03_paste_two";
                            if send_clipboard_set(
                                &mut window,
                                payload,
                                &canvas,
                                &mut frame_pending,
                                &mut frame_dirty,
                                &mut deferred_ipc,
                            ) >= 0
                            {
                                if let Ok(text) = request_clipboard(
                                    &mut window,
                                    &canvas,
                                    &mut frame_pending,
                                    &mut frame_dirty,
                                    &mut deferred_ipc,
                                ) {
                                    if paste_preview.begin(&text).is_ok()
                                        && paste_preview.decision() == PasteDecision::PendingReview
                                    {
                                        let _ = write_all(
                                            shinu_userland::STDERR,
                                            b"SHINU_DESK03_MULTILINE_PREVIEW_OK\n",
                                        );
                                    }
                                }
                            }
                            render_or_defer_frame(
                                &mut canvas,
                                &scrollback,
                                &screen,
                                &editor,
                                selection,
                                &paste_preview,
                                layout,
                                light_palette,
                                context_menu,
                                &mut window,
                                &mut frame_pending,
                                &mut frame_dirty,
                            );
                            continue;
                        }
                        if key == InputKeyCode::Escape && context_menu.is_some() {
                            context_menu = None;
                            render_or_defer_frame(
                                &mut canvas,
                                &scrollback,
                                &screen,
                                &editor,
                                selection,
                                &paste_preview,
                                layout,
                                light_palette,
                                context_menu,
                                &mut window,
                                &mut frame_pending,
                                &mut frame_dirty,
                            );
                            continue;
                        }
                        if paste_preview.decision() == PasteDecision::PendingReview {
                            if key == InputKeyCode::Escape {
                                let _ = paste_preview.decide(PasteDecision::Cancelled);
                                #[cfg(feature = "qemu-self-test")]
                                let _ = write_all(
                                    shinu_userland::STDERR,
                                    b"SHINU_DESK03_MULTILINE_CANCEL_OK\n",
                                );
                            } else if key == InputKeyCode::Enter
                                && event.modifiers & INPUT_MODIFIER_CONTROL != 0
                            {
                                if let Ok(text) =
                                    paste_preview.decide(PasteDecision::SubmitReviewedLines)
                                {
                                    for line in text.split_terminator('\n') {
                                        let _ = write_all(input_write, line.as_bytes());
                                        let _ = write_all(input_write, b"\n");
                                    }
                                    editor.clear_after_submit();
                                }
                            } else if key == InputKeyCode::Enter {
                                if let Ok(text) =
                                    paste_preview.decide(PasteDecision::InsertAsOneLine)
                                {
                                    let _ = editor.insert_paste_as_one_line(text);
                                }
                            }
                            render_or_defer_frame(
                                &mut canvas,
                                &scrollback,
                                &screen,
                                &editor,
                                selection,
                                &paste_preview,
                                layout,
                                light_palette,
                                context_menu,
                                &mut window,
                                &mut frame_pending,
                                &mut frame_dirty,
                            );
                            continue;
                        }
                        if key == InputKeyCode::Escape {
                            selection = None;
                        }
                        if event.modifiers & INPUT_MODIFIER_CONTROL != 0
                            && event.modifiers & INPUT_MODIFIER_SHIFT == 0
                            && key == InputKeyCode::C
                        {
                            let mut copy_failed = false;
                            let selected = if let Some(active) = selection {
                                match selected_text(&scrollback, active) {
                                    Ok(text) if !text.is_empty() => Some(text),
                                    Ok(_) => None,
                                    Err(_) => {
                                        copy_failed = true;
                                        None
                                    }
                                }
                            } else {
                                None
                            };
                            if let Some(text) = selected {
                                let clipboard_status = send_clipboard_set(
                                    &mut window,
                                    &text,
                                    &canvas,
                                    &mut frame_pending,
                                    &mut frame_dirty,
                                    &mut deferred_ipc,
                                );
                                #[cfg(feature = "qemu-self-test")]
                                if clipboard_status < 0 {
                                    let _ = write_all(
                                        shinu_userland::STDERR,
                                        b"SHINU_CLIPBOARD_COPY_CALL_FAILED\n",
                                    );
                                }
                                if clipboard_status == 0 {
                                    #[cfg(feature = "qemu-self-test")]
                                    let _ = write_all(
                                        shinu_userland::STDERR,
                                        b"SHINU_DESK03_CLIPBOARD_SET_OK\n",
                                    );
                                    #[cfg(feature = "qemu-self-test")]
                                    let _ = write_all(
                                        shinu_userland::STDERR,
                                        b"SHINU_DESK03_CTRL_C_COPY_OK\n",
                                    );
                                }
                            } else if !copy_failed {
                                let signal_status = shinu_userland::send_signal(
                                    shell_pid,
                                    shinu_userland::PROCESS_SIGNAL_SIGINT,
                                );
                                editor.clear_after_submit();
                                if signal_status < 0 {
                                    let _ = write_all(
                                        shinu_userland::STDERR,
                                        b"terminal: failed to interrupt shell\n",
                                    );
                                }
                                #[cfg(feature = "qemu-self-test")]
                                if signal_status == 0 {
                                    let _ = write_all(
                                        shinu_userland::STDERR,
                                        b"SHINU_DESK03_CTRL_C_SIGINT_SENT\n",
                                    );
                                }
                                #[cfg(feature = "qemu-self-test")]
                                if signal_status < 0 {
                                    let _ = write_all(
                                        shinu_userland::STDERR,
                                        b"SHINU_DESK03_CTRL_C_SIGINT_FAILED\n",
                                    );
                                }
                            }
                            render_or_defer_frame(
                                &mut canvas,
                                &scrollback,
                                &screen,
                                &editor,
                                selection,
                                &paste_preview,
                                layout,
                                light_palette,
                                context_menu,
                                &mut window,
                                &mut frame_pending,
                                &mut frame_dirty,
                            );
                            continue;
                        }
                        if event.modifiers & INPUT_MODIFIER_CONTROL != 0
                            && event.modifiers & INPUT_MODIFIER_SHIFT != 0
                            && key == InputKeyCode::C
                        {
                            #[cfg(feature = "qemu-self-test")]
                            let _ = write_all(
                                shinu_userland::STDERR,
                                b"SHINU_DESK03_CTRL_SHIFT_C_IGNORED\n",
                            );
                            render_or_defer_frame(
                                &mut canvas,
                                &scrollback,
                                &screen,
                                &editor,
                                selection,
                                &paste_preview,
                                layout,
                                light_palette,
                                context_menu,
                                &mut window,
                                &mut frame_pending,
                                &mut frame_dirty,
                            );
                            continue;
                        }
                        if event.modifiers & INPUT_MODIFIER_CONTROL != 0
                            && event.modifiers & INPUT_MODIFIER_SHIFT == 0
                            && key == InputKeyCode::V
                        {
                            if let Ok(text) = request_clipboard(
                                &mut window,
                                &canvas,
                                &mut frame_pending,
                                &mut frame_dirty,
                                &mut deferred_ipc,
                            ) {
                                if paste_preview.begin(&text).is_ok() {
                                    if paste_preview.decision() == PasteDecision::InsertAsOneLine {
                                        let _ =
                                            editor.insert_paste_as_one_line(paste_preview.text());
                                    }
                                    #[cfg(feature = "qemu-self-test")]
                                    let _ = write_all(
                                        shinu_userland::STDERR,
                                        b"SHINU_DESK03_CLIPBOARD_PASTE_OK\n",
                                    );
                                }
                            }
                            render_or_defer_frame(
                                &mut canvas,
                                &scrollback,
                                &screen,
                                &editor,
                                selection,
                                &paste_preview,
                                layout,
                                light_palette,
                                context_menu,
                                &mut window,
                                &mut frame_pending,
                                &mut frame_dirty,
                            );
                            continue;
                        }
                    }
                }
                handle_key(
                    event,
                    &mut editor,
                    &mut layout,
                    &mut layout_chord_active,
                    &mut layout_chord_used,
                    &mut light_palette,
                    input_write,
                    &mut scrollback,
                );
                render_or_defer_frame(
                    &mut canvas,
                    &scrollback,
                    &screen,
                    &editor,
                    selection,
                    &paste_preview,
                    layout,
                    light_palette,
                    context_menu,
                    &mut window,
                    &mut frame_pending,
                    &mut frame_dirty,
                );
            }
        }

        if ready & WAIT_ANY_IPC != 0 {
            poll_frame_ack(&window);
        }

        if ready & WAIT_ANY_CHILD != 0 {
            let mut status = 0i64;
            let result = wait(shell_pid, &mut status);
            let mut close_message = WindowMessage::empty(WindowMessageKind::Close);
            close_message.window_id = window.id;
            close_message.generation = window.generation;
            close_message.sequence = window.sequence.saturating_add(1);
            let _ = ipc_send(server_pid, message_bytes(&close_message));
            loop {
                let mut bytes = [0u8; 64];
                let mut sender = 0u64;
                let received = ipc_receive(&mut bytes, Some(&mut sender), 0);
                if received < 0 {
                    break;
                }
                if sender == server_pid && received as usize == 64 {
                    let ack = unsafe { (bytes.as_ptr() as *const WindowMessage).read_unaligned() };
                    if ack.kind == WindowMessageKind::FrameAck as u16
                        && ack.sequence == close_message.sequence
                    {
                        break;
                    }
                }
                poll_frame_ack(&window);
            }
            let _ = close(input_write);
            let _ = close(output_read);
            let _ = shm_revoke(window.local_handle);
            let _ = shm_unmap(window.local_handle);
            let _ = shm_close(window.local_handle);
            return if result < 0 { result } else { status };
        }
    }

    let _ = close(input_write);
    let _ = close(output_read);
    let _ = shm_revoke(window.local_handle);
    let _ = shm_unmap(window.local_handle);
    let _ = shm_close(window.local_handle);
    -5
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

#[cfg(test)]
mod tests {
    use super::{changed_bounds, draw_terminal_row_text};
    use shinu_userland::graphics::Canvas;
    use shinu_userland::terminal::{TerminalCell, TerminalStyle};

    #[test]
    fn unchanged_frame_has_no_damage() {
        let pixels = [0x0011_2233; 16];
        assert_eq!(changed_bounds(&pixels, &pixels, 4, 4), None);
    }

    #[test]
    fn changed_pixels_produce_tight_damage_bounds() {
        let previous = [0u32; 24];
        let mut current = previous;
        current[1 * 6 + 2] = 1;
        current[3 * 6 + 4] = 2;

        assert_eq!(
            changed_bounds(&current, &previous, 6, 4),
            Some((2, 1, 5, 4))
        );
    }

    #[test]
    fn invalid_frame_dimensions_are_rejected() {
        let pixels = [0u32; 4];
        assert_eq!(changed_bounds(&pixels, &pixels, 3, 2), None);
    }

    #[test]
    fn batched_terminal_row_text_matches_per_cell_rendering() {
        let cells = [
            TerminalCell {
                character: 'A',
                style: TerminalStyle {
                    foreground: 7,
                    background: 0,
                    bold: false,
                },
            },
            TerminalCell {
                character: ' ',
                style: TerminalStyle {
                    foreground: 7,
                    background: 0,
                    bold: false,
                },
            },
            TerminalCell {
                character: 'B',
                style: TerminalStyle {
                    foreground: 7,
                    background: 0,
                    bold: false,
                },
            },
            TerminalCell {
                character: 'Ж',
                style: TerminalStyle {
                    foreground: 2,
                    background: 0,
                    bold: true,
                },
            },
            TerminalCell {
                character: 'C',
                style: TerminalStyle {
                    foreground: 2,
                    background: 0,
                    bold: true,
                },
            },
        ];
        let mut batched = Canvas::new(64, 16, 64 * 16 * 4).unwrap();
        let mut individual = Canvas::new(64, 16, 64 * 16 * 4).unwrap();

        draw_terminal_row_text(&mut batched, &cells, 2, 3);
        for (column, cell) in cells.iter().enumerate() {
            if cell.character == ' ' {
                continue;
            }
            let mut encoded = [0u8; 4];
            let text = cell.character.encode_utf8(&mut encoded);
            individual.draw_text(
                2 + column as i32 * 6,
                3,
                text,
                super::color(cell.style.foreground, cell.style.bold),
            );
        }

        assert_eq!(batched.pixels(), individual.pixels());
    }
}
