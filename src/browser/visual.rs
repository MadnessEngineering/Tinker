//! Visual testing tools for screenshot capture and comparison

use std::path::{Path, PathBuf};
use std::io::Cursor;
use image::{ImageBuffer, RgbaImage, DynamicImage, ImageFormat};
use imageproc::rect::Rect;
use base64::{Engine as _, engine::general_purpose};
use serde::{Serialize, Deserialize};
use tracing::{debug, error, info};
use anyhow::Result;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ScreenshotOptions {
    /// File format for the screenshot
    pub format: ScreenshotFormat,
    /// Quality for JPEG format (1-100)
    pub quality: Option<u8>,
    /// Capture area (None for full page)
    pub area: Option<CaptureArea>,
    /// Include browser chrome in screenshot
    pub include_chrome: bool,
    /// Scale factor for high-DPI displays
    pub scale_factor: Option<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ScreenshotFormat {
    #[serde(alias = "png")]
    PNG,
    #[serde(alias = "jpeg", alias = "jpg")]
    JPEG,
    #[serde(alias = "webp")]
    WebP,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureArea {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScreenshotResult {
    /// Base64 encoded image data
    pub data: String,
    /// Image dimensions
    pub width: u32,
    pub height: u32,
    /// Format used
    pub format: ScreenshotFormat,
    /// File size in bytes
    pub size: usize,
    /// Timestamp when screenshot was taken
    pub timestamp: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VisualComparisonResult {
    /// Percentage difference (0.0 = identical, 1.0 = completely different)
    pub difference_percentage: f64,
    /// Number of differing pixels
    pub differing_pixels: u32,
    /// Total pixels compared
    pub total_pixels: u32,
    /// Areas where differences were found
    pub difference_areas: Vec<CaptureArea>,
    /// Base64 encoded diff image (optional)
    pub diff_image: Option<String>,
}

impl Default for ScreenshotOptions {
    fn default() -> Self {
        Self {
            format: ScreenshotFormat::PNG,
            quality: Some(90),
            area: None,
            include_chrome: false,
            scale_factor: None,
        }
    }
}

pub struct VisualTester {
    screenshot_dir: String,
}

impl VisualTester {
    pub fn new(screenshot_dir: String) -> Self {
        // Create screenshot directory if it doesn't exist
        if let Err(e) = std::fs::create_dir_all(&screenshot_dir) {
            error!("Failed to create screenshot directory {}: {}", screenshot_dir, e);
        }
        
        Self { screenshot_dir }
    }

    /// Capture screenshot from raw image data
    pub fn capture_from_data(&self, image_data: &[u8], width: u32, height: u32, options: ScreenshotOptions) -> Result<ScreenshotResult> {
        debug!("Capturing screenshot from raw data: {}x{}", width, height);
        
        // Create image from raw RGBA data
        let img_buffer = ImageBuffer::from_raw(width, height, image_data.to_vec())
            .ok_or_else(|| anyhow::anyhow!("Failed to create image buffer from raw data"))?;

        let final_img = Self::crop_and_scale(DynamicImage::ImageRgba8(img_buffer), &options);

        // Encode to specified format
        let mut buffer = Vec::new();
        let format = match options.format {
            ScreenshotFormat::PNG => {
                final_img.write_to(&mut Cursor::new(&mut buffer), ImageFormat::Png)?;
                ImageFormat::Png
            },
            ScreenshotFormat::JPEG => {
                // Convert RGBA to RGB for JPEG
                let rgb_img = DynamicImage::ImageRgb8(final_img.to_rgb8());
                rgb_img.write_to(&mut Cursor::new(&mut buffer), ImageFormat::Jpeg)?;
                ImageFormat::Jpeg
            },
            ScreenshotFormat::WebP => {
                // Note: WebP support may require additional features
                final_img.write_to(&mut Cursor::new(&mut buffer), ImageFormat::WebP)?;
                ImageFormat::WebP
            },
        };

        // Encode to base64
        let base64_data = general_purpose::STANDARD.encode(&buffer);
        
        let result = ScreenshotResult {
            data: base64_data,
            width: final_img.width(),
            height: final_img.height(),
            format: options.format,
            size: buffer.len(),
            timestamp: chrono::Utc::now(),
        };

        info!("Screenshot captured: {}x{} {} ({} bytes)", 
              result.width, result.height, 
              format!("{:?}", result.format).to_lowercase(), 
              result.size);

        Ok(result)
    }

    /// `dynamic_img` cut to the options' area, then resized by their scale
    /// factor, as a capture takes it.
    pub fn crop_and_scale(dynamic_img: DynamicImage, options: &ScreenshotOptions) -> DynamicImage {
        // Apply capture area if specified
        let final_img = if let Some(area) = &options.area {
            debug!("Cropping to area: {}x{} at ({}, {})", area.width, area.height, area.x, area.y);
            dynamic_img.crop_imm(area.x, area.y, area.width, area.height)
        } else {
            dynamic_img
        };

        // Apply scale factor if specified
        if let Some(scale) = options.scale_factor {
            if scale != 1.0 {
                let new_width = (final_img.width() as f32 * scale) as u32;
                let new_height = (final_img.height() as f32 * scale) as u32;
                debug!("Scaling image by {}: {}x{} -> {}x{}", scale, final_img.width(), final_img.height(), new_width, new_height);
                final_img.resize(new_width, new_height, image::imageops::FilterType::Lanczos3)
            } else {
                final_img
            }
        } else {
            final_img
        }
    }

    /// Save screenshot to file
    pub fn save_screenshot(&self, screenshot: &ScreenshotResult, filename: &str) -> Result<String> {
        self.save_encoded(&screenshot.data, &screenshot.format, filename)
    }

    /// Write `data`, a base64 image in `format`, as `filename` (the format's
    /// extension added when missing) in the screenshot directory; answers the
    /// path written.
    pub fn save_encoded(&self, data: &str, format: &ScreenshotFormat, filename: &str) -> Result<String> {
        let extension = match format {
            ScreenshotFormat::PNG => "png",
            ScreenshotFormat::JPEG => "jpg",
            ScreenshotFormat::WebP => "webp",
        };
        
        let full_filename = if filename.ends_with(&format!(".{}", extension)) {
            filename.to_string()
        } else {
            format!("{}.{}", filename, extension)
        };
        
        let file_path = Path::new(&self.screenshot_dir).join(&full_filename);
        
        // Decode base64 and save
        let image_data = general_purpose::STANDARD.decode(data)?;
        std::fs::write(&file_path, image_data)?;
        
        let path_str = file_path.to_string_lossy().to_string();
        info!("Screenshot saved to: {}", path_str);
        Ok(path_str)
    }

    /// Compare two screenshots and return difference analysis
    pub fn compare_screenshots(&self, img1: &ScreenshotResult, img2: &ScreenshotResult, tolerance: f64) -> Result<VisualComparisonResult> {
        debug!("Comparing screenshots: {}x{} vs {}x{}", img1.width, img1.height, img2.width, img2.height);
        
        // Decode base64 images
        let data1 = general_purpose::STANDARD.decode(&img1.data)?;
        let data2 = general_purpose::STANDARD.decode(&img2.data)?;
        
        // Load images
        let image1 = image::load_from_memory(&data1)?;
        let image2 = image::load_from_memory(&data2)?;

        self.compare_images(&image1.into_rgba8(), &image2.into_rgba8(), tolerance)
    }

    /// `compare_screenshots` for images already decoded. The diff image is
    /// `rgba1` dimmed, with the pixels that changed in red.
    pub fn compare_images(&self, rgba1: &RgbaImage, rgba2: &RgbaImage, tolerance: f64) -> Result<VisualComparisonResult> {
        // Ensure images are same size
        if rgba1.dimensions() != rgba2.dimensions() {
            return Err(anyhow::anyhow!("Images have different dimensions: {:?} vs {:?}", 
                                     rgba1.dimensions(), rgba2.dimensions()));
        }

        let (width, height) = rgba1.dimensions();
        let total_pixels = (width * height) as u32;

        let mut differing_pixels = 0u32;
        let mut difference_areas = Vec::new();
        let mut diff_image = RgbaImage::new(width, height);
        
        // Compare pixel by pixel
        for y in 0..height {
            for x in 0..width {
                let pixel1 = rgba1.get_pixel(x, y);
                let pixel2 = rgba2.get_pixel(x, y);
                
                // Calculate pixel difference
                let diff = pixel_difference(pixel1, pixel2);
                
                if diff > tolerance {
                    differing_pixels += 1;
                    // Mark difference in red
                    diff_image.put_pixel(x, y, image::Rgba([255, 0, 0, 255]));
                } else {
                    // Keep original pixel but dimmed
                    let orig = rgba1.get_pixel(x, y);
                    diff_image.put_pixel(x, y, image::Rgba([
                        orig[0] / 2,
                        orig[1] / 2, 
                        orig[2] / 2,
                        orig[3]
                    ]));
                }
            }
        }
        
        let difference_percentage = (differing_pixels as f64) / (total_pixels as f64);
        
        // Generate diff image as base64
        let diff_image_data = if differing_pixels > 0 {
            let mut buffer = Vec::new();
            DynamicImage::ImageRgba8(diff_image)
                .write_to(&mut Cursor::new(&mut buffer), ImageFormat::Png)?;
            Some(general_purpose::STANDARD.encode(&buffer))
        } else {
            None
        };
        
        let result = VisualComparisonResult {
            difference_percentage,
            differing_pixels,
            total_pixels,
            difference_areas,
            diff_image: diff_image_data,
        };
        
        info!("Visual comparison complete: {:.2}% different ({}/{} pixels)", 
              difference_percentage * 100.0, differing_pixels, total_pixels);
        
        Ok(result)
    }

    /// Create a baseline screenshot for future comparisons
    pub fn create_baseline(&self, screenshot: &ScreenshotResult, test_name: &str) -> Result<String> {
        let filename = format!("baseline_{}", test_name);
        self.save_screenshot(screenshot, &filename)
    }

    /// Load a baseline screenshot for comparison
    pub fn load_baseline(&self, test_name: &str) -> Result<ScreenshotResult> {
        let image_data = std::fs::read(self.baseline_path(test_name))?;
        let base64_data = general_purpose::STANDARD.encode(&image_data);

        // Read from the header: comparing decodes the image anyway, and a
        // second decode here costs as much again.
        let (width, height) = image::io::Reader::new(Cursor::new(&image_data))
            .with_guessed_format()?
            .into_dimensions()?;

        Ok(ScreenshotResult {
            data: base64_data,
            width,
            height,
            format: ScreenshotFormat::PNG,
            size: image_data.len(),
            timestamp: chrono::Utc::now(),
        })
    }

    /// A baseline's pixels, for `compare_images`.
    pub fn load_baseline_pixels(&self, test_name: &str) -> Result<RgbaImage> {
        let image_data = std::fs::read(self.baseline_path(test_name))?;
        Ok(image::load_from_memory(&image_data)?.into_rgba8())
    }

    fn baseline_path(&self, test_name: &str) -> PathBuf {
        Path::new(&self.screenshot_dir).join(format!("baseline_{}.png", test_name))
    }
}

/// Calculate the difference between two pixels
fn pixel_difference(pixel1: &image::Rgba<u8>, pixel2: &image::Rgba<u8>) -> f64 {
    let r_diff = (pixel1[0] as f64 - pixel2[0] as f64).abs();
    let g_diff = (pixel1[1] as f64 - pixel2[1] as f64).abs();
    let b_diff = (pixel1[2] as f64 - pixel2[2] as f64).abs();
    let a_diff = (pixel1[3] as f64 - pixel2[3] as f64).abs();
    
    // Calculate normalized Euclidean distance
    ((r_diff * r_diff + g_diff * g_diff + b_diff * b_diff + a_diff * a_diff).sqrt()) / (255.0 * 2.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pixel_difference() {
        let black = image::Rgba([0, 0, 0, 255]);
        let white = image::Rgba([255, 255, 255, 255]);
        let red = image::Rgba([255, 0, 0, 255]);
        
        // Same pixels should have no difference
        assert_eq!(pixel_difference(&black, &black), 0.0);
        
        // Different pixels should have measurable difference
        assert!(pixel_difference(&black, &white) > 0.5);
        assert!(pixel_difference(&black, &red) > 0.0);
    }

    #[test]
    fn test_screenshot_options_default() {
        let options = ScreenshotOptions::default();
        assert!(matches!(options.format, ScreenshotFormat::PNG));
        assert_eq!(options.quality, Some(90));
        assert!(options.area.is_none());
        assert!(!options.include_chrome);
    }

    fn temp_tester(name: &str) -> (VisualTester, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("tinker-visual-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        (VisualTester::new(dir.to_string_lossy().to_string()), dir)
    }

    /// An 8x4 white image with its first `changed` pixels red.
    fn pixels(changed: u32) -> RgbaImage {
        let mut image = RgbaImage::from_pixel(8, 4, image::Rgba([255, 255, 255, 255]));
        for x in 0..changed {
            image.put_pixel(x, 0, image::Rgba([255, 0, 0, 255]));
        }
        image
    }

    fn screenshot(tester: &VisualTester, image: &RgbaImage) -> ScreenshotResult {
        tester.capture_from_data(image.as_raw(), image.width(), image.height(), ScreenshotOptions::default()).unwrap()
    }

    #[test]
    fn a_baseline_loads_with_its_size_and_its_pixels() {
        let (tester, dir) = temp_tester("baseline");
        let shot = screenshot(&tester, &pixels(2));
        tester.create_baseline(&shot, "home").unwrap();

        let loaded = tester.load_baseline("home").unwrap();
        assert_eq!((loaded.width, loaded.height), (8, 4));
        assert_eq!(loaded.data, shot.data, "the file as it was written");
        assert_eq!(tester.load_baseline_pixels("home").unwrap(), pixels(2));
        assert!(tester.load_baseline_pixels("never-made").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `tinker ctl diff` compares screenshots and a visual test compares the
    /// pixels it captured: both count, and draw, the same change.
    #[test]
    fn comparing_screenshots_is_comparing_their_pixels() {
        let (tester, dir) = temp_tester("compare");
        let (before, after) = (pixels(0), pixels(3));
        let by_screenshots = tester
            .compare_screenshots(&screenshot(&tester, &before), &screenshot(&tester, &after), 0.1)
            .unwrap();
        let by_pixels = tester.compare_images(&before, &after, 0.1).unwrap();
        assert_eq!((by_pixels.differing_pixels, by_pixels.total_pixels), (3, 32));
        assert_eq!((by_screenshots.differing_pixels, by_screenshots.total_pixels), (3, 32));
        assert_eq!(by_pixels.diff_image, by_screenshots.diff_image);

        let err = tester.compare_images(&before, &RgbaImage::new(4, 4), 0.1).unwrap_err();
        assert!(err.to_string().contains("different dimensions"), "{}", err);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_capture_is_cut_to_its_area_then_scaled() {
        let area = CaptureArea { x: 2, y: 0, width: 4, height: 2 };
        let cut_only = ScreenshotOptions { area: Some(area.clone()), ..ScreenshotOptions::default() };
        let cut = VisualTester::crop_and_scale(DynamicImage::ImageRgba8(pixels(3)), &cut_only).into_rgba8();
        assert_eq!(cut.dimensions(), (4, 2));
        assert_eq!(cut.get_pixel(0, 0), &image::Rgba([255, 0, 0, 255]), "the original's third pixel");
        assert_eq!(cut.get_pixel(1, 0), &image::Rgba([255, 255, 255, 255]));

        let halved = ScreenshotOptions { area: Some(area), scale_factor: Some(0.5), ..ScreenshotOptions::default() };
        let shaped = VisualTester::crop_and_scale(DynamicImage::ImageRgba8(pixels(3)), &halved);
        assert_eq!((shaped.width(), shaped.height()), (2, 1));
        let (tester, dir) = temp_tester("shape");
        let shot = tester.capture_from_data(pixels(3).as_raw(), 8, 4, halved).unwrap();
        assert_eq!((shot.width, shot.height), (2, 1), "a screenshot is shaped the same way");
        let _ = std::fs::remove_dir_all(&dir);
    }
}