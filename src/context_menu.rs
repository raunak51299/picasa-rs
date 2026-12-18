//! Native Windows shell context menu for a file ("Open with", Properties,
//! installed shell extensions), hosted from our own window.
//!
//! This shows the classic shell menu (Windows 11's "Show more options"
//! menu): the modern rounded menu requires a packaged app identity
//! (`IExplorerCommand`), which this unpackaged app cannot provide.

use std::path::Path;

/// Show the shell context menu for `path` anchored at the current cursor
/// position. `hwnd` is the viewer window handle (as `isize`). Blocks in the
/// native menu modal loop until the user picks an item or dismisses the
/// menu, then invokes the chosen shell verb. Errors are returned for the
/// caller to toast; this never panics.
#[cfg(windows)]
pub(crate) fn show_file_context_menu(hwnd: isize, path: &Path) -> anyhow::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    use anyhow::Context;
    use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, POINT, WPARAM};
    use windows::Win32::UI::Shell::{
        CMF_EXPLORE, CMF_NORMAL, CMINVOKECOMMANDINFO, IContextMenu, IContextMenu2, IContextMenu3,
        ILCreateFromPathW, IShellFolder, SHBindToParent,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreatePopupMenu, GetCursorPos, PostMessageW, SW_SHOWNORMAL, SetForegroundWindow,
        TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx, WM_NULL,
    };
    use windows::core::{Interface, PCSTR, PCWSTR};

    let hwnd = HWND(hwnd as *mut core::ffi::c_void);
    if hwnd.0.is_null() {
        anyhow::bail!("viewer window handle is unavailable");
    }

    // Fully-qualified PIDL for the file, freed when `pidl` drops.
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    let pidl = unsafe { ILCreateFromPathW(PCWSTR::from_raw(wide.as_ptr())) };
    if pidl.is_null() {
        anyhow::bail!("could not build a shell item for {}", path.display());
    }
    let pidl = Pidl(pidl);

    // SAFETY: `pidl.0` is a valid absolute PIDL owned by `pidl` for the
    // whole block. `child` receives the PIDL relative to the parent: per
    // the `SHBindToParent` docs it does NOT allocate a new PIDL (the
    // pointer addresses the tail of `pidl`), so it is used while `pidl`
    // lives and never freed.
    let (folder, child) = unsafe {
        let mut child: *mut windows::Win32::UI::Shell::Common::ITEMIDLIST = core::ptr::null_mut();
        let folder: IShellFolder = SHBindToParent(pidl.0, Some(&mut child))
            .context("could not bind to the parent folder")?;
        (folder, child)
    };
    if child.is_null() {
        anyhow::bail!("could not resolve {} in its folder", path.display());
    }

    // SAFETY: `child` is valid for the call (it addresses the tail of
    // `pidl`, which outlives this call); the returned `IContextMenu` owns
    // its own reference.
    let child_ptr: *const windows::Win32::UI::Shell::Common::ITEMIDLIST = child;
    let menu: IContextMenu = unsafe { folder.GetUIObjectOf(hwnd, &[child_ptr], None) }
        .context("could not get the file context menu")?;

    // Keep the richest forwarding interface for menu messages while the
    // modal loop runs; the subclass proc reads it (see
    // `forward_menu_message`).
    let active = if let Ok(menu3) = menu.cast::<IContextMenu3>() {
        Some(ActiveMenu::Menu3(menu3))
    } else if let Ok(menu2) = menu.cast::<IContextMenu2>() {
        Some(ActiveMenu::Menu2(menu2))
    } else {
        None
    };
    ACTIVE_MENU.with(|slot| *slot.borrow_mut() = active);

    let show = |menu: &IContextMenu| -> anyhow::Result<()> {
        let hmenu = unsafe { CreatePopupMenu() }.context("could not create the popup menu")?;
        let hmenu = PopupMenu(hmenu);

        // SAFETY: `hmenu` is a live popup menu; ids 1..=0x7FFF are reserved
        // for this menu's commands.
        let count =
            unsafe { menu.QueryContextMenu(hmenu.0, 0, 1, 0x7FFF, CMF_NORMAL | CMF_EXPLORE) };
        count
            .ok()
            .context("the shell could not build the context menu")?;

        let mut point = POINT::default();
        // SAFETY: `point` is a valid out-pointer.
        unsafe { GetCursorPos(&mut point) }.context("could not read the cursor position")?;

        // The classic hosting recipe: foreground the owner window before
        // tracking and post a null message afterwards, or the menu can
        // vanish immediately / linger.
        let _ = unsafe { SetForegroundWindow(hwnd) };
        // SAFETY: `hmenu` is a live popup menu owned by `hwnd`.
        let tracked = unsafe {
            TrackPopupMenuEx(
                hmenu.0,
                TPM_RETURNCMD.0 | TPM_RIGHTBUTTON.0,
                point.x,
                point.y,
                hwnd,
                None,
            )
        };
        let _ = unsafe { PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0)) };

        let cmd = tracked.0 as u32;
        if cmd == 0 {
            return Ok(());
        }
        let info = CMINVOKECOMMANDINFO {
            cbSize: core::mem::size_of::<CMINVOKECOMMANDINFO>() as u32,
            fMask: 0,
            hwnd,
            lpVerb: PCSTR::from_raw(((cmd - 1) as usize) as *const u8),
            lpParameters: PCSTR::null(),
            lpDirectory: PCSTR::null(),
            nShow: SW_SHOWNORMAL.0,
            dwHotKey: 0,
            hIcon: HANDLE::default(),
        };
        // SAFETY: `info.lpVerb` encodes `cmd - 1` as a resource id in the
        // low word, the form `InvokeCommand` expects for menu commands
        // from `QueryContextMenu` id range starting at 1.
        unsafe { menu.InvokeCommand(&info) }.context("the chosen menu action failed")?;
        Ok(())
    };

    let result = show(&menu);
    ACTIVE_MENU.with(|slot| *slot.borrow_mut() = None);
    result
}

#[cfg(not(windows))]
pub(crate) fn show_file_context_menu(_hwnd: isize, _path: &Path) -> anyhow::Result<()> {
    Ok(())
}

/// Forward a window/menu message to the active shell menu object, if any.
/// Shell extensions that owner-draw items or provide submenus expect
/// `WM_DRAWITEM`/`WM_MEASUREITEM`/`WM_INITMENUPOPUP`/`WM_MENUCHAR`/
/// `WM_MENUSELECT` to reach them. Returns the `LRESULT` to return from the
/// window proc when handled, or `None` to chain normally.
#[cfg(windows)]
pub(crate) fn forward_menu_message(msg: u32, wparam: usize, lparam: isize) -> Option<isize> {
    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};

    ACTIVE_MENU.with(|slot| {
        let slot = slot.borrow();
        match slot.as_ref()? {
            ActiveMenu::Menu3(menu3) => {
                let mut result = LRESULT(0);
                // SAFETY: `result` is a valid out-pointer; wparam/lparam
                // are the raw window-proc values for `msg`.
                let handled = unsafe {
                    menu3.HandleMenuMsg2(msg, WPARAM(wparam), LPARAM(lparam), Some(&mut result))
                };
                handled.is_ok().then_some(result.0)
            }
            ActiveMenu::Menu2(menu2) => {
                // SAFETY: wparam/lparam are the raw window-proc values.
                let handled = unsafe { menu2.HandleMenuMsg(msg, WPARAM(wparam), LPARAM(lparam)) };
                handled.ok().map(|()| 0)
            }
        }
    })
}

#[cfg(not(windows))]
pub(crate) fn forward_menu_message(_msg: u32, _wparam: usize, _lparam: isize) -> Option<isize> {
    None
}

#[cfg(windows)]
enum ActiveMenu {
    Menu3(windows::Win32::UI::Shell::IContextMenu3),
    Menu2(windows::Win32::UI::Shell::IContextMenu2),
}

#[cfg(windows)]
thread_local! {
    static ACTIVE_MENU: std::cell::RefCell<Option<ActiveMenu>> = const { std::cell::RefCell::new(None) };
}

/// Owned absolute PIDL; freed with `ILFree` on drop.
#[cfg(windows)]
struct Pidl(*mut windows::Win32::UI::Shell::Common::ITEMIDLIST);

#[cfg(windows)]
impl Drop for Pidl {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` came from `ILCreateFromPathW` and is freed
            // exactly once here. (The relative PIDL from `SHBindToParent`
            // is NOT owned and must never reach this guard.)
            unsafe { windows::Win32::UI::Shell::ILFree(Some(self.0)) };
        }
    }
}

/// Owned popup menu handle; destroyed on drop.
#[cfg(windows)]
struct PopupMenu(windows::Win32::UI::WindowsAndMessaging::HMENU);

#[cfg(windows)]
impl Drop for PopupMenu {
    fn drop(&mut self) {
        let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::DestroyMenu(self.0) };
    }
}
