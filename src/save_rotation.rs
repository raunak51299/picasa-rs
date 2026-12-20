//! Permanent rotation saves (`Ctrl+S`): write the session rotation into
//! the file itself. JPEGs get a lossless EXIF orientation rewrite; other
//! still formats are decoded, rotated, and re-encoded in place.

use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use image::ImageEncoder;

use crate::loader::decoder;
use crate::rotate;

/// 2x2 signed-permutation matrices `[[a, b], [c, d]]` mapping stored
/// pixel coordinates to displayed coordinates for EXIF orientations
/// 1..=8 (index 0 = orientation 1). A clockwise quarter turn on screen
/// is `[[0, -1], [1, 0]]`; composing orientations is matrix
/// multiplication in this group, so no hand-built lookup table can
/// drift from `orient_rgba`'s pixel semantics.
const ORIENTATION_MATRICES: [(i32, i32, i32, i32); 8] = [
    (1, 0, 0, 1),
    (-1, 0, 0, 1),
    (-1, 0, 0, -1),
    (1, 0, 0, -1),
    (0, 1, 1, 0),
    (0, -1, 1, 0),
    (0, -1, -1, 0),
    (0, 1, -1, 0),
];

type Matrix = (i32, i32, i32, i32);

fn multiply(p: Matrix, m: Matrix) -> Matrix {
    (
        p.0 * m.0 + p.1 * m.2,
        p.0 * m.1 + p.1 * m.3,
        p.2 * m.0 + p.3 * m.2,
        p.2 * m.1 + p.3 * m.3,
    )
}

fn clockwise_turns(turns: u8) -> Matrix {
    // One clockwise quarter turn, raised to the normalized count.
    const TURN: Matrix = (0, -1, 1, 0);
    let mut result = (1, 0, 0, 1);
    for _ in 0..turns % 4 {
        result = multiply(TURN, result);
    }
    result
}

/// Compose a clockwise quarter-turn count onto an EXIF orientation,
/// returning the orientation that displays the stored pixels rotated.
pub fn compose_orientation(current: u16, turns_cw: u8) -> u16 {
    let current = current.clamp(1, 8);
    let composed = multiply(
        clockwise_turns(turns_cw),
        ORIENTATION_MATRICES[(current - 1) as usize],
    );
    ORIENTATION_MATRICES
        .iter()
        .position(|matrix| *matrix == composed)
        .map(|index| index as u16 + 1)
        .unwrap_or(current)
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Replace `path` with `bytes` via a synced temp file in the same
/// directory, so a crash mid-save never truncates the original.
fn atomic_replace(path: &Path, bytes: &[u8]) -> Result<()> {
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp = path.with_file_name(format!(
        ".picasa-rs-save-{}-{counter}.tmp",
        std::process::id()
    ));
    let write_result = (|| -> Result<()> {
        let mut file = std::fs::File::create(&temp)
            .with_context(|| format!("could not create the save file for {}", path.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("could not write {}", temp.display()))?;
        file.sync_all()
            .with_context(|| format!("could not sync {}", temp.display()))?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    std::fs::rename(&temp, path).with_context(|| {
        let _ = std::fs::remove_file(&temp);
        format!("could not replace {}", path.display())
    })
}

fn extension_lowercase(path: &Path) -> String {
    path.extension()
        .map(|extension| extension.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// Save `turns_cw` clockwise quarter turns into the photo at `path`.
/// The file is replaced atomically; on error it is left untouched.
pub fn save_rotation(path: &Path, turns_cw: u8) -> Result<()> {
    let turns = turns_cw % 4;
    if turns == 0 {
        bail!("the photo is not rotated");
    }
    match extension_lowercase(path).as_str() {
        // JPEG: rewrite only the EXIF orientation tag (lossless, every
        // other byte including the scan and all metadata is preserved).
        "jpg" | "jpeg" | "jfif" => {
            let current = rotate::read_orientation_file(path).unwrap_or(1);
            let orientation = compose_orientation(current, turns);
            let bytes = std::fs::read(path)
                .with_context(|| format!("could not read {}", path.display()))?;
            let rewritten = rotate::rewrite_jpeg_orientation(&bytes, orientation)
                .context("could not rewrite the JPEG orientation")?;
            atomic_replace(path, &rewritten)
        }
        // Still formats: decode oriented, rotate the pixels, re-encode.
        "png" | "webp" | "bmp" | "tif" | "tiff" | "gif" => {
            let extension = extension_lowercase(path);
            if extension == "gif" || extension == "webp" {
                // Saving an animation would need every frame rotated;
                // refuse rather than silently flatten it to a still.
                let animation =
                    decoder::decode_animation(path, 1, &|| false).with_context(|| {
                        format!("could not check whether {} is animated", path.display())
                    })?;
                if animation.frames.len() > 1 {
                    bail!("animated images cannot be saved rotated yet");
                }
            }
            let oriented = decoder::decode_oriented_rgba(path)
                .with_context(|| format!("could not decode {}", path.display()))?;
            let rotated = match turns {
                1 => image::imageops::rotate90(&oriented),
                2 => image::imageops::rotate180(&oriented),
                _ => image::imageops::rotate270(&oriented),
            };
            let (width, height) = (rotated.width(), rotated.height());
            let mut bytes = Vec::new();
            let encoded = match extension.as_str() {
                "png" => image::codecs::png::PngEncoder::new(&mut bytes).write_image(
                    rotated.as_raw(),
                    width,
                    height,
                    image::ExtendedColorType::Rgba8,
                ),
                "webp" => image::codecs::webp::WebPEncoder::new_lossless(&mut bytes).write_image(
                    rotated.as_raw(),
                    width,
                    height,
                    image::ExtendedColorType::Rgba8,
                ),
                "bmp" => image::codecs::bmp::BmpEncoder::new(&mut bytes).write_image(
                    rotated.as_raw(),
                    width,
                    height,
                    image::ExtendedColorType::Rgba8,
                ),
                "tif" | "tiff" => {
                    image::codecs::tiff::TiffEncoder::new(std::io::Cursor::new(&mut bytes))
                        .write_image(
                            rotated.as_raw(),
                            width,
                            height,
                            image::ExtendedColorType::Rgba8,
                        )
                }
                _ => image::codecs::gif::GifEncoder::new(&mut bytes).write_image(
                    rotated.as_raw(),
                    width,
                    height,
                    image::ExtendedColorType::Rgba8,
                ),
            };
            encoded.with_context(|| format!("could not encode {}", path.display()))?;
            atomic_replace(path, &bytes)
        }
        _ => bail!("rotation can only be saved to a JPEG, PNG, WebP, BMP, TIFF, or GIF file"),
    }
}

#[cfg(test)]
mod tests {
    use super::{compose_orientation, save_rotation};
    use crate::loader::decoder::orient_rgba;
    use crate::rotate::{read_orientation_file, rewrite_jpeg_orientation};
    use std::path::{Path, PathBuf};

    fn sample() -> image::RgbaImage {
        // 2x3 with distinct pixels: value encodes (x, y).
        let mut image = image::RgbaImage::new(2, 3);
        for y in 0..3 {
            for x in 0..2 {
                let v = (y * 2 + x) as u8 * 40;
                image.put_pixel(x, y, image::Rgba([v, 255 - v, 7, 255]));
            }
        }
        image
    }

    fn rotate_cw(image: &image::RgbaImage, turns: u8) -> image::RgbaImage {
        match turns % 4 {
            1 => image::imageops::rotate90(image),
            2 => image::imageops::rotate180(image),
            3 => image::imageops::rotate270(image),
            _ => image.clone(),
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("picasa-rs-save-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_image(path: &Path, image: &image::RgbaImage, format: image::ImageFormat) {
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgba8(image.clone())
            .write_to(&mut std::io::Cursor::new(&mut bytes), format)
            .unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn read_pixels(path: &Path) -> image::RgbaImage {
        image::open(path).unwrap().to_rgba8()
    }

    #[test]
    fn composed_orientation_equals_orient_then_rotate() {
        let source = sample();
        for orientation in 1..=8u16 {
            for turns in 1..=3u8 {
                let expected = rotate_cw(&orient_rgba(&source, orientation as u8), turns);
                let composed = compose_orientation(orientation, turns);
                let actual = orient_rgba(&source, composed as u8);
                assert_eq!(
                    (actual.width(), actual.height()),
                    (expected.width(), expected.height()),
                    "orientation {orientation} + {turns} turns: dimensions"
                );
                assert_eq!(
                    actual.as_raw(),
                    expected.as_raw(),
                    "orientation {orientation} + {turns} turns must \
                     equal orienting with {composed}"
                );
            }
        }
        // Four turns compose back to the original orientation.
        for orientation in 1..=8u16 {
            assert_eq!(compose_orientation(orientation, 4), orientation);
        }
    }

    #[test]
    fn jpeg_save_sets_orientation_losslessly() {
        let dir = temp_dir("jpeg");
        let path = dir.join("photo.jpg");
        write_image(&path, &sample(), image::ImageFormat::Jpeg);
        let before = std::fs::read(&path).unwrap();
        let shown_before = orient_rgba(&read_pixels(&path), 1);

        save_rotation(&path, 1).unwrap();

        assert_eq!(read_orientation_file(&path).unwrap(), 6);
        let shown_after = orient_rgba(&read_pixels(&path), 6);
        assert_eq!(shown_after.as_raw(), rotate_cw(&shown_before, 1).as_raw());
        // The compressed scan is untouched: same length, and the only
        // inserted bytes are the new EXIF segment.
        let after = std::fs::read(&path).unwrap();
        assert!(after.len() >= before.len());
        assert!(after.windows(4).any(|w| w == b"Exif"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn jpeg_save_composes_with_existing_orientation() {
        let dir = temp_dir("jpeg6");
        let path = dir.join("photo.jpg");
        write_image(&path, &sample(), image::ImageFormat::Jpeg);
        // Pretend the camera stored it sideways (orientation 6).
        let bytes = std::fs::read(&path).unwrap();
        let sideways = rewrite_jpeg_orientation(&bytes, 6).unwrap();
        std::fs::write(&path, sideways).unwrap();
        let shown_before = orient_rgba(&read_pixels(&path), 6);

        save_rotation(&path, 1).unwrap();

        assert_eq!(read_orientation_file(&path).unwrap(), 3);
        let shown_after = orient_rgba(&read_pixels(&path), 3);
        assert_eq!(shown_after.as_raw(), rotate_cw(&shown_before, 1).as_raw());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn png_save_rotates_the_pixels() {
        let dir = temp_dir("png");
        let path = dir.join("photo.png");
        write_image(&path, &sample(), image::ImageFormat::Png);

        save_rotation(&path, 1).unwrap();

        let saved = read_pixels(&path);
        assert_eq!((saved.width(), saved.height()), (3, 2));
        assert_eq!(saved.as_raw(), rotate_cw(&sample(), 1).as_raw());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn animated_gif_save_is_refused_and_file_untouched() {
        let dir = temp_dir("gif");
        let path = dir.join("anim.gif");
        let mut bytes = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(std::io::Cursor::new(&mut bytes));
            encoder.encode_frame(image::Frame::new(sample())).unwrap();
            encoder.encode_frame(image::Frame::new(sample())).unwrap();
        }
        std::fs::write(&path, &bytes).unwrap();

        assert!(save_rotation(&path, 1).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn zero_turns_is_rejected() {
        let dir = temp_dir("zero");
        let path = dir.join("photo.png");
        write_image(&path, &sample(), image::ImageFormat::Png);
        assert!(save_rotation(&path, 0).is_err());
        assert!(save_rotation(&path, 4).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
