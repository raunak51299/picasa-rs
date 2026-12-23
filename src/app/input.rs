//! Keyboard, mouse, and HUD action handling.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::KeyCode;
use winit::window::{CursorIcon, Fullscreen, ResizeDirection};

use crate::delete;
use crate::loader::decoder;
use crate::share;
use crate::viewer::camera::{Camera, Vec2};

use super::slideshow::{Slideshow, stepped_interval};
use super::{
    App, HELP_DURATION, JobResult, PendingShow, TOAST_DURATION, Toast, UiAction, ViewMode, truncate,
};

/// Smallest windowed frame: the HUD layout needs this much room. Also the
/// window's minimum inner size in windowed mode.
pub(super) const WINDOWED_MIN_WIDTH: u32 = 480;
pub(super) const WINDOWED_MIN_HEIGHT: u32 = 360;

/// Photo-sized windowed frame: the photo's on-screen extents fitted inside
/// 90% of the monitor (room for the title bar and taskbar), then grown to
/// the HUD minimums — but never back past the monitor cap on a small
/// screen. Shared by the launch-time windowed creation and the
/// fullscreen→windowed switch so both pick the same geometry.
fn windowed_frame_size(photo: Vec2, monitor: Option<(u32, u32)>) -> (u32, u32) {
    let mut width = photo.x.max(1.0);
    let mut height = photo.y.max(1.0);
    let (max_width, max_height) = match monitor {
        Some((monitor_width, monitor_height)) => (
            (monitor_width as f32 * 0.90).max(1.0),
            (monitor_height as f32 * 0.90).max(1.0),
        ),
        None => (f32::INFINITY, f32::INFINITY),
    };
    let fit = (max_width / width).min(max_height / height).min(1.0);
    width *= fit;
    height *= fit;

    let minimum_scale = (WINDOWED_MIN_WIDTH as f32 / width)
        .max(WINDOWED_MIN_HEIGHT as f32 / height)
        .max(1.0);
    let cap_scale = (max_width / width).min(max_height / height);
    let scale = minimum_scale.min(cap_scale.max(1.0));
    width *= scale;
    height *= scale;

    (
        width.round().max(1.0) as u32,
        height.round().max(1.0) as u32,
    )
}

/// Windowed frame for a launch, computed before any decode: the size the
/// fullscreen→windowed switch would pick for the current photo, from its
/// header dimensions. Falls back to a 1280x800 frame when the header
/// cannot be read.
pub(super) fn launch_windowed_size(path: Option<&Path>, monitor: (u32, u32)) -> (u32, u32) {
    let photo = path
        .and_then(decoder::probe_dimensions)
        .map(|(width, height)| {
            let mut camera = Camera::default();
            camera.set_viewport(monitor.0 as f32, monitor.1 as f32);
            camera.set_image(width as f32, height as f32);
            let half = camera.screen_half_size();
            Vec2::new(half.x * 2.0, half.y * 2.0)
        })
        .unwrap_or(Vec2::new(1280.0, 800.0));
    windowed_frame_size(photo, Some(monitor))
}

/// Whether a right press should open the Windows file context menu for the
/// current photo: the press must not have been consumed by egui (HUD,
/// filmstrip, arrows, title bar, panels/dialogs), the viewer must be in
/// Photo mode with a loaded photo, the point must land on the oriented
/// photo bounds, and no delete confirmation may be pending. Pure so the
/// policy is unit-testable without a window or GPU.
pub(super) fn photo_context_menu_eligible(
    consumed: bool,
    view_mode: ViewMode,
    has_current_path: bool,
    has_image: bool,
    point_inside_photo: bool,
    pending_delete: bool,
) -> bool {
    !consumed
        && view_mode == ViewMode::Photo
        && has_current_path
        && has_image
        && point_inside_photo
        && !pending_delete
}

#[cfg(windows)]
fn window_hwnd(window: &winit::window::Window) -> isize {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    if let Ok(handle) = window.window_handle()
        && let RawWindowHandle::Win32(win32) = handle.as_raw()
    {
        win32.hwnd.get()
    } else {
        0
    }
}

/// Intercept `SC_MAXIMIZE` so going fullscreen skips the OS maximize
/// animation, which stretches a snapshot of the windowed surface
/// non-uniformly (caption bar included) to the maximized rect for a
/// few hundred ms. The subclass proc records the request and wakes
/// the event loop; the switch itself runs in `about_to_wait` via
/// `switch_to_fullscreen`.
#[cfg(windows)]
const SC_MAXIMIZE: usize = 0xF030;

#[cfg(windows)]
fn is_sc_maximize(wparam: usize) -> bool {
    (wparam & 0xFFF0) == SC_MAXIMIZE
}

/// Whether a non-client double-click point (screen coordinates)-not
/// on a caption button-lands on the windowed title bar. Caption
/// double-clicks must take the same intercepted path as the maximize
/// button, because DefWindowProc's internal maximize on this gesture
/// bypasses the `SC_MAXIMIZE` swallow above only partially (the OS
/// animation still runs).
#[cfg(windows)]
fn is_caption_dblclick(
    point: (i32, i32),
    rect: (i32, i32, i32, i32),
    caption_h: i32,
    buttons_w: i32,
) -> bool {
    let (left, top, right, _bottom) = rect;
    point.1 >= top && point.1 < top + caption_h && point.0 >= left && point.0 < right - buttons_w
}

#[cfg(windows)]
static PENDING_FULLSCREEN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(windows)]
thread_local! {
    static PREV_WNDPROC: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
}

#[cfg(windows)]
pub(super) fn install_maximize_intercept(window: &winit::window::Window) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GWLP_WNDPROC, SetWindowLongPtrW};
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return;
    };
    // SAFETY: `maximize_subclass_proc` matches the `WNDPROC` signature;
    // the returned previous proc (winit's) is chained from the subclass
    // proc on this thread for the window's lifetime.
    let prev = unsafe {
        SetWindowLongPtrW(
            win32.hwnd.get() as windows_sys::Win32::Foundation::HWND,
            GWLP_WNDPROC,
            maximize_subclass_proc as *const std::ffi::c_void as isize,
        )
    };
    PREV_WNDPROC.with(|prev_cell| prev_cell.set(prev));
}

#[cfg(not(windows))]
pub(super) fn install_maximize_intercept(_window: &winit::window::Window) {}

#[cfg(windows)]
pub(super) fn take_pending_fullscreen() -> bool {
    PENDING_FULLSCREEN.swap(false, std::sync::atomic::Ordering::SeqCst)
}

#[cfg(not(windows))]
pub(super) fn take_pending_fullscreen() -> bool {
    false
}

#[cfg(windows)]
unsafe extern "system" fn maximize_subclass_proc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows_sys::Win32::Foundation::WPARAM,
    lparam: windows_sys::Win32::Foundation::LPARAM,
) -> windows_sys::Win32::Foundation::LRESULT {
    use std::sync::atomic::Ordering;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, DefWindowProcW, GetSystemMetrics, GetWindowRect, PostMessageW, SM_CXEDGE,
        SM_CXSIZE, SM_CYCAPTION, SM_CYSIZEFRAME, WM_DRAWITEM, WM_INITMENUPOPUP, WM_MEASUREITEM,
        WM_MENUCHAR, WM_MENUSELECT, WM_NCLBUTTONDBLCLK, WM_NULL, WM_SYSCOMMAND, WNDPROC,
    };

    // While a shell context menu is tracked, its owner-draw/submenu
    // messages must reach the hosting `IContextMenu` object.
    if matches!(
        msg,
        WM_DRAWITEM | WM_MEASUREITEM | WM_INITMENUPOPUP | WM_MENUCHAR | WM_MENUSELECT
    ) && let Some(result) = crate::context_menu::forward_menu_message(msg, wparam, lparam)
    {
        return result as windows_sys::Win32::Foundation::LRESULT;
    }

    if msg == WM_NCLBUTTONDBLCLK {
        let point = (
            (lparam & 0xFFFF) as i16 as i32,
            ((lparam >> 16) & 0xFFFF) as i16 as i32,
        );
        let mut rect = windows_sys::Win32::Foundation::RECT::default();
        // SAFETY: `rect` is a valid out-pointer for the call.
        let rect_ok = unsafe { GetWindowRect(hwnd, &mut rect) } != 0;
        let caption_h = unsafe { GetSystemMetrics(SM_CYCAPTION) }
            .saturating_add(unsafe { GetSystemMetrics(SM_CYSIZEFRAME) });
        let buttons_w = unsafe { GetSystemMetrics(SM_CXSIZE) }
            .saturating_add(unsafe { GetSystemMetrics(SM_CXEDGE) })
            .saturating_mul(3);
        if rect_ok
            && is_caption_dblclick(
                point,
                (rect.left, rect.top, rect.right, rect.bottom),
                caption_h,
                buttons_w,
            )
        {
            PENDING_FULLSCREEN.store(true, Ordering::SeqCst);
            // SAFETY: PostMessageW with a null message is a benign wakeup post.
            let _ = unsafe { PostMessageW(hwnd, WM_NULL, 0, 0) };
            return 0;
        }
    }
    if msg == WM_SYSCOMMAND && is_sc_maximize(wparam) {
        PENDING_FULLSCREEN.store(true, Ordering::SeqCst);
        // Wake the winit loop so `about_to_wait` runs the switch promptly.
        // SAFETY: PostMessageW with a null message is a benign wakeup post.
        let _ = unsafe { PostMessageW(hwnd, WM_NULL, 0, 0) };
        return 0;
    }
    let prev = PREV_WNDPROC.with(|prev_cell| prev_cell.get());
    // SAFETY: `prev` is the wndproc that was installed before ours
    // (captured at install time on this thread), or 0 if installation
    // captured none, in which case DefWindowProcW handles the message.
    unsafe {
        if prev == 0 {
            DefWindowProcW(hwnd, msg, wparam, lparam)
        } else {
            CallWindowProcW(
                std::mem::transmute::<isize, WNDPROC>(prev),
                hwnd,
                msg,
                wparam,
                lparam,
            )
        }
    }
}

impl App {
    pub(super) fn handle_key(&mut self, event_loop: &ActiveEventLoop, code: KeyCode, repeat: bool) {
        if self.pending_delete.is_some() {
            if !repeat {
                match code {
                    KeyCode::Enter | KeyCode::KeyY => self.confirm_delete(),
                    KeyCode::Escape | KeyCode::KeyN => self.pending_delete = None,
                    _ => {}
                }
            }
            self.record_activity();
            if let Some(window) = &self.window {
                window.request_redraw();
            }
            return;
        }

        // Map mode owns the keyboard: photo shortcuts are inert here (the
        // egui map widget handles pan/zoom keys itself).
        if self.view_mode == ViewMode::Map {
            // Arrow keys cycle the hover stack (repeat allowed: holding
            // the key keeps cycling).
            match code {
                KeyCode::ArrowLeft => {
                    if let Some(state) = &mut self.map_state {
                        state.cycle_hover(-1);
                    }
                }
                KeyCode::ArrowRight => {
                    if let Some(state) = &mut self.map_state {
                        state.cycle_hover(1);
                    }
                }
                _ => {}
            }
            if !repeat {
                match code {
                    KeyCode::KeyM => self.view_mode = ViewMode::Photo,
                    // Esc priority: box drag → context menu → pinned
                    // stack → exit Map mode.
                    KeyCode::Escape => {
                        let action = match &self.map_state {
                            Some(state) => crate::map::map_esc_action(
                                state.box_drag.is_some(),
                                state.context_menu_open,
                                state.pinned_stack.is_some(),
                            ),
                            None => crate::map::MapEscAction::ExitToPhoto,
                        };
                        match action {
                            crate::map::MapEscAction::CancelBoxDrag => {
                                if let Some(state) = &mut self.map_state {
                                    state.box_drag = None;
                                }
                            }
                            crate::map::MapEscAction::CloseContextMenu => {
                                if let Some(state) = &mut self.map_state {
                                    state.context_menu_open = false;
                                    state.context_menu_suppressed = true;
                                    state.context_menu_target = None;
                                }
                            }
                            crate::map::MapEscAction::DismissPinnedStack => {
                                if let Some(state) = &mut self.map_state {
                                    state.pinned_stack = None;
                                    state.pinned_drawer_rect = None;
                                }
                            }
                            crate::map::MapEscAction::ExitToPhoto => {
                                self.view_mode = ViewMode::Photo;
                            }
                        }
                    }
                    KeyCode::KeyQ => {
                        self.hide_window();
                        event_loop.exit();
                    }
                    KeyCode::F5 => self.restart_map_scan(),
                    _ => {}
                }
            }
            self.record_activity();
            if let Some(window) = &self.window {
                window.request_redraw();
            }
            return;
        }

        match code {
            KeyCode::Escape => {
                if !repeat {
                    if self.show_settings {
                        self.show_settings = false;
                    } else if self.show_info {
                        self.show_info = false;
                    } else if self.show_share {
                        self.show_share = false;
                    } else if self.slideshow.take().is_some() {
                        self.toast = Some(Toast {
                            text: "Slideshow stopped".to_string(),
                            until: Instant::now() + TOAST_DURATION,
                        });
                    } else {
                        self.hide_window();
                        event_loop.exit();
                    }
                }
            }
            KeyCode::KeyQ => {
                if !repeat {
                    self.hide_window();
                    event_loop.exit();
                }
            }
            KeyCode::ArrowLeft => {
                if self.modifiers.control_key() {
                    self.rotate_view(false);
                } else {
                    self.navigate_by(-1);
                }
            }
            KeyCode::ArrowRight => {
                if self.modifiers.control_key() {
                    self.rotate_view(true);
                } else {
                    self.navigate_by(1);
                }
            }
            KeyCode::Home => {
                if self.nav.first() {
                    self.on_current_changed();
                }
            }
            KeyCode::End => {
                if self.nav.last() {
                    self.on_current_changed();
                }
            }
            KeyCode::Space => {
                if !repeat {
                    self.toggle_slideshow();
                }
            }
            KeyCode::KeyS => {
                if !repeat {
                    if self.modifiers.control_key() {
                        self.save_rotation_current();
                    } else {
                        self.toggle_slideshow();
                    }
                }
            }
            KeyCode::Digit0 | KeyCode::Numpad0 => {
                if !repeat {
                    self.camera.reset_fit();
                }
            }
            KeyCode::Digit1 | KeyCode::Numpad1 => {
                if !repeat {
                    let anchor = self
                        .cursor_point()
                        .unwrap_or_else(|| self.viewport_center());
                    self.camera.toggle_actual_size(anchor);
                }
            }
            KeyCode::KeyR => {
                if !repeat {
                    self.rotate_view(true);
                }
            }
            KeyCode::KeyL => {
                if !repeat {
                    self.rotate_view(false);
                }
            }
            KeyCode::Delete => {
                if !repeat {
                    self.request_delete();
                }
            }
            KeyCode::KeyI => {
                if !repeat {
                    self.show_info = !self.show_info;
                    if self.show_info {
                        self.request_photo_info();
                    }
                }
            }
            KeyCode::KeyC => {
                if !repeat {
                    if self.modifiers.control_key() {
                        if self.modifiers.shift_key() {
                            self.copy_current_path();
                        } else {
                            self.copy_current_image();
                        }
                    } else {
                        self.show_share = !self.show_share;
                    }
                }
            }
            KeyCode::KeyE => {
                if !repeat && self.modifiers.control_key() {
                    self.reveal_current();
                }
            }
            KeyCode::Enter => {
                if !repeat && self.modifiers.control_key() {
                    self.open_current();
                }
            }
            KeyCode::KeyP => {
                if !repeat && self.modifiers.control_key() {
                    self.print_current();
                }
            }
            KeyCode::KeyH => {
                if !repeat {
                    self.show_help_until = Instant::now() + HELP_DURATION;
                }
            }
            KeyCode::F5 => {
                if !repeat {
                    self.rescan_folder();
                    self.failed_full.clear();
                    self.failed_thumb.clear();
                    self.failed_animation.clear();
                    self.no_animation.clear();
                    self.animation = None;
                    self.request_window();
                    self.request_animation_for_current();
                }
            }
            KeyCode::BracketLeft => {
                if !repeat {
                    self.adjust_slideshow(-2);
                }
            }
            KeyCode::BracketRight => {
                if !repeat {
                    self.adjust_slideshow(2);
                }
            }
            KeyCode::ArrowUp => self.zoom_in(),
            KeyCode::ArrowDown => self.zoom_out(),
            KeyCode::Equal | KeyCode::NumpadAdd => {
                let anchor = self
                    .cursor_point()
                    .unwrap_or_else(|| self.viewport_center());
                self.camera.zoom_at(anchor, 1.2);
            }
            KeyCode::Minus | KeyCode::NumpadSubtract => {
                let anchor = self
                    .cursor_point()
                    .unwrap_or_else(|| self.viewport_center());
                self.camera.zoom_at(anchor, 1.0 / 1.2);
            }
            KeyCode::KeyM if !repeat => self.toggle_map(),
            _ => {}
        }

        self.record_activity();
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn toggle_slideshow(&mut self) {
        if self.slideshow.take().is_some() {
            self.toast = Some(Toast {
                text: "Slideshow paused".to_string(),
                until: Instant::now() + TOAST_DURATION,
            });
        } else {
            self.slideshow = Some(Slideshow::new(self.slideshow_interval));
            self.toast = Some(Toast {
                text: format!(
                    "Slideshow every {} s — Space pauses, Esc stops",
                    self.slideshow_interval.as_secs()
                ),
                until: Instant::now() + TOAST_DURATION,
            });
        }
    }

    fn adjust_slideshow(&mut self, step_seconds: i64) {
        let previous = self.slideshow_interval;
        self.slideshow_interval = stepped_interval(self.slideshow_interval, step_seconds);
        if let Some(slideshow) = &mut self.slideshow {
            slideshow.set_interval(self.slideshow_interval, Instant::now());
        }
        if self.slideshow_interval != previous {
            self.preferences.slideshow_interval = self.slideshow_interval;
            let preferences = self.preferences.clone();
            self.spawn_job(move || {
                preferences.save();
                JobResult::PreferencesSaved
            });
        }
        self.toast = Some(Toast {
            text: format!(
                "Slideshow interval: {} s",
                self.slideshow_interval.as_secs()
            ),
            until: Instant::now() + TOAST_DURATION,
        });
    }

    fn request_delete(&mut self) {
        let Some(path) = self.nav.current_path().map(|path| path.to_path_buf()) else {
            return;
        };
        if self.preferences.confirm_delete {
            self.pending_delete = Some(path);
        } else {
            self.delete_path(path);
        }
    }

    fn confirm_delete(&mut self) {
        let Some(path) = self.pending_delete.take() else {
            return;
        };
        self.delete_path(path);
    }

    fn delete_path(&mut self, path: PathBuf) {
        if !self.deletes_in_flight.insert(path.clone()) {
            return; // already being recycled
        }
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let guard_path = path.clone();
        let spawned = self.spawn_job(move || {
            // Convert a panic inside the shell call into a Deleted
            // failure so finish_delete always runs and clears the
            // in-flight guard (a generic JobResult::Failed carries no
            // path and would leak it for the whole session).
            let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                delete::move_to_recycle_bin(&path)
            })) {
                Ok(result) => result,
                Err(payload) => Err(anyhow::anyhow!(
                    "recycle operation panicked: {}",
                    super::jobs_panic_message(payload)
                )),
            };
            JobResult::Deleted { result, path, name }
        });
        if !spawned {
            // The job never ran and will never report back: release the
            // guard so the user can retry instead of being silently
            // blocked from ever deleting this path again.
            self.deletes_in_flight.remove(&guard_path);
        }
    }

    pub(super) fn finish_delete(
        &mut self,
        path: PathBuf,
        name: String,
        result: anyhow::Result<()>,
    ) {
        self.deletes_in_flight.remove(&path);
        match result {
            Ok(()) => {
                self.photos.remove(&path);
                self.thumbs.remove(&path);
                self.failed_full.remove(&path);
                self.failed_thumb.remove(&path);
                self.failed_animation.remove(&path);
                self.no_animation.remove(&path);
                self.session_rotation.remove(&path);
                if self
                    .animation
                    .as_ref()
                    .is_some_and(|show| show.path() == path)
                {
                    self.animation = None;
                }

                // Remove by index, preserving the current photo's identity
                // when the user navigated away while the delete ran; only
                // a removed current photo advances the view (below).
                let current_removed = self
                    .nav
                    .index_of(&path)
                    .is_some_and(|index| self.nav.remove_at(index));

                self.toast = Some(Toast {
                    text: format!("Moved {name} to the Recycle Bin"),
                    until: Instant::now() + TOAST_DURATION,
                });
                log::info!("moved {} to the Recycle Bin", path.display());

                if self.nav.is_empty() {
                    self.quit_requested = true;
                } else if current_removed {
                    self.on_current_changed();
                }
            }
            Err(error) => {
                self.toast = Some(Toast {
                    text: truncate(&format!("Could not delete {name}: {error:#}"), 150),
                    until: Instant::now() + TOAST_DURATION,
                });
            }
        }
    }

    fn copy_current_image(&mut self) {
        let Some(path) = self.nav.current_path().map(Path::to_path_buf) else {
            return;
        };
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        if self.jobs_busy() {
            return;
        }
        self.spawn_job(move || JobResult::Copied {
            result: share::copy_image(&path),
            path,
            name,
        });
    }

    pub(super) fn finish_copy(&mut self, path: PathBuf, name: String, result: anyhow::Result<()>) {
        match result {
            Ok(()) => {
                self.toast = Some(Toast {
                    text: format!("Copied {name} to the clipboard"),
                    until: Instant::now() + TOAST_DURATION,
                });
                log::info!("copied {} to the clipboard", path.display());
            }
            Err(error) => {
                self.toast = Some(Toast {
                    text: truncate(&format!("Could not copy {name}: {error:#}"), 150),
                    until: Instant::now() + TOAST_DURATION,
                });
            }
        }
    }

    fn copy_current_path(&mut self) {
        let Some(path) = self.nav.current_path().map(Path::to_path_buf) else {
            return;
        };
        self.spawn_job(move || JobResult::ShellDone {
            ok_text: "Path copied to the clipboard".to_string(),
            err_text: "Could not copy the path".to_string(),
            result: share::copy_path(&path),
        });
    }

    fn open_current(&mut self) {
        let Some(path) = self.nav.current_path().map(Path::to_path_buf) else {
            return;
        };
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        self.spawn_job(move || JobResult::ShellDone {
            ok_text: format!("Opened {name} in its default application"),
            err_text: format!("Could not open {name}"),
            result: share::open_default(&path),
        });
    }

    fn open_gps_map(&mut self) {
        let Some(url) = self
            .photo_info
            .as_ref()
            .and_then(|info| info.gps_map_url.as_deref())
        else {
            return;
        };
        let url = url.to_string();
        self.spawn_job(move || JobResult::ShellDone {
            ok_text: "Opened the photo location in Google Maps".to_string(),
            err_text: "Could not open Google Maps".to_string(),
            result: share::open_url(&url),
        });
    }

    /// Open a map photo's location in Google Maps (context menu).
    pub(crate) fn open_map_gps(&mut self, lat: f64, lon: f64) {
        let url = format!("https://www.google.com/maps/search/?api=1&query={lat:.6},{lon:.6}");
        self.spawn_job(move || JobResult::ShellDone {
            ok_text: "Opened the photo location in Google Maps".to_string(),
            err_text: "Could not open Google Maps".to_string(),
            result: share::open_url(&url),
        });
    }

    /// Open the OpenStreetMap copyright page (attribution pill click).
    pub(crate) fn open_osm_copyright(&mut self) {
        self.spawn_job(move || JobResult::ShellDone {
            ok_text: "Opened the OpenStreetMap copyright page".to_string(),
            err_text: "Could not open the OpenStreetMap copyright page".to_string(),
            result: share::open_url("https://www.openstreetmap.org/copyright"),
        });
    }

    /// Copy a map photo's coordinates as `{lat:.6},{lon:.6}`.
    pub(crate) fn copy_map_coordinates(&mut self, lat: f64, lon: f64) {
        let text = format!("{lat:.6},{lon:.6}");
        self.spawn_job(move || JobResult::ShellDone {
            ok_text: "Copied coordinates".to_string(),
            err_text: "Could not copy coordinates".to_string(),
            result: share::copy_text(&text),
        });
    }

    /// Copy all box-selection paths (tree-wide, newline-joined).
    pub(crate) fn copy_map_selection(&mut self, paths: Vec<PathBuf>) {
        let count = paths.len();
        let text = paths
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        self.spawn_job(move || JobResult::ShellDone {
            ok_text: format!("Copied {count} paths"),
            err_text: "Could not copy paths".to_string(),
            result: share::copy_text(&text),
        });
    }

    fn print_current(&mut self) {
        let Some(path) = self.nav.current_path().map(Path::to_path_buf) else {
            return;
        };
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        self.spawn_job(move || JobResult::ShellDone {
            ok_text: format!("Opened the print dialog for {name}"),
            err_text: format!("Could not print {name}"),
            result: share::print(&path),
        });
    }

    fn reveal_current(&mut self) {
        let Some(path) = self.nav.current_path().map(Path::to_path_buf) else {
            return;
        };
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        self.spawn_job(move || JobResult::ShellDone {
            ok_text: format!("Showing {name} in Explorer"),
            err_text: format!("Could not show {name}"),
            result: share::reveal(&path),
        });
    }

    /// Manual update check (Settings About tab): one in flight at a time,
    /// result lands in `update_status` via `JobResult::UpdateChecked`.
    fn check_for_updates(&mut self) {
        if matches!(self.update_status, super::UpdateStatus::Checking) {
            return;
        }
        self.update_status = super::UpdateStatus::Checking;
        let spawned = self.spawn_job(|| JobResult::UpdateChecked {
            result: crate::update::check_latest(env!("CARGO_PKG_VERSION")),
        });
        if !spawned {
            // `spawn_job` already toasted the thread failure.
            self.update_status =
                super::UpdateStatus::Failed("could not start the update check".to_string());
        }
    }

    fn open_config_folder(&mut self) {
        let Some(path) = crate::preferences::config_path() else {
            self.show_toast("Could not open config folder: config path unavailable");
            return;
        };
        self.spawn_job(move || JobResult::ShellDone {
            ok_text: "Showing config.toml in Explorer".to_string(),
            err_text: "Could not open config folder".to_string(),
            // On a fresh install the config directory may not exist yet;
            // create it first, and let a failure toast as failure.
            result: (|| -> anyhow::Result<()> {
                if let Some(parent) = path
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                {
                    std::fs::create_dir_all(parent)?;
                }
                share::reveal(&path)
            })(),
        });
    }

    fn clear_gps_cache(&mut self) {
        // `Ok(true)` = a cache file was present and removed; `Ok(false)`
        // = there was nothing to clear.
        let result = match crate::map::cache::cache_file_path() {
            Some(path) if !path.exists() => Ok(false),
            Some(path) => match std::fs::remove_file(&path) {
                Ok(()) => Ok(true),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error),
            },
            None => Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "GPS cache path unavailable",
            )),
        };
        self.refresh_storage_info();
        match result {
            Ok(true) => self.show_toast("GPS cache cleared"),
            Ok(false) => self.show_toast("No GPS cache to clear"),
            Err(error) => self.show_toast(format!("Could not clear GPS cache: {error}")),
        }
    }

    fn clear_map_tiles(&mut self) {
        // The freed size comes from the pre-clear cached total.
        let freed_bytes = self
            .storage_info
            .map(|info| info.tiles_bytes)
            .unwrap_or_else(|| super::compute_storage_info().tiles_bytes);
        let result = match crate::map::tiles_dir() {
            Some(dir) => super::clear_dir_contents(&dir),
            None => Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "map tiles path unavailable",
            )),
        };
        self.refresh_storage_info();
        // The decoded-tile RAM cache would otherwise keep showing the
        // just-deleted tiles until restart.
        if let Some(state) = &mut self.map_state {
            state.invalidate_tiles();
        }
        match result {
            Ok(()) => self.show_toast(format!(
                "Map tiles cleared ({:.1} MB freed)",
                freed_bytes as f64 / (1024.0 * 1024.0)
            )),
            Err(error) => self.show_toast(format!("Could not clear map tiles: {error}")),
        }
    }

    /// Zoom in around the viewport centre, matching the HUD `+` button.
    fn zoom_in(&mut self) {
        self.camera.zoom_at(self.viewport_center(), 1.25);
    }

    /// Zoom out around the viewport centre, matching the HUD `-` button.
    fn zoom_out(&mut self) {
        self.camera.zoom_at(self.viewport_center(), 0.8);
    }

    /// Rotate the current photo for this session. `Ctrl+S` makes the
    /// rotation permanent by saving it into the file.
    fn rotate_view(&mut self, clockwise: bool) {
        let Some(path) = self.nav.current_path().map(Path::to_path_buf) else {
            return;
        };
        let turns = self.session_rotation.get(&path).copied().unwrap_or(0);
        let turns = super::stepped_quarter_turn(turns, clockwise);
        if turns == 0 {
            self.session_rotation.remove(&path);
        } else {
            self.session_rotation.insert(path, turns);
        }
        self.camera.rotate(if clockwise {
            std::f32::consts::FRAC_PI_2
        } else {
            -std::f32::consts::FRAC_PI_2
        });
        self.request_window();
    }

    /// Save the current photo's session rotation into its file
    /// (`Ctrl+S`): JPEGs get a lossless EXIF orientation rewrite, other
    /// stills are re-encoded rotated. Runs on a worker thread.
    fn save_rotation_current(&mut self) {
        let Some(path) = self.nav.current_path().map(Path::to_path_buf) else {
            return;
        };
        let turns = self.session_rotation.get(&path).copied().unwrap_or(0);
        if turns == 0 {
            self.toast = Some(Toast {
                text: "Photo is not rotated — nothing to save".to_string(),
                until: Instant::now() + TOAST_DURATION,
            });
            return;
        }
        if !self.rotation_saves_in_flight.insert(path.clone()) {
            self.toast = Some(Toast {
                text: "Saving rotation…".to_string(),
                until: Instant::now() + TOAST_DURATION,
            });
            return;
        }
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let guard_path = path.clone();
        let spawned = self.spawn_job(move || {
            // Convert a panic inside the save into a RotationSaved
            // failure so finish_rotation_saved always runs and clears
            // the in-flight guard (same pattern as delete_path).
            let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                crate::save_rotation::save_rotation(&path, turns)
            })) {
                Ok(result) => result,
                Err(payload) => Err(anyhow::anyhow!(
                    "saving the rotation panicked: {}",
                    super::jobs_panic_message(payload)
                )),
            };
            JobResult::RotationSaved { result, path, name }
        });
        if !spawned {
            self.rotation_saves_in_flight.remove(&guard_path);
        }
    }

    pub(super) fn finish_rotation_saved(
        &mut self,
        path: PathBuf,
        name: String,
        result: anyhow::Result<()>,
    ) {
        self.rotation_saves_in_flight.remove(&path);
        match result {
            Ok(()) => {
                // The file now displays rotated on its own: drop the
                // session turn and every cache entry derived from the
                // old bytes, then reload if it is still on screen.
                self.session_rotation.remove(&path);
                self.photos.remove(&path);
                self.thumbs.remove(&path);
                self.failed_full.remove(&path);
                self.failed_thumb.remove(&path);
                self.failed_animation.remove(&path);
                self.no_animation.remove(&path);
                if self
                    .animation
                    .as_ref()
                    .is_some_and(|show| show.path() == path)
                {
                    self.animation = None;
                }
                log::info!("saved rotation to {}", path.display());
                self.toast = Some(Toast {
                    text: format!("Saved rotation to {name}"),
                    until: Instant::now() + TOAST_DURATION,
                });
                if self.nav.current_path() == Some(path.as_path()) {
                    self.on_current_changed();
                }
            }
            Err(error) => {
                // Keep the session rotation so the user can retry.
                self.toast = Some(Toast {
                    text: truncate(&format!("Could not save rotation: {error:#}"), 150),
                    until: Instant::now() + TOAST_DURATION,
                });
            }
        }
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    pub(super) fn apply_action(&mut self, action: UiAction) {
        // While the delete confirmation is open, only its own actions (and
        // closing the viewer) may proceed. Navigating away behind it would
        // leave `pending_delete` pointing at a photo no longer on screen,
        // and Enter would then delete that unseen photo.
        if self.pending_delete.is_some()
            && !matches!(
                action,
                UiAction::ConfirmDelete | UiAction::CancelDelete | UiAction::Close
            )
        {
            return;
        }
        match action {
            UiAction::Navigate(index) => self.navigate_to(index),
            UiAction::Previous => self.navigate_by(-1),
            UiAction::Next => self.navigate_by(1),
            UiAction::Fit => self.camera.reset_fit(),
            UiAction::ActualSize => self.camera.toggle_actual_size(self.viewport_center()),
            UiAction::RotateView(clockwise) => self.rotate_view(clockwise),
            UiAction::Delete => self.request_delete(),
            UiAction::ConfirmDelete => self.confirm_delete(),
            UiAction::CancelDelete => self.pending_delete = None,
            UiAction::ToggleInfo => {
                self.show_info = !self.show_info;
                if self.show_info {
                    self.request_photo_info();
                }
            }
            UiAction::ToggleShare => self.show_share = !self.show_share,
            UiAction::CopyImage => self.copy_current_image(),
            UiAction::CopyPath => self.copy_current_path(),
            UiAction::OpenDefault => self.open_current(),
            UiAction::OpenGpsMap => self.open_gps_map(),
            UiAction::Reveal => self.reveal_current(),
            UiAction::Print => self.print_current(),
            UiAction::ZoomIn => self.zoom_in(),
            UiAction::ZoomOut => self.zoom_out(),
            UiAction::SetZoom(scale) => self
                .camera
                .set_target_scale_at(scale, self.viewport_center()),
            UiAction::ToggleSlideshow => self.toggle_slideshow(),
            UiAction::ToggleSlideshowPanel => {
                self.show_slideshow_panel = !self.show_slideshow_panel;
            }
            UiAction::SlideshowSlower => self.adjust_slideshow(-2),
            UiAction::SlideshowFaster => self.adjust_slideshow(2),
            UiAction::ToggleMap => self.toggle_map(),
            UiAction::ClearMapFilter => {
                self.map_scope = None;
                self.show_toast("Map filter cleared");
            }
            UiAction::Close => self.quit_requested = true,
            UiAction::MinimizeWindow => {
                if let Some(window) = &self.window {
                    window.set_minimized(true);
                }
            }
            UiAction::MaximizeWindow => self.switch_to_fullscreen(),
            UiAction::ToggleSettings => {
                self.show_settings = !self.show_settings;
                if self.show_settings {
                    self.show_info = false;
                    self.show_share = false;
                    self.show_slideshow_panel = false;
                    self.refresh_storage_info();
                }
            }
            UiAction::OpenConfigFolder => self.open_config_folder(),
            UiAction::ClearGpsCache => self.clear_gps_cache(),
            UiAction::ClearMapTiles => self.clear_map_tiles(),
            UiAction::CheckForUpdates => self.check_for_updates(),
            UiAction::OpenLatestRelease => {
                if let super::UpdateStatus::Available { url, .. } = &self.update_status {
                    let url = url.clone();
                    self.egui_ctx.open_url(egui::OpenUrl::new_tab(url));
                }
            }
            UiAction::ResetPreferences => {
                self.preferences = crate::preferences::Preferences::default();
                self.slideshow_interval = self.preferences.slideshow_interval;
                self.hud_fade = Duration::from_secs(u64::from(self.preferences.hud_fade_secs));
                if let Some(show) = &mut self.slideshow {
                    show.set_interval(self.slideshow_interval, Instant::now());
                }
                if let Some(renderer) = self.renderer.as_mut() {
                    renderer.set_backdrop_alpha(self.preferences.scrim_opacity);
                }
                self.apply_windowed_backdrop();
                if let Some(state) = &mut self.map_state {
                    state.include_subfolders = self.preferences.map_include_subfolders;
                }
                self.save_preferences_async();
                self.show_toast("Preferences reset to defaults");
            }
            UiAction::SetWindowedBackdrop(backdrop) => {
                self.preferences.windowed_backdrop = backdrop;
                self.apply_windowed_backdrop();
                self.save_preferences_async();
            }
        }

        self.record_activity();
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }
}

impl App {
    /// Path the photo context menu would target right now, if eligible.
    fn secondary_menu_target(&self, consumed: bool) -> Option<PathBuf> {
        let point = self.cursor_point()?;
        photo_context_menu_eligible(
            consumed,
            self.view_mode,
            self.nav.current_path().is_some(),
            self.camera.has_image(),
            self.camera.contains_screen_point(point),
            self.pending_delete.is_some(),
        )
        .then(|| self.nav.current_path().map(Path::to_path_buf))?
    }

    /// Right-button press: only arm the menu. Eligibility is judged here,
    /// while egui's consumed flag still reflects the press, but the menu
    /// itself opens on release — tracking a popup on button-down would
    /// be cancelled by the following button-up (Windows sends its
    /// `WM_CONTEXTMENU` on release for the same reason).
    pub(super) fn handle_secondary_press(&mut self, consumed: bool) {
        self.secondary_armed = self.secondary_menu_target(consumed).is_some();
    }

    /// Right-button release: show the armed menu (rechecking that the
    /// pointer is still over the photo). Deliberately separate from
    /// `handle_primary_press` — a right-click must never start a pan or
    /// drop fullscreen into windowed mode. `TrackPopupMenuEx` blocks in
    /// its own modal loop, so the slideshow cannot advance behind the
    /// menu; deferring additionally keeps it from firing immediately on
    /// return.
    pub(super) fn handle_secondary_release(&mut self) {
        if !std::mem::take(&mut self.secondary_armed) {
            return;
        }
        let Some(path) = self.secondary_menu_target(false) else {
            return;
        };

        self.last_click = None;
        self.dragging = false;
        self.drag_last = None;
        self.record_activity();
        if let Some(show) = &mut self.slideshow {
            show.defer(Instant::now());
        }

        #[cfg(windows)]
        let hwnd = self.window.as_ref().map_or(0, |window| window_hwnd(window));
        #[cfg(not(windows))]
        let hwnd = 0isize;
        if let Err(error) = crate::context_menu::show_file_context_menu(hwnd, &path) {
            log::warn!(
                "could not open the file context menu for {}: {error:#}",
                path.display()
            );
            self.show_toast(format!("Could not open the file menu: {error:#}"));
        }
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    pub(super) fn handle_primary_press(&mut self, _event_loop: &ActiveEventLoop) {
        let Some(position) = self.cursor else {
            return;
        };
        let point = Vec2::new(position.x as f32, position.y as f32);
        let now = Instant::now();

        // Borderless windows have no native resize border, so start the OS
        // resize loop ourselves when the press lands on an edge.
        if let Some(direction) = self.resize_direction(point) {
            self.last_click = None;
            self.resize_cursor = None;
            if let Some(window) = &self.window
                && let Err(error) = window.drag_resize_window(direction)
            {
                log::warn!("could not start a window resize: {error}");
            }
            return;
        }

        // In Map mode the egui map widget owns presses (resize edges above
        // still work); photo pan/double-click/fullscreen-click must not fire.
        if self.view_mode == ViewMode::Map {
            return;
        }

        // Custom caption (windowed only): dragging the transparent title
        // band moves the window; double-clicking it goes fullscreen like
        // a native title bar. The caption buttons at the right are egui
        // widgets whose presses are consumed before reaching here.
        let in_title_band = self.window.as_ref().is_some_and(|window| {
            if window.fullscreen().is_some() {
                return false;
            }
            let scale = window.scale_factor() as f32;
            let buttons_width = 3.0 * super::CAPTION_BUTTON_WIDTH * scale;
            point.y < super::TITLE_BAR_HEIGHT * scale
                && point.x < window.inner_size().width as f32 - buttons_width
        });
        if in_title_band {
            let double_click = self.last_click.is_some_and(|(last_time, last_position)| {
                now.duration_since(last_time) < Duration::from_millis(380)
                    && (last_position.x - position.x).abs() < 6.0
                    && (last_position.y - position.y).abs() < 6.0
            });
            self.last_click = Some((now, position));
            if double_click {
                self.last_click = None;
                self.switch_to_fullscreen();
            } else if let Some(window) = &self.window
                && let Err(error) = window.drag_window()
            {
                log::warn!("could not start a window drag: {error}");
            }
            return;
        }

        if self.camera.has_image() && !self.camera.contains_screen_point(point) {
            // In fullscreen, clicking the transparent area drops into a
            // borderless window sized around the photo. Once windowed, the
            // same click is intentionally inert.
            self.last_click = None;
            self.switch_to_windowed();
            return;
        }

        let double_click = self.last_click.is_some_and(|(last_time, last_position)| {
            now.duration_since(last_time) < Duration::from_millis(380)
                && (last_position.x - position.x).abs() < 6.0
                && (last_position.y - position.y).abs() < 6.0
        });
        self.last_click = Some((now, position));

        if double_click {
            // Consume the click pair so a third rapid click starts a fresh
            // chain instead of re-toggling actual size.
            self.last_click = None;
            if self.camera.has_image() {
                self.camera.toggle_actual_size(point);
                self.dragging = false;
                self.record_activity();
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            return;
        }

        if self.camera.has_image() {
            self.dragging = true;
            self.drag_last = Some(position);
            if let Some(window) = &self.window {
                window.set_cursor(CursorIcon::Grabbing);
            }
            self.record_activity();
        }
    }

    /// Which window edge, if any, the pointer is on.
    ///
    /// Fullscreen windows are not resizable this way, and the 10-pixel band
    /// keeps the HUD and filmstrip (inset by more than that) clickable.
    pub(super) fn resize_direction(&self, point: Vec2) -> Option<ResizeDirection> {
        let window = self.window.as_ref()?;
        if window.fullscreen().is_some() {
            return None;
        }
        let size = window.inner_size();
        edge_resize_direction(size.width as f32, size.height as f32, point)
    }

    /// Leave fullscreen and size a borderless, resizable window around the
    /// photo at its current on-screen size.
    pub(super) fn switch_to_windowed(&mut self) {
        let Some(window) = self.window.clone() else {
            return;
        };
        if window.fullscreen().is_none() {
            return;
        }
        // Hide across the transition: intermediate sizes would present
        // frames stretched between the old surface and the new window
        // rect. Shown again by `render` once the requested size lands
        // and a frame has presented at it (see `pending_show`).
        window.set_visible(false);

        let monitor = window
            .current_monitor()
            .or_else(|| window.primary_monitor());
        let half_size = self.camera.screen_half_size();
        let (width, height) = windowed_frame_size(
            Vec2::new(half_size.x * 2.0, half_size.y * 2.0),
            monitor.as_ref().map(|monitor| {
                let size = monitor.size();
                (size.width, size.height)
            }),
        );

        window.set_fullscreen(None);
        // Windowed mode keeps the borderless transparent frame; the
        // caption (title + min/max/close) is custom-drawn over the
        // backdrop so it blends seamlessly between modes. A native
        // decorated frame would also break compositing over the windows
        // below (flat redirection-surface margins), which is why the
        // window is created with no redirection bitmap.
        window.set_resizable(true);
        window.set_min_inner_size(Some(PhysicalSize::new(
            WINDOWED_MIN_WIDTH,
            WINDOWED_MIN_HEIGHT,
        )));
        if window
            .request_inner_size(PhysicalSize::new(width, height))
            .is_none()
        {
            log::warn!("window refused the requested size {width}x{height}");
        }

        let mut target_outer = None;
        if let Some(monitor) = monitor {
            let monitor_size = monitor.size();
            let monitor_position = monitor.position();
            let x = monitor_position.x + (monitor_size.width as i32 - width as i32) / 2;
            let y = monitor_position.y + (monitor_size.height as i32 - height as i32) / 2;
            window.set_outer_position(PhysicalPosition::new(x, y));
            target_outer = Some((x, y));
        }

        // Stay hidden until the requested inner size lands (or the
        // deadline passes) — showing now would expose intermediate-rect
        // frames stretched by DWM. `render`/`about_to_wait` show it.
        self.pending_show = Some(PendingShow {
            target_size: PhysicalSize::new(width, height),
            target_pos: target_outer,
            deadline: Instant::now() + Duration::from_millis(350),
            presented: false,
        });
        self.apply_windowed_backdrop();
        self.record_activity();
        window.request_redraw();
    }

    /// Present the window as borderless fullscreen. The native title bar's
    /// maximize button would otherwise just grow the window.
    pub(super) fn switch_to_fullscreen(&mut self) {
        let Some(window) = self.window.clone() else {
            return;
        };
        if window.fullscreen().is_some() {
            return;
        }
        // Hide across the transition: intermediate sizes would present
        // frames stretched between the old surface and the new window
        // rect (and leaving the decorated/maximized frame visible would
        // ghost its caption through the transparent fullscreen window).
        // Shown again by `render` once the fullscreen size lands and a
        // frame has presented at it (see `pending_show`).
        let visible = window.is_visible().unwrap_or(true);
        window.set_visible(false);
        // Drop the maximize first: winit saves the old placement when entering
        // fullscreen, and that placement has to describe the normal window so
        // leaving fullscreen restores it instead of a still-maximized one.
        window.set_maximized(false);
        let pending = window
            .current_monitor()
            .or_else(|| window.primary_monitor())
            .map(|monitor| {
                let pos = monitor.position();
                PendingShow {
                    target_size: monitor.size(),
                    target_pos: Some((pos.x, pos.y)),
                    deadline: Instant::now() + Duration::from_millis(350),
                    presented: false,
                }
            });
        window.set_fullscreen(Some(Fullscreen::Borderless(None)));
        if visible {
            window.focus_window();
        }
        self.pending_show = if visible { pending } else { None };
        self.apply_windowed_backdrop();
        self.record_activity();
        window.request_redraw();
    }
}

/// Map a pointer position to a window resize edge.
fn edge_resize_direction(width: f32, height: f32, point: Vec2) -> Option<ResizeDirection> {
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    const EDGE: f32 = 10.0;
    let left = point.x <= EDGE;
    let right = point.x >= width - EDGE;
    let top = point.y <= EDGE;
    let bottom = point.y >= height - EDGE;
    Some(match (left, right, top, bottom) {
        (true, _, true, _) => ResizeDirection::NorthWest,
        (_, true, true, _) => ResizeDirection::NorthEast,
        (true, _, _, true) => ResizeDirection::SouthWest,
        (_, true, _, true) => ResizeDirection::SouthEast,
        (true, _, _, _) => ResizeDirection::West,
        (_, true, _, _) => ResizeDirection::East,
        (_, _, true, _) => ResizeDirection::North,
        (_, _, _, true) => ResizeDirection::South,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        edge_resize_direction, launch_windowed_size, photo_context_menu_eligible,
        windowed_frame_size,
    };
    #[cfg(windows)]
    use super::{is_caption_dblclick, is_sc_maximize};
    use crate::app::ViewMode;
    use crate::viewer::camera::Vec2;
    use winit::window::ResizeDirection;

    #[test]
    fn windowed_frame_fits_the_photo_with_hud_minimums() {
        // A photo already under the 90% cap keeps its fitted size.
        assert_eq!(
            windowed_frame_size(Vec2::new(1690.0, 864.0), Some((1920, 1080))),
            (1690, 864)
        );
        // A tiny photo grows to the HUD minimum width.
        assert_eq!(
            windowed_frame_size(Vec2::new(100.0, 100.0), Some((1920, 1080))),
            (480, 480)
        );
        // A large photo is capped at 90% of the monitor.
        assert_eq!(
            windowed_frame_size(Vec2::new(8000.0, 6000.0), Some((1920, 1080))),
            (1296, 972)
        );
        // On a small monitor the minimums never exceed the cap.
        assert_eq!(
            windowed_frame_size(Vec2::new(100.0, 100.0), Some((500, 400))),
            (360, 360)
        );
        // Unknown monitor: no cap, still at least the minimums.
        assert_eq!(
            windowed_frame_size(Vec2::new(100.0, 100.0), None),
            (480, 480)
        );
    }

    #[test]
    fn launch_windowed_size_uses_header_dimensions_and_falls_back() {
        // No readable photo: the plain 1280x800 frame.
        assert_eq!(launch_windowed_size(None, (1920, 1080)), (1280, 800));
        // A real 2x2 PNG probes to the HUD minimum frame.
        let directory =
            std::env::temp_dir().join(format!("picasa-rs-launch-windowed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("tiny.png");
        image::RgbaImage::from_pixel(2, 2, image::Rgba([200, 0, 0, 255]))
            .save(&path)
            .unwrap();
        assert_eq!(launch_windowed_size(Some(&path), (1920, 1080)), (480, 480));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn caption_dblclick_detection_requires_the_caption_band() {
        let rect = (384, 108, 1554, 1019);
        // Caption band 39px at (384,108); buttons zone = last 150px.
        assert!(is_caption_dblclick((969, 124), rect, 39, 150));
        assert!(is_caption_dblclick((384, 108), rect, 39, 150));
        // Below the caption (client area) and on the buttons: no.
        assert!(!is_caption_dblclick((969, 200), rect, 39, 150));
        assert!(!is_caption_dblclick((1500, 124), rect, 39, 150));
        assert!(!is_caption_dblclick((300, 124), rect, 39, 150));
    }

    #[cfg(windows)]
    #[test]
    fn sc_maximize_detection_masks_the_low_bits() {
        assert!(is_sc_maximize(0xF030));
        // Low four bits carry flags; the command is in the high bits.
        assert!(is_sc_maximize(0xF031));
        assert!(!is_sc_maximize(0xF020)); // SC_MINIMIZE
        assert!(!is_sc_maximize(0xF060)); // SC_CLOSE
        assert!(!is_sc_maximize(0));
    }

    const WIDTH: f32 = 800.0;
    const HEIGHT: f32 = 600.0;

    fn direction(x: f32, y: f32) -> Option<ResizeDirection> {
        edge_resize_direction(WIDTH, HEIGHT, Vec2::new(x, y))
    }

    #[test]
    fn the_centre_is_not_a_resize_edge() {
        assert_eq!(direction(400.0, 300.0), None);
        assert_eq!(direction(11.0, 11.0), None);
        assert_eq!(direction(789.0, 589.0), None);
    }

    #[test]
    fn corners_resize_in_both_axes() {
        assert_eq!(direction(0.0, 0.0), Some(ResizeDirection::NorthWest));
        assert_eq!(direction(WIDTH, 0.0), Some(ResizeDirection::NorthEast));
        assert_eq!(direction(0.0, HEIGHT), Some(ResizeDirection::SouthWest));
        assert_eq!(direction(WIDTH, HEIGHT), Some(ResizeDirection::SouthEast));
    }

    #[test]
    fn edges_resize_in_one_axis() {
        assert_eq!(direction(0.0, 300.0), Some(ResizeDirection::West));
        assert_eq!(direction(WIDTH, 300.0), Some(ResizeDirection::East));
        assert_eq!(direction(400.0, 0.0), Some(ResizeDirection::North));
        assert_eq!(direction(400.0, HEIGHT), Some(ResizeDirection::South));
    }

    #[test]
    fn the_band_is_ten_pixels_wide() {
        assert_eq!(direction(10.0, 300.0), Some(ResizeDirection::West));
        assert_eq!(direction(10.5, 300.0), None);
        assert_eq!(direction(790.0, 300.0), Some(ResizeDirection::East));
        assert_eq!(direction(789.5, 300.0), None);
    }

    #[test]
    fn zero_sized_windows_have_no_edges() {
        assert_eq!(edge_resize_direction(0.0, 600.0, Vec2::new(0.0, 0.0)), None);
        assert_eq!(edge_resize_direction(800.0, 0.0, Vec2::new(0.0, 0.0)), None);
    }

    #[test]
    fn photo_context_menu_requires_every_condition() {
        // (consumed, view_mode, has_path, has_image, inside, pending_delete)
        let eligible = |consumed, view_mode, has_path, has_image, inside, pending| {
            photo_context_menu_eligible(consumed, view_mode, has_path, has_image, inside, pending)
        };
        assert!(eligible(false, ViewMode::Photo, true, true, true, false));
        // egui consumed the press (HUD/filmstrip/dialog): no menu.
        assert!(!eligible(true, ViewMode::Photo, true, true, true, false));
        // Map mode keeps its own right-click behavior.
        assert!(!eligible(false, ViewMode::Map, true, true, true, false));
        // Nothing to show a menu for.
        assert!(!eligible(false, ViewMode::Photo, false, true, true, false));
        assert!(!eligible(false, ViewMode::Photo, true, false, true, false));
        // Backdrop / outside the oriented photo bounds.
        assert!(!eligible(false, ViewMode::Photo, true, true, false, false));
        // A pending delete confirmation owns the screen.
        assert!(!eligible(false, ViewMode::Photo, true, true, true, true));
    }
}
