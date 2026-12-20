//! Picasa-inspired quick photo viewer.
//!
//! A borderless, transparent, GPU-accelerated image viewer with cursor-anchored
//! zoom, smooth panning, EXIF-aware orientation, and instant arrow-key browsing.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// MSRV clippy (1.95, pinned for releases) flags the grouped
// key/mouse match arms in `app::input`/`app::mod` with
// `collapsible_match`; newer clippy accepts the grouping. Collapsing
// each into a match guard would scatter the per-key handling the
// grouping exists to keep together, so the lint is off crate-wide.
#![allow(clippy::collapsible_match)]

mod animation;
mod app;
mod context_menu;
mod delete;
mod info;
mod loader;
mod map;
mod preferences;
mod preview;
mod renderer;
mod rotate;
mod save_rotation;
mod share;
#[cfg(windows)]
mod single_instance;
mod update;
mod viewer;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use winit::event_loop::{ControlFlow, EventLoop};

use crate::app::UserEvent;

static PROCESS_START: OnceLock<Instant> = OnceLock::new();

/// Milliseconds since the process entered `main`, for startup diagnostics.
pub(crate) fn startup_ms() -> f64 {
    PROCESS_START
        .get()
        .map(|start| start.elapsed().as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

fn main() {
    if let Err(error) = run() {
        report_fatal_error(&error);
        std::process::exit(1);
    }
}

/// The release build has no console, so surface fatal errors in a dialog.
fn report_fatal_error(error: &anyhow::Error) {
    let message = format!("{error:#}");
    log::error!("{message}");
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW,
        };
        let text: Vec<u16> = message.encode_utf16().chain(Some(0)).collect();
        let title: Vec<u16> = "picasa-rs".encode_utf16().chain(Some(0)).collect();
        // SAFETY: both buffers are live, NUL-terminated UTF-16 strings.
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
            );
        }
    }
}

/// Make `println!` reach the parent console when started from a terminal.
/// Redirected handles are left alone.
#[cfg(all(windows, not(debug_assertions)))]
fn attach_parent_console() {
    use std::os::windows::io::IntoRawHandle;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
        SetStdHandle,
    };

    // SAFETY: plain Win32 console calls; opened handles are intentionally
    // leaked because they must stay valid for the life of the process.
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return;
        }
        for kind in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // GetStdHandle reports failure as INVALID_HANDLE_VALUE, not null.
            let handle = GetStdHandle(kind);
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                if let Ok(console) = std::fs::OpenOptions::new().write(true).open("CONOUT$") {
                    SetStdHandle(kind, console.into_raw_handle() as _);
                }
            }
        }
    }
}

fn run() -> Result<()> {
    PROCESS_START.set(Instant::now()).ok();
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("warn,picasa_rs=info"),
    )
    .format_timestamp_millis()
    .init();
    log::info!("startup[{:.1}ms]: main", startup_ms());

    // OsString throughout: `args()` would panic on a non-Unicode path.
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();

    if args.iter().any(|arg| {
        arg.to_str()
            .is_some_and(|arg| arg == "--help" || arg == "-h")
    }) {
        #[cfg(all(windows, not(debug_assertions)))]
        attach_parent_console();
        print_help();
        return Ok(());
    }

    let unknown: Vec<String> = args
        .iter()
        .filter(|arg| arg.to_string_lossy().starts_with('-'))
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    if !unknown.is_empty() {
        log::warn!("ignoring unknown argument(s): {}", unknown.join(" "));
    }

    #[cfg(windows)]
    let mut instance = single_instance::SingleInstance::acquire()
        .context("could not check for a running picasa-rs instance")?;
    #[cfg(windows)]
    if matches!(instance, single_instance::AcquireOutcome::HeldByOther) {
        let request = match args
            .iter()
            .find(|arg| !arg.to_string_lossy().starts_with('-'))
        {
            Some(path) => {
                let path = PathBuf::from(path.as_os_str());
                let path = std::path::absolute(&path)
                    .with_context(|| format!("invalid path: {}", path.display()))?;
                single_instance::Request::Open(path)
            }
            None => single_instance::Request::Focus,
        };
        match single_instance::forward(&request) {
            Ok(()) => {
                log::info!(
                    "startup[{:.1}ms]: handed the request to the running viewer",
                    startup_ms()
                );
                return Ok(());
            }
            Err(error) => {
                log::warn!("another viewer is running but did not accept the request: {error:#}");
                // The owner may have just exited (the mutex was observed
                // held a moment ago). Retry acquiring briefly instead of
                // opening a duplicate window beside a live instance; only
                // start our own viewer once we actually hold the mutex.
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    instance = single_instance::SingleInstance::acquire()
                        .context("could not check for a running picasa-rs instance")?;
                    if !matches!(instance, single_instance::AcquireOutcome::HeldByOther) {
                        break;
                    }
                    if Instant::now() >= deadline {
                        bail!("another picasa-rs instance is running but is not responding");
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }

    let initial = match resolve_initial_image(&args) {
        Ok(initial) => initial,
        // Bare launch (double-clicked exe, or run from an empty folder):
        // instead of the fatal "no images" error, let the user pick a
        // photo. Explicitly supplied bad paths still error below.
        Err(_error) if no_path_supplied(&args) => match pick_image_file() {
            Some(path) => InitialImage {
                path,
                listing: None,
            },
            None => {
                #[cfg(windows)]
                {
                    log::info!("no photo selected; exiting");
                    return Ok(());
                }
                #[cfg(not(windows))]
                return Err(_error);
            }
        },
        Err(error) => return Err(error),
    };

    let event_loop = EventLoop::<UserEvent>::with_user_event()
        .build()
        .context("failed to create the winit event loop")?;
    event_loop.set_control_flow(ControlFlow::Wait);
    log::info!("startup[{:.1}ms]: event loop created", startup_ms());

    let proxy = event_loop.create_proxy();
    #[cfg(windows)]
    if matches!(instance, single_instance::AcquireOutcome::Owner(_))
        && let Err(error) = single_instance::start_server(proxy.clone())
    {
        log::warn!("single-instance listener unavailable: {error:#}");
    }
    let mut app = app::App::new(initial.path, initial.listing, proxy)?;
    log::info!("startup[{:.1}ms]: app state ready", startup_ms());

    // OLE on the UI thread: the shell context menu's Cut/Copy/Print verbs
    // need it (plain COM init is not enough). winit also initializes OLE
    // for drag-and-drop; a second init just bumps the refcount (`S_FALSE`
    // is success), paired with the uninit after `run_app`.
    #[cfg(windows)]
    let ole_initialized = unsafe { windows::Win32::System::Ole::OleInitialize(None) }.is_ok();
    #[cfg(windows)]
    if !ole_initialized {
        log::warn!("OleInitialize failed; shell context menu actions may be limited");
    }

    event_loop
        .run_app(&mut app)
        .context("the window event loop terminated with an error")?;

    #[cfg(windows)]
    if ole_initialized {
        unsafe { windows::Win32::System::Ole::OleUninitialize() };
    }

    Ok(())
}

fn print_help() {
    println!(
        "\
picasa-rs — a fast, borderless photo viewer

USAGE:
    picasa-rs <IMAGE>
    picasa-rs <DIRECTORY>

If no path is supplied the first supported image in the current directory is used.
Launching picasa-rs while it is already running reuses that window.

CONTROLS:
    Left / Right        previous / next image
    Home / End          first / last image
    Scroll wheel        zoom around the cursor
    Up / Down           zoom in / out around the centre
    Drag                pan
    Drop a file/folder  open it and rebuild the folder listing
    Double click / 1    toggle fit and 1:1
    0                   reset view
    Space / S           start / pause slideshow
    [ / ]               shorten / lengthen slideshow interval
    Delete              move the current photo to the Recycle Bin
    I                   show or hide photo metadata
    C                   show or hide share actions
    Ctrl + C            copy the current view to the clipboard
    Ctrl + Shift + C    copy the file path
    Ctrl + E            show the file in Explorer
    Ctrl + Enter        open with the default application
    Ctrl + P            print with the registered print handler
    R / L               rotate the view clockwise / counter-clockwise (session only)
    Ctrl + S            save the rotation permanently to the file
    Ctrl + Left/Right   rotate the view clockwise / counter-clockwise
    H                   show help
    F5                  refresh the folder listing and retry failed images
    Esc                 stop slideshow, or close
    Q                   close

SUPPORTED FORMATS:
    JPEG, PNG, WebP, TIFF, BMP, GIF
    Animated GIF and WebP files play automatically.

PREFERENCES:
    %APPDATA%\\picasa-rs\\config.toml
    slideshow_interval_secs = 4    (2-30)
    scrim_opacity = 0.75           (0.0-1.0)
    confirm_delete = true
"
    );
}

/// The first photo to show, plus the folder listing it was picked from
/// when the launch argument was a directory (or absent). Carrying the
/// listing through means startup scans the folder exactly once instead
/// of listing it here and again inside `App::new`.
struct InitialImage {
    path: PathBuf,
    listing: Option<Vec<PathBuf>>,
}

fn initial_from_directory(directory: &Path) -> Result<InitialImage> {
    let listing = viewer::navigation::list_images(directory)?;
    let first = listing.first().cloned().with_context(|| {
        format!(
            "directory {} contains no supported images",
            directory.display()
        )
    })?;
    Ok(InitialImage {
        path: first,
        listing: Some(listing),
    })
}

/// Whether the launch supplied no path argument (bare double-click or
/// flags only) — the case where the file picker may replace a failed
/// current-directory fallback.
fn no_path_supplied(args: &[std::ffi::OsString]) -> bool {
    args.iter()
        .all(|arg| arg.to_string_lossy().starts_with('-'))
}

fn resolve_initial_image(args: &[std::ffi::OsString]) -> Result<InitialImage> {
    let candidate = args
        .iter()
        .find(|arg| !arg.to_string_lossy().starts_with('-'))
        .map(|arg| PathBuf::from(arg.as_os_str()));

    if let Some(candidate) = candidate {
        let path = std::path::absolute(&candidate)
            .with_context(|| format!("invalid path: {}", candidate.display()))?;

        if path.is_dir() {
            return initial_from_directory(&path).with_context(|| {
                format!("no supported images found in directory {}", path.display())
            });
        }

        if path.is_file() {
            return Ok(InitialImage {
                path,
                listing: None,
            });
        }

        bail!("file not found: {}", path.display());
    }

    let cwd = std::env::current_dir().context("could not read the current directory")?;
    initial_from_directory(&cwd)
        .context("no image supplied and no supported images found in the current directory")
}

/// Native open-file dialog used when the viewer is launched bare (e.g.
/// double-clicked) with no image in the current directory. Returns the
/// chosen supported image, or `None` when the user cancels (or picks
/// something unsupported via the all-files filter).
#[cfg(windows)]
fn pick_image_file() -> Option<PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    use windows::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_HIDEREADONLY, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST,
        OPENFILENAMEW,
    };
    use windows::core::{PCWSTR, PWSTR};

    let patterns: Vec<String> = loader::decoder::SUPPORTED_EXTENSIONS
        .iter()
        .map(|extension| format!("*.{extension}"))
        .collect();
    let patterns = patterns.join(";");
    // Double-null terminated filter: label\0patterns\0label\0patterns\0\0.
    let filter_text = format!("Image files ({patterns})\0{patterns}\0All files (*.*)\0*.*\0\0");
    let filter: Vec<u16> = filter_text.encode_utf16().collect();
    let title: Vec<u16> = "Open a photo\0".encode_utf16().collect();
    let initial_dir = std::env::var_os("USERPROFILE")
        .map(|profile| PathBuf::from(profile).join("Pictures"))
        .filter(|dir| dir.is_dir())
        .map(|dir| {
            dir.as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect::<Vec<u16>>()
        });

    let mut buffer = vec![0u16; 4096];
    let mut dialog = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        lpstrFilter: PCWSTR::from_raw(filter.as_ptr()),
        nFilterIndex: 1,
        lpstrFile: PWSTR::from_raw(buffer.as_mut_ptr()),
        nMaxFile: buffer.len() as u32,
        lpstrInitialDir: initial_dir
            .as_ref()
            .map_or(PCWSTR::null(), |dir| PCWSTR::from_raw(dir.as_ptr())),
        lpstrTitle: PCWSTR::from_raw(title.as_ptr()),
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR | OFN_HIDEREADONLY,
        ..Default::default()
    };
    // SAFETY: `dialog` is fully initialized above; the string buffers it
    // points at outlive the call, and `lpstrFile`/`nMaxFile` describe the
    // writable `buffer`.
    let chosen = unsafe { GetOpenFileNameW(&mut dialog) };
    if !chosen.as_bool() {
        return None;
    }
    let end = buffer.iter().position(|ch| *ch == 0)?;
    let path = PathBuf::from(std::ffi::OsString::from_wide(&buffer[..end]));
    (path.is_file() && loader::decoder::is_supported(&path)).then_some(path)
}

#[cfg(not(windows))]
fn pick_image_file() -> Option<PathBuf> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn temp_dir(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("picasa-rs-main-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn directory_launch_carries_the_listing_it_picked_from() {
        let dir = temp_dir("dir-launch");
        std::fs::write(dir.join("b.jpg"), b"x").unwrap();
        std::fs::write(dir.join("a.jpg"), b"x").unwrap();
        std::fs::write(dir.join("ignored.txt"), b"x").unwrap();

        let initial = resolve_initial_image(&[OsString::from(&dir)]).unwrap();
        assert_eq!(initial.path, dir.join("a.jpg"));
        let listing = initial
            .listing
            .expect("directory launch must carry its one listing");
        assert_eq!(listing.len(), 2);
        assert_eq!(listing[0], dir.join("a.jpg"));
        assert_eq!(listing[1], dir.join("b.jpg"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn file_launch_carries_no_listing() {
        let dir = temp_dir("file-launch");
        let file = dir.join("only.jpg");
        std::fs::write(&file, b"x").unwrap();

        let initial = resolve_initial_image(&[OsString::from(&file)]).unwrap();
        assert_eq!(initial.path, file);
        assert!(initial.listing.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bare_launch_has_no_path_supplied() {
        assert!(no_path_supplied(&[]));
        assert!(no_path_supplied(&[OsString::from("--help")]));
        assert!(!no_path_supplied(&[OsString::from("photo.jpg")]));
        assert!(!no_path_supplied(&[
            OsString::from("--watched"),
            OsString::from("photo.jpg")
        ]));
    }
}
