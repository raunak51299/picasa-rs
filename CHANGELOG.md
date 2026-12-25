# Changelog

Notable changes to picasa-rs. Format follows
[Keep a Changelog](https://keepachangelog.com/); versions are Git tags.

## [Unreleased]

## [0.1.6] - 2026-12-25

### Changed

- Slideshow, Settings, and Info panels unified on the control bar's
  shared HUD chrome (frame, headers, segmented tabs); the bar's
  Slideshow pill is now a play icon button.

### Fixed

- Map pin icon tail is filled (no gap), without the fill poking
  into the pin circle.
- Info panel metadata values no longer carry the double quotes the
  EXIF library wraps around strings (e.g. Make shows `Canon`, not
  `"Canon"`).
- Settings tabs were unclickable after switching away from
  Appearance (segmented controls shared widget ids); slider thumbs
  no longer turn transparent on hover.

## [0.1.5] - 2026-12-24

### Added

- Hovering the map timeline histogram now highlights the nearest
  visible photo on the map (ring + preview card), scrubbing through
  photos by date — the reverse of the existing map-to-histogram
  bar highlight.
- Cached-only map tiles option (Settings → Preferences): stops all
  tile downloads and reuses tiles already in the on-disk cache, so
  Map mode works fully offline in previously visited areas.

## [0.1.4] - 2026-12-22

### Changed

- Slideshow panel restyled to match the control bar: same frame,
  Play/Pause pill, and a − / value / + interval cluster with an
  icon close button.

### Fixed

- Control-bar metadata is packed tight against the divider with
  uniform spacing (the filename absorbs the variance, so nothing
  jumps while flipping photos), and long filenames ellipsize
  while keeping their extension.
- Edge navigation arrows no longer paint over the Settings, Info,
  or Share panels (hidden while any of them is open).

## [0.1.3] - 2026-12-21

### Changed

- Bottom control bar redesigned with icon buttons, a segmented
  Fit / 1:1 control, and fixed-width metadata fields.

## [0.1.2] - 2026-12-21

### Added

- `Ctrl+S` saves the current rotation permanently to the file:
  losslessly via the EXIF orientation tag for JPEGs, and by
  re-encoding for other still formats.
- Memory budgets are tunable in Settings → Preferences (and
  `config.toml`): photo cache size (default 512 MiB), decode
  memory budget (default 512 MiB), and cache radius (default 4).

### Fixed

- The filmstrip selection highlight no longer spills past the
  strip's rounded corners in one- or two-photo folders.

## [0.1.1] - 2026-12-20

### Added

- Launching the viewer with no argument and no images in the current
  folder now opens a native file picker (starting in Pictures) instead
  of an error dialog; cancelling exits silently.

## [0.1.0] - 2026-12-20

### Added

- A fast, transparent, Picasa-inspired photo viewer for Windows:
  fullscreen and borderless-windowed viewing, cursor-anchored zoom,
  panning, session-only rotation, a filmstrip, and keyboard-first
  browsing.
- Photo info (EXIF) and share actions (copy image/path, open in the
  default app, reveal in Explorer, print), Delete to the Recycle Bin
  with confirmation, and a slideshow with adjustable interval.
- A GPS photo map with density heatmap, date timeline filtering, and
  per-photo previews.
- A tabbed Settings panel (Preferences, Appearance, Shortcuts, About),
  right-clicking the photo for the native Windows file context menu,
  and a manual **Check for updates** button in Settings → About.
