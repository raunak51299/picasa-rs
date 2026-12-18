# Photo right-click context menu — design

Approved 2026-12-18. Small change: user picked "Native Windows menu
over photo only" in conversation.

## Intent

Right-clicking the displayed photo should open the real Windows file context
menu for that image — Open with, Print, Properties, installed shell actions —
the same menu Explorer shows for that file. Right-clicks anywhere else keep
today's behavior.

## Scope

- Right-click **on the visible photo only** (inside the oriented image bounds,
  respecting rotation, zoom and pan) opens the shell menu for the current
  photo path.
- Right-clicks on the dimmed backdrop, HUD, filmstrip, edge arrows, close
  button, title bar, panels and dialogs do nothing new (the GPS-map dot menu
  is untouched).
- Left-click, drag, double-click, titlebar, fullscreen/windowed switching,
  keyboard and map right-click stay exactly as they are.

## Non-goals / anti-goals

- No custom in-app viewer menu; no new menu items of our own.
- Not the modern rounded Windows 11 menu. That requires a packaged identity
  (`IExplorerCommand`); for this unpackaged app the classic shell menu
  (Windows 11's "Show more options" menu) is what we can host. Stated plainly
  so it isn't a surprise.
- No new dependencies: use the existing `windows` crate (add features); no
  raw vtable work with `windows-sys`.
- Right-click must never drop fullscreen into windowed mode, start a pan, or
  open a menu for an empty slot or a background area.

## Approaches

1. **Classic `IContextMenu` hosted via `windows` crate COM (picked).** Build
   from the file's PIDL, ask the shell folder for the context-menu object,
   populate and track a popup menu, then invoke the chosen verb. Same menu
   shell extensions plug into; existing `windows` dependency, typed
   interfaces.
2. Raw `windows-sys` vtables. Rejected: hand-written vtable calls and GUIDs
   for the same result, more unsafe surface, no benefit.

## Design

- **Eligibility (pure, unit-tested).** Open the menu only when the right
  button is pressed while not consumed by egui, view mode is Photo, a current
  photo exists, camera has an image, the pointer is inside the photo bounds,
  and no delete confirmation is pending. The same check ignores Map mode and
  loading/blank states. egui's consumed flag already covers HUD, filmstrip,
  arrows, close button, title bar and dialogs.
- **Input path.** Handled in `App::window_event` as a separate right-button
  path; never routed through the left-button handler. Eligibility is armed
  on right-press (egui's consumed flag is reliable then) and the menu shows
  on right-release, rechecking the point — tracking on button-down would be
  cancelled by the button-up. It records activity, clears drag/double-click
  state, and otherwise leaves the camera and window mode untouched.
- **OLE/COM.** Call `OleInitialize` once on the UI thread at startup (needed
  for Cut/Copy/Print verbs to work), paired with `OleUninitialize` on exit;
  failure logs a warning and surfaces a toast when the menu is requested.
  The decoder thread's existing `CoInitializeEx(MULTITHREADED)` is
  per-thread and unaffected.
- **Menu flow (Windows).** `ILCreateFromPathW` → `SHBindToParent` →
  `IShellFolder::GetUIObjectOf` for `IContextMenu` (QI `IContextMenu3`, then
  `IContextMenu2`) → `CreatePopupMenu` → `QueryContextMenu(menu, 0, 1,
  0x7FFF, CMF_NORMAL | CMF_EXPLORE)` → `SetForegroundWindow` →
  `TrackPopupMenuEx(TPM_RETURNCMD | TPM_RIGHTBUTTON)` at the cursor →
  `PostMessageW(WM_NULL)` → `InvokeCommand` with `lpVerb =
  MAKEINTRESOURCEA(cmd - 1)` when a command was chosen. `HMENU` and PIDL are
  released by RAII guards.
- **Shell menu messages.** The existing window subclass procedure in
  `src/app/input.rs` forwards `WM_DRAWITEM`, `WM_MEASUREITEM`,
  `WM_INITMENUPOPUP`, `WM_MENUCHAR` and `WM_MENUSELECT` to the active
  `IContextMenu3::HandleMenuMsg2` (falling back to
  `IContextMenu2::HandleMenuMsg`) while a menu is open, returning its result
  when handled and chaining otherwise. This keeps owner-draw and submenu
  shell extensions working.
- **Blocking behavior.** `TrackPopupMenuEx` runs a modal Win32 loop on the UI
  thread, so the event loop naturally pauses while the menu is open.
  Slideshow advance therefore cannot fire mid-menu; on return the slideshow
  timer is deferred and a redraw requested.
- **Failure handling.** Any shell/COM failure logs the error and shows a
  toast; nothing panics. Non-Windows builds compile the same policy with a
  no-op menu action.
- **Docs.** Add the gesture to the README input table.

## Verification

- Unit tests for menu eligibility (photo/backdrop/map/loading/pending delete
  and rotation/zoom/pan hit geometry via existing camera tests).
- Live probe on Windows: right-click on an unrotated, zoomed/panned and
  rotated photo opens the menu; right-click on backdrop, HUD and filmstrip
  does not; one shell action runs (e.g. Properties or Show in folder); Esc
  dismisses; fullscreen stays fullscreen; slideshow does not advance while
  open. Restore `%APPDATA%\picasa-rs\config.toml` after probing.
- `cargo fmt --check`, `cargo test --locked`, `cargo clippy --all-targets
  --locked -- -D warnings`, release build; commit locally, no push.
