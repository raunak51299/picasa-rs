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

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

const MAGIC: &[u8; 8] = b"PCRSGPS1";
const VERSION: u32 = 1;
const HEADER_BYTES: usize = 12;
/// Hard cap on entries: an order of magnitude above any plausible library.
const MAX_ENTRIES: u64 = 1_000_000;
/// Smallest possible encoded entry (path len + size + mtime + tag = 4 B).
const MIN_ENTRY_BYTES: u64 = 4;

#[allow(dead_code)] // consumed by the scanner (map/scanner.rs)
pub const MAX_CACHE_BYTES: u64 = 128 * 1024 * 1024;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[allow(dead_code)] // consumed by the scanner (map/scanner.rs)
pub struct GeoData {
    pub lat: f64,
    pub lon: f64,
    pub timestamp: i64,
    pub orientation: u8,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[allow(dead_code)] // consumed by the scanner (map/scanner.rs)
pub struct CacheEntry {
    pub path: PathBuf,
    pub file_size: u64,
    pub mtime: i64,
    /// `None` = file seen, no usable GPS (negative entry: skip re-parsing).
    pub geo: Option<GeoData>,
}

/// `%LOCALAPPDATA%\picasa-rs\gps_cache.bin`, falling back to the Roaming
/// `%APPDATA%` root when LOCALAPPDATA is unavailable.
#[allow(dead_code)] // consumed by the scanner (map/scanner.rs)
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

fn decode_cache(bytes: &[u8]) -> Result<HashMap<PathBuf, CacheEntry>> {
    if bytes.len() < HEADER_BYTES || &bytes[..8] != MAGIC {
        bail!("not a picasa-rs GPS cache");
    }
    let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    if version != VERSION {
        bail!("unsupported GPS cache version {version}");
    }
    let payload = &bytes[HEADER_BYTES..];
    let (claimed, _consumed) = decode_varint_len(payload)?;
    let max_by_bytes = payload.len() as u64 / MIN_ENTRY_BYTES;
    if claimed > MAX_ENTRIES || claimed > max_by_bytes {
        bail!("implausible GPS cache entry count {claimed}");
    }
    let config = bincode::config::standard().with_limit::<{ 128 * 1024 * 1024 }>();
    let (entries, _read): (Vec<CacheEntry>, usize) =
        bincode::serde::decode_from_slice(payload, config).context("could not decode GPS cache")?;
    Ok(entries
        .into_iter()
        .map(|entry| (entry.path.clone(), entry))
        .collect())
}

fn load_inner(path: &Path) -> Result<HashMap<PathBuf, CacheEntry>> {
    let len = std::fs::metadata(path)
        .with_context(|| format!("could not stat GPS cache {}", path.display()))?
        .len();
    if len > MAX_CACHE_BYTES {
        bail!(
            "GPS cache {} is {len} bytes, over the {MAX_CACHE_BYTES} byte cap",
            path.display()
        );
    }
    let bytes = std::fs::read(path)
        .with_context(|| format!("could not read GPS cache {}", path.display()))?;
    decode_cache(&bytes)
}

/// Load the cache, falling back to empty (with a warning) on any failure —
/// a corrupt cache must never block photo viewing.
#[allow(dead_code)] // consumed by the scanner (map/scanner.rs)
pub fn load_cache(path: &Path) -> HashMap<PathBuf, CacheEntry> {
    match load_inner(path) {
        Ok(entries) => entries,
        Err(error) => {
            log::warn!("could not load GPS cache {}: {error:#}", path.display());
            HashMap::new()
        }
    }
}

/// Atomically write the whole cache (tmp file + sync + rename, the
/// `preferences` save pattern) so a crash never truncates it.
#[allow(dead_code)] // consumed by the scanner (map/scanner.rs)
pub fn save_cache(path: &Path, entries: &HashMap<PathBuf, CacheEntry>) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("could not create GPS cache folder {}", parent.display()))?;
    }
    let values: Vec<CacheEntry> = entries.values().cloned().collect();
    let mut bytes = Vec::with_capacity(HEADER_BYTES);
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&VERSION.to_le_bytes());
    let payload = bincode::serde::encode_to_vec(&values, bincode::config::standard())
        .context("could not encode GPS cache")?;
    bytes.extend_from_slice(&payload);

    let temporary = path.with_file_name(format!("gps_cache.tmp-{}", std::process::id()));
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

    use super::{CacheEntry, GeoData, MAX_CACHE_BYTES, load_cache, save_cache};

    fn temp_path(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("picasa-rs-cache-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        directory.join("gps_cache.bin")
    }

    fn sample_entries() -> HashMap<PathBuf, CacheEntry> {
        let mut entries = HashMap::new();
        entries.insert(
            PathBuf::from("a.jpg"),
            CacheEntry {
                path: PathBuf::from("a.jpg"),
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
            CacheEntry {
                path: PathBuf::from("b.jpg"),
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
        let path = temp_path("roundtrip");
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
    fn corrupt_and_wrong_version_load_empty() {
        let path = temp_path("corrupt");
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
        let path = temp_path("huge-len");
        std::fs::write(&path, header_with_len(u64::MAX)).unwrap();
        assert!(load_cache(&path).is_empty());

        std::fs::write(&path, header_with_len(1_000_001)).unwrap();
        assert!(load_cache(&path).is_empty());
    }

    #[test]
    fn over_cap_file_loads_empty_without_decoding() {
        let path = temp_path("over-cap");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_CACHE_BYTES + 1).unwrap();
        assert!(load_cache(&path).is_empty());
    }

    #[test]
    fn missing_file_loads_empty() {
        assert!(load_cache(Path::new("does-not-exist-gps-cache.bin")).is_empty());
    }
}
