# Changelog

Notable changes to picasa-rs. Format follows
[Keep a Changelog](https://keepachangelog.com/); versions are Git tags.

## [Unreleased]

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
