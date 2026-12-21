//! Parallel header-only EXIF scanner: walk, parse GPS/DateTime/Orientation
//! from headers (never decode pixels), stream batches to the UI thread.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufReader, Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, mpsc};
use std::time::SystemTime;

use exif::{In, Reader, Tag, Value};
use rayon::prelude::*;
use winit::event_loop::EventLoopProxy;

use crate::app::UserEvent;
use crate::info::{exif_datetime_to_unix, gps_coordinates};
use crate::loader::decoder;
use crate::map::cache::{CacheEntry, GeoData, GpsCache, StoredEntry, load_cache, save_cache};
use crate::map::spatial::{GeoPhoto, latlon_to_mercator};

/// Messages streamed from the scanner thread to the UI thread.
#[derive(Debug)]
pub enum ScanMsg {
    Batch(Vec<GeoPhoto>),
    Progress { done: usize, total: usize },
    Done { geotagged: usize, scanned: usize },
}

pub struct ScanRequest {
    pub root: PathBuf,
    pub recursive: bool,
    pub generation: u64,
    pub cancel: Arc<AtomicBool>,
    pub cache_path: Option<PathBuf>,
    /// `None` in unit tests (no event loop exists there).
    pub proxy: Option<EventLoopProxy<UserEvent>>,
}

const BATCH_FLUSH: usize = 256;
const PROGRESS_EVERY: usize = 512;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Seconds since the Unix epoch for a file's mtime (negative when pre-1970).
pub(crate) fn mtime_secs(metadata: &std::fs::Metadata) -> i64 {
    match metadata.modified() {
        Ok(time) => match time.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(duration) => duration.as_secs() as i64,
            Err(error) => -(error.duration().as_secs() as i64),
        },
        Err(_) => 0,
    }
}

fn photo_from(path: &Path, geo: &GeoData) -> GeoPhoto {
    GeoPhoto {
        path: path.to_path_buf(),
        lat: geo.lat,
        lon: geo.lon,
        mercator: latlon_to_mercator(geo.lat, geo.lon),
        timestamp: geo.timestamp,
        orientation: geo.orientation,
    }
}

/// Bytes of each file's head read for EXIF during a scan. A JPEG EXIF
/// APP1 segment is at most 64&nbsp;KB and TIFF offsets are relative to
/// the segment start, so when the segment sits in the head (the norm
/// for camera/phone files) workers never touch the rest of the file.
const EXIF_HEAD_BYTES: u64 = 64 * 1024;

/// Parse EXIF from only the first [`EXIF_HEAD_BYTES`] of `path`.
fn parse_exif_head(path: &Path) -> Option<exif::Exif> {
    let mut head = Vec::new();
    File::open(path)
        .ok()?
        .take(EXIF_HEAD_BYTES)
        .read_to_end(&mut head)
        .ok()?;
    Reader::new()
        .read_from_container(&mut Cursor::new(head))
        .ok()
}

fn parse_header_inner(path: &Path, mtime: i64) -> Option<GeoData> {
    // Head-first: skip the whole-file reader when the head parses.
    // Files whose EXIF starts later (XMP-first JPEGs, late PNG chunks)
    // or has no EXIF at all fall back to the seekable streaming
    // reader, preserving exact results at a bounded buffer cost.
    let exif = match parse_exif_head(path) {
        Some(exif) => exif,
        None => {
            let file = File::open(path).ok()?;
            let mut reader = BufReader::new(file);
            Reader::new().read_from_container(&mut reader).ok()?
        }
    };
    let (lat, lon) = gps_coordinates(&exif)?;
    let orientation = exif
        .get_field(Tag::Orientation, In::PRIMARY)
        .and_then(|field| field.value.get_uint(0))
        .filter(|value| (1..=8).contains(value))
        .map_or(1, |value| value as u8);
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
    };
    let timestamp = [Tag::DateTimeOriginal, Tag::DateTimeDigitized, Tag::DateTime]
        .into_iter()
        .find_map(|tag| ascii(tag).and_then(|raw| exif_datetime_to_unix(&raw)))
        .unwrap_or(mtime);
    Some(GeoData {
        lat,
        lon,
        timestamp,
        orientation,
    })
}

/// Header-only GPS parse for one file. Corrupt files yield `None` (a panic
/// inside the EXIF reader on malformed input is caught, never propagated).
pub fn parse_header(path: &Path) -> Option<GeoData> {
    let mtime = std::fs::metadata(path).map_or(0, |m| mtime_secs(&m));
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        parse_header_inner(path, mtime)
    }))
    .unwrap_or_else(|_| {
        log::warn!(
            "EXIF parse panicked for {}; treating as no GPS",
            path.display()
        );
        None
    })
}

/// Resolve one file against the cache: hit → cached geo (no file read);
/// miss → parse headers and return the fresh cache entry to merge.
fn process_one(path: &Path, cache: &GpsCache) -> (Option<CacheEntry>, Option<GeoPhoto>) {
    let Ok(metadata) = std::fs::metadata(path) else {
        return (None, None);
    };
    let (file_size, mtime) = (metadata.len(), mtime_secs(&metadata));
    if let Some(entry) = cache.get(path)
        && entry.file_size == file_size
        && entry.mtime == mtime
    {
        return (None, entry.geo.as_ref().map(|geo| photo_from(path, geo)));
    }
    let geo = parse_header(path);
    let photo = geo.as_ref().map(|geo| photo_from(path, geo));
    (
        Some(CacheEntry {
            path: path.to_path_buf(),
            file_size,
            mtime,
            geo,
        }),
        photo,
    )
}

fn collect_files(root: &Path, recursive: bool, cancel: &AtomicBool) -> Vec<PathBuf> {
    // Cancellation is checked per entry: a superseded scan walking a huge
    // or network tree must stop promptly instead of running to completion
    // (it previously ran unchecked before the first cancel test).
    let mut paths = Vec::new();
    if recursive {
        for entry in jwalk::WalkDir::new(root)
            .follow_links(false)
            .into_iter()
            .filter_map(|entry| entry.ok())
        {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let path = entry.path();
            if path.is_file() && decoder::is_supported(&path) {
                paths.push(path);
            }
        }
    } else {
        match std::fs::read_dir(root) {
            Ok(entries) => {
                for entry in entries.filter_map(|entry| entry.ok()) {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let path = entry.path();
                    if path.is_file() && decoder::is_supported(&path) {
                        paths.push(path);
                    }
                }
            }
            Err(error) => {
                log::warn!(
                    "could not read folder {} for map scan: {error}",
                    root.display()
                );
            }
        }
    }
    paths
}

fn wake(proxy: &Option<EventLoopProxy<UserEvent>>) {
    if let Some(proxy) = proxy {
        let _ = proxy.send_event(UserEvent::MapScanWake);
    }
}

/// Dedicated scan pool (3 threads) instead of the global rayon pool:
/// header parsing is I/O+parse bound and must not starve the photo
/// decode workers, and three workers cap the per-file head buffers
/// held at once regardless of core count.
fn scan_pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(3)
            .thread_name(|index| format!("gps-scan-{index}"))
            .build()
            .expect("could not build the GPS scan thread pool")
    })
}

fn run(request: ScanRequest, tx: mpsc::Sender<ScanMsg>) {
    let _ = request.generation; // carried for the UI handle; scanner is generation-scoped by thread lifetime
    let files = collect_files(&request.root, request.recursive, &request.cancel);
    if request.cancel.load(Ordering::Relaxed) {
        return;
    }
    let mut cache_map: GpsCache = request
        .cache_path
        .as_ref()
        .map(|path| load_cache(path))
        .unwrap_or_default();
    let total = files.len();
    let tx = Arc::new(tx);
    let geo_buffer: Arc<Mutex<Vec<GeoPhoto>>> = Arc::new(Mutex::new(Vec::new()));
    let updates: Arc<Mutex<Vec<CacheEntry>>> = Arc::new(Mutex::new(Vec::new()));
    let geotagged = Arc::new(AtomicUsize::new(0));
    let scanned = Arc::new(AtomicUsize::new(0));

    scan_pool().install(|| {
        files.par_iter().for_each(|path| {
            if request.cancel.load(Ordering::Relaxed) {
                return;
            }
            let (new_entry, photo) = process_one(path, &cache_map);
            if let Some(entry) = new_entry {
                lock(&updates).push(entry);
            }
            if let Some(photo) = photo {
                geotagged.fetch_add(1, Ordering::Relaxed);
                let mut buffer = lock(&geo_buffer);
                buffer.push(photo);
                if buffer.len() >= BATCH_FLUSH {
                    let batch = std::mem::take(&mut *buffer);
                    drop(buffer);
                    let _ = tx.send(ScanMsg::Batch(batch));
                    wake(&request.proxy);
                }
            }
            let done = scanned.fetch_add(1, Ordering::Relaxed) + 1;
            if done.is_multiple_of(PROGRESS_EVERY) {
                let _ = tx.send(ScanMsg::Progress { done, total });
            }
        });
    });

    if request.cancel.load(Ordering::Relaxed) {
        return;
    }
    let remainder = std::mem::take(&mut *lock(&geo_buffer));
    if !remainder.is_empty() {
        let _ = tx.send(ScanMsg::Batch(remainder));
        wake(&request.proxy);
    }
    for entry in std::mem::take(&mut *lock(&updates)) {
        let CacheEntry {
            path,
            file_size,
            mtime,
            geo,
        } = entry;
        cache_map.insert(
            path,
            StoredEntry {
                file_size,
                mtime,
                geo,
            },
        );
    }
    // Prune to this scan's working set: entries for photos in other
    // folders (or since deleted) would otherwise accumulate forever —
    // precise GPS history of deleted photos included — until the load
    // cap silently discards the whole cache. Scanning another folder
    // simply re-parses its headers (header-only, fast).
    let scanned_set: HashSet<PathBuf> = files.iter().cloned().collect();
    cache_map.retain(|path, _| scanned_set.contains(path));
    // A scan superseded while finishing must not overwrite the
    // replacement scan's cache with its older merged map.
    if request.cancel.load(Ordering::Relaxed) {
        return;
    }
    if let Some(cache_path) = &request.cache_path
        && let Err(error) = save_cache(cache_path, &cache_map)
    {
        log::warn!(
            "could not save GPS cache {}: {error:#}",
            cache_path.display()
        );
    }
    let _ = tx.send(ScanMsg::Done {
        geotagged: geotagged.load(Ordering::Relaxed),
        scanned: total,
    });
    wake(&request.proxy);
}

/// Spawn the scanner thread. The returned receiver closes when the scan
/// finishes (Done sent) or is cancelled/panics — the UI treats disconnect
/// as scan-finished.
pub fn spawn_scan(request: ScanRequest) -> mpsc::Receiver<ScanMsg> {
    let (tx, rx) = mpsc::channel();
    let spawn = std::thread::Builder::new()
        .name("picasa-map-scan".to_string())
        .spawn(move || run(request, tx));
    if let Err(error) = spawn {
        log::warn!("could not start map scanner thread: {error}");
    }
    rx
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::{ScanMsg, ScanRequest, collect_files, parse_header, process_one};
    use crate::map::cache::{GeoData, StoredEntry};

    /// Minimal JPEG whose APP1 TIFF carries IFD0 (Orientation +
    /// Exif/GPS pointers), an EXIF IFD (DateTimeOriginal 2024:02:29
    /// 12:00:00), and a GPS IFD (lat 33°51'S, lon 151°12'W, orientation 6).
    fn gps_jpeg_bytes() -> Vec<u8> {
        fn u16le(v: u16) -> [u8; 2] {
            v.to_le_bytes()
        }
        fn u32le(v: u32) -> [u8; 4] {
            v.to_le_bytes()
        }
        let mut tiff: Vec<u8> = Vec::new();
        // Header: II, 42, first IFD at 8.
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&u16le(42));
        tiff.extend_from_slice(&u32le(8));
        // Offsets: IFD0@8 (3 entries, 42 B) -> ExifIFD@50 (1 entry, 18 B)
        // -> GPSIFD@68 (4 entries, 54 B) -> overflow@122.
        let exif_ifd_off = 50u32;
        let gps_ifd_off = 68u32;
        let datetime_off = 122u32;
        let lat_off = datetime_off + 20;
        let lon_off = lat_off + 24;

        let mut ifd0: Vec<u8> = Vec::new();
        ifd0.extend_from_slice(&u16le(3));
        // Orientation SHORT 6 (inline).
        ifd0.extend_from_slice(&u16le(0x0112));
        ifd0.extend_from_slice(&u16le(3));
        ifd0.extend_from_slice(&u32le(1));
        ifd0.extend_from_slice(&u16le(6));
        ifd0.extend_from_slice(&[0u8; 2]);
        // ExifIFD pointer LONG.
        ifd0.extend_from_slice(&u16le(0x8769));
        ifd0.extend_from_slice(&u16le(4));
        ifd0.extend_from_slice(&u32le(1));
        ifd0.extend_from_slice(&u32le(exif_ifd_off));
        // GPSIFD pointer LONG.
        ifd0.extend_from_slice(&u16le(0x8825));
        ifd0.extend_from_slice(&u16le(4));
        ifd0.extend_from_slice(&u32le(1));
        ifd0.extend_from_slice(&u32le(gps_ifd_off));
        ifd0.extend_from_slice(&u32le(0));
        tiff.extend_from_slice(&ifd0);
        assert_eq!(tiff.len(), 50);

        // ExifIFD: DateTimeOriginal ASCII count 20 at overflow.
        let mut exif_ifd: Vec<u8> = Vec::new();
        exif_ifd.extend_from_slice(&u16le(1));
        exif_ifd.extend_from_slice(&u16le(0x9003));
        exif_ifd.extend_from_slice(&u16le(2));
        exif_ifd.extend_from_slice(&u32le(20));
        exif_ifd.extend_from_slice(&u32le(datetime_off));
        exif_ifd.extend_from_slice(&u32le(0));
        tiff.extend_from_slice(&exif_ifd);
        assert_eq!(tiff.len(), 68);

        // GPSIFD.
        let mut gps_ifd: Vec<u8> = Vec::new();
        gps_ifd.extend_from_slice(&u16le(4));
        // GPSLatitudeRef ASCII "S\0" inline.
        gps_ifd.extend_from_slice(&u16le(0x0001));
        gps_ifd.extend_from_slice(&u16le(2));
        gps_ifd.extend_from_slice(&u32le(2));
        gps_ifd.extend_from_slice(b"S\0");
        gps_ifd.extend_from_slice(&[0u8; 2]);
        // GPSLatitude RATIONAL[3] at overflow.
        gps_ifd.extend_from_slice(&u16le(0x0002));
        gps_ifd.extend_from_slice(&u16le(5));
        gps_ifd.extend_from_slice(&u32le(3));
        gps_ifd.extend_from_slice(&u32le(lat_off));
        // GPSLongitudeRef ASCII "W\0" inline.
        gps_ifd.extend_from_slice(&u16le(0x0003));
        gps_ifd.extend_from_slice(&u16le(2));
        gps_ifd.extend_from_slice(&u32le(2));
        gps_ifd.extend_from_slice(b"W\0");
        gps_ifd.extend_from_slice(&[0u8; 2]);
        // GPSLongitude RATIONAL[3] at overflow.
        gps_ifd.extend_from_slice(&u16le(0x0004));
        gps_ifd.extend_from_slice(&u16le(5));
        gps_ifd.extend_from_slice(&u32le(3));
        gps_ifd.extend_from_slice(&u32le(lon_off));
        gps_ifd.extend_from_slice(&u32le(0));
        tiff.extend_from_slice(&gps_ifd);
        assert_eq!(tiff.len(), 122);

        // Overflow: DateTimeOriginal string, lat rationals, lon rationals.
        tiff.extend_from_slice(b"2024:02:29 12:00:00\0");
        for (num, den) in [(33u32, 1u32), (51, 1), (0, 1)] {
            tiff.extend_from_slice(&u32le(num));
            tiff.extend_from_slice(&u32le(den));
        }
        for (num, den) in [(151u32, 1u32), (12, 1), (0, 1)] {
            tiff.extend_from_slice(&u32le(num));
            tiff.extend_from_slice(&u32le(den));
        }

        let mut jpeg: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE1];
        let app1_len = (6 + tiff.len() + 2) as u16;
        jpeg.extend_from_slice(&app1_len.to_be_bytes());
        jpeg.extend_from_slice(b"Exif\0\0");
        jpeg.extend_from_slice(&tiff);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        jpeg
    }

    fn temp_dir(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("picasa-rs-scanner-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn collect_files_stops_when_cancelled() {
        let dir = temp_dir("cancel-collect");
        for name in ["a.jpg", "b.jpg", "c.jpg"] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        let cancel = AtomicBool::new(false);
        assert_eq!(collect_files(&dir, false, &cancel).len(), 3);
        cancel.store(true, Ordering::Relaxed);
        assert!(collect_files(&dir, false, &cancel).is_empty());
        assert!(collect_files(&dir, true, &cancel).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn parse_header_extracts_gps_datetime_orientation() {
        let dir = temp_dir("parse");
        let path = dir.join("gps.jpg");
        std::fs::write(&path, gps_jpeg_bytes()).unwrap();
        let geo = parse_header(&path).expect("GPS JPEG must parse");
        assert!((geo.lat - (-33.85)).abs() < 1e-9, "lat {}", geo.lat);
        assert!((geo.lon - (-151.2)).abs() < 1e-9, "lon {}", geo.lon);
        assert_eq!(geo.timestamp, 1_709_208_000);
        assert_eq!(geo.orientation, 6);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn exif_head_read_parses_a_file_larger_than_the_head() {
        use super::parse_exif_head;
        let dir = temp_dir("head");
        let path = dir.join("big-tail.jpg");
        // EXIF at the head, then 200 KB of trailing image data: the
        // head-only parse must still find GPS without the tail.
        let mut bytes = gps_jpeg_bytes();
        bytes.extend(std::iter::repeat_n(0xAB, 200_000));
        std::fs::write(&path, bytes).unwrap();
        let exif = parse_exif_head(&path).expect("head parse must find the EXIF");
        let geo = crate::info::gps_coordinates(&exif).expect("GPS in head EXIF");
        assert!((geo.0 - (-33.85)).abs() < 1e-9, "lat {}", geo.0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn parse_header_falls_back_when_exif_starts_past_the_head() {
        let dir = temp_dir("head-fallback");
        let path = dir.join("late-exif.jpg");
        // Push the EXIF APP1 past the 64 KB head with two big COM
        // segments (each JPEG segment is length-capped at 65535):
        // the head parse misses it and the fallback must still win.
        let mut bytes = vec![0xFF, 0xD8];
        for payload in [40_000usize, 40_000] {
            bytes.extend_from_slice(&[0xFF, 0xFE]);
            bytes.extend_from_slice(&((payload + 2) as u16).to_be_bytes());
            bytes.extend(std::iter::repeat_n(0x43, payload));
        }
        bytes.extend_from_slice(&gps_jpeg_bytes()[2..]);
        std::fs::write(&path, bytes).unwrap();
        let geo = parse_header(&path).expect("fallback must find late EXIF GPS");
        assert!((geo.lat - (-33.85)).abs() < 1e-9, "lat {}", geo.lat);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn parse_header_rejects_corrupt_and_missing() {
        let dir = temp_dir("corrupt");
        let truncated = dir.join("truncated.jpg");
        std::fs::write(&truncated, &gps_jpeg_bytes()[..20]).unwrap();
        assert!(parse_header(&truncated).is_none());
        assert!(parse_header(&dir.join("missing.jpg")).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cache_hit_skips_parsing() {
        let dir = temp_dir("hit");
        let path = dir.join("cached.jpg");
        std::fs::write(&path, b"not a jpeg at all").unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        let mut cache: crate::map::cache::GpsCache = HashMap::new();
        cache.insert(
            path.clone(),
            StoredEntry {
                file_size: metadata.len(),
                mtime: super::mtime_secs(&metadata),
                geo: Some(GeoData {
                    lat: 1.5,
                    lon: 2.5,
                    timestamp: 42,
                    orientation: 3,
                }),
            },
        );
        let (new_entry, photo) = process_one(&path, &cache);
        assert!(new_entry.is_none());
        let photo = photo.expect("cache hit must yield the cached photo");
        assert_eq!(photo.lat, 1.5);
        assert_eq!(photo.orientation, 3);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn run_scan(
        dir: &std::path::Path,
        cache_path: Option<PathBuf>,
        cancelled: bool,
    ) -> Vec<ScanMsg> {
        let cancel = Arc::new(AtomicBool::new(cancelled));
        let rx = super::spawn_scan(ScanRequest {
            root: dir.to_path_buf(),
            recursive: false,
            generation: 1,
            cancel,
            cache_path,
            proxy: None,
        });
        let mut messages = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(msg @ ScanMsg::Done { .. }) => {
                    messages.push(msg);
                    break;
                }
                Ok(msg) => messages.push(msg),
                Err(_) => {
                    assert!(std::time::Instant::now() < deadline, "scan never finished");
                    // Channel may just be slow between rare messages on a
                    // pre-cancelled scan (it closes immediately) — check closed.
                    if cancelled {
                        break;
                    }
                }
            }
            if cancelled && rx.try_recv().is_err() {
                break;
            }
        }
        messages
    }

    #[test]
    fn scan_folder_counts_and_writes_negative_cache_entries() {
        let dir = temp_dir("scan");
        std::fs::write(dir.join("a.jpg"), gps_jpeg_bytes()).unwrap();
        std::fs::write(dir.join("b.jpg"), gps_jpeg_bytes()).unwrap();
        std::fs::write(dir.join("c.jpg"), b"plain text, not a jpeg").unwrap();
        std::fs::write(dir.join("d.jpg"), &gps_jpeg_bytes()[..20]).unwrap();
        let cache_path = dir.join("gps_cache.bin");

        let messages = run_scan(&dir, Some(cache_path.clone()), false);
        let done = messages
            .iter()
            .find_map(|m| match m {
                ScanMsg::Done { geotagged, scanned } => Some((*geotagged, *scanned)),
                _ => None,
            })
            .expect("scan must finish with Done");
        assert_eq!(done, (2, 4));

        let cache = crate::map::cache::load_cache(&cache_path);
        assert_eq!(cache.len(), 4);
        assert!(cache[&dir.join("a.jpg")].geo.is_some());
        assert!(cache[&dir.join("c.jpg")].geo.is_none());
        assert!(cache[&dir.join("d.jpg")].geo.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn scan_prunes_cache_entries_outside_the_scanned_set() {
        let dir = temp_dir("prune");
        std::fs::write(dir.join("a.jpg"), gps_jpeg_bytes()).unwrap();
        let cache_path = dir.join("gps_cache.bin");
        // Stale entry for a photo in some other folder (or since deleted).
        let mut seeded: crate::map::cache::GpsCache = HashMap::new();
        seeded.insert(
            dir.join("gone.jpg"),
            StoredEntry {
                file_size: 10,
                mtime: 100,
                geo: Some(GeoData {
                    lat: 1.0,
                    lon: 2.0,
                    timestamp: 100,
                    orientation: 1,
                }),
            },
        );
        crate::map::cache::save_cache(&cache_path, &seeded).unwrap();

        let _messages = run_scan(&dir, Some(cache_path.clone()), false);
        let cache = crate::map::cache::load_cache(&cache_path);
        assert!(cache.contains_key(&dir.join("a.jpg")), "scanned entry kept");
        assert!(
            !cache.contains_key(&dir.join("gone.jpg")),
            "stale entry pruned: {cache:?}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pre_cancelled_scan_emits_no_done() {
        let dir = temp_dir("cancelled");
        std::fs::write(dir.join("a.jpg"), gps_jpeg_bytes()).unwrap();
        let messages = run_scan(&dir, None, true);
        assert!(
            !messages.iter().any(|m| matches!(m, ScanMsg::Done { .. })),
            "cancelled scan must not emit Done: {messages:?}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
