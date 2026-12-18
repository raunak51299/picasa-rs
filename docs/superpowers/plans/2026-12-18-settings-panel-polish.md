# Settings Panel Polish Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [x]`) syntax for tracking.

**Goal:** Rename, regroup and realign the Settings panel so it scans cleanly, with no behavior or preference-key changes.

**Architecture:** Two tasks in `src/app/ui.rs` plus one enum rename in `src/app/mod.rs`. Task 1 moves controls between tabs and applies the final copy. Task 2 adds two small layout helpers (label-left setting row, dimmed section label) and applies them, plus the subtler close/reset chrome.

**Tech Stack:** Rust, egui 0.37, existing panel helpers (`small_button`, frame styling).

**Spec:** `docs/superpowers/specs/2026-12-18-settings-panel-polish-design.md`

## Global Constraints

- No preference keys, defaults or persistence changes.
- Exact copy: "Confirm before deleting", "Include subfolders in map scan", "Show filmstrip", "Start in windowed mode", "Applies on next launch", "Slideshow interval", "Scroll zoom speed", "Backdrop dimming", "Windowed backdrop:", "Overlay fade-out", "Filmstrip size", "Shortcuts", "Reset to defaults".
- Units live in value boxes: "4 s", "3 s", "1.00×", "75%", "100%".
- Panel stays 320–360 pt wide, anchored right-top; no new dependencies.
- Build quirk (PowerShell): prefix PATH with `C:\Users\LENOVO\AppData\Local\Temp\opencode\winlibs\mingw64\bin;` before cargo commands.
- Existing 241-test suite stays green.

## Review Focus

- **320 pt minimum width:** the longest slider label ("Slideshow interval") and values ("100%") must not clip or widen the panel.
- **Value-box editing:** typed edits must still parse with suffixes ("4 s"); the formatter/parser pair must round-trip.
- **Close affordances:** the × must be clickable at its painted size, show its tooltip, and Esc must still close the panel.
- **Panel height at 1080p:** extra spacing and section labels must not push the panel off-screen; Shortcuts keeps its scroll area.
- **Helper alignment:** "Applies on next launch" must start under the checkbox text, not under the box.

---

### Task 1: Copy, tabs and control placement

**Files:**
- Modify: `src/app/mod.rs:208-212` (`SettingsTab::Controls` → `Shortcuts`)
- Modify: `src/app/ui.rs:827-1011` (tab row, Preferences/Appearance bodies)
- Modify: `src/app/ui.rs:1566` (comment naming the tab)

**Interfaces:**
- Produces: `SettingsTab::Shortcuts` variant; Preferences/Appearance bodies in their final order. Task 2 restyles the same bodies.

- [x] **Step 1: Rename the tab variant**

In `src/app/mod.rs` rename `SettingsTab::Controls` to `SettingsTab::Shortcuts`; in `ui.rs` update the tab row entry to `(SettingsTab::Shortcuts, "Shortcuts")` and the match arm. Update the `controls_group` doc comment to say "Shortcuts tab".

- [x] **Step 2: Apply the final copy and move two controls**

Preferences (toggles first, then sliders):
- "Confirm before deleting" (was "Ask for confirmation before deleting")
- "Include subfolders in map scan" (was "Map scan includes subfolders")
- "Start in windowed mode" with helper "Applies on next launch" (no parentheses)
- "Slideshow interval" with `.suffix(" s")`
- "Scroll zoom speed" (was "Wheel zoom speed")

Appearance:
- Backdrop section: "Backdrop dimming", "Windowed backdrop:" (unchanged control)
- Overlay section: "Show filmstrip" (moved), "Overlay fade-out" with `.suffix(" s")` (moved, was "HUD fade-out (seconds)"), "Filmstrip size"

Move the handlers with their controls unchanged (same prefs, same save calls).

- [x] **Step 3: Format and run the suite**

Run: `cargo fmt` then `cargo test --locked`
Expected: `241 passed; 0 failed`.

- [x] **Step 4: Commit**

```bash
git add src/app/mod.rs src/app/ui.rs
git commit -m "feat(settings): rename and regroup panel controls"
```

---

### Task 2: Row layout, sections and chrome

**Files:**
- Modify: `src/app/ui.rs:800-830` (panel frame, header, close)
- Modify: `src/app/ui.rs:842-1011` (Preferences/Appearance bodies)
- Modify: `src/app/ui.rs:1261-1265` (reset row)

**Interfaces:**
- Consumes: final control order and copy from Task 1.
- Produces: `fn setting_row(ui: &mut egui::Ui, label: &str, control: impl FnOnce(&mut egui::Ui) -> egui::Response)`, `fn section_label(ui: &mut egui::Ui, label: &str)`, `fn checkbox_helper(ui: &mut egui::Ui, text: &str) -> egui::Response` and `fn ghost_button(ui: &mut egui::Ui, label: &str) -> egui::Response` in `ui.rs`.

- [x] **Step 1: Add the layout and chrome helpers**

`setting_row`: one horizontal row, label in a fixed-width left column (138 pt) at 12 pt, control filling the right side. Set `ui.spacing_mut().slider_width` inside the control so the track fills the remaining width minus the value box.

`section_label`: 10 pt, `Color32::from_gray(140)`, uppercase, with 10 pt of space above.

- [x] **Step 2: Apply layout and chrome**

- Wrap every slider in `setting_row`; keep toggles as `ui.checkbox`.
- Appearance gets `section_label("Backdrop")` and `section_label("Overlay")`; Preferences stays unlabeled blocks (toggles, then sliders).
- Panel frame inner margin 16 → 18; set `ui.spacing_mut().item_spacing.y = 9.0` inside the frame; keep 8 pt between blocks.
- Indent the Start-in-windowed helper to the checkbox text offset (`ui.spacing().icon_width + ui.spacing().icon_spacing`, 18 pt with defaults), keep gray 145 and 10 pt.
- Header: replace the text Close with a borderless painted × (22×22 hit area, 16 pt, gray 150, hover gray 235) with tooltip "Close settings (Esc)". Panel anchor `(-18, 48)` → `(-18, 56)`.
- Reset: right-aligned borderless 11 pt text, gray 150, below the divider, tooltip "Restore all settings to their defaults"; same `UiAction::ResetPreferences`.

- [x] **Step 3: Format, suite, clippy, release build**

Run: `cargo fmt`; `cargo test --locked` → `241 passed`; `cargo clippy --all-targets --locked -- -D warnings` → exit 0; `cargo build --release --locked` → exit 0.

- [x] **Step 4: Screenshot verification**

Launch the release binary, open Settings, capture Preferences, Appearance, Shortcuts and About at the default width. Check each Review Focus line: no clipping at 320 pt (resize or set min width temporarily if needed), typed "5 s" edit parses, × tooltip + Esc close, panel fits 1080p, helper aligns under "Start in windowed mode".

- [x] **Step 5: Commit**

```bash
git add src/app/ui.rs
git commit -m "feat(settings): label-left slider rows, sections and subtler chrome"
```
