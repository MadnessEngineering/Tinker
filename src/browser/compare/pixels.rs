//! Screenshot work for compare runs, on the writer thread: blacking out masked
//! regions before anything is written, thumbnails for the report, and pixel
//! diffs with the changed regions boxed.
//!
//! Screenshots arrive as PNGs at device pixels (a 500x700 point pane is
//! 1000x1400 on a 2x display). Masks arrive in CSS px from the page; `scale`
//! (PNG width / CSS viewport width) turns them into image pixels.

use std::cmp::Reverse;
use std::io::Cursor;

use image::{DynamicImage, GenericImage, ImageOutputFormat, Rgba, RgbaImage};
use imageproc::drawing::draw_hollow_rect_mut;
use imageproc::rect::Rect;

use super::model::MaskRect;

/// A screenshot with its masks applied, ready to write.
#[derive(Debug, Clone, PartialEq)]
pub struct MaskedImage {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

const MASK_COLOUR: Rgba<u8> = Rgba([24, 24, 24, 255]);

/// Decode `png`, black out each mask (CSS px times `scale`, edges rounded
/// outward, grown by `ceil(scale)` px on every side for rounding, clipped to
/// the image) with opaque rgb(24, 24, 24), and encode it again in its own
/// colour type. No masks: the image is still decoded and re-encoded (so a
/// corrupt PNG is caught here). Masks with no area or a coordinate that isn't
/// finite are skipped. Errors for an undecodable image or a scale that isn't
/// positive and finite.
pub fn mask_png(png: &[u8], masks: &[MaskRect], scale: f64) -> Result<MaskedImage, String> {
    if !(scale.is_finite() && scale > 0.0) {
        return Err(format!("mask scale must be positive and finite, not {scale}"));
    }
    let mut image = decode(png, "the screenshot")?;
    let (width, height) = (image.width(), image.height());
    for area in masks.iter().filter_map(|mask| mask_area(mask, scale, width, height)) {
        for y in area.top..area.bottom {
            for x in area.left..area.right {
                image.put_pixel(x, y, MASK_COLOUR);
            }
        }
    }
    Ok(MaskedImage { png: encode(&image)?, width, height })
}

/// The image pixels a mask covers; `right` and `bottom` exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Area {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

/// None when the mask is nonsense or nothing of it lands on the image.
fn mask_area(mask: &MaskRect, scale: f64, width: u32, height: u32) -> Option<Area> {
    let finite = [mask.x, mask.y, mask.width, mask.height].iter().all(|v| v.is_finite());
    if !finite || mask.width <= 0.0 || mask.height <= 0.0 {
        return None;
    }
    let pad = scale.ceil();
    // The fill writes every pixel inside the area unchecked, so each edge is
    // held to the image here, however far off it (or infinite) it came out.
    let clip = |edge: f64, max: u32| edge.clamp(0.0, f64::from(max)) as u32;
    let area = Area {
        left: clip((mask.x * scale).floor() - pad, width),
        top: clip((mask.y * scale).floor() - pad, height),
        right: clip(((mask.x + mask.width) * scale).ceil() + pad, width),
        bottom: clip(((mask.y + mask.height) * scale).ceil() + pad, height),
    };
    (area.left < area.right && area.top < area.bottom).then_some(area)
}

/// A PNG at most `max_width` wide (aspect kept; smaller images unchanged in
/// size but re-encoded), for the report's grid. A `max_width` of 0 is an error.
pub fn thumbnail(png: &[u8], max_width: u32) -> Result<Vec<u8>, String> {
    if max_width == 0 {
        return Err("a thumbnail needs a width of at least 1 px".to_string());
    }
    let image = decode(png, "the screenshot")?;
    let (width, height) = (image.width(), image.height());
    if width <= max_width {
        return encode(&image);
    }
    let scaled = (u64::from(height) * u64::from(max_width) + u64::from(width) / 2) / u64::from(width);
    let new_height = u32::try_from(scaled).unwrap_or(height).max(1);
    // Area averaging: every source pixel counts, so thin text and rules fade
    // to grey instead of vanishing between samples.
    encode(&image.thumbnail_exact(max_width, new_height))
}

/// How to diff two screenshots.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DiffOptions {
    /// Per-pixel difference (0-1), the mean of |dr|,|dg|,|db| over 255, at or
    /// below which a pixel counts as unchanged.
    pub threshold: f64,
    /// Changed regions with fewer changed pixels than this (after grouping)
    /// aren't boxed (anti-aliasing noise), though their pixels still count.
    pub min_region_px: u32,
    /// Images whose sizes differ by at most this fraction (of the larger) in
    /// each dimension are compared over their common top-left area; more is
    /// not comparable.
    pub max_size_mismatch: f64,
}

impl Default for DiffOptions {
    fn default() -> Self {
        DiffOptions { threshold: 0.1, min_region_px: 16, max_size_mismatch: 0.02 }
    }
}

/// What a diff found.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DiffReport {
    /// False when the sizes differ by more than `max_size_mismatch`; then
    /// `reason` says why and the counts are 0.
    pub comparable: bool,
    pub reason: Option<String>,
    pub changed_px: u64,
    pub total_px: u64,
    /// changed_px / total_px (0 when total_px is 0).
    pub fraction: f64,
    /// Changed regions as (x, y, width, height) in image pixels of the
    /// compared area: changed pixels grouped (dilated by a few px, then
    /// connected components), each box bounding its group's changed pixels,
    /// largest (most changed pixels) first, at most 20.
    pub boxes: Vec<(u32, u32, u32, u32)>,
    /// `b` (all of it) dimmed to 30% and opaque, with changed pixels in red
    /// and each box outlined in yellow just outside it, as PNG. None when
    /// nothing changed or not comparable.
    pub diff_png: Option<Vec<u8>>,
}

const MAX_BOXES: usize = 20;
/// How far changed pixels are dilated before grouping.
const GROW_PX: u32 = 3;
/// Changed pixels at most this far apart (in both x and y) end up in one
/// group: their dilated squares touch.
const LINK_PX: u32 = 2 * GROW_PX + 1;
const CHANGED_COLOUR: [u8; 4] = [255, 0, 0, 255];
const BOX_COLOUR: Rgba<u8> = Rgba([255, 214, 0, 255]);
/// Outlines start this far outside their box, so they never cover a changed
/// pixel.
const BOX_GAP_PX: u32 = 2;
const BOX_LINE_PX: u32 = 2;

/// Diff two PNGs (already masked: masked areas are equal in both, so they
/// never count as changed).
pub fn diff_png(a: &[u8], b: &[u8], opts: &DiffOptions) -> Result<DiffReport, String> {
    let a = decode(a, "screenshot a")?.into_rgba8();
    let mut b = decode(b, "screenshot b")?.into_rgba8();
    if let Some(reason) = size_mismatch(a.dimensions(), b.dimensions(), opts.max_size_mismatch) {
        return Ok(DiffReport { comparable: false, reason: Some(reason), ..DiffReport::default() });
    }
    let total_px = u64::from(a.width().min(b.width())) * u64::from(a.height().min(b.height()));
    let mut report = DiffReport { comparable: true, total_px, ..DiffReport::default() };
    let (changed_px, mut regions) = compare_and_paint(&a, &mut b, opts.threshold);
    drop(a);
    if changed_px == 0 {
        return Ok(report);
    }
    regions.retain(|region| region.count >= u64::from(opts.min_region_px));
    regions.sort_by_key(|region| (Reverse(region.count), region.top, region.left));
    regions.truncate(MAX_BOXES);
    for region in &regions {
        outline(&mut b, region);
    }
    report.changed_px = changed_px;
    report.fraction = changed_px as f64 / total_px as f64;
    report.boxes = regions.iter().map(Region::bounds).collect();
    report.diff_png = Some(encode(&DynamicImage::ImageRgba8(b))?);
    Ok(report)
}

/// Why two sizes can't be compared, if they can't. Measuring against the
/// larger size means at most `max` of either image goes uncompared in each
/// dimension.
fn size_mismatch(a: (u32, u32), b: (u32, u32), max: f64) -> Option<String> {
    if a == b {
        return None;
    }
    let apart = |p: u32, q: u32| f64::from(p.abs_diff(q)) / f64::from(p.max(q));
    if apart(a.0, b.0) <= max && apart(a.1, b.1) <= max {
        return None;
    }
    let percent = (max * 1000.0).round() / 10.0;
    Some(format!("sizes differ by more than {percent}%: {}x{} vs {}x{}", a.0, a.1, b.0, b.1))
}

/// Compares `a` and `b` over their common top-left area, turning `b` into the
/// diff image as it goes (dimmed, changed pixels red), so a full-size changed
/// mask is never needed. Gives the changed pixel count and their groups.
fn compare_and_paint(a: &RgbaImage, b: &mut RgbaImage, threshold: f64) -> (u64, Vec<Region>) {
    let min_changed = min_changed_sum(threshold);
    let width = a.width().min(b.width()) as usize;
    let height = a.height().min(b.height()) as usize;
    let stride_a = a.width() as usize * 4;
    let stride_b = b.width() as usize * 4;
    if stride_a == 0 || stride_b == 0 {
        return (0, Vec::new());
    }
    let mut grouper = Grouper::default();
    let mut changed_px = 0u64;
    let mut rows_a = a.chunks_exact(stride_a).take(height);
    for row_b in b.chunks_exact_mut(stride_b) {
        let Some(row_a) = rows_a.next() else {
            row_b.chunks_exact_mut(4).for_each(dim);
            continue;
        };
        let mut pixels_a = row_a.chunks_exact(4).take(width);
        for (x, pixel_b) in (0u32..).zip(row_b.chunks_exact_mut(4)) {
            match pixels_a.next() {
                Some(pixel_a) if channel_sum(pixel_a, pixel_b) >= min_changed => {
                    paint(pixel_b, CHANGED_COLOUR);
                    changed_px += 1;
                    grouper.changed(x);
                }
                _ => dim(pixel_b),
            }
        }
        grouper.end_row();
    }
    (changed_px, grouper.finish())
}

/// The smallest |dr|+|dg|+|db| that counts as changed. The pixel metric only
/// grows with the sum, so one search up front spares a division per pixel and
/// keeps the doc's exact arithmetic, the boundary included.
fn min_changed_sum(threshold: f64) -> u32 {
    (0..=765u32).find(|&sum| f64::from(sum) / 3.0 / 255.0 > threshold).unwrap_or(u32::MAX)
}

fn channel_sum(a: &[u8], b: &[u8]) -> u32 {
    a.iter().zip(b).take(3).map(|(p, q)| u32::from(p.abs_diff(*q))).sum()
}

fn dim(pixel: &mut [u8]) {
    for channel in pixel.iter_mut().take(3) {
        *channel = ((u16::from(*channel) * 3 + 5) / 10) as u8;
    }
    if let Some(alpha) = pixel.get_mut(3) {
        *alpha = u8::MAX;
    }
}

fn paint(pixel: &mut [u8], colour: [u8; 4]) {
    for (channel, value) in pixel.iter_mut().zip(colour) {
        *channel = value;
    }
}

fn outline(canvas: &mut RgbaImage, region: &Region) {
    let (x, y, width, height) = region.bounds();
    for gap in BOX_GAP_PX..BOX_GAP_PX + BOX_LINE_PX {
        let left = i32::try_from(i64::from(x) - i64::from(gap));
        let top = i32::try_from(i64::from(y) - i64::from(gap));
        let (Ok(left), Ok(top)) = (left, top) else { continue };
        let size = (width.saturating_add(2 * gap), height.saturating_add(2 * gap));
        draw_hollow_rect_mut(canvas, Rect::at(left, top).of_size(size.0, size.1), BOX_COLOUR);
    }
}

/// Changed pixels grouped together: how many, and their bounds (inclusive).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Region {
    count: u64,
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

impl Region {
    fn merge(&mut self, other: &Region) {
        self.count += other.count;
        self.left = self.left.min(other.left);
        self.top = self.top.min(other.top);
        self.right = self.right.max(other.right);
        self.bottom = self.bottom.max(other.bottom);
    }

    /// As (x, y, width, height).
    fn bounds(&self) -> (u32, u32, u32, u32) {
        let width = self.right.saturating_sub(self.left).saturating_add(1);
        let height = self.bottom.saturating_sub(self.top).saturating_add(1);
        (self.left, self.top, width, height)
    }
}

/// A stretch of one row whose changed pixels are each at most `LINK_PX` from
/// the next, so they share a group whatever else happens.
#[derive(Debug, Clone, Copy)]
struct Run {
    left: u32,
    right: u32,
    count: u64,
}

/// A finished run, with its node in the forest.
#[derive(Debug, Clone, Copy)]
struct Span {
    left: u32,
    right: u32,
    node: usize,
}

/// Rows a new run can link back to, plus its own.
const RECENT_ROWS: usize = LINK_PX as usize + 1;

/// Groups changed pixels fed row by row: two share a group when a chain of
/// changed pixels joins them with each step at most `LINK_PX` in x and in y.
/// That is exactly dilating by `GROW_PX` and taking 8-connected components,
/// but it holds only the last `LINK_PX` rows' runs and one node per group
/// start, where a dilated mask plus imageproc's labelling would take
/// hundreds of MB on a 4000x3000 screenshot.
#[derive(Default)]
struct Grouper {
    /// The row being fed.
    row: u32,
    /// The current row's last run, still growing.
    open: Option<Run>,
    /// The current row's finished runs.
    closed: Vec<Run>,
    /// Row `r`'s spans in slot `r % RECENT_ROWS`.
    recent: [Vec<Span>; RECENT_ROWS],
    forest: Forest,
}

impl Grouper {
    /// `x` changed in the current row; called left to right.
    fn changed(&mut self, x: u32) {
        if let Some(run) = self.open.as_mut().filter(|run| x.saturating_sub(run.right) <= LINK_PX) {
            run.right = x;
            run.count += 1;
        } else {
            self.closed.extend(self.open.replace(Run { left: x, right: x, count: 1 }));
        }
    }

    fn end_row(&mut self) {
        self.closed.extend(self.open.take());
        let y = self.row;
        let mut spans = std::mem::take(&mut self.recent[slot(y)]);
        spans.clear();
        // Runs and each recent row's spans are both sorted by x, so a span
        // left behind by one run is out of reach of every later run too.
        let mut starts = [0usize; LINK_PX as usize];
        for run in self.closed.drain(..) {
            let reach = run.right.saturating_add(LINK_PX);
            let mut root = None;
            for (back, start) in (1..=LINK_PX.min(y)).zip(starts.iter_mut()) {
                let above = &self.recent[slot(y - back)];
                while above.get(*start).is_some_and(|span| span.right.saturating_add(LINK_PX) < run.left) {
                    *start += 1;
                }
                for span in above.iter().skip(*start).take_while(|span| span.left <= reach) {
                    root = Some(match root {
                        Some(root) => self.forest.union(root, span.node),
                        None => self.forest.find(span.node),
                    });
                }
            }
            let region = Region { count: run.count, left: run.left, top: y, right: run.right, bottom: y };
            let node = match root {
                Some(root) => self.forest.absorb(root, region),
                None => self.forest.add(region),
            };
            spans.push(Span { left: run.left, right: run.right, node });
        }
        self.recent[slot(y)] = spans;
        self.row += 1;
    }

    fn finish(mut self) -> Vec<Region> {
        if self.open.is_some() || !self.closed.is_empty() {
            self.end_row();
        }
        self.forest.roots()
    }
}

fn slot(row: u32) -> usize {
    row as usize % RECENT_ROWS
}

/// Union-find over groups; each root holds its whole group's region.
#[derive(Default)]
struct Forest {
    parent: Vec<usize>,
    region: Vec<Region>,
}

impl Forest {
    fn add(&mut self, region: Region) -> usize {
        let node = self.parent.len();
        self.parent.push(node);
        self.region.push(region);
        node
    }

    fn find(&mut self, mut node: usize) -> usize {
        while self.parent[node] != node {
            let grandparent = self.parent[self.parent[node]];
            self.parent[node] = grandparent;
            node = grandparent;
        }
        node
    }

    /// The group with fewer changed pixels goes under the other: like union
    /// by size, that keeps every tree's depth logarithmic.
    fn union(&mut self, a: usize, b: usize) -> usize {
        let (a, b) = (self.find(a), self.find(b));
        if a == b {
            return a;
        }
        let (root, child) = if self.region[a].count >= self.region[b].count { (a, b) } else { (b, a) };
        self.parent[child] = root;
        let absorbed = self.region[child];
        self.region[root].merge(&absorbed);
        root
    }

    fn absorb(&mut self, node: usize, region: Region) -> usize {
        let root = self.find(node);
        self.region[root].merge(&region);
        root
    }

    fn roots(&self) -> Vec<Region> {
        self.parent
            .iter()
            .zip(&self.region)
            .enumerate()
            .filter_map(|(node, (&parent, &region))| (parent == node).then_some(region))
            .collect()
    }
}

fn decode(png: &[u8], what: &str) -> Result<DynamicImage, String> {
    image::load_from_memory(png).map_err(|e| format!("couldn't decode {what}: {e}"))
}

fn encode(image: &DynamicImage) -> Result<Vec<u8>, String> {
    let mut png = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut png), ImageOutputFormat::Png)
        .map_err(|e| format!("couldn't encode a PNG: {e}"))?;
    Ok(png)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::HashMap;

    use image::{GrayImage, ImageBuffer, Luma, Rgb, RgbImage};
    use imageproc::distance_transform::Norm;
    use imageproc::morphology::dilate;
    use imageproc::region_labelling::{connected_components, Connectivity};

    const MASKED: [u8; 4] = [24, 24, 24, 255];
    const RED: [u8; 4] = [255, 0, 0, 255];

    fn png(image: DynamicImage) -> Vec<u8> {
        encode(&image).expect("test images encode")
    }

    fn rgb(image: RgbImage) -> Vec<u8> {
        png(DynamicImage::ImageRgb8(image))
    }

    fn grey(width: u32, height: u32, value: u8) -> RgbImage {
        RgbImage::from_pixel(width, height, Rgb([value; 3]))
    }

    fn gradient(width: u32, height: u32) -> Vec<u8> {
        rgb(RgbImage::from_fn(width, height, |x, y| Rgb([(x * 7 % 256) as u8, (y * 11 % 256) as u8, 90])))
    }

    fn fill(image: &mut RgbImage, (x, y, width, height): (u32, u32, u32, u32), colour: [u8; 3]) {
        for py in y..y + height {
            for px in x..x + width {
                image.put_pixel(px, py, Rgb(colour));
            }
        }
    }

    fn pixels(png: &[u8]) -> RgbaImage {
        image::load_from_memory(png).expect("decodes").into_rgba8()
    }

    fn rect(x: f64, y: f64, width: f64, height: f64) -> MaskRect {
        MaskRect { x, y, width, height }
    }

    /// The bounds of the mask-coloured pixels (left, top, right, bottom; right
    /// and bottom exclusive), checking they fill them.
    fn masked_bounds(png: &[u8]) -> Option<(u32, u32, u32, u32)> {
        let image = pixels(png);
        let masked: Vec<(u32, u32)> =
            image.enumerate_pixels().filter(|(_, _, p)| p.0 == MASKED).map(|(x, y, _)| (x, y)).collect();
        let left = masked.iter().map(|p| p.0).min()?;
        let top = masked.iter().map(|p| p.1).min()?;
        let right = masked.iter().map(|p| p.0).max()? + 1;
        let bottom = masked.iter().map(|p| p.1).max()? + 1;
        assert_eq!(masked.len() as u32, (right - left) * (bottom - top), "the masked pixels fill their bounds");
        Some((left, top, right, bottom))
    }

    #[test]
    fn masks_land_at_scale_1_grown_by_a_pixel() {
        let shot = rgb(grey(50, 40, 255));
        let masked = mask_png(&shot, &[rect(5.0, 6.0, 10.0, 8.0)], 1.0).unwrap();
        assert_eq!((masked.width, masked.height), (50, 40));
        assert_eq!(masked_bounds(&masked.png), Some((4, 5, 16, 15)));
    }

    #[test]
    fn masks_land_at_scale_2_grown_by_two_pixels() {
        let shot = rgb(grey(100, 80, 255));
        let masked = mask_png(&shot, &[rect(10.0, 20.0, 5.0, 4.0)], 2.0).unwrap();
        assert_eq!((masked.width, masked.height), (100, 80));
        assert_eq!(masked_bounds(&masked.png), Some((18, 38, 32, 50)));
    }

    #[test]
    fn fractional_masks_cover_every_pixel_they_touch_before_growing() {
        let shot = rgb(grey(40, 30, 255));
        let masked = mask_png(&shot, &[rect(3.3, 2.5, 4.0, 2.0)], 1.5).unwrap();
        assert_eq!(masked_bounds(&masked.png), Some((2, 1, 13, 9)), "4.95..10.95 x 3.75..6.75, then 2 px more");
    }

    #[test]
    fn masks_are_clipped_to_the_image_and_ones_outside_it_change_nothing() {
        let shot = rgb(grey(50, 40, 255));
        let top_left = mask_png(&shot, &[rect(-5.0, -5.0, 10.0, 10.0)], 1.0).unwrap();
        assert_eq!(masked_bounds(&top_left.png), Some((0, 0, 6, 6)));
        let bottom_right = mask_png(&shot, &[rect(45.0, 35.0, 20.0, 20.0)], 1.0).unwrap();
        assert_eq!(masked_bounds(&bottom_right.png), Some((44, 34, 50, 40)));
        let outside = [rect(60.0, 10.0, 5.0, 5.0), rect(10.0, -30.0, 5.0, 5.0), rect(-30.0, -30.0, 10.0, 10.0)];
        for scale in [1.0, 2.0] {
            let masked = mask_png(&shot, &outside, scale).unwrap();
            assert_eq!(pixels(&masked.png), pixels(&shot), "scale {scale}");
        }
    }

    #[test]
    fn nonsense_masks_are_skipped() {
        let shot = gradient(20, 20);
        let nonsense = [
            rect(f64::NAN, 1.0, 2.0, 2.0),
            rect(1.0, 1.0, f64::INFINITY, 2.0),
            rect(1.0, 1.0, 0.0, 5.0),
            rect(1.0, 1.0, 5.0, -3.0),
            rect(f64::MAX, f64::MAX, f64::MAX, f64::MAX),
        ];
        let masked = mask_png(&shot, &nonsense, 1.0).unwrap();
        assert_eq!(pixels(&masked.png), pixels(&shot));
    }

    #[test]
    fn masks_black_out_grayscale_rgb_and_rgba_alike_keeping_the_colour_type() {
        let shots = [
            png(DynamicImage::ImageLuma8(GrayImage::from_pixel(8, 8, Luma([200])))),
            png(DynamicImage::ImageRgb8(RgbImage::from_pixel(8, 8, Rgb([200, 100, 50])))),
            png(DynamicImage::ImageRgba8(RgbaImage::from_pixel(8, 8, Rgba([200, 100, 50, 0])))),
            png(DynamicImage::ImageRgb16(ImageBuffer::from_pixel(8, 8, Rgb([50_000u16, 0, 0])))),
        ];
        for shot in shots {
            let masked = mask_png(&shot, &[rect(1.0, 1.0, 2.0, 2.0)], 1.0).unwrap();
            let colour_type = |png: &[u8]| image::load_from_memory(png).expect("decodes").color();
            assert_eq!(colour_type(&masked.png), colour_type(&shot));
            assert_eq!(masked_bounds(&masked.png), Some((0, 0, 4, 4)), "opaque even where the screenshot wasn't");
            assert_eq!(pixels(&masked.png).get_pixel(5, 5), pixels(&shot).get_pixel(5, 5));
        }
    }

    #[test]
    fn without_masks_the_screenshot_is_still_decoded_and_re_encoded() {
        let shot = gradient(12, 7);
        let masked = mask_png(&shot, &[], 2.0).unwrap();
        assert_eq!((masked.width, masked.height), (12, 7));
        assert_eq!(pixels(&masked.png), pixels(&shot));
    }

    #[test]
    fn a_scale_that_isnt_positive_and_finite_is_an_error() {
        let shot = gradient(4, 4);
        for scale in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(mask_png(&shot, &[], scale).is_err(), "scale {scale}");
        }
    }

    #[test]
    fn an_undecodable_screenshot_is_an_error_everywhere() {
        let shot = gradient(10, 10);
        let truncated = &shot[..shot.len() / 2];
        let empty: &[u8] = &[];
        for bad in [&b"not a png"[..], truncated, empty] {
            assert!(mask_png(bad, &[], 1.0).is_err());
            assert!(thumbnail(bad, 10).is_err());
            assert!(diff_png(bad, &shot, &DiffOptions::default()).unwrap_err().contains("screenshot a"));
            assert!(diff_png(&shot, bad, &DiffOptions::default()).unwrap_err().contains("screenshot b"));
        }
    }

    #[test]
    fn thumbnails_shrink_to_the_width_keeping_the_aspect() {
        let size = |png: &[u8]| pixels(png).dimensions();
        assert_eq!(size(&thumbnail(&gradient(400, 300), 100).unwrap()), (100, 75));
        assert_eq!(size(&thumbnail(&gradient(333, 1000), 100).unwrap()), (100, 300));
        assert_eq!(size(&thumbnail(&gradient(1000, 2), 100).unwrap()), (100, 1), "never less than a pixel tall");
        let solid = thumbnail(&rgb(RgbImage::from_pixel(400, 300, Rgb([10, 200, 30]))), 100).unwrap();
        assert!(pixels(&solid).pixels().all(|p| p.0 == [10, 200, 30, 255]), "colours survive the averaging");
    }

    #[test]
    fn images_already_narrow_enough_keep_their_size_as_thumbnails() {
        let shot = gradient(50, 30);
        assert_eq!(pixels(&thumbnail(&shot, 100).unwrap()), pixels(&shot));
        assert_eq!(pixels(&thumbnail(&shot, 50).unwrap()), pixels(&shot));
    }

    #[test]
    fn a_thumbnail_needs_some_width() {
        assert!(thumbnail(&gradient(10, 10), 0).is_err());
    }

    #[test]
    fn identical_images_change_nothing_and_have_no_diff_image() {
        let shot = gradient(60, 40);
        let report = diff_png(&shot, &shot, &DiffOptions::default()).unwrap();
        assert_eq!(report, DiffReport { comparable: true, total_px: 2400, ..DiffReport::default() });
    }

    #[test]
    fn one_changed_block_is_counted_boxed_and_drawn() {
        let a = grey(60, 40, 200);
        let mut b = a.clone();
        fill(&mut b, (20, 12, 10, 6), [20, 40, 60]);
        let report = diff_png(&rgb(a), &rgb(b), &DiffOptions::default()).unwrap();
        assert!(report.comparable);
        assert_eq!(report.reason, None);
        assert_eq!((report.changed_px, report.total_px), (60, 2400));
        assert_eq!(report.fraction, 60.0 / 2400.0);
        assert_eq!(report.boxes, vec![(20, 12, 10, 6)]);
        let diff = pixels(&report.diff_png.expect("a diff image"));
        assert_eq!(diff.dimensions(), (60, 40));
        assert_eq!(diff.get_pixel(20, 12).0, RED);
        assert_eq!(diff.get_pixel(29, 17).0, RED);
        assert_eq!(diff.get_pixel(5, 5).0, [60, 60, 60, 255], "the rest is b at 30%");
        assert_eq!(diff.get_pixel(18, 10).0, BOX_COLOUR.0, "outlined two pixels out");
        assert_eq!(diff.get_pixel(32, 20).0, BOX_COLOUR.0, "two lines thick");
        assert_eq!(diff.get_pixel(19, 11).0, [60, 60, 60, 255], "leaving a gap around the changes");
    }

    #[test]
    fn noise_at_or_below_the_threshold_is_unchanged() {
        let a = RgbImage::from_fn(40, 30, |x, y| Rgb([100 + (x % 7) as u8, 120, 140 + (y % 5) as u8]));
        let b = RgbImage::from_fn(40, 30, |x, y| {
            let shift = |c: u8| if (x + y) % 2 == 0 { c + 20 } else { c - 20 };
            Rgb(a.get_pixel(x, y).0.map(shift))
        });
        let report = diff_png(&rgb(a), &rgb(b), &DiffOptions::default()).unwrap();
        assert_eq!((report.changed_px, report.total_px), (0, 1200));
        assert_eq!(report.diff_png, None);

        let edge = RgbImage::from_vec(3, 1, vec![51, 51, 51, 52, 51, 51, 0, 0, 0]).unwrap();
        let opts = DiffOptions { threshold: 0.2, min_region_px: 1, ..DiffOptions::default() };
        let report = diff_png(&rgb(grey(3, 1, 0)), &rgb(edge), &opts).unwrap();
        assert_eq!(report.changed_px, 1, "a mean difference of exactly 51/255 is the threshold, so unchanged");
        assert_eq!(report.boxes, vec![(1, 0, 1, 1)]);
    }

    #[test]
    fn small_regions_are_counted_and_drawn_but_not_boxed() {
        let a = grey(80, 60, 200);
        let mut b = a.clone();
        b.put_pixel(2, 2, Rgb([0; 3]));
        fill(&mut b, (70, 2, 3, 3), [0; 3]);
        fill(&mut b, (30, 30, 8, 5), [0; 3]);
        let report = diff_png(&rgb(a.clone()), &rgb(b), &DiffOptions::default()).unwrap();
        assert_eq!(report.changed_px, 1 + 9 + 40);
        assert_eq!(report.boxes, vec![(30, 30, 8, 5)]);

        let mut speck = a.clone();
        speck.put_pixel(40, 40, Rgb([0; 3]));
        let report = diff_png(&rgb(a), &rgb(speck), &DiffOptions::default()).unwrap();
        assert_eq!(report.changed_px, 1);
        assert!(report.boxes.is_empty());
        let diff = pixels(&report.diff_png.expect("changed pixels still get a diff image"));
        assert_eq!(diff.get_pixel(40, 40).0, RED);
    }

    #[test]
    fn changes_close_together_share_a_box_and_distant_ones_dont() {
        let a = grey(100, 40, 200);
        let mut near = a.clone();
        fill(&mut near, (10, 10, 5, 5), [0; 3]);
        fill(&mut near, (14 + LINK_PX, 10, 6, 5), [0; 3]);
        let report = diff_png(&rgb(a.clone()), &rgb(near), &DiffOptions::default()).unwrap();
        assert_eq!(report.boxes, vec![(10, 10, 4 + LINK_PX + 6, 5)]);

        let mut far = a.clone();
        fill(&mut far, (10, 10, 5, 5), [0; 3]);
        fill(&mut far, (15 + LINK_PX, 10, 6, 5), [0; 3]);
        let report = diff_png(&rgb(a), &rgb(far), &DiffOptions::default()).unwrap();
        assert_eq!(report.boxes, vec![(15 + LINK_PX, 10, 6, 5), (10, 10, 5, 5)], "largest first");
    }

    #[test]
    fn at_most_twenty_boxes_are_kept_the_largest() {
        let a = grey(250, 100, 200);
        let mut b = a.clone();
        let mut bars = Vec::new();
        for k in 0..25u32 {
            let bar = ((k % 5) * 50, (k / 5) * 20, 10 + k, 4);
            fill(&mut b, bar, [0; 3]);
            bars.push(bar);
        }
        let report = diff_png(&rgb(a), &rgb(b), &DiffOptions::default()).unwrap();
        assert_eq!(report.changed_px, bars.iter().map(|bar| u64::from(bar.2 * bar.3)).sum::<u64>());
        let largest: Vec<_> = bars.iter().rev().take(20).copied().collect();
        assert_eq!(report.boxes, largest);
    }

    #[test]
    fn sizes_within_the_mismatch_compare_their_common_top_left_area() {
        let a = grey(100, 100, 200);
        let mut b = grey(101, 99, 200);
        fill(&mut b, (100, 0, 1, 99), [100, 150, 250]);
        fill(&mut b, (10, 10, 5, 5), [0; 3]);
        let report = diff_png(&rgb(a), &rgb(b), &DiffOptions::default()).unwrap();
        assert!(report.comparable);
        assert_eq!(report.reason, None);
        assert_eq!((report.changed_px, report.total_px), (25, 100 * 99));
        assert_eq!(report.boxes, vec![(10, 10, 5, 5)]);
        let diff = pixels(&report.diff_png.expect("a diff image"));
        assert_eq!(diff.dimensions(), (101, 99), "the diff image is all of b");
        assert_eq!(diff.get_pixel(100, 50).0, [30, 45, 75, 255], "dimmed but not compared");
    }

    #[test]
    fn sizes_beyond_the_mismatch_are_not_comparable() {
        let report = diff_png(&rgb(grey(100, 100, 9)), &rgb(grey(100, 110, 50)), &DiffOptions::default()).unwrap();
        let reason = report.reason.clone().expect("a reason");
        assert!(reason.contains("100x100") && reason.contains("100x110") && reason.contains("2%"), "{reason}");
        assert_eq!(report, DiffReport { comparable: false, reason: Some(reason), ..DiffReport::default() });

        let comparable = |a: (u32, u32), b: (u32, u32)| {
            let (a, b) = (rgb(grey(a.0, a.1, 9)), rgb(grey(b.0, b.1, 9)));
            diff_png(&a, &b, &DiffOptions::default()).unwrap().comparable
        };
        assert!(comparable((100, 100), (98, 100)), "2% of the larger is still within");
        assert!(comparable((98, 100), (100, 100)));
        assert!(!comparable((100, 100), (97, 100)));
        assert!(!comparable((100, 110), (100, 100)));
    }

    #[test]
    fn grayscale_rgb_and_rgba_screenshots_compare_by_colour() {
        let gray = png(DynamicImage::ImageLuma8(GrayImage::from_pixel(10, 10, Luma([128]))));
        let colour = rgb(grey(10, 10, 128));
        let alpha = png(DynamicImage::ImageRgba8(RgbaImage::from_pixel(10, 10, Rgba([128, 128, 128, 255]))));
        for (a, b) in [(&gray, &colour), (&colour, &alpha), (&alpha, &gray)] {
            let report = diff_png(a, b, &DiffOptions::default()).unwrap();
            assert_eq!((report.changed_px, report.total_px), (0, 100));
        }
        let dark = png(DynamicImage::ImageLuma8(GrayImage::from_pixel(10, 10, Luma([10]))));
        assert_eq!(diff_png(&alpha, &dark, &DiffOptions::default()).unwrap().changed_px, 100);
    }

    fn grouped(mask: &GrayImage) -> Vec<Region> {
        let mut grouper = Grouper::default();
        for y in 0..mask.height() {
            for x in 0..mask.width() {
                if mask.get_pixel(x, y)[0] > 0 {
                    grouper.changed(x);
                }
            }
            grouper.end_row();
        }
        sorted(grouper.finish())
    }

    /// The doc's recipe done literally with imageproc, on a copy with an empty
    /// column added: imageproc 0.23's labelling indexes past its forest on an
    /// image that is one foreground pixel.
    fn dilated_components(mask: &GrayImage) -> Vec<Region> {
        let mut padded = GrayImage::new(mask.width() + 1, mask.height());
        image::imageops::replace(&mut padded, mask, 0, 0);
        let dilated = dilate(&padded, Norm::LInf, GROW_PX as u8);
        let labels = connected_components(&dilated, Connectivity::Eight, Luma([0u8]));
        let mut regions: HashMap<u32, Region> = HashMap::new();
        for (x, y, changed) in mask.enumerate_pixels() {
            if changed[0] > 0 {
                let pixel = Region { count: 1, left: x, top: y, right: x, bottom: y };
                regions.entry(labels.get_pixel(x, y)[0]).and_modify(|r| r.merge(&pixel)).or_insert(pixel);
            }
        }
        sorted(regions.into_values().collect())
    }

    fn sorted(mut regions: Vec<Region>) -> Vec<Region> {
        regions.sort_by_key(|r| (r.top, r.left, r.bottom, r.right, r.count));
        regions
    }

    fn mask_of(width: u32, height: u32, changed: &[(u32, u32)]) -> GrayImage {
        let mut mask = GrayImage::new(width, height);
        for &(x, y) in changed {
            mask.put_pixel(x, y, Luma([255]));
        }
        mask
    }

    #[test]
    fn grouping_matches_dilating_then_taking_connected_components() {
        let link = LINK_PX;
        let shapes = [
            mask_of(30, 30, &[(2, 2), (2 + link, 2 + link)]),
            mask_of(30, 30, &[(2, 2), (3 + link, 2 + link)]),
            mask_of(30, 30, &[(2 + link, 2), (2, 2 + link)]),
            mask_of(40, 12, &[(0, 0), (39, 0), (0, 11), (39, 11)]),
            mask_of(40, 30, &[(2, 2), (30, 2), (2, 9), (30, 9), (5, 16), (12, 16), (19, 16), (26, 16), (30, 16)]),
            mask_of(1, 1, &[(0, 0)]),
            mask_of(5, 5, &[]),
        ];
        for (i, mask) in shapes.iter().enumerate() {
            assert_eq!(grouped(mask), dilated_components(mask), "shape {i}");
        }

        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for trial in 0..80 {
            let (width, height) = (1 + (next() % 70) as u32, 1 + (next() % 45) as u32);
            let percent = [1, 2, 4, 8, 15, 30][trial % 6];
            let mask = GrayImage::from_fn(width, height, |_, _| Luma([if next() % 100 < percent { 255 } else { 0 }]));
            assert_eq!(grouped(&mask), dilated_components(&mask), "trial {trial}: {width}x{height} at {percent}%");
        }
    }
}
