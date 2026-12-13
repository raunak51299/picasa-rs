# Changelog

Notable changes to picasa-rs. Format follows
[Keep a Changelog](https://keepachangelog.com/); versions are Git tags.

## [Unreleased]

## [0.2.0] - 2026-12-13

### Added

- GPS density map mode (`M` or the HUD Map button): standard (light)
  OpenStreetMap basemap with photo dots and a two-pass wgpu density
  heatmap, lazily initialized so normal photo startup pays nothing.
  Background EXIF GPS scan with an on-disk cache (`gps_cache.bin`,
  revalidated by size/mtime) and disk-cached tiles; only tile x/y/z
  requests leave the machine.
- Timeline panel (top-left): photo-count histogram with mouse-wheel axis
  zoom around the cursor, draggable green range handles, axis pan by
  dragging the histogram, Reset, and View filtered scoping.
- Map layer toggle (`Auto | Heat | Pins`, top-right): `Auto` crossfades
  between the density heatmap and dot/badge markers across zoom 11–13
  (the map now opens zoomed out on the heatmap; clicking a hotspot there
  drill-zooms into it), while `Heat`/`Pins` pin a single layer.
- Hover preview card (top-right) with oriented thumbnail, filename,
  date/time, and stack badge; `Left`/`Right` cycle co-located photos;
  clicking a dot (or the card) opens the displayed photo in the viewer.
- Right-click dot menu: Open in Google Maps, Copy coordinates.
- Box selection (`Shift`+drag) with live rect and action bar — View
  selection opens the current-folder subset in Photo mode as the scope
  (as does the timeline's View filtered), Copy paths (tree-wide), Clear —
  plus scoped navigation and the Photo-mode `Map filter: N photos
  [Clear]` HUD badge. `Esc` cancels a drag in progress.
- Optional subfolder inclusion for the map scan (header checkbox,
  persisted as `map_include_subfolders`) and `F5` map rescan.

## [0.1.0] - 2026-12-11

First public release: a Picasa-inspired, transparent fullscreen photo
viewer for Windows (Rust, winit, wgpu/DX12 DirectComposition, egui).

- Folder browsing with natural sort, virtualized filmstrip, prefetching,
  drag-and-drop, and single-instance hand-off between launches.
- Cursor-anchored zoom/pan, EXIF-aware orientation, GPU mipmaps, animated
  GIF/WebP playback, slideshow, info/share panels, Recycle Bin delete.
- Instant startup via a native Win32 preview while the GPU initializes.
- Hardening from a full code review: idle render loop fixed, animation
  allocation bounded from file headers, loader shutdown/priority/memory
  budget fixes, owner-only DACL + cancellable pipe I/O, safe delete flags.
- Distribution: `v*` tags publish a Windows zip (exe + installer scripts +
  SHA256) to GitHub Releases via `.github/workflows/release.yml`.
