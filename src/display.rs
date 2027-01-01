use alloc::vec::Vec;
use core::{cell::UnsafeCell, ptr};

#[cfg(all(target_os = "none", feature = "qemu-perf-counter"))]
use core::sync::atomic::{AtomicU64, Ordering};

use crate::{
    graphics::{FramebufferInfo, Graphics, MAX_DAMAGE_REGIONS, Rect, Surface, VideoError},
    scheduler::ProcessId,
};

#[path = "../abi/display.rs"]
mod abi;

use abi::{
    DISPLAY_ABI_VERSION, DISPLAY_PIXEL_FORMAT_XRGB8888, MAX_COMMITTED_BYTES_SYSTEM,
    MAX_PROCESS_BYTES, MAX_SURFACE_BYTES, MAX_SURFACES_PER_PROCESS, MAX_SURFACES_SYSTEM,
};

const _: () = assert!(abi::MAX_DAMAGE_RECTS == crate::graphics::MAX_DAMAGE_REGIONS);
pub(crate) use abi::{DisplayInfo, DisplayPerfCounters, SurfacePresentRequest};

#[cfg(all(target_os = "none", feature = "qemu-perf-counter"))]
static PERF_VALIDATION_NS: AtomicU64 = AtomicU64::new(0);
#[cfg(all(target_os = "none", feature = "qemu-perf-counter"))]
static PERF_SURFACE_COPY_NS: AtomicU64 = AtomicU64::new(0);
#[cfg(all(target_os = "none", feature = "qemu-perf-counter"))]
static PERF_COMPOSITION_NS: AtomicU64 = AtomicU64::new(0);
#[cfg(all(target_os = "none", feature = "qemu-perf-counter"))]
static PERF_SCANOUT_WRITE_NS: AtomicU64 = AtomicU64::new(0);
#[cfg(all(target_os = "none", feature = "qemu-perf-counter"))]
static PERF_VALIDATION_REPORTED_NS: AtomicU64 = AtomicU64::new(0);
#[cfg(all(target_os = "none", feature = "qemu-perf-counter"))]
static PERF_SURFACE_COPY_REPORTED_NS: AtomicU64 = AtomicU64::new(0);
#[cfg(all(target_os = "none", feature = "qemu-perf-counter"))]
static PERF_COMPOSITION_REPORTED_NS: AtomicU64 = AtomicU64::new(0);
#[cfg(all(target_os = "none", feature = "qemu-perf-counter"))]
static PERF_SCANOUT_WRITE_REPORTED_NS: AtomicU64 = AtomicU64::new(0);

#[cfg(all(target_os = "none", feature = "qemu-perf-counter"))]
fn take_elapsed_ns(total: &AtomicU64, reported: &AtomicU64) -> u64 {
    let current = total.load(Ordering::Relaxed);
    current.saturating_sub(reported.swap(current, Ordering::Relaxed))
}

#[cfg(all(target_os = "none", feature = "qemu-perf-counter"))]
fn record_elapsed_ns(target: &AtomicU64, start: Option<u64>, end: Option<u64>) {
    if let (Some(start), Some(end)) = (start, end) {
        target.fetch_add(end.saturating_sub(start), Ordering::Relaxed);
    }
}

#[cfg(all(target_os = "none", feature = "qemu-perf-counter"))]
pub(crate) fn record_scanout_elapsed_ns(elapsed_ns: u64) {
    PERF_SCANOUT_WRITE_NS.fetch_add(elapsed_ns, Ordering::Relaxed);
}

pub(crate) fn take_perf_counters() -> DisplayPerfCounters {
    #[cfg(all(target_os = "none", feature = "qemu-perf-counter"))]
    {
        let flags = if crate::clock::performance_counter_available() {
            abi::DISPLAY_PERF_COUNTERS_CLOCK_VALID
        } else {
            0
        };
        return DisplayPerfCounters {
            version: abi::DISPLAY_PERF_COUNTERS_VERSION,
            size: core::mem::size_of::<DisplayPerfCounters>() as u32,
            flags,
            validation_ns: take_elapsed_ns(&PERF_VALIDATION_NS, &PERF_VALIDATION_REPORTED_NS),
            surface_copy_ns: take_elapsed_ns(&PERF_SURFACE_COPY_NS, &PERF_SURFACE_COPY_REPORTED_NS),
            composition_ns: take_elapsed_ns(&PERF_COMPOSITION_NS, &PERF_COMPOSITION_REPORTED_NS),
            scanout_write_ns: take_elapsed_ns(
                &PERF_SCANOUT_WRITE_NS,
                &PERF_SCANOUT_WRITE_REPORTED_NS,
            ),
        };
    }
    #[cfg(not(all(target_os = "none", feature = "qemu-perf-counter")))]
    {
        DisplayPerfCounters {
            version: abi::DISPLAY_PERF_COUNTERS_VERSION,
            size: core::mem::size_of::<DisplayPerfCounters>() as u32,
            ..DisplayPerfCounters::default()
        }
    }
}

pub(crate) fn present_request_header_valid(request: &SurfacePresentRequest) -> bool {
    request.version == DISPLAY_ABI_VERSION
        && request.size as usize == core::mem::size_of::<SurfacePresentRequest>()
}

/// Copies untrusted XRGB8888 bytes into kernel-owned pixels while clearing
/// the unused high byte in the same pass.
///
/// # Safety
/// `source` must reference at least `destination.len() * 4` readable bytes
/// for the duration of the copy. The source and destination ranges must not
/// overlap. The source may be unaligned; destination is an aligned `u32` slice.
unsafe fn copy_normalized_xrgb_pixels(source: *const u8, destination: &mut [u32]) {
    for (index, pixel) in destination.iter_mut().enumerate() {
        let offset = index * core::mem::size_of::<u32>();
        // SAFETY: the caller validates the complete user range before entering
        // this helper; read_unaligned supports arbitrary user-buffer alignment.
        let source_pixel = unsafe { ptr::read_unaligned(source.add(offset).cast::<u32>()) };
        *pixel = source_pixel & 0x00FF_FFFF;
    }
}

const SURFACE_COUNT: usize = MAX_SURFACES_SYSTEM as usize;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DisplayError {
    Unavailable,
    InvalidArgument,
    InvalidHandle,
    PermissionDenied,
    BadAddress,
    NoMemory,
    NoSpace,
    TokenExhausted,
}

struct SurfaceEntry {
    active: bool,
    quarantined: bool,
    generation: u32,
    owner: Option<ProcessId>,
    x: i32,
    y: i32,
    width: usize,
    height: usize,
    sequence: u64,
    pixels: Vec<u32>,
}

impl SurfaceEntry {
    fn empty() -> Self {
        Self {
            active: false,
            quarantined: false,
            generation: 1,
            owner: None,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            sequence: 0,
            pixels: Vec::new(),
        }
    }
}

#[derive(Clone, Copy)]
struct ScreenRect {
    left: usize,
    top: usize,
    right: usize,
    bottom: usize,
}

/// Output devices own the final write to physical scanout.
trait ScanoutBackend {
    fn width(&self) -> usize;
    fn height(&self) -> usize;
    fn put_xrgb_pixel(&mut self, x: usize, y: usize, pixel: u32);

    /// Writes one clipped XRGB8888 row. Backends may use a bulk row path;
    /// the default preserves the pixel-wise fallback for simple test outputs.
    fn write_xrgb_row(&mut self, x: usize, y: usize, pixels: &[u32]) {
        for (offset, &pixel) in pixels.iter().enumerate() {
            self.put_xrgb_pixel(x + offset, y, pixel);
        }
    }
    fn write_xrgb_region(
        &mut self,
        x: usize,
        y: usize,
        pixels: &[u32],
        source_width: usize,
        source_x: usize,
        source_y: usize,
        width: usize,
        height: usize,
    ) {
        for row in 0..height {
            let source_start = (source_y + row) * source_width + source_x;
            self.write_xrgb_row(x, y + row, &pixels[source_start..source_start + width]);
        }
    }

    fn present(&mut self, measure_scanout: bool);
    fn shutdown(&mut self) {}
}

/// Selected physical output. Future output paths are added here without
/// changing the rendering or application-facing surface contracts.
enum OutputBackend {
    Gop(Graphics),
}

impl ScanoutBackend for OutputBackend {
    fn width(&self) -> usize {
        match self {
            Self::Gop(output) => output.width(),
        }
    }
    fn height(&self) -> usize {
        match self {
            Self::Gop(output) => output.height(),
        }
    }
    fn put_xrgb_pixel(&mut self, x: usize, y: usize, pixel: u32) {
        match self {
            Self::Gop(output) => output.put_xrgb_pixel(x, y, pixel),
        }
    }
    fn write_xrgb_row(&mut self, x: usize, y: usize, pixels: &[u32]) {
        match self {
            Self::Gop(output) => output.write_xrgb_row(x, y, pixels),
        }
    }
    fn write_xrgb_region(
        &mut self,
        x: usize,
        y: usize,
        pixels: &[u32],
        source_width: usize,
        source_x: usize,
        source_y: usize,
        width: usize,
        height: usize,
    ) {
        match self {
            Self::Gop(output) => output.write_xrgb_region(
                x,
                y,
                pixels,
                source_width,
                source_x,
                source_y,
                width,
                height,
            ),
        }
    }
    fn present(&mut self, measure_scanout: bool) {
        #[cfg(all(target_os = "none", feature = "qemu-perf-counter"))]
        let started = if measure_scanout {
            crate::clock::performance_counter_nanos()
        } else {
            None
        };
        #[cfg(not(all(target_os = "none", feature = "qemu-perf-counter")))]
        let _ = measure_scanout;
        match self {
            Self::Gop(output) => output.present(),
        }
        #[cfg(all(target_os = "none", feature = "qemu-perf-counter"))]
        if let (Some(start), Some(end)) = (started, crate::clock::performance_counter_nanos()) {
            record_scanout_elapsed_ns(end.saturating_sub(start));
        }
    }
}

/// Internal renderer contract. It sees only kernel-owned surfaces and a
/// bounded scanout interface, never a user pointer or physical address.
trait RenderingBackend {
    fn capabilities(&self) -> u32;
    fn surface_registered(&mut self, _handle: u64, _width: usize, _height: usize) {}
    fn surface_updated(&mut self, _handle: u64, _damage: Rect) {}
    fn surface_removed(&mut self, _handle: u64) {}
    fn compose(
        &mut self,
        console: &Surface,
        surfaces: &[SurfaceEntry],
        output: &mut dyn ScanoutBackend,
        damage: Rect,
        measure_scanout: bool,
    );
    /// Composes all supplied regions before one synchronous output submission.
    fn compose_regions(
        &mut self,
        console: &Surface,
        surfaces: &[SurfaceEntry],
        output: &mut dyn ScanoutBackend,
        damages: &[Rect],
        measure_scanout: bool,
    );
    fn shutdown(&mut self) {}
}

const RENDER_CAP_OPAQUE_XRGB8888: u32 = 1 << 0;
const RENDER_CAP_DAMAGE_COMPOSITION: u32 = 1 << 1;
const SOFTWARE_RENDERER_REQUIRED: u32 = RENDER_CAP_OPAQUE_XRGB8888 | RENDER_CAP_DAMAGE_COMPOSITION;

/// Reference renderer and complete software fallback for DESK-01.
struct SoftwareRenderer;

impl RenderingBackend for SoftwareRenderer {
    fn capabilities(&self) -> u32 {
        RENDER_CAP_OPAQUE_XRGB8888 | RENDER_CAP_DAMAGE_COMPOSITION
    }

    fn compose(
        &mut self,
        console: &Surface,
        surfaces: &[SurfaceEntry],
        output: &mut dyn ScanoutBackend,
        damage: Rect,
        measure_scanout: bool,
    ) {
        self.compose_regions(console, surfaces, output, &[damage], measure_scanout);
    }

    fn compose_regions(
        &mut self,
        console: &Surface,
        surfaces: &[SurfaceEntry],
        output: &mut dyn ScanoutBackend,
        damages: &[Rect],
        measure_scanout: bool,
    ) {
        if damages.is_empty() {
            return;
        }
        let mut order = [usize::MAX; SURFACE_COUNT];
        let mut count = 0usize;
        for (index, entry) in surfaces.iter().enumerate() {
            if entry.active {
                order[count] = index;
                count += 1;
            }
        }
        order[..count].sort_unstable_by_key(|&index| surfaces[index].sequence);
        // Surface geometry is stable for the duration of this synchronous
        // composition. Clip it once rather than repeating signed-coordinate
        // arithmetic for every damaged row and region.
        let mut screen_bounds = [None; SURFACE_COUNT];
        for (index, entry) in surfaces.iter().enumerate() {
            if entry.active {
                screen_bounds[index] = clipped_screen_rect(
                    entry.x,
                    entry.y,
                    entry.width,
                    entry.height,
                    (0, 0, entry.width, entry.height),
                    output.width(),
                    output.height(),
                );
            }
        }

        // Reuse a bounded per-damage list so row composition visits only
        // surfaces that actually intersect the region, not every active slot.
        let mut intersecting = [usize::MAX; SURFACE_COUNT];
        // Compose all regions before one synchronous scanout pass.
        for &damage in damages {
            let bounds = ScreenRect {
                left: damage.left,
                top: damage.top,
                right: damage.right.min(output.width()),
                bottom: damage.bottom.min(output.height()),
            };
            if bounds.left >= bounds.right || bounds.top >= bounds.bottom {
                continue;
            }

            let mut intersecting_count = 0usize;
            for &index in order[..count].iter() {
                let Some(visible) = screen_bounds[index] else {
                    continue;
                };
                if visible.left < bounds.right
                    && visible.right > bounds.left
                    && visible.top < bounds.bottom
                    && visible.bottom > bounds.top
                {
                    intersecting[intersecting_count] = index;
                    intersecting_count += 1;
                }
            }

            // The desktop compositor commonly submits a full-output opaque
            // surface. If the topmost surface intersecting this damage fully
            // covers it, lower surfaces and the console are completely hidden.
            // Copy that surface directly instead of first writing the console
            // and then overwriting it with the same opaque pixels.
            if intersecting_count != 0 {
                let topmost_index = intersecting[intersecting_count - 1];
                let entry = &surfaces[topmost_index];
                let visible = screen_bounds[topmost_index].unwrap();
                if visible.left <= bounds.left
                    && visible.top <= bounds.top
                    && visible.right >= bounds.right
                    && visible.bottom >= bounds.bottom
                {
                    let local_x = (bounds.left as i64 - entry.x as i64) as usize;
                    let local_y = (bounds.top as i64 - entry.y as i64) as usize;
                    output.write_xrgb_region(
                        bounds.left,
                        bounds.top,
                        &entry.pixels,
                        entry.width,
                        local_x,
                        local_y,
                        bounds.right - bounds.left,
                        bounds.bottom - bounds.top,
                    );
                    continue;
                }
            }

            output.write_xrgb_region(
                bounds.left,
                bounds.top,
                &console.pixels,
                console.width,
                bounds.left,
                bounds.top,
                bounds.right - bounds.left,
                bounds.bottom - bounds.top,
            );
            for &index in intersecting[..intersecting_count].iter() {
                let visible = screen_bounds[index].unwrap();
                let left = bounds.left.max(visible.left);
                let top = bounds.top.max(visible.top);
                let right = bounds.right.min(visible.right);
                let bottom = bounds.bottom.min(visible.bottom);
                if left >= right || top >= bottom {
                    continue;
                }
                let entry = &surfaces[index];
                let local_x = (left as i64 - entry.x as i64) as usize;
                let local_y = (top as i64 - entry.y as i64) as usize;
                output.write_xrgb_region(
                    left,
                    top,
                    &entry.pixels,
                    entry.width,
                    local_x,
                    local_y,
                    right - left,
                    bottom - top,
                );
            }
        }
        output.present(measure_scanout);
    }
}

/// Internal backend selection. DESK-01 deliberately selects the mandatory
/// software renderer; later optional implementations can be added as variants
/// and must pass the same capability and lifecycle contract.
enum RendererBackendKind {
    Software(SoftwareRenderer),
}

impl RenderingBackend for RendererBackendKind {
    fn capabilities(&self) -> u32 {
        match self {
            Self::Software(renderer) => renderer.capabilities(),
        }
    }
    fn surface_registered(&mut self, handle: u64, width: usize, height: usize) {
        match self {
            Self::Software(renderer) => renderer.surface_registered(handle, width, height),
        }
    }
    fn surface_updated(&mut self, handle: u64, damage: Rect) {
        match self {
            Self::Software(renderer) => renderer.surface_updated(handle, damage),
        }
    }
    fn surface_removed(&mut self, handle: u64) {
        match self {
            Self::Software(renderer) => renderer.surface_removed(handle),
        }
    }
    fn compose(
        &mut self,
        console: &Surface,
        surfaces: &[SurfaceEntry],
        output: &mut dyn ScanoutBackend,
        damage: Rect,
        measure_scanout: bool,
    ) {
        match self {
            Self::Software(renderer) => {
                renderer.compose(console, surfaces, output, damage, measure_scanout)
            }
        }
    }
    fn compose_regions(
        &mut self,
        console: &Surface,
        surfaces: &[SurfaceEntry],
        output: &mut dyn ScanoutBackend,
        damages: &[Rect],
        measure_scanout: bool,
    ) {
        match self {
            Self::Software(renderer) => {
                renderer.compose_regions(console, surfaces, output, damages, measure_scanout)
            }
        }
    }
    fn shutdown(&mut self) {
        match self {
            Self::Software(renderer) => renderer.shutdown(),
        }
    }
}

struct DisplayCoordinator {
    output: OutputBackend,
    renderer: RendererBackendKind,
    console: Surface,
    surfaces: Vec<SurfaceEntry>,
    committed_bytes: usize,
    next_sequence: u64,
}

impl Drop for DisplayCoordinator {
    fn drop(&mut self) {
        self.renderer.shutdown();
        self.output.shutdown();
    }
}

struct DisplaySlot(UnsafeCell<Option<DisplayCoordinator>>);
unsafe impl Sync for DisplaySlot {}
static DISPLAY: DisplaySlot = DisplaySlot(UnsafeCell::new(None));

pub(crate) fn initialize(info: FramebufferInfo) -> Result<(usize, usize), VideoError> {
    unsafe {
        if (&*DISPLAY.0.get()).is_some() {
            return Err(VideoError::AlreadyInitialized);
        }
    }
    let graphics = Graphics::new(info)?;
    let width = graphics.width();
    let height = graphics.height();
    if width > u32::MAX as usize || height > u32::MAX as usize {
        return Err(VideoError::InvalidDimensions);
    }
    let output = OutputBackend::Gop(graphics);
    let console = Surface::new(width, height)?;
    let mut surfaces = Vec::new();
    surfaces
        .try_reserve_exact(SURFACE_COUNT)
        .map_err(|_| VideoError::AllocationFailed)?;
    for _ in 0..SURFACE_COUNT {
        surfaces.push(SurfaceEntry::empty());
    }
    let renderer = RendererBackendKind::Software(SoftwareRenderer);
    if renderer.capabilities() & SOFTWARE_RENDERER_REQUIRED != SOFTWARE_RENDERER_REQUIRED {
        return Err(VideoError::UnsupportedPixelFormat);
    }
    let coordinator = DisplayCoordinator {
        output,
        renderer,
        console,
        surfaces,
        committed_bytes: 0,
        next_sequence: 1,
    };
    unsafe {
        *DISPLAY.0.get() = Some(coordinator);
    }
    Ok((width, height))
}

fn with_display<R>(f: impl FnOnce(&mut DisplayCoordinator) -> R) -> Option<R> {
    unsafe { (&mut *DISPLAY.0.get()).as_mut().map(f) }
}

pub(crate) fn width() -> usize {
    with_display(|display| display.output.width()).unwrap_or(0)
}

pub(crate) fn height() -> usize {
    with_display(|display| display.output.height()).unwrap_or(0)
}

pub(crate) fn console_put_pixel(x: usize, y: usize, pixel: u32) {
    let _ = with_display(|display| display.console.put_pixel(x, y, pixel));
}

pub(crate) fn console_fill_rect(x: usize, y: usize, width: usize, height: usize, pixel: u32) {
    let _ = with_display(|display| display.console.fill_rect(x, y, width, height, pixel));
}

pub(crate) fn console_copy_rows(destination_y: usize, source_y: usize, rows: usize) {
    let _ = with_display(|display| display.console.copy_rows(destination_y, source_y, rows));
}

pub(crate) fn console_present() {
    let _ = with_display(|display| {
        let damage_count = display.console.damage.regions().len();
        if damage_count == 0 {
            return;
        }
        let mut damages = [Rect::default(); MAX_DAMAGE_REGIONS];
        damages[..damage_count].copy_from_slice(display.console.damage.regions());
        {
            let DisplayCoordinator {
                renderer,
                console,
                surfaces,
                output,
                ..
            } = display;
            compose_console_regions(
                renderer,
                console,
                surfaces,
                output,
                &damages[..damage_count],
            );
        }
        display.console.damage.clear();
    });
}

pub(crate) fn info() -> Result<DisplayInfo, DisplayError> {
    with_display(|display| DisplayInfo {
        version: DISPLAY_ABI_VERSION,
        size: core::mem::size_of::<DisplayInfo>() as u32,
        width: display.output.width() as u32,
        height: display.output.height() as u32,
        pixel_format: DISPLAY_PIXEL_FORMAT_XRGB8888,
        max_surface_bytes: MAX_SURFACE_BYTES,
        max_process_bytes: MAX_PROCESS_BYTES,
        max_surfaces_per_process: MAX_SURFACES_PER_PROCESS,
        max_surfaces_system: MAX_SURFACES_SYSTEM,
        max_committed_bytes_system: MAX_COMMITTED_BYTES_SYSTEM,
    })
    .ok_or(DisplayError::Unavailable)
}

fn clipped_screen_rect(
    x: i32,
    y: i32,
    width: usize,
    height: usize,
    damage: (usize, usize, usize, usize),
    screen_width: usize,
    screen_height: usize,
) -> Option<ScreenRect> {
    let (dx, dy, dw, dh) = damage;
    let left = (x as i64).checked_add(dx as i64)?;
    let top = (y as i64).checked_add(dy as i64)?;
    let right = left.checked_add(dw as i64)?;
    let bottom = top.checked_add(dh as i64)?;
    let left = left.max(0).min(screen_width as i64);
    let top = top.max(0).min(screen_height as i64);
    let right = right.max(0).min(screen_width as i64);
    let bottom = bottom.max(0).min(screen_height as i64);
    if right <= left || bottom <= top {
        return None;
    }
    let _ = (width, height);
    Some(ScreenRect {
        left: left as usize,
        top: top as usize,
        right: right as usize,
        bottom: bottom as usize,
    })
}

fn compose_console_regions(
    renderer: &mut dyn RenderingBackend,
    console: &Surface,
    surfaces: &[SurfaceEntry],
    output: &mut dyn ScanoutBackend,
    damages: &[Rect],
) {
    // Console mirroring and diagnostic output are outside the userland
    // display-service timing interval.
    renderer.compose_regions(console, surfaces, output, damages, false);
}

fn compose_regions(display: &mut DisplayCoordinator, damages: &[Rect]) {
    #[cfg(all(target_os = "none", feature = "qemu-perf-counter"))]
    let scanout_before = PERF_SCANOUT_WRITE_NS.load(Ordering::Relaxed);
    #[cfg(all(target_os = "none", feature = "qemu-perf-counter"))]
    let started = crate::clock::performance_counter_nanos();
    let DisplayCoordinator {
        renderer,
        console,
        surfaces,
        output,
        ..
    } = display;
    renderer.compose_regions(console, surfaces, output, damages, true);
    #[cfg(all(target_os = "none", feature = "qemu-perf-counter"))]
    if let (Some(start), Some(end)) = (started, crate::clock::performance_counter_nanos()) {
        let elapsed = end.saturating_sub(start);
        let scanout = PERF_SCANOUT_WRITE_NS
            .load(Ordering::Relaxed)
            .saturating_sub(scanout_before);
        PERF_COMPOSITION_NS.fetch_add(elapsed.saturating_sub(scanout), Ordering::Relaxed);
    }
}

fn compose(display: &mut DisplayCoordinator, damage: Rect) {
    compose_regions(display, core::slice::from_ref(&damage));
}

fn check_surface_quotas(
    owned_bytes: usize,
    owned_count: usize,
    committed_bytes: usize,
    requested_bytes: usize,
) -> Result<(), DisplayError> {
    if requested_bytes > MAX_SURFACE_BYTES as usize {
        return Err(DisplayError::InvalidArgument);
    }
    if owned_count >= MAX_SURFACES_PER_PROCESS as usize
        || owned_bytes
            .checked_add(requested_bytes)
            .is_none_or(|value| value > MAX_PROCESS_BYTES as usize)
        || committed_bytes
            .checked_add(requested_bytes)
            .is_none_or(|value| value > MAX_COMMITTED_BYTES_SYSTEM as usize)
    {
        return Err(DisplayError::NoSpace);
    }
    Ok(())
}

fn allocate_surface_buffer_with(
    pixels: usize,
    reserve: impl FnOnce(&mut Vec<u32>, usize) -> Result<(), ()>,
) -> Result<Vec<u32>, DisplayError> {
    let mut buffer = Vec::new();
    reserve(&mut buffer, pixels).map_err(|_| DisplayError::NoMemory)?;
    buffer.resize(pixels, 0);
    Ok(buffer)
}

fn next_generation(generation: u32) -> Option<u32> {
    generation
        .checked_add(1)
        .filter(|value| *value <= i32::MAX as u32)
}

fn decode_handle(handle: u64) -> Option<(usize, u32)> {
    let slot = (handle as u32).checked_sub(1)? as usize;
    let generation = (handle >> 32) as u32;
    (slot < SURFACE_COUNT && generation != 0).then_some((slot, generation))
}

fn create_in(
    display: &mut DisplayCoordinator,
    owner: ProcessId,
    width: u64,
    height: u64,
    x: i64,
    y: i64,
    reserve: impl FnOnce(&mut Vec<u32>, usize) -> Result<(), ()>,
) -> Result<u64, DisplayError> {
    let width = usize::try_from(width).map_err(|_| DisplayError::InvalidArgument)?;
    let height = usize::try_from(height).map_err(|_| DisplayError::InvalidArgument)?;
    let x = i32::try_from(x).map_err(|_| DisplayError::InvalidArgument)?;
    let y = i32::try_from(y).map_err(|_| DisplayError::InvalidArgument)?;
    if width == 0 || height == 0 {
        return Err(DisplayError::InvalidArgument);
    }
    let pixels = width
        .checked_mul(height)
        .ok_or(DisplayError::InvalidArgument)?;
    let bytes = pixels.checked_mul(4).ok_or(DisplayError::InvalidArgument)?;
    let mut owned_bytes = 0usize;
    let mut owned_count = 0usize;
    for entry in display
        .surfaces
        .iter()
        .filter(|entry| entry.active && entry.owner == Some(owner))
    {
        owned_bytes = owned_bytes
            .checked_add(entry.pixels.len() * 4)
            .ok_or(DisplayError::NoSpace)?;
        owned_count += 1;
    }
    check_surface_quotas(owned_bytes, owned_count, display.committed_bytes, bytes)?;
    let slot = display
        .surfaces
        .iter()
        .position(|entry| !entry.active && !entry.quarantined)
        .ok_or(DisplayError::NoSpace)?;
    if display.next_sequence == u64::MAX {
        return Err(DisplayError::TokenExhausted);
    }
    let generation = display.surfaces[slot].generation;
    // Allocation is the final fallible step. Registry ownership, sequence
    // numbers, and quota accounting remain untouched until it succeeds.
    let buffer = allocate_surface_buffer_with(pixels, reserve)?;
    let entry = &mut display.surfaces[slot];
    entry.active = true;
    entry.owner = Some(owner);
    entry.x = x;
    entry.y = y;
    entry.width = width;
    entry.height = height;
    entry.sequence = display.next_sequence;
    entry.pixels = buffer;
    display.next_sequence += 1;
    display.committed_bytes += bytes;
    let handle = ((generation as u64) << 32) | (slot as u64 + 1);
    display.renderer.surface_registered(handle, width, height);
    if let Some(bounds) = clipped_screen_rect(
        x,
        y,
        width,
        height,
        (0, 0, width, height),
        display.output.width(),
        display.output.height(),
    ) {
        compose(
            display,
            Rect {
                left: bounds.left,
                top: bounds.top,
                right: bounds.right,
                bottom: bounds.bottom,
            },
        );
    }
    Ok(handle)
}

pub(crate) fn create(
    owner: ProcessId,
    width: u64,
    height: u64,
    x: i64,
    y: i64,
) -> Result<u64, DisplayError> {
    with_display(|display| {
        create_in(display, owner, width, height, x, y, |buffer, count| {
            buffer.try_reserve_exact(count).map_err(|_| ())
        })
    })
    .ok_or(DisplayError::Unavailable)?
}

pub(crate) fn present(
    owner: ProcessId,
    request: SurfacePresentRequest,
) -> Result<(), DisplayError> {
    with_display(|display| {
        #[cfg(all(target_os = "none", feature = "qemu-perf-counter"))]
        let validation_started = crate::clock::performance_counter_nanos();
        if request.version != DISPLAY_ABI_VERSION
            || request.size as usize != core::mem::size_of::<SurfacePresentRequest>()
        {
            return Err(DisplayError::InvalidArgument);
        }
        let (slot, generation) =
            decode_handle(request.handle).ok_or(DisplayError::InvalidHandle)?;
        let (x, y, width, height) = {
            let entry = &display.surfaces[slot];
            if !entry.active || entry.generation != generation {
                return Err(DisplayError::InvalidHandle);
            }
            if entry.owner != Some(owner) {
                return Err(DisplayError::PermissionDenied);
            }
            (entry.x, entry.y, entry.width, entry.height)
        };
        let expected = width
            .checked_mul(height)
            .and_then(|n| n.checked_mul(4))
            .ok_or(DisplayError::InvalidArgument)?;
        if request.buffer_length != expected as u64 || request.buffer_ptr == 0 {
            return Err(DisplayError::InvalidArgument);
        }
        let damage_count = request.damage_count as usize;
        if damage_count == 0 || damage_count > abi::MAX_DAMAGE_RECTS || request.reserved != 0 {
            return Err(DisplayError::InvalidArgument);
        }
        let row_stride = width.checked_mul(4).ok_or(DisplayError::InvalidArgument)?;
        // Validate every region and every user row before mutating kernel state.
        for damage in &request.damages[..damage_count] {
            let dx = damage.x as usize;
            let dy = damage.y as usize;
            let dw = damage.width as usize;
            let dh = damage.height as usize;
            if dw == 0
                || dh == 0
                || dx.checked_add(dw).is_none_or(|end| end > width)
                || dy.checked_add(dh).is_none_or(|end| end > height)
            {
                return Err(DisplayError::InvalidArgument);
            }
            let row_base_offset = dy
                .checked_mul(row_stride)
                .ok_or(DisplayError::InvalidArgument)?;
            let row_start = request
                .buffer_ptr
                .checked_add(row_base_offset as u64)
                .ok_or(DisplayError::InvalidArgument)?;
            let accessible = if dx == 0 && dw == width {
                let contiguous_bytes = dh
                    .checked_mul(row_stride)
                    .ok_or(DisplayError::InvalidArgument)?;
                crate::paging::current_user_range_accessible(row_start, contiguous_bytes)
            } else {
                let row_offset = dx.checked_mul(4).ok_or(DisplayError::InvalidArgument)?;
                let row_bytes = dw.checked_mul(4).ok_or(DisplayError::InvalidArgument)?;
                crate::paging::current_user_strided_range_accessible(
                    row_start, row_stride, row_offset, row_bytes, dh,
                )
            };
            if !accessible {
                return Err(DisplayError::BadAddress);
            }
        }

        #[cfg(all(target_os = "none", feature = "qemu-perf-counter"))]
        let copy_started = crate::clock::performance_counter_nanos();
        #[cfg(all(target_os = "none", feature = "qemu-perf-counter"))]
        record_elapsed_ns(&PERF_VALIDATION_NS, validation_started, copy_started);

        let mut output_damages = [Rect::default(); abi::MAX_DAMAGE_RECTS];
        let mut output_damage_count = 0usize;
        {
            let entry = &mut display.surfaces[slot];
            for damage in &request.damages[..damage_count] {
                let dx = damage.x as usize;
                let dy = damage.y as usize;
                let dw = damage.width as usize;
                let dh = damage.height as usize;
                if dx == 0 && dw == width {
                    // Full-width rows are contiguous in both buffers. Keep the
                    // same validated damage bounds but issue one bulk copy
                    // instead of one copy operation per scanline.
                    let offset = dy
                        .checked_mul(row_stride)
                        .ok_or(DisplayError::InvalidArgument)?;
                    let bytes = dh
                        .checked_mul(row_stride)
                        .ok_or(DisplayError::InvalidArgument)?;
                    let pixel_start = offset / core::mem::size_of::<u32>();
                    let pixel_count = bytes / core::mem::size_of::<u32>();
                    // SAFETY: the full-width row range was validated above;
                    // source and destination are disjoint user/kernel ranges.
                    unsafe {
                        copy_normalized_xrgb_pixels(
                            (request.buffer_ptr as *const u8).add(offset),
                            &mut entry.pixels[pixel_start..pixel_start + pixel_count],
                        );
                    }
                } else {
                    // The complete rectangle and every user row were
                    // validated before entering the mutation phase. Resolve
                    // the first source/destination row offsets once and
                    // advance by the known surface strides.
                    let mut source_offset = dy * row_stride + dx * 4;
                    let mut destination_pixel_start = dy * width + dx;
                    for row in 0..dh {
                        // SAFETY: validation above proves each strided user
                        // row is readable; the checked surface dimensions and
                        // damage bounds prove each destination span is within
                        // entry.pixels. The source and destination do not
                        // alias because one is user memory and one is the
                        // kernel-owned surface allocation.
                        unsafe {
                            copy_normalized_xrgb_pixels(
                                (request.buffer_ptr as *const u8).add(source_offset),
                                &mut entry.pixels
                                    [destination_pixel_start..destination_pixel_start + dw],
                            );
                        }
                        if row + 1 < dh {
                            source_offset += row_stride;
                            destination_pixel_start += width;
                        }
                    }
                }
            }
        }
        #[cfg(all(target_os = "none", feature = "qemu-perf-counter"))]
        let composition_started = crate::clock::performance_counter_nanos();
        #[cfg(all(target_os = "none", feature = "qemu-perf-counter"))]
        record_elapsed_ns(&PERF_SURFACE_COPY_NS, copy_started, composition_started);
        for damage in &request.damages[..damage_count] {
            let dx = damage.x as usize;
            let dy = damage.y as usize;
            let dw = damage.width as usize;
            let dh = damage.height as usize;
            display.renderer.surface_updated(
                request.handle,
                Rect {
                    left: dx,
                    top: dy,
                    right: dx + dw,
                    bottom: dy + dh,
                },
            );
            if let Some(bounds) = clipped_screen_rect(
                x,
                y,
                width,
                height,
                (dx, dy, dw, dh),
                display.output.width(),
                display.output.height(),
            ) {
                output_damages[output_damage_count] = Rect {
                    left: bounds.left,
                    top: bounds.top,
                    right: bounds.right,
                    bottom: bounds.bottom,
                };
                output_damage_count += 1;
            }
        }
        #[cfg(all(target_os = "none", feature = "qemu-perf-counter"))]
        let composition_finished = crate::clock::performance_counter_nanos();
        #[cfg(all(target_os = "none", feature = "qemu-perf-counter"))]
        record_elapsed_ns(
            &PERF_COMPOSITION_NS,
            composition_started,
            composition_finished,
        );
        if output_damage_count != 0 {
            compose_regions(display, &output_damages[..output_damage_count]);
        }
        Ok(())
    })
    .ok_or(DisplayError::Unavailable)?
}

fn remove_slot(display: &mut DisplayCoordinator, slot: usize) -> Option<ScreenRect> {
    let (handle, bounds, bytes, generation) = {
        let entry = &display.surfaces[slot];
        if !entry.active {
            return None;
        }
        (
            ((entry.generation as u64) << 32) | (slot as u64 + 1),
            clipped_screen_rect(
                entry.x,
                entry.y,
                entry.width,
                entry.height,
                (0, 0, entry.width, entry.height),
                display.output.width(),
                display.output.height(),
            ),
            entry.pixels.len() * 4,
            entry.generation,
        )
    };
    display.renderer.surface_removed(handle);
    display.committed_bytes = display.committed_bytes.saturating_sub(bytes);
    let entry = &mut display.surfaces[slot];
    entry.active = false;
    entry.owner = None;
    entry.pixels = Vec::new();
    if let Some(next) = next_generation(generation) {
        entry.generation = next;
    } else {
        // Syscall return values use signed errno; never create a handle with
        // the sign bit set or let it alias a negative error result.
        entry.quarantined = true;
    }
    bounds
}

fn destroy_from(
    display: &mut DisplayCoordinator,
    owner: ProcessId,
    handle: u64,
) -> Result<(), DisplayError> {
    let (slot, generation) = decode_handle(handle).ok_or(DisplayError::InvalidHandle)?;
    let entry = &display.surfaces[slot];
    if !entry.active || entry.generation != generation {
        return Err(DisplayError::InvalidHandle);
    }
    if entry.owner != Some(owner) {
        return Err(DisplayError::PermissionDenied);
    }
    if let Some(bounds) = remove_slot(display, slot) {
        compose(
            display,
            Rect {
                left: bounds.left,
                top: bounds.top,
                right: bounds.right,
                bottom: bounds.bottom,
            },
        );
    }
    Ok(())
}

pub(crate) fn destroy(owner: ProcessId, handle: u64) -> Result<(), DisplayError> {
    with_display(|display| destroy_from(display, owner, handle)).ok_or(DisplayError::Unavailable)?
}

fn cleanup_process_from(display: &mut DisplayCoordinator, owner: ProcessId) {
    for slot in 0..display.surfaces.len() {
        if display.surfaces[slot].active && display.surfaces[slot].owner == Some(owner) {
            if let Some(bounds) = remove_slot(display, slot) {
                compose(
                    display,
                    Rect {
                        left: bounds.left,
                        top: bounds.top,
                        right: bounds.right,
                        bottom: bounds.bottom,
                    },
                );
            }
        }
    }
}

pub(crate) fn cleanup_process(owner: ProcessId) {
    #[cfg(target_os = "none")]
    {
        let _ = with_display(|display| {
            let matched = display
                .surfaces
                .iter()
                .filter(|entry| entry.active && entry.owner == Some(owner))
                .count() as u64;
            crate::serial_write_raw(b"SHINU_DISPLAY_CLEANUP pid=");
            crate::serial_write_u64_raw(owner.as_raw());
            crate::serial_write_raw(b" matched=");
            crate::serial_write_u64_raw(matched);
            crate::serial_write_raw(b"\\r\\n");
            cleanup_process_from(display, owner);
            let remaining = display
                .surfaces
                .iter()
                .filter(|entry| entry.active && entry.owner == Some(owner))
                .count() as u64;
            crate::serial_write_raw(b"SHINU_DISPLAY_CLEANUP_DONE pid=");
            crate::serial_write_u64_raw(owner.as_raw());
            crate::serial_write_raw(b" remaining=");
            crate::serial_write_u64_raw(remaining);
            crate::serial_write_raw(b"\\r\\n");
        });
    }
    #[cfg(not(target_os = "none"))]
    let _ = with_display(|display| cleanup_process_from(display, owner));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surface_quota_checks_allow_exact_limits_and_reject_overflow() {
        let surface_limit = MAX_SURFACE_BYTES as usize;
        let process_limit = MAX_PROCESS_BYTES as usize;
        let system_limit = MAX_COMMITTED_BYTES_SYSTEM as usize;
        assert_eq!(
            check_surface_quotas(
                process_limit - surface_limit,
                MAX_SURFACES_PER_PROCESS as usize - 1,
                system_limit - surface_limit,
                surface_limit,
            ),
            Ok(())
        );
        assert_eq!(
            check_surface_quotas(0, 0, 0, surface_limit + 1),
            Err(DisplayError::InvalidArgument)
        );
        assert_eq!(
            check_surface_quotas(0, MAX_SURFACES_PER_PROCESS as usize, 0, 4),
            Err(DisplayError::NoSpace)
        );
        assert_eq!(
            check_surface_quotas(process_limit, 0, 0, 1),
            Err(DisplayError::NoSpace)
        );
        assert_eq!(
            check_surface_quotas(0, 0, system_limit, 1),
            Err(DisplayError::NoSpace)
        );
        assert_eq!(
            check_surface_quotas(usize::MAX, 0, 0, 1),
            Err(DisplayError::NoSpace)
        );
    }

    #[test]
    fn create_allocation_failure_rolls_back_registry_sequence_and_quota() {
        let owner = ProcessId::from_raw(1).unwrap();
        let (mut display, _scanout) = test_display(4, 4);
        let failed = create_in(&mut display, owner, 2, 2, 0, 0, |_buffer, _count| Err(()));
        assert_eq!(failed, Err(DisplayError::NoMemory));
        assert_eq!(display.committed_bytes, 0);
        assert_eq!(display.next_sequence, 1);
        assert!(display.surfaces.iter().all(|entry| !entry.active));
        assert!(display.surfaces[0].pixels.is_empty());

        let handle = create_in(&mut display, owner, 2, 2, 0, 0, |buffer, count| {
            buffer.try_reserve_exact(count).map_err(|_| ())
        })
        .unwrap();
        assert_eq!(handle, (1u64 << 32) | 1);
        assert_eq!(display.committed_bytes, 16);
        assert_eq!(display.next_sequence, 2);
        assert_eq!(display.surfaces[0].sequence, 1);
    }

    #[test]
    fn create_enforces_surface_and_process_byte_quotas_on_registry_path() {
        let owner = ProcessId::from_raw(1).unwrap();
        let (mut display, _scanout) = test_display(2, 2);
        assert_eq!(
            create_in(&mut display, owner, 8193, 8192, 0, 0, |buffer, count| {
                buffer.try_reserve_exact(count).map_err(|_| ())
            }),
            Err(DisplayError::InvalidArgument)
        );

        let first = create_in(&mut display, owner, 1024, 1024, 0, 0, |buffer, count| {
            buffer.try_reserve_exact(count).map_err(|_| ())
        })
        .unwrap();
        let second = create_in(&mut display, owner, 1024, 1024, 0, 0, |buffer, count| {
            buffer.try_reserve_exact(count).map_err(|_| ())
        })
        .unwrap();
        assert_eq!(display.committed_bytes, 8 * 1024 * 1024);
        let third = create_in(&mut display, owner, 1, 1, 0, 0, |buffer, count| {
            buffer.try_reserve_exact(count).map_err(|_| ())
        })
        .unwrap();
        destroy_from(&mut display, owner, third).unwrap();
        destroy_from(&mut display, owner, first).unwrap();
        destroy_from(&mut display, owner, second).unwrap();
        assert_eq!(display.committed_bytes, 0);
    }

    #[test]
    fn create_enforces_system_byte_quota_and_releases_it_on_destroy() {
        let (mut display, _scanout) = test_display(2, 2);
        // Ordinary frames remain well below the multi-GiB system ceiling.
        for raw_owner in 1..=2 {
            let owner = ProcessId::from_raw(raw_owner).unwrap();
            for _ in 0..2 {
                create_in(&mut display, owner, 1024, 1024, 0, 0, |buffer, count| {
                    buffer.try_reserve_exact(count).map_err(|_| ())
                })
                .unwrap();
            }
        }
        assert_eq!(display.committed_bytes, 16 * 1024 * 1024);
        assert!(display.committed_bytes < MAX_COMMITTED_BYTES_SYSTEM as usize);
        let handle = ((1u64) << 32) | 1;
        destroy_from(&mut display, ProcessId::from_raw(1).unwrap(), handle).unwrap();
        assert_eq!(display.committed_bytes, 12 * 1024 * 1024);
        assert!(
            create_in(
                &mut display,
                ProcessId::from_raw(5).unwrap(),
                1,
                1,
                0,
                0,
                |buffer, count| buffer.try_reserve_exact(count).map_err(|_| ()),
            )
            .is_ok()
        );
    }

    #[test]
    fn create_enforces_system_surface_count_with_distinct_owners() {
        let (mut display, _scanout) = test_display(2, 2);
        for raw_owner in 1..=8 {
            let owner = ProcessId::from_raw(raw_owner).unwrap();
            for _ in 0..16 {
                create_in(&mut display, owner, 1, 1, 0, 0, |buffer, count| {
                    buffer.try_reserve_exact(count).map_err(|_| ())
                })
                .unwrap();
            }
        }
        assert_eq!(
            display.surfaces.iter().filter(|entry| entry.active).count(),
            128
        );
        assert_eq!(
            create_in(
                &mut display,
                ProcessId::from_raw(9).unwrap(),
                1,
                1,
                0,
                0,
                |buffer, count| buffer.try_reserve_exact(count).map_err(|_| ()),
            ),
            Err(DisplayError::NoSpace)
        );
    }

    #[test]
    fn destroy_releases_slot_once_and_reuse_changes_generation() {
        let owner = ProcessId::from_raw(1).unwrap();
        let (mut display, _scanout) = test_display(4, 4);
        let first = create_in(&mut display, owner, 2, 2, 0, 0, |buffer, count| {
            buffer.try_reserve_exact(count).map_err(|_| ())
        })
        .unwrap();
        assert_eq!(display.committed_bytes, 16);
        destroy_from(&mut display, owner, first).unwrap();
        assert_eq!(display.committed_bytes, 0);
        assert_eq!(
            destroy_from(&mut display, owner, first),
            Err(DisplayError::InvalidHandle)
        );

        let second = create_in(&mut display, owner, 2, 2, 0, 0, |buffer, count| {
            buffer.try_reserve_exact(count).map_err(|_| ())
        })
        .unwrap();
        assert_eq!(second, (2u64 << 32) | 1);
        assert_eq!(
            destroy_from(&mut display, ProcessId::from_raw(2).unwrap(), second),
            Err(DisplayError::PermissionDenied)
        );
        assert_eq!(destroy_from(&mut display, owner, second), Ok(()));
    }

    #[test]
    fn generation_exhaustion_quarantines_the_reused_slot() {
        let owner = ProcessId::from_raw(1).unwrap();
        let (mut display, _scanout) = test_display(4, 4);
        let first = create_in(&mut display, owner, 1, 1, 0, 0, |buffer, count| {
            buffer.try_reserve_exact(count).map_err(|_| ())
        })
        .unwrap();
        display.surfaces[0].generation = i32::MAX as u32;
        let terminal_handle = ((i32::MAX as u64) << 32) | 1;
        assert_eq!(first, (1u64 << 32) | 1);
        destroy_from(&mut display, owner, terminal_handle).unwrap();
        assert!(display.surfaces[0].quarantined);
        assert_eq!(display.surfaces[0].generation, i32::MAX as u32);

        let next = create_in(&mut display, owner, 1, 1, 0, 0, |buffer, count| {
            buffer.try_reserve_exact(count).map_err(|_| ())
        })
        .unwrap();
        assert_eq!(next, (1u64 << 32) | 2);
    }

    #[test]
    fn failed_surface_allocation_does_not_publish_or_charge_a_buffer() {
        let mut allocator_called = false;
        let failed = allocate_surface_buffer_with(16, |buffer, _| {
            allocator_called = true;
            buffer.try_reserve_exact(usize::MAX).map_err(|_| ())
        });
        assert!(allocator_called);
        assert_eq!(failed, Err(DisplayError::NoMemory));

        let successful = allocate_surface_buffer_with(16, |buffer, count| {
            buffer.try_reserve_exact(count).map_err(|_| ())
        })
        .unwrap();
        assert_eq!(successful.len(), 16);
        assert!(successful.iter().all(|pixel| *pixel == 0));
    }

    #[test]
    fn copies_and_normalizes_unaligned_xrgb_pixels_in_one_pass() {
        let source = [0x00, 0x56, 0x34, 0x12, 0xAB, 0x21, 0x43, 0x65, 0xCD];
        let mut pixels = [0u32; 2];
        // SAFETY: source[1..9] contains exactly two readable, intentionally
        // unaligned XRGB8888 pixels and pixels is a separate destination.
        unsafe {
            copy_normalized_xrgb_pixels(source.as_ptr().add(1), &mut pixels);
        }
        assert_eq!(pixels, [0x0012_3456, 0x0065_4321]);
    }

    #[test]
    fn generation_exhaustion_fails_closed_before_signed_wrap() {
        assert_eq!(next_generation(1), Some(2));
        assert_eq!(next_generation(i32::MAX as u32 - 1), Some(i32::MAX as u32));
        assert_eq!(next_generation(i32::MAX as u32), None);
        assert_eq!(next_generation(u32::MAX), None);
    }

    #[test]
    fn absent_framebuffer_reports_display_unavailable() {
        assert_eq!(info(), Err(DisplayError::Unavailable));
    }

    #[test]
    fn clips_negative_and_offscreen_surface_bounds() {
        assert_eq!(
            clipped_screen_rect(-10, -5, 100, 100, (0, 0, 100, 100), 80, 60)
                .map(|r| (r.left, r.top, r.right, r.bottom)),
            Some((0, 0, 80, 60))
        );
        assert_eq!(
            clipped_screen_rect(90, 90, 20, 20, (0, 0, 20, 20), 100, 100)
                .map(|r| (r.left, r.top, r.right, r.bottom)),
            Some((90, 90, 100, 100))
        );
        assert!(clipped_screen_rect(-30, 0, 10, 10, (0, 0, 10, 10), 100, 100).is_none());
    }

    #[test]
    fn surface_handles_reject_zero_and_invalid_generations() {
        assert_eq!(decode_handle((1u64 << 32) | 1), Some((0, 1)));
        assert_eq!(decode_handle((7u64 << 32) | 32), Some((31, 7)));
        assert_eq!(decode_handle(0), None);
        assert_eq!(decode_handle(1), None);
        assert_eq!(decode_handle((1u64 << 32) | 128), Some((127, 1)));
        assert_eq!(decode_handle((1u64 << 32) | 129), None);
    }

    struct TestScanout {
        width: usize,
        height: usize,
        pixels: Vec<u32>,
        region_writes: usize,
        presents: usize,
        last_measure_scanout: Option<bool>,
    }

    impl TestScanout {
        fn new(width: usize, height: usize, fill: u32) -> Self {
            Self {
                width,
                height,
                pixels: alloc::vec![fill; width * height],
                region_writes: 0,
                presents: 0,
                last_measure_scanout: None,
            }
        }
    }

    impl ScanoutBackend for TestScanout {
        fn width(&self) -> usize {
            self.width
        }
        fn height(&self) -> usize {
            self.height
        }
        fn put_xrgb_pixel(&mut self, x: usize, y: usize, pixel: u32) {
            self.pixels[y * self.width + x] = pixel;
        }
        fn write_xrgb_row(&mut self, x: usize, y: usize, pixels: &[u32]) {
            let start = y * self.width + x;
            self.pixels[start..start + pixels.len()].copy_from_slice(pixels);
        }
        fn write_xrgb_region(
            &mut self,
            x: usize,
            y: usize,
            pixels: &[u32],
            source_width: usize,
            source_x: usize,
            source_y: usize,
            width: usize,
            height: usize,
        ) {
            self.region_writes += 1;
            for row in 0..height {
                let source_start = (source_y + row) * source_width + source_x;
                let destination_start = (y + row) * self.width + x;
                self.pixels[destination_start..destination_start + width]
                    .copy_from_slice(&pixels[source_start..source_start + width]);
            }
        }
        fn present(&mut self, measure_scanout: bool) {
            self.presents += 1;
            self.last_measure_scanout = Some(measure_scanout);
        }
    }

    fn test_display(width: usize, height: usize) -> (DisplayCoordinator, Vec<u32>) {
        let mut scanout = alloc::vec![0u32; width * height];
        let framebuffer = FramebufferInfo::new(
            scanout.as_mut_ptr().cast::<u8>(),
            width as u64,
            height as u64,
            (width * 4) as u64,
            32,
            crate::graphics::FRAMEBUFFER_RGB,
            8,
            16,
            8,
            8,
            8,
            0,
        )
        .unwrap();
        let graphics = Graphics::new(framebuffer).unwrap();
        let console = Surface::new(width, height).unwrap();
        let mut surfaces = Vec::new();
        surfaces.try_reserve_exact(SURFACE_COUNT).unwrap();
        for _ in 0..SURFACE_COUNT {
            surfaces.push(SurfaceEntry::empty());
        }
        (
            DisplayCoordinator {
                output: OutputBackend::Gop(graphics),
                renderer: RendererBackendKind::Software(SoftwareRenderer),
                console,
                surfaces,
                committed_bytes: 0,
                next_sequence: 1,
            },
            scanout,
        )
    }

    fn test_entry(
        x: i32,
        y: i32,
        width: usize,
        height: usize,
        sequence: u64,
        pixel: u32,
    ) -> SurfaceEntry {
        let mut entry = SurfaceEntry::empty();
        entry.active = true;
        entry.owner = Some(ProcessId::from_raw(1).unwrap());
        entry.x = x;
        entry.y = y;
        entry.width = width;
        entry.height = height;
        entry.sequence = sequence;
        entry.pixels = alloc::vec![pixel; width * height];
        entry
    }

    #[test]
    fn software_renderer_composes_stable_order_and_restores_lower_layer() {
        let mut console = Surface::new(8, 8).unwrap();
        console.fill_rect(0, 0, 8, 8, 0x0000_0011);
        let lower = test_entry(1, 1, 4, 4, 1, 0x00FF_0000);
        let upper = test_entry(3, 3, 3, 3, 2, 0x0000_FF00);
        let mut surfaces = alloc::vec![upper, lower];
        let mut output = TestScanout::new(8, 8, 0x00AA_AAAA);
        let mut renderer = SoftwareRenderer;

        renderer.compose(
            &console,
            &surfaces,
            &mut output,
            Rect {
                left: 0,
                top: 0,
                right: 8,
                bottom: 8,
            },
            false,
        );

        assert_eq!(output.pixels[1 * 8 + 1], 0x00FF_0000);
        assert_eq!(output.pixels[3 * 8 + 3], 0x0000_FF00);
        assert_eq!(output.pixels[5 * 8 + 5], 0x0000_FF00);
        assert_eq!(output.pixels[7 * 8 + 7], 0x0000_0011);
        assert_eq!(output.presents, 1);

        // Removing the upper surface and repainting only its old bounds must
        // reveal the lower surface and then the console without touching pixels
        // outside the submitted damage.
        surfaces[0].active = false;
        renderer.compose(
            &console,
            &surfaces,
            &mut output,
            Rect {
                left: 3,
                top: 3,
                right: 6,
                bottom: 6,
            },
            false,
        );
        assert_eq!(output.pixels[3 * 8 + 3], 0x00FF_0000);
        assert_eq!(output.pixels[4 * 8 + 4], 0x00FF_0000);
        assert_eq!(output.pixels[5 * 8 + 5], 0x0000_0011);
        assert_eq!(output.pixels[7 * 8 + 7], 0x0000_0011);
        assert_eq!(output.presents, 2);
    }

    #[test]
    fn software_renderer_skips_console_copy_when_topmost_surface_covers_damage() {
        let console = Surface::new(8, 8).unwrap();
        let lower = test_entry(0, 0, 8, 8, 1, 0x00FF_0000);
        let upper = test_entry(0, 0, 8, 8, 2, 0x0000_FF00);
        let surfaces = [lower, upper];
        let mut output = TestScanout::new(8, 8, 0x00AA_AAAA);
        let mut renderer = SoftwareRenderer;

        renderer.compose(
            &console,
            &surfaces,
            &mut output,
            Rect {
                left: 1,
                top: 2,
                right: 7,
                bottom: 6,
            },
            false,
        );

        for y in 2..6 {
            for x in 1..7 {
                assert_eq!(output.pixels[y * 8 + x], 0x0000_FF00);
            }
        }
        assert_eq!(output.pixels[0], 0x00AA_AAAA);
        assert_eq!(output.region_writes, 1);
        assert_eq!(output.presents, 1);
    }

    #[test]
    fn software_renderer_clips_surface_to_output_and_damage() {
        let mut console = Surface::new(4, 4).unwrap();
        console.fill_rect(0, 0, 4, 4, 0x0000_0011);
        let surface = test_entry(-1, -1, 4, 4, 1, 0x0000_00CC);
        let mut output = TestScanout::new(4, 4, 0x00AA_AAAA);
        let mut renderer = SoftwareRenderer;

        renderer.compose(
            &console,
            &[surface],
            &mut output,
            Rect {
                left: 1,
                top: 1,
                right: 3,
                bottom: 3,
            },
            false,
        );

        assert_eq!(output.pixels[0], 0x00AA_AAAA);
        assert_eq!(output.pixels[1 * 4 + 1], 0x0000_00CC);
        assert_eq!(output.pixels[2 * 4 + 2], 0x0000_00CC);
        assert_eq!(output.pixels[3 * 4 + 3], 0x00AA_AAAA);
    }

    #[test]
    fn process_cleanup_releases_each_surface_once_and_restores_layers() {
        let owner = ProcessId::from_raw(1).unwrap();
        let other = ProcessId::from_raw(2).unwrap();
        let mut scanout = [0u32; 16];
        let framebuffer = FramebufferInfo::new(
            scanout.as_mut_ptr().cast::<u8>(),
            4,
            4,
            16,
            32,
            crate::graphics::FRAMEBUFFER_RGB,
            8,
            16,
            8,
            8,
            8,
            0,
        )
        .unwrap();
        let graphics = Graphics::new(framebuffer).unwrap();
        let mut console = Surface::new(4, 4).unwrap();
        console.fill_rect(0, 0, 4, 4, 0x0000_0011);

        let owned = test_entry(0, 0, 2, 2, 1, 0x00FF_0000);
        let mut foreign = test_entry(1, 1, 2, 2, 2, 0x0000_FF00);
        foreign.owner = Some(other);
        let surfaces = alloc::vec![owned, foreign];
        let mut display = DisplayCoordinator {
            output: OutputBackend::Gop(graphics),
            renderer: RendererBackendKind::Software(SoftwareRenderer),
            console,
            surfaces,
            committed_bytes: 32,
            next_sequence: 3,
        };

        compose(
            &mut display,
            Rect {
                left: 0,
                top: 0,
                right: 4,
                bottom: 4,
            },
        );
        assert_eq!(scanout[0], 0x00FF_0000);
        assert_eq!(scanout[5], 0x0000_FF00);

        cleanup_process_from(&mut display, owner);
        assert_eq!(display.committed_bytes, 16);
        assert!(!display.surfaces[0].active);
        assert!(display.surfaces[0].pixels.is_empty());
        assert_eq!(scanout[0], 0x0000_0011);
        assert_eq!(scanout[5], 0x0000_FF00);

        // A second teardown is a no-op and cannot release another owner's
        // accounting or pixels.
        cleanup_process_from(&mut display, owner);
        assert_eq!(display.committed_bytes, 16);
        assert_eq!(scanout[5], 0x0000_FF00);

        cleanup_process_from(&mut display, other);
        assert_eq!(display.committed_bytes, 0);
        assert_eq!(scanout[5], 0x0000_0011);
    }

    #[test]
    fn software_renderer_batches_disjoint_regions_into_one_present() {
        let mut console = Surface::new(8, 8).unwrap();
        console.fill_rect(0, 0, 8, 8, 0x0000_0011);
        let mut output = TestScanout::new(8, 8, 0x00AA_AAAA);
        let mut renderer = SoftwareRenderer;
        let damages = [
            Rect {
                left: 0,
                top: 0,
                right: 2,
                bottom: 2,
            },
            Rect {
                left: 6,
                top: 6,
                right: 8,
                bottom: 8,
            },
        ];

        renderer.compose_regions(&console, &[], &mut output, &damages, false);

        assert_eq!(output.pixels[0], 0x0000_0011);
        assert_eq!(output.pixels[7 * 8 + 7], 0x0000_0011);
        assert_eq!(output.pixels[3 * 8 + 3], 0x00AA_AAAA);
        assert_eq!(output.presents, 1);
    }

    #[test]
    fn renderer_forwards_scanout_measurement_scope() {
        let console = Surface::new(4, 4).unwrap();
        let damage = Rect {
            left: 0,
            top: 0,
            right: 4,
            bottom: 4,
        };
        let mut output = TestScanout::new(4, 4, 0);
        let mut renderer = SoftwareRenderer;

        compose_console_regions(&mut renderer, &console, &[], &mut output, &[damage]);
        assert_eq!(output.last_measure_scanout, Some(false));

        renderer.compose_regions(&console, &[], &mut output, &[damage], true);
        assert_eq!(output.last_measure_scanout, Some(true));
    }

    #[test]
    fn software_renderer_advertises_only_implemented_capabilities() {
        let renderer = SoftwareRenderer;
        assert_eq!(renderer.capabilities(), SOFTWARE_RENDERER_REQUIRED);
    }
}
