use std::hint::black_box;
use std::mem::size_of;
use std::time::Instant;

const WIDTH: usize = 1280;
const HEIGHT: usize = 800;
const TILE_8_COLUMNS: usize = WIDTH / 8;
const TILE_8_ROWS: usize = HEIGHT / 8;
const TILE_8_WORDS: usize = (TILE_8_COLUMNS * TILE_8_ROWS).div_ceil(64);
const TILE_16_COLUMNS: usize = WIDTH / 16;
const TILE_16_ROWS: usize = HEIGHT / 16;
const TILE_16_WORDS: usize = (TILE_16_COLUMNS * TILE_16_ROWS).div_ceil(64);
const TILE_32_COLUMNS: usize = WIDTH / 32;
const TILE_32_ROWS: usize = HEIGHT / 32;
const TILE_32_WORDS: usize = (TILE_32_COLUMNS * TILE_32_ROWS).div_ceil(64);
const REGION_CAPACITY: usize = 16;
const SCANLINE_SPANS: usize = 16;
const COVERAGE_WORDS: usize = WIDTH.div_ceil(64);
const REPEATS: usize = 24;
const FRAMES: usize = 64;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Rect {
    left: u16,
    top: u16,
    right: u16,
    bottom: u16,
}

impl Rect {
    const EMPTY: Self = Self {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    const FULL: Self = Self {
        left: 0,
        top: 0,
        right: WIDTH as u16,
        bottom: HEIGHT as u16,
    };

    fn area(self) -> usize {
        (self.right - self.left) as usize * (self.bottom - self.top) as usize
    }
}

fn rect(left: usize, top: usize, width: usize, height: usize) -> Rect {
    Rect {
        left: left.min(WIDTH) as u16,
        top: top.min(HEIGHT) as u16,
        right: left.saturating_add(width).min(WIDTH) as u16,
        bottom: top.saturating_add(height).min(HEIGHT) as u16,
    }
}

fn intersects(left: Rect, right: Rect) -> bool {
    left.left < right.right
        && right.left < left.right
        && left.top < right.bottom
        && right.top < left.bottom
}

fn shares_full_edge(left: Rect, right: Rect) -> bool {
    (left.top == right.top
        && left.bottom == right.bottom
        && (left.right == right.left || right.right == left.left))
        || (left.left == right.left
            && left.right == right.right
            && (left.bottom == right.top || right.bottom == left.top))
}

fn union(left: Rect, right: Rect) -> Rect {
    Rect {
        left: left.left.min(right.left),
        top: left.top.min(right.top),
        right: left.right.max(right.right),
        bottom: left.bottom.max(right.bottom),
    }
}

struct RegionDamage {
    rects: [Rect; REGION_CAPACITY],
    count: usize,
    overflowed: bool,
}

impl RegionDamage {
    fn new() -> Self {
        Self {
            rects: [Rect::EMPTY; REGION_CAPACITY],
            count: 0,
            overflowed: false,
        }
    }

    fn add(&mut self, rect: Rect) {
        if self.overflowed || rect.area() == 0 {
            return;
        }

        let mut merged = rect;
        let mut changed = true;
        while changed {
            changed = false;
            let mut index = 0;
            while index < self.count {
                let existing = self.rects[index];
                if intersects(existing, merged) || shares_full_edge(existing, merged) {
                    merged = union(existing, merged);
                    self.count -= 1;
                    self.rects[index] = self.rects[self.count];
                    changed = true;
                } else {
                    index += 1;
                }
            }
        }

        if self.count == REGION_CAPACITY {
            self.overflowed = true;
        } else {
            self.rects[self.count] = merged;
            self.count += 1;
        }
    }

    fn output(&self) -> Vec<Rect> {
        if self.overflowed {
            vec![Rect::FULL]
        } else {
            self.rects[..self.count].to_vec()
        }
    }
}

fn intersection_area(left: Rect, right: Rect) -> u128 {
    let width = left
        .right
        .min(right.right)
        .saturating_sub(left.left.max(right.left)) as u128;
    let height = left
        .bottom
        .min(right.bottom)
        .saturating_sub(left.top.max(right.top)) as u128;
    width * height
}

fn exact_merge_cost(left: Rect, right: Rect) -> (u128, Rect) {
    let combined = union(left, right);
    let exact_coverage =
        left.area() as u128 + right.area() as u128 - intersection_area(left, right);
    (
        (combined.area() as u128).saturating_sub(exact_coverage),
        combined,
    )
}

/// Returns the exact rectangular union without calculating areas. This is
/// the common path used while the bounded region list has free capacity.
fn zero_overdraw_union(left: Rect, right: Rect) -> Option<Rect> {
    let combined = union(left, right);
    let left_contains = left.left <= right.left
        && left.top <= right.top
        && left.right >= right.right
        && left.bottom >= right.bottom;
    let right_contains = right.left <= left.left
        && right.top <= left.top
        && right.right >= left.right
        && right.bottom >= left.bottom;
    if left_contains || right_contains {
        return Some(combined);
    }

    let same_horizontal_span = left.left == right.left && left.right == right.right;
    let vertical_intervals_touch = left.top <= right.bottom && right.top <= left.bottom;
    let same_vertical_span = left.top == right.top && left.bottom == right.bottom;
    let horizontal_intervals_touch = left.left <= right.right && right.left <= left.right;
    (same_horizontal_span && vertical_intervals_touch
        || same_vertical_span && horizontal_intervals_touch)
        .then_some(combined)
}

/// Bounded region candidate that coalesces the least expensive pair when
/// the fixed region capacity is reached, instead of repainting the full output.
struct GreedyRegionDamage {
    rects: [Rect; REGION_CAPACITY],
    count: usize,
}

impl GreedyRegionDamage {
    fn new() -> Self {
        Self {
            rects: [Rect::EMPTY; REGION_CAPACITY],
            count: 0,
        }
    }

    fn add(&mut self, rect: Rect) {
        if rect.area() == 0 {
            return;
        }

        let mut merged = rect;
        let mut changed = true;
        while changed {
            changed = false;
            let mut index = 0;
            while index < self.count {
                let existing = self.rects[index];
                if let Some(combined) = zero_overdraw_union(existing, merged) {
                    merged = combined;
                    self.count -= 1;
                    self.rects[index] = self.rects[self.count];
                    changed = true;
                } else {
                    index += 1;
                }
            }
        }

        if self.count < REGION_CAPACITY {
            self.rects[self.count] = merged;
            self.count += 1;
            return;
        }

        // Match the production planner's fixed-capacity minimum-overdraw
        // policy, using exact union area rather than subtracting raw areas.
        let mut candidates = [Rect::EMPTY; REGION_CAPACITY + 1];
        candidates[..REGION_CAPACITY].copy_from_slice(&self.rects);
        candidates[REGION_CAPACITY] = merged;
        let mut best = (u128::MAX, 0usize, 1usize, Rect::EMPTY);
        for left in 0..candidates.len() {
            for right in left + 1..candidates.len() {
                let (extra_area, combined) = exact_merge_cost(candidates[left], candidates[right]);
                if extra_area < best.0 {
                    best = (extra_area, left, right, combined);
                }
            }
        }

        let (_, keep, remove, combined) = best;
        let mut output = [Rect::EMPTY; REGION_CAPACITY];
        let mut output_count = 0usize;
        let mut merged_index = 0usize;
        for index in 0..candidates.len() {
            if index == remove {
                continue;
            }
            if index == keep {
                merged_index = output_count;
                output[output_count] = combined;
            } else {
                output[output_count] = candidates[index];
            }
            output_count += 1;
        }

        let mut changed = true;
        while changed {
            changed = false;
            let mut index = 0usize;
            while index < output_count {
                if index == merged_index {
                    index += 1;
                    continue;
                }
                let (extra_area, neighbor_union) =
                    exact_merge_cost(output[merged_index], output[index]);
                if extra_area == 0 {
                    output[merged_index] = neighbor_union;
                    output_count -= 1;
                    output[index] = output[output_count];
                    if merged_index == output_count {
                        merged_index = index;
                    }
                    changed = true;
                } else {
                    index += 1;
                }
            }
        }

        self.rects = output;
        self.count = output_count;
    }

    fn output(&self) -> Vec<Rect> {
        self.rects[..self.count].to_vec()
    }
}

#[derive(Clone, Copy, Default)]
struct TileRun {
    end: usize,
    output_index: usize,
    row: usize,
}

struct TileDamage<
    const TILE: usize,
    const TILE_COLUMNS: usize,
    const TILE_ROWS: usize,
    const TILE_WORDS: usize,
> {
    bits: [u64; TILE_WORDS],
}

impl<const TILE: usize, const TILE_COLUMNS: usize, const TILE_ROWS: usize, const TILE_WORDS: usize>
    TileDamage<TILE, TILE_COLUMNS, TILE_ROWS, TILE_WORDS>
{
    fn new() -> Self {
        Self {
            bits: [0; TILE_WORDS],
        }
    }

    fn mark(&mut self, rect: Rect) {
        if rect.area() == 0 {
            return;
        }
        let left = rect.left as usize / TILE;
        let top = rect.top as usize / TILE;
        let right = (rect.right as usize - 1) / TILE;
        let bottom = (rect.bottom as usize - 1) / TILE;
        for y in top..=bottom {
            for x in left..=right {
                let index = y * TILE_COLUMNS + x;
                self.bits[index / 64] |= 1u64 << (index % 64);
            }
        }
    }

    fn push_run(
        output: &mut Vec<Rect>,
        previous_runs: &mut [TileRun; TILE_COLUMNS],
        tile_y: usize,
        run_start: usize,
        run_end: usize,
    ) {
        let current = Rect {
            left: (run_start * TILE) as u16,
            top: (tile_y * TILE) as u16,
            right: (run_end * TILE).min(WIDTH) as u16,
            bottom: ((tile_y + 1) * TILE).min(HEIGHT) as u16,
        };
        let previous = previous_runs[run_start];
        let output_index = if previous.row.checked_add(1) == Some(tile_y) && previous.end == run_end
        {
            output[previous.output_index].bottom = current.bottom;
            previous.output_index
        } else {
            output.push(current);
            output.len() - 1
        };
        previous_runs[run_start] = TileRun {
            end: run_end,
            output_index,
            row: tile_y,
        };
    }

    fn output(&self) -> Vec<Rect> {
        let mut output: Vec<Rect> = Vec::new();
        let mut previous_runs = [TileRun::default(); TILE_COLUMNS];
        for tile_y in 0..TILE_ROWS {
            let row_start = tile_y * TILE_COLUMNS;
            let row_end = row_start + TILE_COLUMNS;
            let first_word = row_start / 64;
            let last_word = (row_end - 1) / 64;
            let mut run_start = None;
            let mut previous_tile = 0;

            for word_index in first_word..=last_word {
                let word_start = word_index * 64;
                let first_bit = row_start.saturating_sub(word_start);
                let end_bit = (row_end - word_start).min(64);
                let lower_mask = u64::MAX << first_bit;
                let upper_mask = if end_bit == 64 {
                    u64::MAX
                } else {
                    (1u64 << end_bit) - 1
                };
                let mut word = self.bits[word_index] & lower_mask & upper_mask;

                while word != 0 {
                    let tile_x = word_index * 64 + word.trailing_zeros() as usize - row_start;
                    if let Some(start) = run_start {
                        if tile_x != previous_tile + 1 {
                            Self::push_run(
                                &mut output,
                                &mut previous_runs,
                                tile_y,
                                start,
                                previous_tile + 1,
                            );
                            run_start = Some(tile_x);
                        }
                    } else {
                        run_start = Some(tile_x);
                    }
                    previous_tile = tile_x;
                    word &= word - 1;
                }
            }

            if let Some(start) = run_start {
                Self::push_run(
                    &mut output,
                    &mut previous_runs,
                    tile_y,
                    start,
                    previous_tile + 1,
                );
            }
        }
        output
    }
}

type Tile8Damage = TileDamage<8, TILE_8_COLUMNS, TILE_8_ROWS, TILE_8_WORDS>;
type Tile16Damage = TileDamage<16, TILE_16_COLUMNS, TILE_16_ROWS, TILE_16_WORDS>;
type Tile32Damage = TileDamage<32, TILE_32_COLUMNS, TILE_32_ROWS, TILE_32_WORDS>;

#[derive(Clone, Copy, Default)]
struct Span {
    left: u16,
    right: u16,
}

#[derive(Clone, Copy, Default)]
struct SpanOutputRun {
    span: Span,
    output_index: usize,
}

struct RowSpans {
    spans: [Span; SCANLINE_SPANS],
    count: usize,
    full: bool,
}

impl RowSpans {
    const EMPTY: Self = Self {
        spans: [Span { left: 0, right: 0 }; SCANLINE_SPANS],
        count: 0,
        full: false,
    };

    fn add(&mut self, mut merged: Span) {
        if self.full || merged.left >= merged.right {
            return;
        }

        let mut index = 0;
        while index < self.count {
            let existing = self.spans[index];
            if existing.left <= merged.right && merged.left <= existing.right {
                merged.left = merged.left.min(existing.left);
                merged.right = merged.right.max(existing.right);
                self.count -= 1;
                let mut shift = index;
                while shift < self.count {
                    self.spans[shift] = self.spans[shift + 1];
                    shift += 1;
                }
                index = 0;
            } else {
                index += 1;
            }
        }

        if self.count == SCANLINE_SPANS {
            self.spans[0] = Span {
                left: 0,
                right: WIDTH as u16,
            };
            self.count = 1;
            self.full = true;
            return;
        }

        let mut insert_at = 0;
        while insert_at < self.count && self.spans[insert_at].left < merged.left {
            insert_at += 1;
        }
        let mut shift = self.count;
        while shift > insert_at {
            self.spans[shift] = self.spans[shift - 1];
            shift -= 1;
        }
        self.spans[insert_at] = merged;
        self.count += 1;
    }
}

struct ScanlineDamage {
    rows: [RowSpans; HEIGHT],
}

impl ScanlineDamage {
    fn new() -> Self {
        Self {
            rows: [const { RowSpans::EMPTY }; HEIGHT],
        }
    }

    fn mark(&mut self, rect: Rect) {
        for y in rect.top as usize..rect.bottom as usize {
            self.rows[y].add(Span {
                left: rect.left,
                right: rect.right,
            });
        }
    }

    fn output(&self) -> Vec<Rect> {
        let mut output: Vec<Rect> = Vec::new();
        let mut previous_runs = [SpanOutputRun::default(); SCANLINE_SPANS];
        let mut current_runs = [SpanOutputRun::default(); SCANLINE_SPANS];
        let mut previous_count = 0;

        for (y, row) in self.rows.iter().enumerate() {
            let mut current_count = 0;
            let mut previous_index = 0;
            for span in row.spans[..row.count].iter().copied() {
                while previous_index < previous_count
                    && previous_runs[previous_index].span.left < span.left
                {
                    previous_index += 1;
                }

                let output_index = if previous_index < previous_count
                    && previous_runs[previous_index].span.left == span.left
                    && previous_runs[previous_index].span.right == span.right
                {
                    let output_index = previous_runs[previous_index].output_index;
                    output[output_index].bottom = (y + 1) as u16;
                    previous_index += 1;
                    output_index
                } else {
                    if previous_index < previous_count
                        && previous_runs[previous_index].span.left == span.left
                    {
                        previous_index += 1;
                    }
                    output.push(Rect {
                        left: span.left,
                        top: y as u16,
                        right: span.right,
                        bottom: (y + 1) as u16,
                    });
                    output.len() - 1
                };

                current_runs[current_count] = SpanOutputRun { span, output_index };
                current_count += 1;
            }

            core::mem::swap(&mut previous_runs, &mut current_runs);
            previous_count = current_count;
        }
        output
    }
}

fn hybrid_output(rects: &[Rect]) -> Vec<Rect> {
    let mut regions = RegionDamage::new();
    for rect in rects {
        regions.add(*rect);
    }
    if regions.overflowed {
        let mut tiles = Tile16Damage::new();
        for rect in rects {
            tiles.mark(*rect);
        }
        tiles.output()
    } else {
        regions.output()
    }
}

fn hybrid8_output(rects: &[Rect]) -> Vec<Rect> {
    let mut regions = RegionDamage::new();
    for rect in rects {
        regions.add(*rect);
    }
    if regions.overflowed {
        let mut tiles = Tile8Damage::new();
        for rect in rects {
            tiles.mark(*rect);
        }
        tiles.output()
    } else {
        regions.output()
    }
}

fn adaptive_output(rects: &[Rect]) -> Vec<Rect> {
    let mut regions = GreedyRegionDamage::new();
    for rect in rects {
        regions.add(*rect);
    }
    if regions.count < 4 {
        return regions.output();
    }

    // Mirror the production planner's bounded exact-union y-sweep. The
    // benchmark candidate first reduces arbitrary traces to the same 16
    // rectangle budget used by the compositor.
    let mut rectangles = [(0i64, 0i64, 0i64, 0i64); REGION_CAPACITY];
    let mut y_edges = [0i64; REGION_CAPACITY * 2];
    let mut y_count = 0usize;
    for (index, rect) in regions.rects[..regions.count].iter().copied().enumerate() {
        let bounds = (
            i64::from(rect.left),
            i64::from(rect.top),
            i64::from(rect.right),
            i64::from(rect.bottom),
        );
        rectangles[index] = bounds;
        y_edges[y_count] = bounds.1;
        y_edges[y_count + 1] = bounds.3;
        y_count += 2;
    }
    y_edges[..y_count].sort_unstable();
    let mut covered = 0usize;
    let mut intervals = [(0i64, 0i64); REGION_CAPACITY];
    for band in y_edges[..y_count].windows(2) {
        let (top, bottom) = (band[0], band[1]);
        if top >= bottom {
            continue;
        }
        let mut count = 0usize;
        for &(left, rect_top, right, rect_bottom) in &rectangles[..regions.count] {
            if rect_top < bottom && top < rect_bottom {
                intervals[count] = (left, right);
                count += 1;
            }
        }
        if count == 0 {
            continue;
        }
        intervals[..count].sort_unstable_by_key(|span| span.0);
        let mut left = intervals[0].0;
        let mut right = intervals[0].1;
        let mut width = 0usize;
        for &(next_left, next_right) in &intervals[1..count] {
            if next_left <= right {
                right = right.max(next_right);
            } else {
                width += (right - left) as usize;
                left = next_left;
                right = next_right;
            }
        }
        width += (right - left) as usize;
        covered += width * (bottom - top) as usize;
    }

    if covered.saturating_mul(4) >= WIDTH * HEIGHT * 3 {
        vec![Rect::FULL]
    } else {
        regions.output()
    }
}

#[derive(Clone, Copy)]
enum Strategy {
    Region,
    GreedyRegion,
    Adaptive,
    Tile8,
    Tile16,
    Tile32,
    Scanline,
    Hybrid,
    Hybrid8,
}

impl Strategy {
    fn name(self) -> &'static str {
        match self {
            Self::Region => "Region",
            Self::GreedyRegion => "Greedy",
            Self::Adaptive => "Adaptive",
            Self::Tile8 => "Tile-8",
            Self::Tile16 => "Tile-16",
            Self::Tile32 => "Tile-32",
            Self::Scanline => "Scanline",
            Self::Hybrid => "Hybrid-16",
            Self::Hybrid8 => "Hybrid-8",
        }
    }

    fn state_bytes(self) -> usize {
        match self {
            Self::Region => size_of::<RegionDamage>(),
            Self::GreedyRegion => size_of::<GreedyRegionDamage>(),
            Self::Adaptive => {
                size_of::<GreedyRegionDamage>()
                    + size_of::<[(i64, i64, i64, i64); REGION_CAPACITY]>()
                    + size_of::<[i64; REGION_CAPACITY * 2]>()
                    + size_of::<[(i64, i64); REGION_CAPACITY]>()
            }
            Self::Tile8 => size_of::<Tile8Damage>(),
            Self::Tile16 => size_of::<Tile16Damage>(),
            Self::Tile32 => size_of::<Tile32Damage>(),
            Self::Scanline => size_of::<ScanlineDamage>(),
            Self::Hybrid => size_of::<RegionDamage>() + size_of::<Tile16Damage>(),
            Self::Hybrid8 => size_of::<RegionDamage>() + size_of::<Tile8Damage>(),
        }
    }

    fn plan(self, rects: &[Rect]) -> Vec<Rect> {
        match self {
            Self::Region => {
                let mut damage = RegionDamage::new();
                for rect in rects {
                    damage.add(*rect);
                }
                damage.output()
            }
            Self::GreedyRegion => {
                let mut damage = GreedyRegionDamage::new();
                for rect in rects {
                    damage.add(*rect);
                }
                damage.output()
            }
            Self::Adaptive => adaptive_output(rects),
            Self::Tile8 => {
                let mut damage = Tile8Damage::new();
                for rect in rects {
                    damage.mark(*rect);
                }
                damage.output()
            }
            Self::Tile16 => {
                let mut damage = Tile16Damage::new();
                for rect in rects {
                    damage.mark(*rect);
                }
                damage.output()
            }
            Self::Tile32 => {
                let mut damage = Tile32Damage::new();
                for rect in rects {
                    damage.mark(*rect);
                }
                damage.output()
            }
            Self::Scanline => {
                let mut damage = ScanlineDamage::new();
                for rect in rects {
                    damage.mark(*rect);
                }
                damage.output()
            }
            Self::Hybrid => hybrid_output(rects),
            Self::Hybrid8 => hybrid8_output(rects),
        }
    }
}

struct Trace {
    name: &'static str,
    frames: Vec<Vec<Rect>>,
}

fn trace(name: &'static str, mut make_frame: impl FnMut(usize) -> Vec<Rect>) -> Trace {
    Trace {
        name,
        frames: (0..FRAMES).map(&mut make_frame).collect(),
    }
}

fn traces() -> Vec<Trace> {
    vec![
        trace("idle", |_| Vec::new()),
        trace("terminal-small", |_| vec![rect(120, 720, 16, 14)]),
        trace("continuous-overlap", |frame| {
            let x = 300 + frame * 2;
            vec![rect(x, 220, 400, 230), rect(x + 4, 220, 400, 230)]
        }),
        trace("long-distance", |frame| {
            let x = 20 + frame * 10;
            vec![rect(x, 220, 400, 230), rect(x + 4, 220, 400, 230)]
        }),
        trace("resize-content", |_| {
            vec![rect(250, 200, 180, 130), rect(250, 200, 210, 150)]
        }),
        trace("close-underlay", |_| vec![rect(360, 130, 500, 540)]),
        trace("cursor-overlap", |frame| {
            let x = 100 + frame * 2;
            vec![rect(x, 200, 16, 16), rect(x + 2, 200, 16, 16)]
        }),
        trace("concurrent-clients", |frame| {
            vec![
                rect(100 + frame * 2, 120, 150, 100),
                rect(900 - frame * 2, 500, 150, 100),
            ]
        }),
        trace("resize-restore", |_| vec![rect(300, 200, 150, 150)]),
        trace("fragmented-overflow", |_| {
            (0..20)
                .map(|index| rect(50 + (index % 5) * 220, 40 + (index / 5) * 170, 12, 12))
                .collect()
        }),
        trace("dense-fragmented", |_| {
            vec![
                rect(0, 0, WIDTH * 3 / 16, HEIGHT),
                rect(WIDTH / 4, 0, WIDTH * 3 / 16, HEIGHT),
                rect(WIDTH / 2, 0, WIDTH * 3 / 16, HEIGHT),
                rect(WIDTH * 3 / 4, 0, WIDTH * 3 / 16, HEIGHT),
            ]
        }),
    ]
}

struct DamageCoverage {
    rows: Vec<[u64; COVERAGE_WORDS]>,
}

impl DamageCoverage {
    fn new() -> Self {
        Self {
            rows: vec![[0; COVERAGE_WORDS]; HEIGHT],
        }
    }

    fn mark(&mut self, rect: Rect) {
        let left = rect.left as usize;
        let right = rect.right as usize;
        if left >= right || rect.top >= rect.bottom {
            return;
        }

        let first_word = left / 64;
        let last_word = (right - 1) / 64;
        for y in rect.top as usize..rect.bottom as usize {
            for word_index in first_word..=last_word {
                let first_bit = if word_index == first_word {
                    left % 64
                } else {
                    0
                };
                let end_bit = if word_index == last_word {
                    (right - 1) % 64 + 1
                } else {
                    64
                };
                let lower_mask = u64::MAX << first_bit;
                let upper_mask = if end_bit == 64 {
                    u64::MAX
                } else {
                    (1u64 << end_bit) - 1
                };
                self.rows[y][word_index] |= lower_mask & upper_mask;
            }
        }
    }

    fn pixel_count(&self) -> usize {
        self.rows
            .iter()
            .flat_map(|row| row.iter())
            .map(|word| word.count_ones() as usize)
            .sum()
    }

    fn first_missing(&self, rendered: &Self) -> Option<usize> {
        for (y, (required_row, rendered_row)) in self.rows.iter().zip(&rendered.rows).enumerate() {
            for (word_index, (&required, &actual)) in
                required_row.iter().zip(rendered_row).enumerate()
            {
                let missing = required & !actual;
                if missing != 0 {
                    return Some(y * WIDTH + word_index * 64 + missing.trailing_zeros() as usize);
                }
            }
        }
        None
    }
}

fn coverage(rects: &[Rect]) -> DamageCoverage {
    let mut grid = DamageCoverage::new();
    for rect in rects {
        grid.mark(*rect);
    }
    grid
}

fn metrics(output: &[Rect], actual: &DamageCoverage) -> (usize, usize, usize) {
    let output_grid = coverage(output);
    if let Some(index) = actual.first_missing(&output_grid) {
        panic!("damage strategy omitted pixel {}", index);
    }
    let actual_pixels = actual.pixel_count();
    let output_pixels = output_grid.pixel_count();
    let rows = output
        .iter()
        .map(|rect| (rect.bottom - rect.top) as usize)
        .sum();
    (actual_pixels, output_pixels, rows)
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum RenderOpKind {
    CopyRows,
    #[default]
    FillRows,
}

#[derive(Clone, Copy, Default)]
struct RenderOp {
    rect: Rect,
    kind: RenderOpKind,
    color: u32,
    source_offset: usize,
    source_stride: usize,
}

#[derive(Clone, Copy)]
struct SceneWindow {
    outer: Rect,
    client: Rect,
}

const MAX_BATCHED_RENDER_OPS: usize = 96;
const MAX_RENDER_DAMAGE_REGIONS: usize = 16;
const RENDER_SOURCE_STRIDE: usize = 128;

#[derive(Clone, Copy, Debug, Default)]
struct RenderDirectStats {
    candidates_examined: usize,
    operations: usize,
    pixels_touched: u64,
    bytes_touched: u64,
}

#[derive(Clone, Copy, Debug, Default)]
struct RenderExecutionStats {
    fallback_operations: usize,
    pixels_touched: u64,
    bytes_touched: u64,
}

#[derive(Clone, Copy, Debug, Default)]
struct RenderBatchStats {
    candidates_examined: usize,
    batched_operations: usize,
    fallback_operations: usize,
    fallback_regions: usize,
    pixels_touched: u64,
    bytes_touched: u64,
    peak_bytes: usize,
}

#[derive(Clone, Copy)]
struct RenderBatch {
    ops: [RenderOp; MAX_BATCHED_RENDER_OPS],
    count: usize,
    fallback: bool,
}

impl RenderBatch {
    const EMPTY: Self = Self {
        ops: [RenderOp {
            rect: Rect::EMPTY,
            kind: RenderOpKind::FillRows,
            color: 0,
            source_offset: 0,
            source_stride: 0,
        }; MAX_BATCHED_RENDER_OPS],
        count: 0,
        fallback: false,
    };
}

fn intersection_rect(left: Rect, right: Rect) -> Option<Rect> {
    let clipped = Rect {
        left: left.left.max(right.left),
        top: left.top.max(right.top),
        right: left.right.min(right.right),
        bottom: left.bottom.min(right.bottom),
    };
    (clipped.left < clipped.right && clipped.top < clipped.bottom).then_some(clipped)
}

fn scene_window(index: usize) -> SceneWindow {
    let x = (index % 8) * 137 + 12;
    let y = (index / 8) * 91 + 18;
    let width = 112 + (index % 3) * 9;
    let height = 72 + (index % 4) * 7;
    SceneWindow {
        outer: rect(x, y, width, height),
        client: rect(x + 2, y + 22, width - 4, height - 24),
    }
}

fn window_render_ops(window: SceneWindow, damage: Rect, output: &mut [RenderOp; 3]) -> usize {
    let mut count = 0;
    if let Some(clipped) = intersection_rect(window.client, damage) {
        let source_x = clipped.left.saturating_sub(window.client.left) as usize;
        let source_y = clipped.top.saturating_sub(window.client.top) as usize;
        output[count] = RenderOp {
            rect: clipped,
            kind: RenderOpKind::CopyRows,
            color: 0,
            source_offset: source_y * RENDER_SOURCE_STRIDE + source_x,
            source_stride: RENDER_SOURCE_STRIDE,
        };
        count += 1;
    }

    let decorations = [
        (
            rect(
                window.outer.left as usize + 2,
                window.outer.top as usize + 2,
                window.outer.right.saturating_sub(window.outer.left + 4) as usize,
                20,
            ),
            0x00D0_8050,
        ),
        (
            rect(
                window.outer.left as usize,
                window.outer.top as usize,
                window.outer.right.saturating_sub(window.outer.left) as usize,
                2,
            ),
            0x0040_4040,
        ),
    ];
    for (bounds, color) in decorations {
        if let Some(clipped) = intersection_rect(bounds, damage) {
            output[count] = RenderOp {
                rect: clipped,
                kind: RenderOpKind::FillRows,
                color,
                source_offset: 0,
                source_stride: 0,
            };
            count += 1;
        }
    }
    count
}

fn merge_adjacent_render_op(previous: &mut RenderOp, next: RenderOp) -> bool {
    if previous.kind != next.kind
        || previous.rect.top != next.rect.top
        || previous.rect.bottom != next.rect.bottom
        || previous.rect.right != next.rect.left
    {
        return false;
    }
    match previous.kind {
        RenderOpKind::FillRows if previous.color == next.color => {
            previous.rect.right = next.rect.right;
            true
        }
        RenderOpKind::CopyRows
            if previous.source_stride == next.source_stride
                && previous.source_offset + (previous.rect.right - previous.rect.left) as usize
                    == next.source_offset =>
        {
            previous.rect.right = next.rect.right;
            true
        }
        _ => false,
    }
}

fn push_batched_render_op(
    batch: &mut [RenderOp; MAX_BATCHED_RENDER_OPS],
    count: &mut usize,
    next: RenderOp,
) -> bool {
    if *count != 0 && merge_adjacent_render_op(&mut batch[*count - 1], next) {
        return true;
    }
    if *count == batch.len() {
        return false;
    }
    batch[*count] = next;
    *count += 1;
    true
}

fn render_op_work(op: RenderOp) -> (u64, u64) {
    let pixels = op.rect.area() as u64;
    let bytes_per_pixel = match op.kind {
        RenderOpKind::CopyRows => 8,
        RenderOpKind::FillRows => 4,
    };
    (pixels, pixels.saturating_mul(bytes_per_pixel))
}

fn raster_render_op(pixels: &mut [u32], source: &[u32], op: RenderOp) {
    let left = op.rect.left as usize;
    let right = op.rect.right as usize;
    let top = op.rect.top as usize;
    let bottom = op.rect.bottom as usize;
    let width = right - left;
    for row in 0..bottom - top {
        let destination_start = (top + row) * WIDTH + left;
        let destination = &mut pixels[destination_start..destination_start + width];
        match op.kind {
            RenderOpKind::CopyRows => {
                let source_start = op.source_offset + row * op.source_stride;
                destination.copy_from_slice(&source[source_start..source_start + width]);
            }
            RenderOpKind::FillRows => destination.fill(op.color),
        }
    }
}

fn cursor_render_ops(cursor: Rect, damage: Rect, output: &mut [RenderOp; 3]) -> usize {
    // Three clipped horizontal spans model the opaque pointer silhouette.
    let spans = [
        rect(cursor.left as usize, cursor.top as usize, 2, 4),
        rect(cursor.left as usize, cursor.top as usize + 4, 5, 4),
        rect(cursor.left as usize, cursor.top as usize + 8, 3, 4),
    ];
    let mut count = 0;
    for bounds in spans {
        if let Some(clipped) = intersection_rect(bounds, damage) {
            output[count] = RenderOp {
                rect: clipped,
                kind: RenderOpKind::FillRows,
                color: 0x00FF_FFFF,
                source_offset: 0,
                source_stride: 0,
            };
            count += 1;
        }
    }
    count
}

fn compose_direct_scene(
    windows: &[SceneWindow],
    damages: &[Rect],
    cursor: Rect,
    source: &[u32],
    pixels: &mut [u32],
) -> RenderDirectStats {
    let mut stats = RenderDirectStats::default();
    let mut ops = [RenderOp::default(); 3];
    for damage in damages {
        for window in windows.iter().copied() {
            stats.candidates_examined += 1;
            let count = window_render_ops(window, *damage, &mut ops);
            stats.operations += count;
            for op in ops[..count].iter().copied() {
                let (pixels_touched, bytes_touched) = render_op_work(op);
                stats.pixels_touched = stats.pixels_touched.saturating_add(pixels_touched);
                stats.bytes_touched = stats.bytes_touched.saturating_add(bytes_touched);
                raster_render_op(pixels, source, op);
            }
        }
        let cursor_count = cursor_render_ops(cursor, *damage, &mut ops);
        stats.operations += cursor_count;
        for op in ops[..cursor_count].iter().copied() {
            let (pixels_touched, bytes_touched) = render_op_work(op);
            stats.pixels_touched = stats.pixels_touched.saturating_add(pixels_touched);
            stats.bytes_touched = stats.bytes_touched.saturating_add(bytes_touched);
            raster_render_op(pixels, source, op);
        }
    }
    stats
}

fn build_render_batches(
    windows: &[SceneWindow],
    damages: &[Rect],
    cursor: Rect,
) -> ([RenderBatch; MAX_RENDER_DAMAGE_REGIONS], RenderBatchStats) {
    let mut batches = [RenderBatch::EMPTY; MAX_RENDER_DAMAGE_REGIONS];
    let mut stats = RenderBatchStats {
        peak_bytes: MAX_RENDER_DAMAGE_REGIONS * size_of::<RenderBatch>()
            + 3 * size_of::<RenderOp>(),
        ..RenderBatchStats::default()
    };
    let mut window_ops = [RenderOp::default(); 3];
    for (region_index, damage) in damages.iter().copied().enumerate() {
        assert!(region_index < MAX_RENDER_DAMAGE_REGIONS);
        let batch = &mut batches[region_index];
        for window in windows.iter().copied() {
            stats.candidates_examined += 1;
            let window_count = window_render_ops(window, damage, &mut window_ops);
            for op in window_ops[..window_count].iter().copied() {
                if !push_batched_render_op(&mut batch.ops, &mut batch.count, op) {
                    // Discard the partial list. The execution phase will
                    // replay the entire damage region through direct drawing.
                    batch.fallback = true;
                    batch.count = 0;
                    stats.fallback_regions += 1;
                    break;
                }
            }
            if batch.fallback {
                break;
            }
        }
        if !batch.fallback {
            let cursor_count = cursor_render_ops(cursor, damage, &mut window_ops);
            for op in window_ops[..cursor_count].iter().copied() {
                if !push_batched_render_op(&mut batch.ops, &mut batch.count, op) {
                    batch.fallback = true;
                    batch.count = 0;
                    stats.fallback_regions += 1;
                    break;
                }
            }
        }
        if !batch.fallback {
            stats.batched_operations += batch.count;
        }
    }
    (batches, stats)
}

fn execute_render_batches(
    windows: &[SceneWindow],
    damages: &[Rect],
    cursor: Rect,
    batches: &[RenderBatch; MAX_RENDER_DAMAGE_REGIONS],
    source: &[u32],
    pixels: &mut [u32],
) -> RenderExecutionStats {
    let mut execution = RenderExecutionStats::default();
    let mut direct_ops = [RenderOp::default(); 3];
    for (region_index, damage) in damages.iter().copied().enumerate() {
        let batch = &batches[region_index];
        if batch.fallback {
            for window in windows.iter().copied() {
                let count = window_render_ops(window, damage, &mut direct_ops);
                execution.fallback_operations += count;
                for op in direct_ops[..count].iter().copied() {
                    let (pixels_touched, bytes_touched) = render_op_work(op);
                    execution.pixels_touched =
                        execution.pixels_touched.saturating_add(pixels_touched);
                    execution.bytes_touched = execution.bytes_touched.saturating_add(bytes_touched);
                    raster_render_op(pixels, source, op);
                }
            }
            let cursor_count = cursor_render_ops(cursor, damage, &mut direct_ops);
            execution.fallback_operations += cursor_count;
            for op in direct_ops[..cursor_count].iter().copied() {
                let (pixels_touched, bytes_touched) = render_op_work(op);
                execution.pixels_touched = execution.pixels_touched.saturating_add(pixels_touched);
                execution.bytes_touched = execution.bytes_touched.saturating_add(bytes_touched);
                raster_render_op(pixels, source, op);
            }
        } else {
            for op in batch.ops[..batch.count].iter().copied() {
                let (pixels_touched, bytes_touched) = render_op_work(op);
                execution.pixels_touched = execution.pixels_touched.saturating_add(pixels_touched);
                execution.bytes_touched = execution.bytes_touched.saturating_add(bytes_touched);
                raster_render_op(pixels, source, op);
            }
        }
    }
    execution
}

fn compose_batched_scene(
    windows: &[SceneWindow],
    damages: &[Rect],
    cursor: Rect,
    source: &[u32],
    pixels: &mut [u32],
) -> RenderBatchStats {
    let (batches, mut stats) = build_render_batches(windows, damages, cursor);
    let execution = execute_render_batches(windows, damages, cursor, &batches, source, pixels);
    stats.fallback_operations = execution.fallback_operations;
    stats.pixels_touched = execution.pixels_touched;
    stats.bytes_touched = execution.bytes_touched;
    stats.candidates_examined += stats.fallback_regions * windows.len();
    stats
}

fn render_batch_traces() -> Vec<(&'static str, Vec<SceneWindow>, Vec<Rect>, Rect)> {
    let windows: Vec<_> = (0..64).map(scene_window).collect();
    vec![
        (
            "sparse-damage",
            windows.clone(),
            vec![
                rect(4, 4, 120, 90),
                rect(420, 160, 140, 110),
                rect(900, 520, 160, 120),
                rect(1120, 700, 100, 80),
            ],
            rect(40, 35, 12, 12),
        ),
        (
            "fragmented-damage",
            windows.clone(),
            (0..16)
                .map(|index| rect(index * 73, (index * 41) % 720, 48, 36))
                .collect(),
            rect(600, 320, 12, 12),
        ),
        (
            "dense-damage",
            windows,
            vec![Rect::FULL, rect(0, 0, WIDTH, HEIGHT)],
            rect(640, 400, 12, 12),
        ),
    ]
}

#[test]
fn render_batch_intersection_rejects_disjoint_and_edge_touching_rectangles() {
    let damage = rect(10, 10, 8, 8);
    assert_eq!(intersection_rect(damage, rect(0, 0, 5, 5)), None);
    assert_eq!(intersection_rect(damage, rect(18, 10, 4, 4)), None);
    assert_eq!(
        intersection_rect(damage, rect(14, 14, 4, 4)),
        Some(rect(14, 14, 4, 4))
    );
}

#[test]
fn bounded_render_operation_batching_matches_direct_retained_composition() {
    let windows: Vec<_> = (0..64).map(scene_window).collect();
    let damages = [
        rect(0, 0, 500, 300),
        rect(520, 180, 640, 420),
        rect(1100, 700, 180, 100),
    ];
    let cursor = rect(640, 400, 12, 12);
    let source: Vec<u32> = (0..RENDER_SOURCE_STRIDE * RENDER_SOURCE_STRIDE)
        .map(|index| (index as u32 * 17) & 0x00FF_FFFF)
        .collect();
    let mut direct = vec![0u32; WIDTH * HEIGHT];
    let mut batched = vec![0u32; WIDTH * HEIGHT];
    compose_direct_scene(&windows, &damages, cursor, &source, &mut direct);
    let stats = compose_batched_scene(&windows, &damages, cursor, &source, &mut batched);
    assert_eq!(batched, direct);
    let mut direct_stats_pixels = vec![0u32; WIDTH * HEIGHT];
    let direct_stats = compose_direct_scene(
        &windows,
        &damages,
        cursor,
        &source,
        &mut direct_stats_pixels,
    );
    assert_eq!(stats.pixels_touched, direct_stats.pixels_touched);
    assert_eq!(stats.bytes_touched, direct_stats.bytes_touched);
    assert!(
        stats.peak_bytes
            <= MAX_RENDER_DAMAGE_REGIONS * size_of::<RenderBatch>() + 3 * size_of::<RenderOp>()
    );
    assert_eq!(stats.fallback_regions, 0);
}

#[test]
fn render_operation_batch_overflow_replays_region_without_partial_output() {
    let windows: Vec<_> = (0..64).map(scene_window).collect();
    let damages = [Rect::FULL];
    let cursor = rect(640, 400, 12, 12);
    let source: Vec<u32> = (0..RENDER_SOURCE_STRIDE * RENDER_SOURCE_STRIDE)
        .map(|index| (index as u32 * 31) & 0x00FF_FFFF)
        .collect();
    let mut direct = vec![0u32; WIDTH * HEIGHT];
    let mut batched = vec![0u32; WIDTH * HEIGHT];
    let direct_stats = compose_direct_scene(&windows, &damages, cursor, &source, &mut direct);
    let stats = compose_batched_scene(&windows, &damages, cursor, &source, &mut batched);
    assert_eq!(batched, direct);
    assert_eq!(stats.pixels_touched, direct_stats.pixels_touched);
    assert_eq!(stats.bytes_touched, direct_stats.bytes_touched);
    assert_eq!(stats.fallback_regions, 1);
    assert_eq!(stats.batched_operations, 0);
    assert!(stats.fallback_operations > 0);
}

#[test]
fn render_operation_batch_merges_adjacent_compatible_row_operations() {
    let mut batch = [RenderOp::default(); MAX_BATCHED_RENDER_OPS];
    let mut count = 0;
    let first_fill = RenderOp {
        rect: rect(0, 0, 8, 4),
        kind: RenderOpKind::FillRows,
        color: 0x0012_3456,
        source_offset: 0,
        source_stride: 0,
    };
    let second_fill = RenderOp {
        rect: rect(8, 0, 4, 4),
        ..first_fill
    };
    assert!(push_batched_render_op(&mut batch, &mut count, first_fill));
    assert!(push_batched_render_op(&mut batch, &mut count, second_fill));
    assert_eq!(count, 1);
    assert_eq!(batch[0].rect, rect(0, 0, 12, 4));

    let first_copy = RenderOp {
        rect: rect(0, 10, 8, 4),
        kind: RenderOpKind::CopyRows,
        color: 0,
        source_offset: 20,
        source_stride: RENDER_SOURCE_STRIDE,
    };
    let second_copy = RenderOp {
        rect: rect(8, 10, 4, 4),
        source_offset: 28,
        ..first_copy
    };
    assert!(push_batched_render_op(&mut batch, &mut count, first_copy));
    assert!(push_batched_render_op(&mut batch, &mut count, second_copy));
    assert_eq!(count, 2);
    assert_eq!(batch[1].rect, rect(0, 10, 12, 4));
}

#[test]
#[ignore = "host-side benchmark: cargo test -p shinu-window-tests report_bounded_render_operation_batching_costs -- --ignored --nocapture"]
fn report_bounded_render_operation_batching_costs() {
    let source: Vec<u32> = (0..RENDER_SOURCE_STRIDE * RENDER_SOURCE_STRIDE)
        .map(|index| (index as u32 * 29) & 0x00FF_FFFF)
        .collect();
    println!(
        "{:<22} {:>12} {:>12} {:>12} {:>12} {:>10} {:>10} {:>12} {:>12} {:>10} {:>10} {:>12} {:>12} {:>12}",
        "workload",
        "direct ns",
        "batch setup ns",
        "batch exec ns",
        "batch total ns",
        "direct ops",
        "batch ops",
        "direct cand.",
        "batch cand.",
        "fallbacks",
        "scratch KiB",
        "pixels",
        "bytes",
        "pixel check"
    );
    for (name, windows, damages, cursor) in render_batch_traces() {
        let mut direct_samples = Vec::with_capacity(REPEATS);
        let mut setup_samples = Vec::with_capacity(REPEATS);
        let mut execute_samples = Vec::with_capacity(REPEATS);
        let mut batch_samples = Vec::with_capacity(REPEATS);
        let mut direct_checksum = 0u64;
        let mut batch_checksum = 0u64;
        let mut final_direct_stats = RenderDirectStats::default();
        let mut final_stats = RenderBatchStats::default();
        for _ in 0..REPEATS {
            let mut direct_pixels = vec![0u32; WIDTH * HEIGHT];
            let start = Instant::now();
            final_direct_stats =
                compose_direct_scene(&windows, &damages, cursor, &source, &mut direct_pixels);
            direct_samples.push(start.elapsed().as_nanos());
            direct_checksum = direct_checksum.wrapping_add(
                direct_pixels
                    .iter()
                    .step_by(97)
                    .map(|pixel| u64::from(*pixel))
                    .sum::<u64>(),
            );

            let mut batch_pixels = vec![0u32; WIDTH * HEIGHT];
            let start = Instant::now();
            let (batches, mut stats) = build_render_batches(&windows, &damages, cursor);
            let setup_ns = start.elapsed().as_nanos();
            setup_samples.push(setup_ns);
            let start = Instant::now();
            let execution = execute_render_batches(
                &windows,
                &damages,
                cursor,
                &batches,
                &source,
                &mut batch_pixels,
            );
            stats.fallback_operations = execution.fallback_operations;
            stats.pixels_touched = execution.pixels_touched;
            stats.bytes_touched = execution.bytes_touched;
            stats.candidates_examined += stats.fallback_regions * windows.len();
            let execute_ns = start.elapsed().as_nanos();
            execute_samples.push(execute_ns);
            batch_samples.push(setup_ns.saturating_add(execute_ns));
            final_stats = stats;
            batch_checksum = batch_checksum.wrapping_add(
                batch_pixels
                    .iter()
                    .step_by(97)
                    .map(|pixel| u64::from(*pixel))
                    .sum::<u64>(),
            );
            black_box(final_direct_stats);
            black_box(&batch_pixels);
        }
        assert_eq!(direct_checksum, batch_checksum);
        println!(
            "{:<22} {:>12} {:>12} {:>12} {:>12} {:>10} {:>10} {:>12} {:>12} {:>10} {:>10.2} {:>12} {:>12} {:>12}",
            name,
            percentile_ns(&mut direct_samples, 50),
            percentile_ns(&mut setup_samples, 50),
            percentile_ns(&mut execute_samples, 50),
            percentile_ns(&mut batch_samples, 50),
            final_direct_stats.operations,
            final_stats.batched_operations + final_stats.fallback_operations,
            final_direct_stats.candidates_examined,
            final_stats.candidates_examined,
            final_stats.fallback_regions,
            final_stats.peak_bytes as f64 / 1024.0,
            final_stats.pixels_touched,
            final_stats.bytes_touched,
            direct_checksum
        );
    }
}

#[test]
fn coverage_masks_track_word_boundaries_and_screen_edges() {
    let required = coverage(&[rect(63, 0, 2, 1), rect(1279, 799, 1, 1)]);
    assert_eq!(required.pixel_count(), 3);

    let rendered = coverage(&[rect(63, 0, 1, 1), rect(1279, 799, 1, 1)]);
    assert_eq!(required.first_missing(&rendered), Some(64));
}

#[test]
fn tile_damage_output_covers_word_boundaries_and_partial_screen_edges() {
    let rects = [
        rect(503, 7, 18, 18),
        rect(1023, 15, 18, 18),
        rect(1271, 791, 9, 9),
        rect(0, 0, 1, 1),
    ];
    let actual = coverage(&rects);

    for strategy in [Strategy::Tile8, Strategy::Tile16, Strategy::Tile32] {
        let output = strategy.plan(&rects);
        metrics(&output, &actual);
    }
}

#[test]
fn tile_damage_checkerboard_coalescing_keeps_output_exact_and_bounded() {
    let mut damage = Tile8Damage::new();
    let mut actual_rects = Vec::new();

    for tile_y in (0..TILE_8_ROWS).step_by(2) {
        for tile_x in (0..TILE_8_COLUMNS).step_by(2) {
            let rect = rect(tile_x * 8, tile_y * 8, 1, 1);
            damage.mark(rect);
            actual_rects.push(rect);
        }
    }

    let output = damage.output();
    assert_eq!(output.len(), 4_000);
    metrics(&output, &coverage(&actual_rects));
}

#[test]
fn scanline_fragmented_rows_coalesce_without_scanning_prior_output() {
    let mut damage = ScanlineDamage::new();
    let mut actual_rects = Vec::new();

    for y in 0..HEIGHT {
        for span_index in 0..SCANLINE_SPANS {
            let rect = rect(span_index * 70 + (y % 2) * 5, y, 4, 1);
            damage.mark(rect);
            actual_rects.push(rect);
        }
    }

    let output = damage.output();
    assert_eq!(output.len(), HEIGHT * SCANLINE_SPANS);
    metrics(&output, &coverage(&actual_rects));
}

#[test]
fn scanline_output_merges_identical_vertical_runs_but_keeps_changed_widths_separate() {
    let mut damage = ScanlineDamage::new();
    let input = [
        rect(10, 0, 10, 3),
        rect(40, 0, 10, 1),
        rect(40, 1, 15, 1),
        rect(40, 2, 10, 1),
    ];
    for span in input {
        damage.mark(span);
    }

    let output = damage.output();
    assert_eq!(
        output,
        vec![
            rect(10, 0, 10, 3),
            rect(40, 0, 10, 1),
            rect(40, 1, 15, 1),
            rect(40, 2, 10, 1),
        ]
    );
    metrics(&output, &coverage(&input));
}

#[test]
fn scanline_spans_preserve_coverage_across_insertion_orders_and_capacity_fallback() {
    let spans = [
        rect(90, 0, 20, 1),
        rect(10, 0, 20, 1),
        rect(25, 0, 20, 1),
        rect(500, 0, 2, 1),
        rect(600, 0, 10, 1),
        rect(610, 0, 10, 1),
    ];
    let actual = coverage(&spans);

    // Exercise both forward and reverse insertion from every rotation. This
    // covers out-of-order insertion, overlap, and edge-adjacent coalescing.
    for offset in 0..spans.len() {
        for reverse in [false, true] {
            let mut damage = ScanlineDamage::new();
            for index in 0..spans.len() {
                let rotated = (offset + index) % spans.len();
                let selected = if reverse {
                    spans.len() - 1 - rotated
                } else {
                    rotated
                };
                damage.mark(spans[selected]);
            }
            metrics(&damage.output(), &actual);
        }
    }

    // The seventeenth disjoint span must conservatively promote the row to a
    // full-width span rather than dropping any previously recorded damage.
    let overflow: Vec<Rect> = (0..=SCANLINE_SPANS)
        .map(|index| rect(index * 70, 0, 4, 1))
        .collect();
    let mut damage = ScanlineDamage::new();
    for span in &overflow {
        damage.mark(*span);
    }
    let output = damage.output();
    assert_eq!(
        output,
        vec![Rect {
            left: 0,
            top: 0,
            right: WIDTH as u16,
            bottom: 1,
        }]
    );
    metrics(&output, &coverage(&overflow));
}

#[test]
fn adaptive_damage_promotes_dense_regions_but_preserves_sparse_damage() {
    let dense = [
        rect(0, 0, WIDTH * 3 / 16, HEIGHT),
        rect(WIDTH / 4, 0, WIDTH * 3 / 16, HEIGHT),
        rect(WIDTH / 2, 0, WIDTH * 3 / 16, HEIGHT),
        rect(WIDTH * 3 / 4, 0, WIDTH * 3 / 16, HEIGHT),
    ];
    let dense_output = adaptive_output(&dense);
    assert_eq!(dense_output, vec![Rect::FULL]);
    metrics(&dense_output, &coverage(&dense));

    let sparse = [
        rect(0, 0, 10, 10),
        rect(100, 100, 10, 10),
        rect(300, 300, 10, 10),
        rect(600, 600, 10, 10),
    ];
    let sparse_output = adaptive_output(&sparse);
    assert_eq!(sparse_output.len(), 4);
    metrics(&sparse_output, &coverage(&sparse));
}

#[test]
fn zero_overdraw_union_fast_path_matches_exact_merge_cost() {
    let mut seed = 0x7f4a_7c15u32;
    for case in 0..2048 {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let left = rect(
            (seed % 80) as usize,
            ((seed >> 8) % 80) as usize,
            1 + (seed % 20) as usize,
            1 + (seed % 20) as usize,
        );
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let right = rect(
            (seed % 80) as usize,
            ((seed >> 8) % 80) as usize,
            1 + ((seed >> 16) % 20) as usize,
            1 + ((seed >> 24) % 20) as usize,
        );
        let (extra_area, combined) = exact_merge_cost(left, right);
        let expected = (extra_area == 0).then_some(combined);
        assert_eq!(
            zero_overdraw_union(left, right),
            expected,
            "fast-path mismatch for generated pair {case}"
        );
    }

    assert_eq!(
        zero_overdraw_union(rect(4, 2, 8, 4), rect(4, 5, 8, 4)),
        Some(rect(4, 2, 8, 7))
    );
    assert_eq!(
        zero_overdraw_union(rect(0, 0, 10, 5), rect(5, 0, 5, 10)),
        None
    );
}

#[test]
fn greedy_region_keeps_positive_overdraw_l_shaped_intersections_separate() {
    let mut damage = GreedyRegionDamage::new();
    let rects = [rect(0, 0, 10, 4), rect(0, 0, 4, 10)];
    for rect in rects {
        damage.add(rect);
    }
    let output = damage.output();
    assert_eq!(output.len(), 2);
    metrics(&output, &coverage(&rects));
}

#[test]
fn greedy_region_overflow_keeps_all_pixels_within_the_region_budget() {
    let rects: Vec<Rect> = (0..20)
        .map(|index| rect(50 + (index % 5) * 220, 40 + (index / 5) * 170, 12, 12))
        .collect();
    let actual = coverage(&rects);
    let mut damage = GreedyRegionDamage::new();

    for rect in &rects {
        damage.add(*rect);
    }

    let output = damage.output();
    assert_eq!(output.len(), REGION_CAPACITY);
    metrics(&output, &actual);
}

fn percentile_ns(samples: &mut [u128], percentile: usize) -> u128 {
    if samples.is_empty() {
        return 0;
    }
    samples.sort_unstable();
    let rank = samples
        .len()
        .saturating_mul(percentile.min(100))
        .saturating_add(99)
        / 100;
    let index = rank.saturating_sub(1).min(samples.len() - 1);
    samples[index]
}

#[test]
#[ignore = "explicit benchmark report"]
fn report_region_adaptive_tile_scanline_and_hybrid_damage_costs() {
    let strategies = [
        Strategy::Region,
        Strategy::GreedyRegion,
        Strategy::Adaptive,
        Strategy::Tile8,
        Strategy::Tile16,
        Strategy::Tile32,
        Strategy::Scanline,
        Strategy::Hybrid,
        Strategy::Hybrid8,
    ];

    println!(
        "damage benchmark: {}x{}, adaptive + tile candidates=8/16/32, frames={}, repeats={}",
        WIDTH, HEIGHT, FRAMES, REPEATS
    );
    println!(
        "{:<22} {:<9} {:>10} {:>10} {:>10} {:>12} {:>10} {:>10} {:>10} {:>10} {:>10} {:>10}",
        "workload",
        "strategy",
        "avg ns",
        "p50 ns",
        "p95 ns",
        "pixels/frame",
        "overdraw",
        "avg rects",
        "max rects",
        "max out KiB",
        "rows",
        "state",
    );

    for trace in traces() {
        let actual: Vec<DamageCoverage> =
            trace.frames.iter().map(|frame| coverage(frame)).collect();
        for strategy in strategies {
            let mut repeat_samples = Vec::with_capacity(REPEATS);
            let mut checksum = 0usize;
            for _ in 0..REPEATS {
                let start = Instant::now();
                for frame in &trace.frames {
                    let output = strategy.plan(frame);
                    checksum = checksum.wrapping_add(
                        output
                            .iter()
                            .map(|rect| rect.area().wrapping_add(rect.bottom as usize))
                            .sum::<usize>(),
                    );
                    black_box(&output);
                }
                repeat_samples.push(start.elapsed().as_nanos() / trace.frames.len().max(1) as u128);
            }
            black_box(checksum);
            let average_ns =
                repeat_samples.iter().copied().sum::<u128>() / repeat_samples.len().max(1) as u128;
            let p50_ns = percentile_ns(&mut repeat_samples.clone(), 50);
            let p95_ns = percentile_ns(&mut repeat_samples.clone(), 95);

            let mut actual_pixels = 0usize;
            let mut output_pixels = 0usize;
            let mut output_rects = 0usize;
            let mut max_output_rects = 0usize;
            let mut max_output_capacity = 0usize;
            let mut rows = 0usize;
            for (frame, actual_grid) in trace.frames.iter().zip(&actual) {
                let output = strategy.plan(frame);
                let (actual_count, output_count, row_count) = metrics(&output, actual_grid);
                actual_pixels += actual_count;
                output_pixels += output_count;
                output_rects += output.len();
                max_output_rects = max_output_rects.max(output.len());
                max_output_capacity = max_output_capacity.max(output.capacity());
                rows += row_count;
            }
            let frame_count = trace.frames.len();
            let actual_per_frame = actual_pixels / frame_count;
            let output_per_frame = output_pixels / frame_count;
            let overdraw = if actual_per_frame == 0 {
                0.0
            } else {
                (output_per_frame.saturating_sub(actual_per_frame) as f64 * 100.0)
                    / actual_per_frame as f64
            };
            let peak_output_bytes = max_output_capacity.saturating_mul(size_of::<Rect>());
            println!(
                "{:<22} {:<9} {:>10} {:>10} {:>10} {:>12} {:>9.1}% {:>10.2} {:>10} {:>10.2} {:>10.2} {:>10}",
                trace.name,
                strategy.name(),
                average_ns,
                p50_ns,
                p95_ns,
                output_per_frame,
                overdraw,
                output_rects as f64 / frame_count as f64,
                max_output_rects,
                peak_output_bytes as f64 / 1024.0,
                rows as f64 / frame_count as f64,
                strategy.state_bytes()
            );
            black_box(rows);
        }
    }
}

#[test]
fn damage_benchmark_percentiles_use_nearest_rank_without_mutating_samples() {
    let samples = [90, 10, 70, 30, 50];
    let mut median_samples = samples;
    let mut tail_samples = samples;
    assert_eq!(percentile_ns(&mut median_samples, 50), 50);
    assert_eq!(percentile_ns(&mut tail_samples, 95), 90);
    assert_eq!(samples, [90, 10, 70, 30, 50]);
    assert_eq!(percentile_ns(&mut [], 95), 0);
}
