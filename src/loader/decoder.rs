//! Multi-threaded image and EXIF reader.
//!
//! Full-size images keep their raw pixel orientation and are rotated on the GPU
//! with a UV matrix. Thumbnails are oriented on the CPU so egui can draw them
//! directly.

use std::fs::File;
use std::io::{BufReader, Cursor};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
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
/// Sanity cap for embedded EXIF thumbnails: they are small JPEGs by
/// construction (~160 px), so anything larger is not a thumbnail worth
/// trusting with a full decode.
const EMBEDDED_THUMB_MAX_DIM: u32 = 2048;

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

/// One fit-to-viewport decode in raw orientation. `rgba` is RGBA8 in the
/// file's raw (unoriented) space and `width`/`height` are the level
/// dimensions in that same raw space; `source_width`/`source_height` are
/// the raw native dimensions before any downscale. EXIF orientation is
/// carried separately (`orientation`) for the GPU UV matrix to apply, as
/// with [`FullImage`] — it is not baked into the pixels.
#[derive(Debug)]
pub struct DecodedFit {
    pub path: PathBuf,
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub source_width: u32,
    pub source_height: u32,
    pub orientation: u8,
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

/// Aspect-preserving fit of `width`x`height` inside a `max_w`x`max_h` box,
/// never upscaling. Used for the exact fit-level dimensions: consumers and
/// budget accounting assume the level is exactly the fit size rather than
/// an arbitrary DCT-scaled size.
pub(crate) fn fit_dimensions_within(width: u32, height: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (1, 1);
    }
    let scale = (max_w.max(1) as f32 / width as f32)
        .min(max_h.max(1) as f32 / height as f32)
        .min(1.0);
    (
        (((width as f32 * scale).round() as u32).clamp(1, width)).min(max_w.max(1)),
        (((height as f32 * scale).round() as u32).clamp(1, height)).min(max_h.max(1)),
    )
}

/// Dimensions of a `width`x`height` raw image once EXIF orientation is
/// applied. Swapping is an involution, so this maps display dims back to
/// raw dims as well.
fn oriented_dimensions(width: u32, height: u32, orientation: u8) -> (u32, u32) {
    if orientation >= 5 {
        (height, width)
    } else {
        (width, height)
    }
}

/// Budget heuristic for a scaled decode: the smallest of full size, /2, /4
/// and /8 (each dimension ceiling-divided) whose dimensions are both at
/// least the requested size. A request larger than the image itself
/// returns the full size, because the exact-fit level is then the native
/// image (nothing gets upscaled). Used by the loader to reserve decode
/// memory for scaled (WIC) decodes.
pub fn scaled_dimensions(w: u32, h: u32, req_w: u32, req_h: u32) -> (u32, u32) {
    if w == 0 || h == 0 {
        return (w, h);
    }
    for divisor in [8, 4, 2, 1] {
        let scaled = (w.div_ceil(divisor), h.div_ceil(divisor));
        if scaled.0 >= req_w && scaled.1 >= req_h {
            return scaled;
        }
    }
    (w, h)
}

/// Header probe: native (raw-orientation) dimensions and the guessed
/// (sniffed, not extension-derived) format, from the file header alone
/// (no pixel decode). `None` when the header cannot be read.
fn probe_image(path: &Path) -> Option<((u32, u32), Option<image::ImageFormat>)> {
    let reader = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?;
    let format = reader.format();
    let dimensions = reader.into_dimensions().ok()?;
    Some((dimensions, format))
}

/// Swap red and blue in place in a packed 4-bytes-per-pixel buffer.
#[cfg(windows)]
fn swap_red_blue(bytes: &mut [u8]) {
    for pixel in bytes.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
}

/// Decode a photo to a fit-to-viewport level in raw orientation: exactly
/// the aspect-preserving fit of the native size inside `target_w`x
/// `target_h` (computed in display space, then mapped back to raw space),
/// never upscaled. The returned [`DecodedFit`] carries raw-space RGBA and
/// raw native dimensions plus the EXIF orientation for the GPU UV matrix;
/// orientation is not baked in.
///
/// JPEGs on Windows first try a WIC scaled decode
/// (`IWICBitmapSourceTransform` DCT-domain scaling); any failure falls back
/// to a full `decode_rgba` (512 MiB ceiling applies there) followed by a
/// Lanczos3 resize. The WIC result is likewise Lanczos-resized to the exact
/// fit size so level dimensions are predictable.
pub fn decode_fit(
    path: &Path,
    target_w: u32,
    target_h: u32,
    cancelled: &dyn Fn() -> bool,
) -> Result<DecodedFit> {
    if cancelled() {
        bail!("decode cancelled");
    }
    let target_w = target_w.max(1);
    let target_h = target_h.max(1);
    let orientation = orientation_or_default(path);
    let probed = probe_image(path);
    let probed_dims = probed.as_ref().map(|(dims, _format)| *dims);
    let is_jpeg = matches!(
        probed.as_ref().and_then(|(_dims, format)| *format),
        Some(image::ImageFormat::Jpeg)
    );

    let mut raw_image: Option<RgbaImage> = None;
    let mut native_raw = probed_dims;
    #[cfg(windows)]
    if is_jpeg && let Some((native_w, native_h)) = probed_dims {
        let (display_w, display_h) = oriented_dimensions(native_w, native_h, orientation);
        let (fit_w, fit_h) = fit_dimensions_within(display_w, display_h, target_w, target_h);
        let (req_w, req_h) = oriented_dimensions(fit_w, fit_h, orientation);
        raw_image = try_wic_rgba(path, native_w, native_h, req_w, req_h);
    }
    #[cfg(not(windows))]
    let _ = is_jpeg;

    if cancelled() {
        bail!("decode cancelled");
    }
    let raw_image = match raw_image {
        Some(image) => image,
        None => {
            let decoded = decode_rgba(path)?;
            if cancelled() {
                bail!("decode cancelled");
            }
            native_raw = Some((decoded.width(), decoded.height()));
            decoded
        }
    };
    let (native_w, native_h) =
        native_raw.context("could not determine the native image dimensions")?;
    let (display_w, display_h) = oriented_dimensions(native_w, native_h, orientation);
    let (fit_w, fit_h) = fit_dimensions_within(display_w, display_h, target_w, target_h);
    let (raw_fit_w, raw_fit_h) = oriented_dimensions(fit_w, fit_h, orientation);

    if cancelled() {
        bail!("decode cancelled");
    }
    let resized = if raw_image.width() == raw_fit_w && raw_image.height() == raw_fit_h {
        raw_image
    } else {
        image::imageops::resize(&raw_image, raw_fit_w, raw_fit_h, FilterType::Lanczos3)
    };
    if cancelled() {
        bail!("decode cancelled");
    }
    Ok(DecodedFit {
        path: path.to_path_buf(),
        width: resized.width(),
        height: resized.height(),
        rgba: resized.into_raw(),
        source_width: native_w,
        source_height: native_h,
        orientation,
    })
}

/// Per-thread COM apartment for WIC. MTA (`COINIT_MULTITHREADED`) is
/// requested once per thread on first use and balanced by a matching
/// `CoUninitialize` when the thread exits. WIC objects are created, used
/// and dropped entirely on the calling thread; nothing COM-crossing ever
/// leaves the function that created it.
#[cfg(windows)]
struct ComApartment(bool);

#[cfg(windows)]
impl ComApartment {
    fn new() -> Self {
        use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
        // SAFETY: `None` is the documented reserved argument and the MTA
        // request is made once for this thread by the thread-local init.
        let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        if !initialized {
            // E.g. RPC_E_CHANGED_MODE: the thread already runs under a
            // different apartment model. WIC callers fall back to the
            // `image`-crate decode instead of fighting the apartment.
            log::debug!("CoInitializeEx(MULTITHREADED) failed; WIC scaled decode unavailable");
        }
        Self(initialized)
    }

    fn ensure_initialized() -> Result<()> {
        thread_local! {
            static APARTMENT: ComApartment = ComApartment::new();
        }
        APARTMENT.with(|apartment| {
            if apartment.0 {
                Ok(())
            } else {
                Err(anyhow!("COM apartment could not be initialized"))
            }
        })
    }
}

#[cfg(windows)]
impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: this thread successfully called `CoInitializeEx`
            // exactly once to create this guard, so one matching
            // `CoUninitialize` balances it.
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}

/// WIC scaled JPEG decode: ask the source transform for the closest size
/// it can produce at or near `req_w`x`req_h` (DCT-domain 1/2, 1/4, 1/8
/// scaling) and copy pixels out as 32bppBGRA. Returns raw-orientation
/// dimensions and the BGRA buffer. Any failure (COM unavailable, codec
/// does not support transforms, a returned size larger than the native
/// image or beyond the decode ceiling) is an `Err` and the caller falls
/// back to the software decode.
#[cfg(windows)]
fn wic_scaled_decode(
    path: &Path,
    native_w: u32,
    native_h: u32,
    req_w: u32,
    req_h: u32,
) -> Result<(u32, u32, Vec<u8>)> {
    use std::os::windows::ffi::OsStrExt;

    use windows::Win32::Foundation::GENERIC_READ;
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, IWICBitmapSourceTransform,
        IWICImagingFactory, WICBitmapTransformRotate0, WICDecodeMetadataCacheOnDemand, WICRect,
    };
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    use windows::core::{Interface, PCWSTR};

    if req_w == 0 || req_h == 0 || native_w == 0 || native_h == 0 {
        bail!("WIC scaled decode requested with zero dimensions");
    }
    ComApartment::ensure_initialized().context("could not initialize COM for WIC scaled decode")?;

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);

    // SAFETY: every COM object below is created on this thread, used only
    // here, and dropped before this function returns (the pixel buffer is
    // copied out through `CopyPixels` into an owned `Vec`). `wide` is a
    // NUL-terminated UTF-16 buffer that outlives the decoder-creation call,
    // and the requested-rectangle/buffer sizes passed to `CopyPixels` are
    // computed from the validated closest size below.
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .context("could not create the WIC imaging factory")?;
        let decoder = factory
            .CreateDecoderFromFilename(
                PCWSTR::from_raw(wide.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .context("WIC could not open the image")?;
        let frame = decoder
            .GetFrame(0)
            .context("WIC image has no first frame")?;
        let transform: IWICBitmapSourceTransform = frame
            .cast()
            .context("WIC codec does not support source transforms")?;

        let mut width = req_w;
        let mut height = req_h;
        transform
            .GetClosestSize(&mut width, &mut height)
            .context("WIC could not report a closest scaled size")?;

        // Never trust the returned size blindly: it must be a real, sane
        // sub-size of the native image within the decode ceiling. Anything
        // else is an unexpected codec result and the caller falls back.
        if width == 0 || height == 0 || width > native_w || height > native_h {
            bail!("WIC returned unexpected scaled size {width}x{height} for {native_w}x{native_h}");
        }
        let stride = (width as usize)
            .checked_mul(4)
            .context("WIC stride overflow")?;
        let buffer_len = stride
            .checked_mul(height as usize)
            .context("WIC buffer size overflow")?;
        if buffer_len as u64 > MAX_DECODE_ALLOC_BYTES {
            bail!("WIC scaled size {width}x{height} exceeds the decode ceiling");
        }
        let mut buffer = vec![0u8; buffer_len];
        let rect = WICRect {
            X: 0,
            Y: 0,
            Width: i32::try_from(width).context("WIC width overflow")?,
            Height: i32::try_from(height).context("WIC height overflow")?,
        };
        transform
            .CopyPixels(
                &rect,
                width,
                height,
                &GUID_WICPixelFormat32bppBGRA,
                WICBitmapTransformRotate0,
                u32::try_from(stride).context("WIC stride overflow")?,
                &mut buffer,
            )
            .context("WIC scaled pixel copy failed")?;
        Ok((width, height, buffer))
    }
}

/// Whether a WIC scaled decode has succeeded at least once in this
/// process. The loader charges the scaled estimate for JPEG fit jobs
/// only after this proof; before it (or where WIC is unavailable) the
/// software fallback's full-size transient is charged instead, so the
/// decode-memory budget stays an honest upper bound.
static WIC_SCALED_OK: AtomicBool = AtomicBool::new(false);

pub fn wic_scaled_decode_proven() -> bool {
    WIC_SCALED_OK.load(AtomicOrdering::Relaxed)
}

/// WIC scaled decode converted to an RGBA image in raw orientation, or
/// `None` on any failure (the caller then uses the software decode path).
#[cfg(windows)]
fn try_wic_rgba(
    path: &Path,
    native_w: u32,
    native_h: u32,
    req_w: u32,
    req_h: u32,
) -> Option<RgbaImage> {
    match wic_scaled_decode(path, native_w, native_h, req_w, req_h) {
        Ok((width, height, mut bgra)) => {
            swap_red_blue(&mut bgra);
            match RgbaImage::from_raw(width, height, bgra) {
                Some(image) => {
                    WIC_SCALED_OK.store(true, AtomicOrdering::Relaxed);
                    Some(image)
                }
                None => {
                    log::debug!(
                        "WIC returned {width}x{height} with a mismatched buffer for {}; falling back",
                        path.display()
                    );
                    None
                }
            }
        }
        Err(error) => {
            log::debug!(
                "WIC scaled decode failed for {} ({error:#}); falling back to software decode",
                path.display()
            );
            None
        }
    }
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
/// Goes through [`decode_fit`], so JPEGs decode DCT-scaled to the
/// preview box instead of allocating a full-resolution frame first;
/// the small result is then oriented on the CPU.
#[cfg(windows)]
pub fn decode_preview(path: &Path, max_width: u32, max_height: u32) -> Result<RgbaImage> {
    // Skip the preview entirely for oversized frames: this decode runs
    // outside the loader's global memory budget, concurrently with GPU
    // startup. The scrim alone shows until the real photo arrives.
    if preview_exceeds_budget(probe_rgba_bytes(path)) {
        bail!("image is too large for the startup preview");
    }
    let fit = decode_fit(path, max_width, max_height, &|| false)?;
    let image = RgbaImage::from_raw(fit.width, fit.height, fit.rgba)
        .context("scaled preview buffer does not match its dimensions")?;
    Ok(if fit.orientation == 1 {
        image
    } else {
        orient_rgba(&image, fit.orientation)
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

/// Oriented (display-space) native dimensions from the header plus EXIF
/// orientation, for the loader's decode-memory budget. `None` when the
/// header cannot be read; a missing/invalid orientation counts as upright.
pub fn probe_dimensions(path: &Path) -> Option<(u32, u32)> {
    let ((width, height), _format) = probe_image(path)?;
    let orientation = read_orientation(path).unwrap_or(1);
    Some(oriented_dimensions(width, height, orientation))
}

/// Shrink an image to the thumbnail edge limit in its raw orientation and
/// then rotate the small result — orienting at full resolution first would
/// hold a second full-size buffer per worker for nothing.
fn thumbnail_rgba(rgba: RgbaImage, orientation: u8) -> RgbaImage {
    let (display_width, display_height) =
        oriented_dimensions(rgba.width(), rgba.height(), orientation);
    let scale = (THUMBNAIL_MAX_EDGE as f32 / display_width.max(display_height) as f32).min(1.0);
    let width = ((display_width as f32 * scale).round() as u32).max(1);
    let height = ((display_height as f32 * scale).round() as u32).max(1);
    let (raw_width, raw_height) = oriented_dimensions(width, height, orientation);
    let resized = if scale < 1.0 {
        image::imageops::thumbnail(&rgba, raw_width, raw_height)
    } else {
        rgba
    };
    if orientation == 1 {
        resized
    } else {
        orient_rgba(&resized, orientation)
    }
}

pub fn decode_thumbnail(path: &Path, cancelled: &dyn Fn() -> bool) -> Result<Thumbnail> {
    if cancelled() {
        bail!("decode cancelled");
    }
    // Tier 0: the camera-embedded IFD1 JPEG thumbnail, when present and
    // valid. Any problem with the embedded path falls through to the
    // scaled decode below without surfacing an error.
    if let Some(thumb) = decode_embedded_thumbnail(path, cancelled) {
        return Ok(thumb);
    }

    if cancelled() {
        bail!("decode cancelled");
    }
    // Tier 1: scaled decode to a small multiple of the thumbnail edge
    // (JPEGs decode DCT-scaled inside `decode_fit`), then shrink to
    // the exact thumb size in raw orientation and rotate the small
    // result. A full decode remains only as the last-resort fallback
    // if the scaled decode itself fails for a non-cancellation reason.
    let scaled = decode_fit(
        path,
        THUMBNAIL_MAX_EDGE * 2,
        THUMBNAIL_MAX_EDGE * 2,
        cancelled,
    )
    .ok()
    .and_then(|fit| {
        RgbaImage::from_raw(fit.width, fit.height, fit.rgba)
            .map(|image| thumbnail_rgba(image, fit.orientation))
    });
    let thumb = match scaled {
        Some(thumb) => thumb,
        None => {
            if cancelled() {
                bail!("decode cancelled");
            }
            let rgba = decode_rgba(path)?;
            if cancelled() {
                bail!("decode cancelled");
            }
            thumbnail_rgba(rgba, orientation_or_default(path))
        }
    };

    Ok(Thumbnail {
        path: path.to_path_buf(),
        width: thumb.width(),
        height: thumb.height(),
        rgba: thumb.into_raw(),
    })
}

/// Tier-0 thumbnail from the embedded IFD1 JPEG. Returns `None` for every
/// failure mode — no embedded thumbnail, corrupt offsets, an undecodable
/// embedded image, or cancellation — and the caller falls back to the
/// scaled decode (which re-checks cancellation before tier 1).
fn decode_embedded_thumbnail(path: &Path, cancelled: &dyn Fn() -> bool) -> Option<Thumbnail> {
    let (jpeg, embedded_orientation) = read_embedded_thumbnail(path)?;
    if cancelled() {
        return None;
    }
    let rgba = decode_rgba_bytes(&jpeg).ok()?;
    if cancelled() {
        return None;
    }
    // Prefer the thumbnail IFD's own Orientation field, else the primary
    // image orientation.
    let orientation = embedded_orientation.unwrap_or_else(|| orientation_or_default(path));
    let thumb = thumbnail_rgba(rgba, orientation);
    Some(Thumbnail {
        path: path.to_path_buf(),
        width: thumb.width(),
        height: thumb.height(),
        rgba: thumb.into_raw(),
    })
}

/// Read the embedded JPEG thumbnail bytes (copied out of the EXIF buffer)
/// and the IFD1 orientation override, if any.
fn read_embedded_thumbnail(path: &Path) -> Option<(Vec<u8>, Option<u8>)> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let exif = exif::Reader::new().read_from_container(&mut reader).ok()?;
    let (jpeg, orientation) = extract_embedded_thumbnail(&exif)?;
    Some((jpeg.to_vec(), orientation))
}

/// Extract the embedded JPEG from `exif.buf()` (the TIFF block, so the
/// `JPEGInterchangeFormat` offset is relative to its start). IFD1 is tried
/// first, then IFD0. The offset/length pair must be in bounds and point at
/// a JPEG SOI marker; anything else is rejected and the next IFD (or the
/// full-decode tier) takes over — corrupt metadata must never panic or
/// hand back garbage bytes. The IFD1 orientation override only applies
/// when the slice actually came from the thumbnail IFD; a
/// primary-sourced slice returns `None` here so the caller falls back to
/// the primary image orientation.
fn extract_embedded_thumbnail(exif: &exif::Exif) -> Option<(&[u8], Option<u8>)> {
    for ifd in [exif::In::THUMBNAIL, exif::In::PRIMARY] {
        let Some(offset) = exif
            .get_field(exif::Tag::JPEGInterchangeFormat, ifd)
            .and_then(|field| field.value.get_uint(0))
        else {
            continue;
        };
        let Some(length) = exif
            .get_field(exif::Tag::JPEGInterchangeFormatLength, ifd)
            .and_then(|field| field.value.get_uint(0))
        else {
            continue;
        };
        if let Some(jpeg) = thumbnail_slice(exif.buf(), offset.into(), length.into()) {
            let orientation = if ifd == exif::In::THUMBNAIL {
                thumbnail_orientation(exif)
            } else {
                None
            };
            return Some((jpeg, orientation));
        }
    }
    None
}

/// Bounds- and SOI-checked slice of an embedded JPEG inside `buf`.
/// `offset`/`length` come straight from file metadata and are fully
/// untrusted: overflowing, out-of-bounds, empty, or non-JPEG ranges all
/// return `None`.
fn thumbnail_slice(buf: &[u8], offset: u64, length: u64) -> Option<&[u8]> {
    let start = usize::try_from(offset).ok()?;
    let length = usize::try_from(length).ok()?;
    let end = start.checked_add(length)?;
    let jpeg = buf.get(start..end)?;
    // JPEG Start Of Image marker.
    if jpeg.len() < 2 || jpeg[0] != 0xFF || jpeg[1] != 0xD8 {
        return None;
    }
    Some(jpeg)
}

/// Orientation recorded on the thumbnail IFD itself, when present and valid.
fn thumbnail_orientation(exif: &exif::Exif) -> Option<u8> {
    let orientation = exif
        .get_field(exif::Tag::Orientation, exif::In::THUMBNAIL)?
        .value
        .get_uint(0)?;
    if (1..=8).contains(&orientation) {
        Some(orientation as u8)
    } else {
        None
    }
}

/// Whether a header probe says this frame exceeds the per-decode
/// allocation ceiling, so previewing it should be skipped outright.
pub(crate) fn preview_exceeds_budget(estimated_bytes: Option<u64>) -> bool {
    estimated_bytes.is_some_and(|bytes| bytes > MAX_DECODE_ALLOC_BYTES)
}

pub(crate) fn decode_rgba(path: &Path) -> Result<RgbaImage> {
    let reader = image::ImageReader::open(path)
        .with_context(|| format!("could not open {}", path.display()))?
        .with_guessed_format()
        .with_context(|| format!("could not identify the format of {}", path.display()))?;
    decode_reader(reader, &path.display().to_string())
}

/// Decode an in-memory image (the embedded EXIF thumbnail) under the same
/// allocation ceiling as `decode_rgba`, plus a sanity cap on its header
/// dimensions so a hostile embedded blob cannot masquerade as a thumbnail
/// while claiming a giant canvas.
pub(crate) fn decode_rgba_bytes(bytes: &[u8]) -> Result<RgbaImage> {
    let (width, height) = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .context("could not identify the format of the embedded thumbnail")?
        .into_dimensions()
        .context("could not read the embedded thumbnail dimensions")?;
    if width > EMBEDDED_THUMB_MAX_DIM || height > EMBEDDED_THUMB_MAX_DIM {
        bail!("embedded thumbnail {width}x{height} exceeds the sanity cap");
    }
    let reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .context("could not identify the format of the embedded thumbnail")?;
    decode_reader(reader, "embedded thumbnail")
}

fn decode_reader<R: std::io::BufRead + std::io::Seek>(
    mut reader: image::ImageReader<R>,
    what: &str,
) -> Result<RgbaImage> {
    // Explicit per-decode allocation budget rather than relying on the
    // library default implicitly; with up to four loader workers this
    // bounds transient decode memory to roughly 4x the budget (plus the
    // resize/orient copies made by callers).
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    reader.limits(limits);

    let dynamic: DynamicImage = reader
        .decode()
        .with_context(|| format!("could not decode {what}"))?;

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

/// Decode a still image at full resolution with its EXIF orientation
/// already applied to the pixels (for permanent rotation saves, where
/// the saved file must display upright on its own).
pub(crate) fn decode_oriented_rgba(path: &Path) -> Result<RgbaImage> {
    let raw = decode_rgba(path)?;
    let orientation = orientation_or_default(path);
    Ok(orient_rgba(&raw, orientation))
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
        collect_animation_frames_with_caps, decode_animation, decode_fit, decode_rgba_bytes,
        decode_thumbnail, fit_dimensions, orient_rgba, preview_exceeds_budget, probe_dimensions,
        probe_rgba_bytes, resize_animation, scaled_dimensions, supports_animation, thumbnail_slice,
    };
    use std::path::PathBuf;
    use std::time::Duration;

    use image::{Delay, DynamicImage, Frame, Rgba, RgbaImage};

    fn encode_jpeg(image: &RgbaImage) -> Vec<u8> {
        let mut bytes = Vec::new();
        DynamicImage::ImageRgba8(image.clone())
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        bytes
    }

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

    #[test]
    fn scaled_dimensions_pick_the_smallest_covering_scale() {
        // /8 = 1500x1000 is too small for a 1700x900 request; /4 covers it.
        assert_eq!(scaled_dimensions(12000, 8000, 1700, 900), (3000, 2000));
        // A request larger than the image keeps the full size (no upscale).
        assert_eq!(scaled_dimensions(800, 600, 1700, 900), (800, 600));
        // A tiny request is covered by the smallest scale.
        assert_eq!(scaled_dimensions(12000, 8000, 10, 10), (1500, 1000));
        // Exact-cover requests stay at that scale.
        assert_eq!(scaled_dimensions(800, 600, 400, 300), (400, 300));
        assert_eq!(scaled_dimensions(800, 600, 100, 75), (100, 75));
        // One pixel past the /8 size bumps to /4.
        assert_eq!(scaled_dimensions(800, 600, 101, 75), (200, 150));
        // Odd dimensions round up per scale.
        assert_eq!(scaled_dimensions(801, 601, 102, 76), (201, 151));
        assert_eq!(scaled_dimensions(801, 601, 101, 76), (101, 76));
    }

    #[test]
    fn embedded_thumbnail_slice_guard_rejects_hostile_ranges() {
        // Synthetic TIFF buffer: padding, then a JPEG SOI + payload, then
        // padding. The guard works on raw offsets/lengths from metadata.
        let mut buf = vec![0u8; 8];
        buf.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3]);
        buf.extend_from_slice(&[0u8; 4]);
        let thumb_start = 8u64;

        assert_eq!(thumbnail_slice(&buf, thumb_start, 7), Some(&buf[8..15]));
        // Out-of-bounds offset and length.
        assert_eq!(thumbnail_slice(&buf, 10_000, 7), None);
        assert_eq!(thumbnail_slice(&buf, thumb_start, 10_000), None);
        // Offset+length overflow.
        assert_eq!(thumbnail_slice(&buf, u64::MAX - 1, 7), None);
        // Empty and one-byte ranges cannot hold an SOI.
        assert_eq!(thumbnail_slice(&buf, thumb_start, 0), None);
        assert_eq!(thumbnail_slice(&buf, thumb_start, 1), None);
        // In bounds but not a JPEG SOI.
        assert_eq!(thumbnail_slice(&buf, 0, 7), None);
        assert_eq!(thumbnail_slice(&buf, thumb_start + 7, 4), None);
    }

    #[test]
    fn decode_rgba_bytes_decodes_and_caps_oversized_blobs() {
        let jpeg = encode_jpeg(&RgbaImage::new(4, 3));
        let decoded = decode_rgba_bytes(&jpeg).unwrap();
        assert_eq!(decoded.dimensions(), (4, 3));

        // A >2048px-wide blob is rejected by the sanity cap even though it
        // is a perfectly valid (tiny-height) JPEG.
        let wide = encode_jpeg(&RgbaImage::new(2100, 4));
        let error = decode_rgba_bytes(&wide).unwrap_err();
        assert!(
            format!("{error:#}").contains("sanity cap"),
            "unexpected error: {error:#}"
        );

        assert!(decode_rgba_bytes(&[0, 1, 2, 3]).is_err());
    }

    /// Wrap `main_jpeg` with a minimal little-endian EXIF APP1 segment
    /// whose IFD1 points at `thumb_jpeg`, placed right after the IFD
    /// entries. Offsets are relative to the TIFF header start, per spec.
    /// `orientation` becomes the IFD0 Orientation entry when present.
    fn jpeg_with_embedded_thumb(
        main_jpeg: &[u8],
        thumb_jpeg: &[u8],
        thumb_offset_override: Option<u32>,
        thumb_length_override: Option<u32>,
        orientation: Option<u16>,
    ) -> Vec<u8> {
        // Layout: TIFF header (8) | IFD0 | IFD1 (count + 2 entries + next)
        // | thumbnail bytes.
        let ifd0_size = if orientation.is_some() {
            2 + 12 + 4
        } else {
            2 + 4
        };
        let ifd1_offset = 8 + ifd0_size;
        let thumb_offset = thumb_offset_override.unwrap_or(ifd1_offset + 2 + 24 + 4);
        let thumb_length = thumb_length_override.unwrap_or(thumb_jpeg.len() as u32);

        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());
        match orientation {
            Some(value) => {
                tiff.extend_from_slice(&1u16.to_le_bytes());
                tiff.extend_from_slice(&0x0112u16.to_le_bytes()); // Orientation
                tiff.extend_from_slice(&3u16.to_le_bytes()); // SHORT
                tiff.extend_from_slice(&1u32.to_le_bytes());
                tiff.extend_from_slice(&value.to_le_bytes());
                tiff.extend_from_slice(&0u16.to_le_bytes()); // padding
            }
            None => tiff.extend_from_slice(&0u16.to_le_bytes()),
        }
        tiff.extend_from_slice(&ifd1_offset.to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes());
        for (tag, value) in [(0x0201u16, thumb_offset), (0x0202u16, thumb_length)] {
            tiff.extend_from_slice(&tag.to_le_bytes());
            tiff.extend_from_slice(&4u16.to_le_bytes()); // LONG
            tiff.extend_from_slice(&1u32.to_le_bytes());
            tiff.extend_from_slice(&value.to_le_bytes());
        }
        tiff.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(tiff.len() as u32, ifd1_offset + 30);
        tiff.extend_from_slice(thumb_jpeg);

        let mut file = Vec::new();
        file.extend_from_slice(&[0xFF, 0xD8]); // SOI
        file.extend_from_slice(&[0xFF, 0xE1]); // APP1
        // Segment lengths are big-endian and include the length field.
        let segment_len = (2 + 6 + tiff.len()) as u16;
        file.extend_from_slice(&segment_len.to_be_bytes());
        file.extend_from_slice(b"Exif\0\0");
        file.extend_from_slice(&tiff);
        file.extend_from_slice(&main_jpeg[2..]); // skip the main SOI
        file
    }

    #[test]
    fn embedded_ifd1_thumbnail_is_used() {
        let directory =
            std::env::temp_dir().join(format!("picasa-rs-embedded-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let main = RgbaImage::from_pixel(64, 48, Rgba([200, 0, 0, 255]));
        let thumb = RgbaImage::from_pixel(16, 8, Rgba([0, 200, 0, 255]));
        let bytes =
            jpeg_with_embedded_thumb(&encode_jpeg(&main), &encode_jpeg(&thumb), None, None, None);
        let path = directory.join("photo.jpg");
        std::fs::write(&path, &bytes).unwrap();

        let result = decode_thumbnail(&path, &|| false).unwrap();
        assert_eq!((result.width, result.height), (16, 8));
        // Centre pixel of the embedded (green) thumbnail, not the red main.
        let px = (4 * result.width + 8) as usize * 4;
        assert!(
            result.rgba[px + 1] > 100,
            "expected green thumb: {:?}",
            &result.rgba[px..px + 4]
        );
        assert!(
            result.rgba[px] < 100,
            "expected green thumb: {:?}",
            &result.rgba[px..px + 4]
        );

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn corrupt_embedded_thumbnail_falls_back_to_main_image() {
        let directory =
            std::env::temp_dir().join(format!("picasa-rs-embedded-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let main = RgbaImage::from_pixel(64, 48, Rgba([200, 0, 0, 255]));
        let thumb = RgbaImage::from_pixel(16, 8, Rgba([0, 200, 0, 255]));
        // Offset far beyond the EXIF buffer: hostile metadata must fall
        // back to the tier-1 decode of the main image, never panic.
        let bytes = jpeg_with_embedded_thumb(
            &encode_jpeg(&main),
            &encode_jpeg(&thumb),
            Some(100_000),
            None,
            None,
        );
        let path = directory.join("photo.jpg");
        std::fs::write(&path, &bytes).unwrap();

        let result = decode_thumbnail(&path, &|| false).unwrap();
        assert_eq!((result.width, result.height), (64, 48));
        assert!(
            result.rgba[1] < 100,
            "expected red main image: {:?}",
            &result.rgba[..4]
        );

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn thumbnail_without_embedded_thumb_shrinks_to_edge_limit() {
        let directory =
            std::env::temp_dir().join(format!("picasa-rs-thumb-tier1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        // Plain JPEG, no EXIF at all: tier 0 misses, tier 1 must still
        // produce the 128px-edge thumbnail of the main image.
        let main = RgbaImage::from_pixel(400, 300, Rgba([200, 0, 0, 255]));
        let path = directory.join("plain.jpg");
        std::fs::write(&path, encode_jpeg(&main)).unwrap();

        let result = decode_thumbnail(&path, &|| false).unwrap();
        assert_eq!((result.width, result.height), (128, 96));
        assert_eq!(result.rgba.len(), 128 * 96 * 4);
        assert!(
            result.rgba[0] > 100,
            "expected red main image: {:?}",
            &result.rgba[..4]
        );

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn preview_scales_to_box_and_orients() {
        let directory =
            std::env::temp_dir().join(format!("picasa-rs-preview-fit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        // Raw 64x48, green block at raw top-left, orientation 6: the
        // oriented preview is 48x64 native, fitted into 24x32.
        let mut main = RgbaImage::from_pixel(64, 48, Rgba([200, 0, 0, 255]));
        for y in 0..8 {
            for x in 0..8 {
                main.put_pixel(x, y, Rgba([0, 200, 0, 255]));
            }
        }
        let thumb = RgbaImage::from_pixel(16, 8, Rgba([0, 200, 0, 255]));
        let bytes = jpeg_with_embedded_thumb(
            &encode_jpeg(&main),
            &encode_jpeg(&thumb),
            None,
            None,
            Some(6),
        );
        let path = directory.join("rotated.jpg");
        std::fs::write(&path, &bytes).unwrap();

        let preview = super::decode_preview(&path, 24, 32).unwrap();
        assert_eq!(preview.dimensions(), (24, 32));
        // Orientation 6 moves the raw top-left block to the top-right.
        let corner = preview.get_pixel(23, 0);
        assert!(
            corner[1] > 100 && corner[0] < 100,
            "expected green top-right corner: {corner:?}"
        );

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn probe_dimensions_are_oriented_native_dims() {
        let directory =
            std::env::temp_dir().join(format!("picasa-rs-probe-orient-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        // Raw 64x48 JPEG claiming orientation 6 (rotate 90 CW): the
        // oriented native dims swap to 48x64.
        let main = RgbaImage::from_pixel(64, 48, Rgba([10, 20, 200, 255]));
        let thumb = RgbaImage::from_pixel(16, 8, Rgba([0, 200, 0, 255]));
        let bytes = jpeg_with_embedded_thumb(
            &encode_jpeg(&main),
            &encode_jpeg(&thumb),
            None,
            None,
            Some(6),
        );
        let path = directory.join("rotated.jpg");
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(probe_dimensions(&path), Some((48, 64)));

        let png = directory.join("plain.png");
        RgbaImage::new(40, 30).save(&png).unwrap();
        assert_eq!(probe_dimensions(&png), Some((40, 30)));
        assert_eq!(probe_dimensions(&directory.join("missing.png")), None);

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn decode_fit_returns_exact_fit_rgba_with_raw_source_dims() {
        let directory = std::env::temp_dir().join(format!("picasa-rs-fit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("fit.png");
        RgbaImage::new(40, 30).save(&path).unwrap();

        let fit = decode_fit(&path, 20, 20, &|| false).unwrap();
        assert_eq!(fit.path, path);
        assert_eq!((fit.width, fit.height), (20, 15));
        // Raw native dims (no orientation involved in this fixture).
        assert_eq!((fit.source_width, fit.source_height), (40, 30));
        assert_eq!(fit.orientation, 1);
        assert_eq!(fit.rgba.len(), 20 * 15 * 4);

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn decode_fit_on_jpeg_returns_exact_fit_dims() {
        let directory =
            std::env::temp_dir().join(format!("picasa-rs-fit-jpg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("fit.jpg");
        std::fs::write(
            &path,
            encode_jpeg(&RgbaImage::from_pixel(800, 600, Rgba([120, 80, 200, 255]))),
        )
        .unwrap();

        let fit = decode_fit(&path, 128, 128, &|| false).unwrap();
        assert_eq!((fit.width, fit.height), (128, 96));
        assert_eq!((fit.source_width, fit.source_height), (800, 600));
        assert_eq!(fit.orientation, 1);
        assert_eq!(fit.rgba.len(), 128 * 96 * 4);
        // RGBA order (not BGRA): the fixture colour round-trips, loosely,
        // through JPEG — R and B are far enough apart to catch a swap.
        let px = (48 * fit.width + 64) as usize * 4;
        let pixel = &fit.rgba[px..px + 4];
        assert!(
            pixel[0].abs_diff(120) <= 20 && pixel[2].abs_diff(200) <= 20,
            "expected RGBA round-trip of [120,80,200]: {pixel:?}"
        );

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn decode_fit_orientation_six_keeps_raw_pixels_and_dims() {
        let directory =
            std::env::temp_dir().join(format!("picasa-rs-fit-orient6-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        // Raw 64x48 image, mostly red with a green block at the raw
        // top-left corner, claiming EXIF orientation 6 (display dims
        // swap to 48x64). The embedded-thumbnail fixture helper stamps
        // the IFD0 orientation; `decode_fit` does not use tier 0.
        let mut main = RgbaImage::from_pixel(64, 48, Rgba([200, 0, 0, 255]));
        for y in 0..8 {
            for x in 0..8 {
                main.put_pixel(x, y, Rgba([0, 200, 0, 255]));
            }
        }
        let thumb = RgbaImage::from_pixel(16, 8, Rgba([0, 200, 0, 255]));
        let bytes = jpeg_with_embedded_thumb(
            &encode_jpeg(&main),
            &encode_jpeg(&thumb),
            None,
            None,
            Some(6),
        );
        let path = directory.join("rotated.jpg");
        std::fs::write(&path, &bytes).unwrap();

        // Display-space target 24x32: the oriented native 48x64 fits it
        // exactly halved, so the raw level is the swapped 32x24.
        let fit = decode_fit(&path, 24, 32, &|| false).unwrap();
        assert_eq!((fit.width, fit.height), (32, 24));
        assert_eq!((fit.source_width, fit.source_height), (64, 48));
        assert_eq!(fit.orientation, 6);
        assert_eq!(fit.rgba.len(), 32 * 24 * 4);
        // Corner pixel is unrotated: still the raw top-left (green)
        // block, not the red that orientation 6 would move there.
        assert!(
            fit.rgba[1] > 100 && fit.rgba[0] < 100,
            "expected unrotated green corner: {:?}",
            &fit.rgba[..4]
        );

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn decode_fit_never_upscales() {
        let directory =
            std::env::temp_dir().join(format!("picasa-rs-fit-noupscale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("fit.png");
        RgbaImage::new(40, 30).save(&path).unwrap();

        // A target larger than the image keeps the native dims.
        let fit = decode_fit(&path, 400, 300, &|| false).unwrap();
        assert_eq!((fit.width, fit.height), (40, 30));
        assert_eq!((fit.source_width, fit.source_height), (40, 30));
        assert_eq!(fit.rgba.len(), 40 * 30 * 4);

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn decode_fit_cancelled_is_an_error() {
        let directory =
            std::env::temp_dir().join(format!("picasa-rs-fit-cancelled-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("fit.png");
        RgbaImage::new(40, 30).save(&path).unwrap();

        let error = decode_fit(&path, 20, 20, &|| true).unwrap_err();
        assert!(
            format!("{error:#}").contains("decode cancelled"),
            "unexpected error: {error:#}"
        );

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn wic_scaled_decode_returns_a_dct_candidate_with_bgra_pixels() {
        use super::wic_scaled_decode;

        let directory = std::env::temp_dir().join(format!("picasa-rs-wic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("big.jpg");
        std::fs::write(
            &path,
            encode_jpeg(&RgbaImage::from_pixel(800, 600, Rgba([120, 80, 200, 255]))),
        )
        .unwrap();

        let result = wic_scaled_decode(&path, 800, 600, 128, 128);
        std::fs::remove_dir_all(&directory).unwrap();

        match result {
            Ok((width, height, bgra)) => {
                // Accept any DCT candidate at or below the native size.
                assert!(
                    (1..=800).contains(&width) && (1..=600).contains(&height),
                    "unexpected WIC size {width}x{height}"
                );
                assert_eq!(bgra.len(), width as usize * height as usize * 4);
                // BGRA pixel order: fixture RGBA [120,80,200] round-trips
                // as BGRA [200,80,120] (loosely, through JPEG).
                let px = ((height / 2) * width + width / 2) as usize * 4;
                let pixel = &bgra[px..px + 4];
                assert!(
                    pixel[0].abs_diff(200) <= 20
                        && pixel[1].abs_diff(80) <= 20
                        && pixel[2].abs_diff(120) <= 20,
                    "expected BGRA round-trip of [200,80,120]: {pixel:?}"
                );
            }
            // COM/WIC unavailable in this environment: the decode_fit
            // fallback path covers this case, so skipping is acceptable.
            // An unexpected size (or a ceiling breach) is a real failure,
            // not an availability problem, and must not be skipped.
            Err(error) => {
                let message = format!("{error:#}");
                assert!(
                    !message.contains("unexpected scaled size"),
                    "unexpected WIC scaled size: {message}"
                );
                assert!(
                    !message.contains("exceeds the decode ceiling"),
                    "WIC scaled size exceeds the decode ceiling: {message}"
                );
                eprintln!("WIC scaled decode unavailable, skipping: {message}");
            }
        }
    }
}
