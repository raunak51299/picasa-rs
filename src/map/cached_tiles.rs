//! Cached-only map tile source: reads tiles already stored in the
//! on-disk HTTP cache (written by the online `HttpTiles` path) without
//! ever touching the network.
//!
//! The online path stores each tile via http-cache's `CACacheManager`:
//! a cacache entry keyed by http-cache's default `{method}:{uri}` key,
//! holding a postcard `(HttpResponse, CachePolicy)`. This source reads
//! the same entries back synchronously (`cacache::read_sync`) and
//! postcard-decodes them. The storage format is only as stable as the
//! pinned walkers/http-cache versions (see `Cargo.toml`); if a future
//! bump changes it, decoding simply misses and the basemap stays blank
//! in cached-only mode — online mode is unaffected. The stored policy
//! (TTL etc.) is deliberately ignored: offline, a stale tile beats a
//! blank map.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use walkers::sources::{OpenStreetMap, TileUrls};
use walkers::{Tile, TileId, TilePiece, Tiles};

/// Decoded tiles kept in RAM, mirroring walkers' own in-memory tile
/// cache size (256) for the online source.
const RAM_CAP: usize = 256;
/// Negative-cache bound: distinct missing tiles remembered per source
/// instance (cleared wholesale past this, never per-entry).
const MISS_CAP: usize = 4096;

/// http-cache's default cache key for this tile's GET request.
fn tile_cache_key(tile_id: TileId) -> String {
    format!("GET:{}", OpenStreetMap.tile_url(tile_id))
}

/// Decode one stored entry to its PNG body. Non-200 responses and
/// undecodable bytes are misses, never errors.
fn decode_body(bytes: &[u8]) -> Option<Vec<u8>> {
    let (response, _policy): (http_cache::HttpResponse, http_cache_semantics::CachePolicy) =
        postcard::from_bytes(bytes).ok()?;
    (response.status == 200 && !response.body.is_empty()).then_some(response.body)
}

/// Read and decode the cached PNG for `cache_key`, if present.
fn cached_png(cache_dir: &Path, cache_key: &str) -> Option<Vec<u8>> {
    decode_body(&cacache::read_sync(cache_dir, cache_key).ok()?)
}

/// [`Tiles`] source over the existing on-disk cache: hits become egui
/// textures (bounded RAM cache, FIFO eviction), misses return `None`
/// so walkers substitutes a lower-zoom parent tile or leaves the
/// canvas blank. Missing ids are negative-cached so panning over
/// unvisited areas does not re-hit the disk every frame.
pub struct CachedTiles {
    cache_dir: PathBuf,
    ctx: egui::Context,
    tiles: HashMap<TileId, Tile>,
    order: VecDeque<TileId>,
    missing: HashSet<TileId>,
}

impl CachedTiles {
    pub fn new(cache_dir: PathBuf, ctx: egui::Context) -> Self {
        Self {
            cache_dir,
            ctx,
            tiles: HashMap::new(),
            order: VecDeque::new(),
            missing: HashSet::new(),
        }
    }

    fn note_missing(&mut self, tile_id: TileId) {
        if self.missing.len() >= MISS_CAP {
            self.missing.clear();
        }
        self.missing.insert(tile_id);
    }
}

impl Tiles for CachedTiles {
    fn at(&mut self, tile_id: TileId) -> Option<TilePiece> {
        if let Some(tile) = self.tiles.get(&tile_id) {
            return Some(TilePiece::new(
                tile.clone(),
                egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
            ));
        }
        if self.missing.contains(&tile_id) {
            return None;
        }
        // walkers is built without its `vector` feature here, so the
        // default style draws raster tiles as-is.
        let tile = cached_png(&self.cache_dir, &tile_cache_key(tile_id))
            .and_then(|png| Tile::new(&png, &walkers::Style, tile_id.zoom, 256, &self.ctx).ok());
        let Some(tile) = tile else {
            log::debug!("cached-only tiles: no usable cached tile {tile_id:?}");
            self.note_missing(tile_id);
            return None;
        };
        self.tiles.insert(tile_id, tile.clone());
        self.order.push_back(tile_id);
        while self.tiles.len() > RAM_CAP {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if oldest != tile_id {
                self.tiles.remove(&oldest);
            }
        }
        Some(TilePiece::new(
            tile,
            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
        ))
    }

    fn attribution(&self) -> walkers::sources::Attribution {
        OpenStreetMap.attribution()
    }

    fn tile_size(&self) -> u32 {
        OpenStreetMap.tile_size()
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use walkers::TileId;

    use super::{cached_png, tile_cache_key};

    /// Self-cleaning cache directory fixture (removed on drop, panic
    /// included) so test runs cannot leak cacache trees into `%TEMP%`.
    struct TempDir {
        path: PathBuf,
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn temp_dir(name: &str) -> TempDir {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let counter = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "picasa-rs-cached-tiles-{}-{counter}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }

    // Minimal request/response stand-ins so tests can build a real
    // `CachePolicy` the way the HTTP middleware does (the stored entry
    // format includes one), without standing up an HTTP stack.
    struct FakeReq {
        uri: http::Uri,
        method: http::Method,
        headers: http::HeaderMap,
    }

    impl http_cache_semantics::RequestLike for FakeReq {
        fn uri(&self) -> http::Uri {
            self.uri.clone()
        }
        fn is_same_uri(&self, other: &http::Uri) -> bool {
            &self.uri == other
        }
        fn method(&self) -> &http::Method {
            &self.method
        }
        fn headers(&self) -> &http::HeaderMap {
            &self.headers
        }
    }

    struct FakeRes {
        status: http::StatusCode,
        headers: http::HeaderMap,
    }

    impl http_cache_semantics::ResponseLike for FakeRes {
        fn status(&self) -> http::StatusCode {
            self.status
        }
        fn headers(&self) -> &http::HeaderMap {
            &self.headers
        }
    }

    /// Write one entry exactly as the online middleware stores it:
    /// postcard `(HttpResponse, CachePolicy)` under the default cache
    /// key, via cacache.
    fn store_entry(dir: &Path, tile: TileId, status: u16, body: &[u8]) {
        let url = format!(
            "https://tile.openstreetmap.org/{}/{}/{}.png",
            tile.zoom, tile.x, tile.y
        );
        let response = http_cache::HttpResponse {
            body: body.to_vec(),
            headers: http_cache::HttpHeaders::default(),
            status,
            url: url.parse().unwrap(),
            version: http_cache::HttpVersion::Http11,
            metadata: None,
        };
        let policy = http_cache_semantics::CachePolicy::new(
            &FakeReq {
                uri: url.parse().unwrap(),
                method: http::Method::GET,
                headers: http::HeaderMap::new(),
            },
            &FakeRes {
                status: http::StatusCode::from_u16(status).unwrap(),
                headers: http::HeaderMap::new(),
            },
        );
        let bytes = postcard::to_allocvec(&(response, policy)).unwrap();
        cacache::write_sync(dir, tile_cache_key(tile), &bytes).unwrap();
    }

    #[test]
    fn tile_cache_key_matches_the_http_cache_default() {
        // http-cache's default key is `{method}:{uri}`; the online
        // fetcher only ever issues GETs for OSM tiles.
        assert_eq!(
            tile_cache_key(TileId {
                x: 8192,
                y: 4096,
                zoom: 14
            }),
            "GET:https://tile.openstreetmap.org/14/8192/4096.png"
        );
    }

    #[test]
    fn cached_png_reads_back_a_stored_tile_and_rejects_the_rest() {
        let dir = temp_dir("roundtrip");
        let tile = TileId {
            x: 8192,
            y: 4096,
            zoom: 14,
        };
        store_entry(&dir.path, tile, 200, b"fake-png-bytes");
        assert_eq!(
            cached_png(&dir.path, &tile_cache_key(tile)).as_deref(),
            Some(b"fake-png-bytes".as_slice())
        );

        // Never-stored tile: miss, not an error.
        assert_eq!(
            cached_png(
                &dir.path,
                &tile_cache_key(TileId {
                    x: 1,
                    y: 2,
                    zoom: 3
                })
            ),
            None
        );

        // Non-200 stored response: not a usable tile.
        let error_tile = TileId {
            x: 10,
            y: 20,
            zoom: 5,
        };
        store_entry(&dir.path, error_tile, 500, b"nope");
        assert_eq!(cached_png(&dir.path, &tile_cache_key(error_tile)), None);

        // Corrupt entry bytes decode to a miss, never a panic.
        cacache::write_sync(&dir.path, "GET:corrupt", b"not postcard").unwrap();
        assert_eq!(cached_png(&dir.path, "GET:corrupt"), None);
    }
}
