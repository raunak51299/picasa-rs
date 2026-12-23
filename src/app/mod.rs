//! Application state machine and winit event handling.

mod animation;
mod cache;
mod events;
mod filmstrip;
mod input;
pub(crate) mod slideshow;
mod ui;

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use egui_wgpu::ScreenDescriptor;
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy};
use winit::keyboard::{Key, KeyCode, ModifiersState, PhysicalKey};
use winit::window::{CursorIcon, Fullscreen, ResizeDirection, Window, WindowId};

use crate::animation::Playback;
use crate::info::{self, PhotoInfo};
use crate::loader::{Loader, LoaderEvent};
use crate::map::MapState;
use crate::preferences::{Preferences, WindowedBackdrop};
use crate::preview::PreviewWindow;
use crate::renderer::{GpuPhoto, PhotoDraw, Renderer};
use crate::viewer::camera::{Camera, Vec2};
use crate::viewer::navigation::Navigation;

use self::slideshow::Slideshow;

const FULL_PREFETCH_RADIUS: usize = 3;
// Photo-cache retention (radius + byte budget) lives in preferences
// (`photo_cache_radius`, `photo_cache_budget_mb`); see `cache.rs`.
const THUMB_RADIUS: usize = 16;
const THUMB_CACHE_LIMIT: usize = 320;
/// Side arrows fade out sooner than the HUD (2s vs the HUD's configurable
/// `hud_fade`, default 3s), leaving the control bar and filmstrip behind.
const ARROW_IDLE: Duration = Duration::from_millis(2000);
/// Side navigation arrow geometry, in egui points (used by `ui.rs`).
/// The hit-absorption margin extends the consumed press area well past
/// the circle so near-misses don't drop fullscreen into windowed mode;
/// the click target itself stays tight (circle + `ARROW_CLICK_PAD`).
const ARROW_SIZE: f32 = 52.0;
const ARROW_EDGE_OFFSET: f32 = 14.0;
const ARROW_HIT_MARGIN: f32 = 18.0;
const ARROW_CLICK_PAD: f32 = 4.0;
/// Custom caption geometry for windowed mode, in egui points (used by
/// `ui.rs` for drawing and `input.rs` for the drag band, which scales
/// by the window's scale factor).
const TITLE_BAR_HEIGHT: f32 = 32.0;
const CAPTION_BUTTON_WIDTH: f32 = 46.0;
/// Physical pixels the pointer must travel to wake the idle HUD. Smaller
/// jitter must not bring the control bar back.
const HUD_WAKE_DISTANCE: f64 = 12.0;
const HELP_DURATION: Duration = Duration::from_secs(7);
const TOAST_DURATION: Duration = Duration::from_secs(6);
/// Duration of the help banner's fade-out at the end of its display time;
/// matches the 0.6 divisor used in `ui.rs`.
const HELP_FADE: Duration = Duration::from_millis(600);
/// Delay before retrying a declined surface acquisition while the native
/// preview is still up. Immediate retries would busy-loop while occluded.
const PREVIEW_RETRY_DELAY: Duration = Duration::from_millis(80);
/// How long the current photo may stay unloaded before the loading spinner
/// is replaced by an error card.
const LOAD_TIMEOUT: Duration = Duration::from_secs(15);

struct Toast {
    text: String,
    until: Instant,
}

pub enum UserEvent {
    /// A loader result is waiting in the loader channel.
    LoaderReady,
    /// Another launch asked this viewer to come to the foreground.
    Focus,
    /// Another launch asked this viewer to open a file or directory.
    OpenPath(PathBuf),
    /// A background copy finished.
    JobDone,
    /// A map scan batch is waiting in the scan channel (wiring in Task 8).
    MapScanWake,
}

/// Result of slow file work that ran on a worker thread.
pub(crate) enum JobResult {
    Copied {
        path: PathBuf,
        name: String,
        result: Result<()>,
    },
    /// A shell/share action finished. Toast texts are built on the UI
    /// thread before spawning, so the worker only carries the outcome.
    ShellDone {
        ok_text: String,
        err_text: String,
        result: Result<()>,
    },
    Deleted {
        path: PathBuf,
        name: String,
        result: Result<()>,
    },
    /// A permanent rotation save (`Ctrl+S`) finished.
    RotationSaved {
        path: PathBuf,
        name: String,
        result: Result<()>,
    },
    InfoLoaded {
        path: PathBuf,
        // Boxed to keep the enum small; PhotoInfo carries every EXIF field.
        info: Box<PhotoInfo>,
    },
    /// A folder listing scanned on a worker thread. `generation` identifies
    /// the newest scan request; older completions are discarded.
    FolderScanned {
        generation: u64,
        directory: PathBuf,
        target: Option<PathBuf>,
        fallback_index: usize,
        listing: Result<Vec<PathBuf>>,
        mode: ScanMode,
    },
    PreferencesSaved,
    /// Animation frames resized to the still texture's dimensions on a
    /// worker thread (Lanczos over every frame must not stall the UI).
    AnimationResized {
        animation: Box<crate::loader::decoder::Animation>,
    },
    /// A job panicked on its worker thread.
    Failed(String),
    /// The manual update check finished: `Ok(Some)` carries a newer
    /// release, `Ok(None)` means already up to date.
    UpdateChecked {
        result: Result<Option<crate::update::ReleaseInfo>>,
    },
}

/// What a finished folder scan should do with its listing.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScanMode {
    /// Replace the listing around a newly opened file/folder.
    Open,
    /// Refresh the current listing in place (F5).
    Rescan,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum UiAction {
    Navigate(usize),
    /// Step to the previous photo (same path as the Left arrow key).
    Previous,
    /// Step to the next photo (same path as the Right arrow key).
    Next,
    Fit,
    ActualSize,
    RotateView(bool),
    Delete,
    ConfirmDelete,
    CancelDelete,
    ToggleInfo,
    ToggleShare,
    CopyImage,
    CopyPath,
    OpenDefault,
    OpenGpsMap,
    Reveal,
    Print,
    ZoomIn,
    ZoomOut,
    SetZoom(f32),
    ToggleSlideshow,
    /// Open/close the small slideshow panel holding the play and
    /// interval controls (kept off the main bar).
    ToggleSlideshowPanel,
    SlideshowSlower,
    SlideshowFaster,
    ToggleMap,
    /// Clear the map-filter navigation scope (HUD badge).
    ClearMapFilter,
    Close,
    /// Minimize the windowed window (custom caption button).
    MinimizeWindow,
    /// Go fullscreen from the custom caption's maximize button.
    MaximizeWindow,
    /// Open/close the Settings panel (control-bar button).
    ToggleSettings,
    /// Restore every preference to its default (Settings panel button).
    ResetPreferences,
    /// Windowed backdrop style chosen in Settings (Appearance tab).
    SetWindowedBackdrop(WindowedBackdrop),
    /// Show the config file in Explorer (Settings About tab).
    OpenConfigFolder,
    /// Delete the GPS cache file (Settings About tab).
    ClearGpsCache,
    /// Delete the contents of the map tiles directory (Settings About tab).
    ClearMapTiles,
    /// Ask GitHub for the latest release (Settings About tab).
    CheckForUpdates,
    /// Open the available release's page in the browser (About tab).
    OpenLatestRelease,
}

/// Photo viewing vs. the GPS density map (`M` toggles; map state is built
/// lazily on the first switch so photo startup never pays for it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewMode {
    Photo,
    Map,
}

/// Which page of the Settings panel is showing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SettingsTab {
    Preferences,
    Appearance,
    Shortcuts,
    About,
}

/// Outcome shown next to the About tab's "Check for updates" button.
/// Manual only: nothing is fetched until the user asks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UpdateStatus {
    Idle,
    Checking,
    UpToDate,
    Available { tag: String, url: String },
    Failed(String),
}

/// Cached on-disk sizes for the Settings About tab. Computed only when
/// the Settings panel opens and after a clear (never per frame, so the
/// tiles walk cannot stall rendering).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StorageInfo {
    /// GPS cache file size, or `None` when the file is not present.
    pub gps_cache_bytes: Option<u64>,
    pub tiles_bytes: u64,
    pub tiles_count: usize,
}

/// Total size and file count under `dir`, recursively. A missing or
/// unreadable directory (and unreadable entries) contribute nothing.
pub(crate) fn dir_total_size_and_count(dir: &Path) -> (u64, usize) {
    fn walk(dir: &Path, bytes: &mut u64, count: &mut usize) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                walk(&entry.path(), bytes, count);
            } else {
                if let Ok(metadata) = entry.metadata() {
                    *bytes = bytes.saturating_add(metadata.len());
                }
                *count = count.saturating_add(1);
            }
        }
    }
    let mut bytes = 0;
    let mut count = 0;
    walk(dir, &mut bytes, &mut count);
    (bytes, count)
}

/// Delete everything inside `dir`, keeping the directory itself. A
/// missing directory is already clear.
pub(crate) fn clear_dir_contents(dir: &Path) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            std::fs::remove_dir_all(&path)?;
        } else {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// Snapshot the GPS cache and map tiles sizes from their canonical paths.
pub(crate) fn compute_storage_info() -> StorageInfo {
    let gps_cache_bytes = crate::map::cache::cache_file_path()
        .and_then(|path| std::fs::metadata(&path).ok())
        .map(|metadata| metadata.len());
    let (tiles_bytes, tiles_count) = crate::map::tiles_dir()
        .map(|dir| dir_total_size_and_count(&dir))
        .unwrap_or((0, 0));
    StorageInfo {
        gps_cache_bytes,
        tiles_bytes,
        tiles_count,
    }
}

/// A fullscreen/windowed transition in flight: the window stays
/// hidden until it reaches `target_size`/`target_pos` and a frame has
/// presented at that size (or `deadline` passes as a fallback).
#[derive(Clone, Copy)]
pub(super) struct PendingShow {
    target_size: winit::dpi::PhysicalSize<u32>,
    target_pos: Option<(i32, i32)>,
    deadline: Instant,
    presented: bool,
}

/// Whether a hidden transition window may be shown again: a frame has
/// presented at the target size, and the window has actually arrived
/// at the target size/position (the OS may still be animating the
/// move when the size first matches). Sizes/positions tolerate 2px
/// for frame-border rounding.
fn pending_show_ready(pending: &PendingShow, inner: (u32, u32), outer: Option<(i32, i32)>) -> bool {
    pending.presented
        && inner.0.abs_diff(pending.target_size.width) <= 2
        && inner.1.abs_diff(pending.target_size.height) <= 2
        && match pending.target_pos {
            Some((tx, ty)) => {
                outer.is_some_and(|(x, y)| (x - tx).abs() <= 2 && (y - ty).abs() <= 2)
            }
            None => true,
        }
}

/// Whether the full-resolution level should be drawn: only when zoomed
/// past fit, a full level exists, and no animation is playing (frames
/// upload into the fit level, so drawing full would freeze playback
/// on its first frame).
fn full_level_wanted(zoomed_past_fit: bool, has_full: bool, animation_playing: bool) -> bool {
    zoomed_past_fit && has_full && !animation_playing
}

pub struct App {
    nav: Navigation,
    window: Option<Arc<Window>>,
    pub(crate) renderer: Option<Renderer>,
    /// Path whose full-resolution level was last requested for zooming.
    /// Latched while its decode is in flight (or has failed) so the
    /// per-frame zoom check does not re-request it every frame;
    /// cleared on navigation.
    full_requested_for: Option<PathBuf>,
    /// While a fullscreen/windowed transition is in flight, the window
    /// stays hidden until its inner size reaches the pending target
    /// (or the deadline passes), so intermediate-rect frames —
    /// presented at the old surface size into the new rect and
    /// stretched by DWM — are never shown. Cleared when the window is
    /// shown again in `render`.
    pending_show: Option<PendingShow>,
    /// Native dim + photo preview shown until the GPU presents its first frame.
    preview: Option<PreviewWindow>,
    /// When to drop the preview after the first GPU present. It lingers for a
    /// few frames so DWM has composited the swapchain before the layered
    /// window disappears, otherwise the desktop can flash for one frame.
    preview_until: Option<Instant>,
    preview_drop_pending: bool,
    /// When to retry presenting after the surface declined a frame while
    /// the preview drop is pending. Deadline-driven (see `about_to_wait`)
    /// so an occluded surface cannot busy-loop the render path.
    preview_retry_at: Option<Instant>,
    /// Delay egui asked for at the last pass (`Duration::MAX` when it wants
    /// no repaint, zero for an immediate one). Drives `about_to_wait`
    /// scheduling instead of polling whenever any repaint is outstanding.
    egui_repaint_delay: Duration,
    /// Deadline by which the current photo must finish loading, else the
    /// watchdog surfaces an error instead of spinning forever.
    load_deadline: Option<Instant>,
    egui_ctx: egui::Context,
    egui_state: Option<egui_winit::State>,
    pub(crate) loader: Option<Loader>,
    camera: Camera,
    /// Quarter turns applied to each photo for this run only, until
    /// `Ctrl+S` saves them into the file (see `save_rotation`).
    session_rotation: HashMap<PathBuf, u8>,
    photos: HashMap<PathBuf, GpuPhoto>,
    thumbs: HashMap<PathBuf, egui::TextureHandle>,
    /// Animation of the current photo, if it has more than one frame.
    animation: Option<Playback>,
    /// GIF/WebP files known to contain a single frame.
    no_animation: HashSet<PathBuf>,
    /// Files whose animation failed to decode; F5 retries them.
    failed_animation: HashSet<PathBuf>,
    /// Prefetch and thumbnail results held back until the first photo is on
    /// screen, so their CPU/GPU uploads cannot delay the initial present.
    deferred_loader_events: Vec<LoaderEvent>,
    failed_full: HashMap<PathBuf, String>,
    failed_thumb: HashSet<PathBuf>,
    cursor: Option<PhysicalPosition<f64>>,
    dragging: bool,
    drag_last: Option<PhysicalPosition<f64>>,
    last_activity: Instant,
    last_frame: Instant,
    /// Idle time before the HUD fades out (`preferences.hud_fade_secs`).
    hud_fade: Duration,
    hud_alpha: f32,
    /// Side-arrow opacity, faded on its own shorter idle timer
    /// (`ARROW_IDLE`) toward `arrow_target`.
    arrow_alpha: f32,
    /// False until the first egui frame has been presented; that frame is
    /// slow, so the HUD fade only starts afterwards.
    hud_warmed: bool,
    hud_intro_done: bool,
    /// Pointer position where the HUD was last kept awake. The HUD only
    /// reappears once the pointer moves away from it by a visible amount.
    hud_anchor: Option<PhysicalPosition<f64>>,
    ui_hovered: bool,
    /// True while the pointer is over a borderless-window resize edge.
    /// Resize edge the OS cursor was last set for, so mouse-move storms
    /// only touch the cursor when the edge actually changes.
    resize_cursor: Option<ResizeDirection>,
    scroll_filmstrip: bool,
    /// Expanded range of filmstrip indices whose thumbnails are wanted.
    thumb_viewport: Option<Range<usize>>,
    /// Photo that was on screen just before the current one (path +
    /// view angle), drawn at fit size as the placeholder while the
    /// current photo is still loading and no thumbnail skeleton is up
    /// yet — so navigation never flashes the blank scrim. Set from
    /// `presented` at navigation time (never rewritten by the
    /// incoming photo itself).
    last_shown: Option<(PathBuf, f32)>,
    /// Photo most recently presented (path + view angle), updated
    /// every render while a photo is on screen.
    presented: Option<(PathBuf, f32)>,
    /// Set when navigation lands on an uncached photo; cleared at the
    /// end of the render that first presents the new state. Covers the
    /// one frame where a click's navigation applies after that frame's
    /// egui pass, so no skeleton shapes exist yet.
    just_navigated: bool,
    /// Help banner is visible while now < this; starts expired and is
    /// only shown by pressing H.
    show_help_until: Instant,
    /// Whether the last presented frame showed the help banner / a toast.
    /// `about_to_wait` uses these to request the one frame that removes an
    /// expired overlay; the deadline wake-up alone paints nothing.
    help_visible: bool,
    toast: Option<Toast>,
    toast_visible: bool,
    pending_delete: Option<PathBuf>,
    /// Deletes with a recycle operation in flight; a second Delete for
    /// the same path must not spawn a duplicate shell operation.
    deletes_in_flight: HashSet<PathBuf>,
    /// Rotation saves (`Ctrl+S`) in flight, for the same reason.
    rotation_saves_in_flight: HashSet<PathBuf>,
    show_info: bool,
    photo_info: Option<PhotoInfo>,
    show_share: bool,
    /// Slideshow controls panel (opened by the bar's Slideshow button);
    /// playback itself lives in `slideshow`.
    show_slideshow_panel: bool,
    /// Settings panel (opened by the control bar's Settings button).
    show_settings: bool,
    settings_tab: SettingsTab,
    /// About-tab storage sizes, refreshed when Settings opens and after a
    /// clear (see `StorageInfo`).
    storage_info: Option<StorageInfo>,
    /// Last manual update-check outcome (Settings About tab).
    update_status: UpdateStatus,
    slideshow: Option<Slideshow>,
    /// Remembered between slideshow runs.
    slideshow_interval: Duration,
    preferences: Preferences,
    /// True while a file is being dragged over the window.
    drag_hover: bool,
    modifiers: ModifiersState,
    last_click: Option<(Instant, PhysicalPosition<f64>)>,
    /// Set on right-button press when the photo context menu is eligible;
    /// consumed on the matching release, which is when the menu shows
    /// (tracking on button-down would be cancelled by the button-up).
    secondary_armed: bool,
    quit_requested: bool,
    startup_photo_ready: bool,
    startup_photo_presented: bool,
    /// `start_windowed` as loaded at launch. Snapshotting it keeps a
    /// mid-session toggle of the preference from shrinking the window
    /// later: the setting applies next launch only.
    startup_start_windowed: bool,
    /// `start_windowed` applied once at startup (after the first photo
    /// presented); guards against re-firing every frame.
    startup_windowed_applied: bool,
    proxy: EventLoopProxy<UserEvent>,
    jobs_tx: std::sync::mpsc::Sender<JobResult>,
    jobs_rx: std::sync::mpsc::Receiver<JobResult>,
    jobs_running: usize,
    /// Incremented per folder scan request; completions carrying an older
    /// generation are stale and discarded.
    scan_generation: u64,
    pub(crate) view_mode: ViewMode,
    /// Built lazily on the first switch to Map mode; `None` in Photo mode
    /// until then (zero map work at startup).
    pub(crate) map_state: Option<MapState>,
    /// Scoped navigation set from the map (timeline/box filtered paths in
    /// the current folder, nav order). `None` = full folder listing.
    pub(crate) map_scope: Option<Vec<PathBuf>>,
}

/// Letter shortcuts follow the character the user's layout produces (so R is
/// R on AZERTY or Dvorak); everything else uses the physical key.
/// Prefer Segoe UI for the HUD, with Segoe UI Symbol as a fallback for the
/// rotation arrows. The bundled font renders stray bright boxes next to some
/// glyphs; if neither system font is present the defaults stay in place.
fn install_system_font(ctx: &egui::Context) {
    let windir = std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into());
    let fonts_dir = Path::new(&windir).join("Fonts");
    let mut fonts = egui::FontDefinitions::default();
    let mut installed = Vec::new();

    for (name, file) in [
        ("segoe-ui", "segoeui.ttf"),
        ("segoe-ui-symbol", "seguisym.ttf"),
    ] {
        let path = fonts_dir.join(file);
        let Ok(bytes) = std::fs::read(&path) else {
            log::debug!("system font {} not found", path.display());
            continue;
        };
        fonts.font_data.insert(
            name.to_owned(),
            std::sync::Arc::new(egui::FontData::from_owned(bytes)),
        );
        installed.push(name);
    }
    if installed.is_empty() {
        return;
    }

    if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
        for (index, name) in installed.iter().enumerate() {
            family.insert(index, (*name).to_owned());
        }
    }
    ctx.set_fonts(fonts);
}

/// Advance a session rotation by one quarter turn, wrapping after a full turn.
fn stepped_quarter_turn(turns: u8, clockwise: bool) -> u8 {
    let turns = turns % 4;
    if clockwise {
        (turns + 1) % 4
    } else {
        (turns + 3) % 4
    }
}

fn shortcut_code(logical: &Key, physical: PhysicalKey) -> Option<KeyCode> {
    if let Key::Character(text) = logical {
        let mut chars = text.chars();
        if let (Some(letter), None) = (chars.next(), chars.next()) {
            let code = match letter.to_ascii_lowercase() {
                'a' => Some(KeyCode::KeyA),
                'b' => Some(KeyCode::KeyB),
                'c' => Some(KeyCode::KeyC),
                'd' => Some(KeyCode::KeyD),
                'e' => Some(KeyCode::KeyE),
                'f' => Some(KeyCode::KeyF),
                'g' => Some(KeyCode::KeyG),
                'h' => Some(KeyCode::KeyH),
                'i' => Some(KeyCode::KeyI),
                'j' => Some(KeyCode::KeyJ),
                'k' => Some(KeyCode::KeyK),
                'l' => Some(KeyCode::KeyL),
                'm' => Some(KeyCode::KeyM),
                'n' => Some(KeyCode::KeyN),
                'o' => Some(KeyCode::KeyO),
                'p' => Some(KeyCode::KeyP),
                'q' => Some(KeyCode::KeyQ),
                'r' => Some(KeyCode::KeyR),
                's' => Some(KeyCode::KeyS),
                't' => Some(KeyCode::KeyT),
                'u' => Some(KeyCode::KeyU),
                'v' => Some(KeyCode::KeyV),
                'w' => Some(KeyCode::KeyW),
                'x' => Some(KeyCode::KeyX),
                'y' => Some(KeyCode::KeyY),
                'z' => Some(KeyCode::KeyZ),
                _ => None,
            };
            if code.is_some() {
                return code;
            }
        }
    }
    match physical {
        PhysicalKey::Code(code) => Some(code),
        PhysicalKey::Unidentified(_) => None,
    }
}

impl App {
    pub fn new(
        initial_path: PathBuf,
        initial_listing: Option<Vec<PathBuf>>,
        proxy: EventLoopProxy<UserEvent>,
    ) -> Result<Self> {
        let scan_start = Instant::now();
        // Reuse the listing main already scanned to pick the first image
        // (directory/no-arg launches); file launches scan here, once.
        let nav = match initial_listing {
            Some(paths) => Navigation::from_listing(paths, &initial_path),
            None => Navigation::new(&initial_path),
        }
        .with_context(|| {
            format!(
                "could not build a folder listing for {}",
                initial_path.display()
            )
        })?;
        log::info!(
            "startup[{:.1}ms]: folder scanned in {:.1}ms ({} images)",
            crate::startup_ms(),
            scan_start.elapsed().as_secs_f64() * 1000.0,
            nav.len()
        );

        let egui_ctx = egui::Context::default();
        install_system_font(&egui_ctx);
        egui_ctx.set_theme(egui::Theme::Dark);
        egui_ctx.all_styles_mut(|style| {
            style.visuals = egui::Visuals::dark();
            style.visuals.override_text_color = Some(egui::Color32::from_rgb(232, 234, 240));
            style.spacing.item_spacing = egui::vec2(8.0, 6.0);
            style.spacing.button_padding = egui::vec2(8.0, 4.0);
            // Subpixel-binned glyphs (".", "/", "+") render with stray bright
            // boxes in this egui version.
            style.visuals.text_options.subpixel_binning = false;
        });

        // Start the first decode before the window and GPU exist. Adapter and
        // device creation can take hundreds of milliseconds; decoding in
        // parallel hides most of that latency. 8192 is a safe initial texture
        // limit and is replaced with the real GPU limit once it is known.
        let loader = Loader::new(proxy.clone(), 8192);
        let (jobs_tx, jobs_rx) = std::sync::mpsc::channel();
        loader.set_current(nav.current());
        let first_path = nav
            .current_path()
            .expect("a fresh navigation listing always has a current image");
        loader.request_full(first_path, nav.current(), 3);
        log::info!(
            "startup[{:.1}ms]: loader started, current image queued",
            crate::startup_ms()
        );

        let now = Instant::now();
        let preferences = Preferences::load();
        // Snapshot before `preferences` moves into the struct: only the
        // launch-time value may trigger the startup windowed switch.
        let startup_start_windowed = preferences.start_windowed;
        loader.set_decode_budget(preferences.decode_budget_bytes());

        Ok(Self {
            nav,
            window: None,
            renderer: None,
            full_requested_for: None,
            pending_show: None,
            preview: None,
            preview_until: None,
            preview_drop_pending: false,
            preview_retry_at: None,
            egui_repaint_delay: Duration::MAX,
            load_deadline: None,
            egui_ctx,
            egui_state: None,
            loader: Some(loader),
            camera: Camera::default(),
            session_rotation: HashMap::new(),
            photos: HashMap::new(),
            thumbs: HashMap::new(),
            animation: None,
            no_animation: HashSet::new(),
            failed_animation: HashSet::new(),
            deferred_loader_events: Vec::new(),
            failed_full: HashMap::new(),
            failed_thumb: HashSet::new(),
            cursor: None,
            dragging: false,
            drag_last: None,
            last_activity: now,
            last_frame: now,
            hud_fade: Duration::from_secs(u64::from(preferences.hud_fade_secs)),
            hud_alpha: 0.0,
            arrow_alpha: 0.0,
            hud_warmed: false,
            hud_intro_done: false,
            hud_anchor: None,
            ui_hovered: false,
            resize_cursor: None,
            scroll_filmstrip: true,
            thumb_viewport: None,
            last_shown: None,
            presented: None,
            just_navigated: false,
            show_help_until: Self::initial_show_help_until(now),
            help_visible: false,
            toast: None,
            toast_visible: false,
            pending_delete: None,
            deletes_in_flight: HashSet::new(),
            rotation_saves_in_flight: HashSet::new(),
            show_info: false,
            photo_info: None,
            show_share: false,
            show_slideshow_panel: false,
            show_settings: false,
            settings_tab: SettingsTab::Preferences,
            storage_info: None,
            update_status: UpdateStatus::Idle,
            slideshow: None,
            slideshow_interval: preferences.slideshow_interval,
            preferences,
            drag_hover: false,
            modifiers: ModifiersState::empty(),
            last_click: None,
            secondary_armed: false,
            quit_requested: false,
            startup_photo_ready: false,
            startup_photo_presented: false,
            startup_start_windowed,
            startup_windowed_applied: false,
            proxy,
            jobs_tx,
            jobs_rx,
            jobs_running: 0,
            scan_generation: 0,
            view_mode: ViewMode::Photo,
            map_state: None,
            map_scope: None,
        })
    }

    fn try_resumed(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        if self.window.is_some() {
            return Ok(());
        }

        let (monitor_position, monitor_size) = match event_loop.primary_monitor() {
            Some(monitor) => (Some(monitor.position()), monitor.size()),
            None => (None, PhysicalSize::new(1280, 800)),
        };

        // Start-windowed: create the window at its final photo-sized rect
        // from the very first frame. The mid-session switch is deferred
        // until after the first photo presents (it sizes around the
        // decoded image), but applying that at launch would show the
        // monitor fullscreen first and then jump into the window.
        let launch_windowed = self.startup_start_windowed.then(|| {
            let (width, height) = input::launch_windowed_size(
                self.nav.current_path(),
                (monitor_size.width, monitor_size.height),
            );
            let position = match monitor_position {
                Some(monitor_position) => PhysicalPosition::new(
                    monitor_position.x + (monitor_size.width as i32 - width as i32) / 2,
                    monitor_position.y + (monitor_size.height as i32 - height as i32) / 2,
                ),
                None => PhysicalPosition::new(0, 0),
            };
            (position, PhysicalSize::new(width, height))
        });
        let (position, size) = match &launch_windowed {
            Some((position, size)) => (Some(*position), *size),
            None => (
                monitor_position,
                PhysicalSize::new(
                    monitor_size.width.saturating_sub(1).max(1),
                    monitor_size.height.saturating_sub(1).max(1),
                ),
            ),
        };

        // The native preview matches the final window rect (windowed
        // launch included), so the hand-off to the GPU window changes
        // neither size nor position. A solid-black windowed launch paints
        // the same opaque black the GPU clear will use.
        let preview_position = position.unwrap_or(PhysicalPosition::new(0, 0));
        let preview_alpha = if launch_windowed.is_some()
            && matches!(self.preferences.windowed_backdrop, WindowedBackdrop::Black)
        {
            255
        } else {
            self.preferences.scrim_alpha()
        };
        if let Some(path) = self.nav.current_path() {
            match PreviewWindow::show(
                path,
                preview_position.x,
                preview_position.y,
                size.width,
                size.height,
                preview_alpha,
            ) {
                Ok(preview) => self.preview = Some(preview),
                Err(error) => log::warn!("could not show the startup preview: {error:#}"),
            }
        }

        let mut attributes = Window::default_attributes()
            .with_title("picasa-rs")
            .with_decorations(false)
            .with_transparent(true)
            .with_visible(false)
            .with_inner_size(size);
        attributes = if launch_windowed.is_some() {
            attributes
                .with_resizable(true)
                .with_min_inner_size(PhysicalSize::new(
                    input::WINDOWED_MIN_WIDTH,
                    input::WINDOWED_MIN_HEIGHT,
                ))
        } else {
            attributes
                .with_resizable(false)
                .with_fullscreen(Some(Fullscreen::Borderless(None)))
        };
        if let Some(position) = position {
            attributes = attributes.with_position(position);
        }
        #[cfg(windows)]
        {
            use winit::platform::windows::WindowAttributesExtWindows;

            // No redirection bitmap: the DX12 DirectComposition visual
            // must composite over the windows below in windowed mode too,
            // not over the window's white redirection surface.
            attributes = with_app_icon(attributes).with_no_redirection_bitmap(true);
        }

        let window = Arc::new(
            event_loop
                .create_window(attributes)
                .context("could not create the viewer window")?,
        );

        let title_name = self
            .nav
            .current_path()
            .and_then(Path::file_name)
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        window.set_title(&format!("{title_name} — picasa-rs"));
        input::install_maximize_intercept(&window);

        log::info!("startup[{:.1}ms]: window created", crate::startup_ms());
        let mut renderer =
            Renderer::new(window.clone()).context("could not initialize the wgpu renderer")?;
        // While the native preview is up it already paints the dim backdrop;
        // stacking a second one on top would flash noticeably darker.
        renderer.set_backdrop_alpha(if self.preview.is_some() {
            0.0
        } else {
            self.preferences.scrim_opacity
        });
        log::info!("startup[{:.1}ms]: renderer ready", crate::startup_ms());

        let max_texture_side = renderer.max_texture_side();
        let egui_state = egui_winit::State::new(
            self.egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &*window,
            Some(window.scale_factor() as f32),
            window.theme(),
            Some(max_texture_side as usize),
        );

        log::info!("startup[{:.1}ms]: egui state ready", crate::startup_ms());

        // The camera viewport must match the surface the first frame
        // presents into; the OS may clamp the requested windowed size, so
        // read the real one back for a windowed launch.
        let camera_size = match &launch_windowed {
            Some(_) => window.inner_size(),
            None => size,
        };
        self.camera
            .set_viewport(camera_size.width as f32, camera_size.height as f32);
        let fit_box = self.camera.fit_box();

        self.window = Some(window.clone());
        self.renderer = Some(renderer);
        self.egui_state = Some(egui_state);

        if launch_windowed.is_some() {
            // Created windowed: the one-shot startup switch is already in
            // effect (the render() evaluation is for fullscreen launches
            // only), and the windowed backdrop style applies from the
            // first frame.
            self.startup_windowed_applied = true;
            self.apply_windowed_backdrop();
        }

        if let Some(loader) = &self.loader {
            loader.set_fit_target(fit_box.0, fit_box.1);
            loader.set_max_texture_dim(max_texture_side);
            loader.set_current(self.nav.current());
        }

        // The first decode was started before the window existed and has
        // almost certainly finished by now. Drain it before the first present
        // so the window never appears without its photo.
        self.drain_loader_events();
        self.on_current_changed();

        // Acquiring a surface image for a hidden window can block on some
        // Vulkan drivers, so make the window visible before the first present.
        log::info!("startup[{:.1}ms]: showing window", crate::startup_ms());
        window.set_visible(true);
        log::info!(
            "startup[{:.1}ms]: window visible: {:?}",
            crate::startup_ms(),
            window.is_visible()
        );
        window.request_redraw();
        self.last_frame = Instant::now();
        log::info!(
            "startup[{:.1}ms]: load requests queued",
            crate::startup_ms()
        );

        Ok(())
    }

    fn request_window(&mut self) {
        let Some(loader) = &self.loader else {
            return;
        };

        let current = self.nav.current();
        loader.set_current(current);

        for (rank, index) in self
            .nav
            .indices_by_distance(FULL_PREFETCH_RADIUS)
            .into_iter()
            .enumerate()
        {
            let Some(path) = self.nav.path(index) else {
                continue;
            };
            if self.photos.contains_key(path) || self.failed_full.contains_key(path) {
                continue;
            }
            let priority = match rank {
                0 => 3,
                1 | 2 => 2,
                _ => 1,
            };
            loader.request_full(path, index, priority);
        }

        for (rank, index) in self
            .nav
            .indices_by_distance(THUMB_RADIUS)
            .into_iter()
            .enumerate()
        {
            let Some(path) = self.nav.path(index) else {
                continue;
            };
            if self.thumbs.contains_key(path) || self.failed_thumb.contains(path) {
                continue;
            }
            // The current photo's thumbnail doubles as the loading
            // skeleton, so it jumps ahead of mere filmstrip thumbnails.
            let priority = if rank == 0 { 2 } else { 0 };
            loader.request_thumb(path, index, priority);
        }
    }

    /// Read the current photo's EXIF on a worker thread; the info panel
    /// fills in when `JobResult::InfoLoaded` comes back (and is discarded
    /// if the user has navigated away by then).
    fn request_photo_info(&mut self) {
        self.photo_info = None;
        let Some(path) = self.nav.current_path().map(Path::to_path_buf) else {
            return;
        };
        self.spawn_job(move || JobResult::InfoLoaded {
            info: Box::new(info::read(&path)),
            path,
        });
    }

    /// Zoom-full trigger (cheap check called from `about_to_wait`): when
    /// the current photo is zoomed well past fit and has a fit level but
    /// no full level yet, request the full-resolution level once. The
    /// request stays latched in `full_requested_for` until navigation
    /// (or a stale FullRes unlatches it), so an in-flight (or failed)
    /// decode is not re-requested per frame.
    fn maybe_request_full_res_level(&mut self) {
        if self.view_mode != ViewMode::Photo {
            return;
        }
        let Some(path) = self.nav.current_path().map(Path::to_path_buf) else {
            return;
        };
        if self.full_requested_for.as_deref() == Some(path.as_path()) {
            return;
        }
        let Some(photo) = self.photos.get(&path) else {
            return;
        };
        if photo.has_full() {
            return;
        }
        // Animated files play through the fit level (frames upload
        // there); a full level would freeze playback on its first
        // frame, and likely-animated files should not spend the decode.
        if self.animation_playing_for(&path)
            || (crate::loader::decoder::supports_animation(&path)
                && !self.no_animation.contains(&path)
                && !self.failed_animation.contains(&path))
        {
            return;
        }
        let fit_scale = self.camera.fit_scale(self.camera.target_angle);
        if self.camera.target_scale > fit_scale * 1.25 {
            self.full_requested_for = Some(path.clone());
            if let Some(loader) = &self.loader {
                loader.request_full_res(&path, self.nav.current(), 3);
            }
        }
    }

    /// Push the camera's current fit box to the loader and queue any
    /// missing loads. Shared by the resize handlers, after they update
    /// the surface and camera viewport.
    fn on_viewport_fitted(&mut self) {
        // A minimised/zero-size window reports a degenerate viewport;
        // pushing a 1x1 fit target would poison cached levels with
        // 1x1 textures. The restore resize re-runs this with the real
        // size.
        if self.camera.viewport.x <= 1.0 || self.camera.viewport.y <= 1.0 {
            return;
        }
        let fit_box = self.camera.fit_box();
        if let Some(loader) = &self.loader {
            loader.set_fit_target(fit_box.0, fit_box.1);
        }
        // Drop cached fit levels the new box has outgrown (moving to a
        // larger monitor, restoring from minimise): they would
        // otherwise be sampler-stretched indefinitely, because
        // `request_window` skips cached photos.
        let stale: Vec<PathBuf> = self
            .photos
            .iter()
            .filter(|(_, photo)| {
                cache::fit_level_undersized(
                    photo.display_width,
                    photo.display_height,
                    photo.texture_width,
                    photo.texture_height,
                    fit_box.0,
                    fit_box.1,
                )
            })
            .map(|(path, _)| path.clone())
            .collect();
        for path in &stale {
            self.photos.remove(path);
            self.failed_full.remove(path);
            if self.full_requested_for.as_deref() == Some(path.as_path()) {
                self.full_requested_for = None;
            }
        }
        self.request_window();
    }

    fn on_current_changed(&mut self) {
        if let Some(loader) = &self.loader {
            loader.set_current(self.nav.current());
        }

        self.animation = None;
        self.full_requested_for = None;
        self.scroll_filmstrip = true;
        self.last_click = None;
        if let Some(slideshow) = &mut self.slideshow {
            slideshow.defer(Instant::now());
        }

        let Some(path) = self.nav.current_path().map(Path::to_path_buf) else {
            self.camera.clear_image();
            return;
        };
        // The outgoing photo becomes the loading placeholder. Taken
        // from `presented` (updated only in render) so the incoming
        // photo can never overwrite its own placeholder.
        if let Some(prev) = self.presented.clone()
            && prev.0 != path
        {
            self.last_shown = Some(prev);
        }
        if self.show_info {
            self.request_photo_info();
        }

        if let Some(photo) = self.photos.get(&path) {
            self.camera
                .set_image(photo.display_width as f32, photo.display_height as f32);
            self.just_navigated = false;
        } else {
            self.camera.clear_image();
            self.just_navigated = true;
        }

        self.apply_session_rotation();
        self.request_window();
        self.request_animation_for_current();
        self.record_activity();

        if let Some(window) = &self.window {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            window.set_title(&format!("{name} — picasa-rs"));
            window.request_redraw();
        }
    }

    /// Reapply the current photo's session rotation after the camera has been
    /// reset for a newly selected or newly loaded image.
    fn apply_session_rotation(&mut self) {
        let turns = self
            .nav
            .current_path()
            .and_then(|path| self.session_rotation.get(path))
            .copied()
            .unwrap_or(0);
        self.camera
            .set_rotation(f32::from(turns) * std::f32::consts::FRAC_PI_2);
    }

    fn navigate_by(&mut self, delta: isize) {
        // Scoped navigation (map filter active): step within the scope,
        // which only ever contains current-folder paths.
        if let Some(scope) = self.map_scope.clone()
            && !scope.is_empty()
            && let Some(current) = self.nav.current_path().map(Path::to_path_buf)
            && let Some(step) = crate::map::scope_step(&scope, &current, delta)
            && let Some(target) = scope.get(step).cloned()
            && let Some(index) = self.nav.index_of(&target)
        {
            self.navigate_to(index);
            return;
        }
        if self.nav.step(delta) {
            self.on_current_changed();
        }
    }

    fn navigate_to(&mut self, index: usize) {
        if self.nav.set_current(index) {
            self.on_current_changed();
        }
    }

    /// Replace the current folder listing with one built around a dropped
    /// file, or the first supported image in a dropped folder. Only cheap
    /// path resolution happens here; the directory listing runs on a worker
    /// thread (`finish_folder_scan` applies it) so a slow network folder
    /// cannot freeze input for the scan's duration.
    fn open_path(&mut self, path: &Path) -> Result<()> {
        let absolute = std::path::absolute(path)
            .with_context(|| format!("invalid path: {}", path.display()))?;
        let (directory, target) = if absolute.is_dir() {
            (absolute.clone(), None)
        } else {
            let directory = absolute
                .parent()
                .with_context(|| format!("{} has no parent directory", absolute.display()))?
                .to_path_buf();
            (directory, Some(absolute))
        };
        self.scan_generation += 1;
        let generation = self.scan_generation;
        self.spawn_job(move || {
            let listing = crate::viewer::navigation::list_images(&directory);
            JobResult::FolderScanned {
                generation,
                directory,
                target,
                fallback_index: 0,
                listing,
                mode: ScanMode::Open,
            }
        });
        Ok(())
    }

    /// Current folder listing as owned paths (for map scope intersection).
    pub(crate) fn nav_path_list(&self) -> Vec<PathBuf> {
        (0..self.nav.len())
            .filter_map(|index| self.nav.path(index).map(Path::to_path_buf))
            .collect()
    }

    /// The current folder listing by reference (no per-frame clone).
    pub(crate) fn nav_paths(&self) -> &[PathBuf] {
        self.nav.paths()
    }

    /// Listing mutation counter for cache keys (see `Navigation::generation`).
    pub(crate) fn nav_generation(&self) -> u64 {
        self.nav.generation()
    }

    pub(crate) fn nav_current_path(&self) -> Option<PathBuf> {
        self.nav.current_path().map(Path::to_path_buf)
    }

    pub(crate) fn current_map_root(&self) -> Option<PathBuf> {
        self.nav
            .current_path()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
    }

    /// Photo → Map builds all map state (and starts the scan) here, on the
    /// first toggle only; Map → Photo keeps the state for instant return.
    fn toggle_map(&mut self) {
        match self.view_mode {
            ViewMode::Map => {
                self.view_mode = ViewMode::Photo;
            }
            ViewMode::Photo => {
                self.slideshow = None;
                self.show_info = false;
                self.show_share = false;
                self.show_settings = false;
                if self.map_state.is_none() {
                    // Timing is logged so cold-start regressions are visible:
                    // this must never run before the first toggle.
                    let started = Instant::now();
                    let mut state = MapState::new(self.preferences.map_include_subfolders);
                    state.center_on_current = true;
                    self.map_state = Some(state);
                    log::info!(
                        "map initialized in {:.1}ms",
                        started.elapsed().as_secs_f64() * 1000.0
                    );
                }
                if let Some(state) = &mut self.map_state {
                    // Every entry to Map mode centers on the photo being
                    // viewed (its pin marks the spot on the heatmap).
                    state.center_on_current = true;
                    state.show_current_pin = true;
                }
                self.view_mode = ViewMode::Map;
                self.start_map_scan_if_needed();
            }
        }
    }

    fn start_map_scan_if_needed(&mut self) {
        let Some(root) = self.current_map_root() else {
            return;
        };
        let running = self.map_state.as_ref().is_some_and(|state| {
            state
                .scan
                .as_ref()
                .is_some_and(|handle| handle.root == root)
        });
        if !running {
            self.restart_map_scan();
        }
    }

    /// (Re)scan the current folder from scratch (new root / F5 / toggle of
    /// the include-subfolders option). The previous scan is cancelled.
    pub(crate) fn restart_map_scan(&mut self) {
        let Some(root) = self.current_map_root() else {
            return;
        };
        let cache_path = crate::map::cache::cache_file_path();
        let proxy = self.proxy.clone();
        if let Some(state) = &mut self.map_state {
            let recursive = state.include_subfolders;
            state.start_scan(root, recursive, cache_path, Some(proxy));
        }
    }

    /// Recompute the About-tab storage sizes (Settings opening / after a
    /// clear only — never per frame).
    pub(crate) fn refresh_storage_info(&mut self) {
        self.storage_info = Some(compute_storage_info());
    }

    pub(crate) fn save_preferences_async(&mut self) {
        // Budget edits apply live, without a restart.
        if let Some(loader) = &self.loader {
            loader.set_decode_budget(self.preferences.decode_budget_bytes());
        }
        let preferences = self.preferences.clone();
        self.spawn_job(move || {
            preferences.save();
            JobResult::PreferencesSaved
        });
    }

    pub(crate) fn set_map_include_subfolders_pref(&mut self, include: bool) {
        self.preferences.map_include_subfolders = include;
        self.save_preferences_async();
    }

    pub(crate) fn map_cached_only(&self) -> bool {
        self.preferences.map_cached_only
    }

    /// Toggle cached-only map tiles: persist, and rebuild the basemap
    /// source on the next Map render (the memory-cache of decoded
    /// tiles belongs to the old source).
    pub(crate) fn set_map_cached_only_pref(&mut self, cached_only: bool) {
        self.preferences.map_cached_only = cached_only;
        self.save_preferences_async();
        if let Some(state) = &mut self.map_state {
            state.invalidate_tiles();
        }
    }

    /// Hand a map photo off to the viewer and switch back to Photo mode.
    /// In-listing photos just become current; others go through the normal
    /// folder-open machinery (which re-roots the map on completion).
    pub(crate) fn open_map_photo(&mut self, path: PathBuf) {
        self.view_mode = ViewMode::Photo;
        if let Some(index) = self.nav.index_of(&path) {
            self.navigate_to(index);
            return;
        }
        self.map_scope = None;
        if let Err(error) = self.open_path(&path) {
            let message = format!("{error:#}");
            log::warn!("could not open map photo {}: {message}", path.display());
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            self.show_toast(format!("Could not open {name}: {message}"));
        }
    }

    /// Set the navigation scope from a map-filtered set (timeline/box).
    /// Returns the scope size (intersection with the current listing).
    pub(crate) fn apply_map_filter_scope(&mut self, filtered: &[PathBuf]) -> usize {
        let nav = self.nav_path_list();
        let scope = crate::map::scope_intersection(filtered, &nav);
        if scope.is_empty() {
            self.show_toast("None of those photos are in the current folder");
            return 0;
        }
        let len = scope.len();
        self.map_scope = Some(scope);
        len
    }

    /// Scope navigation to a map-filtered set (timeline/box) and open
    /// it in Photo mode: the current photo when it is in scope,
    /// otherwise the first scoped photo. An empty scope (nothing in
    /// the current folder) keeps Map mode and shows the scope toast.
    pub(crate) fn open_scoped_map_selection(&mut self, filtered: &[PathBuf]) {
        if self.apply_map_filter_scope(filtered) == 0 {
            return;
        }
        let current = self.nav_current_path();
        let target = self
            .map_scope
            .as_ref()
            .and_then(|scope| crate::map::scope_open_target(scope, current.as_deref()).cloned());
        if let Some(target) = target {
            self.open_map_photo(target);
        }
    }

    /// Drain scan messages (called every frame; cheap when idle). On scan
    /// completion, arm the pending center from the current photo.
    fn poll_map_scan(&mut self) {
        let Some(state) = self.map_state.as_mut() else {
            return;
        };
        let changed = state.poll_scan();
        if state.scan_completed {
            state.scan_completed = false;
            if state.center_on_current {
                state.center_on_current = false;
                if let Some(current) = self.nav.current_path().map(Path::to_path_buf)
                    && let Some(photo) = state.index.photos().iter().find(|p| p.path == current)
                {
                    let target = (photo.lat, photo.lon);
                    state.pending_center = Some(target);
                    state.my_position = Some(target);
                }
            }
        }
        if changed && let Some(window) = &self.window {
            window.request_redraw();
        }
    }
}

impl App {
    fn current_photo(&self) -> Option<&GpuPhoto> {
        self.photos.get(self.nav.current_path()?)
    }

    fn record_activity(&mut self) {
        self.last_activity = Instant::now();
    }

    /// True when the pointer moved far enough from `anchor` that the idle HUD
    /// should fade back in. Without an anchor the first movement counts.
    ///
    /// Kept free of window types beyond the position so it can be tested
    /// without a GPU or an event loop.
    fn cursor_wakes_hud(
        anchor: Option<PhysicalPosition<f64>>,
        position: PhysicalPosition<f64>,
    ) -> bool {
        let Some(anchor) = anchor else {
            return true;
        };
        let dx = position.x - anchor.x;
        let dy = position.y - anchor.y;
        dx * dx + dy * dy >= HUD_WAKE_DISTANCE * HUD_WAKE_DISTANCE
    }

    /// Help-banner deadline at startup: already expired, so the banner
    /// does not show on launch — only pressing H shows it (the key
    /// handler sets the deadline to now + HELP_DURATION). Kept pure so
    /// it can be tested without constructing an App.
    fn initial_show_help_until(now: Instant) -> Instant {
        now.checked_sub(HELP_DURATION).unwrap_or(now)
    }

    fn show_toast(&mut self, text: impl AsRef<str>) {
        self.toast = Some(Toast {
            text: truncate(text.as_ref(), 150),
            until: Instant::now() + TOAST_DURATION,
        });
    }

    /// Refresh the folder listing so files added or removed outside the viewer
    /// appear, keeping the current photo selected when it still exists. The
    /// scan runs on a worker thread; `finish_folder_scan` applies it.
    fn rescan_folder(&mut self) {
        let Some(path) = self.nav.current_path().map(Path::to_path_buf) else {
            return;
        };
        let Some(directory) = path.parent().map(Path::to_path_buf) else {
            return;
        };
        let fallback_index = self.nav.current();
        self.scan_generation += 1;
        let generation = self.scan_generation;
        self.spawn_job(move || {
            let listing = crate::viewer::navigation::list_images(&directory);
            JobResult::FolderScanned {
                generation,
                directory,
                target: Some(path),
                fallback_index,
                listing,
                mode: ScanMode::Rescan,
            }
        });
    }

    /// True (with a toast) while a background copy runs.
    fn jobs_busy(&mut self) -> bool {
        if self.jobs_running > 0 {
            self.show_toast("Another operation is still running");
            return true;
        }
        false
    }

    /// Run slow file work off the UI thread; the result comes back through
    /// `UserEvent::JobDone`. A panicking job still reports back (as
    /// `Failed`) so `jobs_running` cannot leak and wedge later operations.
    /// Returns false when the thread could not be started (the job is
    /// dropped and never reports back): callers holding per-job state
    /// (e.g. the delete in-flight guard) must clean up on false.
    fn spawn_job(&mut self, job: impl FnOnce() -> JobResult + Send + 'static) -> bool {
        let sender = self.jobs_tx.clone();
        let proxy = self.proxy.clone();
        let spawned = std::thread::Builder::new()
            .name("picasa-job".to_string())
            .spawn(move || {
                let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)) {
                    Ok(result) => result,
                    Err(payload) => JobResult::Failed(jobs_panic_message(payload)),
                };
                let _ = sender.send(result);
                let _ = proxy.send_event(UserEvent::JobDone);
            });
        match spawned {
            Ok(_) => {
                self.jobs_running += 1;
                true
            }
            Err(error) => {
                // Resource exhaustion must not panic the UI thread or leak
                // the running-job count; surface it like a failed job.
                log::warn!("could not start background job: {error}");
                self.show_toast(format!("Background operation failed: {error}"));
                false
            }
        }
    }

    fn drain_jobs(&mut self) {
        let mut drained = false;
        while let Ok(result) = self.jobs_rx.try_recv() {
            drained = true;
            self.jobs_running = self.jobs_running.saturating_sub(1);
            match result {
                JobResult::Copied { path, name, result } => self.finish_copy(path, name, result),
                JobResult::ShellDone {
                    ok_text,
                    err_text,
                    result,
                } => self.finish_shell(ok_text, err_text, result),
                JobResult::Deleted { path, name, result } => self.finish_delete(path, name, result),
                JobResult::RotationSaved { path, name, result } => {
                    self.finish_rotation_saved(path, name, result)
                }
                JobResult::InfoLoaded { path, info } => {
                    if self.nav.current_path() == Some(path.as_path()) {
                        self.photo_info = Some(*info);
                    }
                }
                JobResult::FolderScanned {
                    generation,
                    directory,
                    target,
                    fallback_index,
                    listing,
                    mode,
                } => self.finish_folder_scan(
                    generation,
                    directory,
                    target,
                    fallback_index,
                    listing,
                    mode,
                ),
                JobResult::PreferencesSaved => {}
                JobResult::AnimationResized { animation } => {
                    self.finish_animation_resize(*animation)
                }
                JobResult::UpdateChecked { result } => match result {
                    Ok(Some(info)) => {
                        self.update_status = UpdateStatus::Available {
                            tag: info.tag,
                            url: info.url,
                        };
                    }
                    Ok(None) => self.update_status = UpdateStatus::UpToDate,
                    Err(error) => {
                        log::warn!("update check failed: {error:#}");
                        self.update_status = UpdateStatus::Failed(format!("{error:#}"));
                    }
                },
                JobResult::Failed(message) => {
                    log::warn!("background job failed: {message}");
                    self.show_toast(format!("Background operation failed: {message}"));
                }
            }
        }
        if drained && let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn finish_shell(&mut self, ok_text: String, err_text: String, result: Result<()>) {
        match result {
            Ok(()) => self.show_toast(ok_text),
            Err(error) => self.show_toast(format!("{err_text}: {error:#}")),
        }
    }

    /// Apply a finished folder scan unless a newer scan request superseded
    /// it while the worker was listing.
    fn finish_folder_scan(
        &mut self,
        generation: u64,
        directory: PathBuf,
        target: Option<PathBuf>,
        fallback_index: usize,
        listing: Result<Vec<PathBuf>>,
        mode: ScanMode,
    ) {
        if generation != self.scan_generation {
            return;
        }
        let paths = match listing {
            Ok(paths) => paths,
            Err(error) => {
                self.show_toast(format!("Could not read the folder: {error:#}"));
                return;
            }
        };
        match mode {
            ScanMode::Open => {
                let Some(target) = target.or_else(|| paths.first().cloned()) else {
                    self.show_toast(format!(
                        "No supported images found in {}",
                        directory.display()
                    ));
                    return;
                };
                if !crate::loader::decoder::is_supported(&target) {
                    self.show_toast("That file is not a supported image");
                    return;
                }
                let nav = match Navigation::from_listing(paths, &target) {
                    Ok(nav) => nav,
                    Err(error) => {
                        let name = target.file_name().unwrap_or_default().to_string_lossy();
                        self.show_toast(format!("Could not open {name}: {error:#}"));
                        return;
                    }
                };

                // Opening another photo from the same folder keeps decoded
                // textures and thumbnails; only failures are retried.
                let same_folder = self
                    .nav
                    .current_path()
                    .and_then(Path::parent)
                    .is_some_and(|folder| Some(folder) == target.parent());

                self.nav = nav;
                self.reset_thumb_viewport();
                if same_folder {
                    self.failed_full.clear();
                    self.failed_thumb.clear();
                } else {
                    self.photos.clear();
                    self.thumbs.clear();
                    self.failed_full.clear();
                    self.failed_thumb.clear();
                }
                self.failed_animation.clear();
                self.no_animation.clear();
                self.animation = None;
                self.deferred_loader_events.clear();
                self.pending_delete = None;
                self.show_info = false;
                self.photo_info = None;
                self.show_share = false;
                self.slideshow = None;
                self.drag_hover = false;

                self.on_current_changed();
            }
            ScanMode::Rescan => {
                let Some(target) = target else {
                    return;
                };
                if paths.is_empty() {
                    self.show_toast("Folder is empty; keeping the current listing");
                    return;
                }
                self.nav = Navigation::refreshed_listing(paths, &target, fallback_index);
                self.reset_thumb_viewport();
                // A re-saved file keeps its path but gets new pixels: drop
                // the cached current photo/thumbnail so both reload.
                if let Some(current) = self.nav.current_path().map(Path::to_path_buf) {
                    self.photos.remove(&current);
                    self.thumbs.remove(&current);
                }
                self.on_current_changed();
                self.show_toast("Folder refreshed");
            }
        }
        // The map root follows the viewer folder: a completed folder change
        // re-roots the map scan (and drops any scope) at the new listing.
        if self.map_state.is_some() {
            self.map_scope = None;
            if matches!(mode, ScanMode::Open)
                && let Some(state) = &mut self.map_state
            {
                state.center_on_current = true;
            }
            self.restart_map_scan();
        }
    }

    /// Hide the window the moment quit is initiated, so teardown
    /// (GPU surface and window drops in `App`'s destructor) happens
    /// invisibly instead of the titlebar frame lingering over a
    /// blank client area. Same pattern as the fullscreen transition.
    fn hide_window(&self) {
        if let Some(window) = &self.window {
            window.set_visible(false);
        }
    }

    fn focus_window(&self) {
        if let Some(window) = &self.window {
            window.set_minimized(false);
            window.set_visible(true);
            window.focus_window();
            window.request_redraw();
        }
    }

    fn hud_target(&self) -> f32 {
        if self.ui_hovered || self.dragging || self.last_activity.elapsed() < self.hud_fade {
            1.0
        } else {
            0.0
        }
    }

    /// Apply the windowed-backdrop style to the renderer for the current
    /// window mode: windowed + solid black/white clears solid, everything
    /// else (dimmed windowed, fullscreen) clears the solid and — in
    /// fullscreen — restores the scrim alpha so returning from a solid
    /// style brings dimming back.
    fn apply_windowed_backdrop(&mut self) {
        let windowed = self
            .window
            .as_ref()
            .is_some_and(|window| window.fullscreen().is_none());
        let solid = if windowed {
            match self.preferences.windowed_backdrop {
                WindowedBackdrop::Black => Some(wgpu::Color {
                    r: 0.0,
                    g: 0.0,
                    b: 0.0,
                    a: 1.0,
                }),
                WindowedBackdrop::White => Some(wgpu::Color {
                    r: 1.0,
                    g: 1.0,
                    b: 1.0,
                    a: 1.0,
                }),
                WindowedBackdrop::Dimmed => None,
            }
        } else {
            None
        };
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.set_solid_backdrop(solid);
            if !windowed {
                renderer.set_backdrop_alpha(self.preferences.scrim_opacity);
            }
        }
    }

    /// Opacity the side arrows are fading toward: visible shortly
    /// after real pointer activity (`last_activity` is only stamped
    /// past the jitter threshold, see `cursor_wakes_hud`), and kept
    /// visible while the pointer rests in a side edge zone or on an
    /// arrow. Hidden in Map mode and for single-photo folders.
    fn arrow_target(&self) -> f32 {
        if self.view_mode == ViewMode::Map || self.nav.len() <= 1 {
            return 0.0;
        }
        if self.last_activity.elapsed() < ARROW_IDLE {
            return 1.0;
        }
        if Self::arrow_kept_visible_by_hover(
            self.cursor,
            self.camera.viewport.x,
            self.camera.viewport.y,
            self.egui_ctx.pixels_per_point(),
        ) {
            return 1.0;
        }
        0.0
    }

    /// Whether a physical-pixel cursor position is in a side edge zone
    /// (outer 12% of the width, any height) or over an arrow button
    /// including its absorption margin. Kept free of window types so
    /// it can be tested without a GPU or an event loop.
    fn arrow_kept_visible_by_hover(
        cursor: Option<PhysicalPosition<f64>>,
        viewport_w: f32,
        viewport_h: f32,
        pixels_per_point: f32,
    ) -> bool {
        let Some(cursor) = cursor else {
            return false;
        };
        if viewport_w <= 0.0 || viewport_h <= 0.0 {
            return false;
        }
        let x = cursor.x as f32;
        let y = cursor.y as f32;
        if x < viewport_w * 0.12 || x > viewport_w * 0.88 {
            return true;
        }
        let ppp = pixels_per_point.max(0.01);
        let size = ARROW_SIZE * ppp;
        let offset = ARROW_EDGE_OFFSET * ppp;
        let margin = ARROW_HIT_MARGIN * ppp;
        let half_h = size * 0.5 + margin;
        let cy = viewport_h * 0.5;
        if y < cy - half_h || y > cy + half_h {
            return false;
        }
        let in_left = x >= offset - margin && x <= offset + size + margin;
        let in_right =
            x >= viewport_w - offset - size - margin && x <= viewport_w - offset + margin;
        in_left || in_right
    }

    fn viewport_center(&self) -> Vec2 {
        Vec2::new(self.camera.viewport.x * 0.5, self.camera.viewport.y * 0.5)
    }

    fn cursor_point(&self) -> Option<Vec2> {
        self.cursor
            .map(|position| Vec2::new(position.x as f32, position.y as f32))
    }
}

/// The previous photo at fit size, drawn fully opaque while the
/// incoming photo is still loading without a skeleton, so the
/// translucent scrim never shows through the photo area during
/// navigation. Free function over disjoint fields so the returned
/// borrow can coexist with `renderer.as_mut()`.
fn previous_photo_draw<'a>(
    current_path: &Path,
    last_shown: &Option<(PathBuf, f32)>,
    photos: &'a HashMap<PathBuf, GpuPhoto>,
    camera: &Camera,
) -> Option<PhotoDraw<'a>> {
    let (prev_path, prev_angle) = last_shown.as_ref()?;
    if prev_path == current_path {
        return None;
    }
    let photo = photos.get(prev_path)?;
    let size = Vec2::new(photo.display_width as f32, photo.display_height as f32);
    let scale = camera.fit_scale_for_size(size, *prev_angle);
    let half_size = size * (scale * 0.5);
    let center = camera.viewport * 0.5;
    Some(PhotoDraw {
        photo,
        use_full: false,
        center: [center.x, center.y],
        half_size: [half_size.x, half_size.y],
        angle: *prev_angle,
        alpha: 1.0,
    })
}

impl App {
    fn render(&mut self, event_loop: &ActiveEventLoop) {
        let Some(window) = self.window.clone() else {
            return;
        };
        if self.renderer.is_none() || self.egui_state.is_none() {
            return;
        }

        // Window state changes (maximize, fullscreen, restore) can deliver a
        // redraw before the matching resize event. Reconcile from the window
        // first, and skip frames while minimized or otherwise zero-sized.
        let window_size = window.inner_size();
        if window.is_minimized() == Some(true) || window_size.width == 0 || window_size.height == 0
        {
            return;
        }
        let surface_size = {
            let renderer = self.renderer.as_mut().expect("renderer was checked above");
            if renderer.surface_size() != (window_size.width, window_size.height) {
                renderer.resize(window_size);
            }
            renderer.surface_size()
        };
        // Transition show: only once the window has reached the target
        // size *and* position and a frame has already presented at that
        // size while hidden — otherwise DWM composites the previous
        // size's buffer scaled into the new rect for a frame or two
        // (the visible stretch/jump). The deadline in `about_to_wait`
        // is the fallback if the OS settles elsewhere.
        if let Some(pending) = self.pending_show {
            let inner = window.inner_size();
            let outer = window.outer_position().ok().map(|p| (p.x, p.y));
            if pending_show_ready(&pending, (inner.width, inner.height), outer) {
                self.pending_show = None;
                window.set_visible(true);
            }
        }

        let now = Instant::now();
        let dt = (now - self.last_frame).as_secs_f32().clamp(0.0, 0.05);
        self.last_frame = now;

        self.poll_map_scan();
        self.camera.update(dt);

        let hud_target = self.hud_target();
        let hud_rate = if self.hud_intro_done { 12.0 } else { 6.0 };
        let hud_t = 1.0 - (-hud_rate * dt).exp();
        self.hud_alpha += (hud_target - self.hud_alpha) * hud_t;
        if (self.hud_alpha - hud_target).abs() < 0.002 {
            self.hud_alpha = hud_target;
        }

        // Side arrows fade on their own shorter timer, same smoothing.
        // Snapping to the exact target lets `about_to_wait` stop
        // polling once faded (alpha == target == 0.0 at idle).
        let arrow_target = self.arrow_target();
        self.arrow_alpha += (arrow_target - self.arrow_alpha) * hud_t;
        if (self.arrow_alpha - arrow_target).abs() < 0.002 {
            self.arrow_alpha = arrow_target;
        }

        // No fade-in on navigation: fading a photo in over the
        // transparent scrim lets the desktop show through it for the
        // whole fade. Photos switch instantly at full opacity;
        // loading states are covered by the skeleton/placeholder.

        // On the first frame with a photo, skip egui entirely. That lets the
        // image appear before the HUD's shader pipeline and font atlas are
        // built; the next frame draws the chrome over the already-visible
        // photo.
        let skip_ui = self.startup_photo_ready
            && !self.startup_photo_presented
            && self.current_photo().is_some();
        let mut paint_jobs = Vec::new();
        let mut textures_delta = egui::TexturesDelta::default();
        let mut pixels_per_point = self.egui_ctx.pixels_per_point();

        if !skip_ui {
            if !self.hud_warmed {
                self.hud_alpha = 0.0;
            }
            let egui_ctx = self.egui_ctx.clone();
            let raw_input = self
                .egui_state
                .as_mut()
                .expect("egui state was checked above")
                .take_egui_input(&window);
            let mut actions = Vec::new();
            let full_output = egui_ctx.run_pass(raw_input, |ctx| {
                actions = self.build_ui(ctx);
            });

            let egui::FullOutput {
                platform_output,
                textures_delta: delta,
                shapes,
                pixels_per_point: scale,
                viewport_output,
                ..
            } = full_output;
            self.egui_repaint_delay = viewport_output
                .get(&egui::ViewportId::ROOT)
                .map_or(Duration::MAX, |output| output.repaint_delay);

            for action in actions {
                self.apply_action(action);
            }

            paint_jobs = egui_ctx.tessellate(shapes, scale);
            textures_delta = delta;
            pixels_per_point = scale;

            self.egui_state
                .as_mut()
                .expect("egui state was checked above")
                .handle_platform_output(&window, platform_output);
            self.ui_hovered = egui_ctx.egui_wants_pointer_input();
        } else {
            self.ui_hovered = false;
            // Restart the HUD fade so the chrome eases in after the photo
            // instead of popping in behind the slow first egui frame.
            self.hud_alpha = 0.0;
        }

        let screen = ScreenDescriptor {
            size_in_pixels: [surface_size.0.max(1), surface_size.1.max(1)],
            pixels_per_point,
        };

        let center = self.camera.screen_center();
        let half_size = self.camera.image_half_size();
        let angle = self.camera.angle;
        let current_path = self.nav.current_path();

        // Remember the presented photo; `on_current_changed` turns it
        // into the outgoing placeholder when navigation happens.
        let shown = current_path
            .filter(|path| self.photos.contains_key(*path))
            .map(|path| (path.to_path_buf(), self.camera.angle));
        if let Some(shown) = shown
            && self.presented.as_ref() != Some(&shown)
        {
            self.presented = Some(shown);
        }

        // Full level when zoomed past 1.25x fit (the same threshold
        // whose crossing requests the level in `about_to_wait`).
        let fit_scale = self.camera.fit_scale(self.camera.target_angle);
        let zoomed_past_fit = self.camera.target_scale > fit_scale * 1.25;
        let animation_playing = current_path.is_some_and(|path| self.animation_playing_for(path));

        let render_result = {
            let photo = if self.view_mode == ViewMode::Map {
                None
            } else {
                current_path
                    .and_then(|path| self.photos.get(path))
                    .map(|photo| PhotoDraw {
                        photo,
                        use_full: full_level_wanted(
                            zoomed_past_fit,
                            photo.has_full(),
                            animation_playing,
                        ),
                        center: [center.x, center.y],
                        half_size: [half_size.x, half_size.y],
                        angle,
                        // Always opaque: any fade-in would let the
                        // desktop show through the transparent scrim.
                        alpha: 1.0,
                    })
            };
            // Previous photo underneath while the current photo is
            // still loading with no thumbnail skeleton up yet —
            // including the very frame navigation was applied in,
            // before the skeleton's egui shapes exist. The translucent
            // scrim is only ever visible in the fit margins, as it is
            // for a settled photo.
            let underlay = if self.view_mode != ViewMode::Map
                && photo.is_none()
                && let Some(cur) = current_path
                && !self.failed_full.contains_key(cur)
                && (!self.thumbs.contains_key(cur) || self.just_navigated)
            {
                previous_photo_draw(cur, &self.last_shown, &self.photos, &self.camera)
            } else {
                None
            };

            self.renderer
                .as_mut()
                .expect("renderer was checked above")
                .render(photo, underlay, &paint_jobs, textures_delta, screen)
        };
        // The navigating frame has presented (with the placeholder if
        // needed); later frames get fresh egui shapes, skeleton included.
        self.just_navigated = false;
        let (render_ok, presented) = match render_result {
            Ok(presented) => (true, presented),
            Err(error) => {
                log::error!("rendering failed: {error:#}");
                self.hide_window();
                event_loop.exit();
                (false, false)
            }
        };
        if presented
            && let Some(pending) = &mut self.pending_show
            && surface_size.0.abs_diff(pending.target_size.width) <= 2
            && surface_size.1.abs_diff(pending.target_size.height) <= 2
        {
            pending.presented = true;
        }
        if presented && self.preview_drop_pending {
            self.preview_drop_pending = false;
            self.preview_retry_at = None;
            // The scrimmed frame is queued. Flush the compositor before the
            // layered preview disappears; otherwise DWM can still show the
            // previous fully transparent frame for one composition, letting
            // the desktop flash through.
            crate::preview::flush_compositor();
            self.preview = None;
        } else if render_ok && !presented && self.preview_drop_pending {
            // Surface acquisition declined the frame; keep the preview up and
            // retry after a delay instead of dropping it over a stale
            // transparent frame. `about_to_wait` owns the retry deadline so
            // an occluded surface cannot spin this path.
            self.preview_retry_at = Some(Instant::now() + PREVIEW_RETRY_DELAY);
        }
        if presented && !skip_ui && !self.hud_warmed {
            // The slow first egui frame is on screen; restart the clock so the
            // fade is not consumed by it.
            self.hud_warmed = true;
            self.last_frame = Instant::now();
            window.request_redraw();
        } else if presented && !self.hud_intro_done && self.hud_alpha >= 0.98 {
            self.hud_intro_done = true;
        }

        if presented && !self.startup_photo_presented && self.current_photo().is_some() {
            self.startup_photo_presented = true;
            log::info!("startup[{:.1}ms]: photo presented", crate::startup_ms());
            self.preview_until = Some(Instant::now() + Duration::from_millis(120));
            if skip_ui {
                window.request_redraw();
            }

            // The first image is visible. Now it is safe to upload the
            // prefetched neighbours without delaying the initial present.
            let deferred = std::mem::take(&mut self.deferred_loader_events);
            for event in deferred {
                self.on_loader_event(event);
            }
        }

        // Start-windowed: once the first photo has presented, shrink to a
        // window sized around it — exactly once, so later navigation never
        // re-triggers the switch. The latch is unconditional at this first
        // evaluation, and the switch fires only when the launch-time
        // snapshot asked for it, so ticking the preference mid-session
        // (it applies next launch) can never shrink this window.
        if self.startup_photo_presented && !self.startup_windowed_applied && self.camera.has_image()
        {
            if self.startup_start_windowed {
                self.switch_to_windowed();
            }
            self.startup_windowed_applied = true;
        }
    }
}

#[cfg(windows)]
fn with_app_icon(attributes: winit::window::WindowAttributes) -> winit::window::WindowAttributes {
    use winit::dpi::PhysicalSize;
    use winit::platform::windows::{IconExtWindows, WindowAttributesExtWindows};

    let small = winit::window::Icon::from_resource(1, Some(PhysicalSize::new(16, 16)))
        .map_err(|error| log::warn!("could not load the window icon: {error}"))
        .ok();
    let large = winit::window::Icon::from_resource(1, Some(PhysicalSize::new(256, 256)))
        .map_err(|error| log::warn!("could not load the taskbar icon: {error}"))
        .ok();

    attributes.with_window_icon(small).with_taskbar_icon(large)
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if let Err(error) = self.try_resumed(event_loop) {
            log::error!("{error:#}");
            event_loop.exit();
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        let response = match (&self.window, &mut self.egui_state) {
            (Some(window), Some(state)) => state.on_window_event(window, &event),
            _ => egui_winit::EventResponse::default(),
        };
        let is_redraw = matches!(event, WindowEvent::RedrawRequested);

        match event {
            WindowEvent::CloseRequested => {
                self.hide_window();
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                if let Some(renderer) = &mut self.renderer {
                    renderer.resize(size);
                }
                self.camera
                    .set_viewport(size.width as f32, size.height as f32);
                // Windows has no maximize event; detect the native maximize
                // through the window state and present it as fullscreen.
                let maximized = self
                    .window
                    .as_ref()
                    .is_some_and(|window| window.is_maximized() && window.fullscreen().is_none());
                if maximized {
                    self.switch_to_fullscreen();
                }
                self.on_viewport_fitted();
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                if let Some(window) = &self.window {
                    let size = window.inner_size();
                    if let Some(renderer) = &mut self.renderer {
                        renderer.resize(size);
                    }
                    self.camera
                        .set_viewport(size.width as f32, size.height as f32);
                    window.request_redraw();
                }
                self.on_viewport_fitted();
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => {
                self.render(event_loop);
            }
            WindowEvent::CursorMoved { position, .. } => {
                log::debug!("cursor moved to {position:?}");
                self.cursor = Some(position);
                let hud_awake = self.last_activity.elapsed() < self.hud_fade;
                if hud_awake || Self::cursor_wakes_hud(self.hud_anchor, position) {
                    self.record_activity();
                    self.hud_anchor = Some(position);
                }

                if self.dragging
                    && self.pending_delete.is_none()
                    && self.view_mode == ViewMode::Photo
                {
                    if let Some(last) = self.drag_last {
                        let delta =
                            Vec2::new((position.x - last.x) as f32, (position.y - last.y) as f32);
                        if delta.length() > 0.01 {
                            self.camera.pan_by(delta);
                            if let Some(window) = &self.window {
                                window.request_redraw();
                            }
                        }
                    }
                    self.drag_last = Some(position);
                }

                if let Some(window) = &self.window {
                    // egui owns the cursor icon everywhere else, but the
                    // resize edges are outside its UI. Only touch the OS
                    // cursor when the edge changes: egui's own repaint
                    // response drives hover redraws, so forcing a frame
                    // per mouse-move event just burns GPU on jitter.
                    let point = Vec2::new(position.x as f32, position.y as f32);
                    let direction = self.resize_direction(point);
                    if direction != self.resize_cursor {
                        self.resize_cursor = direction;
                        window.set_cursor(direction.map_or(CursorIcon::Default, CursorIcon::from));
                    }
                }
            }
            WindowEvent::CursorLeft { .. } => {
                self.cursor = None;
                self.dragging = false;
                self.drag_last = None;
                self.secondary_armed = false;
                let was_resize_cursor = self.resize_cursor.take().is_some();
                self.ui_hovered = false;
                if let Some(window) = &self.window {
                    if was_resize_cursor {
                        window.set_cursor(CursorIcon::Default);
                    }
                    window.request_redraw();
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if !response.consumed
                    && self.pending_delete.is_none()
                    && self.view_mode == ViewMode::Photo
                    && self.camera.has_image()
                {
                    let factor = match delta {
                        MouseScrollDelta::LineDelta(_, y) => {
                            1.18_f32.powf(y * self.preferences.wheel_zoom_speed)
                        }
                        MouseScrollDelta::PixelDelta(position) => {
                            (position.y as f32 * 0.0025).exp()
                        }
                    };
                    if factor.is_finite() && factor > 0.0 {
                        let anchor = self
                            .cursor_point()
                            .unwrap_or_else(|| self.viewport_center());
                        self.camera.zoom_at(anchor, factor);
                        self.record_activity();
                        if let Some(window) = &self.window {
                            window.request_redraw();
                        }
                    }
                }
            }
            WindowEvent::PinchGesture { delta, .. } => {
                if !response.consumed
                    && self.pending_delete.is_none()
                    && self.view_mode == ViewMode::Photo
                    && self.camera.has_image()
                {
                    let factor = (1.0 + delta as f32).clamp(0.1, 10.0);
                    let anchor = self
                        .cursor_point()
                        .unwrap_or_else(|| self.viewport_center());
                    self.camera.zoom_at(anchor, factor);
                    self.record_activity();
                    if let Some(window) = &self.window {
                        window.request_redraw();
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if button == MouseButton::Left {
                    match state {
                        ElementState::Pressed => {
                            if !response.consumed && self.pending_delete.is_none() {
                                self.handle_primary_press(event_loop);
                            }
                        }
                        ElementState::Released => {
                            self.dragging = false;
                            self.drag_last = None;
                            if let Some(window) = &self.window {
                                window.set_cursor(CursorIcon::Default);
                            }
                        }
                    }
                } else if button == MouseButton::Right {
                    match state {
                        ElementState::Pressed => {
                            self.handle_secondary_press(response.consumed);
                        }
                        ElementState::Released => self.handle_secondary_release(),
                    }
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if event.state == ElementState::Pressed
                    && !response.consumed
                    && let Some(code) = shortcut_code(&event.logical_key, event.physical_key)
                {
                    self.handle_key(event_loop, code, event.repeat);
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
            }
            WindowEvent::HoveredFile(_) => {
                self.drag_hover = true;
                self.record_activity();
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::HoveredFileCancelled => {
                self.drag_hover = false;
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::DroppedFile(path) => {
                self.drag_hover = false;
                if let Err(error) = self.open_path(&path) {
                    let message = format!("{error:#}");
                    log::warn!("could not open dropped path {}: {message}", path.display());
                    let name = path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string();
                    self.show_toast(format!("Could not open {name}: {message}"));
                }
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::Focused(false) => {
                self.dragging = false;
                self.drag_last = None;
                self.ui_hovered = false;
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::Occluded(true) => {}
            _ => {}
        }

        if wants_followup_redraw(response.repaint, is_redraw)
            && let Some(window) = &self.window
        {
            window.request_redraw();
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::LoaderReady => self.drain_loader_events(),
            UserEvent::Focus => self.focus_window(),
            UserEvent::JobDone => self.drain_jobs(),
            UserEvent::MapScanWake => self.poll_map_scan(),
            UserEvent::OpenPath(path) => {
                if let Err(error) = self.open_path(&path) {
                    let message = format!("{error:#}");
                    log::warn!(
                        "could not open forwarded path {}: {message}",
                        path.display()
                    );
                    let name = path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string();
                    self.show_toast(format!("Could not open {name}: {message}"));
                }
                self.focus_window();
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.quit_requested {
            self.hide_window();
            event_loop.exit();
            return;
        }

        let now = Instant::now();
        if input::take_pending_fullscreen() {
            self.switch_to_fullscreen();
        }
        // Transition deadline fallback: never leave the window hidden
        // past its target deadline even if no frame has presented.
        if self
            .pending_show
            .is_some_and(|pending| now >= pending.deadline)
        {
            self.pending_show = None;
            if let Some(window) = &self.window {
                window.set_visible(true);
                window.request_redraw();
            }
        }
        // Cheap zoom check: request the full-res level once when the
        // current photo is zoomed well past fit (see the helper).
        self.maybe_request_full_res_level();
        let animation_advanced = self.advance_animation(now);
        if animation_advanced && let Some(window) = &self.window {
            window.request_redraw();
        }

        if self.slideshow.as_ref().is_some_and(|show| show.is_due(now)) {
            if self.pending_delete.is_some() {
                // Don't advance behind an open confirmation dialog.
                if let Some(show) = &mut self.slideshow {
                    show.defer(now);
                }
            } else {
                self.navigate_by(1);
                if let Some(show) = &mut self.slideshow {
                    show.defer(Instant::now());
                }
            }
        }

        if let Some(until) = self.preview_until
            && now >= until
        {
            // Hand the dim backdrop to the GPU window first and only then drop
            // the preview (at the end of the next render), so the two never
            // stack and there is no gap.
            if let Some(renderer) = self.renderer.as_mut() {
                renderer.set_backdrop_alpha(self.preferences.scrim_opacity);
            }
            self.preview_drop_pending = true;
            self.preview_until = None;
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        }
        // Time-gated overlays need one frame at expiry to actually
        // disappear; the deadline wake-up alone would leave them painted
        // until the next input event.
        if self.help_visible && now >= self.show_help_until {
            self.help_visible = false;
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        }
        if self.toast_visible && self.toast.as_ref().is_none_or(|toast| now >= toast.until) {
            self.toast_visible = false;
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        }
        if let Some(retry_at) = self.preview_retry_at
            && now >= retry_at
        {
            self.preview_retry_at = None;
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        }

        // Watchdog for a current photo that never arrives (dropped event,
        // wedged decode): after the timeout, surface the error card
        // instead of spinning forever.
        let current_path = self.nav.current_path().map(Path::to_path_buf);
        let is_loading = self.current_photo().is_none()
            && current_path
                .as_ref()
                .is_some_and(|path| !self.failed_full.contains_key(path));
        if is_loading {
            if self.load_deadline.is_none() {
                self.load_deadline = Some(now + LOAD_TIMEOUT);
            }
        } else {
            self.load_deadline = None;
        }
        if let Some(deadline) = self.load_deadline
            && now >= deadline
        {
            self.load_deadline = None;
            if let Some(path) = current_path {
                self.failed_full
                    .insert(path, "loading timed out".to_string());
            }
            // A timed-out first photo must also open the startup gate, or
            // deferred thumbnails/prefetches stay wedged behind it.
            if !self.startup_photo_presented {
                self.flush_deferred_loader_events();
            }
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        }

        let hud_deadline = self.last_activity + self.hud_fade;
        let help_deadline = self.show_help_until;

        let animating = self.camera.is_animating()
            || animation_advanced
            || (self.hud_alpha - self.hud_target()).abs() > 0.002
            || (self.arrow_alpha - self.arrow_target()).abs() > 0.002
            || (self.help_visible
                && self.show_help_until.saturating_duration_since(now) < HELP_FADE)
            || self.egui_repaint_delay == Duration::ZERO;

        // A minimized/zero-sized window renders nothing (render() returns
        // early), so polling at 8 ms would only burn wake-ups; deadlines
        // below still apply once it is restored.
        let window_hidden = self.window.as_ref().is_some_and(|window| {
            window.is_minimized() == Some(true)
                || window.inner_size().width == 0
                || window.inner_size().height == 0
        });

        if animating && !window_hidden {
            if let Some(window) = &self.window {
                window.request_redraw();
            }
            event_loop.set_control_flow(ControlFlow::WaitUntil(now + Duration::from_millis(8)));
            return;
        }

        let mut next_deadline: Option<Instant> = match (self.preview_until, self.preview_retry_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        if let Some(show) = &self.slideshow {
            let deadline = show.next_advance();
            next_deadline = Some(match next_deadline {
                Some(existing) => existing.min(deadline),
                None => deadline,
            });
        }
        if let Some(deadline) = self
            .animation
            .as_ref()
            .and_then(|playback| playback.next_deadline())
        {
            next_deadline = Some(match next_deadline {
                Some(existing) => existing.min(deadline),
                None => deadline,
            });
        }
        if self.hud_alpha > 0.001 && hud_deadline > now {
            next_deadline = Some(match next_deadline {
                Some(existing) => existing.min(hud_deadline),
                None => hud_deadline,
            });
        }
        // Wake when the side arrows' shorter idle timer expires so
        // their fade starts on time; once faded (alpha snapped to the
        // 0.0 target) no deadline remains and the loop sleeps.
        let arrow_deadline = self.last_activity + ARROW_IDLE;
        if self.arrow_alpha > 0.001 && arrow_deadline > now {
            next_deadline = Some(match next_deadline {
                Some(existing) => existing.min(arrow_deadline),
                None => arrow_deadline,
            });
        }
        if now < help_deadline {
            next_deadline = Some(match next_deadline {
                Some(existing) => existing.min(help_deadline),
                None => help_deadline,
            });
        }
        if self.help_visible
            && let Some(fade_start) = help_deadline.checked_sub(HELP_FADE)
            && fade_start > now
        {
            next_deadline = Some(match next_deadline {
                Some(existing) => existing.min(fade_start),
                None => fade_start,
            });
        }
        if let Some(toast) = &self.toast
            && now < toast.until
        {
            next_deadline = Some(match next_deadline {
                Some(existing) => existing.min(toast.until),
                None => toast.until,
            });
        }
        if let Some(deadline) = self.load_deadline {
            next_deadline = Some(match next_deadline {
                Some(existing) => existing.min(deadline),
                None => deadline,
            });
        }
        // egui asked for a repaint after a delay (e.g. a tooltip): wake
        // once at that delay instead of polling every 8 ms until it passes.
        if self.egui_repaint_delay > Duration::ZERO
            && self.egui_repaint_delay < Duration::MAX
            && let Some(deadline) = now.checked_add(self.egui_repaint_delay)
        {
            next_deadline = Some(match next_deadline {
                Some(existing) => existing.min(deadline),
                None => deadline,
            });
        }

        if let Some(deadline) = next_deadline {
            event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }
}

/// Whether an egui-winit event response should schedule a follow-up frame.
///
/// egui-winit reports `repaint: true` for `RedrawRequested` itself, so
/// honoring it there would schedule a frame for every frame forever and
/// keep the GPU busy at idle. Only other events may ask for a follow-up
/// frame; sustained animation is driven by `about_to_wait` instead.
fn wants_followup_redraw(repaint: bool, is_redraw_requested: bool) -> bool {
    repaint && !is_redraw_requested
}

/// Message for a panicked background job, mirroring the loader's helper.
fn jobs_panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "background job panicked".to_string()
    }
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let mut result: String = text.chars().take(max_chars.saturating_sub(1)).collect();
        result.push('…');
        result
    }
}

#[cfg(test)]
mod tests {
    use super::{
        App, HUD_WAKE_DISTANCE, PendingShow, full_level_wanted, pending_show_ready, shortcut_code,
        wants_followup_redraw,
    };
    use std::time::{Duration, Instant};
    use winit::dpi::{PhysicalPosition, PhysicalSize};
    use winit::keyboard::{Key, KeyCode, NativeKeyCode, PhysicalKey};

    #[test]
    fn full_level_is_wanted_only_when_zoomed_with_full_and_no_animation() {
        // Zoomed past fit, full level attached, still photo: draw full.
        assert!(full_level_wanted(true, true, false));
        // Animation playing: frames upload into the fit level only, so
        // selecting full would freeze playback on its first frame.
        assert!(!full_level_wanted(true, true, true));
        // No full level yet / not zoomed: fit level.
        assert!(!full_level_wanted(true, false, false));
        assert!(!full_level_wanted(false, true, false));
        assert!(!full_level_wanted(false, false, false));
    }

    #[test]
    fn pending_show_requires_presented_size_and_position_match() {
        let pending = PendingShow {
            target_size: PhysicalSize::new(1920, 1080),
            target_pos: Some((0, 0)),
            deadline: Instant::now() + Duration::from_millis(350),
            presented: true,
        };
        // Exact arrival, and within the 2px tolerance.
        assert!(pending_show_ready(&pending, (1920, 1080), Some((0, 0))));
        assert!(pending_show_ready(&pending, (1919, 1079), Some((1, 1))));
        // No frame presented at the target yet: never ready.
        let unpresented = PendingShow {
            presented: false,
            ..pending
        };
        assert!(!pending_show_ready(
            &unpresented,
            (1920, 1080),
            Some((0, 0))
        ));
        // Still at the old (windowed) size: not ready.
        assert!(!pending_show_ready(&pending, (1170, 911), Some((384, 108))));
        // Right size, wrong position (OS still animating the move).
        assert!(!pending_show_ready(&pending, (1920, 1080), Some((100, 0))));
        // Unknown position with a target: not ready.
        assert!(!pending_show_ready(&pending, (1920, 1080), None));
    }

    #[test]
    fn a_redraw_request_never_schedules_the_next_frame() {
        // egui-winit answers `repaint: true` for RedrawRequested itself;
        // honoring that would render forever and spike the GPU at idle.
        assert!(!wants_followup_redraw(true, true));
        assert!(wants_followup_redraw(true, false));
        assert!(!wants_followup_redraw(false, false));
        assert!(!wants_followup_redraw(false, true));
    }

    #[test]
    fn letter_shortcuts_follow_the_layout_not_the_key_position() {
        // On AZERTY the physical Q position produces "a".
        let azerty_a = Key::Character("a".into());
        assert_eq!(
            shortcut_code(&azerty_a, PhysicalKey::Code(KeyCode::KeyQ)),
            Some(KeyCode::KeyA)
        );
        // Non-Latin layouts fall back to the physical key.
        let cyrillic = Key::Character("к".into());
        assert_eq!(
            shortcut_code(&cyrillic, PhysicalKey::Code(KeyCode::KeyR)),
            Some(KeyCode::KeyR)
        );
        assert_eq!(
            shortcut_code(
                &Key::Unidentified(NativeKeyCode::Unidentified.into()),
                PhysicalKey::Unidentified(NativeKeyCode::Unidentified)
            ),
            None
        );
    }

    fn at(x: f64, y: f64) -> PhysicalPosition<f64> {
        PhysicalPosition::new(x, y)
    }

    #[test]
    fn the_first_pointer_move_wakes_the_hud() {
        assert!(App::cursor_wakes_hud(None, at(10.0, 20.0)));
    }

    #[test]
    fn jitter_does_not_wake_the_hud() {
        let anchor = at(500.0, 500.0);
        assert!(!App::cursor_wakes_hud(Some(anchor), at(503.0, 500.0)));
        assert!(!App::cursor_wakes_hud(Some(anchor), at(500.0, 507.0)));
        assert!(!App::cursor_wakes_hud(Some(anchor), at(504.0, 505.0)));
    }

    #[test]
    fn a_long_move_wakes_the_hud() {
        let anchor = at(500.0, 500.0);
        assert!(App::cursor_wakes_hud(Some(anchor), at(530.0, 500.0)));
        assert!(App::cursor_wakes_hud(Some(anchor), at(500.0, 470.0)));
        assert!(App::cursor_wakes_hud(Some(anchor), at(520.0, 520.0)));
    }

    #[test]
    fn the_wake_threshold_is_inclusive() {
        let anchor = at(0.0, 0.0);
        assert!(App::cursor_wakes_hud(
            Some(anchor),
            at(HUD_WAKE_DISTANCE, 0.0)
        ));
        assert!(!App::cursor_wakes_hud(
            Some(anchor),
            at(HUD_WAKE_DISTANCE - 0.1, 0.0)
        ));
    }

    #[test]
    fn arrows_stay_visible_over_the_edge_zones() {
        let kept =
            |x: f64, y: f64| App::arrow_kept_visible_by_hover(Some(at(x, y)), 400.0, 900.0, 1.0);
        // Left/right 12% strips, at any height.
        assert!(kept(30.0, 100.0));
        assert!(kept(390.0, 100.0));
        // Screen centre is neither zone nor arrow.
        assert!(!kept(200.0, 450.0));
    }

    #[test]
    fn arrows_stay_visible_on_and_around_the_buttons() {
        let kept =
            |x: f64, y: f64| App::arrow_kept_visible_by_hover(Some(at(x, y)), 400.0, 900.0, 1.0);
        // Left arrow rect incl. its absorption margin is x -4..84,
        // y 406..494 — point (80, 450) is outside the 12% zone (< 48)
        // but on the button's margin.
        assert!(kept(80.0, 450.0));
        // Right arrow mirrored: x 316..404.
        assert!(kept(320.0, 450.0));
        // Same x as the left arrow but far above it: not kept.
        assert!(!kept(80.0, 100.0));
        // No cursor reported: not kept.
        assert!(!App::arrow_kept_visible_by_hover(None, 400.0, 900.0, 1.0));
    }

    #[test]
    fn arrow_hover_accounts_for_pixels_per_point() {
        // Physical 800x1800 at 200% scaling: logical arrow geometry
        // doubles. The expanded left rect is x -8..168, y 812..988.
        let kept =
            |x: f64, y: f64| App::arrow_kept_visible_by_hover(Some(at(x, y)), 800.0, 1800.0, 2.0);
        assert!(kept(150.0, 900.0));
        assert!(!kept(170.0, 900.0));
    }

    #[test]
    fn session_rotation_wraps_after_four_turns() {
        let mut turns = 0;
        for _ in 0..4 {
            turns = super::stepped_quarter_turn(turns, true);
        }
        assert_eq!(turns, 0);
        assert_eq!(super::stepped_quarter_turn(3, true), 0);
        assert_eq!(super::stepped_quarter_turn(0, false), 3);
        assert_eq!(super::stepped_quarter_turn(3, false), 2);
    }

    #[test]
    fn session_rotation_directions_are_inverse() {
        for turns in 0..4 {
            let clockwise = super::stepped_quarter_turn(turns, true);
            assert_eq!(super::stepped_quarter_turn(clockwise, false), turns);
        }
    }

    #[test]
    fn dir_total_counts_files_recursively_and_ignores_missing_dirs() {
        let root =
            std::env::temp_dir().join(format!("picasa-rs-storage-{}-total", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let nested = root.join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(root.join("one.bin"), [0u8; 100]).unwrap();
        std::fs::write(nested.join("two.bin"), [0u8; 250]).unwrap();
        std::fs::write(nested.join("three.bin"), [0u8; 50]).unwrap();

        assert_eq!(super::dir_total_size_and_count(&root), (400, 3));
        assert_eq!(
            super::dir_total_size_and_count(&root.join("missing")),
            (0, 0)
        );

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn clear_dir_contents_keeps_the_directory_itself() {
        let root =
            std::env::temp_dir().join(format!("picasa-rs-storage-{}-clear", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let nested = root.join("sub");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(root.join("one.bin"), [0u8; 10]).unwrap();
        std::fs::write(nested.join("two.bin"), [0u8; 10]).unwrap();

        super::clear_dir_contents(&root).unwrap();

        assert!(root.is_dir());
        assert_eq!(super::dir_total_size_and_count(&root), (0, 0));
        // Clearing again (and a missing directory) is a no-op success.
        super::clear_dir_contents(&root).unwrap();
        super::clear_dir_contents(&root.join("missing")).unwrap();

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn help_banner_deadline_starts_expired() {
        // The help banner must not show on launch; only pressing H
        // (which sets the deadline to now + HELP_DURATION) shows it.
        let now = std::time::Instant::now();
        assert!(
            App::initial_show_help_until(now) <= now,
            "initial help deadline must already be expired at startup"
        );
    }
}
