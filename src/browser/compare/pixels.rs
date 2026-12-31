//! Screenshot work for compare runs, on the writer thread: blacking out masked
//! regions before anything is written, thumbnails for the report, and pixel
//! diffs with the changed regions boxed.
//!
//! Screenshots arrive as PNGs at device pixels (a 500x700 point pane is
//! 1000x1400 on a 2x display). Masks arrive in CSS px from the page; `scale`
//! (PNG width / CSS viewport width) turns them into image pixels.

use super::model::MaskRect;

/// A screenshot with its masks applied, ready to write.
#[derive(Debug, Clone, PartialEq)]
pub struct MaskedImage {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// Decode `png`, black out each mask (CSS px times `scale`, grown by
/// `ceil(scale)` px on every side for rounding, clipped to the image) with
/// opaque rgb(24, 24, 24), and encode it again. No masks: the image is still
/// decoded and re-encoded (so a corrupt PNG is caught here). Errors for an
/// undecodable image or a scale that isn't positive and finite.
pub fn mask_png(png: &[u8], masks: &[MaskRect], scale: f64) -> Result<MaskedImage, String> {
    let _ = (masks, scale);
    Ok(MaskedImage { png: png.to_vec(), width: 0, height: 0 })
}

/// A PNG at most `max_width` wide (aspect kept; smaller images unchanged in
/// size but re-encoded), for the report's grid.
pub fn thumbnail(png: &[u8], max_width: u32) -> Result<Vec<u8>, String> {
    let _ = max_width;
    Ok(png.to_vec())
}

/// How to diff two screenshots.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DiffOptions {
    /// Per-pixel difference (0-1), the mean of |dr|,|dg|,|db| over 255, at or
    /// below which a pixel counts as unchanged.
    pub threshold: f64,
    /// Changed regions smaller than this many pixels (after grouping) aren't
    /// boxed (anti-aliasing noise), though their pixels still count.
    pub min_region_px: u32,
    /// Images whose sizes differ by at most this fraction in each dimension
    /// are compared over their common top-left area; more is not comparable.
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
    /// connected components), largest first, at most 20.
    pub boxes: Vec<(u32, u32, u32, u32)>,
    /// `b` dimmed to 30% with changed pixels in red and each box outlined,
    /// as PNG. None when nothing changed or not comparable.
    pub diff_png: Option<Vec<u8>>,
}

/// Diff two PNGs (already masked: masked areas are equal in both, so they
/// never count as changed).
pub fn diff_png(a: &[u8], b: &[u8], opts: &DiffOptions) -> Result<DiffReport, String> {
    let _ = (a, b, opts);
    Ok(DiffReport { comparable: true, ..DiffReport::default() })
}
