//! Bounded userland window policy and software composition primitives.
//!
//! This module is deliberately independent of syscall transport. The desktop
//! server can own one WindowManager and connect its validated IPC handlers to
//! these operations without putting window policy in the kernel.

use alloc::vec::Vec;
use core::cell::{Cell, Ref, RefCell};

use crate::{graphics::Canvas, window_abi};

pub use window_abi::{
    MAX_WINDOWS_PER_SESSION, MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH, WindowId, WindowRect,
};

const BACKGROUND: u32 = 0x0010_1113;
const ACTIVE_TITLE: u32 = 0x00E6_B566;
const INACTIVE_TITLE: u32 = 0x001C_1E22;
const ACTIVE_BORDER: u32 = 0x00C9_9547;
const INACTIVE_BORDER: u32 = 0x0041_454C;
const ACTIVE_TITLE_TEXT: u32 = 0x001B_1A17;
const INACTIVE_TITLE_TEXT: u32 = 0x00D6_D1C6;
const MAX_VISIBLE_DAMAGE_FRAGMENTS: usize = 64;

/// Bounded per-output-tile damage decision consumed by the compositor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OutputDamagePlan {
    /// Rectangles to compose in desktop coordinates; at most 16 are present.
    pub regions: [Option<WindowRect>; 16],
    /// True when dense input damage was conservatively promoted to the tile.
    pub promoted_to_full_tile: bool,
    /// Number of original damage rectangles intersecting this output tile.
    pub input_region_count: usize,
    /// Exact union area of original damage clipped to this tile.
    pub input_pixels: u64,
}

/// Bounded counters for work performed by the retained-scene compositor.
/// Counts are accumulated across damage regions and output tiles until taken.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CompositionStats {
    /// Render-plan elements whose bounds were examined during candidate discovery.
    pub windows_examined: u64,
    /// Windows whose outer bounds intersected an output damage region.
    pub damage_candidates: u64,
    /// Intersecting candidates skipped below the highest opaque covering window.
    pub occluded_candidates: u64,
    /// Precomputed visible fragments tested against client damage.
    pub visible_fragments_tested: u64,
    /// Client-buffer pixels submitted to the row-copy primitive.
    pub copied_pixels: u64,
}

impl CompositionStats {
    const fn zeroed() -> Self {
        Self {
            windows_examined: 0,
            damage_candidates: 0,
            occluded_candidates: 0,
            visible_fragments_tested: 0,
            copied_pixels: 0,
        }
    }
}

/// Damage expressed in client-buffer coordinates. Its origin is relative
/// to the client surface, never to the desktop or an output tile.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SurfaceDamage {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

/// A damage rectangle in desktop/output-composition coordinates. This is
/// intentionally distinct from client-buffer-local SurfaceDamage.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DesktopDamage(WindowRect);

/// Converts validated client-local damage into desktop coordinates. Keeping
/// this conversion at the surface/output boundary prevents accidental mixing
/// of local offsets with the compositor's desktop-space damage rectangles.
fn surface_damage_to_desktop(
    client_bounds: WindowRect,
    damage: SurfaceDamage,
) -> Option<WindowRect> {
    if damage.width == 0 || damage.height == 0 {
        return None;
    }
    let right = damage.x.checked_add(damage.width)?;
    let bottom = damage.y.checked_add(damage.height)?;
    if right > client_bounds.width || bottom > client_bounds.height {
        return None;
    }

    Some(WindowRect {
        x: i32::try_from(client_bounds.x as i64 + i64::from(damage.x)).ok()?,
        y: i32::try_from(client_bounds.y as i64 + i64::from(damage.y)).ok()?,
        width: damage.width,
        height: damage.height,
    })
}

fn intersect_rect(left: WindowRect, right: WindowRect) -> Option<WindowRect> {
    let x0 = (left.x as i64).max(right.x as i64);
    let y0 = (left.y as i64).max(right.y as i64);
    let x1 = (left.x as i64)
        .checked_add(left.width as i64)?
        .min((right.x as i64).checked_add(right.width as i64)?);
    let y1 = (left.y as i64)
        .checked_add(left.height as i64)?
        .min((right.y as i64).checked_add(right.height as i64)?);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some(WindowRect {
        x: i32::try_from(x0).ok()?,
        y: i32::try_from(y0).ok()?,
        width: u32::try_from(x1 - x0).ok()?,
        height: u32::try_from(y1 - y0).ok()?,
    })
}

const DENSE_DAMAGE_MIN_REGIONS: usize = 4;
const DENSE_DAMAGE_COVERAGE_NUMERATOR: u128 = 3;
const DENSE_DAMAGE_COVERAGE_DENOMINATOR: u128 = 4;

/// Computes exact covered area for at most 16 clipped rectangles using a
/// bounded y-sweep. Overlapping damage is counted once, not once per input.
fn damage_union_area_within(
    damages: &[Option<WindowRect>; 16],
    bounds: WindowRect,
) -> (u128, usize) {
    let mut rectangles = [(0i64, 0i64, 0i64, 0i64); 16];
    let mut rectangle_count = 0usize;
    let mut y_edges = [0i64; 32];
    let mut y_count = 0usize;

    for damage in damages.iter().flatten().copied() {
        let Some(clipped) = intersect_rect(damage, bounds) else {
            continue;
        };
        let left = i64::from(clipped.x);
        let top = i64::from(clipped.y);
        let Some(right) = left.checked_add(i64::from(clipped.width)) else {
            continue;
        };
        let Some(bottom) = top.checked_add(i64::from(clipped.height)) else {
            continue;
        };
        rectangles[rectangle_count] = (left, top, right, bottom);
        rectangle_count += 1;
        y_edges[y_count] = top;
        y_edges[y_count + 1] = bottom;
        y_count += 2;
    }

    // Small damage sets are common (terminal updates and cursor/window
    // invalidation). For up to three rectangles, exact inclusion-exclusion
    // avoids sorting y edges and repeatedly sorting x intervals per band.
    // The general sweep below remains the bounded path for fragmented damage.
    if rectangle_count <= 3 {
        let area = |rect: (i64, i64, i64, i64)| -> u128 {
            ((rect.2 - rect.0) as u128) * ((rect.3 - rect.1) as u128)
        };
        let intersection_area = |left: (i64, i64, i64, i64), right: (i64, i64, i64, i64)| -> u128 {
            let intersection = (
                left.0.max(right.0),
                left.1.max(right.1),
                left.2.min(right.2),
                left.3.min(right.3),
            );
            if intersection.0 < intersection.2 && intersection.1 < intersection.3 {
                area(intersection)
            } else {
                0
            }
        };
        let mut covered_area = 0u128;
        for rectangle in &rectangles[..rectangle_count] {
            covered_area = covered_area.saturating_add(area(*rectangle));
        }
        for left in 0..rectangle_count {
            for right in left + 1..rectangle_count {
                covered_area = covered_area
                    .saturating_sub(intersection_area(rectangles[left], rectangles[right]));
            }
        }
        if rectangle_count == 3 {
            let first = rectangles[0];
            let second = rectangles[1];
            let third = rectangles[2];
            let triple = (
                first.0.max(second.0).max(third.0),
                first.1.max(second.1).max(third.1),
                first.2.min(second.2).min(third.2),
                first.3.min(second.3).min(third.3),
            );
            if triple.0 < triple.2 && triple.1 < triple.3 {
                covered_area = covered_area.saturating_add(area(triple));
            }
        }
        return (covered_area, rectangle_count);
    }

    y_edges[..y_count].sort_unstable();
    // Overlapping rectangles commonly share top/bottom edges. Collapse
    // duplicates before the sweep so each distinct vertical band is visited
    // once instead of repeatedly scanning zero-height bands.
    let mut unique_y_count = 0usize;
    for edge_index in 0..y_count {
        let edge = y_edges[edge_index];
        if unique_y_count == 0 || y_edges[unique_y_count - 1] != edge {
            y_edges[unique_y_count] = edge;
            unique_y_count += 1;
        }
    }

    let mut covered_area = 0u128;
    let mut intervals = [(0i64, 0i64); 16];

    for band in y_edges[..unique_y_count].windows(2) {
        let top = band[0];
        let bottom = band[1];
        if top >= bottom {
            continue;
        }

        let mut interval_count = 0usize;
        for &(left, rect_top, right, rect_bottom) in &rectangles[..rectangle_count] {
            if rect_top < bottom && top < rect_bottom {
                intervals[interval_count] = (left, right);
                interval_count += 1;
            }
        }
        if interval_count == 0 {
            continue;
        }

        intervals[..interval_count].sort_unstable_by_key(|interval| interval.0);
        let mut span_left = intervals[0].0;
        let mut span_right = intervals[0].1;
        let mut covered_width = 0u128;
        for &(left, right) in &intervals[1..interval_count] {
            if left <= span_right {
                span_right = span_right.max(right);
            } else {
                covered_width = covered_width.saturating_add((span_right - span_left) as u128);
                span_left = left;
                span_right = right;
            }
        }
        covered_width = covered_width.saturating_add((span_right - span_left) as u128);
        covered_area =
            covered_area.saturating_add(covered_width.saturating_mul((bottom - top) as u128));
    }

    (covered_area, rectangle_count)
}

fn append_visible_fragment(
    output: &mut [WindowRect],
    count: &mut usize,
    left: i64,
    top: i64,
    right: i64,
    bottom: i64,
) -> bool {
    if right <= left || bottom <= top {
        return true;
    }
    let Ok(x) = i32::try_from(left) else {
        return false;
    };
    let Ok(y) = i32::try_from(top) else {
        return false;
    };
    let Ok(width) = u32::try_from(right - left) else {
        return false;
    };
    let Ok(height) = u32::try_from(bottom - top) else {
        return false;
    };
    let Some(slot) = output.get_mut(*count) else {
        return false;
    };
    *slot = WindowRect {
        x,
        y,
        width,
        height,
    };
    *count += 1;
    true
}

/// Subtracts one opaque rectangle from a damage fragment, returning up to
/// four disjoint rectangles around the covered intersection.
fn subtract_occluded_rect(
    region: WindowRect,
    occluder: WindowRect,
    output: &mut [WindowRect],
    count: &mut usize,
) -> bool {
    let Some(overlap) = intersect_rect(region, occluder) else {
        return append_visible_fragment(
            output,
            count,
            region.x as i64,
            region.y as i64,
            region.x as i64 + region.width as i64,
            region.y as i64 + region.height as i64,
        );
    };

    let left = region.x as i64;
    let top = region.y as i64;
    let right = left + region.width as i64;
    let bottom = top + region.height as i64;
    let overlap_left = overlap.x as i64;
    let overlap_top = overlap.y as i64;
    let overlap_right = overlap_left + overlap.width as i64;
    let overlap_bottom = overlap_top + overlap.height as i64;

    append_visible_fragment(output, count, left, top, right, overlap_top)
        && append_visible_fragment(output, count, left, overlap_bottom, right, bottom)
        && append_visible_fragment(
            output,
            count,
            left,
            overlap_top,
            overlap_left,
            overlap_bottom,
        )
        && append_visible_fragment(
            output,
            count,
            overlap_right,
            overlap_top,
            right,
            overlap_bottom,
        )
}

/// Invalidates only the portion of a closed window that was visible
/// above all remaining higher-z opaque windows. A bounded overflow falls back
/// to the complete old window bounds, preserving conservative repaint safety.
fn uncovered_close_fragments(
    region: WindowRect,
    occluders: &[WindowRect],
    output: &mut [WindowRect; MAX_VISIBLE_DAMAGE_FRAGMENTS],
) -> Option<usize> {
    let mut fragments = [WindowRect::default(); MAX_VISIBLE_DAMAGE_FRAGMENTS];
    fragments[0] = region;
    let mut count = 1;

    let mut scratch = [WindowRect::default(); MAX_VISIBLE_DAMAGE_FRAGMENTS];
    for &occluder in occluders {
        let mut scratch_count = 0;
        for fragment in fragments[..count].iter().copied() {
            if !subtract_occluded_rect(fragment, occluder, &mut scratch, &mut scratch_count) {
                return None;
            }
        }
        core::mem::swap(&mut fragments, &mut scratch);
        count = scratch_count;
        if count == 0 {
            break;
        }
    }

    output[..count].copy_from_slice(&fragments[..count]);
    Some(count)
}

fn decoration_damage(outer: WindowRect, damage: WindowRect) -> (bool, bool) {
    let titlebar = WindowRect {
        x: outer.x,
        y: outer.y,
        width: outer.width,
        height: outer.height.min(window_abi::WINDOW_TITLEBAR_HEIGHT),
    };
    let titlebar_damaged = intersect_rect(titlebar, damage).is_some();

    const BORDER: u32 = 2;
    let right_x = outer
        .x
        .saturating_add(outer.width.min(i32::MAX as u32) as i32)
        .saturating_sub(BORDER as i32);
    let bottom_y = outer
        .y
        .saturating_add(outer.height.min(i32::MAX as u32) as i32)
        .saturating_sub(BORDER as i32);
    let left_border = WindowRect {
        x: outer.x,
        y: outer.y,
        width: BORDER.min(outer.width),
        height: outer.height,
    };
    let right_border = WindowRect {
        x: right_x,
        y: outer.y,
        width: BORDER.min(outer.width),
        height: outer.height,
    };
    let bottom_border = WindowRect {
        x: outer.x,
        y: bottom_y,
        width: outer.width,
        height: BORDER.min(outer.height),
    };
    let frame_damaged = intersect_rect(left_border, damage).is_some()
        || intersect_rect(right_border, damage).is_some()
        || intersect_rect(bottom_border, damage).is_some();

    (titlebar_damaged, frame_damaged)
}

fn contains_rect(outer: WindowRect, inner: WindowRect) -> bool {
    intersect_rect(outer, inner) == Some(inner)
}

fn union_rect(left: WindowRect, right: WindowRect) -> Option<WindowRect> {
    if left.width == 0 || left.height == 0 {
        return Some(right);
    }
    if right.width == 0 || right.height == 0 {
        return Some(left);
    }
    let x0 = (left.x as i64).min(right.x as i64);
    let y0 = (left.y as i64).min(right.y as i64);
    let x1 = (left.x as i64)
        .checked_add(left.width as i64)?
        .max((right.x as i64).checked_add(right.width as i64)?);
    let y1 = (left.y as i64)
        .checked_add(left.height as i64)?
        .max((right.y as i64).checked_add(right.height as i64)?);
    Some(WindowRect {
        x: i32::try_from(x0).ok()?,
        y: i32::try_from(y0).ok()?,
        width: u32::try_from(x1 - x0).ok()?,
        height: u32::try_from(y1 - y0).ok()?,
    })
}

fn damage_rect_area(rect: WindowRect) -> u128 {
    u128::from(rect.width) * u128::from(rect.height)
}

/// Returns the conservative bounding rectangle and the number of additional
/// pixels it introduces beyond the two input regions' exact union.
fn damage_merge_cost(left: WindowRect, right: WindowRect) -> Option<(u128, WindowRect)> {
    let merged = union_rect(left, right)?;
    let overlap = intersect_rect(left, right)
        .map(damage_rect_area)
        .unwrap_or(0);
    let covered = damage_rect_area(left)
        .saturating_add(damage_rect_area(right))
        .saturating_sub(overlap);
    Some((damage_rect_area(merged).saturating_sub(covered), merged))
}

/// Fast exact-union check for the common non-overflow path. Two rectangles
/// have a rectangular exact union when one contains the other, or when they
/// share the same horizontal/vertical span and their other-axis intervals
/// overlap or touch. Other pairs use the full area calculation when selecting
/// a minimum-overdraw merge at capacity.
fn damage_zero_overdraw_union(left: WindowRect, right: WindowRect) -> Option<WindowRect> {
    if left.width == 0 || left.height == 0 {
        return Some(right);
    }
    if right.width == 0 || right.height == 0 {
        return Some(left);
    }

    let left_right = i64::from(left.x).checked_add(i64::from(left.width))?;
    let right_right = i64::from(right.x).checked_add(i64::from(right.width))?;
    let left_bottom = i64::from(left.y).checked_add(i64::from(left.height))?;
    let right_bottom = i64::from(right.y).checked_add(i64::from(right.height))?;

    // Check containment directly from the already-computed endpoints. Calling
    // intersect_rect twice here repeated checked geometry work on the hottest
    // path, and calculating the bounding union first did work even for L-shapes
    // and disjoint rectangles that cannot be merged without overdraw.
    if left.x <= right.x
        && left.y <= right.y
        && left_right >= right_right
        && left_bottom >= right_bottom
    {
        return Some(left);
    }
    if right.x <= left.x
        && right.y <= left.y
        && right_right >= left_right
        && right_bottom >= left_bottom
    {
        return Some(right);
    }

    let same_horizontal_span = left.x == right.x && left_right == right_right;
    let vertical_intervals_touch =
        i64::from(left.y) <= right_bottom && i64::from(right.y) <= left_bottom;
    let same_vertical_span = left.y == right.y && left_bottom == right_bottom;
    let horizontal_intervals_touch =
        i64::from(left.x) <= right_right && i64::from(right.x) <= left_right;

    if same_horizontal_span && vertical_intervals_touch
        || same_vertical_span && horizontal_intervals_touch
    {
        union_rect(left, right)
    } else {
        None
    }
}

/// Clips and coalesces a bounded damage batch before composition. Only merges
/// pairs whose bounding rectangle adds no pixels beyond their exact union;
/// overlapping L-shapes remain separate to avoid introducing overdraw.
fn normalize_composition_damage(
    damages: &[Option<WindowRect>; 16],
    tile: WindowRect,
) -> ([Option<WindowRect>; 16], usize) {
    let mut output = [None; 16];
    let mut count = 0usize;

    for damage in damages.iter().flatten().copied() {
        let Some(mut merged) = intersect_rect(damage, tile) else {
            continue;
        };
        let mut changed = true;
        while changed {
            changed = false;
            let mut index = 0usize;
            while index < count {
                let Some(existing) = output[index] else {
                    index += 1;
                    continue;
                };
                if let Some(combined) = damage_zero_overdraw_union(existing, merged) {
                    merged = combined;
                    count -= 1;
                    output[index] = output[count];
                    output[count] = None;
                    changed = true;
                } else {
                    index += 1;
                }
            }
        }
        output[count] = Some(merged);
        count += 1;
    }

    (output, count)
}

#[derive(Clone, Copy)]
struct RenderElement {
    slot_index: usize,
    z_order: u64,
    outer_rect: Option<WindowRect>,
    client_rect: Option<WindowRect>,
    visible_fragments: [WindowRect; MAX_VISIBLE_DAMAGE_FRAGMENTS],
    visible_count: usize,
}

impl RenderElement {
    const EMPTY_RECT: WindowRect = WindowRect {
        x: 0,
        y: 0,
        width: 0,
        height: 0,
    };

    const EMPTY: Self = Self {
        slot_index: 0,
        z_order: 0,
        outer_rect: None,
        client_rect: None,
        visible_fragments: [Self::EMPTY_RECT; MAX_VISIBLE_DAMAGE_FRAGMENTS],
        visible_count: 0,
    };
}

#[derive(Clone, Copy)]
struct RenderPlan {
    elements: [RenderElement; window_abi::MAX_WINDOWS_PER_SESSION],
    count: usize,
}

#[derive(Clone, Copy)]
struct PreparedDamageCandidates {
    clipped: WindowRect,
    candidates: [Option<(usize, WindowRect, WindowRect)>; window_abi::MAX_WINDOWS_PER_SESSION],
    candidate_count: usize,
    occlusion_floor: Option<u64>,
}

impl PreparedDamageCandidates {
    const fn new(clipped: WindowRect) -> Self {
        Self {
            clipped,
            candidates: [None; window_abi::MAX_WINDOWS_PER_SESSION],
            candidate_count: 0,
            occlusion_floor: None,
        }
    }
}

impl RenderPlan {
    const fn empty() -> Self {
        Self {
            elements: [RenderElement::EMPTY; window_abi::MAX_WINDOWS_PER_SESSION],
            count: 0,
        }
    }
}

struct WindowSlot {
    generation: u32,
    owner_pid: u64,
    active: bool,
    visible: bool,
    focused: bool,
    rect: WindowRect,
    title: [u8; window_abi::MAX_TITLE_BYTES],
    title_len: usize,
    pixels: Vec<u32>,
    frame_sequence: u64,
    z_order: u64,
}

impl WindowSlot {
    const fn new() -> Self {
        Self {
            generation: 0,
            owner_pid: 0,
            active: false,
            visible: false,
            focused: false,
            rect: WindowRect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
            title: [0; window_abi::MAX_TITLE_BYTES],
            title_len: 0,
            pixels: Vec::new(),
            frame_sequence: 0,
            z_order: 0,
        }
    }

    fn clear(&mut self) {
        self.active = false;
        self.owner_pid = 0;
        self.visible = false;
        self.focused = false;
        self.rect = WindowRect::default();
        self.title.fill(0);
        self.title_len = 0;
        self.pixels = Vec::new();
        self.frame_sequence = 0;
        self.z_order = 0;
    }
}

/// Session-local manager. It owns no kernel framebuffer mapping.
pub struct WindowManager {
    slots: [WindowSlot; window_abi::MAX_WINDOWS_PER_SESSION],
    committed_bytes: usize,
    next_z_order: u64,
    focused: Option<WindowId>,
    damage: Option<DesktopDamage>,
    damage_regions: [Option<DesktopDamage>; 16],
    damage_overflowed: bool,
    render_plan: RefCell<RenderPlan>,
    render_plan_dirty: Cell<bool>,
    composition_stats: Cell<CompositionStats>,
}

impl WindowManager {
    pub const fn new() -> Self {
        Self {
            slots: [
                WindowSlot::new(),
                WindowSlot::new(),
                WindowSlot::new(),
                WindowSlot::new(),
            ],
            committed_bytes: 0,
            next_z_order: 1,
            focused: None,
            damage: None,
            damage_regions: [None; 16],
            damage_overflowed: false,
            render_plan: RefCell::new(RenderPlan::empty()),
            render_plan_dirty: Cell::new(true),
            composition_stats: Cell::new(CompositionStats::zeroed()),
        }
    }

    /// Rebuilds the retained draw-element snapshot and opaque visibility
    /// fragments only after scene mutations. Pixel-buffer damage does not
    /// invalidate geometry, stacking, or occlusion state.
    pub fn prepare_render_plan(&self) -> bool {
        if !self.render_plan_dirty.get() {
            return false;
        }
        let mut plan = RenderPlan::empty();
        for (index, slot) in self.slots.iter().enumerate() {
            if slot.active && slot.visible {
                plan.elements[plan.count] = RenderElement {
                    slot_index: index,
                    z_order: slot.z_order,
                    outer_rect: slot.rect.outer_rect(),
                    client_rect: slot.rect.client_rect(),
                    visible_fragments: [RenderElement::EMPTY_RECT; MAX_VISIBLE_DAMAGE_FRAGMENTS],
                    visible_count: 0,
                };
                plan.count += 1;
            }
        }
        plan.elements[..plan.count]
            .sort_unstable_by_key(|element| (element.z_order, element.slot_index));

        // Window geometry and z-order are stable until the next scene
        // mutation. Resolve opaque occlusion once here rather than repeating
        // rectangle subtraction for every damage region on every frame.
        for index in 0..plan.count {
            let Some(bounds) = plan.elements[index].outer_rect else {
                continue;
            };
            let mut fragments = [RenderElement::EMPTY_RECT; MAX_VISIBLE_DAMAGE_FRAGMENTS];
            let mut scratch = [RenderElement::EMPTY_RECT; MAX_VISIBLE_DAMAGE_FRAGMENTS];
            fragments[0] = bounds;
            let mut fragment_count = 1usize;
            let mut overflowed = false;

            for above in &plan.elements[index + 1..plan.count] {
                let Some(occluder) = above.outer_rect else {
                    continue;
                };
                let mut scratch_count = 0usize;
                for fragment in fragments[..fragment_count].iter().copied() {
                    if !subtract_occluded_rect(fragment, occluder, &mut scratch, &mut scratch_count)
                    {
                        overflowed = true;
                        break;
                    }
                }
                if overflowed {
                    break;
                }
                core::mem::swap(&mut fragments, &mut scratch);
                fragment_count = scratch_count;
                if fragment_count == 0 {
                    break;
                }
            }

            if overflowed {
                // Preserve correctness if fragmentation exceeds the fixed
                // budget. Higher-z elements are still drawn afterwards.
                fragments[0] = bounds;
                fragment_count = 1;
            }
            plan.elements[index].visible_fragments = fragments;
            plan.elements[index].visible_count = fragment_count;
        }

        *self.render_plan.borrow_mut() = plan;
        self.render_plan_dirty.set(false);
        true
    }

    fn cached_render_plan(&self) -> Ref<'_, RenderPlan> {
        self.prepare_render_plan();
        self.render_plan.borrow()
    }

    /// Returns and resets compositor work counters accumulated since the
    /// previous snapshot. This is diagnostic state, not scene authority.
    pub fn take_composition_stats(&self) -> CompositionStats {
        self.composition_stats.replace(CompositionStats::default())
    }

    fn record_composition_stats(&self, delta: CompositionStats) {
        let mut stats = self.composition_stats.get();
        stats.windows_examined = stats
            .windows_examined
            .saturating_add(delta.windows_examined);
        stats.damage_candidates = stats
            .damage_candidates
            .saturating_add(delta.damage_candidates);
        stats.occluded_candidates = stats
            .occluded_candidates
            .saturating_add(delta.occluded_candidates);
        stats.visible_fragments_tested = stats
            .visible_fragments_tested
            .saturating_add(delta.visible_fragments_tested);
        stats.copied_pixels = stats.copied_pixels.saturating_add(delta.copied_pixels);
        self.composition_stats.set(stats);
    }

    pub const fn window_count(&self) -> usize {
        let mut count = 0;
        let mut index = 0;
        while index < self.slots.len() {
            if self.slots[index].active {
                count += 1;
            }
            index += 1;
        }
        count
    }

    pub const fn committed_bytes(&self) -> usize {
        self.committed_bytes
    }

    pub const fn focused(&self) -> Option<WindowId> {
        self.focused
    }

    pub const fn pending_damage(&self) -> Option<WindowRect> {
        match self.damage {
            Some(damage) => Some(damage.0),
            None => None,
        }
    }

    pub const fn pending_damage_regions(&self) -> [Option<WindowRect>; 16] {
        let mut output = [None; 16];
        let mut index = 0;
        while index < self.damage_regions.len() {
            output[index] = match self.damage_regions[index] {
                Some(damage) => Some(damage.0),
                None => None,
            };
            index += 1;
        }
        output
    }

    /// True only when the aggregate damage bounds cannot be represented;
    /// the compositor must conservatively repaint the complete output tile.
    pub const fn pending_damage_overflowed(&self) -> bool {
        self.damage_overflowed
    }

    /// Returns whether any bounded desktop-space damage intersects an output tile.
    /// This cheap predicate avoids running the exact-union planner for empty tiles.
    pub fn output_damage_intersects_tile(
        &self,
        damages: &[Option<WindowRect>; 16],
        tile: WindowRect,
    ) -> bool {
        damages
            .iter()
            .flatten()
            .copied()
            .any(|damage| intersect_rect(damage, tile).is_some())
    }

    /// Selects between the exact region list and a full output-tile repaint.
    /// Dense damage is promoted only when at least four distinct normalized
    /// regions cover 75% of the tile. Duplicate or exactly mergeable inputs
    /// cannot spuriously trigger promotion. The fixed y-sweep computes true
    /// union coverage; the policy remains subject to end-to-end calibration.
    pub fn plan_output_damage(
        &self,
        damages: &[Option<WindowRect>; 16],
        tile: WindowRect,
    ) -> OutputDamagePlan {
        // Normalize exact-union inputs before the y-sweep. Duplicate,
        // contained, and zero-overdraw adjacent regions otherwise add repeated
        // bands and interval sorting without changing covered pixels. Keep the
        // raw clipped input count separately for diagnostics and policy tests.
        let (normalized, normalized_count) = normalize_composition_damage(damages, tile);
        let input_region_count = damages
            .iter()
            .flatten()
            .filter(|damage| intersect_rect(**damage, tile).is_some())
            .count();
        let (covered_area, _) = damage_union_area_within(&normalized, tile);
        let tile_area = u128::from(tile.width).saturating_mul(u128::from(tile.height));
        let dense = normalized_count >= DENSE_DAMAGE_MIN_REGIONS
            && tile_area != 0
            && covered_area.saturating_mul(DENSE_DAMAGE_COVERAGE_DENOMINATOR)
                >= tile_area.saturating_mul(DENSE_DAMAGE_COVERAGE_NUMERATOR);
        if dense {
            let mut planned = [None; 16];
            planned[0] = Some(tile);
            OutputDamagePlan {
                regions: planned,
                promoted_to_full_tile: true,
                input_region_count,
                input_pixels: covered_area as u64,
            }
        } else {
            // Clip and coalesce once in the planner. The desktop compositor
            // consumes this prepared list directly for each output tile,
            // avoiding a second normalization pass immediately before scene
            // traversal.
            OutputDamagePlan {
                regions: normalized,
                promoted_to_full_tile: false,
                input_region_count,
                input_pixels: covered_area as u64,
            }
        }
    }

    pub fn invalidate(&mut self, rect: WindowRect) {
        if rect.width == 0 || rect.height == 0 {
            return;
        }
        match self.damage {
            Some(current) => {
                if let Some(union) = union_rect(current.0, rect) {
                    self.damage = Some(DesktopDamage(union));
                } else {
                    // The diagnostic aggregate cannot represent this union.
                    // Preserve the region list, but force a full output repaint
                    // so no caller can mistake a partial aggregate for safety.
                    self.damage_overflowed = true;
                }
            }
            None => self.damage = Some(DesktopDamage(rect)),
        }

        // Keep damage regions separate unless their bounding union is exact.
        // This avoids repainting empty corners between overlapping L-shaped
        // updates as well as corridors between distant window positions.
        let mut merged = rect;
        let mut changed = true;
        while changed {
            changed = false;
            for region in &mut self.damage_regions {
                let Some(existing) = *region else {
                    continue;
                };
                if let Some(union) = damage_zero_overdraw_union(existing.0, merged) {
                    // Merge only when the bounding rectangle adds no pixels
                    // beyond the exact union. L-shaped overlap remains as
                    // separate damage to avoid repainting its empty corner.
                    merged = union;
                    *region = None;
                    changed = true;
                }
            }
        }
        if let Some(slot) = self.damage_regions.iter_mut().find(|slot| slot.is_none()) {
            *slot = Some(DesktopDamage(merged));
        } else {
            // Keep the fixed region budget without discarding sparse damage.
            // Merge the pair with the least bounding-box overdraw; the
            // resulting rectangle still conservatively covers both regions.
            let mut candidates = [WindowRect::default(); 17];
            let mut candidate_count = 0;
            for region in self.damage_regions.iter().flatten().copied() {
                candidates[candidate_count] = region.0;
                candidate_count += 1;
            }
            candidates[candidate_count] = merged;
            candidate_count += 1;

            let mut best: Option<(u128, usize, usize, WindowRect)> = None;
            for left in 0..candidate_count {
                for right in left + 1..candidate_count {
                    let Some((added_area, union)) =
                        damage_merge_cost(candidates[left], candidates[right])
                    else {
                        continue;
                    };
                    if best.is_none_or(|(best_area, _, _, _)| added_area < best_area) {
                        best = Some((added_area, left, right, union));
                    }
                }
            }

            if let Some((_, keep, remove, union)) = best {
                let mut coalesced = [None; 16];
                let mut output_count = 0;
                let mut merged_index = 0;
                for index in 0..candidate_count {
                    if index == remove {
                        continue;
                    }
                    if index == keep {
                        merged_index = output_count;
                        coalesced[output_count] = Some(DesktopDamage(union));
                    } else {
                        coalesced[output_count] = Some(DesktopDamage(candidates[index]));
                    }
                    output_count += 1;
                }

                // The selected bounding box may now touch or overlap another
                // region. Fold every representable zero-overdraw neighbor into
                // it so the fixed list remains normalized after overflow.
                let mut changed = true;
                while changed {
                    changed = false;
                    let mut index = 0;
                    while index < output_count {
                        if index == merged_index {
                            index += 1;
                            continue;
                        }
                        let Some(existing) = coalesced[index] else {
                            index += 1;
                            continue;
                        };
                        let Some(current) = coalesced[merged_index] else {
                            break;
                        };
                        if let Some(combined) = damage_zero_overdraw_union(existing.0, current.0) {
                            coalesced[merged_index] = Some(DesktopDamage(combined));
                            output_count -= 1;
                            coalesced[index] = coalesced[output_count];
                            coalesced[output_count] = None;
                            if merged_index == output_count {
                                merged_index = index;
                            }
                            changed = true;
                            continue;
                        }
                        index += 1;
                    }
                }
                self.damage_regions = coalesced;
            } else {
                // If no pair has a representable union, preserve correctness
                // with the existing conservative full-output-tile fallback.
                self.damage_regions = [None; 16];
                self.damage_overflowed = true;
            }
        }
    }

    pub fn clear_damage(&mut self) {
        self.damage = None;
        self.damage_regions = [None; 16];
        self.damage_overflowed = false;
    }

    fn invalidate_uncovered_window(&mut self, rect: WindowRect, removed_z_order: u64) {
        let Some(outer) = rect.outer_rect() else {
            return;
        };

        let mut occluders = [WindowRect::default(); window_abi::MAX_WINDOWS_PER_SESSION];
        let mut occluder_count = 0;
        let mut invalid_occluder = false;
        for slot in &self.slots {
            if !slot.active || !slot.visible || slot.z_order <= removed_z_order {
                continue;
            }
            let Some(occluder) = slot.rect.outer_rect() else {
                // Invalid live geometry must never cause under-invalidation.
                invalid_occluder = true;
                break;
            };
            occluders[occluder_count] = occluder;
            occluder_count += 1;
        }
        if invalid_occluder {
            self.invalidate(outer);
            return;
        }

        let mut fragments = [WindowRect::default(); MAX_VISIBLE_DAMAGE_FRAGMENTS];
        let Some(fragment_count) =
            uncovered_close_fragments(outer, &occluders[..occluder_count], &mut fragments)
        else {
            self.invalidate(outer);
            return;
        };
        for fragment in fragments.into_iter().take(fragment_count) {
            self.invalidate(fragment);
        }
    }

    fn invalidate_title(&mut self, rect: WindowRect) {
        self.invalidate(WindowRect {
            height: rect.height.min(window_abi::WINDOW_TITLEBAR_HEIGHT),
            ..rect
        });
    }

    fn invalidate_focus_decorations(&mut self, rect: WindowRect) {
        let Some(outer) = rect.outer_rect() else {
            return;
        };
        const BORDER: u32 = 2;
        let border_width = BORDER.min(outer.width);
        let border_height = BORDER.min(outer.height);
        let inner_width = outer.width.saturating_sub(border_width.saturating_mul(2));
        if inner_width != 0 {
            let inner_x = outer.x.saturating_add(border_width as i32);
            // Keep the titlebar interior disjoint from the side borders. The
            // bounded damage accumulator can then preserve these narrow strips
            // instead of coalescing them into a full-window bounding box.
            self.invalidate(WindowRect {
                x: inner_x,
                y: outer.y,
                width: inner_width,
                height: outer.height.min(window_abi::WINDOW_TITLEBAR_HEIGHT),
            });
            let bottom_y = outer
                .y
                .saturating_add(outer.height.min(i32::MAX as u32) as i32)
                .saturating_sub(border_height as i32);
            self.invalidate(WindowRect {
                x: inner_x,
                y: bottom_y,
                width: inner_width,
                height: border_height,
            });
        }
        let right_x = outer
            .x
            .saturating_add(outer.width.min(i32::MAX as u32) as i32)
            .saturating_sub(border_width as i32);
        self.invalidate(WindowRect {
            x: outer.x,
            y: outer.y,
            width: border_width,
            height: outer.height,
        });
        self.invalidate(WindowRect {
            x: right_x,
            y: outer.y,
            width: border_width,
            height: outer.height,
        });
    }

    fn invalidate_window(&mut self, rect: WindowRect) {
        if let Some(outer) = rect.outer_rect() {
            self.invalidate(outer);
        }
    }

    fn slot(&self, id: WindowId) -> Result<&WindowSlot, i64> {
        let slot = self.slots.get(id.slot()).ok_or(-9i64)?;
        if !slot.active || slot.generation != id.generation() {
            return Err(-9);
        }
        Ok(slot)
    }

    fn slot_mut(&mut self, id: WindowId) -> Result<&mut WindowSlot, i64> {
        let slot = self.slots.get_mut(id.slot()).ok_or(-9i64)?;
        if !slot.active || slot.generation != id.generation() {
            return Err(-9);
        }
        Ok(slot)
    }

    fn allocate_z_order(&mut self) -> Result<u64, i64> {
        let current = self.next_z_order;
        self.next_z_order = self.next_z_order.checked_add(1).ok_or(-75i64)?;
        Ok(current)
    }

    /// Creates a window only after all geometry, title, quota, and allocation
    /// checks succeed. Existing windows are untouched on failure.
    /// Test/internal creation without a process identity.
    pub fn create(&mut self, rect: WindowRect, title: &[u8]) -> Result<WindowId, i64> {
        self.create_inner(0, rect, title)
    }

    /// Creates the unique top-level window owned by a live application PID.
    pub fn create_for_process(
        &mut self,
        owner_pid: u64,
        rect: WindowRect,
        title: &[u8],
    ) -> Result<WindowId, i64> {
        if owner_pid == 0
            || self
                .slots
                .iter()
                .any(|slot| slot.active && slot.owner_pid == owner_pid)
        {
            return Err(-13);
        }
        self.create_inner(owner_pid, rect, title)
    }

    /// Creates a process-owned window immediately below the current focused
    /// window. This is used for background clients that must not cover the
    /// application selected for initial focus.
    pub fn create_for_process_background(
        &mut self,
        owner_pid: u64,
        rect: WindowRect,
        title: &[u8],
    ) -> Result<WindowId, i64> {
        let focused = self.focused;
        if let Some(focused) = focused {
            self.slot(focused)?;
        }
        let id = self.create_for_process(owner_pid, rect, title)?;
        let Some(focused) = focused else {
            return Ok(id);
        };
        let focused_slot = focused.slot();

        let mut ordered = [(0usize, 0u64); window_abi::MAX_WINDOWS_PER_SESSION];
        let mut count = 0;
        for (index, slot) in self.slots.iter().enumerate() {
            if slot.active && index != id.slot() {
                ordered[count] = (index, slot.z_order);
                count += 1;
            }
        }

        // The session has at most four windows, so a bounded insertion sort
        // keeps this operation allocation-free and deterministic.
        for index in 1..count {
            let item = ordered[index];
            let mut cursor = index;
            while cursor > 0 && ordered[cursor - 1].1 > item.1 {
                ordered[cursor] = ordered[cursor - 1];
                cursor -= 1;
            }
            ordered[cursor] = item;
        }

        let mut next_z_order = 1u64;
        for &(index, _) in &ordered[..count] {
            if index == focused_slot {
                self.slots[id.slot()].z_order = next_z_order;
                next_z_order += 1;
            }
            self.slots[index].z_order = next_z_order;
            next_z_order += 1;
        }
        self.next_z_order = next_z_order;
        Ok(id)
    }

    fn create_inner(
        &mut self,
        owner_pid: u64,
        rect: WindowRect,
        title: &[u8],
    ) -> Result<WindowId, i64> {
        let bytes = rect.pixel_bytes().ok_or(-22i64)?;
        if !window_abi::title_valid(title) {
            return Err(-22);
        }
        if !window_abi::session_quota_allows(self.committed_bytes, bytes) {
            return Err(-12);
        }
        let index = self
            .slots
            .iter()
            .position(|slot| !slot.active)
            .ok_or(-24i64)?;
        let generation = self.slots[index].generation.checked_add(1).ok_or(-75i64)?;
        let pixels_count = bytes / 4;
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(pixels_count).map_err(|_| -12i64)?;
        pixels.resize(pixels_count, BACKGROUND);
        let z_order = self.allocate_z_order()?;

        let slot = &mut self.slots[index];
        slot.generation = generation;
        slot.owner_pid = owner_pid;
        slot.active = true;
        slot.visible = true;
        slot.focused = false;
        slot.rect = rect;
        slot.title.fill(0);
        slot.title[..title.len()].copy_from_slice(title);
        slot.title_len = title.len();
        slot.pixels = pixels;
        slot.frame_sequence = 0;
        slot.z_order = z_order;
        self.committed_bytes += bytes;
        self.render_plan_dirty.set(true);
        self.invalidate_window(rect);
        Ok(WindowId::new(index as u32, generation).ok_or(-5i64)?)
    }

    pub fn owner(&self, id: WindowId) -> Result<u64, i64> {
        Ok(self.slot(id)?.owner_pid)
    }

    /// Returns validated desktop-space geometry for a live window.
    pub fn rect(&self, id: WindowId) -> Result<WindowRect, i64> {
        Ok(self.slot(id)?.rect)
    }

    fn authorize_owner(&self, id: WindowId, sender_pid: u64) -> Result<(), i64> {
        if sender_pid == 0 || self.slot(id)?.owner_pid != sender_pid {
            return Err(-13);
        }
        Ok(())
    }

    pub fn set_title_for_process(
        &mut self,
        sender_pid: u64,
        id: WindowId,
        title: &[u8],
    ) -> Result<(), i64> {
        self.authorize_owner(id, sender_pid)?;
        self.set_title(id, title)
    }

    pub fn present_for_process(
        &mut self,
        sender_pid: u64,
        id: WindowId,
        sequence: u64,
        pixels: &[u32],
        damage: (u32, u32, u32, u32),
    ) -> Result<(), i64> {
        self.authorize_owner(id, sender_pid)?;
        self.present_damage(id, sequence, pixels, damage)
    }

    pub fn close_owned(&mut self, sender_pid: u64, id: WindowId) -> Result<(), i64> {
        self.authorize_owner(id, sender_pid)?;
        self.close(id)
    }

    /// Removes every window belonging to a process. This is idempotent and
    /// makes process-exit cleanup independent of client cooperation.
    pub fn close_process(&mut self, owner_pid: u64) -> Result<usize, i64> {
        if owner_pid == 0 {
            return Err(-22);
        }
        let mut ids = [None; window_abi::MAX_WINDOWS_PER_SESSION];
        let mut count = 0;
        for (index, slot) in self.slots.iter().enumerate() {
            if slot.active && slot.owner_pid == owner_pid {
                ids[count] = WindowId::new(index as u32, slot.generation);
                count += 1;
            }
        }
        for id in ids.into_iter().flatten() {
            self.close(id)?;
        }
        Ok(count)
    }

    pub fn close(&mut self, id: WindowId) -> Result<(), i64> {
        let slot = self.slot(id)?;
        let old_rect = slot.rect;
        let old_z_order = slot.z_order;
        let was_visible = slot.visible;
        let bytes = slot.pixels.len().checked_mul(4).ok_or(-75i64)?;
        let remaining_bytes = self.committed_bytes.checked_sub(bytes).ok_or(-5i64)?;
        let was_focused = self.focused == Some(id);
        self.slots[id.slot()].clear();
        self.render_plan_dirty.set(true);
        if was_visible {
            self.invalidate_uncovered_window(old_rect, old_z_order);
        }
        self.committed_bytes = remaining_bytes;
        if was_focused {
            self.focused = None;
            let mut candidate: Option<(u64, WindowId)> = None;
            for (index, slot) in self.slots.iter().enumerate() {
                if slot.active && slot.visible {
                    let id = WindowId::new(index as u32, slot.generation).ok_or(-5i64)?;
                    if candidate.map_or(true, |(z, _)| slot.z_order > z) {
                        candidate = Some((slot.z_order, id));
                    }
                }
            }
            if let Some((_, next)) = candidate {
                // The selected replacement is already the highest-z visible
                // window. Closing the focused topmost window does not change
                // the remaining stacking order, so only its titlebar needs
                // repainting for the focus-color transition.
                let rect = {
                    let slot = self.slot_mut(next)?;
                    slot.focused = true;
                    slot.rect
                };
                self.focused = Some(next);
                self.invalidate_focus_decorations(rect);
            }
        }
        Ok(())
    }

    /// Resizes transactionally: allocate and validate replacement storage
    /// before swapping out the currently visible frame.
    pub fn resize(&mut self, id: WindowId, rect: WindowRect) -> Result<(), i64> {
        self.slot(id)?;
        let new_bytes = rect.pixel_bytes().ok_or(-22i64)?;
        let old_bytes = self.slots[id.slot()]
            .pixels
            .len()
            .checked_mul(4)
            .ok_or(-75i64)?;
        let base = self.committed_bytes.checked_sub(old_bytes).ok_or(-5i64)?;
        if !window_abi::session_quota_allows(base, new_bytes) {
            return Err(-12);
        }
        let old_rect = self.slots[id.slot()].rect;
        let next_sequence = self.slots[id.slot()]
            .frame_sequence
            .checked_add(1)
            .ok_or(-75i64)?;
        let mut replacement = Vec::new();
        replacement
            .try_reserve_exact(new_bytes / 4)
            .map_err(|_| -12i64)?;
        replacement.resize(new_bytes / 4, BACKGROUND);
        let slot = &mut self.slots[id.slot()];
        slot.pixels = replacement;
        slot.rect = rect;
        slot.frame_sequence = next_sequence;
        self.committed_bytes = base + new_bytes;
        self.render_plan_dirty.set(true);
        self.invalidate_window(old_rect);
        self.invalidate_window(rect);
        Ok(())
    }

    pub fn move_to(&mut self, id: WindowId, x: i32, y: i32) -> Result<(), i64> {
        let old = self.slot(id)?.rect;
        let rect = WindowRect { x, y, ..old };
        if !rect.valid() {
            return Err(-22);
        }
        self.slot_mut(id)?.rect = rect;
        self.render_plan_dirty.set(true);
        self.invalidate_window(old);
        self.invalidate_window(rect);
        Ok(())
    }

    /// Moves a window fully inside the current display bounds. The caller
    /// receives both rectangles so the compositor can damage old and new
    /// regions in the same frame.
    pub fn move_clamped(
        &mut self,
        id: WindowId,
        requested_x: i32,
        requested_y: i32,
        screen_width: u32,
        screen_height: u32,
    ) -> Result<(WindowRect, WindowRect), i64> {
        let slot = self.slot(id)?;
        let outer_height = slot
            .rect
            .height
            .checked_add(window_abi::WINDOW_TITLEBAR_HEIGHT)
            .ok_or(-22i64)?;
        if screen_width == 0
            || screen_height == 0
            || slot.rect.width > screen_width
            || outer_height > screen_height
            || screen_width > i32::MAX as u32
            || screen_height > i32::MAX as u32
        {
            return Err(-22);
        }
        let old = slot.rect;
        let max_x = (screen_width - old.width) as i32;
        let max_y = (screen_height - outer_height) as i32;
        let new = WindowRect {
            x: requested_x.clamp(0, max_x),
            y: requested_y.clamp(0, max_y),
            ..old
        };
        self.slot_mut(id)?.rect = new;
        self.render_plan_dirty.set(true);
        self.invalidate_window(old);
        self.invalidate_window(new);
        Ok((old, new))
    }

    /// Resizes to the exact client dimensions requested by a ResizeAck.
    ///
    /// Unlike resize_clamped(), this rejects dimensions that would be clamped
    /// to the display instead of silently creating a server/client size mismatch.
    /// The window position may still be clamped to keep its outer frame visible.
    pub fn resize_exact(
        &mut self,
        id: WindowId,
        requested_width: u32,
        requested_height: u32,
        screen_width: u32,
        screen_height: u32,
    ) -> Result<(WindowRect, WindowRect), i64> {
        let max_client_height = screen_height
            .checked_sub(window_abi::WINDOW_TITLEBAR_HEIGHT)
            .ok_or(-22i64)?;
        if requested_width < window_abi::MIN_WINDOW_WIDTH
            || requested_width > screen_width
            || requested_height < window_abi::MIN_WINDOW_HEIGHT
            || requested_height > max_client_height
        {
            return Err(-22);
        }
        self.resize_clamped(
            id,
            requested_width,
            requested_height,
            screen_width,
            screen_height,
        )
    }

    /// Resizes within display bounds and the per-window/session storage caps.
    /// Allocation and accounting remain transactional through resize().
    pub fn resize_clamped(
        &mut self,
        id: WindowId,
        requested_width: u32,
        requested_height: u32,
        screen_width: u32,
        screen_height: u32,
    ) -> Result<(WindowRect, WindowRect), i64> {
        let minimum_outer_height = window_abi::MIN_WINDOW_HEIGHT
            .checked_add(window_abi::WINDOW_TITLEBAR_HEIGHT)
            .ok_or(-22i64)?;
        if screen_width < window_abi::MIN_WINDOW_WIDTH
            || screen_height < minimum_outer_height
            || screen_width > i32::MAX as u32
            || screen_height > i32::MAX as u32
            || requested_width == 0
            || requested_height == 0
        {
            return Err(-22);
        }
        let old = self.slot(id)?.rect;
        let width = requested_width.clamp(window_abi::MIN_WINDOW_WIDTH, screen_width);
        let max_client_height = screen_height - window_abi::WINDOW_TITLEBAR_HEIGHT;
        let height = requested_height.clamp(window_abi::MIN_WINDOW_HEIGHT, max_client_height);
        let outer_height = height + window_abi::WINDOW_TITLEBAR_HEIGHT;
        let x = old.x.clamp(0, (screen_width - width) as i32);
        let y = old.y.clamp(0, (screen_height - outer_height) as i32);
        let new = WindowRect {
            x,
            y,
            width,
            height,
        };
        self.resize(id, new)?;
        Ok((old, new))
    }

    pub fn set_title(&mut self, id: WindowId, title: &[u8]) -> Result<(), i64> {
        if !window_abi::title_valid(title) {
            return Err(-22);
        }
        let current = self.slot(id)?;
        if current.title_len == title.len() && &current.title[..current.title_len] == title {
            return Ok(());
        }
        let rect = current.rect;
        let slot = self.slot_mut(id)?;
        slot.title.fill(0);
        slot.title[..title.len()].copy_from_slice(title);
        slot.title_len = title.len();
        self.invalidate_title(rect);
        Ok(())
    }

    pub fn title(&self, id: WindowId) -> Result<&str, i64> {
        let slot = self.slot(id)?;
        core::str::from_utf8(&slot.title[..slot.title_len]).map_err(|_| -5)
    }

    pub fn set_visible(&mut self, id: WindowId, visible: bool) -> Result<(), i64> {
        let revoke_focus = !visible && self.focused == Some(id);
        let rect = self.slot(id)?.rect;
        self.slot_mut(id)?.visible = visible;
        self.render_plan_dirty.set(true);
        self.invalidate_window(rect);
        if revoke_focus {
            self.slots[id.slot()].focused = false;
            self.focused = None;
        }
        Ok(())
    }

    pub fn focus(&mut self, id: WindowId) -> Result<(), i64> {
        let new_rect = self.slot(id)?.rect;
        if !self.slots[id.slot()].visible {
            return Err(-13);
        }
        // The focused window is already topmost by construction. Repeated
        // focus notifications must not consume z-order values or invalidate
        // the retained render plan and framebuffer.
        if self.focused == Some(id)
            && self.slots.iter().all(|slot| {
                !slot.active || !slot.visible || slot.z_order <= self.slots[id.slot()].z_order
            })
        {
            return Ok(());
        }
        let old_rect = self
            .focused
            .and_then(|previous| self.slot(previous).ok().map(|slot| slot.rect));
        let z_order = self.allocate_z_order()?;
        if let Some(previous) = self.focused {
            if let Ok(slot) = self.slot_mut(previous) {
                slot.focused = false;
            }
        }
        let slot = self.slot_mut(id)?;
        slot.focused = true;
        slot.z_order = z_order;
        self.focused = Some(id);
        self.render_plan_dirty.set(true);
        // Raising a window changes which client pixels are visible throughout
        // both window bounds, not only the title bars. Recompose the complete
        // affected area in the new z-order to avoid stale overlapping content.
        if let Some(rect) = old_rect {
            self.invalidate_window(rect);
        }
        self.invalidate_window(new_rect);
        Ok(())
    }

    /// Cycles focus through visible windows in their current z-order.
    pub fn cycle_focus(&mut self) -> Option<WindowId> {
        let focused_z = self
            .focused
            .and_then(|id| self.slot(id).ok().map(|slot| slot.z_order));
        let mut next: Option<(usize, u64)> = None;
        let mut first: Option<(usize, u64)> = None;
        for (index, slot) in self.slots.iter().enumerate() {
            if !slot.active || !slot.visible {
                continue;
            }
            if first.is_none_or(|(_, z_order)| slot.z_order < z_order) {
                first = Some((index, slot.z_order));
            }
            if focused_z.is_some_and(|current| slot.z_order > current)
                && next.is_none_or(|(_, z_order)| slot.z_order < z_order)
            {
                next = Some((index, slot.z_order));
            }
        }
        let (index, _) = next.or(first)?;
        let id = WindowId::new(index as u32, self.slots[index].generation)?;
        self.focus(id).ok()?;
        Some(id)
    }

    /// Accepts a complete client frame. The sequence must increase exactly
    /// once, preventing stale or replayed frame submissions.
    pub fn present(&mut self, id: WindowId, sequence: u64, pixels: &[u32]) -> Result<(), i64> {
        let (width, height) = {
            let slot = self.slot(id)?;
            (slot.rect.width, slot.rect.height)
        };
        self.present_damage(id, sequence, pixels, (0, 0, width, height))
    }

    /// Copies only the validated damage rectangle from a complete client
    /// buffer. The last accepted frame remains intact on every validation
    /// failure; callers can acknowledge only after this returns success.
    pub fn present_damage(
        &mut self,
        id: WindowId,
        sequence: u64,
        pixels: &[u32],
        damage: (u32, u32, u32, u32),
    ) -> Result<(), i64> {
        let slot = self.slot_mut(id)?;
        if sequence == 0 || sequence != slot.frame_sequence.checked_add(1).ok_or(-75i64)? {
            return Err(-22);
        }
        if pixels.len() != slot.pixels.len() {
            return Err(-22);
        }
        let (x, y, width, height) = damage;
        if width == 0
            || height == 0
            || x.checked_add(width)
                .is_none_or(|right| right > slot.rect.width)
            || y.checked_add(height)
                .is_none_or(|bottom| bottom > slot.rect.height)
        {
            return Err(-22);
        }
        let rect = slot.rect;
        let client_rect = rect.client_rect().ok_or(-22i64)?;
        let stride = slot.rect.width as usize;
        let x = x as usize;
        let y = y as usize;
        let width = width as usize;
        let height = height as usize;
        // Resolve every coordinate conversion before mutating the retained
        // surface or advancing its frame sequence. An unrepresentable
        // desktop-space rectangle must leave the previously accepted frame
        // completely intact.
        let damage_rect = surface_damage_to_desktop(
            client_rect,
            SurfaceDamage {
                x: x as u32,
                y: y as u32,
                width: width as u32,
                height: height as u32,
            },
        )
        .ok_or(-22i64)?;
        if x == 0 && width == stride {
            let start = y * stride;
            let count = height * stride;
            let end = start + count;
            slot.pixels[start..end].copy_from_slice(&pixels[start..end]);
            // Shared client memory is untrusted. Normalize XRGB8888 once when
            // accepting the frame instead of masking on every recomposition.
            for pixel in &mut slot.pixels[start..end] {
                *pixel &= 0x00FF_FFFF;
            }
        } else {
            // Damage bounds and the complete buffer length were validated
            // above. Resolve the first row once, then advance both buffers by
            // their shared stride instead of multiplying each row index.
            let mut start = y * stride + x;
            for row in 0..height {
                let end = start + width;
                slot.pixels[start..end].copy_from_slice(&pixels[start..end]);
                for pixel in &mut slot.pixels[start..end] {
                    *pixel &= 0x00FF_FFFF;
                }
                if row + 1 < height {
                    start += stride;
                }
            }
        }
        slot.frame_sequence = sequence;
        let slot_index = id.slot();
        // Surface-local damage is committed even when the window is hidden or
        // fully occluded. When the retained scene is current, propagate only
        // fragments that can affect the final output. If scene geometry is
        // dirty, defer plan construction to the measured render boundary and
        // conservatively retain the submitted rectangle for this frame.
        let mut output_damage = [WindowRect::default(); MAX_VISIBLE_DAMAGE_FRAGMENTS];
        let mut output_damage_count = 0usize;
        if self.render_plan_dirty.get() {
            output_damage[0] = damage_rect;
            output_damage_count = 1;
        } else {
            let plan = self.render_plan.borrow();
            if let Some(element) = plan.elements[..plan.count]
                .iter()
                .find(|element| element.slot_index == slot_index)
            {
                for fragment in element.visible_fragments[..element.visible_count]
                    .iter()
                    .copied()
                {
                    if let Some(visible) = intersect_rect(damage_rect, fragment) {
                        output_damage[output_damage_count] = visible;
                        output_damage_count += 1;
                    }
                }
            }
        }
        for damage in output_damage[..output_damage_count].iter().copied() {
            self.invalidate(damage);
        }
        Ok(())
    }

    pub fn frame_sequence(&self, id: WindowId) -> Result<u64, i64> {
        Ok(self.slot(id)?.frame_sequence)
    }

    /// Returns the topmost visible window at a desktop-space coordinate.
    pub fn hit_test(&self, x: i32, y: i32) -> Option<WindowId> {
        let mut candidate: Option<(u64, WindowId)> = None;
        for (index, slot) in self.slots.iter().enumerate() {
            if !slot.active || !slot.visible || !slot.rect.contains_window(x, y) {
                continue;
            }
            let id = WindowId::new(index as u32, slot.generation)?;
            if candidate.map_or(true, |(z, _)| slot.z_order > z) {
                candidate = Some((slot.z_order, id));
            }
        }
        candidate.map(|(_, id)| id)
    }

    /// Software-composites visible client buffers in ascending z-order.
    /// Window coordinates are clipped by the destination canvas.
    pub fn composite(&self, output: &mut Canvas) {
        self.composite_region(output, 0, 0);
    }

    /// Composites one output tile in global desktop coordinates.
    pub fn composite_region(&self, output: &mut Canvas, origin_x: i32, origin_y: i32) {
        let full_tile = WindowRect {
            x: origin_x,
            y: origin_y,
            width: output.width().min(u32::MAX as usize) as u32,
            height: output.height().min(u32::MAX as usize) as u32,
        };
        let _ = self.composite_region_damage(output, origin_x, origin_y, full_tile);
    }

    /// Repaints one damage region using a stable z-order snapshot.
    pub fn composite_region_damage(
        &self,
        output: &mut Canvas,
        origin_x: i32,
        origin_y: i32,
        damage: WindowRect,
    ) -> Option<WindowRect> {
        let plan = self.cached_render_plan();
        self.composite_region_damage_ordered(
            output,
            origin_x,
            origin_y,
            damage,
            &plan.elements[..plan.count],
        )
    }

    /// Repaints arbitrary damage regions, normalizing them before scene
    /// traversal. All regions observe one retained z-order snapshot.
    pub fn composite_damage_regions(
        &self,
        output: &mut Canvas,
        origin_x: i32,
        origin_y: i32,
        damages: &[Option<WindowRect>; 16],
    ) -> [Option<WindowRect>; 16] {
        let tile = WindowRect {
            x: origin_x,
            y: origin_y,
            width: output.width().min(u32::MAX as usize) as u32,
            height: output.height().min(u32::MAX as usize) as u32,
        };
        let (normalized, _) = normalize_composition_damage(damages, tile);
        self.composite_prepared_damage_regions(output, origin_x, origin_y, &normalized)
    }

    /// Repaints a tile-clipped damage plan already normalized by the output
    /// planner (or a single conservative full-tile fallback). Candidate bounds
    /// are discovered in one scene pass for the entire damage batch.
    pub fn composite_prepared_damage_regions(
        &self,
        output: &mut Canvas,
        origin_x: i32,
        origin_y: i32,
        damages: &[Option<WindowRect>; 16],
    ) -> [Option<WindowRect>; 16] {
        let plan = self.cached_render_plan();
        let ordered = &plan.elements[..plan.count];
        let mut prepared = [None; 16];
        let mut prepared_count = 0usize;

        for damage in damages.iter().flatten().copied() {
            prepared[prepared_count] = Some(PreparedDamageCandidates::new(damage));
            prepared_count += 1;
        }
        if prepared_count == 0 {
            return [None; 16];
        }

        // Walk the retained scene once, distributing each intersecting element
        // into the bounded candidate list for every damage region. The previous
        // region-major path repeated this complete scene scan up to 16 times.
        for (order_index, element) in ordered.iter().enumerate() {
            let Some(outer_rect) = element.outer_rect else {
                continue;
            };
            for damage in prepared[..prepared_count].iter_mut().flatten() {
                let Some(window_damage) = intersect_rect(outer_rect, damage.clipped) else {
                    continue;
                };
                if contains_rect(outer_rect, damage.clipped) {
                    damage.occlusion_floor = Some(element.z_order);
                }
                damage.candidates[damage.candidate_count] =
                    Some((order_index, outer_rect, window_damage));
                damage.candidate_count += 1;
            }
        }

        let mut clipped = [None; 16];
        let mut composition_stats = CompositionStats {
            windows_examined: ordered.len() as u64,
            ..CompositionStats::default()
        };
        for (index, damage) in prepared[..prepared_count].iter().flatten().enumerate() {
            clipped[index] = self
                .composite_prepared_candidate_region(output, origin_x, origin_y, *damage, ordered);
            composition_stats.damage_candidates = composition_stats
                .damage_candidates
                .saturating_add(damage.candidate_count as u64);
        }
        self.record_composition_stats(composition_stats);
        clipped
    }

    fn composite_region_damage_ordered(
        &self,
        output: &mut Canvas,
        origin_x: i32,
        origin_y: i32,
        damage: WindowRect,
        ordered: &[RenderElement],
    ) -> Option<WindowRect> {
        let tile = WindowRect {
            x: origin_x,
            y: origin_y,
            width: output.width().min(u32::MAX as usize) as u32,
            height: output.height().min(u32::MAX as usize) as u32,
        };
        let clipped = intersect_rect(damage, tile)?;
        let mut prepared = PreparedDamageCandidates::new(clipped);
        for (order_index, element) in ordered.iter().enumerate() {
            let Some(outer_rect) = element.outer_rect else {
                continue;
            };
            let Some(window_damage) = intersect_rect(outer_rect, clipped) else {
                continue;
            };
            if contains_rect(outer_rect, clipped) {
                prepared.occlusion_floor = Some(element.z_order);
            }
            prepared.candidates[prepared.candidate_count] =
                Some((order_index, outer_rect, window_damage));
            prepared.candidate_count += 1;
        }
        let result =
            self.composite_prepared_candidate_region(output, origin_x, origin_y, prepared, ordered);
        self.record_composition_stats(CompositionStats {
            windows_examined: ordered.len() as u64,
            damage_candidates: prepared.candidate_count as u64,
            ..CompositionStats::default()
        });
        result
    }

    fn composite_prepared_candidate_region(
        &self,
        output: &mut Canvas,
        origin_x: i32,
        origin_y: i32,
        prepared: PreparedDamageCandidates,
        ordered: &[RenderElement],
    ) -> Option<WindowRect> {
        let clipped = prepared.clipped;
        let local_x = clipped.x.saturating_sub(origin_x);
        let local_y = clipped.y.saturating_sub(origin_y);
        output.set_clip_rect(local_x, local_y, clipped.width, clipped.height);
        if prepared.occlusion_floor.is_none() {
            output.fill_rect(local_x, local_y, clipped.width, clipped.height, BACKGROUND);
        }

        let mut composition_stats = CompositionStats::default();
        for (order_index, outer_rect, window_damage) in prepared.candidates
            [..prepared.candidate_count]
            .iter()
            .flatten()
            .copied()
        {
            let element = &ordered[order_index];
            let slot = &self.slots[element.slot_index];
            if prepared
                .occlusion_floor
                .is_some_and(|floor| element.z_order < floor)
            {
                composition_stats.occluded_candidates =
                    composition_stats.occluded_candidates.saturating_add(1);
                continue;
            }

            if element.visible_count == 0 {
                continue;
            }
            let client_rect = element.client_rect;
            let mut client_damage = None;
            let mut client_damage_computed = false;
            let mut visible_damage = false;
            for fragment in element.visible_fragments[..element.visible_count]
                .iter()
                .copied()
            {
                composition_stats.visible_fragments_tested =
                    composition_stats.visible_fragments_tested.saturating_add(1);
                if intersect_rect(fragment, clipped).is_none() {
                    continue;
                }
                visible_damage = true;
                if !client_damage_computed {
                    client_damage =
                        client_rect.and_then(|client| intersect_rect(client, window_damage));
                    client_damage_computed = true;
                }
                let (Some(client_rect), Some(client_damage)) = (client_rect, client_damage) else {
                    continue;
                };
                let Some(copy_damage) = intersect_rect(client_damage, fragment) else {
                    continue;
                };
                let source_x = (copy_damage.x as i64 - client_rect.x as i64) as usize;
                let source_y = (copy_damage.y as i64 - client_rect.y as i64) as usize;
                let destination_x = copy_damage.x.saturating_sub(origin_x) as usize;
                let destination_y = copy_damage.y.saturating_sub(origin_y) as usize;
                let _ = output.copy_rect_from_slice(
                    destination_x,
                    destination_y,
                    &slot.pixels,
                    slot.rect.width as usize,
                    source_x,
                    source_y,
                    copy_damage.width as usize,
                    copy_damage.height as usize,
                );
                composition_stats.copied_pixels = composition_stats.copied_pixels.saturating_add(
                    u64::from(copy_damage.width).saturating_mul(u64::from(copy_damage.height)),
                );
            }
            if !visible_damage {
                continue;
            }

            let x = outer_rect.x.saturating_sub(origin_x);
            let y = outer_rect.y.saturating_sub(origin_y);
            let width = outer_rect.width;
            let height = outer_rect.height;
            let (titlebar_damaged, frame_damaged) = decoration_damage(outer_rect, clipped);
            if titlebar_damaged {
                let title_color = if slot.focused {
                    ACTIVE_TITLE
                } else {
                    INACTIVE_TITLE
                };
                let border_color = if slot.focused {
                    ACTIVE_BORDER
                } else {
                    INACTIVE_BORDER
                };
                let title_text_color = if slot.focused {
                    ACTIVE_TITLE_TEXT
                } else {
                    INACTIVE_TITLE_TEXT
                };
                output.fill_rect(x, y, width, window_abi::WINDOW_TITLEBAR_HEIGHT, title_color);
                output.fill_rect(x, y, width, 2, border_color);
                let title = core::str::from_utf8(&slot.title[..slot.title_len]).unwrap_or("Window");
                output.draw_text(
                    x.saturating_add(7),
                    y.saturating_add(7),
                    title,
                    title_text_color,
                );
                let close_x = x.saturating_add(width as i32).saturating_sub(19);
                output.fill_rect(close_x, y.saturating_add(4), 14, 14, 0x00B9_3C46);
                output.line(
                    close_x.saturating_add(4),
                    y.saturating_add(7),
                    close_x.saturating_add(10),
                    y.saturating_add(13),
                    0x00FF_FFFF,
                );
                output.line(
                    close_x.saturating_add(10),
                    y.saturating_add(7),
                    close_x.saturating_add(4),
                    y.saturating_add(13),
                    0x00FF_FFFF,
                );
            }
            if frame_damaged {
                let border_color = if slot.focused {
                    ACTIVE_BORDER
                } else {
                    INACTIVE_BORDER
                };
                output.fill_rect(x, y, 2, height, border_color);
                output.fill_rect(
                    x.saturating_add(width as i32).saturating_sub(2),
                    y,
                    2,
                    height,
                    border_color,
                );
                output.fill_rect(
                    x,
                    y.saturating_add(height as i32).saturating_sub(2),
                    width,
                    2,
                    border_color,
                );
            }
        }
        output.reset_clip();
        self.record_composition_stats(composition_stats);
        Some(clipped)
    }
}

impl Default for WindowManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, width: u32, height: u32) -> WindowRect {
        WindowRect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn composition_damage_normalization_removes_redundant_traversals_without_overdraw() {
        let tile = rect(0, 0, 100, 100);
        let mut damages = [None; 16];
        damages[0] = Some(rect(10, 10, 20, 20));
        damages[1] = Some(rect(10, 10, 20, 20));
        damages[2] = Some(rect(15, 15, 5, 5));
        damages[3] = Some(rect(30, 10, 10, 20));
        damages[4] = Some(rect(60, 60, 20, 10));
        damages[5] = Some(rect(50, 60, 10, 10));
        damages[6] = Some(rect(-20, 0, 10, 10));

        let (normalized, count) = normalize_composition_damage(&damages, tile);
        let mut actual: alloc::vec::Vec<_> =
            normalized[..count].iter().flatten().copied().collect();
        actual.sort_unstable_by_key(|region| (region.y, region.x, region.width, region.height));
        assert_eq!(
            actual,
            alloc::vec![rect(10, 10, 30, 20), rect(50, 60, 30, 10),]
        );
    }

    #[test]
    fn composition_damage_normalization_preserves_exact_pixel_union() {
        let tile = rect(0, 0, 8, 8);
        let candidates = [
            rect(-2, -1, 4, 3),
            rect(1, 1, 4, 4),
            rect(3, 0, 5, 5),
            rect(0, 3, 6, 4),
            rect(6, 6, 4, 4),
            rect(2, 2, 2, 2),
            rect(0, 0, 8, 8),
            rect(7, 0, 1, 8),
        ];

        for first in 0..candidates.len() {
            for second in 0..candidates.len() {
                for third in 0..candidates.len() {
                    let mut damages = [None; 16];
                    damages[0] = Some(candidates[first]);
                    damages[1] = Some(candidates[second]);
                    damages[2] = Some(candidates[third]);
                    let (normalized, count) = normalize_composition_damage(&damages, tile);

                    for y in 0..8 {
                        for x in 0..8 {
                            let original_covered = [first, second, third].iter().any(|index| {
                                let candidate = candidates[*index];
                                let right = i64::from(candidate.x) + i64::from(candidate.width);
                                let bottom = i64::from(candidate.y) + i64::from(candidate.height);
                                i64::from(candidate.x) <= x
                                    && i64::from(candidate.y) <= y
                                    && right > x
                                    && bottom > y
                            });
                            let normalized_covered =
                                normalized[..count].iter().flatten().any(|candidate| {
                                    let right = i64::from(candidate.x) + i64::from(candidate.width);
                                    let bottom =
                                        i64::from(candidate.y) + i64::from(candidate.height);
                                    i64::from(candidate.x) <= x
                                        && i64::from(candidate.y) <= y
                                        && right > x
                                        && bottom > y
                                });
                            assert_eq!(
                                normalized_covered, original_covered,
                                "damage normalization changed pixel ({x}, {y}) for triple ({first}, {second}, {third})"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn zero_overdraw_union_fast_path_matches_exact_area_cost() {
        let mut seed = 0x7f4a_7c15u32;

        for case in 0..2048 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let left_x = (seed % 25) as i32 - 8;
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let left_y = (seed % 25) as i32 - 8;
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let left_width = seed % 12 + 1;
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let left_height = seed % 12 + 1;
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let right_x = (seed % 25) as i32 - 8;
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let right_y = (seed % 25) as i32 - 8;
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let right_width = seed % 12 + 1;
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let right_height = seed % 12 + 1;
            let left = rect(left_x, left_y, left_width, left_height);
            let right = rect(right_x, right_y, right_width, right_height);

            let expected = damage_merge_cost(left, right)
                .and_then(|(extra_area, merged)| (extra_area == 0).then_some(merged));
            assert_eq!(
                damage_zero_overdraw_union(left, right),
                expected,
                "fast-path mismatch for generated pair {case}"
            );
        }

        // Aligned overlapping spans merge exactly; an L-shaped overlap does not.
        assert_eq!(
            damage_zero_overdraw_union(rect(4, 2, 8, 4), rect(4, 5, 8, 4)),
            Some(rect(4, 2, 8, 7))
        );
        assert_eq!(
            damage_zero_overdraw_union(rect(0, 0, 10, 5), rect(5, 0, 5, 10)),
            None
        );

        // Preserve the empty-rectangle behavior of union_rect.
        assert_eq!(
            damage_zero_overdraw_union(rect(3, 4, 0, 7), rect(20, 30, 5, 6)),
            Some(rect(20, 30, 5, 6))
        );

        // A maximum-width containing rectangle is representable, but extending
        // it by one pixel is not. The fast path must retain that distinction.
        let maximum_width = WindowRect {
            x: i32::MIN,
            y: 0,
            width: u32::MAX,
            height: 1,
        };
        assert_eq!(
            damage_zero_overdraw_union(maximum_width, rect(0, 0, 1, 1)),
            Some(maximum_width)
        );
        assert_eq!(
            damage_zero_overdraw_union(maximum_width, rect(i32::MAX, 0, 1, 1)),
            None
        );
    }

    #[test]
    #[ignore = "host microbenchmark; run explicitly from the window-tests CI job"]
    fn report_zero_overdraw_union_fast_path_cost() {
        use std::time::Instant;

        const PAIRS: usize = 1024;
        const ITERATIONS: usize = 64;
        const SAMPLES: usize = 21;

        let mut contained = alloc::vec::Vec::with_capacity(PAIRS);
        let mut aligned = alloc::vec::Vec::with_capacity(PAIRS);
        let mut l_shaped = alloc::vec::Vec::with_capacity(PAIRS);
        let mut disjoint = alloc::vec::Vec::with_capacity(PAIRS);

        for index in 0..PAIRS {
            let x = (index % 64) as i32;
            let y = ((index / 64) % 64) as i32;
            contained.push((
                rect(-64, -64, 192, 192),
                rect(
                    x - 32,
                    y - 32,
                    1 + (index % 17) as u32,
                    1 + (index % 19) as u32,
                ),
            ));
            aligned.push((rect(-32, y, 64, 16), rect(-32, y + 8, 64, 16)));
            l_shaped.push((rect(x, y, 64, 32), rect(x + 32, y + 16, 32, 64)));
            disjoint.push((rect(x, y, 16, 16), rect(x + 128, y + 128, 16, 16)));
        }

        let workloads = [
            ("contained", contained),
            ("aligned-overlap", aligned),
            ("l-shaped-overlap", l_shaped),
            ("disjoint", disjoint),
        ];

        fn checksum(rect: WindowRect) -> u64 {
            (rect.x as i64 as u64).rotate_left(7)
                ^ (rect.y as i64 as u64).rotate_left(19)
                ^ u64::from(rect.width).rotate_left(31)
                ^ u64::from(rect.height)
        }

        for (name, pairs) in workloads.iter() {
            for &(left, right) in pairs.iter() {
                let exact = damage_merge_cost(left, right)
                    .and_then(|(overdraw, merged)| (overdraw == 0).then_some(merged));
                assert_eq!(
                    damage_zero_overdraw_union(left, right),
                    exact,
                    "fast-path mismatch in {name}"
                );
            }

            let measure_fast = || {
                let start = Instant::now();
                let mut total = 0u64;
                for _ in 0..ITERATIONS {
                    for &(left, right) in pairs.iter() {
                        total = total.wrapping_add(
                            damage_zero_overdraw_union(left, right)
                                .map(checksum)
                                .unwrap_or(0x9e37_79b9_7f4a_7c15),
                        );
                    }
                }
                core::hint::black_box(total);
                start.elapsed().as_nanos() / (PAIRS * ITERATIONS) as u128
            };

            let measure_exact = || {
                let start = Instant::now();
                let mut total = 0u64;
                for _ in 0..ITERATIONS {
                    for &(left, right) in pairs.iter() {
                        total = total.wrapping_add(
                            damage_merge_cost(left, right)
                                .and_then(|(overdraw, merged)| {
                                    (overdraw == 0).then_some(merged)
                                })
                                .map(checksum)
                                .unwrap_or(0x9e37_79b9_7f4a_7c15),
                        );
                    }
                }
                core::hint::black_box(total);
                start.elapsed().as_nanos() / (PAIRS * ITERATIONS) as u128
            };

            let mut fast_samples = alloc::vec::Vec::with_capacity(SAMPLES);
            let mut exact_samples = alloc::vec::Vec::with_capacity(SAMPLES);
            for sample in 0..SAMPLES {
                if sample % 2 == 0 {
                    fast_samples.push(measure_fast());
                    exact_samples.push(measure_exact());
                } else {
                    exact_samples.push(measure_exact());
                    fast_samples.push(measure_fast());
                }
            }
            fast_samples.sort_unstable();
            exact_samples.sort_unstable();

            let fast_median = fast_samples[SAMPLES / 2];
            let exact_median = exact_samples[SAMPLES / 2];
            let fast_p95 = fast_samples[(SAMPLES - 1) * 95 / 100];
            let exact_p95 = exact_samples[(SAMPLES - 1) * 95 / 100];
            println!(
                "damage-union {name}: fast median={fast_median}ns/op p95={fast_p95}ns/op; exact median={exact_median}ns/op p95={exact_p95}ns/op; median speedup={:.2}x",
                exact_median as f64 / fast_median.max(1) as f64
            );
        }
    }

    #[test]
    fn composition_damage_normalization_preserves_l_shaped_union_without_overdraw() {
        let tile = rect(0, 0, 100, 100);
        let mut damages = [None; 16];
        damages[0] = Some(rect(10, 10, 30, 10));
        damages[1] = Some(rect(10, 10, 10, 30));

        let (normalized, count) = normalize_composition_damage(&damages, tile);
        assert_eq!(count, 2);
        let mut actual: alloc::vec::Vec<_> =
            normalized[..count].iter().flatten().copied().collect();
        actual.sort_unstable_by_key(|region| (region.y, region.x));
        assert_eq!(
            actual,
            alloc::vec![rect(10, 10, 30, 10), rect(10, 10, 10, 30)]
        );
    }

    #[test]
    fn small_damage_union_matches_pixel_reference_for_triples_and_clipping() {
        let bounds = rect(0, 0, 8, 8);
        let candidates = [
            rect(-2, -1, 4, 3),
            rect(1, 1, 4, 4),
            rect(3, 0, 5, 5),
            rect(0, 3, 6, 4),
            rect(6, 6, 4, 4),
            rect(2, 2, 2, 2),
            rect(0, 0, 8, 8),
            rect(7, 0, 1, 8),
        ];

        for first in 0..candidates.len() {
            for second in 0..candidates.len() {
                for third in 0..candidates.len() {
                    let mut damage = [None; 16];
                    damage[0] = Some(candidates[first]);
                    damage[1] = Some(candidates[second]);
                    damage[2] = Some(candidates[third]);

                    let mut reference_pixels = 0u128;
                    for y in 0..8 {
                        for x in 0..8 {
                            let covered = [first, second, third].iter().any(|index| {
                                let candidate = candidates[*index];
                                let right = i64::from(candidate.x) + i64::from(candidate.width);
                                let bottom = i64::from(candidate.y) + i64::from(candidate.height);
                                i64::from(candidate.x) <= x
                                    && i64::from(candidate.y) <= y
                                    && right > x
                                    && bottom > y
                            });
                            reference_pixels += if covered { 1 } else { 0 };
                        }
                    }

                    let (actual_pixels, region_count) = damage_union_area_within(&damage, bounds);
                    assert_eq!(
                        actual_pixels, reference_pixels,
                        "union mismatch for candidate triple ({first}, {second}, {third})"
                    );
                    assert_eq!(region_count, 3);
                }
            }
        }
    }

    #[test]
    fn render_plan_is_retained_until_scene_geometry_or_order_changes() {
        let mut manager = WindowManager::new();
        let first = manager.create(rect(10, 10, 100, 80), b"First").unwrap();
        assert!(manager.prepare_render_plan());
        assert!(!manager.prepare_render_plan());

        let pixels = alloc::vec![0x0012_3456; 100 * 80];
        manager.present(first, 1, &pixels).unwrap();
        assert!(
            !manager.prepare_render_plan(),
            "surface pixel damage must not rebuild scene geometry"
        );

        manager.move_to(first, 20, 20).unwrap();
        assert!(manager.prepare_render_plan());
        assert_eq!(
            manager.render_plan.borrow().elements[0].outer_rect,
            manager.rect(first).unwrap().outer_rect()
        );
        assert!(!manager.prepare_render_plan());

        let second = manager.create(rect(30, 30, 100, 80), b"Second").unwrap();
        assert!(manager.prepare_render_plan());
        manager.focus(first).unwrap();
        assert!(manager.prepare_render_plan());

        manager.set_visible(second, false).unwrap();
        assert!(manager.prepare_render_plan());
        manager.close(first).unwrap();
        assert!(manager.prepare_render_plan());
    }

    #[test]
    fn render_plan_caches_opaque_visibility_until_scene_mutation() {
        let mut manager = WindowManager::new();
        let lower = manager.create(rect(10, 10, 100, 80), b"Lower").unwrap();
        let upper = manager.create(rect(30, 30, 100, 80), b"Upper").unwrap();

        assert!(manager.prepare_render_plan());
        let plan = manager.render_plan.borrow();
        assert_eq!(plan.count, 2);
        assert_eq!(plan.elements[0].slot_index, lower.slot());
        assert_eq!(plan.elements[1].slot_index, upper.slot());
        assert_eq!(
            plan.elements[0].outer_rect,
            manager.rect(lower).unwrap().outer_rect()
        );
        assert_eq!(
            plan.elements[0].client_rect,
            manager.rect(lower).unwrap().client_rect()
        );
        assert_eq!(plan.elements[0].visible_count, 2);
        assert_eq!(plan.elements[1].visible_count, 1);

        let upper_bounds = manager.rect(upper).unwrap().outer_rect().unwrap();
        let lower_visible_count = plan.elements[0].visible_count;
        let lower_fragments = plan.elements[0].visible_fragments;
        drop(plan);
        assert!(
            lower_fragments[..lower_visible_count]
                .iter()
                .all(|fragment| intersect_rect(*fragment, upper_bounds).is_none()),
            "cached lower-window fragments must exclude the opaque upper window"
        );

        let pixels = alloc::vec![0x0012_3456; 100 * 80];
        manager.present(lower, 1, &pixels).unwrap();
        assert!(!manager.prepare_render_plan());
        assert_eq!(
            manager.render_plan.borrow().elements[0].visible_fragments,
            lower_fragments
        );

        manager.move_to(upper, 150, 30).unwrap();
        assert!(manager.prepare_render_plan());
        assert_eq!(manager.render_plan.borrow().elements[0].visible_count, 1);
    }

    #[test]
    fn opaque_occlusion_subtraction_returns_disjoint_visible_fragments() {
        let damage = rect(20, 50, 120, 40);
        let occluder = rect(30, 30, 100, 80);
        let mut fragments = [WindowRect::default(); 4];
        let mut count = 0;

        assert!(subtract_occluded_rect(
            damage,
            occluder,
            &mut fragments,
            &mut count,
        ));
        assert_eq!(count, 2);
        assert_eq!(fragments[0], rect(20, 50, 10, 40));
        assert_eq!(fragments[1], rect(130, 50, 10, 40));
        let visible_area: u64 = fragments[..count]
            .iter()
            .map(|fragment| fragment.width as u64 * fragment.height as u64)
            .sum();
        assert_eq!(visible_area, 800);
        assert!(
            fragments[..count]
                .iter()
                .all(|fragment| intersect_rect(*fragment, occluder).is_none())
        );
        assert!(intersect_rect(fragments[0], fragments[1]).is_none());
    }

    #[test]
    fn opaque_occlusion_subtraction_fails_closed_on_fragment_overflow() {
        let mut fragments = [WindowRect::default(); 1];
        let mut count = 0;
        assert!(!subtract_occluded_rect(
            rect(20, 50, 120, 40),
            rect(30, 30, 100, 80),
            &mut fragments,
            &mut count,
        ));
    }

    #[test]
    fn create_focus_hit_test_and_close_use_generation_safe_ids() {
        let mut manager = WindowManager::new();
        let first = manager.create(rect(0, 0, 100, 80), b"First").unwrap();
        let second = manager.create(rect(20, 20, 100, 80), b"Second").unwrap();
        assert_eq!(manager.hit_test(25, 25), Some(second));
        manager.focus(first).unwrap();
        assert_eq!(manager.focused(), Some(first));
        assert_eq!(manager.hit_test(25, 25), Some(first));
        manager.close(first).unwrap();
        assert_eq!(manager.window_count(), 1);
        assert_eq!(manager.title(first), Err(-9));
        let replacement = manager.create(rect(0, 0, 100, 80), b"Replacement").unwrap();
        assert_ne!(replacement, first);
        assert_eq!(manager.title(replacement), Ok("Replacement"));
        assert_eq!(manager.hit_test(25, 25), Some(replacement));
        assert_eq!(manager.title(second), Ok("Second"));
    }

    #[test]
    fn resize_is_transactional_and_quota_is_released_on_close() {
        let mut manager = WindowManager::new();
        let id = manager.create(rect(0, 0, 640, 480), b"Terminal").unwrap();
        let original_bytes = manager.committed_bytes();
        assert_eq!(manager.resize(id, rect(0, 0, 8193, 8192)), Err(-22));
        assert_eq!(manager.committed_bytes(), original_bytes);
        assert_eq!(manager.resize(id, rect(0, 0, 800, 600)), Ok(()));
        assert_eq!(manager.committed_bytes(), 800 * 600 * 4);
        manager.close(id).unwrap();
        assert_eq!(manager.committed_bytes(), 0);
    }

    #[test]
    fn frame_sequence_rejects_replay_and_wrong_buffer_length() {
        let mut manager = WindowManager::new();
        let id = manager.create(rect(0, 0, 100, 80), b"Client").unwrap();
        let frame = alloc::vec![0x0012_3456; 100 * 80];
        assert_eq!(manager.present(id, 1, &frame), Ok(()));
        assert_eq!(manager.present(id, 1, &frame), Err(-22));
        assert_eq!(manager.present(id, 2, &frame[..10]), Err(-22));
        assert_eq!(manager.frame_sequence(id), Ok(1));
    }

    #[test]
    fn compositor_clips_and_respects_z_order_visibility_and_decorations() {
        let mut manager = WindowManager::new();
        let back = manager.create(rect(-2, 0, 100, 80), b"Back").unwrap();
        let front = manager.create(rect(0, 0, 100, 80), b"Front").unwrap();
        let back_frame = alloc::vec![0x0000_FF00; 100 * 80];
        let front_frame = alloc::vec![0x0000_00FF; 100 * 80];
        manager.present(back, 1, &back_frame).unwrap();
        manager.present(front, 1, &front_frame).unwrap();
        manager.focus(front).unwrap();
        let mut output = Canvas::new(100, 80, 100 * 80 * 4).unwrap();
        manager.composite(&mut output);
        assert_eq!(output.pixel(5, 5), Some(ACTIVE_TITLE));
        assert_eq!(output.pixel(30, 21), Some(ACTIVE_TITLE));
        assert_eq!(output.pixel(30, 22), Some(0x0000_00FF));
        assert_eq!(output.pixel(30, 30), Some(0x0000_00FF));
        assert_eq!(manager.hit_test(5, 90), Some(front));
        assert_eq!(manager.hit_test(5, 102), None);
        manager.set_visible(front, false).unwrap();
        manager.composite(&mut output);
        assert_eq!(output.pixel(5, 5), Some(INACTIVE_TITLE));
        assert_eq!(output.pixel(30, 30), Some(0x0000_FF00));
        assert_eq!(manager.hit_test(30, 30), Some(back));
    }
    #[test]
    fn process_owns_at_most_one_window_and_exit_cleanup_is_idempotent() {
        let mut manager = WindowManager::new();
        let first = manager
            .create_for_process(100, rect(0, 0, 320, 240), b"First")
            .unwrap();
        assert_eq!(manager.owner(first), Ok(100));
        assert_eq!(
            manager.create_for_process(100, rect(10, 10, 320, 240), b"Second"),
            Err(-13)
        );
        let other = manager
            .create_for_process(101, rect(20, 20, 320, 240), b"Other")
            .unwrap();
        assert_eq!(manager.close_process(100), Ok(1));
        assert_eq!(manager.close_process(100), Ok(0));
        assert_eq!(manager.title(first), Err(-9));
        assert_eq!(manager.owner(other), Ok(101));
        assert_eq!(manager.window_count(), 1);
    }

    #[test]
    fn present_damage_normalizes_unused_xrgb_channel_at_ingestion() {
        let mut manager = WindowManager::new();
        let id = manager.create(rect(0, 0, 100, 80), b"XRGB").unwrap();
        let mut frame = alloc::vec![0xAB12_3456; 100 * 80];
        manager.present(id, 1, &frame).unwrap();
        assert!(
            manager.slots[id.slot()]
                .pixels
                .iter()
                .all(|pixel| *pixel == 0x0012_3456)
        );

        frame.fill(0xCD65_4321);
        manager.present_damage(id, 2, &frame, (4, 5, 2, 2)).unwrap();
        assert_eq!(manager.slots[id.slot()].pixels[5 * 100 + 4], 0x0065_4321);
        assert_eq!(manager.slots[id.slot()].pixels[4 * 100 + 4], 0x0012_3456);
    }

    #[test]
    fn present_damage_updates_only_clipped_region_and_rejects_bad_damage() {
        let mut manager = WindowManager::new();
        let id = manager.create(rect(0, 0, 100, 80), b"Damage").unwrap();
        let initial = alloc::vec![0x0011_1111; 100 * 80];
        manager.present(id, 1, &initial).unwrap();
        let next = alloc::vec![0x0022_2222; 100 * 80];
        assert_eq!(
            manager.present_damage(id, 2, &next, (10, 10, 20, 20)),
            Ok(())
        );
        assert_eq!(manager.slots[id.slot()].pixels[10 * 100 + 10], 0x0022_2222);
        assert_eq!(manager.slots[id.slot()].pixels[9 * 100 + 10], 0x0011_1111);
        for y in 0..80usize {
            for x in 0..100usize {
                let expected = if (10..30).contains(&x) && (10..30).contains(&y) {
                    0x0022_2222
                } else {
                    0x0011_1111
                };
                assert_eq!(
                    manager.slots[id.slot()].pixels[y * 100 + x],
                    expected,
                    "partial present pixel=({x},{y})",
                );
            }
        }
        assert_eq!(
            manager.present_damage(id, 3, &next, (90, 70, 20, 20)),
            Err(-22)
        );
        assert_eq!(manager.frame_sequence(id), Ok(2));
    }

    #[test]
    fn window_manager_damage_covers_frame_updates_and_old_new_geometry() {
        let mut manager = WindowManager::new();
        let original = rect(10, 10, 120, 80);
        let id = manager.create(original, b"Damage").unwrap();
        assert_eq!(manager.pending_damage(), Some(rect(10, 10, 120, 102)));

        manager.clear_damage();
        let frame = alloc::vec![0x0012_3456; 120 * 80];
        manager
            .present_damage(id, 1, &frame, (5, 24, 3, 2))
            .unwrap();
        assert_eq!(manager.pending_damage(), Some(rect(15, 56, 3, 2)));

        manager.clear_damage();
        manager.move_to(id, 20, 30).unwrap();
        assert_eq!(manager.pending_damage(), Some(rect(10, 10, 130, 122)));
    }

    #[test]
    fn normalized_overlapping_damage_matches_full_scene_recomposition() {
        let mut manager = WindowManager::new();
        let id = manager.create(rect(10, 10, 96, 64), b"Overlap").unwrap();
        manager
            .present(id, 1, &alloc::vec![0x0011_2233; 96 * 64])
            .unwrap();
        let mut incremental = Canvas::new(100, 80, 100 * 80 * 4).unwrap();
        manager.composite(&mut incremental);
        let _ = manager.take_composition_stats();
        manager.slots[id.slot()].pixels.fill(0x0044_5566);

        let client = manager.rect(id).unwrap().client_rect().unwrap();
        let mut damages = [None; 16];
        damages[0] = Some(client);
        damages[1] = Some(rect(client.x, client.y, client.width / 2, client.height));
        damages[2] = Some(client);
        let clipped = manager.composite_damage_regions(&mut incremental, 0, 0, &damages);
        assert_eq!(clipped.iter().flatten().count(), 1);
        let stats = manager.take_composition_stats();
        assert_eq!(stats.windows_examined, 1);
        assert_eq!(stats.damage_candidates, 1);

        let mut reference = Canvas::new(100, 80, 100 * 80 * 4).unwrap();
        manager.composite(&mut reference);
        for y in 0..80 {
            for x in 0..100 {
                assert_eq!(
                    incremental.pixel(x, y),
                    reference.pixel(x, y),
                    "normalized damage mismatch at ({x}, {y})"
                );
            }
        }
    }

    #[test]
    fn closing_window_damages_only_pixels_exposed_below_higher_windows() {
        let mut manager = WindowManager::new();
        let lower = manager.create(rect(10, 10, 150, 110), b"Lower").unwrap();
        manager.create(rect(30, 30, 100, 80), b"Upper").unwrap();
        manager.clear_damage();

        manager.close(lower).unwrap();

        let mut regions: alloc::vec::Vec<_> = manager
            .pending_damage_regions()
            .into_iter()
            .flatten()
            .collect();
        regions.sort_unstable_by_key(|region| (region.y, region.x));
        assert_eq!(
            regions,
            alloc::vec![
                rect(10, 10, 150, 20),
                rect(10, 30, 20, 102),
                rect(130, 30, 30, 102),
                rect(10, 132, 150, 10),
            ]
        );
        assert_eq!(manager.pending_damage(), Some(rect(10, 10, 150, 132)));
    }

    #[test]
    fn close_damage_fragments_match_a_full_recomposition() {
        let mut manager = WindowManager::new();
        let lower = manager.create(rect(10, 10, 150, 150), b"Lower").unwrap();
        let upper = manager.create(rect(30, 50, 100, 80), b"Upper").unwrap();
        manager
            .present(lower, 1, &alloc::vec![0x0011_2233; 150 * 150])
            .unwrap();
        manager
            .present(upper, 1, &alloc::vec![0x0044_5566; 100 * 80])
            .unwrap();

        let mut incremental = Canvas::new(200, 180, 200 * 180 * 4).unwrap();
        manager.composite(&mut incremental);
        manager.clear_damage();
        manager.close(lower).unwrap();

        let damages = manager.pending_damage_regions();
        manager.composite_damage_regions(&mut incremental, 0, 0, &damages);
        let mut reference = Canvas::new(200, 180, 200 * 180 * 4).unwrap();
        manager.composite(&mut reference);
        for y in 0..180 {
            for x in 0..200 {
                assert_eq!(
                    incremental.pixel(x, y),
                    reference.pixel(x, y),
                    "close damage mismatch at ({x}, {y})"
                );
            }
        }
    }

    #[test]
    fn closing_middle_window_restores_multiple_underlying_surfaces_exactly() {
        let mut manager = WindowManager::new();
        let lower = manager.create(rect(12, 14, 180, 140), b"Lower").unwrap();
        let middle = manager.create(rect(38, 42, 170, 128), b"Middle").unwrap();
        let upper = manager.create(rect(86, 70, 112, 96), b"Upper").unwrap();
        let unrelated = manager
            .create(rect(300, 190, 96, 64), b"Unrelated")
            .unwrap();

        manager
            .present(lower, 1, &alloc::vec![0x0011_2233; 180 * 140])
            .unwrap();
        manager
            .present(middle, 1, &alloc::vec![0x0033_4455; 170 * 128])
            .unwrap();
        manager
            .present(upper, 1, &alloc::vec![0x0055_6677; 112 * 96])
            .unwrap();
        manager
            .present(unrelated, 1, &alloc::vec![0x0077_8899; 96 * 64])
            .unwrap();

        let mut incremental = Canvas::new(420, 300, 420 * 300 * 4).unwrap();
        manager.composite(&mut incremental);
        manager.clear_damage();

        manager.close(middle).unwrap();
        let damages = manager.pending_damage_regions();
        manager.composite_damage_regions(&mut incremental, 0, 0, &damages);

        let mut reference = Canvas::new(420, 300, 420 * 300 * 4).unwrap();
        manager.composite(&mut reference);
        for y in 0..300 {
            for x in 0..420 {
                assert_eq!(
                    incremental.pixel(x, y),
                    reference.pixel(x, y),
                    "middle-window close restoration mismatch at ({x}, {y})"
                );
            }
        }

        // The surviving upper window remains above the restored lower surface;
        // pixels outside both surviving windows return to the desktop background.
        assert_eq!(incremental.pixel(100, 100), Some(0x0055_6677));
        assert_eq!(incremental.pixel(50, 50), Some(0x0011_2233));
        assert_eq!(incremental.pixel(250, 160), Some(BACKGROUND));
        assert_eq!(incremental.pixel(320, 220), Some(0x0077_8899));
    }

    #[test]
    fn closing_focused_topmost_window_restores_pixels_without_full_lower_repaint() {
        let mut manager = WindowManager::new();
        let lower = manager.create(rect(10, 10, 150, 150), b"Lower").unwrap();
        let upper = manager.create(rect(30, 50, 100, 80), b"Upper").unwrap();
        manager
            .present(lower, 1, &alloc::vec![0x0011_2233; 150 * 150])
            .unwrap();
        manager
            .present(upper, 1, &alloc::vec![0x0044_5566; 100 * 80])
            .unwrap();
        manager.focus(upper).unwrap();

        let mut incremental = Canvas::new(200, 180, 200 * 180 * 4).unwrap();
        manager.composite(&mut incremental);
        manager.clear_damage();
        incremental.clear_damage();

        manager.close(upper).unwrap();

        assert_eq!(manager.focused(), Some(lower));
        assert!(manager.slot(lower).unwrap().focused);
        let damages = manager.pending_damage_regions();
        manager.composite_damage_regions(&mut incremental, 0, 0, &damages);

        let mut reference = Canvas::new(200, 180, 200 * 180 * 4).unwrap();
        manager.composite(&mut reference);
        for y in 0..180 {
            for x in 0..200 {
                assert_eq!(
                    incremental.pixel(x, y),
                    reference.pixel(x, y),
                    "close/focus repaint mismatch at ({x}, {y})"
                );
            }
        }

        let invalidated_area: u64 = damages
            .into_iter()
            .flatten()
            .map(|damage| u64::from(damage.width) * u64::from(damage.height))
            .sum();
        let lower_outer = manager.rect(lower).unwrap().outer_rect().unwrap();
        let full_lower_area = u64::from(lower_outer.width) * u64::from(lower_outer.height);
        assert!(
            invalidated_area < full_lower_area,
            "closing a topmost window should repaint its exposed footprint and the newly focused focus decorations, not the complete lower window"
        );
    }

    #[test]
    fn closing_fully_occluded_window_does_not_invalidate_output() {
        let mut manager = WindowManager::new();
        let lower = manager.create(rect(20, 20, 100, 80), b"Lower").unwrap();
        manager.create(rect(0, 0, 200, 160), b"Upper").unwrap();
        manager.clear_damage();

        manager.close(lower).unwrap();

        assert_eq!(manager.pending_damage(), None);
        assert!(manager.pending_damage_regions().iter().all(Option::is_none));
    }

    #[test]
    fn damage_merges_edge_adjacent_rectangles_without_adding_pixels() {
        let mut manager = WindowManager::new();
        manager.invalidate(rect(10, 10, 20, 8));
        manager.invalidate(rect(30, 10, 12, 8));
        assert_eq!(
            manager.pending_damage_regions()[0],
            Some(rect(10, 10, 32, 8))
        );
        assert_eq!(manager.pending_damage_regions()[1], None);

        manager.clear_damage();
        manager.invalidate(rect(10, 10, 8, 20));
        manager.invalidate(rect(10, 30, 8, 12));
        assert_eq!(
            manager.pending_damage_regions()[0],
            Some(rect(10, 10, 8, 32))
        );
        assert_eq!(manager.pending_damage_regions()[1], None);

        manager.clear_damage();
        manager.invalidate(rect(10, 10, 8, 8));
        manager.invalidate(rect(18, 18, 8, 8));
        assert_eq!(
            manager.pending_damage_regions()[0],
            Some(rect(10, 10, 8, 8))
        );
        assert_eq!(
            manager.pending_damage_regions()[1],
            Some(rect(18, 18, 8, 8))
        );
    }

    #[test]
    fn damage_containment_requires_the_complete_region_to_be_opaque() {
        let cover = rect(20, 20, 100, 100);
        assert!(contains_rect(cover, rect(30, 30, 10, 10)));
        assert!(contains_rect(cover, cover));
        assert!(!contains_rect(cover, rect(10, 30, 10, 10)));
        assert!(!contains_rect(cover, rect(30, 30, 100, 100)));
    }

    #[test]
    fn damage_inside_opaque_top_window_preserves_underlying_pixels() {
        let mut manager = WindowManager::new();
        let lower = manager.create(rect(10, 10, 150, 110), b"Lower").unwrap();
        let upper = manager.create(rect(30, 30, 100, 80), b"Upper").unwrap();
        let lower_frame = alloc::vec![0x00AA_0000; 150 * 110];
        let mut upper_frame = alloc::vec![0x0000_AA00; 100 * 80];
        manager.present(lower, 1, &lower_frame).unwrap();
        manager.present(upper, 1, &upper_frame).unwrap();

        let mut output = Canvas::new(200, 160, 200 * 160 * 4).unwrap();
        manager.composite(&mut output);
        manager.clear_damage();
        output.clear_damage();

        for y in 5..10 {
            for x in 5..10 {
                upper_frame[y * 100 + x] = 0x0000_00AA;
            }
        }
        manager
            .present_damage(upper, 2, &upper_frame, (5, 5, 5, 5))
            .unwrap();
        let damage = manager.pending_damage_regions()[0].unwrap();
        manager.composite_region_damage(&mut output, 0, 0, damage);

        assert_eq!(output.pixel(36, 58), Some(0x0000_00AA));
        assert_eq!(output.pixel(34, 58), Some(0x0000_AA00));
        assert_eq!(output.pixel(20, 58), Some(0x00AA_0000));
        assert_eq!(output.pixel(190, 150), Some(BACKGROUND));
    }

    #[test]
    fn compositor_candidate_cache_preserves_occlusion_and_skips_unrelated_windows() {
        let mut manager = WindowManager::new();
        let lower = manager.create(rect(10, 10, 120, 90), b"Lower").unwrap();
        let middle = manager.create(rect(40, 40, 120, 90), b"Middle").unwrap();
        let upper = manager.create(rect(70, 70, 100, 80), b"Upper").unwrap();
        manager.create(rect(300, 300, 96, 64), b"Outside").unwrap();

        let lower_frame = alloc::vec![0x0011_2233; 120 * 90];
        let middle_frame = alloc::vec![0x0022_3344; 120 * 90];
        let upper_frame = alloc::vec![0x0033_4455; 100 * 80];
        manager.present(lower, 1, &lower_frame).unwrap();
        manager.present(middle, 1, &middle_frame).unwrap();
        manager.present(upper, 1, &upper_frame).unwrap();

        let mut output = Canvas::new(240, 220, 240 * 220 * 4).unwrap();
        manager.composite(&mut output);
        manager.clear_damage();
        output.clear_damage();

        let mut updated_upper = upper_frame;
        updated_upper[10 * 100 + 10] = 0x0066_7788;
        manager
            .present_damage(upper, 2, &updated_upper, (10, 10, 1, 1))
            .unwrap();
        let damage = manager.pending_damage_regions()[0].unwrap();
        manager.composite_region_damage(&mut output, 0, 0, damage);

        // The topmost covering window supplies the damaged pixel. Lower
        // intersecting windows remain visible only outside its opaque bounds.
        assert_eq!(output.pixel(80, 102), Some(0x0066_7788));
        assert_eq!(output.pixel(60, 102), Some(0x0022_3344));
        assert_eq!(output.pixel(20, 102), Some(0x0011_2233));
    }

    #[test]
    fn partial_occlusion_repaints_exposed_lower_window_strips() {
        let mut manager = WindowManager::new();
        let lower = manager.create(rect(10, 10, 150, 110), b"Lower").unwrap();
        let upper = manager.create(rect(30, 30, 100, 80), b"Upper").unwrap();
        let lower_frame = alloc::vec![0x00AA_0000; 150 * 110];
        let upper_frame = alloc::vec![0x0000_AA00; 100 * 80];
        manager.present(lower, 1, &lower_frame).unwrap();
        manager.present(upper, 1, &upper_frame).unwrap();

        let mut output = Canvas::new(180, 160, 180 * 160 * 4).unwrap();
        output.clear(0x0000_1111);
        output.clear_damage();
        let damage = rect(20, 50, 120, 40);
        assert_eq!(
            manager.composite_region_damage(&mut output, 0, 0, damage),
            Some(damage)
        );

        assert_eq!(output.pixel(25, 60), Some(0x00AA_0000));
        assert_eq!(output.pixel(80, 60), Some(0x0000_AA00));
        assert_eq!(output.pixel(135, 60), Some(0x00AA_0000));
        assert_eq!(output.pixel(15, 60), Some(0x0000_1111));
        assert_eq!(output.pixel(145, 60), Some(0x0000_1111));
    }

    #[test]
    fn setting_identical_title_does_not_invalidate_output_or_rebuild_plan() {
        let mut manager = WindowManager::new();
        let id = manager
            .create(rect(12, 14, 96, 64), b"Stable title")
            .unwrap();
        assert!(manager.prepare_render_plan());
        manager.clear_damage();

        manager.set_title(id, b"Stable title").unwrap();

        assert!(!manager.prepare_render_plan());
        assert!(
            manager.pending_damage_regions().iter().all(Option::is_none),
            "identical title must not schedule output damage"
        );

        manager.set_title(id, b"Changed title").unwrap();
        assert!(
            manager.pending_damage_regions().iter().any(Option::is_some),
            "changed title must invalidate its titlebar"
        );
    }

    #[test]
    fn client_damage_skips_titlebar_and_frame_decoration_work() {
        let outer = rect(10, 10, 120, 102);
        assert_eq!(decoration_damage(outer, rect(20, 40, 8, 8)), (false, false));
        assert_eq!(decoration_damage(outer, rect(20, 12, 8, 8)), (true, false));
        assert_eq!(decoration_damage(outer, rect(10, 50, 2, 8)), (false, true));
        assert_eq!(decoration_damage(outer, rect(20, 110, 8, 2)), (false, true));
    }

    #[test]
    fn compositor_damage_does_not_rewrite_pixels_outside_the_dirty_region() {
        let mut manager = WindowManager::new();
        let id = manager.create(rect(10, 10, 120, 80), b"Partial").unwrap();
        let frame = alloc::vec![0x00AA_2211; 120 * 80];
        manager.present(id, 1, &frame).unwrap();
        manager.focus(id).unwrap();
        manager.clear_damage();

        let mut output = Canvas::new(100, 90, 100 * 90 * 4).unwrap();
        output.clear(0x0000_7744);
        output.clear_damage();
        let damage = rect(15, 34, 3, 3);
        assert_eq!(
            manager.composite_region_damage(&mut output, 0, 0, damage),
            Some(damage)
        );

        assert_eq!(output.pixel(15, 34), Some(0x00AA_2211));
        assert_eq!(output.pixel(17, 36), Some(0x00AA_2211));
        assert_eq!(output.pixel(14, 34), Some(0x0000_7744));
        assert_eq!(output.pixel(15, 33), Some(0x0000_7744));
        assert_eq!(output.pixel(18, 36), Some(0x0000_7744));
        assert_eq!(output.damage_rect(), Some((15, 34, 18, 37)));
    }

    #[test]
    fn move_clamped_returns_old_and_new_damage_bounds() {
        let mut manager = WindowManager::new();
        let id = manager.create(rect(10, 12, 100, 80), b"Move").unwrap();
        let (old, new) = manager.move_clamped(id, i32::MAX, -100, 640, 480).unwrap();
        assert_eq!(old, rect(10, 12, 100, 80));
        assert_eq!(new, rect(540, 0, 100, 80));
        assert_eq!(manager.slot(id).unwrap().rect, new);
        assert_eq!(manager.move_clamped(id, 0, 0, 50, 50), Err(-22));
    }

    #[test]
    fn resize_exact_rejects_dimensions_that_would_be_clamped() {
        let mut manager = WindowManager::new();
        let id = manager.create(rect(500, 400, 200, 120), b"Resize").unwrap();
        let original_rect = manager.rect(id).unwrap();
        let original_bytes = manager.committed_bytes();

        assert_eq!(manager.resize_exact(id, 641, 100, 640, 480), Err(-22));
        assert_eq!(manager.resize_exact(id, 100, 459, 640, 480), Err(-22));
        assert_eq!(manager.resize_exact(id, 95, 100, 640, 480), Err(-22));
        assert_eq!(manager.rect(id), Ok(original_rect));
        assert_eq!(manager.committed_bytes(), original_bytes);

        let (_, resized) = manager.resize_exact(id, 180, 110, 640, 480).unwrap();
        assert_eq!(resized.width, 180);
        assert_eq!(resized.height, 110);
        assert_eq!(manager.rect(id), Ok(resized));
    }

    #[test]
    fn resize_clamped_enforces_minimum_and_display_bounds_transactionally() {
        let mut manager = WindowManager::new();
        let id = manager.create(rect(500, 400, 100, 80), b"Resize").unwrap();
        let (old, new) = manager.resize_clamped(id, 4096, 4096, 640, 480).unwrap();
        assert_eq!(old, rect(500, 400, 100, 80));
        assert_eq!(new, rect(0, 0, 640, 458));
        assert_eq!(manager.slot(id).unwrap().rect, new);
        assert_eq!(manager.resize_clamped(id, 0, 10, 640, 480), Err(-22));
    }

    #[test]
    fn focusing_already_focused_window_is_idempotent() {
        let mut manager = WindowManager::new();
        let lower = manager.create(rect(10, 20, 120, 90), b"Lower").unwrap();
        let upper = manager.create(rect(60, 50, 120, 90), b"Upper").unwrap();
        manager.focus(upper).unwrap();
        manager.clear_damage();
        manager.prepare_render_plan();

        let focused_z_order = manager.slot(upper).unwrap().z_order;
        let lower_z_order = manager.slot(lower).unwrap().z_order;

        manager.focus(upper).unwrap();

        assert_eq!(manager.focused(), Some(upper));
        assert_eq!(manager.slot(upper).unwrap().z_order, focused_z_order);
        assert_eq!(manager.slot(lower).unwrap().z_order, lower_z_order);
        assert!(!manager.render_plan_dirty.get());
        assert_eq!(manager.pending_damage(), None);
    }

    #[test]
    fn focusing_already_focused_window_ignores_higher_hidden_windows() {
        let mut manager = WindowManager::new();
        let focused = manager.create(rect(10, 20, 120, 90), b"Focused").unwrap();
        manager.focus(focused).unwrap();

        let hidden = manager.create(rect(60, 50, 120, 90), b"Hidden").unwrap();
        assert!(manager.slot(hidden).unwrap().z_order > manager.slot(focused).unwrap().z_order);
        manager.set_visible(hidden, false).unwrap();
        manager.clear_damage();
        manager.prepare_render_plan();

        let focused_z_order = manager.slot(focused).unwrap().z_order;
        let hidden_z_order = manager.slot(hidden).unwrap().z_order;
        manager.focus(focused).unwrap();

        assert_eq!(manager.focused(), Some(focused));
        assert_eq!(manager.slot(focused).unwrap().z_order, focused_z_order);
        assert_eq!(manager.slot(hidden).unwrap().z_order, hidden_z_order);
        assert!(!manager.render_plan_dirty.get());
        assert_eq!(manager.pending_damage(), None);
    }

    #[test]
    fn refocusing_window_raises_it_above_later_unfocused_creation() {
        let mut manager = WindowManager::new();
        let focused = manager.create(rect(10, 20, 120, 90), b"Focused").unwrap();
        manager.focus(focused).unwrap();
        manager.clear_damage();
        manager.prepare_render_plan();

        let later = manager.create(rect(60, 50, 120, 90), b"Later").unwrap();
        assert!(manager.slot(later).unwrap().z_order > manager.slot(focused).unwrap().z_order);

        manager.focus(focused).unwrap();

        assert!(manager.slot(focused).unwrap().z_order > manager.slot(later).unwrap().z_order);
        assert!(manager.render_plan_dirty.get());
        assert!(manager.pending_damage().is_some());
    }

    #[test]
    fn focus_invalidates_full_overlapping_window_bounds() {
        let mut manager = WindowManager::new();
        let lower = manager.create(rect(10, 20, 120, 90), b"Lower").unwrap();
        let upper = manager.create(rect(60, 50, 120, 90), b"Upper").unwrap();
        manager.focus(upper).unwrap();
        manager.clear_damage();

        let old_bounds = manager.rect(upper).unwrap().outer_rect().unwrap();
        let new_bounds = manager.rect(lower).unwrap().outer_rect().unwrap();
        let expected = union_rect(old_bounds, new_bounds).unwrap();

        manager.focus(lower).unwrap();

        let regions = manager.pending_damage_regions();
        assert!(
            regions
                .iter()
                .flatten()
                .any(|region| contains_rect(*region, old_bounds))
        );
        assert!(
            regions
                .iter()
                .flatten()
                .any(|region| contains_rect(*region, new_bounds))
        );
        assert!(
            regions
                .iter()
                .flatten()
                .all(|region| contains_rect(expected, *region))
        );
        assert_eq!(manager.pending_damage(), Some(expected));
    }

    #[test]
    fn alt_tab_focus_cycle_visits_each_visible_client_window() {
        let mut manager = WindowManager::new();
        let first = manager
            .create_for_process(100, rect(0, 0, 320, 240), b"First")
            .unwrap();
        let second = manager
            .create_for_process(101, rect(340, 0, 320, 240), b"Second")
            .unwrap();
        let third = manager
            .create_for_process(102, rect(0, 260, 320, 240), b"Third")
            .unwrap();
        manager.focus(first).unwrap();
        assert_eq!(manager.cycle_focus(), Some(second));
        assert_eq!(manager.cycle_focus(), Some(third));
        assert_eq!(manager.cycle_focus(), Some(first));
        manager.set_visible(second, false).unwrap();
        assert_eq!(manager.cycle_focus(), Some(third));
    }

    #[test]
    fn background_client_stays_below_the_initially_focused_window() {
        let mut manager = WindowManager::new();
        let terminal = manager
            .create_for_process(100, rect(80, 72, 800, 480), b"Terminal")
            .unwrap();
        manager.focus(terminal).unwrap();

        let demo = manager
            .create_for_process_background(101, rect(440, 418, 360, 200), b"Demo")
            .unwrap();
        let terminal_frame = alloc::vec![0x001C_1E22; 800 * 480];
        let demo_frame = alloc::vec![0x0010_1113; 360 * 200];
        manager.present(terminal, 1, &terminal_frame).unwrap();
        manager.present(demo, 1, &demo_frame).unwrap();

        let mut output = Canvas::new(960, 640, 960 * 640 * 4).unwrap();
        manager.composite(&mut output);
        assert_eq!(manager.hit_test(700, 570), Some(terminal));
        assert_eq!(output.pixel(700, 570), Some(0x001C_1E22));

        assert_eq!(manager.cycle_focus(), Some(demo));
        manager.composite(&mut output);
        assert_eq!(manager.hit_test(700, 570), Some(demo));
        assert_eq!(output.pixel(700, 570), Some(0x0010_1113));

        assert_eq!(manager.cycle_focus(), Some(terminal));
        manager.composite(&mut output);
        assert_eq!(manager.hit_test(700, 570), Some(terminal));
        assert_eq!(output.pixel(700, 570), Some(0x001C_1E22));
    }

    #[test]
    fn tiled_composition_matches_the_corresponding_full_screen_region() {
        let mut manager = WindowManager::new();
        let id = manager.create(rect(150, 40, 160, 100), b"Tiled").unwrap();
        let pixels = alloc::vec![0x0012_34AB; 160 * 100];
        manager.present(id, 1, &pixels).unwrap();

        let mut full = Canvas::new(400, 300, 400 * 300 * 4).unwrap();
        manager.composite(&mut full);
        let mut tile = Canvas::new(200, 150, 200 * 150 * 4).unwrap();
        manager.composite_region(&mut tile, 200, 0);

        for y in 0..tile.height() {
            for x in 0..tile.width() {
                assert_eq!(tile.pixel(x, y), full.pixel(x + 200, y));
            }
        }
    }

    #[test]
    fn foreign_process_cannot_mutate_or_close_an_owned_window() {
        let mut manager = WindowManager::new();
        let id = manager
            .create_for_process(100, rect(0, 0, 100, 80), b"Owner")
            .unwrap();
        let frame = alloc::vec![0x0012_3456; 100 * 80];
        assert_eq!(
            manager.present_for_process(101, id, 1, &frame, (0, 0, 100, 80)),
            Err(-13)
        );
        assert_eq!(
            manager.set_title_for_process(101, id, b"Intruder"),
            Err(-13)
        );
        assert_eq!(manager.close_owned(101, id), Err(-13));
        assert_eq!(manager.title(id), Ok("Owner"));
        assert_eq!(manager.frame_sequence(id), Ok(0));
        assert_eq!(manager.window_count(), 1);
    }
    #[test]
    fn moving_and_closing_window_restores_exact_underlying_framebuffer_pixels() {
        let mut manager = WindowManager::new();
        let lower = manager.create(rect(20, 20, 160, 120), b"Lower").unwrap();
        let middle = manager.create(rect(40, 40, 130, 100), b"Middle").unwrap();
        let upper = manager.create(rect(60, 60, 150, 110), b"Upper").unwrap();
        let lower_pixels = alloc::vec![0x0011_2233; 160 * 120];
        let middle_pixels = alloc::vec![0x0022_3344; 130 * 100];
        let upper_pixels = alloc::vec![0x0044_5566; 150 * 110];
        manager.present(lower, 1, &lower_pixels).unwrap();
        manager.present(middle, 1, &middle_pixels).unwrap();
        manager.present(upper, 1, &upper_pixels).unwrap();

        let mut framebuffer = Canvas::new(500, 400, 500 * 400 * 4).unwrap();
        manager.composite(&mut framebuffer);
        manager.clear_damage();
        framebuffer.clear_damage();

        manager.move_to(upper, 250, 80).unwrap();
        for damage in manager.pending_damage_regions().into_iter().flatten() {
            manager.composite_region_damage(&mut framebuffer, 0, 0, damage);
        }

        // The old upper-window footprint reveals the lower window where it
        // overlaps, and the newly moved window is drawn at its final position.
        assert_eq!(framebuffer.pixel(100, 120), Some(0x0022_3344));
        assert_eq!(framebuffer.pixel(300, 160), Some(0x0044_5566));
        assert_eq!(framebuffer.pixel(190, 180), Some(BACKGROUND));

        manager.clear_damage();
        framebuffer.clear_damage();
        manager.close(upper).unwrap();
        for damage in manager.pending_damage_regions().into_iter().flatten() {
            manager.composite_region_damage(&mut framebuffer, 0, 0, damage);
        }
        assert_eq!(framebuffer.pixel(300, 160), Some(BACKGROUND));
        assert_eq!(framebuffer.pixel(100, 120), Some(0x0022_3344));

        manager.clear_damage();
        framebuffer.clear_damage();
        manager.close(middle).unwrap();
        for damage in manager.pending_damage_regions().into_iter().flatten() {
            manager.composite_region_damage(&mut framebuffer, 0, 0, damage);
        }
        assert_eq!(framebuffer.pixel(100, 120), Some(0x0011_2233));
    }

    #[test]
    fn shrinking_window_restores_exposed_framebuffer_to_background() {
        let mut manager = WindowManager::new();
        let id = manager.create(rect(30, 30, 160, 120), b"Resize").unwrap();
        let pixels = alloc::vec![0x0033_5577; 160 * 120];
        manager.present(id, 1, &pixels).unwrap();

        let mut framebuffer = Canvas::new(300, 240, 300 * 240 * 4).unwrap();
        manager.composite(&mut framebuffer);
        manager.clear_damage();
        framebuffer.clear_damage();

        manager.resize_exact(id, 120, 80, 300, 240).unwrap();
        for damage in manager.pending_damage_regions().into_iter().flatten() {
            manager.composite_region_damage(&mut framebuffer, 0, 0, damage);
        }

        assert_eq!(framebuffer.pixel(50, 70), Some(BACKGROUND));
        assert_eq!(framebuffer.pixel(170, 150), Some(BACKGROUND));
        assert_eq!(framebuffer.pixel(150, 120), Some(BACKGROUND));
    }

    #[test]
    fn shrinking_then_restoring_window_size_matches_full_recomposition() {
        let mut manager = WindowManager::new();
        let lower = manager.create(rect(10, 10, 220, 170), b"Lower").unwrap();
        let upper = manager.create(rect(30, 30, 160, 120), b"Upper").unwrap();
        manager
            .present(lower, 1, &alloc::vec![0x0011_2233; 220 * 170])
            .unwrap();
        manager
            .present(upper, 1, &alloc::vec![0x0044_5566; 160 * 120])
            .unwrap();

        let mut incremental = Canvas::new(300, 240, 300 * 240 * 4).unwrap();
        manager.composite(&mut incremental);
        manager.clear_damage();

        manager.resize_exact(upper, 100, 70, 300, 240).unwrap();
        let shrink_damage = manager.pending_damage_regions();
        manager.composite_damage_regions(&mut incremental, 0, 0, &shrink_damage);
        manager.clear_damage();

        // Growing allocates a fresh client surface. Its old larger footprint
        // must not reappear from stale framebuffer pixels after the reverse
        // resize; the entire affected scene must match a clean composition.
        manager.resize_exact(upper, 160, 120, 300, 240).unwrap();
        let restore_damage = manager.pending_damage_regions();
        manager.composite_damage_regions(&mut incremental, 0, 0, &restore_damage);

        let mut reference = Canvas::new(300, 240, 300 * 240 * 4).unwrap();
        manager.composite(&mut reference);
        for y in 0..240 {
            for x in 0..300 {
                assert_eq!(
                    incremental.pixel(x, y),
                    reference.pixel(x, y),
                    "reverse-resize damage mismatch at ({x}, {y})"
                );
            }
        }
        assert_eq!(incremental.pixel(100, 100), Some(BACKGROUND));
        assert_eq!(incremental.pixel(220, 180), Some(0x0011_2233));
    }

    #[test]
    fn damage_region_capacity_overflow_coalesces_the_least_overdraw_pair() {
        let mut manager = WindowManager::new();
        let mut original = [WindowRect::default(); 17];
        for (index, region) in original.iter_mut().enumerate() {
            *region = rect(index as i32 * 20, 0, 5, 5);
            manager.invalidate(*region);
        }

        assert!(!manager.pending_damage_overflowed());
        let regions = manager.pending_damage_regions();
        assert_eq!(regions.iter().flatten().count(), 16);
        assert!(regions.contains(&Some(rect(0, 0, 25, 5))));

        // Every originally invalidated pixel remains covered after coalescing.
        for dirty in original {
            for y in dirty.y..dirty.y + dirty.height as i32 {
                for x in dirty.x..dirty.x + dirty.width as i32 {
                    assert!(
                        regions.iter().flatten().any(|region| {
                            x >= region.x
                                && y >= region.y
                                && (x as i64) < region.x as i64 + region.width as i64
                                && (y as i64) < region.y as i64 + region.height as i64
                        }),
                        "lost invalidation at ({x}, {y})"
                    );
                }
            }
        }

        manager.clear_damage();
        assert!(!manager.pending_damage_overflowed());
        assert!(manager.pending_damage_regions().iter().all(Option::is_none));
    }

    #[test]
    fn damage_region_overflow_preserves_every_pixel_across_generated_sequences() {
        const SIZE: usize = 48;
        let mut seed = 0x4f1b_bcdd_u32;

        for case in 0..64 {
            let mut manager = WindowManager::new();
            let mut expected = [[false; SIZE]; SIZE];

            for _ in 0..48 {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let x = (seed as usize % SIZE) as i32;
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let y = (seed as usize % SIZE) as i32;
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let width = seed % 13 + 1;
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let height = seed % 13 + 1;
                let damage = rect(x, y, width, height);

                if let Some(clipped) = intersect_rect(damage, rect(0, 0, SIZE as u32, SIZE as u32))
                {
                    for row in clipped.y as usize..(clipped.y as usize + clipped.height as usize) {
                        for column in
                            clipped.x as usize..(clipped.x as usize + clipped.width as usize)
                        {
                            expected[row][column] = true;
                        }
                    }
                }
                manager.invalidate(damage);
            }

            assert!(
                !manager.pending_damage_overflowed(),
                "bounded coordinates must keep the aggregate representable in case {case}"
            );
            let regions = manager.pending_damage_regions();
            assert!(regions.iter().flatten().count() <= 16);

            for (y, row) in expected.iter().enumerate() {
                for (x, dirty) in row.iter().copied().enumerate() {
                    if !dirty {
                        continue;
                    }
                    assert!(
                        regions.iter().flatten().any(|region| {
                            region.x <= x as i32
                                && (x as i64) < region.x as i64 + i64::from(region.width)
                                && region.y <= y as i32
                                && (y as i64) < region.y as i64 + i64::from(region.height)
                        }),
                        "damage coalescing lost pixel ({x}, {y}) in case {case}"
                    );
                }
            }
        }
    }

    #[test]
    fn unrepresentable_damage_union_forces_full_repaint() {
        let mut manager = WindowManager::new();
        manager.invalidate(rect(-2_000_000_000, 0, 3_000_000_000, 10));
        manager.invalidate(rect(1_000_000_000, 0, 3_000_000_000, 10));
        assert!(manager.pending_damage_overflowed());
        assert_eq!(manager.pending_damage_regions().iter().flatten().count(), 2);
        manager.clear_damage();
        assert!(!manager.pending_damage_overflowed());
    }

    #[test]
    fn overflow_union_preserves_a_neighbor_when_merging_it_adds_overdraw() {
        let mut manager = WindowManager::new();
        let original = [
            rect(20, 0, 3, 1),
            rect(27, 35, 3, 1),
            rect(16, 29, 3, 1),
            rect(15, 6, 1, 4),
            rect(1, 36, 4, 4),
            rect(20, 4, 2, 2),
            rect(23, 14, 3, 2),
            rect(2, 15, 1, 3),
            rect(30, 17, 2, 3),
            rect(9, 27, 2, 3),
            rect(26, 0, 2, 2),
            rect(37, 34, 4, 2),
            rect(27, 8, 4, 3),
            rect(17, 31, 2, 1),
            rect(23, 28, 2, 3),
            rect(22, 37, 2, 2),
            rect(16, 30, 1, 4),
        ];
        for region in original {
            manager.invalidate(region);
        }

        let regions = manager.pending_damage_regions();
        assert_eq!(
            regions.iter().flatten().count(),
            16,
            "positive-overdraw overlap should remain separate instead of expanding the repaint"
        );
        for dirty in original {
            for y in dirty.y..dirty.y + dirty.height as i32 {
                for x in dirty.x..dirty.x + dirty.width as i32 {
                    assert!(
                        regions.iter().flatten().any(|region| {
                            region.x <= x
                                && x < region.x + region.width as i32
                                && region.y <= y
                                && y < region.y + region.height as i32
                        }),
                        "overflow normalization dropped pixel ({x}, {y})"
                    );
                }
            }
        }
    }

    #[test]
    fn very_large_overlapping_damage_does_not_overflow_merge_cost() {
        let mut manager = WindowManager::new();
        manager.invalidate(WindowRect {
            x: 0,
            y: 0,
            width: 4_000_000_000,
            height: 4_000_000_000,
        });
        manager.invalidate(WindowRect {
            x: 200_000_000,
            y: 200_000_000,
            width: 4_000_000_000,
            height: 4_000_000_000,
        });

        assert_eq!(
            manager.pending_damage_regions().iter().flatten().count(),
            2,
            "a positive-overdraw merge must not be mistaken for zero after area addition"
        );
    }

    #[test]
    fn surface_damage_conversion_preserves_client_to_desktop_origin() {
        let client = rect(120, 80, 200, 140);
        assert_eq!(
            surface_damage_to_desktop(
                client,
                SurfaceDamage {
                    x: 7,
                    y: 9,
                    width: 30,
                    height: 20,
                },
            ),
            Some(rect(127, 89, 30, 20))
        );
    }

    #[test]
    fn surface_damage_conversion_rejects_empty_or_out_of_bounds_regions() {
        let client = rect(120, 80, 200, 140);
        assert_eq!(
            surface_damage_to_desktop(
                client,
                SurfaceDamage {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 1
                },
            ),
            None
        );
        assert_eq!(
            surface_damage_to_desktop(
                client,
                SurfaceDamage {
                    x: 199,
                    y: 0,
                    width: 2,
                    height: 1
                },
            ),
            None
        );
        assert_eq!(
            surface_damage_to_desktop(
                client,
                SurfaceDamage {
                    x: u32::MAX,
                    y: 0,
                    width: 1,
                    height: 1
                },
            ),
            None
        );
    }

    #[test]
    fn surface_damage_conversion_rejects_unrepresentable_desktop_coordinates() {
        let client = WindowRect {
            x: i32::MAX - 2,
            y: 10,
            width: 10,
            height: 10,
        };
        assert_eq!(
            surface_damage_to_desktop(
                client,
                SurfaceDamage {
                    x: 3,
                    y: 0,
                    width: 1,
                    height: 1
                },
            ),
            None
        );
    }

    #[test]
    fn damage_union_area_small_region_fast_path_counts_overlaps_exactly() {
        let bounds = rect(0, 0, 10, 10);
        let cases = [
            [Some(rect(1, 1, 4, 4)), None, None],
            [Some(rect(1, 1, 5, 5)), Some(rect(3, 3, 5, 5)), None],
            [
                Some(rect(0, 0, 7, 7)),
                Some(rect(2, 2, 7, 7)),
                Some(rect(4, 0, 4, 9)),
            ],
            [
                Some(rect(-2, -2, 5, 5)),
                Some(rect(1, 1, 5, 5)),
                Some(rect(8, 8, 5, 5)),
            ],
        ];
        let expected = [16u128, 41, 75, 34];

        for (damages, expected_area) in cases.into_iter().zip(expected) {
            let mut input = [None; 16];
            input[..3].copy_from_slice(&damages);
            let (area, count) = damage_union_area_within(&input, bounds);
            let expected_count = damages
                .iter()
                .flatten()
                .filter(|damage| intersect_rect(**damage, bounds).is_some())
                .count();
            assert_eq!(area, expected_area);
            assert_eq!(count, expected_count);
        }
    }

    #[test]
    fn damage_union_area_small_region_fast_path_matches_pixel_coverage() {
        let bounds = rect(0, 0, 8, 8);
        let mut seed = 0x91e1_0da5u32;

        for _case in 0..512 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let rectangle_count = (seed % 4) as usize;
            let mut damages = [None; 16];

            for damage in damages.iter_mut().take(rectangle_count) {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let x = (seed % 15) as i32 - 3;
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let y = (seed % 15) as i32 - 3;
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let width = seed % 10;
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let height = seed % 10;
                *damage = Some(rect(x, y, width, height));
            }

            let (covered_area, covered_count) = damage_union_area_within(&damages, bounds);
            let mut pixels = [[false; 8]; 8];
            let mut expected_count = 0usize;

            for damage in damages.iter().flatten().copied() {
                let Some(clipped) = intersect_rect(damage, bounds) else {
                    continue;
                };
                expected_count += 1;
                for y in clipped.y as usize..(clipped.y as usize + clipped.height as usize) {
                    for x in clipped.x as usize..(clipped.x as usize + clipped.width as usize) {
                        pixels[y][x] = true;
                    }
                }
            }

            let expected_area = pixels
                .iter()
                .flat_map(|row| row.iter())
                .filter(|covered| **covered)
                .count() as u128;
            assert_eq!(covered_area, expected_area, "case {_case}");
            assert_eq!(covered_count, expected_count, "case {_case}");
        }
    }

    #[test]
    fn damage_union_area_y_sweep_matches_pixel_coverage_for_bounded_rectangles() {
        let bounds = rect(0, 0, 8, 8);
        let mut seed = 0x6d2b_79f5u32;
        for _case in 0..256 {
            let mut damages = [None; 16];
            for slot in &mut damages {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let x = (seed % 13) as i32 - 2;
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let y = (seed % 13) as i32 - 2;
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let width = seed % 9;
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let height = seed % 9;
                *slot = Some(rect(x, y, width, height));
            }

            let (swept_area, swept_count) = damage_union_area_within(&damages, bounds);
            let mut pixels = [[false; 8]; 8];
            let mut clipped_count = 0usize;
            for damage in damages.iter().flatten().copied() {
                let Some(clipped) = intersect_rect(damage, bounds) else {
                    continue;
                };
                clipped_count += 1;
                for y in clipped.y as usize..(clipped.y as usize + clipped.height as usize) {
                    for x in clipped.x as usize..(clipped.x as usize + clipped.width as usize) {
                        pixels[y][x] = true;
                    }
                }
            }
            let pixel_area = pixels
                .iter()
                .flat_map(|row| row.iter())
                .filter(|covered| **covered)
                .count() as u128;
            assert_eq!(swept_area, pixel_area);
            assert_eq!(swept_count, clipped_count);
        }
    }

    #[test]
    fn damage_union_area_sweep_handles_repeated_band_edges() {
        let bounds = rect(0, 0, 8, 8);
        let damages = [
            Some(rect(0, 0, 4, 4)),
            Some(rect(2, 0, 4, 4)),
            Some(rect(0, 4, 4, 4)),
            Some(rect(2, 4, 4, 4)),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ];

        let (covered_area, region_count) = damage_union_area_within(&damages, bounds);
        assert_eq!(covered_area, 48);
        assert_eq!(region_count, 4);
    }

    #[test]
    fn composition_skips_damage_outside_all_visible_fragments() {
        let mut manager = WindowManager::new();
        let lower = manager.create(rect(0, 0, 200, 160), b"Lower").unwrap();
        let left = manager
            .create(rect(20, 30, 96, 100), b"Left cover")
            .unwrap();
        let right = manager
            .create(rect(104, 30, 96, 100), b"Right cover")
            .unwrap();

        let left_outer = manager.rect(left).unwrap().outer_rect().unwrap();
        let right_outer = manager.rect(right).unwrap().outer_rect().unwrap();
        let left_client = manager.rect(left).unwrap().client_rect().unwrap();
        let right_client = manager.rect(right).unwrap().client_rect().unwrap();
        let damage_top = left_client.y.max(right_client.y);
        let damage_bottom = (left_client.y as i64 + left_client.height as i64)
            .min(right_client.y as i64 + right_client.height as i64);
        let damage_left = left_outer.x.min(right_outer.x);
        let damage_right = (left_outer.x as i64 + left_outer.width as i64)
            .max(right_outer.x as i64 + right_outer.width as i64);
        let damage = rect(
            damage_left,
            damage_top,
            (damage_right - damage_left as i64) as u32,
            (damage_bottom - damage_top as i64) as u32,
        );

        // The two higher windows jointly cover the complete damage rectangle,
        // while neither one contains it individually (so the occlusion-floor
        // shortcut cannot discard the lower window on its own).
        assert!(!contains_rect(left_outer, damage));
        assert!(!contains_rect(right_outer, damage));
        assert!(contains_rect(
            manager.rect(lower).unwrap().outer_rect().unwrap(),
            damage
        ));

        manager.prepare_render_plan();
        let expected_visible_fragments = {
            let plan = manager.render_plan.borrow();
            plan.elements[..plan.count]
                .iter()
                .map(|element| element.visible_count as u64)
                .sum::<u64>()
        };
        let mut output = Canvas::new(240, 200, 240 * 200 * 4).unwrap();
        manager.composite_region_damage(&mut output, 0, 0, damage);

        let stats = manager.take_composition_stats();
        assert_eq!(stats.damage_candidates, 3);
        // Each candidate's retained fragments are intersected exactly once,
        // including the lower window whose fragments are all outside this damage.
        assert_eq!(stats.visible_fragments_tested, expected_visible_fragments);
    }

    #[test]
    fn output_damage_intersection_skips_tiles_without_damage() {
        let manager = WindowManager::new();
        let damages = [
            Some(rect(0, 0, 20, 20)),
            Some(rect(40, 40, 10, 10)),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ];
        assert!(manager.output_damage_intersects_tile(&damages, rect(10, 10, 20, 20)));
        assert!(!manager.output_damage_intersects_tile(&damages, rect(100, 100, 20, 20)));
        assert!(!manager.output_damage_intersects_tile(&damages, rect(20, 0, 20, 20)));
    }

    #[test]
    fn output_damage_planner_promotes_dense_multi_region_damage_to_one_tile() {
        let manager = WindowManager::new();
        let tile = rect(0, 0, 100, 100);
        let damages = [
            Some(rect(0, 0, 24, 100)),
            Some(rect(25, 0, 24, 100)),
            Some(rect(50, 0, 24, 100)),
            Some(rect(75, 0, 24, 100)),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ];
        let plan = manager.plan_output_damage(&damages, tile);
        assert!(plan.promoted_to_full_tile);
        assert_eq!(plan.regions.iter().flatten().count(), 1);
        assert_eq!(plan.regions[0], Some(tile));
        assert_eq!(plan.input_pixels, 9_600);
    }

    #[test]
    fn output_damage_planner_does_not_promote_duplicate_dense_regions() {
        let manager = WindowManager::new();
        let tile = rect(0, 0, 100, 100);
        let damages = [
            Some(rect(0, 0, 75, 100)),
            Some(rect(0, 0, 75, 100)),
            Some(rect(0, 0, 75, 100)),
            Some(rect(0, 0, 75, 100)),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ];

        let plan = manager.plan_output_damage(&damages, tile);
        assert!(
            !plan.promoted_to_full_tile,
            "four duplicate regions normalize to one region and should not trigger dense promotion"
        );
        assert_eq!(plan.input_region_count, 4);
        assert_eq!(plan.input_pixels, 7_500);
        assert_eq!(plan.regions[0], Some(rect(0, 0, 75, 100)));
        assert!(plan.regions[1..].iter().all(Option::is_none));
    }

    #[test]
    fn output_damage_planner_normalizes_duplicate_inputs_before_union_sweep() {
        let manager = WindowManager::new();
        let tile = rect(0, 0, 100, 100);
        let mut damages = [None; 16];
        for damage in &mut damages {
            *damage = Some(rect(10, 10, 75, 100));
        }

        let plan = manager.plan_output_damage(&damages, tile);

        assert!(!plan.promoted_to_full_tile);
        assert_eq!(plan.input_region_count, 16);
        assert_eq!(plan.input_pixels, 6_750);
        assert_eq!(plan.regions.iter().flatten().count(), 1);
        assert_eq!(plan.regions[0], Some(rect(10, 10, 75, 90)));
    }

    #[test]
    fn output_damage_planner_uses_inclusive_coverage_threshold() {
        let manager = WindowManager::new();
        let tile = rect(0, 0, 100, 100);
        let at_threshold = [
            Some(rect(0, 0, 20, 100)),
            Some(rect(25, 0, 20, 100)),
            Some(rect(50, 0, 20, 100)),
            Some(rect(75, 0, 15, 100)),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ];
        let at_threshold_plan = manager.plan_output_damage(&at_threshold, tile);
        assert!(at_threshold_plan.promoted_to_full_tile);
        assert_eq!(at_threshold_plan.input_pixels, 7_500);

        let below_threshold = [
            Some(rect(0, 0, 20, 100)),
            Some(rect(25, 0, 20, 100)),
            Some(rect(50, 0, 20, 100)),
            Some(rect(75, 0, 14, 100)),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ];
        let below_threshold_plan = manager.plan_output_damage(&below_threshold, tile);
        assert!(!below_threshold_plan.promoted_to_full_tile);
        assert_eq!(below_threshold_plan.input_pixels, 7_400);
    }

    #[test]
    fn output_damage_planner_does_not_promote_sparse_regions() {
        let manager = WindowManager::new();
        let tile = rect(0, 0, 100, 100);
        let damages = [
            Some(rect(0, 0, 10, 10)),
            Some(rect(30, 30, 10, 10)),
            Some(rect(60, 60, 10, 10)),
            Some(rect(90, 90, 10, 10)),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ];
        let plan = manager.plan_output_damage(&damages, tile);
        assert!(!plan.promoted_to_full_tile);
        assert_eq!(plan.regions, damages);
    }

    #[test]
    fn output_damage_planner_counts_overlapping_regions_once() {
        let manager = WindowManager::new();
        let tile = rect(0, 0, 100, 100);
        let damages = [
            Some(rect(0, 0, 60, 60)),
            Some(rect(0, 0, 60, 60)),
            Some(rect(0, 0, 60, 60)),
            Some(rect(0, 0, 60, 60)),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ];
        let plan = manager.plan_output_damage(&damages, tile);
        assert!(
            !plan.promoted_to_full_tile,
            "duplicate rectangles cover only 36% of the tile"
        );
        assert_eq!(plan.regions[0], Some(rect(0, 0, 60, 60)));
        assert!(plan.regions[1..].iter().all(Option::is_none));
        assert_eq!(plan.input_region_count, 4);
        assert_eq!(plan.input_pixels, 3_600);
    }

    #[test]
    fn prepared_damage_composition_matches_general_normalizing_path() {
        let mut manager = WindowManager::new();
        let lower = manager.create(rect(10, 10, 96, 64), b"Lower").unwrap();
        let upper = manager.create(rect(35, 25, 96, 64), b"Upper").unwrap();
        manager
            .present(lower, 1, &alloc::vec![0x0011_2233; 96 * 64])
            .unwrap();
        manager
            .present(upper, 1, &alloc::vec![0x0044_5566; 96 * 64])
            .unwrap();

        let mut prepared_output = Canvas::new(120, 100, 120 * 100 * 4).unwrap();
        let mut general_output = Canvas::new(120, 100, 120 * 100 * 4).unwrap();
        manager.composite(&mut prepared_output);
        manager.composite(&mut general_output);
        manager.slots[lower.slot()].pixels.fill(0x0077_8899);

        let mut damages = [None; 16];
        damages[0] = Some(rect(15, 35, 40, 12));
        damages[1] = Some(rect(35, 35, 35, 12));
        damages[2] = Some(rect(20, 38, 8, 4));
        damages[3] = Some(rect(200, 200, 10, 10));
        let tile = rect(0, 0, 120, 100);
        let plan = manager.plan_output_damage(&damages, tile);
        assert!(!plan.promoted_to_full_tile);
        assert_eq!(plan.input_region_count, 3);
        assert_eq!(plan.regions.iter().flatten().count(), 1);

        manager.composite_prepared_damage_regions(&mut prepared_output, 0, 0, &plan.regions);
        manager.composite_damage_regions(&mut general_output, 0, 0, &damages);
        for y in 0..100 {
            for x in 0..120 {
                assert_eq!(
                    prepared_output.pixel(x, y),
                    general_output.pixel(x, y),
                    "prepared damage mismatch at ({x}, {y})"
                );
            }
        }
    }

    #[test]
    fn output_damage_planner_clips_coverage_to_each_output_tile() {
        let manager = WindowManager::new();
        let tile = rect(50, 50, 100, 100);
        let damages = [
            Some(rect(0, 50, 70, 100)),
            Some(rect(75, 50, 20, 100)),
            Some(rect(100, 50, 20, 100)),
            Some(rect(125, 50, 15, 100)),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ];
        let plan = manager.plan_output_damage(&damages, tile);
        assert!(plan.promoted_to_full_tile);
        assert_eq!(plan.regions[0], Some(tile));
        assert_eq!(plan.input_pixels, 7_500);
    }

    #[test]
    fn disjoint_damage_regions_do_not_expand_into_the_corridor_between_them() {
        let mut manager = WindowManager::new();
        manager.invalidate(rect(10, 10, 100, 80));
        manager.invalidate(rect(700, 500, 100, 80));

        let regions = manager.pending_damage_regions();
        let collected: alloc::vec::Vec<_> = regions.into_iter().flatten().collect();
        assert_eq!(collected.len(), 2);
        assert!(collected.contains(&rect(10, 10, 100, 80)));
        assert!(collected.contains(&rect(700, 500, 100, 80)));
        assert_eq!(manager.pending_damage(), Some(rect(10, 10, 790, 570)));
    }

    #[test]
    fn prepared_damage_batch_discovers_scene_candidates_in_one_pass() {
        let mut manager = WindowManager::new();
        let lower = manager.create(rect(12, 18, 180, 130), b"Lower").unwrap();
        let upper = manager.create(rect(70, 55, 150, 110), b"Upper").unwrap();
        manager
            .present(lower, 1, &alloc::vec![0x0011_2233; 180 * 130])
            .unwrap();
        manager
            .present(upper, 1, &alloc::vec![0x0044_5566; 150 * 110])
            .unwrap();

        let mut prepared_output = Canvas::new(320, 240, 320 * 240 * 4).unwrap();
        let mut reference_output = Canvas::new(320, 240, 320 * 240 * 4).unwrap();
        manager.composite(&mut prepared_output);
        manager.composite(&mut reference_output);
        manager.take_composition_stats();
        manager.slots[lower.slot()].pixels.fill(0x0077_8899);

        let mut damages = [None; 16];
        // Preserve the overlapping L-shaped pair as separate exact regions.
        damages[0] = Some(rect(80, 60, 50, 10));
        damages[1] = Some(rect(80, 60, 10, 40));
        damages[2] = Some(rect(250, 180, 25, 20));
        let tile = rect(0, 0, 320, 240);
        let plan = manager.plan_output_damage(&damages, tile);
        assert_eq!(plan.regions.iter().flatten().count(), 3);

        manager.composite_prepared_damage_regions(&mut prepared_output, 0, 0, &plan.regions);
        let stats = manager.take_composition_stats();
        assert_eq!(
            stats.windows_examined, 2,
            "all prepared regions must share one retained-scene candidate-discovery pass"
        );
        assert_eq!(stats.damage_candidates, 4);
        assert_eq!(stats.occluded_candidates, 2);

        for damage in plan.regions.into_iter().flatten() {
            manager.composite_region_damage(&mut reference_output, 0, 0, damage);
        }
        for y in 0..240 {
            for x in 0..320 {
                assert_eq!(
                    prepared_output.pixel(x, y),
                    reference_output.pixel(x, y),
                    "batched prepared composition mismatch at ({x}, {y})"
                );
            }
        }
    }

    #[test]
    fn batched_damage_composition_matches_individual_region_composition() {
        let mut manager = WindowManager::new();
        let lower = manager.create(rect(12, 18, 180, 130), b"Lower").unwrap();
        let upper = manager.create(rect(70, 55, 150, 110), b"Upper").unwrap();
        manager
            .present(lower, 1, &alloc::vec![0x0011_2233; 180 * 130])
            .unwrap();
        manager
            .present(upper, 1, &alloc::vec![0x0044_5566; 150 * 110])
            .unwrap();

        let mut reference = Canvas::new(320, 240, 320 * 240 * 4).unwrap();
        let mut batched = Canvas::new(320, 240, 320 * 240 * 4).unwrap();
        manager.composite(&mut reference);
        manager.composite(&mut batched);
        manager.clear_damage();
        reference.clear_damage();
        batched.clear_damage();

        let mut damages = [None; 16];
        damages[0] = Some(rect(4, 8, 35, 40));
        damages[1] = Some(rect(110, 75, 50, 45));
        damages[2] = Some(rect(250, 180, 30, 25));
        for damage in damages.into_iter().flatten() {
            manager.composite_region_damage(&mut reference, 0, 0, damage);
        }
        let clipped = manager.composite_damage_regions(&mut batched, 0, 0, &damages);
        assert_eq!(clipped[3], None);
        for y in 0..240 {
            for x in 0..320 {
                assert_eq!(
                    batched.pixel(x, y),
                    reference.pixel(x, y),
                    "pixel mismatch at ({x}, {y})"
                );
            }
        }
    }

    #[test]
    fn overlapping_l_shaped_damage_keeps_their_exact_regions_separate() {
        let mut manager = WindowManager::new();
        manager.invalidate(rect(10, 10, 100, 80));
        manager.invalidate(rect(90, 50, 100, 80));

        let regions = manager.pending_damage_regions();
        let collected: alloc::vec::Vec<_> = regions.into_iter().flatten().collect();
        assert_eq!(collected.len(), 2);
        assert!(collected.contains(&rect(10, 10, 100, 80)));
        assert!(collected.contains(&rect(90, 50, 100, 80)));
    }

    #[test]
    fn client_damage_with_dirty_scene_uses_conservative_output_invalidation() {
        let mut manager = WindowManager::new();
        let id = manager
            .create(rect(20, 20, 120, 90), b"Dirty scene")
            .unwrap();
        let first_frame = alloc::vec![0x0011_2233; 120 * 90];
        manager.present(id, 1, &first_frame).unwrap();
        manager.clear_damage();

        let next_frame = alloc::vec![0x0044_5566; 120 * 90];
        manager
            .present_damage(id, 2, &next_frame, (8, 6, 12, 10))
            .unwrap();

        assert!(manager.pending_damage_regions().iter().any(Option::is_some));
    }

    #[test]
    fn client_updates_to_fully_occluded_windows_do_not_create_output_damage() {
        let mut manager = WindowManager::new();
        let lower = manager.create(rect(20, 20, 120, 90), b"Lower").unwrap();
        let upper = manager.create(rect(20, 20, 120, 90), b"Upper").unwrap();
        let lower_frame = alloc::vec![0x0011_2233; 120 * 90];
        let upper_frame = alloc::vec![0x0044_5566; 120 * 90];
        manager.present(lower, 1, &lower_frame).unwrap();
        manager.present(upper, 1, &upper_frame).unwrap();
        manager.prepare_render_plan();
        manager.clear_damage();

        let updated_frame = alloc::vec![0x0077_8899; 120 * 90];
        manager
            .present_damage(lower, 2, &updated_frame, (0, 0, 120, 90))
            .unwrap();

        assert!(manager.pending_damage_regions().iter().all(Option::is_none));
        assert_eq!(manager.pending_damage(), None);
    }

    #[test]
    fn client_updates_propagate_only_into_visible_output_fragments() {
        let mut manager = WindowManager::new();
        let lower = manager.create(rect(10, 10, 100, 80), b"Lower").unwrap();
        let upper = manager.create(rect(60, 10, 96, 80), b"Upper").unwrap();
        let lower_frame = alloc::vec![0x0011_2233; 100 * 80];
        let upper_frame = alloc::vec![0x0044_5566; 96 * 80];
        manager.present(lower, 1, &lower_frame).unwrap();
        manager.present(upper, 1, &upper_frame).unwrap();
        manager.prepare_render_plan();
        manager.clear_damage();

        let updated_frame = alloc::vec![0x0077_8899; 100 * 80];
        manager
            .present_damage(lower, 2, &updated_frame, (0, 0, 100, 80))
            .unwrap();

        let regions: alloc::vec::Vec<_> = manager
            .pending_damage_regions()
            .into_iter()
            .flatten()
            .collect();
        assert!(!regions.is_empty());
        for region in regions {
            assert!(region.x >= 10);
            assert!(region.x as i64 + region.width as i64 <= 60);
        }

        // The lower surface update is retained even though its right half was
        // occluded. Closing the upper window must reveal the newly accepted
        // client pixels, not the previous frame.
        manager.clear_damage();
        manager.close(upper).unwrap();
        let mut output = Canvas::new(130, 120, 130 * 120 * 4).unwrap();
        for damage in manager.pending_damage_regions().into_iter().flatten() {
            manager.composite_region_damage(&mut output, 0, 0, damage);
        }
        assert_eq!(output.pixel(80, 50), Some(0x0077_8899));
    }

    const MAX_TEST_RENDER_OPS: usize = 32;

    #[derive(Clone, Copy)]
    enum TestRenderOp<'a> {
        Copy {
            destination_x: usize,
            destination_y: usize,
            source: &'a [u32],
            source_stride: usize,
            source_x: usize,
            source_y: usize,
            width: usize,
            height: usize,
        },
        Fill {
            x: i32,
            y: i32,
            width: u32,
            height: u32,
            color: u32,
        },
        Text {
            x: i32,
            y: i32,
            text: &'a str,
            color: u32,
        },
        Line {
            x0: i32,
            y0: i32,
            x1: i32,
            y1: i32,
            color: u32,
        },
    }

    #[derive(Clone, Copy, Default)]
    struct TestBatchStats {
        raw_operations: usize,
        batched_operations: usize,
        overflow_fallback: bool,
        scratch_bytes: usize,
    }

    fn push_test_render_op<'a>(
        operations: &mut [Option<TestRenderOp<'a>>; MAX_TEST_RENDER_OPS],
        count: &mut usize,
        next: TestRenderOp<'a>,
    ) -> bool {
        if *count != 0 {
            let previous = operations[*count - 1].as_mut().unwrap();
            match (previous, next) {
                (
                    TestRenderOp::Fill {
                        x: previous_x,
                        y: previous_y,
                        width: previous_width,
                        height: previous_height,
                        color: previous_color,
                    },
                    TestRenderOp::Fill {
                        x: next_x,
                        y: next_y,
                        width: next_width,
                        height: next_height,
                        color: next_color,
                    },
                ) if *previous_y == next_y
                    && *previous_height == next_height
                    && *previous_color == next_color
                    && (*previous_x).saturating_add(*previous_width as i32) == next_x =>
                {
                    *previous_width = (*previous_width).saturating_add(next_width);
                    return true;
                }
                (
                    TestRenderOp::Copy {
                        destination_x: previous_destination_x,
                        destination_y: previous_destination_y,
                        source: previous_source,
                        source_stride: previous_stride,
                        source_x: previous_source_x,
                        source_y: previous_source_y,
                        width: previous_width,
                        height: previous_height,
                    },
                    TestRenderOp::Copy {
                        destination_x: next_destination_x,
                        destination_y: next_destination_y,
                        source: next_source,
                        source_stride: next_stride,
                        source_x: next_source_x,
                        source_y: next_source_y,
                        width: next_width,
                        height: next_height,
                    },
                ) if core::ptr::eq(*previous_source, next_source)
                    && *previous_stride == next_stride
                    && *previous_destination_y == next_destination_y
                    && *previous_source_y == next_source_y
                    && *previous_height == next_height
                    && (*previous_destination_x).saturating_add(*previous_width)
                        == next_destination_x
                    && (*previous_source_x).saturating_add(*previous_width) == next_source_x =>
                {
                    *previous_width = previous_width.saturating_add(next_width);
                    return true;
                }
                _ => {}
            }
        }
        if *count == operations.len() {
            return false;
        }
        operations[*count] = Some(next);
        *count += 1;
        true
    }

    fn record_test_render_op<'a>(
        operations: &mut [Option<TestRenderOp<'a>>; MAX_TEST_RENDER_OPS],
        count: &mut usize,
        stats: &mut TestBatchStats,
        operation: TestRenderOp<'a>,
    ) -> bool {
        stats.raw_operations = stats.raw_operations.saturating_add(1);
        push_test_render_op(operations, count, operation)
    }

    fn execute_test_render_op(output: &mut Canvas, operation: TestRenderOp<'_>) {
        match operation {
            TestRenderOp::Copy {
                destination_x,
                destination_y,
                source,
                source_stride,
                source_x,
                source_y,
                width,
                height,
            } => {
                let _ = output.copy_rect_from_slice(
                    destination_x,
                    destination_y,
                    source,
                    source_stride,
                    source_x,
                    source_y,
                    width,
                    height,
                );
            }
            TestRenderOp::Fill {
                x,
                y,
                width,
                height,
                color,
            } => output.fill_rect(x, y, width, height, color),
            TestRenderOp::Text { x, y, text, color } => output.draw_text(x, y, text, color),
            TestRenderOp::Line {
                x0,
                y0,
                x1,
                y1,
                color,
            } => output.line(x0, y0, x1, y1, color),
        }
    }

    fn count_prepared_render_ops(
        prepared: PreparedDamageCandidates,
        ordered: &[RenderElement],
    ) -> usize {
        let mut count: usize = if prepared.occlusion_floor.is_none() {
            1
        } else {
            0
        };
        for (order_index, outer_rect, window_damage) in prepared.candidates
            [..prepared.candidate_count]
            .iter()
            .flatten()
            .copied()
        {
            let element = &ordered[order_index];
            if prepared
                .occlusion_floor
                .is_some_and(|floor| element.z_order < floor)
                || element.visible_count == 0
            {
                continue;
            }
            let mut visible_damage = false;
            let client_damage = element
                .client_rect
                .and_then(|client| intersect_rect(client, window_damage));
            for fragment in element.visible_fragments[..element.visible_count]
                .iter()
                .copied()
            {
                if intersect_rect(fragment, prepared.clipped).is_none() {
                    continue;
                }
                visible_damage = true;
                if client_damage
                    .and_then(|client| intersect_rect(client, fragment))
                    .is_some()
                {
                    count = count.saturating_add(1);
                }
            }
            if visible_damage {
                let (titlebar_damaged, frame_damaged) =
                    decoration_damage(outer_rect, prepared.clipped);
                count = count
                    .saturating_add(if titlebar_damaged { 6 } else { 0 })
                    .saturating_add(if frame_damaged { 3 } else { 0 });
            }
        }
        count
    }

    fn composite_region_with_test_batch(
        manager: &WindowManager,
        output: &mut Canvas,
        origin_x: i32,
        origin_y: i32,
        damage: WindowRect,
    ) -> TestBatchStats {
        let tile = WindowRect {
            x: origin_x,
            y: origin_y,
            width: output.width().min(u32::MAX as usize) as u32,
            height: output.height().min(u32::MAX as usize) as u32,
        };
        let Some(clipped) = intersect_rect(damage, tile) else {
            return TestBatchStats::default();
        };
        let _ = manager.prepare_render_plan();
        let plan = manager.cached_render_plan();
        let ordered = &plan.elements[..plan.count];
        let mut prepared = PreparedDamageCandidates::new(clipped);
        for (order_index, element) in ordered.iter().enumerate() {
            let Some(outer_rect) = element.outer_rect else {
                continue;
            };
            let Some(window_damage) = intersect_rect(outer_rect, clipped) else {
                continue;
            };
            if contains_rect(outer_rect, clipped) {
                prepared.occlusion_floor = Some(element.z_order);
            }
            prepared.candidates[prepared.candidate_count] =
                Some((order_index, outer_rect, window_damage));
            prepared.candidate_count += 1;
        }

        let mut stats = TestBatchStats {
            scratch_bytes: MAX_TEST_RENDER_OPS
                * core::mem::size_of::<Option<TestRenderOp<'static>>>(),
            ..TestBatchStats::default()
        };
        let mut operations = [None; MAX_TEST_RENDER_OPS];
        let mut operation_count = 0usize;
        let local_x = clipped.x.saturating_sub(origin_x);
        let local_y = clipped.y.saturating_sub(origin_y);
        output.set_clip_rect(local_x, local_y, clipped.width, clipped.height);

        if prepared.occlusion_floor.is_none()
            && !record_test_render_op(
                &mut operations,
                &mut operation_count,
                &mut stats,
                TestRenderOp::Fill {
                    x: local_x,
                    y: local_y,
                    width: clipped.width,
                    height: clipped.height,
                    color: BACKGROUND,
                },
            )
        {
            stats.overflow_fallback = true;
        }

        if !stats.overflow_fallback {
            'candidates: for (order_index, outer_rect, window_damage) in prepared.candidates
                [..prepared.candidate_count]
                .iter()
                .flatten()
                .copied()
            {
                let element = &ordered[order_index];
                let slot = &manager.slots[element.slot_index];
                if prepared
                    .occlusion_floor
                    .is_some_and(|floor| element.z_order < floor)
                    || element.visible_count == 0
                {
                    continue;
                }

                let mut client_damage = None;
                let mut client_damage_computed = false;
                let mut visible_damage = false;
                for fragment in element.visible_fragments[..element.visible_count]
                    .iter()
                    .copied()
                {
                    if intersect_rect(fragment, clipped).is_none() {
                        continue;
                    }
                    visible_damage = true;
                    if !client_damage_computed {
                        client_damage = element
                            .client_rect
                            .and_then(|client| intersect_rect(client, window_damage));
                        client_damage_computed = true;
                    }
                    let (Some(client_rect), Some(copy_damage)) = (
                        element.client_rect,
                        client_damage.and_then(|client| intersect_rect(client, fragment)),
                    ) else {
                        continue;
                    };
                    let source_x = (copy_damage.x as i64 - client_rect.x as i64) as usize;
                    let source_y = (copy_damage.y as i64 - client_rect.y as i64) as usize;
                    let destination_x = copy_damage.x.saturating_sub(origin_x) as usize;
                    let destination_y = copy_damage.y.saturating_sub(origin_y) as usize;
                    if !record_test_render_op(
                        &mut operations,
                        &mut operation_count,
                        &mut stats,
                        TestRenderOp::Copy {
                            destination_x,
                            destination_y,
                            source: &slot.pixels,
                            source_stride: slot.rect.width as usize,
                            source_x,
                            source_y,
                            width: copy_damage.width as usize,
                            height: copy_damage.height as usize,
                        },
                    ) {
                        stats.overflow_fallback = true;
                        break 'candidates;
                    }
                }
                if !visible_damage {
                    continue;
                }

                let x = outer_rect.x.saturating_sub(origin_x);
                let y = outer_rect.y.saturating_sub(origin_y);
                let width = outer_rect.width;
                let height = outer_rect.height;
                let (titlebar_damaged, frame_damaged) = decoration_damage(outer_rect, clipped);
                if titlebar_damaged {
                    let title_color = if slot.focused {
                        ACTIVE_TITLE
                    } else {
                        INACTIVE_TITLE
                    };
                    let border_color = if slot.focused {
                        ACTIVE_BORDER
                    } else {
                        INACTIVE_BORDER
                    };
                    let title_text_color = if slot.focused {
                        ACTIVE_TITLE_TEXT
                    } else {
                        INACTIVE_TITLE_TEXT
                    };
                    let title =
                        core::str::from_utf8(&slot.title[..slot.title_len]).unwrap_or("Window");
                    let close_x = x.saturating_add(width as i32).saturating_sub(19);
                    for operation in [
                        TestRenderOp::Fill {
                            x,
                            y,
                            width,
                            height: window_abi::WINDOW_TITLEBAR_HEIGHT,
                            color: title_color,
                        },
                        TestRenderOp::Fill {
                            x,
                            y,
                            width,
                            height: 2,
                            color: border_color,
                        },
                        TestRenderOp::Text {
                            x: x.saturating_add(7),
                            y: y.saturating_add(7),
                            text: title,
                            color: title_text_color,
                        },
                        TestRenderOp::Fill {
                            x: close_x,
                            y: y.saturating_add(4),
                            width: 14,
                            height: 14,
                            color: 0x00B9_3C46,
                        },
                        TestRenderOp::Line {
                            x0: close_x.saturating_add(4),
                            y0: y.saturating_add(7),
                            x1: close_x.saturating_add(10),
                            y1: y.saturating_add(13),
                            color: 0x00FF_FFFF,
                        },
                        TestRenderOp::Line {
                            x0: close_x.saturating_add(10),
                            y0: y.saturating_add(7),
                            x1: close_x.saturating_add(4),
                            y1: y.saturating_add(13),
                            color: 0x00FF_FFFF,
                        },
                    ] {
                        if !record_test_render_op(
                            &mut operations,
                            &mut operation_count,
                            &mut stats,
                            operation,
                        ) {
                            stats.overflow_fallback = true;
                            break 'candidates;
                        }
                    }
                }
                if frame_damaged {
                    let border_color = if slot.focused {
                        ACTIVE_BORDER
                    } else {
                        INACTIVE_BORDER
                    };
                    for operation in [
                        TestRenderOp::Fill {
                            x,
                            y,
                            width: 2,
                            height,
                            color: border_color,
                        },
                        TestRenderOp::Fill {
                            x: x.saturating_add(width as i32).saturating_sub(2),
                            y,
                            width: 2,
                            height,
                            color: border_color,
                        },
                        TestRenderOp::Fill {
                            x,
                            y: y.saturating_add(height as i32).saturating_sub(2),
                            width,
                            height: 2,
                            color: border_color,
                        },
                    ] {
                        if !record_test_render_op(
                            &mut operations,
                            &mut operation_count,
                            &mut stats,
                            operation,
                        ) {
                            stats.overflow_fallback = true;
                            break 'candidates;
                        }
                    }
                }
            }
        }

        if stats.overflow_fallback {
            stats.raw_operations = count_prepared_render_ops(prepared, ordered);
            output.reset_clip();
            let _ = manager
                .composite_prepared_candidate_region(output, origin_x, origin_y, prepared, ordered);
            manager.record_composition_stats(CompositionStats::default());
            return stats;
        }

        stats.batched_operations = operation_count;
        for operation in operations[..operation_count].iter().flatten().copied() {
            execute_test_render_op(output, operation);
        }
        output.reset_clip();
        // Match the direct path's bounded counter-update cost in the host
        // benchmark without adding retained composition work to the totals.
        manager.record_composition_stats(CompositionStats::default());
        manager.record_composition_stats(CompositionStats::default());
        stats
    }

    #[test]
    fn retained_plan_operation_batch_matches_direct_composition_pixel_for_pixel() {
        let mut manager = WindowManager::new();
        let lower = manager.create(rect(12, 18, 180, 130), b"Lower").unwrap();
        let upper = manager.create(rect(70, 55, 150, 110), b"Upper").unwrap();
        manager
            .present(lower, 1, &alloc::vec![0x0011_2233; 180 * 130])
            .unwrap();
        manager
            .present(upper, 1, &alloc::vec![0x0044_5566; 150 * 110])
            .unwrap();
        manager.prepare_render_plan();

        let damage = rect(4, 8, 280, 210);
        let mut direct = Canvas::new(320, 240, 320 * 240 * 4).unwrap();
        let mut batched = Canvas::new(320, 240, 320 * 240 * 4).unwrap();
        manager.composite_region_damage(&mut direct, 0, 0, damage);
        let stats = composite_region_with_test_batch(&manager, &mut batched, 0, 0, damage);
        assert!(!stats.overflow_fallback);
        assert!(stats.batched_operations <= stats.raw_operations);
        assert!(stats.scratch_bytes > 0);
        for y in 0..240 {
            for x in 0..320 {
                assert_eq!(
                    batched.pixel(x, y),
                    direct.pixel(x, y),
                    "retained-plan operation batch mismatch at ({x}, {y})"
                );
            }
        }
    }

    #[test]
    fn retained_plan_operation_batch_overflow_falls_back_without_partial_execution() {
        let mut manager = WindowManager::new();
        for (x, y) in [(10, 10), (34, 30), (58, 50), (82, 70)] {
            let id = manager.create(rect(x, y, 120, 90), b"Overflow").unwrap();
            manager
                .present(id, 1, &alloc::vec![0x0033_4455; 120 * 90])
                .unwrap();
        }
        manager.prepare_render_plan();

        let damage = rect(0, 0, 320, 240);
        let mut direct = Canvas::new(320, 240, 320 * 240 * 4).unwrap();
        let mut batched = Canvas::new(320, 240, 320 * 240 * 4).unwrap();
        manager.composite_region_damage(&mut direct, 0, 0, damage);
        let stats = composite_region_with_test_batch(&manager, &mut batched, 0, 0, damage);
        assert!(stats.overflow_fallback);
        assert!(stats.raw_operations > MAX_TEST_RENDER_OPS);
        assert_eq!(stats.batched_operations, 0);
        for y in 0..240 {
            for x in 0..320 {
                assert_eq!(
                    batched.pixel(x, y),
                    direct.pixel(x, y),
                    "overflow fallback mismatch at ({x}, {y})"
                );
            }
        }
    }

    fn report_retained_plan_batch_case(name: &str, manager: &WindowManager, damage: WindowRect) {
        const WARMUP_SAMPLES: usize = 8;
        const MEASURED_SAMPLES: usize = 32;
        let mut direct_samples = alloc::vec::Vec::with_capacity(MEASURED_SAMPLES);
        let mut batched_samples = alloc::vec::Vec::with_capacity(MEASURED_SAMPLES);
        let mut final_stats = TestBatchStats::default();

        // Warm both paths before collecting timings so first-use effects do
        // not dominate the short host-side comparison.
        for _ in 0..WARMUP_SAMPLES {
            let mut direct = Canvas::new(320, 240, 320 * 240 * 4).unwrap();
            manager.composite_region_damage(&mut direct, 0, 0, damage);
            let mut batched = Canvas::new(320, 240, 320 * 240 * 4).unwrap();
            let _ = composite_region_with_test_batch(manager, &mut batched, 0, 0, damage);
            assert_eq!(
                batched.pixels(),
                direct.pixels(),
                "warmup output mismatch for {name}"
            );
            std::hint::black_box((&direct, &batched));
        }

        for sample in 0..MEASURED_SAMPLES {
            let mut direct = Canvas::new(320, 240, 320 * 240 * 4).unwrap();
            let mut batched = Canvas::new(320, 240, 320 * 240 * 4).unwrap();
            if sample % 2 == 0 {
                let start = std::time::Instant::now();
                manager.composite_region_damage(&mut direct, 0, 0, damage);
                direct_samples.push(start.elapsed().as_nanos());

                let start = std::time::Instant::now();
                final_stats = composite_region_with_test_batch(manager, &mut batched, 0, 0, damage);
                batched_samples.push(start.elapsed().as_nanos());
            } else {
                let start = std::time::Instant::now();
                final_stats = composite_region_with_test_batch(manager, &mut batched, 0, 0, damage);
                batched_samples.push(start.elapsed().as_nanos());

                let start = std::time::Instant::now();
                manager.composite_region_damage(&mut direct, 0, 0, damage);
                direct_samples.push(start.elapsed().as_nanos());
            }
            assert_eq!(
                batched.pixels(),
                direct.pixels(),
                "benchmark output mismatch for {name}"
            );
            std::hint::black_box((&direct, &batched));
        }

        direct_samples.sort_unstable();
        batched_samples.sort_unstable();
        let direct_p50 = direct_samples[MEASURED_SAMPLES / 2];
        let batched_p50 = batched_samples[MEASURED_SAMPLES / 2];
        let direct_p95 = direct_samples[(MEASURED_SAMPLES * 95).div_ceil(100) - 1];
        let batched_p95 = batched_samples[(MEASURED_SAMPLES * 95).div_ceil(100) - 1];
        std::println!(
            "{name}: direct_p50_us={} batch_p50_us={} direct_p95_us={} batch_p95_us={} raw_ops={} batch_ops={} fallback={} scratch_bytes={}",
            direct_p50 / 1_000,
            batched_p50 / 1_000,
            direct_p95 / 1_000,
            batched_p95 / 1_000,
            final_stats.raw_operations,
            final_stats.batched_operations,
            final_stats.overflow_fallback,
            final_stats.scratch_bytes,
        );
    }

    #[test]
    #[ignore = "host benchmark: cargo test -p shinu-window-tests report_retained_plan_batch_costs -- --ignored --nocapture"]
    fn report_retained_plan_batch_costs() {
        let mut single = WindowManager::new();
        let single_id = single
            .create(rect(30, 30, 160, 110), b"Single retained window")
            .unwrap();
        single
            .present(single_id, 1, &alloc::vec![0x0011_2233; 160 * 110])
            .unwrap();
        single.prepare_render_plan();

        let mut overlapping = WindowManager::new();
        for (index, (x, y)) in [(10, 10), (34, 30), (58, 50), (82, 70)]
            .into_iter()
            .enumerate()
        {
            let id = overlapping
                .create(rect(x, y, 120, 90), b"Overlapping retained window")
                .unwrap();
            overlapping
                .present(id, 1, &alloc::vec![0x0020_0000 + index as u32; 120 * 90])
                .unwrap();
        }
        overlapping.prepare_render_plan();

        std::println!(
            "workload direct_p50_us batch_p50_us raw_ops batch_ops fallback scratch_bytes"
        );
        report_retained_plan_batch_case("single-window", &single, rect(0, 0, 320, 240));
        report_retained_plan_batch_case(
            "overlapping-four-windows",
            &overlapping,
            rect(0, 0, 320, 240),
        );
        report_retained_plan_batch_case(
            "fragmented-small-damage",
            &overlapping,
            rect(72, 48, 36, 32),
        );
    }

    #[test]
    fn compositor_work_counters_capture_occlusion_and_reset_on_snapshot() {
        let mut manager = WindowManager::new();
        let lower = manager.create(rect(10, 10, 100, 80), b"Lower").unwrap();
        let upper = manager.create(rect(10, 10, 100, 80), b"Upper").unwrap();
        let unrelated = manager.create(rect(130, 10, 96, 64), b"Unrelated").unwrap();
        manager
            .present(lower, 1, &alloc::vec![0x0011_2233; 100 * 80])
            .unwrap();
        manager
            .present(upper, 1, &alloc::vec![0x0044_5566; 100 * 80])
            .unwrap();
        manager
            .present(unrelated, 1, &alloc::vec![0x0077_8899; 96 * 64])
            .unwrap();

        let mut output = Canvas::new(160, 120, 160 * 120 * 4).unwrap();
        manager.composite_region_damage(&mut output, 0, 0, rect(10, 10, 100, 80));
        manager.composite_region_damage(&mut output, 0, 0, rect(10, 10, 100, 80));

        let stats = manager.take_composition_stats();
        assert_eq!(stats.windows_examined, 6);
        assert_eq!(stats.damage_candidates, 4);
        assert_eq!(stats.occluded_candidates, 2);
        assert!(stats.visible_fragments_tested > 0);
        assert_eq!(stats.copied_pixels, 11_600);
        assert_eq!(
            manager.take_composition_stats(),
            CompositionStats::default(),
            "taking a snapshot must reset the bounded counters"
        );
    }

    #[test]
    fn compositor_work_counters_saturate_without_wrapping() {
        let manager = WindowManager::new();
        manager.composition_stats.set(CompositionStats {
            windows_examined: u64::MAX - 1,
            damage_candidates: u64::MAX - 1,
            occluded_candidates: u64::MAX - 1,
            visible_fragments_tested: u64::MAX - 1,
            copied_pixels: u64::MAX - 1,
        });
        manager.record_composition_stats(CompositionStats {
            windows_examined: 2,
            damage_candidates: 2,
            occluded_candidates: 2,
            visible_fragments_tested: 2,
            copied_pixels: 2,
        });

        assert_eq!(
            manager.take_composition_stats(),
            CompositionStats {
                windows_examined: u64::MAX,
                damage_candidates: u64::MAX,
                occluded_candidates: u64::MAX,
                visible_fragments_tested: u64::MAX,
                copied_pixels: u64::MAX,
            }
        );
    }
}
