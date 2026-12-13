//! Multi-threaded image and EXIF reader.
//!
//! Full-size images keep their raw pixel orientation and are rotated on the GPU
//! with a UV matrix. Thumbnails are oriented on the CPU so egui can draw them
//! directly.

use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use image::codecs::gif::GifDecoder;
use image::codecs::webp::WebPDecoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, ImageDecoder as _};
use image::{DynamicImage, RgbaImage};

const THUMBNAIL_MAX_EDGE: u32 = 128;
/// Animated files are decoded into full canvas frames. These caps keep a
/// pathological GIF from exhausting memory; normal photos are far below them.
/// The byte cap is also applied to the header canvas dimensions before any
/// frame allocation happens (see `canvas_exceeds_budget`).
const MAX_ANIMATION_FRAMES: usize = 600;
pub(crate) const MAX_ANIMATION_BYTES: usize = 256 * 1024 * 1024;
/// Per-decode allocation ceiling enforced by `decode_rgba` (and used as
/// the startup preview's skip threshold).
pub(crate) const MAX_DECODE_ALLOC_BYTES: u64 = 512 * 1024 * 1024;

pub const SUPPORTED_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "jfif", "png", "webp", "tif", "tiff", "bmp", "gif",
];

pub fn is_supported(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| {
            SUPPORTED_EXTENSIONS
                .iter()
                .any(|supported| extension.eq_ignore_ascii_case(supported))
        })
        .unwrap_or(false)
}

#[derive(Debug)]
pub struct FullImage {
    pub path: PathBuf,
    pub rgba: Vec<u8>,
    /// Dimensions of the decoded texture after any GPU-limit downscale.
    pub width: u32,
    pub height: u32,
    /// EXIF orientation, 1..=8.
    pub orientation: u8,
}

impl FullImage {
    /// Dimensions after applying EXIF orientation (before view rotation).
    pub fn display_size(&self) -> (u32, u32) {
        if self.orientation >= 5 {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        }
    }

    /// UV matrix rows and offset for the photo shader.
    pub fn uv_transform(&self) -> ([f32; 2], [f32; 2], [f32; 2]) {
        match self.orientation {
            2 => ([-1.0, 0.0], [0.0, 1.0], [1.0, 0.0]),
            3 => ([-1.0, 0.0], [0.0, -1.0], [1.0, 1.0]),
            4 => ([1.0, 0.0], [0.0, -1.0], [0.0, 1.0]),
            5 => ([0.0, 1.0], [1.0, 0.0], [0.0, 0.0]),
            6 => ([0.0, 1.0], [-1.0, 0.0], [0.0, 1.0]),
            7 => ([0.0, -1.0], [-1.0, 0.0], [1.0, 1.0]),
            8 => ([0.0, -1.0], [1.0, 0.0], [1.0, 0.0]),
            _ => ([1.0, 0.0], [0.0, 1.0], [0.0, 0.0]),
        }
    }
}

#[derive(Debug)]
pub struct Thumbnail {
    pub path: PathBuf,
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// One fully composed frame of an animated GIF or WebP file.
#[derive(Debug)]
pub struct AnimationFrame {
    pub rgba: Vec<u8>,
    pub delay: Duration,
}

/// All frames of an animated file, already scaled for the GPU texture limit.
#[derive(Debug)]
pub struct Animation {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub frames: Vec<AnimationFrame>,
    /// Total plays: `None` loops forever, `Some(n)` plays `n` times in
    /// total (the file's own loop count) and then holds the last frame.
    pub loop_count: Option<u32>,
}

/// Whether the extension can contain an animation. Static GIF/WebP files also
/// match; they decode to a single frame and are treated as still images.
pub fn supports_animation(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| {
            extension.eq_ignore_ascii_case("gif") || extension.eq_ignore_ascii_case("webp")
        })
        .unwrap_or(false)
}

/// GIF delays are stored in centiseconds. Browsers treat very short delays as
/// 100 ms to avoid a slideshow of indistinguishable frames; do the same here.
pub fn animation_delay(delay: Duration) -> Duration {
    if delay < Duration::from_millis(20) {
        Duration::from_millis(100)
    } else {
        delay
    }
}

/// Bytes in one raw RGBA8888 canvas frame, or `None` if the dimensions
/// overflow.
fn raw_frame_bytes(width: u32, height: u32) -> Option<u64> {
    (width as u64).checked_mul(height as u64)?.checked_mul(4)
}

/// Whether one raw canvas frame would exceed the animation byte budget.
/// Checked from the header dimensions alone, before any allocation: both
/// decoders allocate full-canvas frames sized by the file header, and a
/// crafted header can claim a multi-gigabyte canvas in a few bytes. An
/// allocation failure there would abort the process, which the loader's
/// `catch_unwind` cannot recover from.
fn canvas_exceeds_budget(width: u32, height: u32) -> bool {
    raw_frame_bytes(width, height).is_none_or(|bytes| bytes > MAX_ANIMATION_BYTES as u64)
}

/// Decode every frame of an animated GIF or WebP. The caller decides whether
/// the frame count is worth playing; a single-frame result means the file is
/// static.
pub fn decode_animation(
    path: &Path,
    max_texture_dim: u32,
    cancelled: &dyn Fn() -> bool,
) -> Result<Animation> {
    let format = image::ImageFormat::from_path(path)
        .with_context(|| format!("could not identify the format of {}", path.display()))?;
    let limit = max_texture_dim.max(1);
    let (frames, loop_count) = match format {
        image::ImageFormat::Gif => {
            let file =
                File::open(path).with_context(|| format!("could not open {}", path.display()))?;
            let mut decoder = GifDecoder::new(BufReader::new(file))?;
            let (width, height) = decoder.dimensions();
            if canvas_exceeds_budget(width, height) {
                bail!("animation canvas {width}x{height} is too large to decode safely");
            }
            // Bound the per-frame allocation the GIF iterator makes from
            // the header dimensions; `GifDecoder::new` defaults to no
            // limits, trusting the file completely.
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(width);
            limits.max_image_height = Some(height);
            limits.max_alloc = Some(MAX_ANIMATION_BYTES as u64);
            decoder.set_limits(limits)?;
            let loop_count = loop_count_of(decoder.loop_count());
            (
                collect_animation_frames(decoder.into_frames(), limit, cancelled)?,
                loop_count,
            )
        }
        image::ImageFormat::WebP => {
            let file =
                File::open(path).with_context(|| format!("could not open {}", path.display()))?;
            let decoder = WebPDecoder::new(BufReader::new(file))?;
            let (width, height) = decoder.dimensions();
            if canvas_exceeds_budget(width, height) {
                bail!("animation canvas {width}x{height} is too large to decode safely");
            }
            let loop_count = loop_count_of(decoder.loop_count());
            (
                collect_animation_frames(decoder.into_frames(), limit, cancelled)?,
                loop_count,
            )
        }
        _ => bail!("animated playback is only supported for GIF and WebP files"),
    };

    let (width, height) = frames
        .first()
        .map(|frame| (frame.width, frame.height))
        .context("animation has no frames")?;
    Ok(Animation {
        path: path.to_path_buf(),
        width,
        height,
        frames: frames.into_iter().map(|frame| frame.frame).collect(),
        loop_count,
    })
}

/// Normalize a decoder's loop count: `None` means loop forever.
fn loop_count_of(count: image::metadata::LoopCount) -> Option<u32> {
    match count {
        image::metadata::LoopCount::Infinite => None,
        image::metadata::LoopCount::Finite(times) => Some(times.get()),
    }
}

struct SizedFrame {
    width: u32,
    height: u32,
    frame: AnimationFrame,
}

fn collect_animation_frames<I>(
    frames: I,
    limit: u32,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<SizedFrame>>
where
    I: Iterator<Item = image::ImageResult<image::Frame>>,
{
    collect_animation_frames_with_caps(
        frames,
        limit,
        MAX_ANIMATION_BYTES,
        MAX_ANIMATION_BYTES,
        cancelled,
    )
}

fn collect_animation_frames_with_caps<I>(
    frames: I,
    limit: u32,
    max_total_bytes: usize,
    max_frame_bytes: usize,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<SizedFrame>>
where
    I: Iterator<Item = image::ImageResult<image::Frame>>,
{
    let mut collected: Vec<SizedFrame> = Vec::new();
    let mut total_bytes = 0usize;
    let mut raw_dimensions: Option<(u32, u32)> = None;
    let mut target_dimensions: Option<(u32, u32)> = None;

    for frame in frames {
        // Cooperative cancellation between frames: navigating away or
        // shutting down frees the worker instead of decoding all 600
        // frames nobody is waiting for any more.
        if cancelled() {
            bail!("decode cancelled");
        }
        let frame = frame.context("could not decode an animation frame")?;
        let delay = animation_delay(frame.delay().into());
        let rgba = frame.into_buffer();
        // Reject before the resize stage duplicates this buffer.
        if rgba.len() > max_frame_bytes {
            bail!(
                "animation frame is too large to play ({} bytes)",
                rgba.len()
            );
        }
        let raw = (rgba.width(), rgba.height());

        if let Some(expected) = raw_dimensions {
            if raw != expected {
                bail!(
                    "animation frames have inconsistent dimensions ({}x{} and {}x{})",
                    expected.0,
                    expected.1,
                    raw.0,
                    raw.1
                );
            }
        } else {
            raw_dimensions = Some(raw);
            target_dimensions = Some(fit_dimensions(raw.0, raw.1, limit));
        }

        let target = target_dimensions.expect("dimensions are set with the first frame");
        let rgba = if raw == target {
            rgba
        } else {
            image::imageops::resize(&rgba, target.0, target.1, FilterType::Lanczos3)
        };

        total_bytes = total_bytes
            .checked_add(rgba.len())
            .context("animation is too large to decode")?;
        if collected.len() >= MAX_ANIMATION_FRAMES || total_bytes > max_total_bytes {
            bail!(
                "animation is too large to play ({} frames, {} MiB)",
                collected.len() + 1,
                total_bytes / (1024 * 1024)
            );
        }
        collected.push(SizedFrame {
            width: target.0,
            height: target.1,
            frame: AnimationFrame {
                rgba: rgba.into_raw(),
                delay,
            },
        });
    }

    Ok(collected)
}

/// Resize every frame to the exact dimensions of an existing GPU texture.
/// If a frame buffer does not match the animation dimensions (a producer
/// invariant violation), the animation is returned unresized rather than
/// panicking on the UI thread.
pub fn resize_animation(mut animation: Animation, width: u32, height: u32) -> Animation {
    if animation.width == width && animation.height == height {
        return animation;
    }
    // Validate every frame length up front (cheap, no clones) so the
    // resize below can move frames instead of cloning each buffer into a
    // second full copy — and can still bail out with the animation intact
    // on a producer-invariant violation.
    let expected = (animation.width as usize)
        .checked_mul(animation.height as usize)
        .and_then(|pixels| pixels.checked_mul(4));
    let mismatch = expected.is_none_or(|expected| {
        animation
            .frames
            .iter()
            .any(|frame| frame.rgba.len() != expected)
    });
    if mismatch {
        log::warn!("animation frame buffer does not match its dimensions; keeping original size");
        return animation;
    }
    let frames = std::mem::take(&mut animation.frames);
    let mut resized = Vec::with_capacity(frames.len());
    for frame in frames {
        let image = RgbaImage::from_raw(animation.width, animation.height, frame.rgba)
            .expect("frame length validated above");
        resized.push(AnimationFrame {
            rgba: image::imageops::resize(&image, width, height, FilterType::Lanczos3).into_raw(),
            delay: frame.delay,
        });
    }
    animation.frames = resized;
    animation.width = width;
    animation.height = height;
    animation
}

fn fit_dimensions(width: u32, height: u32, limit: u32) -> (u32, u32) {
    if width <= limit && height <= limit {
        return (width, height);
    }
    let scale = (limit as f32 / width.max(height) as f32).min(1.0);
    (
        ((width as f32 * scale).round() as u32).max(1),
        ((height as f32 * scale).round() as u32).max(1),
    )
}

pub fn decode_full(
    path: &Path,
    max_texture_dim: u32,
    cancelled: &dyn Fn() -> bool,
) -> Result<FullImage> {
    let mut rgba = decode_rgba(path)?;
    if cancelled() {
        bail!("decode cancelled");
    }
    let orientation = orientation_or_default(path);

    let limit = max_texture_dim.max(1);
    if rgba.width() > limit || rgba.height() > limit {
        if cancelled() {
            bail!("decode cancelled");
        }
        let (width, height) = fit_dimensions(rgba.width(), rgba.height(), limit);
        log::info!(
            "downscaling {} from {}x{} to {}x{} for the GPU texture limit",
            path.display(),
            rgba.width(),
            rgba.height(),
            width,
            height
        );
        rgba = image::imageops::resize(&rgba, width, height, FilterType::Lanczos3);
    }

    Ok(FullImage {
        path: path.to_path_buf(),
        width: rgba.width(),
        height: rgba.height(),
        rgba: rgba.into_raw(),
        orientation,
    })
}

/// Downscale an already-decoded image to the GPU texture limit. This is only
/// used if the loader's early, conservative limit turns out to be larger than
/// the actual device limit.
pub fn downscale_full(full: FullImage, max_texture_dim: u32) -> FullImage {
    let limit = max_texture_dim.max(1);
    if full.width <= limit && full.height <= limit {
        return full;
    }

    // Guarded by the length check so the `expect` below cannot fire; a
    // mismatched buffer keeps the original image instead of panicking.
    if full.rgba.len() != full.width as usize * full.height as usize * 4 {
        log::warn!("decoded image buffer does not match its dimensions; keeping it unscaled");
        return full;
    }
    let image =
        RgbaImage::from_raw(full.width, full.height, full.rgba).expect("length checked above");
    let (width, height) = fit_dimensions(image.width(), image.height(), limit);
    let resized = image::imageops::resize(&image, width, height, FilterType::Lanczos3);

    FullImage {
        path: full.path,
        width,
        height,
        rgba: resized.into_raw(),
        orientation: full.orientation,
    }
}

/// Decode an image for the startup preview, scaled to fit inside
/// `max_width` x `max_height` and already oriented.
///
/// This uses a single box-filtered downscale rather than the loader's
/// high-quality path: the result is on screen for well under a second, and a
/// 24 MP image must not spend a second in Lanczos before it can be shown.
#[cfg(windows)]
pub fn decode_preview(path: &Path, max_width: u32, max_height: u32) -> Result<RgbaImage> {
    // Skip the preview entirely for oversized frames: this decode runs
    // outside the loader's global memory budget, concurrently with GPU
    // startup. The scrim alone shows until the real photo arrives.
    if preview_exceeds_budget(probe_rgba_bytes(path)) {
        bail!("image is too large for the startup preview");
    }
    let rgba = decode_rgba(path)?;
    let orientation = orientation_or_default(path);
    let (display_width, display_height) = if orientation >= 5 {
        (rgba.height(), rgba.width())
    } else {
        (rgba.width(), rgba.height())
    };

    let scale = (max_width.max(1) as f32 / display_width as f32)
        .min(max_height.max(1) as f32 / display_height as f32)
        .min(1.0);
    let width = ((display_width as f32 * scale).round() as u32).max(1);
    let height = ((display_height as f32 * scale).round() as u32).max(1);

    // Resize in the raw orientation, then rotate the small result. Rotating a
    // full-size 24 MP buffer first would cost more than the downscale itself.
    let (raw_width, raw_height) = if orientation >= 5 {
        (height, width)
    } else {
        (width, height)
    };
    let resized = if raw_width == rgba.width() && raw_height == rgba.height() {
        rgba
    } else {
        image::imageops::thumbnail(&rgba, raw_width, raw_height)
    };

    Ok(if orientation == 1 {
        resized
    } else {
        orient_rgba(&resized, orientation)
    })
}

/// Raw RGBA bytes a full decode of `path` would allocate, from the header
/// dimensions alone (no pixel decode). `None` when the header cannot be
/// read. Used to reserve against the loader's global decode-memory budget
/// before allocating.
pub fn probe_rgba_bytes(path: &Path) -> Option<u64> {
    let reader = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?;
    let (width, height) = reader.into_dimensions().ok()?;
    (width as u64).checked_mul(height as u64)?.checked_mul(4)
}

pub fn decode_thumbnail(path: &Path, cancelled: &dyn Fn() -> bool) -> Result<Thumbnail> {
    let rgba = decode_rgba(path)?;
    if cancelled() {
        bail!("decode cancelled");
    }
    let orientation = orientation_or_default(path);

    // Thumbnail in the raw orientation, then rotate the small result —
    // the same order as `decode_preview`. Orienting at full resolution
    // first would hold a second full-size buffer per worker for nothing.
    let (display_width, display_height) = if orientation >= 5 {
        (rgba.height(), rgba.width())
    } else {
        (rgba.width(), rgba.height())
    };
    let scale = (THUMBNAIL_MAX_EDGE as f32 / display_width.max(display_height) as f32).min(1.0);
    let width = ((display_width as f32 * scale).round() as u32).max(1);
    let height = ((display_height as f32 * scale).round() as u32).max(1);
    let (raw_width, raw_height) = if orientation >= 5 {
        (height, width)
    } else {
        (width, height)
    };
    let resized = if scale < 1.0 {
        image::imageops::thumbnail(&rgba, raw_width, raw_height)
    } else {
        rgba
    };
    let thumb = if orientation == 1 {
        resized
    } else {
        orient_rgba(&resized, orientation)
    };

    Ok(Thumbnail {
        path: path.to_path_buf(),
        width: thumb.width(),
        height: thumb.height(),
        rgba: thumb.into_raw(),
    })
}

/// Whether a header probe says this frame exceeds the per-decode
/// allocation ceiling, so previewing it should be skipped outright.
pub(crate) fn preview_exceeds_budget(estimated_bytes: Option<u64>) -> bool {
    estimated_bytes.is_some_and(|bytes| bytes > MAX_DECODE_ALLOC_BYTES)
}

pub(crate) fn decode_rgba(path: &Path) -> Result<RgbaImage> {
    let mut reader = image::ImageReader::open(path)
        .with_context(|| format!("could not open {}", path.display()))?
        .with_guessed_format()
        .with_context(|| format!("could not identify the format of {}", path.display()))?;

    // Explicit per-decode allocation budget rather than relying on the
    // library default implicitly; with up to four loader workers this
    // bounds transient decode memory to roughly 4x the budget (plus the
    // resize/orient copies made by callers).
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    reader.limits(limits);

    let dynamic: DynamicImage = reader
        .decode()
        .with_context(|| format!("could not decode {}", path.display()))?;

    // Avoid the extra full-image clone `to_rgba8` makes for RGBA8 input.
    Ok(match dynamic {
        DynamicImage::ImageRgba8(buffer) => buffer,
        other => other.to_rgba8(),
    })
}

fn read_orientation(path: &Path) -> Option<u8> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let exif = exif::Reader::new().read_from_container(&mut reader).ok()?;
    let field = exif.get_field(exif::Tag::Orientation, exif::In::PRIMARY)?;
    let orientation = field.value.get_uint(0)?;
    if (1..=8).contains(&orientation) {
        Some(orientation as u8)
    } else {
        None
    }
}

/// Orientation for display, defaulting to upright with a debug log when
/// the EXIF read fails (the decode itself already succeeded).
fn orientation_or_default(path: &Path) -> u8 {
    match read_orientation(path) {
        Some(orientation) => orientation,
        None => {
            log::debug!(
                "could not read EXIF orientation of {}; treating as upright",
                path.display()
            );
            1
        }
    }
}

/// Rotate/flip an RGBA image according to EXIF orientation.
pub fn orient_rgba(source: &RgbaImage, orientation: u8) -> RgbaImage {
    let width = source.width();
    let height = source.height();

    match orientation {
        2 => image::imageops::flip_horizontal(source),
        3 => image::imageops::rotate180(source),
        4 => image::imageops::flip_vertical(source),
        5..=8 => {
            let mut destination = RgbaImage::new(height, width);
            for y in 0..height {
                for x in 0..width {
                    let (dx, dy) = match orientation {
                        // transpose
                        5 => (y, x),
                        // rotate 90 clockwise
                        6 => (height - 1 - y, x),
                        // transverse
                        7 => (height - 1 - y, width - 1 - x),
                        // rotate 270 clockwise (90 counter-clockwise)
                        _ => (y, width - 1 - x),
                    };
                    destination.put_pixel(dx, dy, *source.get_pixel(x, y));
                }
            }
            destination
        }
        _ => source.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Animation, AnimationFrame, MAX_ANIMATION_BYTES, animation_delay, canvas_exceeds_budget,
        collect_animation_frames_with_caps, decode_animation, fit_dimensions, orient_rgba,
        preview_exceeds_budget, probe_rgba_bytes, resize_animation, supports_animation,
    };
    use std::path::PathBuf;
    use std::time::Duration;

    use image::{Delay, Frame, Rgba, RgbaImage};

    fn sample() -> RgbaImage {
        // 2x3 image with distinct pixel values.
        let mut image = RgbaImage::new(2, 3);
        for y in 0..3 {
            for x in 0..2 {
                image.put_pixel(x, y, Rgba([x as u8, y as u8, 0, 255]));
            }
        }
        image
    }

    #[test]
    fn gpu_limit_dimensions_preserve_the_aspect_ratio() {
        assert_eq!(fit_dimensions(400, 200, 8192), (400, 200));
        assert_eq!(fit_dimensions(4000, 2000, 1000), (1000, 500));
        assert_eq!(fit_dimensions(2000, 4000, 1000), (500, 1000));
        assert_eq!(fit_dimensions(1, 1, 0), (1, 1));
    }

    #[test]
    fn short_gif_delays_are_clamped() {
        assert_eq!(animation_delay(Duration::ZERO), Duration::from_millis(100));
        assert_eq!(
            animation_delay(Duration::from_millis(10)),
            Duration::from_millis(100)
        );
        assert_eq!(
            animation_delay(Duration::from_millis(20)),
            Duration::from_millis(20)
        );
        assert_eq!(
            animation_delay(Duration::from_millis(250)),
            Duration::from_millis(250)
        );
    }

    #[test]
    fn only_gif_and_webp_are_animation_candidates() {
        assert!(supports_animation(std::path::Path::new("a.GIF")));
        assert!(supports_animation(std::path::Path::new("a.webp")));
        assert!(!supports_animation(std::path::Path::new("a.jpg")));
        assert!(!supports_animation(std::path::Path::new("a.png")));
    }

    #[test]
    fn gif_animations_decode_every_frame_and_delay() {
        let directory =
            std::env::temp_dir().join(format!("picasa-rs-animation-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("two.gif");

        let mut file = std::fs::File::create(&path).unwrap();
        let mut encoder = image::codecs::gif::GifEncoder::new(&mut file);
        encoder
            .encode_frames([
                Frame::from_parts(
                    RgbaImage::from_pixel(4, 3, Rgba([255, 0, 0, 255])),
                    0,
                    0,
                    Delay::from_numer_denom_ms(100, 1),
                ),
                Frame::from_parts(
                    RgbaImage::from_pixel(4, 3, Rgba([0, 255, 0, 255])),
                    0,
                    0,
                    Delay::from_numer_denom_ms(250, 1),
                ),
            ])
            .unwrap();
        drop(encoder);
        drop(file);

        let animation = decode_animation(&path, 8192, &|| false).unwrap();
        assert_eq!((animation.width, animation.height), (4, 3));
        assert_eq!(animation.frames.len(), 2);
        assert_eq!(animation.frames[0].delay, Duration::from_millis(100));
        assert_eq!(animation.frames[1].delay, Duration::from_millis(250));
        assert_eq!(animation.frames[0].rgba.len(), 4 * 3 * 4);

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn resized_animation_frames_match_the_target_texture() {
        let directory =
            std::env::temp_dir().join(format!("picasa-rs-animation-resize-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("two.gif");

        let mut file = std::fs::File::create(&path).unwrap();
        let mut encoder = image::codecs::gif::GifEncoder::new(&mut file);
        encoder
            .encode_frames([
                Frame::from_parts(
                    RgbaImage::from_pixel(4, 2, Rgba([255, 0, 0, 255])),
                    0,
                    0,
                    Delay::from_numer_denom_ms(100, 1),
                ),
                Frame::from_parts(
                    RgbaImage::from_pixel(4, 2, Rgba([0, 255, 0, 255])),
                    0,
                    0,
                    Delay::from_numer_denom_ms(100, 1),
                ),
            ])
            .unwrap();
        drop(encoder);
        drop(file);

        let animation = decode_animation(&path, 8192, &|| false).unwrap();
        let resized = resize_animation(animation, 2, 1);
        assert_eq!((resized.width, resized.height), (2, 1));
        for frame in &resized.frames {
            assert_eq!(frame.rgba.len(), 8);
        }

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn preview_budget_rejects_only_oversized_probes() {
        assert!(preview_exceeds_budget(Some(512 * 1024 * 1024 + 1)));
        assert!(!preview_exceeds_budget(Some(512 * 1024 * 1024)));
        assert!(!preview_exceeds_budget(Some(1024)));
        // Unknown header: the decode's own allocation limit still applies.
        assert!(!preview_exceeds_budget(None));
    }

    #[test]
    fn resize_keeps_animation_with_mismatched_frame_buffer_unchanged() {
        let animation = Animation {
            path: PathBuf::from("broken.gif"),
            width: 2,
            height: 2,
            frames: vec![AnimationFrame {
                rgba: vec![7, 8, 9],
                delay: Duration::from_millis(100),
            }],
            loop_count: None,
        };
        let resized = resize_animation(animation, 1, 1);
        assert_eq!((resized.width, resized.height), (2, 2));
        assert_eq!(resized.frames[0].rgba, vec![7, 8, 9]);
        assert_eq!(resized.frames[0].delay, Duration::from_millis(100));
    }

    #[test]
    fn orientation_six_rotates_clockwise() {
        let source = sample();
        let rotated = orient_rgba(&source, 6);
        assert_eq!(rotated.dimensions(), (3, 2));
        // Source (0,0) lands at top-right of the rotated image.
        assert_eq!(rotated.get_pixel(2, 0), &Rgba([0, 0, 0, 255]));
        // Source (1,2) lands at bottom-left.
        assert_eq!(rotated.get_pixel(0, 1), &Rgba([1, 2, 0, 255]));
    }

    #[test]
    fn orientation_five_is_transpose() {
        let source = sample();
        let rotated = orient_rgba(&source, 5);
        assert_eq!(rotated.dimensions(), (3, 2));
        assert_eq!(rotated.get_pixel(0, 0), &Rgba([0, 0, 0, 255]));
        // Transpose maps source (0,1) to destination (1,0).
        assert_eq!(rotated.get_pixel(1, 0), &Rgba([0, 1, 0, 255]));
    }

    #[test]
    fn orientation_mirrors_and_180() {
        let source = sample();

        let mirrored = orient_rgba(&source, 2);
        assert_eq!(mirrored.dimensions(), (2, 3));
        assert_eq!(mirrored.get_pixel(0, 0), &Rgba([1, 0, 0, 255]));

        let upside_down = orient_rgba(&source, 3);
        assert_eq!(upside_down.dimensions(), (2, 3));
        assert_eq!(upside_down.get_pixel(0, 0), &Rgba([1, 2, 0, 255]));

        let flipped = orient_rgba(&source, 4);
        assert_eq!(flipped.dimensions(), (2, 3));
        assert_eq!(flipped.get_pixel(0, 0), &Rgba([0, 2, 0, 255]));
    }

    #[test]
    fn orientation_seven_and_eight() {
        let source = sample();

        let transverse = orient_rgba(&source, 7);
        assert_eq!(transverse.dimensions(), (3, 2));
        assert_eq!(transverse.get_pixel(0, 0), &Rgba([1, 2, 0, 255]));
        assert_eq!(transverse.get_pixel(2, 1), &Rgba([0, 0, 0, 255]));

        let counter_clockwise = orient_rgba(&source, 8);
        assert_eq!(counter_clockwise.dimensions(), (3, 2));
        assert_eq!(counter_clockwise.get_pixel(0, 1), &Rgba([0, 0, 0, 255]));
        assert_eq!(counter_clockwise.get_pixel(2, 0), &Rgba([1, 2, 0, 255]));
    }

    #[test]
    fn oversized_animation_canvas_exceeds_the_frame_budget() {
        // A GIF header can claim a 65535x65535 canvas in 13 bytes; the raw
        // RGBA frame would be ~17 GiB. The budget check must reject it from
        // the dimensions alone, without allocating anything.
        assert!(canvas_exceeds_budget(65535, 65535));
        assert!(!canvas_exceeds_budget(320, 240));
        // Exactly at the budget is still allowed.
        assert!(!canvas_exceeds_budget(16384, 4096));
        assert!(canvas_exceeds_budget(16384, 4097));
    }

    #[test]
    fn collect_rejects_an_oversized_raw_frame_before_resizing() {
        let frame = image::Frame::from_parts(
            RgbaImage::new(100, 100),
            0,
            0,
            image::Delay::from_numer_denom_ms(100, 1),
        );
        let result = collect_animation_frames_with_caps(
            std::iter::once(Ok(frame)),
            8192,
            MAX_ANIMATION_BYTES,
            10_000,
            &|| false,
        );
        match result {
            Ok(_) => panic!("oversized frame was unexpectedly accepted"),
            Err(error) => assert!(
                format!("{error:#}").contains("too large"),
                "unexpected error: {error:#}"
            ),
        }
    }

    #[test]
    fn probe_reports_the_raw_frame_size_from_the_header() {
        let directory =
            std::env::temp_dir().join(format!("picasa-rs-probe-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("probe.png");
        RgbaImage::new(40, 30).save(&path).unwrap();

        assert_eq!(probe_rgba_bytes(&path), Some(40 * 30 * 4));
        assert_eq!(probe_rgba_bytes(&directory.join("missing.png")), None);

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn collect_stops_when_cancelled() {
        let frame = image::Frame::from_parts(
            RgbaImage::new(4, 4),
            0,
            0,
            image::Delay::from_numer_denom_ms(100, 1),
        );
        let result = collect_animation_frames_with_caps(
            std::iter::once(Ok(frame)),
            8192,
            MAX_ANIMATION_BYTES,
            MAX_ANIMATION_BYTES,
            &|| true,
        );
        match result {
            Ok(_) => panic!("cancelled collection unexpectedly succeeded"),
            Err(error) => assert!(
                format!("{error:#}").contains("decode cancelled"),
                "unexpected error: {error:#}"
            ),
        }
    }

    #[test]
    fn decode_animation_rejects_a_huge_gif_header_without_allocating() {
        // Encode a valid tiny GIF, then patch its logical-screen dimensions
        // to 65535x65535. The header parses cleanly, but allocating the
        // canvas would need ~17 GiB; decoding must bail on the dimensions.
        use image::codecs::gif::GifEncoder;

        let mut bytes = Vec::new();
        {
            let frame = image::Frame::from_parts(
                RgbaImage::new(2, 2),
                0,
                0,
                image::Delay::from_numer_denom_ms(100, 1),
            );
            GifEncoder::new(&mut bytes).encode_frame(frame).unwrap();
        }
        bytes[6..8].copy_from_slice(&65535u16.to_le_bytes());
        bytes[8..10].copy_from_slice(&65535u16.to_le_bytes());

        let dir = std::env::temp_dir().join(format!("picasa-rs-gif-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("huge-canvas.gif");
        std::fs::write(&path, &bytes).unwrap();

        let error = decode_animation(&path, 8192, &|| false).unwrap_err();
        assert!(
            format!("{error:#}").contains("too large"),
            "unexpected error: {error:#}"
        );
        let _ = std::fs::remove_file(&path);
    }
}
