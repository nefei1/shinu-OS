#![no_std]
#![no_main]

use core::slice;
use core::sync::atomic::{AtomicU64, Ordering};

use shinu_userland::graphics::Surface;
use shinu_userland::input::{
    self, INPUT_EVENT_KEY, INPUT_EVENT_POINTER, INPUT_EVENT_PRESSED, INPUT_EVENT_RELEASED,
    INPUT_MODIFIER_ALT, INPUT_POINTER_BUTTON_LEFT, INPUT_POINTER_BUTTON_RIGHT, InputEvent,
    InputKeyCode,
};
use shinu_userland::terminal::{ClipboardBroker, TERMINAL_CLIPBOARD_MAX_BYTES};
use shinu_userland::{
    IPC_RECEIVE_NONBLOCK, SHM_RIGHT_READ, STDERR, WAIT_ANY_CHILD, WAIT_ANY_INPUT, WAIT_ANY_IPC,
    WindowId, WindowManager, WindowMessage, WindowMessageKind, WindowRect, display_info,
    display_perf_counters, high_resolution_clock_available, ipc_receive, ipc_send,
    performance_counter_micros, shm_close, shm_create, shm_grant, shm_map, shm_revoke, shm_unmap,
    uptime_millis, wait, wait_any, wait_nonblocking, write_all,
};

static PERF_RENDER_CALLS: AtomicU64 = AtomicU64::new(0);
static PERF_RENDERED_FRAMES: AtomicU64 = AtomicU64::new(0);
static PERF_NO_DAMAGE: AtomicU64 = AtomicU64::new(0);
static PERF_RENDER_US: AtomicU64 = AtomicU64::new(0);
static PERF_PRESENT_CALLS: AtomicU64 = AtomicU64::new(0);
static PERF_PRESENT_US: AtomicU64 = AtomicU64::new(0);
static PERF_PRESENT_ERRORS: AtomicU64 = AtomicU64::new(0);
static PERF_DAMAGE_PIXELS: AtomicU64 = AtomicU64::new(0);
static PERF_DAMAGE_INPUT_PIXELS: AtomicU64 = AtomicU64::new(0);
static PERF_IPC_MESSAGES: AtomicU64 = AtomicU64::new(0);
static PERF_IPC_RENDER_REQUESTS: AtomicU64 = AtomicU64::new(0);
static PERF_IPC_RENDER_BATCHES: AtomicU64 = AtomicU64::new(0);
static PERF_INPUT_EVENTS: AtomicU64 = AtomicU64::new(0);
static PERF_POINTER_MOTION_COALESCED: AtomicU64 = AtomicU64::new(0);
static PERF_WAIT_US: AtomicU64 = AtomicU64::new(0);
static PERF_ACTIVE_US: AtomicU64 = AtomicU64::new(0);
static PERF_DAMAGE_REGIONS: AtomicU64 = AtomicU64::new(0);
static PERF_DAMAGE_INPUT_REGIONS: AtomicU64 = AtomicU64::new(0);
static PERF_DAMAGE_OVERFLOWS: AtomicU64 = AtomicU64::new(0);
static PERF_DAMAGE_PLAN_TILES: AtomicU64 = AtomicU64::new(0);
static PERF_DAMAGE_PLAN_SKIPPED_TILES: AtomicU64 = AtomicU64::new(0);
static PERF_DAMAGE_PLAN_FULL_TILE: AtomicU64 = AtomicU64::new(0);
static PERF_DAMAGE_PLAN_REGIONS: AtomicU64 = AtomicU64::new(0);
static PERF_DAMAGE_PLAN_US: AtomicU64 = AtomicU64::new(0);
static PERF_DAMAGE_PLAN_MIN_US: AtomicU64 = AtomicU64::new(u64::MAX);
static PERF_DAMAGE_PLAN_MAX_US: AtomicU64 = AtomicU64::new(0);
static PERF_DAMAGE_US: AtomicU64 = AtomicU64::new(0);
static PERF_PLAN_US: AtomicU64 = AtomicU64::new(0);
static PERF_PLAN_REBUILD_US: AtomicU64 = AtomicU64::new(0);
static PERF_PLAN_REBUILDS: AtomicU64 = AtomicU64::new(0);
static PERF_COMPOSITOR_US: AtomicU64 = AtomicU64::new(0);
static PERF_CURSOR_US: AtomicU64 = AtomicU64::new(0);
static PERF_COMPOSITOR_WINDOWS_EXAMINED: AtomicU64 = AtomicU64::new(0);
static PERF_COMPOSITOR_DAMAGE_CANDIDATES: AtomicU64 = AtomicU64::new(0);
static PERF_COMPOSITOR_OCCLUDED_CANDIDATES: AtomicU64 = AtomicU64::new(0);
static PERF_COMPOSITOR_VISIBLE_FRAGMENTS_TESTED: AtomicU64 = AtomicU64::new(0);
static PERF_COMPOSITOR_COPIED_PIXELS: AtomicU64 = AtomicU64::new(0);
static PERF_COMPOSITOR_TEXT_GLYPHS: AtomicU64 = AtomicU64::new(0);
static PERF_COMPOSITOR_TEXT_PIXELS: AtomicU64 = AtomicU64::new(0);
static PERF_COMPOSITOR_TEXT_US: AtomicU64 = AtomicU64::new(0);
static PERF_COMPOSITOR_TEXT_CALLS: AtomicU64 = AtomicU64::new(0);
static PERF_BULK_COPY_OPS: AtomicU64 = AtomicU64::new(0);
static PERF_BULK_COPY_PIXELS: AtomicU64 = AtomicU64::new(0);
static PERF_BULK_FILL_OPS: AtomicU64 = AtomicU64::new(0);
static PERF_BULK_FILL_PIXELS: AtomicU64 = AtomicU64::new(0);
static PERF_LINE_OPS: AtomicU64 = AtomicU64::new(0);
static PERF_LINE_PIXELS: AtomicU64 = AtomicU64::new(0);
static PERF_PRESENT_BYTES: AtomicU64 = AtomicU64::new(0);
static PERF_LAST_FRAME_US: AtomicU64 = AtomicU64::new(0);
static PERF_LAST_INPUT_US: AtomicU64 = AtomicU64::new(0);

const CURSOR_WIDTH: u32 = 12;
const CURSOR_HEIGHT: u32 = 14;

const PERF_HISTOGRAM_LIMITS_US: [u64; 16] = [
    50, 100, 250, 500, 1_000, 2_000, 4_000, 8_000, 16_000, 33_000, 66_000, 100_000, 250_000,
    500_000, 1_000_000, 1_000_000,
];

struct PerfHistogram {
    buckets: [AtomicU64; 16],
}

impl PerfHistogram {
    const fn new() -> Self {
        Self {
            buckets: [const { AtomicU64::new(0) }; 16],
        }
    }

    fn record(&self, value_us: u64) {
        let index = PERF_HISTOGRAM_LIMITS_US
            .iter()
            .position(|limit| value_us <= *limit)
            .unwrap_or(PERF_HISTOGRAM_LIMITS_US.len() - 1);
        self.buckets[index].fetch_add(1, Ordering::Relaxed);
    }

    fn take_counts(&self) -> ([u64; 16], u64) {
        let mut counts = [0u64; 16];
        let mut total = 0u64;
        for (index, bucket) in self.buckets.iter().enumerate() {
            counts[index] = bucket.swap(0, Ordering::Relaxed);
            total = total.saturating_add(counts[index]);
        }
        (counts, total)
    }

    // Return the inclusive upper bound for a percentile bucket. The final
    // bucket is open-ended (>1 s), represented by its 1 s lower bound.
    fn percentile_bucket(counts: &[u64; 16], total: u64, percent: u64) -> (u64, bool) {
        if total == 0 {
            return (0, false);
        }
        let rank = total.saturating_mul(percent).saturating_add(99) / 100;
        let mut cumulative = 0u64;
        for (index, count) in counts.iter().enumerate() {
            cumulative = cumulative.saturating_add(*count);
            if cumulative >= rank.max(1) {
                return (
                    PERF_HISTOGRAM_LIMITS_US[index],
                    index == PERF_HISTOGRAM_LIMITS_US.len() - 1,
                );
            }
        }
        (1_000_000, true)
    }
}

static PERF_FRAME_INTERVALS: PerfHistogram = PerfHistogram::new();
static PERF_FRAME_LATENCIES: PerfHistogram = PerfHistogram::new();
static PERF_INPUT_LATENCIES: PerfHistogram = PerfHistogram::new();
static PERF_LOOP_COUNT: AtomicU64 = AtomicU64::new(0);

fn write_i32(value: i32) {
    let mut digits = [0u8; 10];
    let mut cursor = digits.len();
    let mut remaining = value.unsigned_abs();
    loop {
        cursor -= 1;
        digits[cursor] = b'0' + (remaining % 10) as u8;
        remaining /= 10;
        if remaining == 0 {
            break;
        }
    }
    if value < 0 {
        let _ = write_all(STDERR, b"-");
    }
    let _ = write_all(STDERR, &digits[cursor..]);
}

struct PerfLine {
    bytes: [u8; 768],
    len: usize,
}

impl PerfLine {
    fn new() -> Self {
        Self {
            bytes: [0; 768],
            len: 0,
        }
    }

    fn push(&mut self, value: &[u8]) {
        let available = self.bytes.len().saturating_sub(self.len);
        let count = value.len().min(available);
        self.bytes[self.len..self.len + count].copy_from_slice(&value[..count]);
        self.len += count;
    }

    fn push_u64(&mut self, value: u64) {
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
        self.push(&digits[cursor..]);
    }
}

struct PerfReport {
    bytes: [u8; 4096],
    len: usize,
}

impl PerfReport {
    fn new() -> Self {
        Self {
            bytes: [0; 4096],
            len: 0,
        }
    }

    fn push_line(&mut self, mut line: PerfLine) {
        line.push(b"\n");
        let available = self.bytes.len().saturating_sub(self.len);
        let count = line.len.min(available);
        self.bytes[self.len..self.len + count].copy_from_slice(&line.bytes[..count]);
        self.len += count;
    }

    fn flush(self) {
        // One write avoids seven separate kernel-console mirror presentations
        // for every once-per-second performance report.
        let _ = write_all(STDERR, &self.bytes[..self.len]);
    }
}

#[derive(Clone, Copy)]
struct ClientWindow {
    process_id: u64,
    id: WindowId,
    shared_handle: u64,
    shared_base: u64,
    shared_size: u64,
    buffer_generation: u64,
    width: u32,
    height: u32,
    last_sequence: u64,
    resize_pending: bool,
    input_overflow: bool,
    keys_down: [u8; 13],
    buttons: u8,
    modifiers: u8,
    pointer_x: i32,
    pointer_y: i32,
    last_input_sequence: u64,
    pending_frame_ack: Option<u64>,
    pending_clipboard_reply: Option<PendingClientReply>,
    pending_close_request: Option<WindowMessage>,
    close_pending: bool,
    title_sequence: u64,
    pending_title_sequence: u64,
    pending_title_length: u8,
    pending_title_received: u8,
    pending_title: [u8; shinu_userland::window_abi::MAX_TITLE_BYTES],
}

#[derive(Clone, Copy)]
struct PendingClientReply {
    message: WindowMessage,
    close_handle: Option<u64>,
}

struct OutputTile {
    surface: Surface,
    origin_x: u32,
    origin_y: u32,
    pending_present: bool,
}

struct DesktopOutput {
    tiles: [Option<OutputTile>; shinu_userland::display_abi::MAX_SURFACES_PER_PROCESS as usize],
    width: u32,
    height: u32,
    last_cursor: Option<(i32, i32)>,
}

impl DesktopOutput {
    fn create(info: shinu_userland::display_abi::DisplayInfo) -> Result<Self, i64> {
        if info.version != shinu_userland::display_abi::DISPLAY_ABI_VERSION
            || info.size as usize
                != core::mem::size_of::<shinu_userland::display_abi::DisplayInfo>()
            || info.pixel_format != shinu_userland::display_abi::DISPLAY_PIXEL_FORMAT_XRGB8888
            || info.width == 0
            || info.height == 0
            || info.width > i32::MAX as u32
            || info.height > i32::MAX as u32
            || info.max_surface_bytes < 4
        {
            return Err(-22);
        }
        let total_bytes = u64::from(info.width)
            .checked_mul(u64::from(info.height))
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or(-75i64)?;
        if total_bytes > u64::from(info.max_process_bytes) {
            return Err(-12);
        }
        let max_pixels = info.max_surface_bytes as u64 / 4;
        let tile_width = u64::from(info.width).min(max_pixels) as u32;
        let tile_height = (max_pixels / u64::from(tile_width)).min(u64::from(info.height)) as u32;
        if tile_width == 0 || tile_height == 0 {
            return Err(-22);
        }
        let columns = info.width.div_ceil(tile_width);
        let rows = info.height.div_ceil(tile_height);
        let tile_count = columns.checked_mul(rows).ok_or(-75i64)?;
        if tile_count == 0
            || tile_count
                > info
                    .max_surfaces_per_process
                    .min(shinu_userland::display_abi::MAX_SURFACES_PER_PROCESS)
        {
            return Err(-12);
        }

        let mut tiles = core::array::from_fn(|_| None);
        let mut index = 0usize;
        for row in 0..rows {
            for column in 0..columns {
                let origin_x = column * tile_width;
                let origin_y = row * tile_height;
                let width = tile_width.min(info.width - origin_x);
                let height = tile_height.min(info.height - origin_y);
                let surface = Surface::create(width, height, origin_x as i32, origin_y as i32)?;
                tiles[index] = Some(OutputTile {
                    surface,
                    origin_x,
                    origin_y,
                    pending_present: false,
                });
                index += 1;
            }
        }
        Ok(Self {
            tiles,
            width: info.width,
            height: info.height,
            last_cursor: None,
        })
    }
}

fn message_bytes(message: &WindowMessage) -> &[u8] {
    unsafe {
        slice::from_raw_parts(
            message as *const WindowMessage as *const u8,
            core::mem::size_of::<WindowMessage>(),
        )
    }
}

fn send_ack(process_id: u64, id: WindowId, sequence: u64) -> i64 {
    let mut ack = WindowMessage::empty(WindowMessageKind::FrameAck);
    ack.window_id = id.raw();
    ack.generation = id.generation() as u64;
    ack.sequence = sequence;
    ipc_send(process_id, message_bytes(&ack))
}

fn flush_pending_non_frame_replies(client: &mut ClientWindow) {
    if let Some(reply) = client.pending_clipboard_reply {
        if ipc_send(client.process_id, message_bytes(&reply.message)) >= 0 {
            if let Some(handle) = reply.close_handle {
                let _ = shm_close(handle);
            }
            client.pending_clipboard_reply = None;
        }
    }
    if let Some(request) = client.pending_close_request {
        if ipc_send(client.process_id, message_bytes(&request)) >= 0 {
            client.pending_close_request = None;
        }
    }
}

fn flush_pending_client_replies(client: &mut ClientWindow) {
    if let Some(sequence) = client.pending_frame_ack {
        if send_ack(client.process_id, client.id, sequence) >= 0 {
            client.pending_frame_ack = None;
        }
    }
    flush_pending_non_frame_replies(client);
}

fn send_or_queue_client_reply(
    client: &mut ClientWindow,
    message: WindowMessage,
    close_handle: Option<u64>,
) {
    let sent = ipc_send(client.process_id, message_bytes(&message));
    if sent < 0 {
        #[cfg(feature = "qemu-self-test")]
        if message.kind == WindowMessageKind::ClipboardAck as u16 {
            let _ = write_all(STDERR, b"SHINU_CLIPBOARD_SERVER_ACK_QUEUED\n");
        }
        client.pending_clipboard_reply = Some(PendingClientReply {
            message,
            close_handle,
        });
    } else {
        #[cfg(feature = "qemu-self-test")]
        if message.kind == WindowMessageKind::ClipboardAck as u16 {
            let _ = write_all(STDERR, b"SHINU_CLIPBOARD_SERVER_ACK_SENT\n");
        }
        if let Some(handle) = close_handle {
            let _ = shm_close(handle);
        }
    }
}

fn flush_pending_frame_acks(
    manager: &mut WindowManager,
    surface: &mut DesktopOutput,
    cursor: (i32, i32),
    clients: &mut [Option<ClientWindow>; shinu_userland::window::MAX_WINDOWS_PER_SESSION],
) {
    let frame_pending = clients
        .iter()
        .flatten()
        .any(|client| client.pending_frame_ack.is_some());
    let has_damage = manager.pending_damage_overflowed()
        || manager.pending_damage_regions().iter().any(Option::is_some);
    if frame_pending && has_damage && !render(manager, surface, cursor) {
        for client in clients.iter_mut().flatten() {
            flush_pending_non_frame_replies(client);
        }
        return;
    }
    for client in clients.iter_mut().flatten() {
        flush_pending_client_replies(client);
    }
}

fn send_close_request(client: &mut ClientWindow) {
    let mut request = WindowMessage::empty(WindowMessageKind::Close);
    request.window_id = client.id.raw();
    request.generation = client.id.generation() as u64;
    if ipc_send(client.process_id, message_bytes(&request)) < 0 {
        client.pending_close_request = Some(request);
    }
}

fn fill_input_snapshot(message: &mut WindowMessage, client: &ClientWindow, focused: bool) {
    message.payload[0] = u8::from(focused);
    message.payload[1..14].copy_from_slice(&client.keys_down);
    message.payload[14..18].copy_from_slice(&u32::from(client.buttons).to_le_bytes());
    message.payload[18..22].copy_from_slice(&u32::from(client.modifiers).to_le_bytes());
    message.payload[22..26].copy_from_slice(&client.pointer_x.to_le_bytes());
    message.payload[26..30].copy_from_slice(&client.pointer_y.to_le_bytes());
    message.sequence = client.last_input_sequence;
}

fn send_focus_notifications(
    manager: &WindowManager,
    clients: &mut [Option<ClientWindow>; shinu_userland::window::MAX_WINDOWS_PER_SESSION],
    focused: Option<WindowId>,
) {
    send_focus_notifications_with_input_resync(manager, clients, focused, false);
}

fn send_focus_notifications_with_input_resync(
    manager: &WindowManager,
    clients: &mut [Option<ClientWindow>; shinu_userland::window::MAX_WINDOWS_PER_SESSION],
    focused: Option<WindowId>,
    resync_pointer_state: bool,
) {
    let input_snapshot = input::info()
        .ok()
        .filter(|info| info.flags & input::INPUT_INFO_FOCUSED != 0);

    for slot in clients.iter_mut() {
        let Some(client) = slot.as_mut() else {
            continue;
        };
        if client.close_pending {
            continue;
        }

        let is_focused = focused == Some(client.id);
        if is_focused {
            if let Some(snapshot) = input_snapshot {
                for (index, state_byte) in client.keys_down.iter_mut().enumerate() {
                    let word = snapshot.key_down[index / 8].to_le_bytes();
                    *state_byte = word[index % 8];
                }
                client.modifiers = snapshot.modifiers;
                // InputInfo is a live device snapshot, not a snapshot at the
                // sequence of the event just forwarded to this client. It may
                // already include a later mouse release, so applying it during
                // an ordinary focus notification can cancel an active drag.
                // Reconcile pointer state only after the kernel reports that
                // its event queue dropped an event prefix.
                if resync_pointer_state {
                    client.buttons = snapshot.pointer_buttons;
                    if let Ok(rect) = manager.rect(client.id) {
                        client.pointer_x = snapshot.pointer_x.saturating_sub(rect.x);
                        client.pointer_y =
                            snapshot.pointer_y.saturating_sub(rect.y.saturating_add(
                                shinu_userland::window_abi::WINDOW_TITLEBAR_HEIGHT as i32,
                            ));
                    }
                }
            }
        } else {
            client.keys_down.fill(0);
            client.buttons = 0;
            client.modifiers = 0;
        }

        let mut message = WindowMessage::empty(WindowMessageKind::Focus);
        message.window_id = client.id.raw();
        message.generation = client.id.generation() as u64;
        fill_input_snapshot(&mut message, client, is_focused);
        if ipc_send(client.process_id, message_bytes(&message)) < 0 {
            client.input_overflow = true;
        } else {
            client.input_overflow = false;
        }
    }
}
fn update_input_state(client: &mut ClientWindow, event: InputEvent) {
    client.last_input_sequence = event.sequence;
    client.modifiers = event.modifiers;
    if event.kind == INPUT_EVENT_POINTER {
        client.buttons = event.buttons;
        client.pointer_x = event.pointer_x;
        client.pointer_y = event.pointer_y;
    } else if event.kind == INPUT_EVENT_KEY && event.key_code < 104 {
        let index = event.key_code as usize / 8;
        let mask = 1u8 << (event.key_code as usize % 8);
        if event.flags & INPUT_EVENT_PRESSED != 0 {
            client.keys_down[index] |= mask;
        }
        if event.flags & INPUT_EVENT_RELEASED != 0 {
            client.keys_down[index] &= !mask;
        }
    }
}

fn send_client_input(client: &mut ClientWindow, event: InputEvent, focused: bool) {
    if client.input_overflow {
        let mut snapshot = WindowMessage::empty(WindowMessageKind::Focus);
        snapshot.window_id = client.id.raw();
        snapshot.generation = client.id.generation() as u64;
        fill_input_snapshot(&mut snapshot, client, focused);
        if ipc_send(client.process_id, message_bytes(&snapshot)) < 0 {
            update_input_state(client, event);
            return;
        }
        client.input_overflow = false;
    }
    update_input_state(client, event);
    let bytes = unsafe {
        slice::from_raw_parts(
            &event as *const InputEvent as *const u8,
            core::mem::size_of::<InputEvent>(),
        )
    };
    if ipc_send(client.process_id, bytes) < 0 {
        client.input_overflow = true;
    }
}

fn read_u32(payload: &[u8; 32], offset: usize) -> u32 {
    u32::from_le_bytes([
        payload[offset],
        payload[offset + 1],
        payload[offset + 2],
        payload[offset + 3],
    ])
}

fn draw_cursor(surface: &mut Surface, x: i32, y: i32) {
    shinu_userland::graphics::draw_pointer_cursor(surface.canvas_mut(), x, y);
}

fn cursor_intersects_damage(cursor: (i32, i32), damage: WindowRect) -> bool {
    let cursor_left = i64::from(cursor.0);
    let cursor_top = i64::from(cursor.1);
    let cursor_right = cursor_left + i64::from(CURSOR_WIDTH);
    let cursor_bottom = cursor_top + i64::from(CURSOR_HEIGHT);
    let damage_left = i64::from(damage.x);
    let damage_top = i64::from(damage.y);
    let damage_right = damage_left + i64::from(damage.width);
    let damage_bottom = damage_top + i64::from(damage.height);

    damage_left < cursor_right
        && cursor_left < damage_right
        && damage_top < cursor_bottom
        && cursor_top < damage_bottom
}

/// Returns whether a render request can change the visible output.
/// Scene mutations must already have invalidated their old/new visual bounds;
/// cursor movement is tracked separately because it is composed by this loop.
fn has_pending_visual_work(
    manager: &WindowManager,
    output: &DesktopOutput,
    cursor: (i32, i32),
) -> bool {
    output.last_cursor != Some(cursor)
        || manager.pending_damage_overflowed()
        || manager.pending_damage_regions().iter().any(Option::is_some)
}

fn render(manager: &mut WindowManager, output: &mut DesktopOutput, cursor: (i32, i32)) -> bool {
    PERF_RENDER_CALLS.fetch_add(1, Ordering::Relaxed);
    let render_started = performance_counter_micros();
    let cursor_rect = |position: (i32, i32)| WindowRect {
        x: position.0,
        y: position.1,
        width: CURSOR_WIDTH,
        height: CURSOR_HEIGHT,
    };

    match output.last_cursor {
        Some(previous) if previous != cursor => {
            let previous_rect = cursor_rect(previous);
            let current_rect = cursor_rect(cursor);
            let left = previous_rect.x.min(current_rect.x);
            let top = previous_rect.y.min(current_rect.y);
            let right = previous_rect
                .x
                .saturating_add(previous_rect.width as i32)
                .max(current_rect.x.saturating_add(current_rect.width as i32));
            let bottom = previous_rect
                .y
                .saturating_add(previous_rect.height as i32)
                .max(current_rect.y.saturating_add(current_rect.height as i32));
            let union = WindowRect {
                x: left,
                y: top,
                width: right.saturating_sub(left) as u32,
                height: bottom.saturating_sub(top) as u32,
            };
            // Nearby cursor positions are cheaper to restore in one present
            // than as two synchronous presents. Keep distant jumps separate
            // so a large bounding box does not repaint the corridor.
            let union_pixels = u64::from(union.width) * u64::from(union.height);
            let cursor_pixels = u64::from(CURSOR_WIDTH) * u64::from(CURSOR_HEIGHT);
            if union_pixels <= cursor_pixels * 4 {
                manager.invalidate(union);
            } else {
                manager.invalidate(previous_rect);
                manager.invalidate(current_rect);
            }
        }
        None => manager.invalidate(WindowRect {
            x: 0,
            y: 0,
            width: output.width,
            height: output.height,
        }),
        _ => {}
    }

    let plan_started = performance_counter_micros();
    let plan_rebuilt = manager.prepare_render_plan();
    let plan_finished = performance_counter_micros();
    let plan_elapsed = plan_finished.saturating_sub(plan_started);
    if plan_rebuilt {
        PERF_PLAN_REBUILDS.fetch_add(1, Ordering::Relaxed);
        PERF_PLAN_REBUILD_US.fetch_add(plan_elapsed, Ordering::Relaxed);
    }
    PERF_PLAN_US.fetch_add(plan_elapsed, Ordering::Relaxed);
    let damage_overflowed = manager.pending_damage_overflowed();
    let damages = manager.pending_damage_regions();
    PERF_DAMAGE_INPUT_REGIONS.fetch_add(damages.iter().flatten().count() as u64, Ordering::Relaxed);
    if damage_overflowed {
        PERF_DAMAGE_OVERFLOWS.fetch_add(1, Ordering::Relaxed);
    }
    let damage_finished = performance_counter_micros();
    // Damage bookkeeping excludes render-plan preparation so the phase
    // counters are additive rather than overlapping.
    let damage_elapsed = plan_started
        .saturating_sub(render_started)
        .saturating_add(damage_finished.saturating_sub(plan_finished));
    PERF_DAMAGE_US.fetch_add(damage_elapsed, Ordering::Relaxed);
    if !damage_overflowed && damages.iter().all(Option::is_none) {
        PERF_NO_DAMAGE.fetch_add(1, Ordering::Relaxed);
        // No frame was presented, so an input event from this batch must not
        // leak into the latency sample for a later, unrelated frame.
        PERF_LAST_INPUT_US.swap(0, Ordering::Relaxed);
        PERF_RENDER_US.fetch_add(
            performance_counter_micros().saturating_sub(render_started),
            Ordering::Relaxed,
        );
        return true;
    }
    for tile in output.tiles.iter_mut().flatten() {
        let origin_x = tile.origin_x as i32;
        let origin_y = tile.origin_y as i32;
        let mut tile_has_damage = false;
        let mut tile_damages = damages;
        let tile_bounds = WindowRect {
            x: origin_x,
            y: origin_y,
            width: tile.surface.canvas().width().min(u32::MAX as usize) as u32,
            height: tile.surface.canvas().height().min(u32::MAX as usize) as u32,
        };
        tile.pending_present = false;
        if !damage_overflowed && !manager.output_damage_intersects_tile(&tile_damages, tile_bounds)
        {
            // No pixels in this output surface can change. Avoid the exact
            // union sweep, scene traversal, cursor work, and present setup.
            PERF_DAMAGE_PLAN_SKIPPED_TILES.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        if damage_overflowed {
            // A region-list overflow is represented as a full-tile repaint.
            // This is the only safe fallback when an aggregate rectangle
            // cannot be represented without losing invalidated coordinates.
            tile_damages = [None; 16];
            tile_damages[0] = Some(tile_bounds);
            PERF_DAMAGE_PIXELS.fetch_add(
                u64::from(tile_bounds.width) * u64::from(tile_bounds.height),
                Ordering::Relaxed,
            );
        } else {
            // Dense multi-region damage can cost less as one tile traversal.
            // The planner uses exact clipped union coverage and fixed storage.
            let planner_started = performance_counter_micros();
            let plan = manager.plan_output_damage(&tile_damages, tile_bounds);
            PERF_DAMAGE_PLAN_TILES.fetch_add(1, Ordering::Relaxed);
            PERF_DAMAGE_INPUT_PIXELS.fetch_add(plan.input_pixels, Ordering::Relaxed);
            let planned_pixels = if plan.promoted_to_full_tile {
                u64::from(tile_bounds.width) * u64::from(tile_bounds.height)
            } else {
                plan.input_pixels
            };
            PERF_DAMAGE_PIXELS.fetch_add(planned_pixels, Ordering::Relaxed);
            let planner_elapsed_us = performance_counter_micros().saturating_sub(planner_started);
            PERF_DAMAGE_PLAN_US.fetch_add(planner_elapsed_us, Ordering::Relaxed);
            PERF_DAMAGE_PLAN_MIN_US.fetch_min(planner_elapsed_us, Ordering::Relaxed);
            PERF_DAMAGE_PLAN_MAX_US.fetch_max(planner_elapsed_us, Ordering::Relaxed);
            if plan.promoted_to_full_tile {
                PERF_DAMAGE_PLAN_FULL_TILE.fetch_add(1, Ordering::Relaxed);
            } else if plan.input_region_count != 0 {
                PERF_DAMAGE_PLAN_REGIONS.fetch_add(1, Ordering::Relaxed);
            }
            tile_damages = plan.regions;
        }
        #[cfg(feature = "qemu-self-test")]
        tile.surface
            .canvas_mut()
            .reset_render_stats_with_text_timing();
        #[cfg(not(feature = "qemu-self-test"))]
        tile.surface.canvas_mut().reset_render_stats();
        let compositor_started = performance_counter_micros();
        let clipped_damages = manager.composite_prepared_damage_regions(
            tile.surface.canvas_mut(),
            origin_x,
            origin_y,
            &tile_damages,
        );
        PERF_COMPOSITOR_US.fetch_add(
            performance_counter_micros().saturating_sub(compositor_started),
            Ordering::Relaxed,
        );
        for clipped in clipped_damages.into_iter().flatten() {
            tile_has_damage = true;

            let local_x = clipped.x.saturating_sub(origin_x);
            let local_y = clipped.y.saturating_sub(origin_y);
            tile.surface.canvas_mut().set_clip_rect(
                local_x,
                local_y,
                clipped.width,
                clipped.height,
            );
            if cursor_intersects_damage(cursor, clipped) {
                let cursor_started = performance_counter_micros();
                draw_cursor(
                    &mut tile.surface,
                    cursor.0.saturating_sub(origin_x),
                    cursor.1.saturating_sub(origin_y),
                );
                PERF_CURSOR_US.fetch_add(
                    performance_counter_micros().saturating_sub(cursor_started),
                    Ordering::Relaxed,
                );
            }
            tile.surface.canvas_mut().reset_clip();
            PERF_DAMAGE_REGIONS.fetch_add(1, Ordering::Relaxed);
        }
        let raster_stats = tile.surface.canvas_mut().take_render_stats();
        PERF_BULK_COPY_OPS.fetch_add(raster_stats.copy_ops, Ordering::Relaxed);
        PERF_BULK_COPY_PIXELS.fetch_add(raster_stats.copy_pixels, Ordering::Relaxed);
        PERF_BULK_FILL_OPS.fetch_add(raster_stats.fill_ops, Ordering::Relaxed);
        PERF_BULK_FILL_PIXELS.fetch_add(raster_stats.fill_pixels, Ordering::Relaxed);
        PERF_LINE_OPS.fetch_add(raster_stats.line_ops, Ordering::Relaxed);
        PERF_LINE_PIXELS.fetch_add(raster_stats.line_pixels, Ordering::Relaxed);
        PERF_COMPOSITOR_TEXT_GLYPHS.fetch_add(raster_stats.text_glyphs, Ordering::Relaxed);
        PERF_COMPOSITOR_TEXT_PIXELS.fetch_add(raster_stats.text_pixels, Ordering::Relaxed);
        PERF_COMPOSITOR_TEXT_US.fetch_add(raster_stats.text_render_us, Ordering::Relaxed);
        PERF_COMPOSITOR_TEXT_CALLS.fetch_add(raster_stats.text_render_calls, Ordering::Relaxed);

        // Compose every tile before submitting any of them. The display ABI
        // still commits each bounded surface synchronously, but no tile is
        // presented while another tile is still being rendered for this frame.
        tile.pending_present = tile_has_damage;
    }

    let composition_stats = manager.take_composition_stats();
    PERF_COMPOSITOR_WINDOWS_EXAMINED
        .fetch_add(composition_stats.windows_examined, Ordering::Relaxed);
    PERF_COMPOSITOR_DAMAGE_CANDIDATES
        .fetch_add(composition_stats.damage_candidates, Ordering::Relaxed);
    PERF_COMPOSITOR_OCCLUDED_CANDIDATES
        .fetch_add(composition_stats.occluded_candidates, Ordering::Relaxed);
    PERF_COMPOSITOR_VISIBLE_FRAGMENTS_TESTED.fetch_add(
        composition_stats.visible_fragments_tested,
        Ordering::Relaxed,
    );
    PERF_COMPOSITOR_COPIED_PIXELS.fetch_add(composition_stats.copied_pixels, Ordering::Relaxed);

    // Presentation is a distinct frame phase. Keep every tile's retained
    // output buffer stable until all composition work for the frame is done.
    for tile in output.tiles.iter_mut().flatten() {
        if !tile.pending_present {
            continue;
        }
        tile.pending_present = false;
        PERF_PRESENT_BYTES.fetch_add(tile.surface.pending_damage_bytes(), Ordering::Relaxed);
        let present_started = performance_counter_micros();
        let present_result = tile.surface.present();
        let present_elapsed = performance_counter_micros().saturating_sub(present_started);
        PERF_PRESENT_CALLS.fetch_add(1, Ordering::Relaxed);
        PERF_PRESENT_US.fetch_add(present_elapsed, Ordering::Relaxed);
        if present_result.is_err() {
            PERF_PRESENT_ERRORS.fetch_add(1, Ordering::Relaxed);
            PERF_RENDER_US.fetch_add(
                performance_counter_micros().saturating_sub(render_started),
                Ordering::Relaxed,
            );
            return false;
        }
    }
    manager.clear_damage();
    output.last_cursor = Some(cursor);
    PERF_RENDERED_FRAMES.fetch_add(1, Ordering::Relaxed);
    let frame_completed_us = performance_counter_micros();
    PERF_RENDER_US.fetch_add(
        frame_completed_us.saturating_sub(render_started),
        Ordering::Relaxed,
    );
    PERF_FRAME_LATENCIES.record(frame_completed_us.saturating_sub(render_started));
    let previous_frame_us = PERF_LAST_FRAME_US.swap(frame_completed_us, Ordering::Relaxed);
    if previous_frame_us != 0 {
        PERF_FRAME_INTERVALS.record(frame_completed_us.saturating_sub(previous_frame_us));
    }
    let input_started_us = PERF_LAST_INPUT_US.swap(0, Ordering::Relaxed);
    let input_latency_us = frame_completed_us.saturating_sub(input_started_us);
    if input_started_us != 0 {
        // Keep slow samples in the open-ended bucket; report-boundary and
        // no-damage resets prevent stale input timestamps from leaking here.
        PERF_INPUT_LATENCIES.record(input_latency_us);
    }
    true
}

fn client_index(
    clients: &[Option<ClientWindow>; shinu_userland::window::MAX_WINDOWS_PER_SESSION],
    sender: u64,
    id: u64,
) -> Option<usize> {
    clients.iter().position(|client| {
        client.is_some_and(|active| active.process_id == sender && active.id.raw() == id)
    })
}

// Returns true when this message leaves visual damage for the caller to compose
// once after the current IPC, input, and child-notification batch is drained.
fn handle_message(
    bytes: &[u8; 64],
    sender: u64,
    manager: &mut WindowManager,
    surface: &mut DesktopOutput,
    cursor: (i32, i32),
    screen_width: u32,
    screen_height: u32,
    clients: &mut [Option<ClientWindow>; shinu_userland::window::MAX_WINDOWS_PER_SESSION],
    clipboard: &mut ClipboardBroker,
    session_id: u64,
    preferred_focus_pid: u64,
    resize_composed_pending: &mut bool,
) -> bool {
    let message = unsafe { (bytes.as_ptr() as *const WindowMessage).read_unaligned() };
    if !message.header_valid() {
        return false;
    }

    if message.kind == WindowMessageKind::Create as u16 {
        if sender == 0 || message.sequence == 0 {
            return false;
        }
        if message.generation == 0 {
            let _ = shm_close(message.sequence);
            return false;
        }
        if clients
            .iter()
            .flatten()
            .any(|client| client.process_id == sender)
        {
            let _ = shm_close(message.sequence);
            return false;
        }
        let Some(slot) = clients.iter().position(Option::is_none) else {
            let _ = shm_close(message.sequence);
            return false;
        };
        let x = read_u32(&message.payload, 0) as i32;
        let y = read_u32(&message.payload, 4) as i32;
        let width = read_u32(&message.payload, 8);
        let height = read_u32(&message.payload, 12);
        let Some(pixel_count) = (width as usize).checked_mul(height as usize) else {
            let _ = shm_close(message.sequence);
            return false;
        };
        let Some(byte_count) = pixel_count.checked_mul(4) else {
            let _ = shm_close(message.sequence);
            return false;
        };
        if width == 0 || height == 0 {
            let _ = shm_close(message.sequence);
            return false;
        }
        let Some(outer_height) =
            height.checked_add(shinu_userland::window_abi::WINDOW_TITLEBAR_HEIGHT)
        else {
            let _ = shm_close(message.sequence);
            return false;
        };
        if width > screen_width || outer_height > screen_height {
            let _ = shm_close(message.sequence);
            return false;
        }
        let max_x = screen_width.saturating_sub(width).min(i32::MAX as u32) as i32;
        let max_y = screen_height
            .saturating_sub(outer_height)
            .min(i32::MAX as u32) as i32;
        let rect = WindowRect {
            x: x.clamp(0, max_x),
            y: y.clamp(0, max_y),
            width,
            height,
        };
        if rect.pixel_bytes() != Some(byte_count) {
            let _ = shm_close(message.sequence);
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
        // The terminal PID is selected before either client registers. If the
        // demo wins the startup race, leave focus empty until the preferred
        // terminal window exists instead of briefly focusing the demo. When a
        // background client registers after that, insert it below the focused
        // window so z-order remains consistent with the focus policy.
        let focus_on_create = if preferred_focus_pid != 0 {
            sender == preferred_focus_pid
        } else {
            manager.focused().is_none()
        };
        let create_result = if focus_on_create {
            manager.create_for_process(sender, rect, b"Application")
        } else {
            manager.create_for_process_background(sender, rect, b"Application")
        };
        let id = match create_result {
            Ok(id) => id,
            Err(_) => {
                let _ = shm_unmap(message.sequence);
                let _ = shm_close(message.sequence);
                return false;
            }
        };
        let focus_changed = focus_on_create && manager.focus(id).is_ok();
        clients[slot] = Some(ClientWindow {
            process_id: sender,
            id,
            shared_handle: message.sequence,
            shared_base: base,
            shared_size: mapped_size,
            buffer_generation: message.generation,
            width,
            height,
            last_sequence: 0,
            resize_pending: false,
            input_overflow: false,
            keys_down: [0; 13],
            buttons: 0,
            modifiers: 0,
            pointer_x: 0,
            pointer_y: 0,
            last_input_sequence: 0,
            pending_frame_ack: None,
            pending_clipboard_reply: None,
            pending_close_request: None,
            close_pending: false,
            title_sequence: 0,
            pending_title_sequence: 0,
            pending_title_length: 0,
            pending_title_received: 0,
            pending_title: [0; shinu_userland::window_abi::MAX_TITLE_BYTES],
        });
        if !render(manager, surface, cursor) {
            return false;
        }
        // Complete the create handshake before notifying the client about
        // focus. The client waits synchronously for its initial frame ACK;
        // an earlier Focus message would be consumed by that handshake and
        // lost before the client's normal IPC event loop starts.
        if send_ack(sender, id, 0) < 0 {
            clients[slot].as_mut().unwrap().pending_frame_ack = Some(0);
        }
        if focus_changed {
            send_focus_notifications(manager, clients, manager.focused());
        }
        #[cfg(feature = "qemu-self-test")]
        if sender != preferred_focus_pid && preferred_focus_pid != 0 {
            let _ = write_all(STDERR, b"SHINU_DESK03_DEMO_INITIAL_FOCUS_DENIED_OK\n");
        }
        #[cfg(feature = "qemu-self-test")]
        let _ = write_all(STDERR, b"SHINU_DESK03_WINDOW_READY\n");
        // Creation must present before the synchronous initial-frame ACK.
        return false;
    }

    let Some(slot) = client_index(clients, sender, message.window_id) else {
        return false;
    };
    let Some(active) = clients[slot] else {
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

    if message.kind == WindowMessageKind::FrameAckPoll as u16 {
        let close_pending = {
            let client = clients[slot].as_mut().unwrap();
            // Frame ACKs are flushed after the current IPC/input batch has
            // reached its final scene state. Do not render from an individual
            // poll while more client updates may still be queued.
            flush_pending_non_frame_replies(client);
            if client.pending_frame_ack.is_none() {
                flush_pending_client_replies(client);
            }
            if client.input_overflow && !client.close_pending {
                let mut snapshot = WindowMessage::empty(WindowMessageKind::Focus);
                snapshot.window_id = client.id.raw();
                snapshot.generation = client.id.generation() as u64;
                fill_input_snapshot(&mut snapshot, client, manager.focused() == Some(client.id));
                if ipc_send(client.process_id, message_bytes(&snapshot)) >= 0 {
                    client.input_overflow = false;
                }
            }
            client.close_pending && client.pending_frame_ack.is_none()
        };
        if close_pending {
            clients[slot] = None;
            send_focus_notifications(manager, clients, manager.focused());
            return true;
        }
        return false;
    }

    if active.close_pending {
        return false;
    }

    if message.kind == WindowMessageKind::Close as u16 {
        let Some(expected_sequence) = active.last_sequence.checked_add(1) else {
            return false;
        };
        if message.sequence != expected_sequence {
            return false;
        }
        let _ = manager.close_owned(sender, active.id);
        let _ = shm_unmap(active.shared_handle);
        let _ = shm_close(active.shared_handle);
        if let Some(reply) = active.pending_clipboard_reply {
            if let Some(handle) = reply.close_handle {
                let _ = shm_revoke(handle);
                let _ = shm_close(handle);
            }
        }
        if send_ack(sender, active.id, message.sequence) < 0 {
            if let Some(client) = clients[slot].as_mut() {
                client.shared_handle = 0;
                client.pending_clipboard_reply = None;
                client.pending_close_request = None;
                client.pending_frame_ack = Some(message.sequence);
                client.close_pending = true;
            }
        } else {
            clients[slot] = None;
        }
        send_focus_notifications(manager, clients, manager.focused());
        return true;
    }

    if message.kind == WindowMessageKind::Present as u16 {
        let Some(damage) =
            message.present_damage(active.width, active.height, active.buffer_generation)
        else {
            return false;
        };
        let pixel_count = active.width as usize * active.height as usize;
        if pixel_count
            .checked_mul(4)
            .is_none_or(|bytes| bytes as u64 > active.shared_size)
        {
            return false;
        }
        let pixels =
            unsafe { slice::from_raw_parts(active.shared_base as *const u32, pixel_count) };
        if manager
            .present_for_process(sender, active.id, message.sequence, pixels, damage)
            .is_err()
        {
            return false;
        }
        let current = clients[slot].as_mut().unwrap();
        current.last_sequence = message.sequence;
        current.pending_frame_ack = Some(message.sequence);
        // The shared pixels have been copied into the manager-owned window
        // buffer. Defer composition and ACK until the event loop drains the
        // current IPC/input batch, so multiple clients contribute one frame.
        return true;
    }

    if message.kind == WindowMessageKind::ResizeAck as u16 {
        let token = u64::from_le_bytes(message.payload[0..8].try_into().unwrap_or([0; 8]));
        let buffer_generation =
            u64::from_le_bytes(message.payload[8..16].try_into().unwrap_or([0; 8]));
        let width = read_u32(&message.payload, 16);
        let height = read_u32(&message.payload, 20);
        let Some(expected_sequence) = active.last_sequence.checked_add(1) else {
            return false;
        };
        if !active.resize_pending || message.sequence != expected_sequence {
            return false;
        }
        if token == 0 || buffer_generation <= active.buffer_generation || width == 0 || height == 0
        {
            if token != 0 {
                let _ = shm_close(token);
            }
            clients[slot].as_mut().unwrap().resize_pending = false;
            if send_ack(sender, active.id, 0) < 0 {
                clients[slot].as_mut().unwrap().pending_frame_ack = Some(0);
            }
            return false;
        }
        let Some(pixel_count) = (width as usize).checked_mul(height as usize) else {
            let _ = shm_close(token);
            let current = clients[slot].as_mut().unwrap();
            current.resize_pending = false;
            if send_ack(sender, active.id, 0) < 0 {
                current.pending_frame_ack = Some(0);
            }
            return false;
        };
        let Some(byte_count) = pixel_count.checked_mul(4) else {
            let _ = shm_close(token);
            let current = clients[slot].as_mut().unwrap();
            current.resize_pending = false;
            if send_ack(sender, active.id, 0) < 0 {
                current.pending_frame_ack = Some(0);
            }
            return false;
        };
        let mut new_base = 0u64;
        let mut new_size = 0u64;
        if shm_map(token, &mut new_base, &mut new_size) < 0
            || new_base == 0
            || new_size < byte_count as u64
        {
            let _ = shm_close(token);
            clients[slot].as_mut().unwrap().resize_pending = false;
            if send_ack(sender, active.id, 0) < 0 {
                clients[slot].as_mut().unwrap().pending_frame_ack = Some(0);
            }
            return false;
        }
        if manager
            .resize_exact(active.id, width, height, screen_width, screen_height)
            .is_err()
        {
            let _ = shm_unmap(token);
            let _ = shm_close(token);
            clients[slot].as_mut().unwrap().resize_pending = false;
            if send_ack(sender, active.id, 0) < 0 {
                clients[slot].as_mut().unwrap().pending_frame_ack = Some(0);
            }
            return false;
        }
        #[cfg(feature = "qemu-self-test")]
        if let Ok(rect) = manager.rect(active.id) {
            let _ = write_all(STDERR, b"SHINU_DESK03_RESIZE_RECT=");
            write_i32(rect.x);
            let _ = write_all(STDERR, b",");
            write_i32(rect.y);
            let _ = write_all(STDERR, b",");
            write_i32(rect.width as i32);
            let _ = write_all(STDERR, b",");
            write_i32(rect.height as i32);
            let _ = write_all(STDERR, b"\n");
        }
        let old_handle = active.shared_handle;
        let current = clients[slot].as_mut().unwrap();
        current.shared_handle = token;
        current.shared_base = new_base;
        current.shared_size = new_size;
        current.buffer_generation = buffer_generation;
        current.width = width;
        current.height = height;
        current.last_sequence = message.sequence;
        current.resize_pending = false;
        let _ = shm_unmap(old_handle);
        let _ = shm_close(old_handle);
        if send_ack(sender, active.id, message.sequence) < 0 {
            clients[slot].as_mut().unwrap().pending_frame_ack = Some(message.sequence);
        }
        *resize_composed_pending = true;
        return true;
    }

    if message.kind == WindowMessageKind::SetTitle as u16 {
        let title_length = message.payload[0] as usize;
        let offset = message.payload[1] as usize;
        if title_length == 0
            || title_length > shinu_userland::window_abi::MAX_TITLE_BYTES
            || offset >= title_length
            || offset % shinu_userland::window_abi::WINDOW_TITLE_CHUNK_BYTES != 0
            || message.sequence == 0
        {
            return false;
        }
        let chunk_length =
            (title_length - offset).min(shinu_userland::window_abi::WINDOW_TITLE_CHUNK_BYTES);
        if message.payload[2 + chunk_length..]
            .iter()
            .any(|byte| *byte != 0)
        {
            return false;
        }

        let client = clients[slot].as_mut().unwrap();
        if offset == 0 {
            if message.sequence <= client.title_sequence {
                return false;
            }
            client.pending_title.fill(0);
            client.pending_title_sequence = message.sequence;
            client.pending_title_length = title_length as u8;
            client.pending_title_received = 0;
        }
        if client.pending_title_sequence != message.sequence
            || client.pending_title_length as usize != title_length
            || client.pending_title_received as usize != offset
        {
            client.pending_title_sequence = 0;
            client.pending_title_length = 0;
            client.pending_title_received = 0;
            client.pending_title.fill(0);
            return false;
        }

        client.pending_title[offset..offset + chunk_length]
            .copy_from_slice(&message.payload[2..2 + chunk_length]);
        client.pending_title_received = (offset + chunk_length) as u8;
        if client.pending_title_received as usize == title_length {
            let title_changed = manager
                .title(active.id)
                .is_ok_and(|current| current.as_bytes() != &client.pending_title[..title_length]);
            if manager
                .set_title_for_process(sender, active.id, &client.pending_title[..title_length])
                .is_err()
            {
                client.pending_title_sequence = 0;
                client.pending_title_length = 0;
                client.pending_title_received = 0;
                client.pending_title.fill(0);
                return false;
            }
            client.title_sequence = message.sequence;
            client.pending_title_sequence = 0;
            client.pending_title_length = 0;
            client.pending_title_received = 0;
            client.pending_title.fill(0);
            return title_changed;
        }
        return false;
    }

    if message.kind == WindowMessageKind::ClipboardSet as u16 {
        #[cfg(feature = "qemu-self-test")]
        let _ = write_all(STDERR, b"SHINU_CLIPBOARD_SERVER_REQUEST_RECEIVED\n");
        let token = u64::from_le_bytes(message.payload[0..8].try_into().unwrap_or([0; 8]));
        let length = read_u32(&message.payload, 8) as usize;
        let mut generation = 0u64;
        if token != 0 && length <= TERMINAL_CLIPBOARD_MAX_BYTES {
            let mut base = 0u64;
            let mut mapped_size = 0u64;
            if shm_map(token, &mut base, &mut mapped_size) >= 0
                && base != 0
                && mapped_size >= length as u64
            {
                #[cfg(feature = "qemu-self-test")]
                let _ = write_all(STDERR, b"SHINU_CLIPBOARD_SERVER_MAP_OK\n");
                let bytes = unsafe { slice::from_raw_parts(base as *const u8, length) };
                match clipboard.set_expiring(session_id, sender, bytes, uptime_millis(), 60_000) {
                    Ok(value) => {
                        generation = value;
                        #[cfg(feature = "qemu-self-test")]
                        let _ = write_all(STDERR, b"SHINU_CLIPBOARD_SERVER_STORE_OK\n");
                    }
                    Err(_) => {
                        #[cfg(feature = "qemu-self-test")]
                        let _ = write_all(STDERR, b"SHINU_CLIPBOARD_SERVER_STORE_FAILED\n");
                    }
                }
                let _ = shm_unmap(token);
            } else {
                #[cfg(feature = "qemu-self-test")]
                let _ = write_all(STDERR, b"SHINU_CLIPBOARD_SERVER_MAP_FAILED\n");
            }
            let _ = shm_close(token);
        } else {
            #[cfg(feature = "qemu-self-test")]
            let _ = write_all(STDERR, b"SHINU_CLIPBOARD_SERVER_BAD_DESCRIPTOR\n");
        }
        let mut ack = WindowMessage::empty(WindowMessageKind::ClipboardAck);
        ack.window_id = active.id.raw();
        ack.generation = active.id.generation() as u64;
        ack.sequence = message.sequence;
        ack.payload[0..8].copy_from_slice(&generation.to_le_bytes());
        send_or_queue_client_reply(clients[slot].as_mut().unwrap(), ack, None);
        return false;
    }

    if message.kind == WindowMessageKind::ClipboardGet as u16 {
        let (generation, text) = match clipboard.get_at(session_id, uptime_millis()) {
            Ok(value) => value,
            Err(_) => (0, &[][..]),
        };
        let mut token = 0u64;
        let mut retained_handle = None;
        if !text.is_empty() {
            let handle = shm_create(text.len());
            if handle > 0 {
                let handle = handle as u64;
                let mut base = 0u64;
                let mut mapped_size = 0u64;
                if shm_map(handle, &mut base, &mut mapped_size) >= 0
                    && base != 0
                    && mapped_size >= text.len() as u64
                {
                    unsafe {
                        core::ptr::copy_nonoverlapping(text.as_ptr(), base as *mut u8, text.len());
                    }
                    let _ = shm_unmap(handle);
                    let grant = shm_grant(sender, handle, SHM_RIGHT_READ);
                    if grant > 0 {
                        token = grant as u64;
                        retained_handle = Some(handle);
                    } else {
                        let _ = shm_close(handle);
                    }
                } else {
                    let _ = shm_unmap(handle);
                    let _ = shm_close(handle);
                }
            }
        }
        let mut data = WindowMessage::empty(WindowMessageKind::ClipboardData);
        data.window_id = active.id.raw();
        data.generation = active.id.generation() as u64;
        data.sequence = message.sequence;
        data.payload[0..8].copy_from_slice(&token.to_le_bytes());
        data.payload[8..12]
            .copy_from_slice(&(if token == 0 { 0u32 } else { text.len() as u32 }).to_le_bytes());
        data.payload[12..20].copy_from_slice(&generation.to_le_bytes());
        send_or_queue_client_reply(clients[slot].as_mut().unwrap(), data, retained_handle);
        return false;
    }
    false
}

fn forward_pointer_event(
    manager: &WindowManager,
    clients: &mut [Option<ClientWindow>; shinu_userland::window::MAX_WINDOWS_PER_SESSION],
    id: WindowId,
    mut event: InputEvent,
) {
    let Ok(owner) = manager.owner(id) else {
        return;
    };
    let Ok(rect) = manager.rect(id) else {
        return;
    };
    event.pointer_x = event.pointer_x.saturating_sub(rect.x);
    event.pointer_y = event.pointer_y.saturating_sub(
        rect.y
            .saturating_add(shinu_userland::window_abi::WINDOW_TITLEBAR_HEIGHT as i32),
    );
    let Some(slot) = client_index(clients, owner, id.raw()) else {
        return;
    };
    if let Some(client) = clients[slot].as_mut() {
        send_client_input(client, event, manager.focused() == Some(id));
    }
}

fn queue_pointer_motion(
    pending: &mut Option<(WindowId, InputEvent)>,
    manager: &WindowManager,
    clients: &mut [Option<ClientWindow>; shinu_userland::window::MAX_WINDOWS_PER_SESSION],
    id: WindowId,
    mut event: InputEvent,
) {
    if let Some((pending_id, pending_event)) = pending.take() {
        if pending_id != id {
            forward_pointer_event(manager, clients, pending_id, pending_event);
        } else {
            // Preserve accumulated relative motion while retaining the final
            // absolute position, buttons, modifiers, and sequence number.
            event.delta_x = pending_event.delta_x.saturating_add(event.delta_x);
            event.delta_y = pending_event.delta_y.saturating_add(event.delta_y);
            PERF_POINTER_MOTION_COALESCED.fetch_add(1, Ordering::Relaxed);
        }
    }
    *pending = Some((id, event));
}

fn flush_pointer_motion(
    pending: &mut Option<(WindowId, InputEvent)>,
    manager: &WindowManager,
    clients: &mut [Option<ClientWindow>; shinu_userland::window::MAX_WINDOWS_PER_SESSION],
) {
    if let Some((id, event)) = pending.take() {
        forward_pointer_event(manager, clients, id, event);
    }
}

fn send_resize_request(
    clients: &mut [Option<ClientWindow>; shinu_userland::window::MAX_WINDOWS_PER_SESSION],
    id: WindowId,
    width: u32,
    height: u32,
) -> bool {
    let Some(slot) = clients
        .iter()
        .position(|client| client.is_some_and(|active| active.id == id))
    else {
        return false;
    };
    let Some(client) = clients[slot].as_mut() else {
        return false;
    };
    if client.resize_pending {
        return false;
    }
    let Some(sequence) = client.last_sequence.checked_add(1) else {
        return false;
    };
    let mut request = WindowMessage::empty(WindowMessageKind::Resize);
    request.window_id = client.id.raw();
    request.generation = client.id.generation() as u64;
    request.sequence = sequence;
    request.payload[0..4].copy_from_slice(&width.to_le_bytes());
    request.payload[4..8].copy_from_slice(&height.to_le_bytes());
    if ipc_send(client.process_id, message_bytes(&request)) >= 0 {
        client.resize_pending = true;
        true
    } else {
        false
    }
}
fn start_client(path: &[u8], name: &'static [u8], server_pid: u64) -> i64 {
    let mut pid_text = [0u8; 21];
    let mut value = server_pid;
    let mut cursor = pid_text.len() - 1;
    loop {
        cursor -= 1;
        pid_text[cursor] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    let argv = [name.as_ptr(), pid_text[cursor..].as_ptr()];
    shinu_userland::spawn(path, &argv)
}

// Removes a dead client's retained state without presenting immediately. The
// event loop folds this invalidation into its single end-of-batch composition.
fn cleanup_process(
    process_id: u64,
    clients: &mut [Option<ClientWindow>; shinu_userland::window::MAX_WINDOWS_PER_SESSION],
    manager: &mut WindowManager,
) -> bool {
    let mut changed = false;
    for slot in 0..clients.len() {
        if clients[slot].is_some_and(|client| client.process_id == process_id) {
            if let Some(client) = clients[slot].take() {
                changed = true;
                if let Some(reply) = client.pending_clipboard_reply {
                    if let Some(handle) = reply.close_handle {
                        let _ = shm_revoke(handle);
                        let _ = shm_close(handle);
                    }
                }
                let _ = manager.close_owned(process_id, client.id);
                let _ = shm_unmap(client.shared_handle);
                let _ = shm_close(client.shared_handle);
            }
        }
    }
    changed |= manager.close_process(process_id) != Ok(0);
    send_focus_notifications(manager, clients, manager.focused());
    changed
}

fn run() -> i64 {
    let info = match display_info() {
        Ok(info) => info,
        Err(error) => return error,
    };
    if info.width == 0 || info.height == 0 {
        return -19;
    }
    let input_info = match input::info() {
        Ok(info) => info,
        Err(error) => return error,
    };
    let required_capabilities = input::INPUT_CAPABILITY_KEYBOARD | input::INPUT_CAPABILITY_POINTER;
    if input_info.capabilities & required_capabilities != required_capabilities {
        return -19;
    }
    let mut surface = match DesktopOutput::create(info) {
        Ok(surface) => surface,
        Err(error) => return error,
    };
    let mut manager = WindowManager::new();
    let server_pid = shinu_userland::getpid();
    if server_pid <= 0 {
        return -5;
    }
    let mut clipboard = match ClipboardBroker::new(server_pid as u64, server_pid as u64) {
        Ok(clipboard) => clipboard,
        Err(error) => return error,
    };
    let mut cursor = (24, 24);
    if !render(&mut manager, &mut surface, cursor) {
        return -5;
    }

    let terminal_pid = start_client(b"/bin/terminal.elf", b"terminal\0", server_pid as u64);
    if terminal_pid <= 0 {
        return terminal_pid;
    }
    let demo_pid = start_client(b"/bin/demo.elf", b"demo\0", server_pid as u64);
    if demo_pid <= 0 {
        let _ = shinu_userland::terminate_child(terminal_pid as u64);
        let mut status = 0;
        let _ = wait(terminal_pid as u64, &mut status);
        return demo_pid;
    }
    let terminal_pid = terminal_pid as u64;
    let demo_pid = demo_pid as u64;
    if shinu_userland::ipc_allow(terminal_pid) < 0
        || shinu_userland::ipc_allow(demo_pid) < 0
        || input::set_focus(server_pid as u64) < 0
    {
        let _ = shinu_userland::terminate_child(terminal_pid);
        let _ = shinu_userland::terminate_child(demo_pid);
        let mut status = 0;
        let _ = wait(terminal_pid, &mut status);
        let _ = wait(demo_pid, &mut status);
        return -13;
    }

    #[cfg(feature = "qemu-self-test")]
    {
        let _ = write_all(STDERR, b"SHINU_DESK03_POINTER_BASELINE_X=");
        write_i32(input_info.pointer_x);
        let _ = write_all(STDERR, b"\nSHINU_DESK03_POINTER_BASELINE_Y=");
        write_i32(input_info.pointer_y);
        let _ = write_all(STDERR, b"\nSHINU_DESK03_SERVER_READY\n");
    }
    let mut children = [terminal_pid, demo_pid];
    let mut clients = [None; shinu_userland::window::MAX_WINDOWS_PER_SESSION];
    let mut drag: Option<(WindowId, i32, i32)> = None;
    let mut resize_drag: Option<(WindowId, i32, i32)> = None;
    let mut pointer_capture: Option<WindowId> = None;
    let mut resize_target: Option<(WindowId, u32, u32)> = None;
    let mut exit_status = 0i64;
    // Exclude startup rendering and client creation from the steady-state sample.
    PERF_RENDER_CALLS.store(0, Ordering::Relaxed);
    PERF_RENDERED_FRAMES.store(0, Ordering::Relaxed);
    PERF_NO_DAMAGE.store(0, Ordering::Relaxed);
    PERF_RENDER_US.store(0, Ordering::Relaxed);
    PERF_PRESENT_CALLS.store(0, Ordering::Relaxed);
    PERF_PRESENT_US.store(0, Ordering::Relaxed);
    PERF_PRESENT_ERRORS.store(0, Ordering::Relaxed);
    PERF_DAMAGE_PIXELS.store(0, Ordering::Relaxed);
    PERF_DAMAGE_INPUT_PIXELS.store(0, Ordering::Relaxed);
    PERF_DAMAGE_PLAN_TILES.store(0, Ordering::Relaxed);
    PERF_DAMAGE_PLAN_SKIPPED_TILES.store(0, Ordering::Relaxed);
    PERF_DAMAGE_PLAN_FULL_TILE.store(0, Ordering::Relaxed);
    PERF_DAMAGE_PLAN_REGIONS.store(0, Ordering::Relaxed);
    PERF_DAMAGE_PLAN_US.store(0, Ordering::Relaxed);
    PERF_IPC_MESSAGES.store(0, Ordering::Relaxed);
    PERF_IPC_RENDER_REQUESTS.store(0, Ordering::Relaxed);
    PERF_IPC_RENDER_BATCHES.store(0, Ordering::Relaxed);
    PERF_INPUT_EVENTS.store(0, Ordering::Relaxed);
    PERF_POINTER_MOTION_COALESCED.store(0, Ordering::Relaxed);
    PERF_WAIT_US.store(0, Ordering::Relaxed);
    PERF_ACTIVE_US.store(0, Ordering::Relaxed);
    PERF_DAMAGE_REGIONS.store(0, Ordering::Relaxed);
    PERF_DAMAGE_US.store(0, Ordering::Relaxed);
    PERF_COMPOSITOR_US.store(0, Ordering::Relaxed);
    PERF_CURSOR_US.store(0, Ordering::Relaxed);
    PERF_BULK_COPY_OPS.store(0, Ordering::Relaxed);
    PERF_BULK_COPY_PIXELS.store(0, Ordering::Relaxed);
    PERF_BULK_FILL_OPS.store(0, Ordering::Relaxed);
    PERF_BULK_FILL_PIXELS.store(0, Ordering::Relaxed);
    PERF_PRESENT_BYTES.store(0, Ordering::Relaxed);
    PERF_LAST_FRAME_US.store(0, Ordering::Relaxed);
    PERF_LAST_INPUT_US.store(0, Ordering::Relaxed);
    PERF_LOOP_COUNT.store(0, Ordering::Relaxed);
    let clock_resolution_us = if high_resolution_clock_available() {
        1
    } else {
        10_000
    };
    let mut perf_report_started = uptime_millis();
    #[cfg(feature = "qemu-self-test")]
    let mut wait_any_reported = false;

    loop {
        let loop_started = performance_counter_micros();
        let wait_started = loop_started;
        let ready = wait_any(WAIT_ANY_IPC | WAIT_ANY_INPUT | WAIT_ANY_CHILD, None);
        let wait_elapsed = performance_counter_micros().saturating_sub(wait_started);
        PERF_WAIT_US.fetch_add(wait_elapsed, Ordering::Relaxed);
        PERF_LOOP_COUNT.fetch_add(1, Ordering::Relaxed);
        if ready < 0 {
            for child in children {
                if child != 0 {
                    let _ = shinu_userland::terminate_child(child);
                    let mut status = 0;
                    let _ = wait(child, &mut status);
                    let _ = cleanup_process(child, &mut clients, &mut manager);
                }
            }
            // The kernel restores focus to the live parent when this process exits.
            return ready;
        }
        let ready = ready as u64;
        #[cfg(feature = "qemu-self-test")]
        if !wait_any_reported {
            let _ = write_all(shinu_userland::STDERR, b"SHINU_DESK03_SERVER_WAIT_ANY_OK\n");
            wait_any_reported = true;
        }

        // IPC handlers mutate retained scene state and report whether one
        // composition is needed after the complete IPC/input batch is drained.
        let mut ipc_needs_render = false;
        let mut ipc_render_batch_pending = false;
        let mut resize_composed_pending = false;
        if ready & WAIT_ANY_IPC != 0 {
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
                if received as usize == bytes.len() {
                    PERF_IPC_MESSAGES.fetch_add(1, Ordering::Relaxed);
                    let message_needs_render = handle_message(
                        &bytes,
                        sender,
                        &mut manager,
                        &mut surface,
                        cursor,
                        info.width,
                        info.height,
                        &mut clients,
                        &mut clipboard,
                        server_pid as u64,
                        terminal_pid,
                        &mut resize_composed_pending,
                    );
                    if message_needs_render {
                        PERF_IPC_RENDER_REQUESTS.fetch_add(1, Ordering::Relaxed);
                    }
                    ipc_needs_render |= message_needs_render;
                    ipc_render_batch_pending |= message_needs_render;
                }
            }
        }

        let mut input_needs_render = false;
        if ready & WAIT_ANY_INPUT != 0 {
            // Input is drained before rendering. Keep only the final drag
            // position for this batch so intermediate, never-presented window
            // positions do not accumulate a large damage corridor.
            let mut pending_drag = None;
            let mut pending_pointer_motion = None;
            loop {
                let event = match input::read_event(true) {
                    Ok(event) => event,
                    Err(-11) => break,
                    Err(-75) => {
                        // Deliver the last motion that survived before the
                        // dropped prefix, then replace client state from the
                        // authoritative snapshot. Never replay it afterwards.
                        flush_pointer_motion(&mut pending_pointer_motion, &manager, &mut clients);
                        send_focus_notifications_with_input_resync(
                            &manager,
                            &mut clients,
                            manager.focused(),
                            true,
                        );
                        break;
                    }
                    Err(error) => {
                        flush_pointer_motion(&mut pending_pointer_motion, &manager, &mut clients);
                        return error;
                    }
                };
                #[cfg(feature = "qemu-self-test")]
                if event.kind == INPUT_EVENT_KEY && event.key_code == InputKeyCode::Insert as u16 {
                    // The QEMU performance harness uses Insert as a no-render
                    // wake so event-driven one-second reports can complete
                    // without changing the scene or counting test input.
                    let _ = write_all(STDERR, b"SHINU_DESK03_PERF_WAKE\n");
                    flush_pointer_motion(&mut pending_pointer_motion, &manager, &mut clients);
                    continue;
                }
                let is_pointer_motion = event.kind == INPUT_EVENT_POINTER
                    && event.flags & (INPUT_EVENT_PRESSED | INPUT_EVENT_RELEASED) == 0;
                if !is_pointer_motion {
                    // Never move a coalesced motion across a key/button edge:
                    // clients must observe transitions in their original order.
                    flush_pointer_motion(&mut pending_pointer_motion, &manager, &mut clients);
                }
                PERF_INPUT_EVENTS.fetch_add(1, Ordering::Relaxed);
                // Measure latency from the first event in a drained batch.
                // Replacing this on every event would hide queue/batch delay
                // and systematically under-report input-to-present latency.
                let _ = PERF_LAST_INPUT_US.compare_exchange(
                    0,
                    performance_counter_micros(),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
                if event.kind == INPUT_EVENT_POINTER {
                    // Button transitions on the desktop background may not
                    // change scene state, but still provide a no-damage render
                    // opportunity so the compositor's skip path stays tested.
                    input_needs_render = true;
                    cursor = (event.pointer_x, event.pointer_y);
                    if event.flags & INPUT_EVENT_RELEASED != 0 && event.buttons == 0 {
                        if let Some(id) = pointer_capture.take() {
                            #[cfg(feature = "qemu-self-test")]
                            let _ = write_all(STDERR, b"SHINU_DESK03_POINTER_CAPTURE_RELEASE\n");
                            forward_pointer_event(&manager, &mut clients, id, event);
                        }
                        if let Some((id, width, height)) = resize_target.take() {
                            send_resize_request(&mut clients, id, width, height);
                        }
                        resize_drag = None;
                        drag = None;
                    } else if event.flags & INPUT_EVENT_PRESSED != 0
                        && event.buttons & INPUT_POINTER_BUTTON_LEFT != 0
                    {
                        if let Some(id) = manager.hit_test(event.pointer_x, event.pointer_y) {
                            if manager.focus(id).is_ok() {
                                if let Ok(rect) = manager.rect(id) {
                                    let title_bottom = rect.y.saturating_add(
                                        shinu_userland::window_abi::WINDOW_TITLEBAR_HEIGHT as i32,
                                    );
                                    let close_left =
                                        rect.x.saturating_add(rect.width as i32).saturating_sub(22);
                                    let resize_left =
                                        rect.x.saturating_add(rect.width as i32).saturating_sub(16);
                                    let resize_top = rect
                                        .y
                                        .saturating_add(
                                            shinu_userland::window_abi::WINDOW_TITLEBAR_HEIGHT
                                                as i32,
                                        )
                                        .saturating_add(rect.height as i32)
                                        .saturating_sub(16);
                                    if event.pointer_y < title_bottom
                                        && event.pointer_x >= close_left
                                    {
                                        if let Some(slot) = client_index(
                                            &clients,
                                            manager.owner(id).unwrap_or(0),
                                            id.raw(),
                                        ) {
                                            if let Some(client) = clients[slot].as_mut() {
                                                send_close_request(client);
                                            }
                                        }
                                        drag = None;
                                        resize_drag = None;
                                        pointer_capture = None;
                                    } else if event.pointer_x >= resize_left
                                        && event.pointer_y >= resize_top
                                    {
                                        resize_drag = Some((id, rect.x, rect.y));
                                        #[cfg(feature = "qemu-self-test")]
                                        let _ = write_all(
                                            STDERR,
                                            b"SHINU_DESK03_WINDOW_DRAG_STARTED\n",
                                        );
                                        drag = None;
                                        pointer_capture = None;
                                    } else if event.pointer_y < title_bottom {
                                        drag = Some((
                                            id,
                                            rect.x.saturating_sub(event.pointer_x),
                                            rect.y.saturating_sub(event.pointer_y),
                                        ));
                                        #[cfg(feature = "qemu-self-test")]
                                        let _ = write_all(
                                            STDERR,
                                            b"SHINU_DESK03_WINDOW_DRAG_STARTED\n",
                                        );
                                        resize_drag = None;
                                        pointer_capture = None;
                                    } else {
                                        pointer_capture = Some(id);
                                        #[cfg(feature = "qemu-self-test")]
                                        let _ = write_all(
                                            STDERR,
                                            b"SHINU_DESK03_POINTER_CAPTURE_START\n",
                                        );
                                        forward_pointer_event(&manager, &mut clients, id, event);
                                    }
                                }
                                input_needs_render = true;
                                send_focus_notifications(&manager, &mut clients, manager.focused());
                            }
                        }
                    } else if event.flags & INPUT_EVENT_PRESSED != 0
                        && event.buttons & INPUT_POINTER_BUTTON_RIGHT != 0
                    {
                        #[cfg(feature = "qemu-self-test")]
                        {
                            let _ = write_all(STDERR, b"SHINU_DESK03_RIGHT_BUTTON_SEEN X=");
                            write_i32(event.pointer_x);
                            let _ = write_all(STDERR, b" Y=");
                            write_i32(event.pointer_y);
                            let _ = write_all(STDERR, b"\n");
                            for client in clients.iter().flatten() {
                                if let Ok(rect) = manager.rect(client.id) {
                                    let _ = write_all(STDERR, b"SHINU_DESK03_WINDOW_RECT X=");
                                    write_i32(rect.x);
                                    let _ = write_all(STDERR, b" Y=");
                                    write_i32(rect.y);
                                    let _ = write_all(STDERR, b" W=");
                                    write_i32(rect.width as i32);
                                    let _ = write_all(STDERR, b" H=");
                                    write_i32(rect.height as i32);
                                    let _ = write_all(STDERR, b"\n");
                                }
                            }
                        }
                        if let Some(id) = manager.hit_test(event.pointer_x, event.pointer_y) {
                            #[cfg(feature = "qemu-self-test")]
                            let _ = write_all(STDERR, b"SHINU_DESK03_RIGHT_BUTTON_HIT\n");
                            if let Ok(rect) = manager.rect(id) {
                                if event.pointer_y
                                    >= rect.y.saturating_add(
                                        shinu_userland::window_abi::WINDOW_TITLEBAR_HEIGHT as i32,
                                    )
                                    && manager.focus(id).is_ok()
                                {
                                    pointer_capture = Some(id);
                                    drag = None;
                                    resize_drag = None;
                                    forward_pointer_event(&manager, &mut clients, id, event);
                                    #[cfg(feature = "qemu-self-test")]
                                    let _ =
                                        write_all(STDERR, b"SHINU_DESK03_RIGHT_BUTTON_FORWARDED\n");
                                    input_needs_render = true;
                                    send_focus_notifications(
                                        &manager,
                                        &mut clients,
                                        manager.focused(),
                                    );
                                } else {
                                    #[cfg(feature = "qemu-self-test")]
                                    let _ = write_all(
                                        STDERR,
                                        b"SHINU_DESK03_RIGHT_BUTTON_OUTSIDE_CLIENT\n",
                                    );
                                }
                            }
                        } else {
                            #[cfg(feature = "qemu-self-test")]
                            let _ = write_all(STDERR, b"SHINU_DESK03_RIGHT_BUTTON_NO_HIT\n");
                        }
                    } else if event.buttons & INPUT_POINTER_BUTTON_LEFT != 0 {
                        if let Some((id, origin_x, origin_y)) = resize_drag {
                            let max_width = info.width.saturating_sub(origin_x.max(0) as u32);
                            let max_height = info
                                .height
                                .saturating_sub(origin_y.max(0) as u32)
                                .saturating_sub(22);
                            let width = event.pointer_x.saturating_sub(origin_x).max(0) as u32;
                            let height = event
                                .pointer_y
                                .saturating_sub(origin_y)
                                .saturating_sub(
                                    shinu_userland::window_abi::WINDOW_TITLEBAR_HEIGHT as i32,
                                )
                                .max(0) as u32;
                            let width = width.clamp(
                                shinu_userland::window_abi::MIN_WINDOW_WIDTH,
                                max_width.max(shinu_userland::window_abi::MIN_WINDOW_WIDTH),
                            );
                            let height = height.clamp(
                                shinu_userland::window_abi::MIN_WINDOW_HEIGHT,
                                max_height.max(shinu_userland::window_abi::MIN_WINDOW_HEIGHT),
                            );
                            if resize_target.replace((id, width, height)).is_some() {
                                PERF_POINTER_MOTION_COALESCED.fetch_add(1, Ordering::Relaxed);
                            }
                        } else if let Some((id, offset_x, offset_y)) = drag {
                            if pending_drag
                                .replace((
                                    id,
                                    event.pointer_x.saturating_add(offset_x),
                                    event.pointer_y.saturating_add(offset_y),
                                ))
                                .is_some()
                            {
                                PERF_POINTER_MOTION_COALESCED.fetch_add(1, Ordering::Relaxed);
                            }
                        } else if let Some(id) = pointer_capture {
                            queue_pointer_motion(
                                &mut pending_pointer_motion,
                                &manager,
                                &mut clients,
                                id,
                                event,
                            );
                        } else {
                            flush_pointer_motion(
                                &mut pending_pointer_motion,
                                &manager,
                                &mut clients,
                            );
                        }
                        input_needs_render = true;
                    } else if drag.is_some() || resize_drag.is_some() {
                        // A server-side move/resize capture remains active until
                        // every button held during the interaction is released.
                    } else {
                        let target = pointer_capture
                            .or_else(|| manager.hit_test(event.pointer_x, event.pointer_y));
                        if let Some(id) = target {
                            queue_pointer_motion(
                                &mut pending_pointer_motion,
                                &manager,
                                &mut clients,
                                id,
                                event,
                            );
                        } else {
                            flush_pointer_motion(
                                &mut pending_pointer_motion,
                                &manager,
                                &mut clients,
                            );
                        }
                        input_needs_render = true;
                    }
                } else if event.kind == INPUT_EVENT_KEY {
                    if event.flags & INPUT_EVENT_PRESSED != 0
                        && event.modifiers & INPUT_MODIFIER_ALT != 0
                        && event.key_code == InputKeyCode::F4 as u16
                    {
                        if let Some(id) = manager.focused() {
                            if let Ok(owner) = manager.owner(id) {
                                if let Some(slot) = client_index(&clients, owner, id.raw()) {
                                    if let Some(client) = clients[slot].as_mut() {
                                        send_close_request(client);
                                        #[cfg(feature = "qemu-self-test")]
                                        let _ =
                                            write_all(STDERR, b"SHINU_DESK03_ALT_F4_CLOSE_OK\n");
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    if event.flags & INPUT_EVENT_PRESSED != 0
                        && event.modifiers & INPUT_MODIFIER_ALT != 0
                        && event.modifiers & shinu_userland::input::INPUT_MODIFIER_SHIFT != 0
                        && matches!(
                            event.key_code,
                            code if code == InputKeyCode::Left as u16
                                || code == InputKeyCode::Right as u16
                                || code == InputKeyCode::Up as u16
                                || code == InputKeyCode::Down as u16
                        )
                    {
                        #[cfg(feature = "qemu-self-test")]
                        let _ = write_all(STDERR, b"SHINU_DESK03_RESIZE_SHORTCUT_RECEIVED\n");
                        if let Some(id) = manager.focused() {
                            if let Ok(rect) = manager.rect(id) {
                                let width = match event.key_code {
                                    code if code == InputKeyCode::Left as u16 => {
                                        rect.width.saturating_sub(32)
                                    }
                                    code if code == InputKeyCode::Right as u16 => {
                                        rect.width.saturating_add(32)
                                    }
                                    _ => rect.width,
                                };
                                let height = match event.key_code {
                                    code if code == InputKeyCode::Up as u16 => {
                                        rect.height.saturating_sub(32)
                                    }
                                    code if code == InputKeyCode::Down as u16 => {
                                        rect.height.saturating_add(32)
                                    }
                                    _ => rect.height,
                                };
                                let max_width = info.width.saturating_sub(rect.x.max(0) as u32);
                                let max_height = info
                                    .height
                                    .saturating_sub(rect.y.max(0) as u32)
                                    .saturating_sub(
                                        shinu_userland::window_abi::WINDOW_TITLEBAR_HEIGHT,
                                    );
                                let _request_sent = send_resize_request(
                                    &mut clients,
                                    id,
                                    width.clamp(
                                        shinu_userland::window_abi::MIN_WINDOW_WIDTH,
                                        max_width.max(shinu_userland::window_abi::MIN_WINDOW_WIDTH),
                                    ),
                                    height.clamp(
                                        shinu_userland::window_abi::MIN_WINDOW_HEIGHT,
                                        max_height
                                            .max(shinu_userland::window_abi::MIN_WINDOW_HEIGHT),
                                    ),
                                );
                                #[cfg(feature = "qemu-self-test")]
                                {
                                    let marker: &[u8] = if _request_sent {
                                        b"SHINU_DESK03_RESIZE_REQUEST_SENT\n"
                                    } else {
                                        b"SHINU_DESK03_RESIZE_REQUEST_FAILED\n"
                                    };
                                    let _ = write_all(STDERR, marker);
                                }
                            }
                        }
                        continue;
                    }
                    #[cfg(feature = "qemu-self-test")]
                    if event.flags & INPUT_EVENT_PRESSED != 0
                        && event.key_code == InputKeyCode::Tab as u16
                    {
                        let _ = write_all(STDERR, b"SHINU_DESK03_TAB_KEY_RECEIVED\n");
                    }
                    if event.flags & INPUT_EVENT_PRESSED != 0
                        && event.modifiers & INPUT_MODIFIER_ALT != 0
                        && event.key_code == InputKeyCode::Tab as u16
                    {
                        let _ = manager.cycle_focus();
                        input_needs_render = true;
                        send_focus_notifications(&manager, &mut clients, manager.focused());
                        #[cfg(feature = "qemu-self-test")]
                        if manager.focused().and_then(|id| manager.owner(id).ok()) == Some(demo_pid)
                        {
                            let _ = write_all(STDERR, b"SHINU_DESK03_DEMO_FOCUS_SELECTED\n");
                        }
                        #[cfg(feature = "qemu-self-test")]
                        if let Some(id) = manager
                            .focused()
                            .filter(|id| manager.owner(*id).ok() == Some(demo_pid))
                        {
                            if let Some(slot) = client_index(&clients, demo_pid, id.raw()) {
                                let marker =
                                    if clients[slot].is_some_and(|client| client.input_overflow) {
                                        b"SHINU_DESK03_DEMO_FOCUS_SNAPSHOT_FAILED\n" as &[u8]
                                    } else {
                                        b"SHINU_DESK03_DEMO_FOCUS_SNAPSHOT_SENT\n" as &[u8]
                                    };
                                let _ = write_all(STDERR, marker);
                            }
                        }
                        continue;
                    }
                    if let Some(id) = manager.focused() {
                        if let Ok(owner) = manager.owner(id) {
                            if let Some(slot) = client_index(&clients, owner, id.raw()) {
                                if let Some(client) = clients[slot].as_mut() {
                                    send_client_input(client, event, true);
                                }
                            }
                        }
                    }
                }
            }
            flush_pointer_motion(&mut pending_pointer_motion, &manager, &mut clients);
            if let Some((id, x, y)) = pending_drag {
                if manager
                    .move_clamped(id, x, y, info.width, info.height)
                    .is_ok()
                {
                    #[cfg(feature = "qemu-self-test")]
                    if let Ok(rect) = manager.rect(id) {
                        let _ = write_all(STDERR, b"SHINU_DESK03_WINDOW_DRAG_MOVED X=");
                        write_i32(rect.x);
                        let _ = write_all(STDERR, b" Y=");
                        write_i32(rect.y);
                        let _ = write_all(STDERR, b"\n");
                    }
                }
            }
        }

        if ready & WAIT_ANY_CHILD != 0 {
            for child in &mut children {
                if *child == 0 {
                    continue;
                }
                let mut status = 0i64;
                let result = wait_nonblocking(*child, &mut status);
                if result == 0 {
                    if status != 0 {
                        exit_status = status;
                    }
                    ipc_needs_render |= cleanup_process(*child, &mut clients, &mut manager);
                    #[cfg(feature = "qemu-self-test")]
                    {
                        let _ = write_all(STDERR, b"SHINU_DESK03_CLIENT_EXITED\n");
                        if *child == terminal_pid {
                            let _ = write_all(STDERR, b"SHINU_DESK03_TERMINAL_EXITED\n");
                        }
                    }
                    *child = 0;
                } else if result != -11 {
                    ipc_needs_render |= cleanup_process(*child, &mut clients, &mut manager);
                    *child = 0;
                }
            }
            if children.iter().all(|child| *child == 0) {
                // Leave focus owned by this process until kernel teardown restores
                // it to the live parent; clearing it here would strand the shell.
                #[cfg(feature = "qemu-self-test")]
                let _ = write_all(STDERR, b"SHINU_DESK03_SESSION_EXIT_OK\n");
                return exit_status;
            }
        }
        if input_needs_render || ipc_needs_render {
            if ipc_render_batch_pending {
                PERF_IPC_RENDER_BATCHES.fetch_add(1, Ordering::Relaxed);
            }
            if has_pending_visual_work(&manager, &surface, cursor) {
                let rendered = render(&mut manager, &mut surface, cursor);
                #[cfg(not(feature = "qemu-self-test"))]
                let _ = rendered;
                #[cfg(feature = "qemu-self-test")]
                if rendered && resize_composed_pending {
                    // Emit only after the batch's final resized frame reached the
                    // display surface, even when client/input updates joined it.
                    let _ = write_all(STDERR, b"SHINU_DESK03_RESIZE_COMPOSED\n");
                }
            } else {
                // Keep the no-damage accounting and latency-boundary semantics
                // without entering the render planner or compositor.
                PERF_NO_DAMAGE.fetch_add(1, Ordering::Relaxed);
                PERF_LAST_INPUT_US.store(0, Ordering::Relaxed);
            }
        }
        flush_pending_frame_acks(&mut manager, &mut surface, cursor, &mut clients);
        let loop_finished_us = performance_counter_micros();
        PERF_ACTIVE_US.fetch_add(
            loop_finished_us
                .saturating_sub(loop_started)
                .saturating_sub(wait_elapsed),
            Ordering::Relaxed,
        );
        let loop_finished = uptime_millis();
        if loop_finished.saturating_sub(perf_report_started) >= 1_000 {
            let interval_ms = loop_finished.saturating_sub(perf_report_started);
            let frames = PERF_RENDERED_FRAMES.swap(0, Ordering::Relaxed);
            let render_calls = PERF_RENDER_CALLS.swap(0, Ordering::Relaxed);
            let no_damage = PERF_NO_DAMAGE.swap(0, Ordering::Relaxed);
            let render_us = PERF_RENDER_US.swap(0, Ordering::Relaxed);
            let present_calls = PERF_PRESENT_CALLS.swap(0, Ordering::Relaxed);
            let present_us = PERF_PRESENT_US.swap(0, Ordering::Relaxed);
            let present_errors = PERF_PRESENT_ERRORS.swap(0, Ordering::Relaxed);
            let damage_pixels = PERF_DAMAGE_PIXELS.swap(0, Ordering::Relaxed);
            let damage_input_pixels = PERF_DAMAGE_INPUT_PIXELS.swap(0, Ordering::Relaxed);
            let ipc_messages = PERF_IPC_MESSAGES.swap(0, Ordering::Relaxed);
            let ipc_render_requests = PERF_IPC_RENDER_REQUESTS.swap(0, Ordering::Relaxed);
            let ipc_render_batches = PERF_IPC_RENDER_BATCHES.swap(0, Ordering::Relaxed);
            let input_events = PERF_INPUT_EVENTS.swap(0, Ordering::Relaxed);
            let pointer_motion_coalesced = PERF_POINTER_MOTION_COALESCED.swap(0, Ordering::Relaxed);
            let wait_us = PERF_WAIT_US.swap(0, Ordering::Relaxed);
            let active_us = PERF_ACTIVE_US.swap(0, Ordering::Relaxed);
            let damage_regions = PERF_DAMAGE_REGIONS.swap(0, Ordering::Relaxed);
            let damage_input_regions = PERF_DAMAGE_INPUT_REGIONS.swap(0, Ordering::Relaxed);
            let damage_overflows = PERF_DAMAGE_OVERFLOWS.swap(0, Ordering::Relaxed);
            let damage_plan_tiles = PERF_DAMAGE_PLAN_TILES.swap(0, Ordering::Relaxed);
            let damage_plan_skipped_tiles =
                PERF_DAMAGE_PLAN_SKIPPED_TILES.swap(0, Ordering::Relaxed);
            let damage_plan_full_tile = PERF_DAMAGE_PLAN_FULL_TILE.swap(0, Ordering::Relaxed);
            let damage_plan_regions = PERF_DAMAGE_PLAN_REGIONS.swap(0, Ordering::Relaxed);
            let damage_plan_us = PERF_DAMAGE_PLAN_US.swap(0, Ordering::Relaxed);
            let damage_plan_min_us = PERF_DAMAGE_PLAN_MIN_US.swap(u64::MAX, Ordering::Relaxed);
            let damage_plan_max_us = PERF_DAMAGE_PLAN_MAX_US.swap(0, Ordering::Relaxed);
            let damage_plan_min_us = if damage_plan_tiles == 0 {
                0
            } else {
                damage_plan_min_us
            };
            let damage_us = PERF_DAMAGE_US.swap(0, Ordering::Relaxed);
            let plan_us = PERF_PLAN_US.swap(0, Ordering::Relaxed);
            let plan_rebuild_us = PERF_PLAN_REBUILD_US.swap(0, Ordering::Relaxed);
            let plan_rebuilds = PERF_PLAN_REBUILDS.swap(0, Ordering::Relaxed);
            let compositor_us = PERF_COMPOSITOR_US.swap(0, Ordering::Relaxed);
            let cursor_us = PERF_CURSOR_US.swap(0, Ordering::Relaxed);
            let compositor_windows_examined =
                PERF_COMPOSITOR_WINDOWS_EXAMINED.swap(0, Ordering::Relaxed);
            let compositor_damage_candidates =
                PERF_COMPOSITOR_DAMAGE_CANDIDATES.swap(0, Ordering::Relaxed);
            let compositor_occluded_candidates =
                PERF_COMPOSITOR_OCCLUDED_CANDIDATES.swap(0, Ordering::Relaxed);
            let compositor_visible_fragments =
                PERF_COMPOSITOR_VISIBLE_FRAGMENTS_TESTED.swap(0, Ordering::Relaxed);
            let compositor_copied_pixels = PERF_COMPOSITOR_COPIED_PIXELS.swap(0, Ordering::Relaxed);
            let compositor_text_glyphs = PERF_COMPOSITOR_TEXT_GLYPHS.swap(0, Ordering::Relaxed);
            let compositor_text_pixels = PERF_COMPOSITOR_TEXT_PIXELS.swap(0, Ordering::Relaxed);
            let compositor_text_us = PERF_COMPOSITOR_TEXT_US.swap(0, Ordering::Relaxed);
            let compositor_text_calls = PERF_COMPOSITOR_TEXT_CALLS.swap(0, Ordering::Relaxed);
            let bulk_copy_ops = PERF_BULK_COPY_OPS.swap(0, Ordering::Relaxed);
            let bulk_copy_pixels = PERF_BULK_COPY_PIXELS.swap(0, Ordering::Relaxed);
            let bulk_fill_ops = PERF_BULK_FILL_OPS.swap(0, Ordering::Relaxed);
            let bulk_fill_pixels = PERF_BULK_FILL_PIXELS.swap(0, Ordering::Relaxed);
            let line_ops = PERF_LINE_OPS.swap(0, Ordering::Relaxed);
            let line_pixels = PERF_LINE_PIXELS.swap(0, Ordering::Relaxed);
            let present_bytes = PERF_PRESENT_BYTES.swap(0, Ordering::Relaxed);
            let (frame_interval_buckets, frame_samples) = PERF_FRAME_INTERVALS.take_counts();
            let (render_duration_buckets, render_samples) = PERF_FRAME_LATENCIES.take_counts();
            let (input_latency_buckets, input_samples) = PERF_INPUT_LATENCIES.take_counts();
            // A frame interval must not bridge report/workload boundaries.
            // Likewise, an input event not presented in this interval must not
            // be attributed to an unrelated frame in the next interval.
            PERF_LAST_FRAME_US.store(0, Ordering::Relaxed);
            PERF_LAST_INPUT_US.store(0, Ordering::Relaxed);
            let (frame_p50_bucket_us, frame_p50_over_1s) =
                PerfHistogram::percentile_bucket(&frame_interval_buckets, frame_samples, 50);
            let (frame_p95_bucket_us, frame_p95_over_1s) =
                PerfHistogram::percentile_bucket(&frame_interval_buckets, frame_samples, 95);
            let (render_p50_bucket_us, render_p50_over_1s) =
                PerfHistogram::percentile_bucket(&render_duration_buckets, render_samples, 50);
            let (render_p95_bucket_us, render_p95_over_1s) =
                PerfHistogram::percentile_bucket(&render_duration_buckets, render_samples, 95);
            let (input_p50_bucket_us, input_p50_over_1s) =
                PerfHistogram::percentile_bucket(&input_latency_buckets, input_samples, 50);
            let (input_p95_bucket_us, input_p95_over_1s) =
                PerfHistogram::percentile_bucket(&input_latency_buckets, input_samples, 95);
            let loops = PERF_LOOP_COUNT.swap(0, Ordering::Relaxed);
            let fps_milli = frames.saturating_mul(1_000_000) / interval_ms.max(1);
            let kernel_perf = display_perf_counters().unwrap_or_default();
            let kernel_perf_available = (kernel_perf.flags
                & shinu_userland::display_abi::DISPLAY_PERF_COUNTERS_CLOCK_VALID)
                != 0;
            let mut report = PerfReport::new();
            let mut line = PerfLine::new();
            line.push(b"SHINU_PERF interval_ms=");
            line.push_u64(interval_ms);
            line.push(b" fps_milli=");
            line.push_u64(fps_milli);
            line.push(b" frames=");
            line.push_u64(frames);
            line.push(b" render_calls=");
            line.push_u64(render_calls);
            line.push(b" no_damage=");
            line.push_u64(no_damage);
            line.push(b" render_us=");
            line.push_u64(render_us);
            line.push(b" damage_us=");
            line.push_u64(damage_us);
            line.push(b" plan_us=");
            line.push_u64(plan_us);
            line.push(b" plan_rebuild_us=");
            line.push_u64(plan_rebuild_us);
            line.push(b" plan_rebuilds=");
            line.push_u64(plan_rebuilds);
            line.push(b" compose_us=");
            line.push_u64(
                render_us
                    .saturating_sub(present_us)
                    .saturating_sub(damage_us)
                    .saturating_sub(plan_us),
            );
            line.push(b" compositor_us=");
            line.push_u64(compositor_us);
            line.push(b" cursor_us=");
            line.push_u64(cursor_us);
            line.push(b" bulk_copy_ops=");
            line.push_u64(bulk_copy_ops);
            line.push(b" bulk_copy_pixels=");
            line.push_u64(bulk_copy_pixels);
            line.push(b" bulk_fill_ops=");
            line.push_u64(bulk_fill_ops);
            line.push(b" bulk_fill_pixels=");
            line.push_u64(bulk_fill_pixels);
            line.push(b" present_calls=");
            line.push_u64(present_calls);
            line.push(b" present_us=");
            line.push_u64(present_us);
            line.push(b" present_errors=");
            line.push_u64(present_errors);
            report.push_line(line);

            let mut line = PerfLine::new();
            line.push(b"SHINU_PERF_DAMAGE regions=");
            line.push_u64(damage_regions);
            line.push(b" input_regions=");
            line.push_u64(damage_input_regions);
            line.push(b" overflow_fallbacks=");
            line.push_u64(damage_overflows);
            line.push(b" planner_tiles=");
            line.push_u64(damage_plan_tiles);
            line.push(b" planner_skipped_tiles=");
            line.push_u64(damage_plan_skipped_tiles);
            line.push(b" planner_full_tile=");
            line.push_u64(damage_plan_full_tile);
            line.push(b" planner_regions=");
            line.push_u64(damage_plan_regions);
            line.push(b" planner_us=");
            line.push_u64(damage_plan_us);
            line.push(b" planner_min_us=");
            line.push_u64(damage_plan_min_us);
            line.push(b" planner_max_us=");
            line.push_u64(damage_plan_max_us);
            line.push(b" input_pixels_known=");
            line.push_u64(damage_input_pixels);
            line.push(b" pixels=");
            line.push_u64(damage_pixels);
            line.push(b" present_bytes=");
            line.push_u64(present_bytes);
            report.push_line(line);

            let mut line = PerfLine::new();
            line.push(b"SHINU_PERF_LOOP ipc=");
            line.push_u64(ipc_messages);
            line.push(b" ipc_render_requests=");
            line.push_u64(ipc_render_requests);
            line.push(b" ipc_render_batches=");
            line.push_u64(ipc_render_batches);
            line.push(b" input=");
            line.push_u64(input_events);
            line.push(b" pointer_motion_coalesced=");
            line.push_u64(pointer_motion_coalesced);
            line.push(b" wait_us=");
            line.push_u64(wait_us);
            line.push(b" active_us=");
            line.push_u64(active_us);
            line.push(b" loops=");
            line.push_u64(loops);
            report.push_line(line);

            let mut line = PerfLine::new();
            line.push(b"SHINU_PERF_LATENCY clock_resolution_us=");
            line.push_u64(clock_resolution_us);
            line.push(b" frame_interval_samples=");
            line.push_u64(frame_samples);
            line.push(b" frame_interval_p50_bucket_us=");
            line.push_u64(frame_p50_bucket_us);
            line.push(b" frame_interval_p50_over_1s=");
            line.push_u64(frame_p50_over_1s as u64);
            line.push(b" frame_interval_p95_bucket_us=");
            line.push_u64(frame_p95_bucket_us);
            line.push(b" frame_interval_p95_over_1s=");
            line.push_u64(frame_p95_over_1s as u64);
            line.push(b" render_samples=");
            line.push_u64(render_samples);
            line.push(b" render_p50_bucket_us=");
            line.push_u64(render_p50_bucket_us);
            line.push(b" render_p50_over_1s=");
            line.push_u64(render_p50_over_1s as u64);
            line.push(b" render_p95_bucket_us=");
            line.push_u64(render_p95_bucket_us);
            line.push(b" render_p95_over_1s=");
            line.push_u64(render_p95_over_1s as u64);
            report.push_line(line);

            let mut line = PerfLine::new();
            line.push(b"SHINU_PERF_INPUT_LATENCY input_to_present_samples=");
            line.push_u64(input_samples);
            line.push(b" p50_bucket_us=");
            line.push_u64(input_p50_bucket_us);
            line.push(b" p50_over_1s=");
            line.push_u64(input_p50_over_1s as u64);
            line.push(b" p95_bucket_us=");
            line.push_u64(input_p95_bucket_us);
            line.push(b" p95_over_1s=");
            line.push_u64(input_p95_over_1s as u64);
            report.push_line(line);

            let mut line = PerfLine::new();
            line.push(b"SHINU_PERF_HIST ");
            for (index, count) in frame_interval_buckets.iter().enumerate() {
                line.push(b" fi");
                line.push_u64(index as u64);
                line.push(b"=");
                line.push_u64(*count);
            }
            report.push_line(line);

            let mut line = PerfLine::new();
            line.push(b"SHINU_PERF_HIST ");
            for (index, count) in render_duration_buckets.iter().enumerate() {
                line.push(b" rd");
                line.push_u64(index as u64);
                line.push(b"=");
                line.push_u64(*count);
            }
            report.push_line(line);

            let mut line = PerfLine::new();
            line.push(b"SHINU_PERF_HIST ");
            for (index, count) in input_latency_buckets.iter().enumerate() {
                line.push(b" il");
                line.push_u64(index as u64);
                line.push(b"=");
                line.push_u64(*count);
            }
            report.push_line(line);

            let mut line = PerfLine::new();
            line.push(b"SHINU_PERF_PRESENTATION scope=sync_syscall_kernel_copy_output");
            line.push(b" kernel_components=validation,copy,composition,scanout_write");
            line.push(b" scanout_completion=not_separately_observable");
            report.push_line(line);

            let mut line = PerfLine::new();
            line.push(b"SHINU_PERF_KERNEL available=");
            line.push_u64(kernel_perf_available as u64);
            line.push(b" validation_us=");
            line.push_u64(kernel_perf.validation_ns / 1_000);
            line.push(b" surface_copy_us=");
            line.push_u64(kernel_perf.surface_copy_ns / 1_000);
            line.push(b" composition_us=");
            line.push_u64(kernel_perf.composition_ns / 1_000);
            line.push(b" scanout_write_us=");
            line.push_u64(kernel_perf.scanout_write_ns / 1_000);
            report.push_line(line);

            let mut line = PerfLine::new();
            line.push(b"SHINU_PERF_COMPOSITOR window_us=");
            line.push_u64(compositor_us);
            line.push(b" cursor_us=");
            line.push_u64(cursor_us);
            line.push(b" windows_examined=");
            line.push_u64(compositor_windows_examined);
            line.push(b" damage_candidates=");
            line.push_u64(compositor_damage_candidates);
            line.push(b" occluded_candidates=");
            line.push_u64(compositor_occluded_candidates);
            line.push(b" visible_fragments_tested=");
            line.push_u64(compositor_visible_fragments);
            line.push(b" copied_pixels=");
            line.push_u64(compositor_copied_pixels);
            line.push(b" text_glyphs=");
            line.push_u64(compositor_text_glyphs);
            line.push(b" text_pixels=");
            line.push_u64(compositor_text_pixels);
            line.push(b" text_render_us=");
            line.push_u64(compositor_text_us);
            line.push(b" text_render_calls=");
            line.push_u64(compositor_text_calls);
            line.push(b" line_ops=");
            line.push_u64(line_ops);
            line.push(b" line_pixels=");
            line.push_u64(line_pixels);
            report.push_line(line);
            report.flush();
            // The diagnostic write is outside the next measurement interval.
            perf_report_started = uptime_millis();
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn shinu_main(_argc: usize, _argv: *const *const u8) -> i64 {
    run()
}
