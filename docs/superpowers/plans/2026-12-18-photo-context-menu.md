# Photo Right-Click Context Menu Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Right-clicking the displayed photo opens the native Windows shell context menu for that file; right-clicks elsewhere keep current behavior.

**Architecture:** A pure eligibility predicate in `src/app/input.rs` gates a separate right-button branch in `App::window_event`. On Windows, a new `src/context_menu.rs` hosts the classic shell `IContextMenu` (`windows` crate COM): PIDL → parent folder → `GetUIObjectOf` → `QueryContextMenu` → modal `TrackPopupMenuEx` → `InvokeCommand`. The existing window subclass forwards shell menu messages to the active menu object while it is open.

**Tech Stack:** Rust, `windows` 0.62 (features `Win32_System_Ole`, `Win32_UI_Shell`, `Win32_UI_Shell_Common`, `Win32_UI_WindowsAndMessaging`), existing winit/egui.

**Spec:** `docs/superpowers/specs/2026-12-18-photo-context-menu-design.md`

## Global Constraints

- Right-click over the photo only; backdrop/HUD/filmstrip/arrows/panels keep current behavior.
- Never route right-click through `handle_primary_press` (no pan, no fullscreen→windowed switch).
- No new dependencies; use the existing `windows` crate. Local commits only; do not push.
- Classic menu only (unpackaged app); state this in README/docs, not as a modern Win11 menu.

## Review Focus

- Right-click on dimmed backdrop in fullscreen: expect nothing (no windowed switch, no menu).
- Right-click on HUD/filmstrip/arrows/dialogs: expect egui-consumed, no menu.
- Right-click with no photo loaded / Map mode / pending delete: expect no menu.
- Shell extension owner-draw/submenu items: expect messages forwarded, not dropped.
- Menu open during slideshow: expect no advance behind the modal menu.

---

### Task 1: Eligibility policy + camera hit tests

**Files:**
- Modify: `src/app/input.rs` (pure `photo_context_menu_eligible` + unit tests in its `mod tests`)
- Modify: `src/viewer/camera.rs` (tests only: rotated/zoomed/panned `contains_screen_point`)

**Interfaces:**
- Produces: `pub(super) fn photo_context_menu_eligible(consumed: bool, view_mode: ViewMode, has_current_path: bool, has_image: bool, point_inside_photo: bool, pending_delete: bool) -> bool`

- [ ] **Step 1: Write failing tests** for the predicate matrix (all-true → true; each flag flipped → false) and camera hit tests (unrotated inside/outside, rotated 90°, panned).
- [ ] **Step 2: Run** `cargo test --locked photo_context_menu contains_screen_point` — expect compile failure (predicate missing).
- [ ] **Step 3: Implement** the predicate: `!consumed && view_mode == ViewMode::Photo && has_current_path && has_image && point_inside_photo && !pending_delete`.
- [ ] **Step 4: Run** the tests — expect PASS.

### Task 2: Windows shell menu hosting

**Files:**
- Create: `src/context_menu.rs`
- Modify: `src/main.rs` (`mod context_menu;`, `OleInitialize` before event loop, `OleUninitialize` after `run_app`)
- Modify: `Cargo.toml` (windows features; no version change)
- Modify: `src/app/input.rs` (subclass forwards menu messages; `handle_secondary_press`)

**Interfaces:**
- Consumes: `photo_context_menu_eligible` (Task 1), `App::{nav, camera, view_mode, pending_delete, cursor_point, show_toast, record_activity, window}`.
- Produces:
  - `pub(crate) fn show_file_context_menu(hwnd: isize, path: &Path) -> anyhow::Result<()>` (Windows; non-Windows stub returning `Ok(())`)
  - `pub(crate) fn forward_menu_message(msg: u32, wparam: usize, lparam: isize) -> Option<isize>` (Windows; `None` when no menu active)
  - `App::handle_secondary_press(&mut self, consumed: bool)`

- [ ] **Step 1: Add features** to the `windows` dependency in `Cargo.toml`.
- [ ] **Step 2: Implement `show_file_context_menu`**: `ILCreateFromPathW` (RAII `ILFree`) → `SHBindToParent::<IShellFolder>` → `GetUIObjectOf::<IContextMenu>` → QI `IContextMenu3` else `IContextMenu2` stored in thread-local active slot → `CreatePopupMenu` (RAII `DestroyMenu`) → `QueryContextMenu(menu, 0, 1, 0x7FFF, CMF_NORMAL | CMF_EXPLORE)` via `.ok()` → `GetCursorPos` → `SetForegroundWindow` → `TrackPopupMenuEx(HMENU, TPM_RETURNCMD.0 | TPM_RIGHTBUTTON.0, x, y, hwnd, None)` → `PostMessageW(hwnd, WM_NULL, 0, 0)` → if cmd `> 0`, `InvokeCommand` with `CMINVOKECOMMANDINFO { cbSize: size_of, fMask: 0, hwnd, lpVerb: PCSTR((cmd - 1) as *const u8), lpParameters: PCSTR::null(), lpDirectory: PCSTR::null(), nShow: SW_SHOWNORMAL.0, dwHotKey: 0, hIcon: HANDLE::default() }` → clear active slot. Errors propagate as `anyhow` with context; guards always run.
- [ ] **Step 3: Implement forwarding**: thread-local `ACTIVE_MENU: RefCell<Option<ActiveMenu>>` where `ActiveMenu::{Menu3(IContextMenu3), Menu2(IContextMenu2)}`; `forward_menu_message` calls `HandleMenuMsg2(msg, WPARAM(wparam), LPARAM(lparam), Some(&mut result))` (Menu3, returns `Some(result.0)` on Ok) or `HandleMenuMsg(...)` (Menu2, `Some(0)` on Ok); `None` on Err/no active menu.
- [ ] **Step 4: Wire subclass**: at top of `maximize_subclass_proc`, for `WM_DRAWITEM | WM_MEASUREITEM | WM_INITMENUPOPUP | WM_MENUCHAR | WM_MENUSELECT`, return `crate::context_menu::forward_menu_message(...)` mapped when `Some`.
- [ ] **Step 5: `handle_secondary_press`**: compute eligibility; on true: clear `last_click`/`dragging`/`drag_last`, `record_activity()`, defer slideshow (`show.defer(now)`), call `context_menu::show_file_context_menu(hwnd, path)` (raw HWND from `window.window_handle()` via winit Win32 handle), on Err `log::warn!` + toast `"Could not open the file menu: {error:#}"`, then request redraw. On false: no-op.
- [ ] **Step 6: OLE init** in `main::run`: `#[cfg(windows)] let ole_ok = unsafe { OleInitialize(None) }.is_ok();` before `run_app`, log warn on failure; after `run_app`, `#[cfg(windows)] if ole_ok { unsafe { OleUninitialize() } }`. (winit also initializes OLE on the UI thread; `S_FALSE` is success per `HRESULT::is_ok`.)
- [ ] **Step 7: Run** `cargo test --locked` — expect PASS.

### Task 3: Wire right-button input + README

**Files:**
- Modify: `src/app/mod.rs` (`WindowEvent::MouseInput` right-press branch)
- Modify: `README.md` (add row to the input tables)

**Interfaces:**
- Consumes: `App::handle_secondary_press(consumed)` (Task 2).

- [ ] **Step 1:** In `mod.rs`, extend the `MouseInput` match: `MouseButton::Right + Pressed` → `handle_secondary_press(response.consumed)` (arms only), `Right + Released` → `handle_secondary_release()` (shows, rechecking the point). Live-probe finding: tracking on button-down is cancelled by the button-up, hence arm/show split.
- [ ] **Step 2:** README: add "Right-click the photo | Windows file context menu for the photo" to the mouse/input table.
- [ ] **Step 3: Run** `cargo fmt --check && cargo test --locked && cargo clippy --all-targets --locked -- -D warnings` — expect all pass.

### Task 4: Live verification + commits

- [ ] **Step 1:** `cargo build --release --locked` (PATH prepend `C:\Users\LENOVO\AppData\Local\Temp\opencode\winlibs\mingw64\bin`).
- [ ] **Step 2:** Back up `%APPDATA%\picasa-rs\config.toml`, run GUI probe (`panel_probe.py`): right-click photo center → menu visible; backdrop right-click → no menu; Esc dismisses; run one action (Properties); confirm still fullscreen; slideshow does not advance while open. Restore config.
- [ ] **Step 3:** Commit locally in logical commits (policy+tests, menu hosting+wiring, docs). Do not push.
