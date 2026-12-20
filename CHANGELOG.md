# Changelog

Notable changes to picasa-rs. Format follows
[Keep a Changelog](https://keepachangelog.com/); versions are Git tags.

## [Unreleased]

## [0.4.1] - 2026-12-20

### Added

- Settings → About has a **Check for updates** button: it asks GitHub for
  the latest release and, when a newer version exists, offers a button
  that opens the release page. Manual only — nothing is fetched at startup.

### Fixed

- Settings panel polish: removed the Appearance tab's helper texts under
  the backdrop-dimming and filmstrip-size sliders, and the **Reset to
  defaults** row now sits directly under its separator instead of being
  centered in the panel's leftover height on short tabs.

## [0.4.0] - 2026-12-18

### Added

- Right-clicking the photo itself opens the native Windows file context
  menu for that image (Open with, Print, Properties, installed shell
  actions — the classic menu, as in Explorer's "Show more options").
  Right-clicks on the backdrop, HUD, filmstrip, and panels are unchanged.
- A **Settings** button on the control bar opens a tabbed settings
  panel: **Preferences** (slideshow interval, delete confirmation, map
  subfolder scan), **Appearance** (backdrop dimming slider, applied
  live), and an **About** page with the version and project links. A
  Reset to defaults button at the bottom restores every preference.

### Fixed

- Windowed mode is transparent now, with no native title bar: the window
  previously composited over a white backing surface in windowed mode
  (flat gray margins instead of the desktop showing through), and showed
  the stock white caption. It now stays borderless in both modes with a
  custom-drawn transparent caption (title text plus minimize /
  fullscreen / close buttons) that blends seamlessly with the backdrop.
  Drag the title area to move the window; double-click it or use the
  maximize button for fullscreen, exactly like a native title bar.

## [0.3.1] - 2026-12-16

### Added

- While a photo preview is shown on the map (hovering a dot or heat
  blob), that photo's own histogram bar on the timeline turns amber,
  following the previewed photo when arrow-cycling a stack. Dates
  outside a zoomed axis window highlight nothing rather than
  clamping to an edge bin.
- Map mode now centers on the current photo every time it is opened
  and marks its location with a red pin (visible over the heatmap at
  any zoom), so the photo being viewed is unmistakable. Photos
  without GPS coordinates show a "current photo has no GPS" hint in
  the map header instead.

### Changed

- Photos are now decoded to the size they are shown at instead of
  always at full resolution: JPEGs are DCT-scaled during decode (via
  WIC) to the fit box, and the full-resolution image is only decoded
  when you zoom in past fit size. Filmstrip thumbnails likewise use
  the JPEG's embedded EXIF thumbnail when present, falling back to a
  scaled decode. Browsing large photos uses roughly 60% less memory
  (measured peak private bytes 1350 MB → 560 MB while stepping through
  twenty 12 MP JPEGs), with no visible change at fit size.

### Fixed

- The white native title bar no longer flashes while switching
  between windowed and fullscreen: the maximize button and
  caption double-click are intercepted before the OS can show its
  captioned maximize animation, and the window stays hidden across
  the switch until the first correctly-sized frame is ready.
- Map timeline histogram bars no longer jiggle while zooming or
  panning the date axis. Buckets now sit on an absolute time grid
  anchored at the full range start, so at a fixed zoom a bucket's
  count never changes while panning (bars slide sideways instead of
  being repartitioned every frame), and the height scale eases
  toward each view's max bucket instead of snapping to it when the
  tallest bucket splits, merges, or leaves the view. Wheel zoom is
  also discrete now: egui's smoothed per-frame scroll deltas
  accumulate into whole-notch steps (one OS notch measures 40
  smoothed units) applied at once, so the span — and with it every
  bucket count — no longer changes on every frame while a notch
  settles. The normalization max ignores edge buckets whose visible
  sliver is under a pixel, which previously halved every bar at
  some zoom levels.
- The map timeline's green range handles are far easier to grab: the
  press tolerance around each handle widened from ±8pt to ±14pt, the
  painted pills grew from 6×12pt to 10×16pt, and the histogram widget
  gained invisible side padding so a handle flush at the edge (the
  default full-range selection) can be pressed on its outer half —
  that half used to be painted outside the widget rect and dead.
  Hovering a handle now also shows the horizontal-resize cursor.
- The map right-click menu (Open in Google Maps / Copy coordinates /
  View stack) no longer vanishes as soon as the cursor moves off the
  photo dot toward a menu item. The snapshotted target bucket was
  being discarded on the right-press frame — egui's popup only opens
  on release — after which the menu survived only while the pointer
  stayed over the bucket. The snapshot now lives for the menu's whole
  life and the popup is rendered every frame egui reports it open.
- Photo info panel no longer freezes at a tiny height: egui Areas
  persist their previous frame's size, and the panel's first frame
  (still loading) is one label tall, which capped the scroll area
  forever. The scroll viewport height is now forced explicitly,
  ending just above the bottom control bar. The panel fill is also
  near-opaque so the photo and its drop shadow no longer bleed
  through as an inner band.
- Closing in windowed mode no longer shows the inner UI vanishing
  first and the empty window frame lingering: the window is hidden
  the moment quit is initiated, so teardown happens invisibly.

## [0.3.0] - 2026-12-14

### Added

- On-screen previous/next arrows at the left and right screen edges
  (fade with the HUD; hidden for single-photo folders). They step
  exactly like `Left`/`Right`: wrap-around and Map-filter scope aware.
- Loading skeleton: navigating to an uncached photo (e.g. clicking a
  filmstrip thumbnail) now shows its thumbnail at photo size instantly
  instead of a blank translucent scrim, until the full decode lands.

### Changed

- Slideshow play/pause and interval controls moved off the control bar
  into a panel opened by the bar's new **Slideshow** button.
- Photo info panel now fills the window height between its top offset
  and a small bottom margin (previously reserved space for the
  filmstrip/control bar, making it short in small windows).
- Fitted (not zoomed) photos can now be dragged freely, like in the
  original Picasa viewer; dragging stops with a grabbable strip still
  on screen, and `0`/Fit recentres. Zoomed-in panning still clamps at
  the image edges.
- Side navigation arrows now fade out after 2s idle (ahead of the HUD),
  stay visible while the pointer is in a side edge zone or over an
  arrow, and carry an 18px invisible absorption margin so near-miss
  clicks don't drop fullscreen into windowed mode. Once faded, the
  idle loop sleeps with no repaint spin.
- Bottom control bar regrouped: the zoom percentage now sits with the
  zoom controls (`- slider + % Fit 1:1 ↺ ↻`), right-side `|` dividers
  separate Tools (`Map Share Info`) from a muted-red-on-hover
  `Delete`, and the filename slot/pill padding are trimmed for balance.

### Fixed

- Zooming in from a free-dragged fitted photo no longer snaps the
  image across the screen: the drag limit now decays continuously
  from the fit limit to the zoomed edge clamp instead of jumping.
- Navigation no longer flashes the blank translucent scrim: while the
  incoming photo loads and no thumbnail skeleton is up yet (including
  the frame the click applies in), the previous photo stays drawn
  at fit size underneath the loading pill.
- Fixed the same scrim flash after load: the incoming photo's fade-in
  let the desktop show through (including a near-black frame when the
  skeleton handed off to the full image). Photos now switch instantly
  at full opacity with no fade (Picasa-style), the previous photo is
  tracked correctly for the loading placeholder, and the skeleton is
  fully opaque — so the background never shows through the photo
  area during navigation.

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
