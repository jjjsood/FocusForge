// SPDX-License-Identifier: GPL-3.0-or-later

//! A freehand stroke in progress: the raw image-space trace a drag delivers,
//! whose rounded, de-duplicated points are both what each live tick blends and
//! the path the finished stroke stores -- plus the brush cursor's `Path`
//! geometry. Plain Rust, no Slint types.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use focusforge_core::project::{BrushMode, Op, Point, StrokeSource};
use focusforge_core::retouch::{RetouchError, blend};
use focusforge_core::tile::Rect;
use focusforge_core::zmap::ZMapInfo;

use crate::job::RESIDENT_TILE_SIZE;

pub use focusforge_core::retouch::preview::BrushPreviewSpec;

static NEXT_STROKE_ID: AtomicU64 = AtomicU64::new(1);

/// The smallest side, in px, of a cell of a stroke's segment index.
const MIN_CELL: i32 = 16;

/// The preview brush of the one-point stroke a press at the source point
/// `(sx, sy)` would record: its centre is the integer point the stroke stores.
pub fn preview_spec(
    (sx, sy): (f64, f64),
    radius: f32,
    softness: f32,
    mode: BrushMode,
    opacity: f32,
) -> BrushPreviewSpec {
    BrushPreviewSpec {
        centre: Point {
            x: (sx - 0.5).round() as i32,
            y: (sy - 0.5).round() as i32,
        },
        radius,
        softness,
        mode,
        opacity,
    }
}

/// One freehand stroke while its drag is still live: the raw `f32` trace in
/// image coordinates, the index of the last point a tick has already
/// consumed, and the footprint of each tick applied so far (what a discarded
/// stroke restores). It also holds the preview the press showed until the
/// stroke's first painted region is on the Composite.
#[derive(Debug, Clone)]
pub struct LiveStroke {
    source: StrokeSource,
    radius: f32,
    softness: f32,
    mode: BrushMode,
    opacity: f32,
    points: Vec<(f32, f32)>,
    flushed: usize,
    /// The rounded, de-duplicated trace up to the last consumed point.
    path: Vec<Point>,
    /// Per cell of side `cell`, the ascending indices of the `path` segments
    /// whose bounding box, widened by the brush's reach, touches the cell.
    cells: HashMap<(i32, i32), Vec<u32>>,
    cell: i32,
    /// The preview at the press point; `None` when the press was off the
    /// image.
    preview: Option<BrushPreviewSpec>,
    /// The resident tiles' generation once the first of this stroke's own
    /// ticks was installed.
    painted_at: Option<u64>,
    /// The newest generation the Composite has published since the press.
    published: u64,
    id: u64,
    segments: u64,
    /// Every tick's own re-rendered region, oldest first -- empty until a
    /// caller records one; the pixels a discard puts back.
    pub tick_rects: Vec<Rect>,
}

impl LiveStroke {
    /// Opens a stroke at `(x, y)` (image coordinates), freezing the brush's
    /// source, radius, softness, blend mode and opacity for the stroke's
    /// whole lifetime -- a wheel turned or a toolbar control changed
    /// mid-drag affects only the next stroke.
    pub fn new(
        source: StrokeSource,
        radius: f32,
        softness: f32,
        mode: BrushMode,
        opacity: f32,
        x: f32,
        y: f32,
    ) -> Self {
        Self {
            source,
            radius,
            softness,
            mode,
            opacity,
            points: vec![(x, y)],
            flushed: 0,
            path: round_and_dedup(&[(x, y)]),
            cells: HashMap::new(),
            cell: (radius.ceil() as i32 + 1).max(MIN_CELL),
            preview: None,
            painted_at: None,
            published: 0,
            id: NEXT_STROKE_ID.fetch_add(1, Ordering::Relaxed),
            segments: 0,
            tick_rects: Vec::new(),
        }
    }

    /// The process-wide id the stroke's trace spans carry, from 1.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// How many segments [`Self::take_segment`] has returned.
    pub fn segments_taken(&self) -> u64 {
        self.segments
    }

    /// Sets the preview the press showed, `None` for a press off the image.
    pub fn with_preview(mut self, preview: Option<BrushPreviewSpec>) -> Self {
        self.preview = preview;
        self
    }

    /// The press's preview while the stroke has not yet painted the
    /// Composite, `None` once it has.
    pub fn held_preview(&self) -> Option<BrushPreviewSpec> {
        let shown = self.painted_at.is_some_and(|at| self.published >= at);
        self.preview.filter(|_| !shown)
    }

    /// Records the first install of one of this stroke's own ticks, which left
    /// the resident tiles at `generation`.
    pub(crate) fn painted(&mut self, generation: u64) {
        self.painted_at.get_or_insert(generation);
    }

    /// Records that the Composite now shows the resident tiles as of
    /// `generation`.
    pub(crate) fn composite_published(&mut self, generation: u64) {
        self.published = self.published.max(generation);
    }

    pub fn source(&self) -> &StrokeSource {
        &self.source
    }

    pub fn radius(&self) -> f32 {
        self.radius
    }

    pub fn softness(&self) -> f32 {
        self.softness
    }

    pub fn mode(&self) -> BrushMode {
        self.mode
    }

    /// The stroke's opacity in `(0, 1]`.
    pub fn opacity(&self) -> f32 {
        self.opacity
    }

    /// Integrates one motion delta (image-space) into the raw trace.
    pub fn push(&mut self, dx: f32, dy: f32) {
        let (x, y) = *self
            .points
            .last()
            .expect("constructed with at least one point");
        self.points.push((x + dx, y + dy));
    }

    /// The rounded, de-duplicated points from the last-flushed point to the
    /// newest -- repeated, so consecutive segments join at a shared point --
    /// or `None` when no motion arrived since the last call.
    pub fn take_segment(&mut self) -> Option<Vec<Point>> {
        let last = self.points.len() - 1;
        if last == self.flushed {
            return None;
        }
        let segment = round_and_dedup(&self.points[self.flushed..=last]);
        self.flushed = last;
        self.segments += 1;
        let joint = self.path.len() - 1;
        self.path.extend_from_slice(&segment[1..]);
        for index in joint..self.path.len() - 1 {
            self.index_segment(index);
        }
        Some(segment)
    }

    /// How far past a segment's bounding box it can change a pixel: a pixel
    /// farther than radius + 1 from a segment gets no alpha from it.
    fn reach(&self) -> i32 {
        self.radius.ceil() as i32 + 1
    }

    /// Records path segment `index` in every cell its reach touches.
    fn index_segment(&mut self, index: usize) {
        let (a, b) = (self.path[index], self.path[index + 1]);
        let reach = self.reach();
        let cell = |v: i32| v.div_euclid(self.cell);
        let (x0, x1) = (cell(a.x.min(b.x) - reach), cell(a.x.max(b.x) + reach));
        let (y0, y1) = (cell(a.y.min(b.y) - reach), cell(a.y.max(b.y) + reach));
        for cy in y0..=y1 {
            for cx in x0..=x1 {
                self.cells.entry((cx, cy)).or_default().push(index as u32);
            }
        }
    }

    /// The rounded, de-duplicated trace from the start to the last point a
    /// tick consumed: the segments [`Self::take_segment`] returned, joined.
    pub fn path_so_far(&self) -> &[Point] {
        &self.path
    }

    /// The indices, ascending, of the `path` segments whose bounding box,
    /// widened by the brush's reach, meets `region`: the only ones that can
    /// change a pixel there.
    fn reaching_segments(&self, region: Rect) -> Vec<u32> {
        if region.width == 0 || region.height == 0 {
            return Vec::new();
        }
        let cell = |v: u32| (v as i32).div_euclid(self.cell);
        let (x1, y1) = (region.x + region.width - 1, region.y + region.height - 1);
        let mut found: Vec<u32> = Vec::new();
        for cy in cell(region.y)..=cell(y1) {
            for cx in cell(region.x)..=cell(x1) {
                found.extend(self.cells.get(&(cx, cy)).into_iter().flatten());
            }
        }
        found.sort_unstable();
        found.dedup();
        let reach = i64::from(self.reach());
        let (x0, y0, x1, y1) = (
            i64::from(region.x),
            i64::from(region.y),
            i64::from(x1),
            i64::from(y1),
        );
        found.retain(|&index| {
            let (a, b) = (self.path[index as usize], self.path[index as usize + 1]);
            i64::from(a.x.min(b.x)) - reach <= x1
                && i64::from(a.x.max(b.x)) + reach >= x0
                && i64::from(a.y.min(b.y)) - reach <= y1
                && i64::from(a.y.max(b.y)) + reach >= y0
        });
        found
    }

    /// The stroke over its whole path so far.
    pub fn whole_op(&self) -> Op {
        Op::BrushStroke {
            source: self.source.clone(),
            path: self.path.clone(),
            radius: self.radius,
            softness: self.softness,
            mode: self.mode,
            opacity: self.opacity,
        }
    }

    /// The stroke over `region`: its brush and the segments of
    /// [`Self::path_so_far`] that can change a pixel there, as one stroke.
    /// Separate runs of such segments are joined by a detour around `region`
    /// that adds no alpha inside it, so the mask there is the whole path's.
    pub fn op_over(&self, region: Rect) -> Op {
        let reaching = self.reaching_segments(region);
        let path = if reaching.is_empty() {
            self.path.clone()
        } else {
            let reach = self.reach();
            let near = [
                region.x as i32 - reach,
                region.y as i32 - reach,
                (region.x + region.width - 1) as i32 + reach,
                (region.y + region.height - 1) as i32 + reach,
            ];
            let mut path: Vec<Point> = Vec::new();
            for run in reaching.chunk_by(|a, b| *b == *a + 1) {
                let (first, last) = (run[0] as usize, run[run.len() - 1] as usize);
                let points = &self.path[first..=last + 1];
                if let Some(&end) = path.last() {
                    path.extend(detour(end, points[0], near));
                }
                path.extend_from_slice(points);
            }
            path
        };
        Op::BrushStroke {
            source: self.source.clone(),
            path,
            radius: self.radius,
            softness: self.softness,
            mode: self.mode,
            opacity: self.opacity,
        }
    }
}

/// The distance, in sixteenths of a pixel, of each pixel a live stroke has
/// reached to the stroke's path so far, kept tile by tile over the tiles a
/// segment's reach lands on. Each segment is folded in once, so a pixel the
/// stroke revisits costs nothing beyond the segment that is new.
#[derive(Debug, Default)]
pub(crate) struct RunningDistance {
    /// The stroke the distances belong to.
    stroke: Option<u64>,
    /// How many points of its path are folded.
    points: usize,
    /// The tiles by index, each with its rect (clipped to the map) and a
    /// row-major `u32` distance per pixel, `u32::MAX` where none is known.
    tiles: HashMap<(u32, u32), (Rect, Vec<u32>)>,
}

impl RunningDistance {
    /// Folds the segments of `whole`, stroke `id`'s path so far, that are new
    /// since the last call into the tiles their reach lands on and returns how
    /// many pixel-segment distances that took. Another stroke's id starts the
    /// buffer over. A segment whose fold failed is folded again by the next
    /// call.
    pub(crate) fn fold(
        &mut self,
        id: u64,
        whole: &Op,
        info: ZMapInfo,
    ) -> Result<u64, RetouchError> {
        let Op::BrushStroke { path, radius, .. } = whole else {
            return Err(RetouchError::Unsupported);
        };
        if self.stroke != Some(id) {
            self.clear();
            self.stroke = Some(id);
        }
        if self.points >= path.len() {
            return Ok(0);
        }
        // Segment `i` ends at point `i + 1`, so the segments to fold are those
        // that end at a point not folded yet. Only after a one-point press
        // is that one already folded: segment 0 was zero-length.
        let segments = self.points.saturating_sub(1)..path.len().saturating_sub(1).max(1);
        let reach = i64::from(radius.ceil() as i32) + 1;
        let edge = i64::from(RESIDENT_TILE_SIZE);
        // The tiles of one axis, `len` pixels long, that `lo..=hi` widened by
        // the reach lands on.
        let tiles_of = |lo: i32, hi: i32, len: u32| {
            let first = (i64::from(lo) - reach).max(0) / edge;
            let end = ((i64::from(hi) + reach)
                .min(i64::from(len) - 1)
                .div_euclid(edge)
                + 1)
            .max(0);
            first as u32..end as u32
        };
        let mut measured = 0;
        for i in segments {
            let (a, b) = match path.as_slice() {
                [p] => (*p, *p),
                path => (path[i], path[i + 1]),
            };
            for ty in tiles_of(a.y.min(b.y), a.y.max(b.y), info.height()) {
                for tx in tiles_of(a.x.min(b.x), a.x.max(b.x), info.width()) {
                    let (rect, d16) = self.tiles.entry((tx, ty)).or_insert_with(|| {
                        let rect = Rect {
                            x: tx * RESIDENT_TILE_SIZE,
                            y: ty * RESIDENT_TILE_SIZE,
                            width: RESIDENT_TILE_SIZE.min(info.width() - tx * RESIDENT_TILE_SIZE),
                            height: RESIDENT_TILE_SIZE.min(info.height() - ty * RESIDENT_TILE_SIZE),
                        };
                        (
                            rect,
                            vec![u32::MAX; rect.width as usize * rect.height as usize],
                        )
                    });
                    measured += blend::fold_distance(whole, info, i..i + 1, *rect, d16)?;
                }
            }
        }
        self.points = path.len();
        Ok(measured)
    }

    /// The folded distance of pixel `(x, y)` in sixteenths of a pixel, at most
    /// the brush's mask radius; at least `u32::MAX` where no segment reached
    /// it (`u64::MAX` outside every held tile).
    pub(crate) fn d16(&self, x: u32, y: u32) -> u64 {
        self.tiles
            .get(&(x / RESIDENT_TILE_SIZE, y / RESIDENT_TILE_SIZE))
            .map_or(u64::MAX, |(rect, d16)| {
                u64::from(d16[(y - rect.y) as usize * rect.width as usize + (x - rect.x) as usize])
            })
    }

    /// Forgets every distance.
    pub(crate) fn clear(&mut self) {
        self.stroke = None;
        self.points = 0;
        self.tiles.clear();
    }

    /// Whether no distance is kept.
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.tiles.is_empty()
    }
}

/// Points to put between `from` and `to`, both outside the box
/// `[x0, y0, x1, y1]`, so that every segment of the route has a bounding box
/// clear of it: the corners of the ring one pixel outside the box, at most two.
/// Two points on a common side of the box need none.
fn detour(from: Point, to: Point, [x0, y0, x1, y1]: [i32; 4]) -> Vec<Point> {
    const LEFT: u8 = 1;
    const RIGHT: u8 = 2;
    const ABOVE: u8 = 4;
    const BELOW: u8 = 8;
    // The sides of the box, as half-planes, that hold `p`.
    let sides = |p: Point| {
        [
            (p.x < x0, LEFT),
            (p.x > x1, RIGHT),
            (p.y < y0, ABOVE),
            (p.y > y1, BELOW),
        ]
        .into_iter()
        .fold(0, |sides, (inside, side)| {
            sides | if inside { side } else { 0 }
        })
    };
    let corners = [
        (
            Point {
                x: x0 - 1,
                y: y0 - 1,
            },
            LEFT | ABOVE,
        ),
        (
            Point {
                x: x1 + 1,
                y: y0 - 1,
            },
            RIGHT | ABOVE,
        ),
        (
            Point {
                x: x0 - 1,
                y: y1 + 1,
            },
            LEFT | BELOW,
        ),
        (
            Point {
                x: x1 + 1,
                y: y1 + 1,
            },
            RIGHT | BELOW,
        ),
    ];
    let (a, b) = (sides(from), sides(to));
    assert!(a != 0 && b != 0, "both ends lie outside the box");
    if a & b != 0 {
        return Vec::new();
    }
    let on = |mask: u8| {
        corners
            .into_iter()
            .filter(move |&(_, sides)| sides & mask != 0)
    };
    if let Some((corner, _)) = on(a).find(|&(_, sides)| sides & b != 0) {
        return vec![corner];
    }
    // Opposite sides: two corners that share a side between them.
    on(a)
        .flat_map(|(first, first_sides)| {
            on(b)
                .filter(move |&(_, sides)| sides & first_sides != 0)
                .map(move |(second, _)| vec![first, second])
        })
        .next()
        .expect("two opposite sides meet a shared third side at their corners")
}

/// The dashed ring's dash and gap length, in the same on-screen px the
/// `commands` strings below are built in: fixed, not derived from the brush
/// size.
const CURSOR_DASH: f32 = 11.0;
const CURSOR_GAP: f32 = 11.0;
/// The mode chip's side and its clearance from the ring's 45° point, in the
/// same on-screen px; `FFBrushCursor` draws the chip at `tag_origin`.
const CURSOR_TAG_SIDE: f32 = 16.0;
const CURSOR_TAG_GAP: f32 = 2.0;

/// The brush cursor's own `Path` geometry: a square `extent` long that the
/// `FFBrushCursor` viewbox matches 1:1, the `commands` strings for its ring
/// and core, and the top-left of the mode chip that sits outside the ring at
/// its lower-right 45° point.
#[derive(Debug, Clone, PartialEq)]
pub struct CursorPaths {
    pub extent: f32,
    /// A dashed ring at `radius`, one sub-path per dash -- empty for a hard
    /// brush (`softness == 0`), which draws its edge as `core` instead.
    pub ring: String,
    /// A solid circle: the full `radius` for a hard brush, or
    /// `radius * (1 - softness)` behind the dashed ring otherwise.
    pub core: String,
    /// The chip's top-left, on both axes of the square.
    pub tag_origin: f32,
}

/// Builds [`CursorPaths`] for an on-screen `radius` (image-space radius
/// already multiplied by the viewport's scale) and a `0.0..=1.0` softness
/// fraction.
pub fn cursor_paths(radius: f32, softness: f32) -> CursorPaths {
    let diagonal = std::f32::consts::FRAC_1_SQRT_2 * radius;
    let half = (radius + 1.0).max(diagonal + CURSOR_TAG_GAP + CURSOR_TAG_SIDE);
    let extent = 2.0 * half;
    let center = half;
    let tag_origin = center + diagonal + CURSOR_TAG_GAP;
    if softness <= 0.0 {
        CursorPaths {
            extent,
            ring: String::new(),
            core: full_circle(center, radius),
            tag_origin,
        }
    } else {
        let core_radius = radius * (1.0 - softness);
        let core = if core_radius > 0.01 {
            full_circle(center, core_radius)
        } else {
            String::new()
        };
        CursorPaths {
            extent,
            ring: dashed_ring(center, radius),
            core,
            tag_origin,
        }
    }
}

/// A full circle of radius `r` centred at `(center, center)`, as two
/// semicircle arcs -- SVG's `A` command cannot sweep a full 360°.
fn full_circle(center: f32, r: f32) -> String {
    format!(
        "M {:.2} {:.2} A {r:.2} {r:.2} 0 1 1 {:.2} {:.2} A {r:.2} {r:.2} 0 1 1 {:.2} {:.2}",
        center - r,
        center,
        center + r,
        center,
        center - r,
        center
    )
}

/// A dashed ring of radius `r` centred at `(center, center)`: as many
/// [`CURSOR_DASH`]/[`CURSOR_GAP`]-period dashes as fit evenly around the
/// circumference, starting at the top and going clockwise, one `M`/`A`
/// sub-path per dash.
fn dashed_ring(center: f32, r: f32) -> String {
    let period = CURSOR_DASH + CURSOR_GAP;
    let n = ((std::f32::consts::TAU * r) / period).round().max(1.0) as usize;
    let angular_step = std::f32::consts::TAU / n as f32;
    let dash_angle = angular_step * (CURSOR_DASH / period);
    let start = -std::f32::consts::FRAC_PI_2;
    (0..n)
        .map(|i| {
            let theta0 = start + i as f32 * angular_step;
            let theta1 = theta0 + dash_angle;
            let (x0, y0) = (center + r * theta0.cos(), center + r * theta0.sin());
            let (x1, y1) = (center + r * theta1.cos(), center + r * theta1.sin());
            format!("M {x0:.2} {y0:.2} A {r:.2} {r:.2} 0 0 1 {x1:.2} {y1:.2}")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn round_and_dedup(points: &[(f32, f32)]) -> Vec<Point> {
    let mut out: Vec<Point> = Vec::with_capacity(points.len());
    for &(x, y) in points {
        let p = Point {
            x: x.round() as i32,
            y: y.round() as i32,
        };
        if out.last() != Some(&p) {
            out.push(p);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use focusforge_core::project::{BrushMode, Op, StrokeSource};
    use focusforge_core::retouch::blend::{self, Blend, alpha, footprint};
    use focusforge_core::zmap::ZMapInfo;
    use std::collections::HashSet;

    const W: u32 = 48;
    const H: u32 = 40;

    /// A deterministic wobbly trace of `len` deltas, some sub-pixel, some
    /// several pixels long, turning often.
    fn deltas(len: usize) -> Vec<(f32, f32)> {
        (0..len)
            .map(|i| {
                let t = i as f32;
                (1.3 * (t * 0.7).cos() + 0.4, 1.1 * (t * 0.45).sin())
            })
            .collect()
    }

    fn stroke_op(path: Vec<Point>) -> Op {
        Op::frame_stroke(3, path, 2.5, 0.4)
    }

    /// `alpha` of `path` at every pixel of the test map.
    fn alphas(path: Vec<Point>) -> Vec<u32> {
        let info = ZMapInfo::new(W, H, 4).unwrap();
        let op = stroke_op(path);
        (0..W * H)
            .map(|i| alpha(&op, info, i % W, i / W).unwrap())
            .collect()
    }

    #[test]
    fn take_segment_is_none_without_new_motion() {
        let mut stroke = LiveStroke::new(
            StrokeSource::Frame(1),
            2.5,
            0.4,
            BrushMode::Normal,
            1.0,
            5.0,
            5.0,
        );
        assert_eq!(stroke.take_segment(), None, "a fresh stroke has no motion");
        stroke.push(3.0, 1.0);
        assert!(stroke.take_segment().is_some());
        assert_eq!(stroke.take_segment(), None, "nothing arrived since");
    }

    #[test]
    fn segments_join_into_the_path_so_far_and_it_covers_each_segment() {
        let trace = deltas(60);
        let fresh = LiveStroke::new(
            StrokeSource::Frame(1),
            2.5,
            0.4,
            BrushMode::Normal,
            1.0,
            6.0,
            20.0,
        );
        assert_eq!(fresh.path_so_far(), vec![Point { x: 6, y: 20 }]);

        for flushes in [1usize, 3, 17] {
            let mut stroke = LiveStroke::new(
                StrokeSource::Frame(1),
                2.5,
                0.4,
                BrushMode::Normal,
                1.0,
                6.0,
                20.0,
            );
            let mut joined: Vec<Point> = Vec::new();
            for chunk in trace.chunks(trace.len().div_ceil(flushes)) {
                for &(dx, dy) in chunk {
                    stroke.push(dx, dy);
                }
                let segment = stroke.take_segment().expect("motion arrived");
                if joined.is_empty() {
                    joined.extend_from_slice(&segment);
                } else {
                    assert_eq!(
                        joined.last(),
                        segment.first(),
                        "{flushes} flushes: consecutive segments share their joint"
                    );
                    joined.extend_from_slice(&segment[1..]);
                }
                let so_far = stroke.path_so_far();
                assert_eq!(so_far, joined, "{flushes} flushes");
                let whole = alphas(so_far.to_vec());
                for (pixel, (&all, &part)) in whole.iter().zip(&alphas(segment)).enumerate() {
                    assert!(
                        all >= part,
                        "{flushes} flushes: pixel {pixel}: {all} < {part}"
                    );
                }
            }
            let mut whole = LiveStroke::new(
                StrokeSource::Frame(1),
                2.5,
                0.4,
                BrushMode::Normal,
                1.0,
                6.0,
                20.0,
            );
            for &(dx, dy) in &trace {
                whole.push(dx, dy);
            }
            assert_eq!(stroke.path_so_far(), round_and_dedup(&whole.points));
        }
    }

    #[test]
    fn segments_join_over_sub_pixel_ticks() {
        let mut stroke = LiveStroke::new(
            StrokeSource::Frame(1),
            2.5,
            0.4,
            BrushMode::Normal,
            1.0,
            6.0,
            20.0,
        );
        let mut one_point_ticks = 0;
        for _ in 0..40 {
            stroke.push(0.3, 0.1);
            let segment = stroke.take_segment().expect("motion arrived");
            one_point_ticks += usize::from(segment.len() == 1);
            assert_eq!(
                stroke.path_so_far(),
                round_and_dedup(&stroke.points[..=stroke.flushed])
            );
        }
        assert!(one_point_ticks > 0, "some ticks stayed inside one pixel");
        assert!(stroke.path_so_far().len() > 1, "the trace crossed pixels");
    }

    /// Moves `stroke` through `waypoints` in steps of at most 7 px, one tick
    /// per step, handing each tick's region to `visit`.
    fn walk_ticks(
        stroke: &mut LiveStroke,
        info: ZMapInfo,
        waypoints: &[(f32, f32)],
        mut visit: impl FnMut(&LiveStroke, Rect),
    ) {
        let (mut x, mut y) = stroke.points[0];
        for &(tx, ty) in waypoints {
            let steps = ((tx - x).hypot(ty - y) / 7.0).ceil().max(1.0);
            let (dx, dy) = ((tx - x) / steps, (ty - y) / steps);
            for _ in 0..steps as usize {
                stroke.push(dx, dy);
                x += dx;
                y += dy;
                let segment = stroke.take_segment().expect("motion arrived");
                let op = op_of(stroke, segment);
                if let Some(region) = footprint(&op, info).unwrap() {
                    visit(stroke, region);
                }
            }
        }
    }

    /// `stroke`'s brush over `path`.
    fn op_of(stroke: &LiveStroke, path: Vec<Point>) -> Op {
        Op::BrushStroke {
            source: stroke.source().clone(),
            path,
            radius: stroke.radius(),
            softness: stroke.softness(),
            mode: stroke.mode(),
            opacity: stroke.opacity(),
        }
    }

    fn path_of(op: Op) -> Vec<Point> {
        let Op::BrushStroke { path, .. } = op else {
            unreachable!("a live stroke builds brush strokes")
        };
        path
    }

    type Pair = ((i32, i32), (i32, i32));

    fn pairs(path: &[Point]) -> Vec<Pair> {
        path.windows(2)
            .map(|w| ((w[0].x, w[0].y), (w[1].x, w[1].y)))
            .collect()
    }

    /// Whether the box of the segment `pair`, widened by `reach`, meets
    /// `region`.
    fn reaches(((ax, ay), (bx, by)): Pair, reach: f64, region: Rect) -> bool {
        let (rx0, ry0) = (f64::from(region.x), f64::from(region.y));
        let rx1 = rx0 + f64::from(region.width) - 1.0;
        let ry1 = ry0 + f64::from(region.height) - 1.0;
        f64::from(ax.min(bx)) - reach <= rx1
            && f64::from(ax.max(bx)) + reach >= rx0
            && f64::from(ay.min(by)) - reach <= ry1
            && f64::from(ay.max(by)) + reach >= ry0
    }

    /// How many separate runs of consecutive points of `path`, a path built
    /// over `stroke`'s own, are not segments of `stroke`: its joins.
    fn joins(stroke: &LiveStroke, path: &[Point]) -> usize {
        let own: HashSet<Pair> = pairs(stroke.path_so_far()).into_iter().collect();
        let (mut joins, mut inside) = (0, false);
        for pair in pairs(path) {
            let foreign = !own.contains(&pair);
            joins += usize::from(foreign && !inside);
            inside = foreign;
        }
        joins
    }

    #[test]
    fn reaching_stroke_carries_every_reaching_segment_and_nothing_else() {
        let info = ZMapInfo::new(200, 200, 4).unwrap();
        let waypoints = [
            (20.0, 20.0),
            (150.0, 30.0),
            (160.0, 170.0),
            (30.0, 160.0),
            (10.0, 10.0),
            (-40.0, 100.0),
            // Back and forth over one line: the late passes overlap the early
            // paint across the segments in between.
            (20.0, 25.0),
            (190.0, 25.0),
            (20.0, 25.0),
            (190.0, 25.0),
            (20.0, 25.0),
        ];
        for radius in [0.5f32, 6.0, 40.0] {
            let mut stroke = LiveStroke::new(
                StrokeSource::Frame(1),
                radius,
                0.4,
                BrushMode::Normal,
                1.0,
                -30.0,
                -30.0,
            );
            let reach = f64::from(radius) + 1.0;
            let (mut dropped, mut joined) = (0, 0);
            walk_ticks(&mut stroke, info, &waypoints, |stroke, region| {
                let op = stroke.op_over(region);
                footprint(&op, info).expect("the op passes validation");
                let path = path_of(op);
                let own: HashSet<Pair> = pairs(stroke.path_so_far()).into_iter().collect();
                let carried: HashSet<Pair> = pairs(&path).into_iter().collect();
                for pair in &own {
                    assert!(
                        !reaches(*pair, reach, region) || carried.contains(pair),
                        "radius {radius}: {pair:?} reaches {region:?} and is left out"
                    );
                }
                for pair in &carried {
                    assert!(
                        !reaches(*pair, reach, region) || own.contains(pair),
                        "radius {radius}: {pair:?} reaches {region:?} and is not a path segment"
                    );
                }
                dropped += stroke.path_so_far().len().saturating_sub(path.len());
                joined += joins(stroke, &path);
            });
            if radius < 10.0 {
                assert!(dropped > 0, "radius {radius}: ticks left segments out");
            }
            assert!(joined > 0, "radius {radius}: some tick joined two runs");
        }
    }

    fn scrub_stroke(x: f32) -> LiveStroke {
        LiveStroke::new(
            StrokeSource::Frame(1),
            37.5,
            0.5,
            BrushMode::Normal,
            1.0,
            x,
            256.0,
        )
    }

    #[test]
    fn live_tick_work_is_flat_under_revisits() {
        // A radius that is not a multiple of the tile edge, and a scrub over
        // the corner where four tiles meet.
        let info = ZMapInfo::new(600, 600, 4).unwrap();
        for passes in [2usize, 20, 200] {
            let mut stroke = scrub_stroke(230.0);
            let mut running = RunningDistance::default();
            let mut work = Vec::new();
            for pass in 0..passes {
                stroke.push(if pass % 2 == 0 { 52.0 } else { -52.0 }, 0.0);
                stroke.take_segment().expect("motion arrived");
                work.push(running.fold(stroke.id(), &stroke.whole_op(), info).unwrap());
            }
            assert!(work[0] > 0, "the first tick folds its reach");
            assert!(
                work.iter().all(|&evaluated| evaluated <= work[0]),
                "{passes} passes: a later tick evaluates more than the first: {work:?}"
            );
        }
    }

    #[test]
    fn a_one_point_start_refolds_segment_zero() {
        let info = ZMapInfo::new(600, 600, 4).unwrap();
        let mut stroke = scrub_stroke(230.0);
        let mut running = RunningDistance::default();
        let point = running.fold(stroke.id(), &stroke.whole_op(), info).unwrap();
        assert!(point > 0, "a press folds its point");
        stroke.push(52.0, 0.0);
        stroke.take_segment().expect("motion arrived");
        let second = running.fold(stroke.id(), &stroke.whole_op(), info).unwrap();
        let fresh = RunningDistance::default()
            .fold(stroke.id(), &stroke.whole_op(), info)
            .unwrap();
        assert_eq!(
            second, fresh,
            "segment 0 folds again once a second point arrives"
        );
        assert_eq!(
            running.fold(stroke.id(), &stroke.whole_op(), info).unwrap(),
            0,
            "nothing new, nothing folded"
        );
    }

    #[test]
    fn a_new_stroke_starts_from_an_empty_buffer() {
        let info = ZMapInfo::new(600, 600, 4).unwrap();
        let mut first = scrub_stroke(230.0);
        let mut running = RunningDistance::default();
        first.push(52.0, 0.0);
        first.take_segment().expect("motion arrived");
        running.fold(first.id(), &first.whole_op(), info).unwrap();
        assert_eq!(running.d16(250, 256), 0, "on the first stroke's path");
        let second = scrub_stroke(500.0);
        running.fold(second.id(), &second.whole_op(), info).unwrap();
        assert_eq!(running.d16(250, 256), u64::MAX, "the first stroke is gone");
        assert_eq!(running.d16(500, 256), 0, "the second one is there");
        running.clear();
        assert_eq!(running.d16(500, 256), u64::MAX, "cleared");
    }

    #[test]
    fn running_distance_matches_one_fold_across_tile_seams() {
        // 600 x 530 is 256 + 256 + 88 by 256 + 256 + 18: clipped edge tiles
        // on both axes, and the reach (radius 37.5, so 39 px) is not a
        // multiple of the tile edge.
        let (width, height) = (600u32, 530u32);
        let info = ZMapInfo::new(width, height, 4).unwrap();
        let path: Vec<Point> = [
            // Starts just past the vertical seam: its reach back across it is
            // all that covers the tile on the other side.
            (270, 140),
            (330, 140),
            // Along the top row over the second vertical seam, then down the
            // last column across the horizontal seam.
            (560, 140),
            (560, 300),
            // Back left along row 1, ending just past the horizontal seam, so
            // only its reach up covers the tile above.
            (300, 300),
            (300, 270),
            // Past the corner where four tiles meet, then down the left
            // column across the horizontal seam, off the left edge's reach.
            (230, 230),
            (20, 230),
            (20, 290),
            (20, 500),
            // Along the clipped bottom row to the second corner, and off the
            // right and bottom edges.
            (500, 500),
            (530, 525),
            (620, 560),
        ]
        .into_iter()
        .map(|(x, y)| Point { x, y })
        .collect();
        let op_of = |len: usize| Op::frame_stroke(3, path[..len].to_vec(), 37.5, 0.5);
        let mut running = RunningDistance::default();
        // A press, then ticks of one or two segments.
        for len in [1, 2, 3, 4, 6, 7, 9, 10, 12, 13] {
            running.fold(3, &op_of(len), info).unwrap();
        }
        let whole = op_of(path.len());
        let map = Rect {
            x: 0,
            y: 0,
            width,
            height,
        };
        let mut once = vec![u32::MAX; width as usize * height as usize];
        blend::fold_distance(&whole, info, 0..path.len() - 1, map, &mut once).unwrap();
        // `u64::MAX` for a tile never allocated, `u32::MAX` inside one: both
        // mean no segment reached the pixel.
        let reached = |d16: u64| d16 < u64::from(u32::MAX);
        let mut tiles = HashSet::new();
        for y in 0..height {
            for x in 0..width {
                let expected = u64::from(once[y as usize * width as usize + x as usize]);
                let got = running.d16(x, y);
                assert_eq!(reached(got), reached(expected), "({x}, {y}) reached");
                if reached(expected) {
                    assert_eq!(got, expected, "({x}, {y}) distance");
                    tiles.insert((x / RESIDENT_TILE_SIZE, y / RESIDENT_TILE_SIZE));
                }
            }
        }
        assert_eq!(tiles.len(), 9, "the fixture reaches every tile: {tiles:?}");
    }

    #[test]
    fn reaching_stroke_renders_like_the_whole_path() {
        for mode in [
            BrushMode::Normal,
            BrushMode::Lighten,
            BrushMode::Darken,
            BrushMode::Detail,
        ] {
            for spp in [1usize, 3] {
                assert_ticks_render_like_the_path::<u16>(mode, spp);
                assert_ticks_render_like_the_path::<f32>(mode, spp);
            }
        }
    }

    /// Walks a stroke that starts off a 64 x 48 map, runs along its border and
    /// scrubs back and forth over one line. Every tick's rect, and each of its
    /// two halves as a merged cover would hold them, gets the same samples
    /// from the stroke `op_over` builds as from the whole path so far, both
    /// blended with `blend::apply` over the rect grown by the Detail margin.
    fn assert_ticks_render_like_the_path<S: Blend>(mode: BrushMode, spp: usize) {
        let info = ZMapInfo::new(64, 48, 4).unwrap();
        let waypoints = [
            (2.0, 2.0),
            (62.0, 2.0),
            (62.0, 45.0),
            (2.0, 45.0),
            (2.0, 2.0),
            (2.0, 24.0),
            (60.0, 24.0),
            (2.0, 24.0),
            (60.0, 24.0),
            (2.0, 24.0),
        ];
        let mut stroke = LiveStroke::new(StrokeSource::Frame(1), 6.0, 0.5, mode, 0.8, -8.0, -6.0);
        let (mut changed, mut joined) = (0, 0);
        walk_ticks(&mut stroke, info, &waypoints, |stroke, tick| {
            let whole = op_of(stroke, stroke.path_so_far().to_vec());
            let margin = blend::read_margin(&whole, info).unwrap();
            let half = tick.width / 2;
            let halves = [
                Rect {
                    width: half,
                    ..tick
                },
                Rect {
                    x: tick.x + half,
                    width: tick.width - half,
                    ..tick
                },
            ];
            for rect in [tick].into_iter().chain(halves) {
                if rect.width == 0 {
                    continue;
                }
                let tick_op = stroke.op_over(rect);
                joined += joins(stroke, &path_of(tick_op.clone()));
                let area = blend::grow(rect, margin, info);
                let samples = area.width as usize * area.height as usize * spp;
                let sample =
                    |salt: usize, i: usize| S::narrow(((i * 40_503 + salt * 977) % 65_521) as f32);
                let base: Vec<S> = (0..samples).map(|i| sample(1, i)).collect();
                let src: Vec<S> = (0..samples).map(|i| sample(2, i)).collect();
                let (mut by_path, mut by_tick) = (base.clone(), base.clone());
                blend::apply(&whole, info, area, &mut by_path, area, &src, spp).unwrap();
                blend::apply(&tick_op, info, area, &mut by_tick, area, &src, spp).unwrap();
                for y in rect.y..rect.y + rect.height {
                    for x in rect.x..rect.x + rect.width {
                        for c in 0..spp {
                            let i = ((y - area.y) as usize * area.width as usize
                                + (x - area.x) as usize)
                                * spp
                                + c;
                            assert_eq!(
                                by_tick[i].widen().to_bits(),
                                by_path[i].widen().to_bits(),
                                "{mode:?} spp {spp} rect {rect:?} ({x}, {y}, {c})"
                            );
                            changed += usize::from(by_path[i].widen() != base[i].widen());
                        }
                    }
                }
                fn placed(op: &Op, info: ZMapInfo) -> blend::PlacedStroke<'_> {
                    blend::PlacedStroke {
                        op,
                        source: blend::PlacedSource::Frame(1),
                        footprint: footprint(op, info).unwrap().expect("on the map"),
                    }
                }
                assert_eq!(
                    blend::read_extent(info, &[placed(&tick_op, info)], rect),
                    blend::read_extent(info, &[placed(&whole, info)], rect),
                    "{mode:?} rect {rect:?}: the read extent"
                );
            }
        });
        assert!(changed > 0, "{mode:?}: the stroke acts");
        assert!(joined > 0, "{mode:?}: some rect joined two runs");
    }

    #[test]
    fn detour_keeps_every_leg_clear_of_the_box() {
        let near = [10, 10, 20, 20];
        let outside: Vec<Point> = (-6..=36)
            .step_by(3)
            .flat_map(|y| (-6..=36).step_by(3).map(move |x| Point { x, y }))
            .filter(|p| p.x < 10 || p.x > 20 || p.y < 10 || p.y > 20)
            .collect();
        let mut detours = 0;
        for &from in &outside {
            for &to in &outside {
                let mut route = vec![from];
                route.extend(detour(from, to, near));
                route.push(to);
                assert!(route.len() <= 4, "{from:?} to {to:?}: {route:?}");
                detours += route.len() - 2;
                for leg in route.windows(2) {
                    let clear = leg[0].x.max(leg[1].x) < 10
                        || leg[0].x.min(leg[1].x) > 20
                        || leg[0].y.max(leg[1].y) < 10
                        || leg[0].y.min(leg[1].y) > 20;
                    assert!(clear, "{from:?} to {to:?}: {leg:?} meets the box");
                }
            }
        }
        assert!(detours > 0, "some pairs need a detour");
    }

    #[test]
    fn live_tick_segment_count_is_flat() {
        let info = ZMapInfo::new(2000, 2000, 4).unwrap();
        let radius = 3.0f32;
        let cell = (radius.ceil() as i32 + 1).max(16);
        let far = 2 * cell + 2 * (radius.ceil() as i32 + 1);
        let walk_end = 20 + 8 * 40;
        assert!(walk_end > 35 + far, "the walk ends clear of the wobble");
        let mut counts = Vec::new();
        let mut lengths = Vec::new();
        for n in [50usize, 500, 5000] {
            let mut stroke = LiveStroke::new(
                StrokeSource::Frame(1),
                radius,
                0.4,
                BrushMode::Normal,
                1.0,
                20.0,
                20.0,
            );
            let mut at = (20.0f32, 20.0f32);
            let mut go = |stroke: &mut LiveStroke, to: (f32, f32)| {
                stroke.push(to.0 - at.0, to.1 - at.1);
                at = (at.0 + (to.0 - at.0), at.1 + (to.1 - at.1));
                stroke.take_segment().expect("motion arrived");
            };
            for i in 0..n {
                let t = i as f32;
                let to = (
                    20.0 + 15.0 * (0.37 * t).sin(),
                    20.0 + 15.0 * (0.53 * t).cos(),
                );
                go(&mut stroke, to);
            }
            go(&mut stroke, (20.0, 20.0));
            for step in 1..=40 {
                go(&mut stroke, (20.0 + 8.0 * step as f32, 20.0));
            }
            let path = stroke.path_so_far();
            let op = op_of(&stroke, path[path.len() - 2..].to_vec());
            let region = footprint(&op, info).unwrap().expect("on the map");
            lengths.push(path.len());
            counts.push(path_of(stroke.op_over(region)).len() - 1);
        }
        assert!(
            lengths[0] < lengths[1] && lengths[1] < lengths[2],
            "{lengths:?}"
        );
        assert!(counts.windows(2).all(|w| w[0] == w[1]), "{counts:?}");
        assert!(counts[0] < 12, "{counts:?}");
    }

    #[test]
    fn live_tick_segment_count_ignores_passes_elsewhere() {
        let info = ZMapInfo::new(2000, 2000, 4).unwrap();
        let radius = 3.0f32;
        let (mut counts, mut lengths) = (Vec::new(), Vec::new());
        for passes in [2usize, 20, 200] {
            let mut stroke = LiveStroke::new(
                StrokeSource::Frame(1),
                radius,
                0.4,
                BrushMode::Normal,
                1.0,
                20.0,
                20.0,
            );
            let mut at = (20.0f32, 20.0f32);
            let mut go = |stroke: &mut LiveStroke, to: (f32, f32)| {
                let steps = ((to.0 - at.0).abs().max((to.1 - at.1).abs()) / 8.0).ceil();
                let (dx, dy) = ((to.0 - at.0) / steps, (to.1 - at.1) / steps);
                for _ in 0..steps as usize {
                    stroke.push(dx, dy);
                    stroke.take_segment().expect("motion arrived");
                }
                at = to;
            };
            // The first pass runs along y = 20, the middle ones far below it,
            // the last one back along y = 20.
            go(&mut stroke, (260.0, 20.0));
            if passes > 2 {
                go(&mut stroke, (260.0, 400.0));
                for _ in 0..passes - 2 {
                    go(&mut stroke, (100.0, 400.0));
                    go(&mut stroke, (260.0, 400.0));
                }
                go(&mut stroke, (260.0, 20.0));
            }
            go(&mut stroke, (20.0, 20.0));
            let path = stroke.path_so_far();
            let op = op_of(&stroke, path[path.len() - 2..].to_vec());
            let region = footprint(&op, info).unwrap().expect("on the map");
            let carried = path_of(stroke.op_over(region));
            assert_eq!(joins(&stroke, &carried), 1, "{passes} passes: two runs");
            lengths.push(path.len());
            counts.push(carried.len() - 1);
        }
        assert!(
            lengths[0] < lengths[1] && lengths[1] < lengths[2],
            "{lengths:?}"
        );
        assert!(counts.windows(2).all(|w| w[0] == w[1]), "{counts:?}");
    }

    #[test]
    fn cursor_square_holds_the_mode_tag() {
        let diagonal = std::f32::consts::FRAC_1_SQRT_2;
        // 4: the chip bounds the square; 58: about the crossover; 120: the
        // ring bounds it.
        for radius in [4.0f32, 58.0, 120.0] {
            for softness in [0.0, 0.5] {
                let paths = cursor_paths(radius, softness);
                let half = (radius + 1.0).max(diagonal * radius + 18.0);
                assert_eq!(paths.extent, 2.0 * half, "r {radius} soft {softness}");
                assert_eq!(
                    paths.tag_origin,
                    half + diagonal * radius + CURSOR_TAG_GAP,
                    "r {radius} soft {softness}"
                );
                assert!(
                    paths.tag_origin + CURSOR_TAG_SIDE <= paths.extent,
                    "the chip lies inside the square: r {radius} soft {softness}"
                );
                let core_radius = radius * (1.0 - softness);
                let centred = format!("M {:.2} {:.2}", half - core_radius, half);
                assert!(
                    paths.core.starts_with(&centred),
                    "the core is centred at extent / 2: {} lacks {centred}",
                    paths.core
                );
            }
        }
        assert!(
            cursor_paths(4.0, 0.0).extent > 2.0 * (4.0 + 1.0),
            "chip-bound"
        );
        assert_eq!(cursor_paths(120.0, 0.0).extent, 2.0 * 121.0, "ring-bound");
    }

    #[test]
    fn cursor_core_is_the_whole_edge_for_a_hard_brush() {
        let hard = cursor_paths(10.0, 0.0);
        assert!(hard.ring.is_empty());
        assert_eq!(
            hard.extent,
            2.0 * (std::f32::consts::FRAC_1_SQRT_2 * 10.0 + 18.0)
        );
        assert!(hard.core.contains("A 10.00 10.00"), "{}", hard.core);

        let soft = cursor_paths(10.0, 0.5);
        assert!(soft.core.contains("A 5.00 5.00"), "{}", soft.core);
        assert_eq!(
            soft.ring.matches('M').count(),
            ((std::f32::consts::TAU * 10.0) / (CURSOR_DASH + CURSOR_GAP)).round() as usize
        );
    }
}
