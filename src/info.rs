//! Read and format the metadata shown in the info panel.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use exif::{Context, Exif, Field, In, Reader, Tag, Value};

const MAX_BINARY_BYTES: usize = 64;
const MAX_VALUE_CHARS: usize = 240;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataEntry {
    pub tag: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataSection {
    pub label: String,
    pub entries: Vec<MetadataEntry>,
}

#[derive(Debug, Default)]
pub struct PhotoInfo {
    pub file_name: String,
    pub dimensions: Option<(u32, u32)>,
    pub file_size: Option<u64>,
    pub date: Option<String>,
    pub camera: Option<String>,
    pub lens: Option<String>,
    pub exposure: Option<String>,
    pub aperture: Option<String>,
    pub iso: Option<u32>,
    pub focal_length: Option<String>,
    pub gps: Option<String>,
    /// Google Maps URL for the photo's GPS coordinates.
    pub gps_map_url: Option<String>,
    /// Every EXIF field, grouped by IFD and tag context.
    pub metadata: Vec<MetadataSection>,
}

pub fn read(path: &Path) -> PhotoInfo {
    let file_name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let file_size = std::fs::metadata(path).ok().map(|metadata| metadata.len());

    let exif = File::open(path).ok().and_then(|file| {
        Reader::new()
            .read_from_container(&mut BufReader::new(file))
            .ok()
    });

    let orientation = exif
        .as_ref()
        .and_then(|exif| exif.get_field(Tag::Orientation, In::PRIMARY))
        .and_then(|field| field.value.get_uint(0))
        .unwrap_or(1);
    let dimensions = header_dimensions(path)
        .or_else(|| {
            exif.as_ref().and_then(|exif| {
                let width = exif
                    .get_field(Tag::PixelXDimension, In::PRIMARY)
                    .and_then(|field| field.value.get_uint(0))?;
                let height = exif
                    .get_field(Tag::PixelYDimension, In::PRIMARY)
                    .and_then(|field| field.value.get_uint(0))?;
                Some((width, height))
            })
        })
        .map(|(width, height)| {
            if orientation >= 5 {
                (height, width)
            } else {
                (width, height)
            }
        });

    let Some(exif) = exif else {
        return PhotoInfo {
            file_name,
            dimensions,
            file_size,
            ..PhotoInfo::default()
        };
    };

    let ascii = |tag: Tag| {
        exif.get_field(tag, In::PRIMARY)
            .and_then(|field| match &field.value {
                Value::Ascii(values) => values.first().map(|bytes| {
                    String::from_utf8_lossy(bytes)
                        .trim_end_matches('\0')
                        .trim()
                        .to_string()
                }),
                _ => None,
            })
            .filter(|text| !text.is_empty())
    };
    let rational = |tag: Tag| {
        exif.get_field(tag, In::PRIMARY)
            .and_then(|field| match &field.value {
                Value::Rational(values) => values.first().map(|value| value.to_f64()),
                _ => None,
            })
            .filter(|value| value.is_finite())
    };

    let make = ascii(Tag::Make);
    let model = ascii(Tag::Model);
    let camera = match (make, model) {
        (Some(make), Some(model)) => {
            if model.to_lowercase().starts_with(&make.to_lowercase()) {
                Some(model)
            } else {
                Some(format!("{make} {model}"))
            }
        }
        (None, model) => model,
        (make, None) => make,
    };

    let date = ascii(Tag::DateTimeOriginal)
        .or_else(|| ascii(Tag::DateTimeDigitized))
        .or_else(|| ascii(Tag::DateTime))
        .and_then(|raw| format_exif_date(&raw));

    let exposure = rational(Tag::ExposureTime)
        .filter(|seconds| *seconds > 0.0)
        .map(format_exposure);
    let aperture = rational(Tag::FNumber)
        .filter(|number| *number > 0.0)
        .map(|number| format!("f/{number:.1}"));
    let iso = exif
        .get_field(Tag::PhotographicSensitivity, In::PRIMARY)
        .and_then(|field| field.value.get_uint(0));
    let focal_length = rational(Tag::FocalLength).map(|mm| {
        let equivalent = exif
            .get_field(Tag::FocalLengthIn35mmFilm, In::PRIMARY)
            .and_then(|field| field.value.get_uint(0))
            .filter(|value| *value > 0);
        match equivalent {
            Some(equivalent) => format!("{} mm ({} mm equiv.)", format_mm(mm), equivalent),
            None => format!("{} mm", format_mm(mm)),
        }
    });

    let gps_position = gps_position(&exif);
    let gps = gps_position.as_ref().map(GpsPosition::display);
    let gps_map_url = gps_position.as_ref().map(GpsPosition::maps_url);
    let metadata = collect_metadata(&exif);

    PhotoInfo {
        file_name,
        dimensions,
        file_size,
        date,
        camera,
        lens: ascii(Tag::LensModel),
        exposure,
        aperture,
        iso,
        focal_length,
        gps,
        gps_map_url,
        metadata,
    }
}

#[derive(Default)]
struct MetadataSectionBuilder {
    entries: Vec<MetadataEntry>,
    by_tag: HashMap<Tag, usize>,
}

impl MetadataSectionBuilder {
    fn push(&mut self, tag: Tag, label: String, value: String) {
        if let Some(&index) = self.by_tag.get(&tag) {
            self.entries[index] = MetadataEntry { tag: label, value };
        } else {
            self.by_tag.insert(tag, self.entries.len());
            self.entries.push(MetadataEntry { tag: label, value });
        }
    }
}

fn collect_metadata(exif: &Exif) -> Vec<MetadataSection> {
    let mut sections: BTreeMap<(In, Context), MetadataSectionBuilder> = BTreeMap::new();
    for field in exif.fields() {
        sections
            .entry((field.ifd_num, field.tag.context()))
            .or_default()
            .push(field.tag, tag_label(field.tag), value_text(exif, field));
    }
    sections
        .into_iter()
        .map(|((ifd, context), section)| MetadataSection {
            label: section_label(ifd, context),
            entries: section.entries,
        })
        .collect()
}

fn section_label(ifd: In, context: Context) -> String {
    let base = match ifd.index() {
        0 => "Image".to_string(),
        1 => "Thumbnail".to_string(),
        index => format!("IFD {index}"),
    };
    let suffix = match context {
        Context::Tiff => return base,
        Context::Exif => "EXIF",
        Context::Gps => "GPS",
        Context::Interop => "Interoperability",
        _ => "Metadata",
    };
    if ifd.index() == 0 {
        suffix.to_string()
    } else {
        format!("{base} {suffix}")
    }
}

fn tag_label(tag: Tag) -> String {
    if tag.description().is_some() {
        tag.to_string()
    } else {
        format!("Tag 0x{:04X}", tag.number())
    }
}

fn value_text(exif: &Exif, field: &Field) -> String {
    if let Some(comment) = user_comment_text(field) {
        return truncate_chars(&comment, MAX_VALUE_CHARS);
    }
    match binary_summary(&field.value) {
        Some(summary) => summary,
        None => truncate_chars(
            &strip_display_quotes(&field.display_value().with_unit(exif).to_string()),
            MAX_VALUE_CHARS,
        ),
    }
}

/// Undo the exif crate's quoted-string display form: ASCII values
/// render as `"..."` with `\"`, `\\`, and `\xHH` escapes (joined by
/// `, ` when several), so `"Canon"` shows a literal pair of quotes in
/// the panel. Rewrite each quoted span back to its literal text —
/// unescaping `\"`/`\\` and decoding `\xHH` byte runs as UTF-8 lossy —
/// leaving everything else (numbers, units, `[reserved ...]`) intact.
fn strip_display_quotes(text: &str) -> String {
    if !text.contains('"') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '"' {
            out.push(c);
            continue;
        }
        // Inside a quoted span: copy until the unescaped closing quote.
        let mut span: Vec<u8> = Vec::new();
        let mut closed = false;
        while let Some(c) = chars.next() {
            match c {
                '"' => {
                    closed = true;
                    break;
                }
                '\\' => match chars.next() {
                    Some(escaped @ ('"' | '\\')) => span.push(escaped as u8),
                    Some('x') => {
                        let hi = chars.next().and_then(|h| h.to_digit(16));
                        let lo = chars.next().and_then(|l| l.to_digit(16));
                        match (hi, lo) {
                            (Some(hi), Some(lo)) => span.push((hi * 16 + lo) as u8),
                            _ => span.extend_from_slice(b"\\x"),
                        }
                    }
                    Some(other) => {
                        span.push(b'\\');
                        span.extend_from_slice(other.encode_utf8(&mut [0u8; 4]).as_bytes());
                    }
                    None => span.push(b'\\'),
                },
                _ => span.extend_from_slice(c.encode_utf8(&mut [0u8; 4]).as_bytes()),
            }
        }
        if closed {
            out.push_str(&String::from_utf8_lossy(&span));
        } else {
            // Unterminated span: keep the original quoting verbatim.
            out.push('"');
            out.push_str(&String::from_utf8_lossy(&span));
        }
    }
    out
}

fn user_comment_text(field: &Field) -> Option<String> {
    if field.tag != Tag::UserComment {
        return None;
    }
    let bytes = match &field.value {
        Value::Undefined(bytes, _) | Value::Byte(bytes) => bytes.as_slice(),
        _ => return None,
    };
    let text = bytes.strip_prefix(b"ASCII\0\0\0")?;
    let text = String::from_utf8_lossy(text)
        .trim_end_matches('\0')
        .trim()
        .to_string();
    (!text.is_empty()).then_some(text)
}

fn binary_summary(value: &Value) -> Option<String> {
    let length = match value {
        Value::Undefined(bytes, _) | Value::Byte(bytes) => bytes.len(),
        _ => return None,
    };
    (length > MAX_BINARY_BYTES).then(|| format!("{length} bytes of binary data"))
}

fn truncate_chars(text: &str, max: usize) -> String {
    let mut chars = text.chars();
    let mut result: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        result.push('…');
    }
    result
}

fn header_dimensions(path: &Path) -> Option<(u32, u32)> {
    image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()
}

#[derive(Debug, Clone, PartialEq)]
struct GpsPosition {
    latitude: f64,
    longitude: f64,
    latitude_ref: String,
    longitude_ref: String,
}

impl GpsPosition {
    fn display(&self) -> String {
        format!(
            "{:.6}° {}, {:.6}° {}",
            self.latitude.abs(),
            self.latitude_ref,
            self.longitude.abs(),
            self.longitude_ref
        )
    }

    fn maps_url(&self) -> String {
        format!(
            "https://www.google.com/maps/search/?api=1&query={:.6},{:.6}",
            self.latitude, self.longitude
        )
    }
}

fn gps_parts(exif: &Exif) -> Option<(f64, f64, String, String)> {
    // A coordinate is only trusted with an in-range magnitude and the
    // hemisphere letter it was recorded with; corrupt EXIF must not
    // produce bogus coordinates or a wrong maps link.
    let coordinate =
        |tag: Tag, reference_tag: Tag, max_degrees: f64, positive: &str, negative: &str| {
            let values = match &exif.get_field(tag, In::PRIMARY)?.value {
                Value::Rational(values) if values.len() >= 3 => values,
                _ => return None,
            };
            let decimal = dms_to_decimal(values)?;
            if decimal > max_degrees {
                return None;
            }
            let reference = exif
                .get_field(reference_tag, In::PRIMARY)
                .and_then(|field| match &field.value {
                    Value::Ascii(values) => values.first().map(|bytes| {
                        String::from_utf8_lossy(bytes)
                            .trim_end_matches('\0')
                            .trim()
                            .to_uppercase()
                    }),
                    _ => None,
                })
                .unwrap_or_default();
            if reference != positive && reference != negative {
                return None;
            }
            let signed = if reference == negative {
                -decimal
            } else {
                decimal
            };
            Some((signed, reference))
        };

    let (latitude, latitude_ref) =
        coordinate(Tag::GPSLatitude, Tag::GPSLatitudeRef, 90.0, "N", "S")?;
    let (longitude, longitude_ref) =
        coordinate(Tag::GPSLongitude, Tag::GPSLongitudeRef, 180.0, "E", "W")?;
    Some((latitude, longitude, latitude_ref, longitude_ref))
}

fn gps_position(exif: &Exif) -> Option<GpsPosition> {
    let (latitude, longitude, latitude_ref, longitude_ref) = gps_parts(exif)?;
    Some(GpsPosition {
        latitude,
        longitude,
        latitude_ref,
        longitude_ref,
    })
}

/// Signed decimal degrees `(lat, lon)` for the map scanner; `None` when the
/// EXIF GPS tags are missing or fail validation (same rules as the info
/// panel's GPS display).
pub(crate) fn gps_coordinates(exif: &Exif) -> Option<(f64, f64)> {
    gps_parts(exif).map(|(lat, lon, _, _)| (lat, lon))
}

pub fn dms_to_decimal(values: &[exif::Rational]) -> Option<f64> {
    if values.len() < 3 {
        return None;
    }
    let degrees = values[0].to_f64();
    let minutes = values[1].to_f64();
    let seconds = values[2].to_f64();
    if !degrees.is_finite()
        || !minutes.is_finite()
        || !seconds.is_finite()
        || degrees < 0.0
        || !(0.0..60.0).contains(&minutes)
        || !(0.0..60.0).contains(&seconds)
    {
        return None;
    }
    Some(degrees + minutes / 60.0 + seconds / 3600.0)
}

pub fn format_exposure(seconds: f64) -> String {
    if seconds >= 1.0 {
        if (seconds - seconds.round()).abs() < 0.05 {
            format!("{seconds:.0} s")
        } else {
            format!("{seconds:.1} s")
        }
    } else {
        let denominator = (1.0 / seconds).round().max(1.0);
        format!("1/{denominator:.0} s")
    }
}

fn format_mm(mm: f64) -> String {
    if (mm - mm.round()).abs() < 0.05 {
        format!("{mm:.0}")
    } else {
        format!("{mm:.1}")
    }
}

pub fn format_file_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let bytes = bytes as f64;
    if bytes >= GB {
        format!("{:.2} GB", bytes / GB)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes / MB)
    } else if bytes >= KB {
        format!("{:.0} KB", bytes / KB)
    } else {
        format!("{bytes:.0} B")
    }
}

/// Strictly parse `YYYY:MM:DD HH:MM[:SS]` into components. Seconds are 0
/// when the `:SS` suffix is absent; a malformed suffix is rejected.
fn parse_exif_datetime(raw: &str) -> Option<(i32, u32, u32, u32, u32, u32)> {
    let raw = raw.trim();
    let (date, time) = raw.split_once(' ')?;
    let mut date_parts = date.split(':');
    let year = date_parts.next()?;
    let month = date_parts.next()?;
    let day = date_parts.next()?;
    if date_parts.next().is_some()
        || year.len() != 4
        || month.len() != 2
        || day.len() != 2
        || !year.chars().all(|c| c.is_ascii_digit())
        || !month.chars().all(|c| c.is_ascii_digit())
        || !day.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let year_number: i32 = year.parse().ok()?;
    let month_number: u32 = month.parse().ok()?;
    let day_number: u32 = day.parse().ok()?;
    if !(1..=12).contains(&month_number) || !(1..=31).contains(&day_number) {
        return None;
    }
    let head = time.get(..5)?;
    let hour: u32 = head.get(..2)?.parse().ok()?;
    let minute: u32 = head.get(3..5)?.parse().ok()?;
    if head.as_bytes().get(2) != Some(&b':') || hour > 23 || minute > 59 {
        return None;
    }
    let rest = &time[5..];
    let second = if rest.is_empty() {
        0
    } else if let Some(seconds) = rest.strip_prefix(':')
        && seconds.len() == 2
        && seconds.chars().all(|c| c.is_ascii_digit())
    {
        let seconds: u32 = seconds.parse().ok()?;
        if seconds > 59 {
            return None;
        }
        seconds
    } else {
        return None;
    };
    Some((year_number, month_number, day_number, hour, minute, second))
}

/// `2024:05:17 14:03:21` becomes `2024-05-17 14:03`.
pub fn format_exif_date(raw: &str) -> Option<String> {
    let (year, month, day, hour, minute, _second) = parse_exif_datetime(raw)?;
    Some(format!(
        "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}"
    ))
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Hinnant's
/// algorithm). Used only for ordering/filtering consistency — EXIF
/// timestamps carry no timezone, so the result is naive wall time as-if-UTC.
fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year } as i64;
    let era = year.div_euclid(400);
    let yoe = year - era * 400; // [0, 399]
    let mp = ((month + 9) % 12) as i64; // Mar=0 .. Feb=11
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `2024:02:29 12:00:00` becomes Unix seconds (naive, as-if-UTC).
pub fn exif_datetime_to_unix(raw: &str) -> Option<i64> {
    let (year, month, day, hour, minute, second) = parse_exif_datetime(raw)?;
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour as i64 * 3_600 + minute as i64 * 60 + second as i64)
}

/// Inverse of `days_from_civil` (Hinnant): days since 1970-01-01 ->
/// `(year, month, day)` in the proleptic Gregorian calendar.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// Unix seconds (naive, as-if-UTC) -> `YYYY-MM-DD`.
pub fn format_unix_date(timestamp: i64) -> String {
    let (year, month, day) = civil_from_days(timestamp.div_euclid(86_400));
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use exif::Rational;

    #[test]
    fn exposure_uses_fractions_below_one_second() {
        assert_eq!(format_exposure(1.0 / 125.0), "1/125 s");
        assert_eq!(format_exposure(0.5), "1/2 s");
        assert_eq!(format_exposure(2.0), "2 s");
        assert_eq!(format_exposure(2.5), "2.5 s");
    }

    #[test]
    fn gps_dms_is_converted_to_decimal_degrees() {
        let paris = [
            Rational { num: 48, denom: 1 },
            Rational { num: 51, denom: 1 },
            Rational { num: 30, denom: 1 },
        ];
        let decimal = dms_to_decimal(&paris).unwrap();
        assert!((decimal - 48.858_333).abs() < 0.001);
        assert!(dms_to_decimal(&paris[..2]).is_none());

        // Out-of-range components are rejected, not converted.
        let bad_minutes = [
            Rational { num: 48, denom: 1 },
            Rational { num: 60, denom: 1 },
            Rational { num: 0, denom: 1 },
        ];
        assert!(dms_to_decimal(&bad_minutes).is_none());
        let zero_denom = [
            Rational { num: 1, denom: 0 },
            Rational { num: 0, denom: 1 },
            Rational { num: 0, denom: 1 },
        ];
        assert!(dms_to_decimal(&zero_denom).is_none());
    }

    #[test]
    fn file_sizes_use_binary_units() {
        assert_eq!(format_file_size(512), "512 B");
        assert_eq!(format_file_size(2048), "2 KB");
        assert_eq!(format_file_size(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(format_file_size(3 * 1024 * 1024 * 1024), "3.00 GB");
    }

    #[test]
    fn exif_dates_are_reformatted_and_validated() {
        assert_eq!(
            format_exif_date("2024:05:17 14:03:21").as_deref(),
            Some("2024-05-17 14:03")
        );
        assert_eq!(format_exif_date("not a date"), None);
        assert_eq!(format_exif_date("2024:5:17 14:03:21"), None);
        assert_eq!(format_exif_date("2024:13:17 14:03:21"), None);
        assert_eq!(format_exif_date("2024:05:32 14:03:21"), None);
        assert_eq!(format_exif_date("2024:05:17 25:03:21"), None);
        assert_eq!(format_exif_date("2024:05:17 14:60:21"), None);
    }

    #[test]
    fn exif_datetime_converts_to_unix_seconds() {
        assert_eq!(exif_datetime_to_unix("1970:01:01 00:00:00"), Some(0));
        assert_eq!(
            exif_datetime_to_unix("2024:02:29 12:00:00"),
            Some(1_709_208_000)
        );
        assert_eq!(exif_datetime_to_unix("2024:13:01 00:00:00"), None);
        assert_eq!(exif_datetime_to_unix("2024:01:32 00:00:00"), None);
        assert_eq!(exif_datetime_to_unix("2024:01:01 24:00:00"), None);
        assert_eq!(exif_datetime_to_unix("2024:1:01 00:00:00"), None);
    }

    #[test]
    fn unix_seconds_format_as_date() {
        assert_eq!(format_unix_date(0), "1970-01-01");
        assert_eq!(format_unix_date(-86_400), "1969-12-31");
        assert_eq!(format_unix_date(1_709_164_800), "2024-02-29");
        assert_eq!(format_unix_date(1_709_208_000), "2024-02-29");
        assert_eq!(format_unix_date(951_782_400), "2000-02-29");
    }

    #[test]
    fn missing_metadata_is_reported_as_none() {
        let info = read(&std::env::temp_dir().join("picasa-rs-does-not-exist.jpg"));
        assert!(info.dimensions.is_none());
        assert!(info.camera.is_none());
        assert!(info.gps.is_none());
        assert!(info.gps_map_url.is_none());
        assert!(info.metadata.is_empty());
    }

    #[test]
    fn gps_coordinates_link_to_google_maps() {
        let position = GpsPosition {
            latitude: 48.858333,
            longitude: 2.294444,
            latitude_ref: "N".to_string(),
            longitude_ref: "E".to_string(),
        };
        assert_eq!(position.display(), "48.858333° N, 2.294444° E");
        assert_eq!(
            position.maps_url(),
            "https://www.google.com/maps/search/?api=1&query=48.858333,2.294444"
        );

        let southern = GpsPosition {
            latitude: -33.856784,
            longitude: 151.215297,
            latitude_ref: "S".to_string(),
            longitude_ref: "E".to_string(),
        };
        assert_eq!(southern.display(), "33.856784° S, 151.215297° E");
        assert!(southern.maps_url().ends_with("query=-33.856784,151.215297"));
    }

    #[test]
    fn unknown_tags_stay_visible_by_number() {
        assert_eq!(
            tag_label(Tag(Context::Tiff, 0x1234)),
            "Tag 0x1234".to_string()
        );
        assert_eq!(tag_label(Tag::Make), "Make".to_string());
    }

    #[test]
    fn metadata_sections_are_named_by_ifd_and_context() {
        assert_eq!(section_label(In::PRIMARY, Context::Tiff), "Image");
        assert_eq!(section_label(In::PRIMARY, Context::Exif), "EXIF");
        assert_eq!(section_label(In::PRIMARY, Context::Gps), "GPS");
        assert_eq!(
            section_label(In::PRIMARY, Context::Interop),
            "Interoperability"
        );
        assert_eq!(section_label(In::THUMBNAIL, Context::Tiff), "Thumbnail");
        assert_eq!(
            section_label(In::THUMBNAIL, Context::Exif),
            "Thumbnail EXIF"
        );
        assert_eq!(section_label(In(2), Context::Tiff), "IFD 2");
    }

    #[test]
    fn large_binary_values_are_summarised() {
        assert_eq!(binary_summary(&Value::Undefined(vec![0; 64], 0)), None);
        assert_eq!(
            binary_summary(&Value::Undefined(vec![0; 65], 0)).as_deref(),
            Some("65 bytes of binary data")
        );
        assert_eq!(binary_summary(&Value::Byte(vec![1; 3])), None);
    }

    #[test]
    fn long_values_are_truncated_on_a_character_boundary() {
        assert_eq!(truncate_chars("abcdef", 4), "abcd…");
        assert_eq!(truncate_chars("abcd", 4), "abcd");
        assert_eq!(truncate_chars("éééé", 2), "éé…");
    }

    #[test]
    fn ascii_user_comments_are_decoded() {
        let comment = Field {
            tag: Tag::UserComment,
            ifd_num: In::PRIMARY,
            value: Value::Byte(b"ASCII\0\0\0A short note.\0".to_vec()),
        };
        assert_eq!(
            user_comment_text(&comment).as_deref(),
            Some("A short note.")
        );

        let comment = Field {
            tag: Tag::UserComment,
            ifd_num: In::PRIMARY,
            value: Value::Undefined(b"ASCII\0\0\0A test comment".to_vec(), 0),
        };
        assert_eq!(
            user_comment_text(&comment).as_deref(),
            Some("A test comment")
        );

        let not_a_comment = Field {
            tag: Tag::Make,
            ifd_num: In::PRIMARY,
            value: Value::Byte(b"ASCII\0\0\0".to_vec()),
        };
        assert!(user_comment_text(&not_a_comment).is_none());
    }

    #[test]
    fn quoted_display_values_are_unquoted_and_unescaped() {
        // Single string: wrapping quotes removed.
        assert_eq!(strip_display_quotes("\"Canon\""), "Canon");
        // Multiple strings stay comma-joined, each unquoted.
        assert_eq!(strip_display_quotes("\"a\", \"b\""), "a, b");
        // Escaped quote/backslash inside recover the literal chars.
        assert_eq!(
            strip_display_quotes("\"say \\\"hi\\\" \\\\ ok\""),
            "say \"hi\" \\ ok"
        );
        // Hex escapes decode back to bytes/chars.
        assert_eq!(strip_display_quotes("\"caf\\xC3\\xA9\""), "café");
        // A unit suffix passes through untouched.
        assert_eq!(
            strip_display_quotes("\"72\" pixels per inch"),
            "72 pixels per inch"
        );
        // Unquoted text is unchanged.
        assert_eq!(strip_display_quotes("72"), "72");
        assert_eq!(
            strip_display_quotes("[reserved compression 1]"),
            "[reserved compression 1]"
        );
        // Degenerate quotes: empty and lone quote survive intact.
        assert_eq!(strip_display_quotes("\"\""), "");
        assert_eq!(strip_display_quotes("\""), "\"");
    }

    #[test]
    fn read_metadata_values_have_no_display_quotes() {
        // End-to-end: a JPEG whose EXIF carries Make="Canon" must land
        // in the metadata sections as Canon, never "Canon". (Built
        // like the scanner tests' fixture: APP1 TIFF with one ASCII
        // Make entry in IFD0.)
        fn u16le(v: u16) -> [u8; 2] {
            v.to_le_bytes()
        }
        fn u32le(v: u32) -> [u8; 4] {
            v.to_le_bytes()
        }
        let mut tiff: Vec<u8> = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&u16le(42));
        tiff.extend_from_slice(&u32le(8));
        // IFD0: one entry, Make ASCII[6] at overflow offset 26.
        tiff.extend_from_slice(&u16le(1));
        tiff.extend_from_slice(&u16le(0x010F)); // Make
        tiff.extend_from_slice(&u16le(2)); // ASCII
        tiff.extend_from_slice(&u32le(6));
        tiff.extend_from_slice(&u32le(26));
        tiff.extend_from_slice(&u32le(0)); // next IFD
        tiff.extend_from_slice(b"Canon\0");
        let mut jpeg: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE1];
        jpeg.extend_from_slice(&((6 + tiff.len() + 2) as u16).to_be_bytes());
        jpeg.extend_from_slice(b"Exif\0\0");
        jpeg.extend_from_slice(&tiff);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);

        let dir =
            std::env::temp_dir().join(format!("picasa-rs-info-quotes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("make.jpg");
        std::fs::write(&path, &jpeg).unwrap();
        let info = read(&path);
        let _ = std::fs::remove_dir_all(&dir);
        let make = info
            .metadata
            .iter()
            .flat_map(|section| &section.entries)
            .find(|entry| entry.tag == "Make")
            .map(|entry| entry.value.as_str());
        assert_eq!(make, Some("Canon"));
    }

    #[test]
    fn duplicate_tags_replace_the_earlier_value_in_place() {
        let mut section = MetadataSectionBuilder::default();
        section.push(Tag::Make, tag_label(Tag::Make), "First".to_string());
        section.push(Tag::Model, tag_label(Tag::Model), "Model".to_string());
        section.push(Tag::Make, tag_label(Tag::Make), "Second".to_string());

        let entries: Vec<_> = section
            .entries
            .iter()
            .map(|entry| (entry.tag.as_str(), entry.value.as_str()))
            .collect();
        assert_eq!(entries, vec![("Make", "Second"), ("Model", "Model")]);
    }
}
