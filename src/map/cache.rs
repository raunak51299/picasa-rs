//! Persistent GPS cache (`gps_cache.bin`) with bounded decoding.
//!
//! The decode path is deliberately paranoid: the file-size pre-check and
//! bincode's `with_limit` alone do not stop a corrupt Vec length prefix
//! from driving a huge allocation (bincode's serde `size_hint` returns the
//! claimed length unclamped, before any byte limit is consulted), so the
//! length prefix is validated against the remaining payload size before
//! serde decoding begins.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

const MAGIC: &[u8; 8] = b"PCRSGPS1";
/// Legacy format: a `Vec<CacheEntry>` payload. Still readable.
const VERSION: u32 = 1;
/// Current format: a `HashMap<PathBuf, CacheEntry>` payload, encoded by
/// reference at save time (no full-map clone).
const VERSION_CURRENT: u32 = 2;
/// Plausible Unix-seconds bounds (years 0000..=9999) for photo timestamps
/// and file mtimes; anything outside is treated as corrupt-on-decode.
const MIN_PLAUSIBLE_TS: i64 = -62_167_219_200;
const MAX_PLAUSIBLE_TS: i64 = 253_402_300_799;
const HEADER_BYTES: usize = 12;
/// Hard cap on entries: an order of magnitude above any plausible library.
const MAX_ENTRIES: u64 = 1_000_000;
/// Smallest possible encoded entry (path len + size + mtime + tag = 4 B).
const MIN_ENTRY_BYTES: u64 = 4;

pub const MAX_CACHE_BYTES: u64 = 128 * 1024 * 1024;

/// Cap for the on-disk tile cache (`%LOCALAPPDATA%\picasa-rs\tiles\`):
/// a background pass evicts oldest-by-mtime files down to this size.
pub const MAX_TILE_CACHE_BYTES: u64 = 384 * 1024 * 1024;

/// Pure eviction plan for the tile cache: if the total size exceeds
/// `cap`, return paths oldest-first (by modification time) whose
/// removal brings the remainder to at most `cap`.
pub fn plan_tile_eviction(entries: &[(PathBuf, u64, SystemTime)], cap: u64) -> Vec<PathBuf> {
    let total: u64 = entries.iter().map(|entry| entry.1).sum();
    if total <= cap {
        return Vec::new();
    }
    let mut sorted: Vec<&(PathBuf, u64, SystemTime)> = entries.iter().collect();
    sorted.sort_by_key(|entry| entry.2);
    let mut remaining = total;
    let mut evict = Vec::new();
    for entry in sorted {
        if remaining <= cap {
            break;
        }
        remaining -= entry.1;
        evict.push(entry.0.clone());
    }
    evict
}

/// Spawn a one-shot background pass that bounds the tile cache at
/// `MAX_TILE_CACHE_BYTES` (oldest mtime evicted first, with a small
/// sleep between deletions to stay off the user's disk/CPU). Called
/// only from lazy map initialization — never during Photo startup.
pub fn spawn_tile_cache_cleanup(dir: PathBuf) -> Option<std::thread::JoinHandle<()>> {
    let spawned = std::thread::Builder::new()
        .name("tile-cache-cleanup".to_string())
        .spawn(move || {
            fn collect(dir: &Path, out: &mut Vec<(PathBuf, u64, SystemTime)>) {
                let Ok(read_dir) = std::fs::read_dir(dir) else {
                    return;
                };
                for entry in read_dir.flatten() {
                    // Never follow symlinks/junctions out of the tile
                    // cache: eviction deletes by path, so a planted link
                    // must not aim deletions elsewhere on disk.
                    if entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
                        continue;
                    }
                    let path = entry.path();
                    if path.is_dir() {
                        collect(&path, out);
                    } else if let Ok(metadata) = entry.metadata()
                        && let Ok(modified) = metadata.modified()
                    {
                        out.push((path, metadata.len(), modified));
                    }
                }
            }
            let mut entries = Vec::new();
            collect(&dir, &mut entries);
            for path in plan_tile_eviction(&entries, MAX_TILE_CACHE_BYTES) {
                let _ = std::fs::remove_file(&path);
                std::thread::sleep(Duration::from_millis(1));
            }
        });
    match spawned {
        Ok(handle) => Some(handle),
        Err(error) => {
            log::warn!("could not spawn tile cache cleanup: {error}");
            None
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct GeoData {
    pub lat: f64,
    pub lon: f64,
    pub timestamp: i64,
    pub orientation: u8,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct CacheEntry {
    pub path: PathBuf,
    pub file_size: u64,
    pub mtime: i64,
    /// `None` = file seen, no usable GPS (negative entry: skip re-parsing).
    pub geo: Option<GeoData>,
}

/// In-memory cache value: everything known about one file except its
/// path, which lives solely as the map key. `CacheEntry` (the on-disk
/// shape) stores the path twice — as key and inside the value — so
/// keeping it in RAM would duplicate a heap allocation per entry for
/// no benefit; the path is materialized only while writing the file.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StoredEntry {
    pub file_size: u64,
    pub mtime: i64,
    pub geo: Option<GeoData>,
}

/// The GPS cache in memory: path → stored entry (no duplicated paths).
pub type GpsCache = HashMap<PathBuf, StoredEntry>;

fn strip_paths(entries: HashMap<PathBuf, CacheEntry>) -> GpsCache {
    entries
        .into_iter()
        .map(|(path, entry)| {
            (
                path,
                StoredEntry {
                    file_size: entry.file_size,
                    mtime: entry.mtime,
                    geo: entry.geo,
                },
            )
        })
        .collect()
}

/// `%LOCALAPPDATA%\picasa-rs\gps_cache.bin`, falling back to the Roaming
/// `%APPDATA%` root when LOCALAPPDATA is unavailable.
pub fn cache_file_path() -> Option<PathBuf> {
    for variable in ["LOCALAPPDATA", "APPDATA"] {
        if let Some(base) = std::env::var_os(variable).filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(base).join("picasa-rs").join("gps_cache.bin"));
        }
    }
    None
}

/// Read the bincode `standard()` varint length at the start of `bytes`.
/// Returns the value and the number of bytes consumed.
fn decode_varint_len(bytes: &[u8]) -> Result<(u64, usize)> {
    let Some(&first) = bytes.first() else {
        bail!("truncated cache payload");
    };
    if first < 251 {
        return Ok((u64::from(first), 1));
    }
    let take = |slice: &[u8]| -> Result<u64> {
        slice
            .first_chunk::<8>()
            .map(|chunk| u64::from_le_bytes(*chunk))
            .context("truncated varint length")
    };
    match first {
        251 => {
            let slice = bytes.get(1..3).context("truncated varint length")?;
            Ok((u64::from(u16::from_le_bytes([slice[0], slice[1]])), 3))
        }
        252 => {
            let slice = bytes.get(1..5).context("truncated varint length")?;
            Ok((
                u64::from(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]])),
                5,
            ))
        }
        253 => Ok((
            take(bytes.get(1..9).context("truncated varint length")?)?,
            9,
        )),
        _ => bail!("cache entry count prefix too large"),
    }
}

/// Semantic validation for one decoded geo record — the same ranges the
/// EXIF path enforces (`info::gps_parts`). The framing checks above stop
/// hostile allocations; this stops a planted/corrupt cache from feeding
/// NaN coordinates or extreme timestamps into Mercator/R-tree/timeline
/// math (where `hi - lo` on `i64::MIN/MAX` would overflow).
fn geo_is_valid(geo: &GeoData) -> bool {
    geo.lat.is_finite()
        && (-90.0..=90.0).contains(&geo.lat)
        && geo.lon.is_finite()
        && (-180.0..=180.0).contains(&geo.lon)
        && (1..=8).contains(&geo.orientation)
        && (MIN_PLAUSIBLE_TS..=MAX_PLAUSIBLE_TS).contains(&geo.timestamp)
}

fn entry_is_valid(entry: &CacheEntry) -> bool {
    !entry.path.as_os_str().is_empty()
        && (MIN_PLAUSIBLE_TS..=MAX_PLAUSIBLE_TS).contains(&entry.mtime)
        && entry.geo.as_ref().is_none_or(geo_is_valid)
}

fn decode_cache(bytes: &[u8]) -> Result<HashMap<PathBuf, CacheEntry>> {
    if bytes.len() < HEADER_BYTES || &bytes[..8] != MAGIC {
        bail!("not a picasa-rs GPS cache");
    }
    let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    if version != VERSION && version != VERSION_CURRENT {
        bail!("unsupported GPS cache version {version}");
    }
    let payload = &bytes[HEADER_BYTES..];
    let (claimed, _consumed) = decode_varint_len(payload)?;
    let max_by_bytes = payload.len() as u64 / MIN_ENTRY_BYTES;
    if claimed > MAX_ENTRIES || claimed > max_by_bytes {
        bail!("implausible GPS cache entry count {claimed}");
    }
    let config = bincode::config::standard().with_limit::<{ 128 * 1024 * 1024 }>();
    let entries: HashMap<PathBuf, CacheEntry> = if version == VERSION {
        let (entries, _read): (Vec<CacheEntry>, usize) =
            bincode::serde::decode_from_slice(payload, config)
                .context("could not decode GPS cache")?;
        entries
            .into_iter()
            .map(|entry| (entry.path.clone(), entry))
            .collect()
    } else {
        let (entries, _read): (HashMap<PathBuf, CacheEntry>, usize) =
            bincode::serde::decode_from_slice(payload, config)
                .context("could not decode GPS cache")?;
        entries
    };
    let before = entries.len();
    let entries: HashMap<PathBuf, CacheEntry> = entries
        .into_iter()
        .filter(|(_, entry)| entry_is_valid(entry))
        .map(|(_, entry)| (entry.path.clone(), entry))
        .collect();
    if entries.len() != before {
        log::warn!(
            "GPS cache: dropped {} semantically invalid entries",
            before - entries.len()
        );
    }
    Ok(entries)
}

fn load_inner(path: &Path) -> Result<HashMap<PathBuf, CacheEntry>> {
    load_inner_with_cap(path, MAX_CACHE_BYTES)
}

/// `load_inner` with an explicit cap, so tests can exercise the over-cap
/// branch with a tiny cap instead of a real 128 MiB file.
fn load_inner_with_cap(path: &Path, cap: u64) -> Result<HashMap<PathBuf, CacheEntry>> {
    let len = std::fs::metadata(path)
        .with_context(|| format!("could not stat GPS cache {}", path.display()))?
        .len();
    if len > cap {
        bail!(
            "GPS cache {} is {len} bytes, over the {cap} byte cap",
            path.display()
        );
    }
    let bytes = std::fs::read(path)
        .with_context(|| format!("could not read GPS cache {}", path.display()))?;
    decode_cache(&bytes)
}

/// Load the cache, falling back to empty (with a warning) on any failure —
/// a corrupt cache must never block photo viewing.
pub fn load_cache(path: &Path) -> GpsCache {
    match load_inner(path) {
        Ok(entries) => strip_paths(entries),
        Err(error) => {
            log::warn!("could not load GPS cache {}: {error:#}", path.display());
            HashMap::new()
        }
    }
}

/// Borrowing view that serializes a [`GpsCache`] in exactly the legacy
/// `HashMap<PathBuf, CacheEntry>` payload shape (path stored as both
/// key and value field), constructing each `CacheEntry` on the fly so
/// saving needs no full-map clone either.
struct CacheMapRef<'a>(&'a GpsCache);

impl Serialize for CacheMapRef<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (path, entry) in self.0 {
            let full = CacheEntry {
                path: path.clone(),
                file_size: entry.file_size,
                mtime: entry.mtime,
                geo: entry.geo,
            };
            map.serialize_entry(path, &full)?;
        }
        map.end()
    }
}

/// Atomically write the whole cache (tmp file + sync + rename, the
/// `preferences` save pattern) so a crash never truncates it.
pub fn save_cache(path: &Path, entries: &GpsCache) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("could not create GPS cache folder {}", parent.display()))?;
    }
    let mut bytes = Vec::with_capacity(HEADER_BYTES);
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&VERSION_CURRENT.to_le_bytes());
    // Encode the map by reference: no full-map clone on every save.
    let payload = bincode::serde::encode_to_vec(CacheMapRef(entries), bincode::config::standard())
        .context("could not encode GPS cache")?;
    bytes.extend_from_slice(&payload);

    static TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let counter = TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temporary = path.with_file_name(format!("gps_cache.tmp-{}-{counter}", std::process::id()));
    let write_result = (|temporary: &Path| -> Result<()> {
        let mut file = std::fs::File::create(temporary)
            .with_context(|| format!("could not write GPS cache {}", temporary.display()))?;
        file.write_all(&bytes)
            .with_context(|| format!("could not write GPS cache {}", temporary.display()))?;
        file.sync_all()
            .with_context(|| format!("could not sync GPS cache {}", temporary.display()))?;
        Ok(())
    })(&temporary);
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    std::fs::rename(&temporary, path).map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        anyhow::Error::new(error).context(format!("could not write GPS cache {}", path.display()))
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};

    use super::{
        GeoData, GpsCache, MAX_CACHE_BYTES, StoredEntry, load_cache, load_inner_with_cap,
        plan_tile_eviction, save_cache,
    };

    #[test]
    fn tile_eviction_plan_evicts_oldest_until_under_cap() {
        use std::time::{Duration, SystemTime};
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let entry = |name: &str, size: u64, age_secs: u64| {
            (
                PathBuf::from(name),
                size,
                base + Duration::from_secs(age_secs),
            )
        };
        // Under cap: nothing evicted.
        let small = vec![entry("a", 100, 30), entry("b", 100, 20)];
        assert!(plan_tile_eviction(&small, 256).is_empty());
        // 3×100 over cap 150: evict oldest (age 10) only → 200 left? No:
        // evict age10 (remaining 200>150) then age20 (remaining 100≤150).
        let many = vec![
            entry("old", 100, 10),
            entry("mid", 100, 20),
            entry("new", 100, 30),
        ];
        assert_eq!(
            plan_tile_eviction(&many, 150),
            vec![PathBuf::from("old"), PathBuf::from("mid")]
        );
        // Input order preserved in output? Plan is oldest-first regardless
        // of listing order.
        let shuffled = vec![
            entry("new", 100, 30),
            entry("old", 100, 10),
            entry("mid", 100, 20),
        ];
        assert_eq!(
            plan_tile_eviction(&shuffled, 150),
            vec![PathBuf::from("old"), PathBuf::from("mid")]
        );
        // Cap 0: everything goes.
        assert_eq!(plan_tile_eviction(&small, 0).len(), 2);
    }

    /// Test temp directory that removes itself on drop — including when a
    /// test panics (unwinding drops locals) — so `cargo test` runs cannot
    /// accumulate fixtures in `%TEMP%`. The previous `temp_path` returned a
    /// bare path and only cleared it at the *next* run with the same PID
    /// (PIDs differ per run), leaking every run's directory forever;
    /// `over-cap` made each leak a real 128 MiB.
    struct TempDir {
        path: PathBuf,
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// Returns the guard (kept alive by the caller until end of scope) and
    /// the `gps_cache.bin` path inside it. The counter keeps names unique
    /// within a process even if a test calls this twice.
    fn temp_path(name: &str) -> (TempDir, PathBuf) {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let counter = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let directory = std::env::temp_dir().join(format!(
            "picasa-rs-cache-{}-{counter}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        (
            TempDir {
                path: directory.clone(),
            },
            directory.join("gps_cache.bin"),
        )
    }

    fn sample_entries() -> GpsCache {
        let mut entries = HashMap::new();
        entries.insert(
            PathBuf::from("a.jpg"),
            StoredEntry {
                file_size: 1234,
                mtime: 1_700_000_000,
                geo: Some(GeoData {
                    lat: 12.9716,
                    lon: 77.5946,
                    timestamp: 1_709_208_000,
                    orientation: 6,
                }),
            },
        );
        entries.insert(
            PathBuf::from("b.jpg"),
            StoredEntry {
                file_size: 42,
                mtime: 0,
                geo: None,
            },
        );
        entries
    }

    /// bincode `standard()` varint for an unsigned length.
    fn varint_u64(value: u64) -> Vec<u8> {
        if value < 251 {
            vec![value as u8]
        } else if value < 65_536 {
            let mut out = vec![251];
            out.extend_from_slice(&(value as u16).to_le_bytes());
            out
        } else if value < (1 << 32) {
            let mut out = vec![252];
            out.extend_from_slice(&(value as u32).to_le_bytes());
            out
        } else {
            let mut out = vec![253];
            out.extend_from_slice(&value.to_le_bytes());
            out
        }
    }

    fn header_with_len(value: u64) -> Vec<u8> {
        let mut bytes = b"PCRSGPS1".to_vec();
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&varint_u64(value));
        bytes
    }

    #[test]
    fn round_trip_including_negative_entries() {
        let (_temp_dir, path) = temp_path("roundtrip");
        let entries = sample_entries();
        save_cache(&path, &entries).unwrap();
        assert_eq!(load_cache(&path), entries);

        // Atomic save must not leave tmp files behind.
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "tmp leftovers: {leftovers:?}");
    }

    #[test]
    fn saved_payload_is_still_the_legacy_hashmap_of_entries() {
        // The in-memory cache dropped its duplicated paths, but the
        // file must stay decodable as the v2 HashMap<PathBuf,
        // CacheEntry> payload (entry.path == key for every entry).
        let (_temp_dir, path) = temp_path("legacy-payload");
        let entries = sample_entries();
        save_cache(&path, &entries).unwrap();

        let decoded = load_inner_with_cap(&path, MAX_CACHE_BYTES).unwrap();
        assert_eq!(decoded.len(), entries.len());
        for (key, entry) in &decoded {
            assert_eq!(&entry.path, key);
            let stored = entries.get(key).expect("key must round-trip");
            assert_eq!(entry.file_size, stored.file_size);
            assert_eq!(entry.mtime, stored.mtime);
            assert_eq!(entry.geo, stored.geo);
        }
        // And the public loader returns the de-duplicated shape.
        assert_eq!(load_cache(&path), entries);
    }

    #[test]
    fn corrupt_and_wrong_version_load_empty() {
        let (_temp_dir, path) = temp_path("corrupt");
        std::fs::write(&path, b"garbage-data").unwrap();
        assert!(load_cache(&path).is_empty());

        let mut wrong_version = b"PCRSGPS1".to_vec();
        wrong_version.extend_from_slice(&99u32.to_le_bytes());
        wrong_version.extend_from_slice(&varint_u64(0));
        std::fs::write(&path, &wrong_version).unwrap();
        assert!(load_cache(&path).is_empty());
    }

    #[test]
    fn huge_length_prefix_loads_empty_not_abort() {
        let (_temp_dir, path) = temp_path("huge-len");
        std::fs::write(&path, header_with_len(u64::MAX)).unwrap();
        assert!(load_cache(&path).is_empty());

        std::fs::write(&path, header_with_len(1_000_001)).unwrap();
        assert!(load_cache(&path).is_empty());
    }

    #[test]
    fn over_cap_file_loads_empty_without_decoding() {
        let (_temp_dir, path) = temp_path("over-cap");
        // Pin the production cap, then exercise the over-cap branch with a
        // tiny injected cap: a 16-byte file over an 8-byte cap is rejected
        // by size alone (`load_cache` maps that error to empty), without
        // materializing a real 128 MiB fixture in `%TEMP%`.
        assert_eq!(MAX_CACHE_BYTES, 128 * 1024 * 1024);
        std::fs::write(&path, b"0123456789abcdef").unwrap();
        let error = load_inner_with_cap(&path, 8).unwrap_err();
        assert!(
            format!("{error:#}").contains("over the 8 byte cap"),
            "unexpected error: {error:#}"
        );
    }

    #[test]
    fn semantically_invalid_geo_entries_are_dropped_on_load() {
        let (_temp_dir, path) = temp_path("invalid-geo");
        let valid = GeoData {
            lat: 12.97,
            lon: 77.59,
            timestamp: 1_709_208_000,
            orientation: 6,
        };
        let mut entries: GpsCache = HashMap::new();
        let mut insert = |name: &str, geo: Option<GeoData>| {
            entries.insert(
                PathBuf::from(name),
                StoredEntry {
                    file_size: 10,
                    mtime: 100,
                    geo,
                },
            );
        };
        insert("valid.jpg", Some(valid));
        insert("negative.jpg", None);
        insert(
            "nan.jpg",
            Some(GeoData {
                lat: f64::NAN,
                ..valid
            }),
        );
        insert("lat-out-of-range.jpg", Some(GeoData { lat: 91.0, ..valid }));
        insert(
            "lon-out-of-range.jpg",
            Some(GeoData {
                lon: -181.0,
                ..valid
            }),
        );
        insert(
            "bad-orientation.jpg",
            Some(GeoData {
                orientation: 9,
                ..valid
            }),
        );
        insert(
            "extreme-timestamp.jpg",
            Some(GeoData {
                timestamp: i64::MAX,
                ..valid
            }),
        );
        save_cache(&path, &entries).unwrap();

        let loaded = load_cache(&path);
        let mut keys: Vec<_> = loaded
            .keys()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        keys.sort();
        assert_eq!(keys, ["negative.jpg", "valid.jpg"]);
    }

    #[test]
    fn temp_dir_is_removed_on_drop() {
        let (temp_dir, _path) = temp_path("cleanup-on-drop");
        let directory = temp_dir.path.clone();
        assert!(directory.exists());
        drop(temp_dir);
        assert!(!directory.exists());
    }

    #[test]
    fn temp_dir_is_removed_when_test_panics() {
        let (temp_dir, _path) = temp_path("cleanup-on-panic");
        let directory = temp_dir.path.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _temp_dir = temp_dir;
            panic!("simulated test failure");
        }));
        assert!(result.is_err());
        assert!(!directory.exists());
    }

    #[test]
    fn missing_file_loads_empty() {
        assert!(load_cache(Path::new("does-not-exist-gps-cache.bin")).is_empty());
    }
}
