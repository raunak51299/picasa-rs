# Settings panel polish — design

Approved 2026-12-18. Source: user review of the Settings panel (naming and
layout), decisions settled in conversation.

## Intent

The panel works but reads unevenly: mixed checkbox/slider rows zig-zag, labels
mix verbs and nouns, units sit in labels, two visual controls live on
Preferences, the read-only Controls tab name is ambiguous, and the close/reset
affordances compete with the content. Goal: a panel that scans cleanly and
feels deliberate, with no behavior or preference-key changes.

## Goals

- Consistent naming: parallel verb checkboxes, units inside value boxes, no
  technical "HUD" in user-facing labels.
- Tabs split by behavior vs appearance; `Shortcuts` names the read-only tab.
- Aligned slider rows (label left, control + value right); toggles grouped.
- Subtler close/reset chrome and more breathing room.

## Non-goals

- No new preferences, changed defaults, or persistence changes.
- No changes to shortcut-list content, About content, or panel behavior
  (Esc still closes, Settings still toggles).
- No new dependencies.

## Anti-goals

- Panel must not clip on a 1080p screen.
- The × must stay clickable; Esc must keep working.

## Constraints

- egui 0.37; reuse existing helpers and frame styling.
- Panel width 320–360 pt, anchored right-top.

## Approaches

1. Renames only — cheapest, but leaves the zig-zag and cramped rhythm.
2. Semantic sections everywhere — over-fragments five controls in Preferences.
3. **Chosen:** blocks in Preferences (toggles, then sliders); semantic sections
   in Appearance (Backdrop, Overlay); label-left slider rows; subtler chrome.

## Design (as approved)

- **Preferences:** Confirm before deleting · Include subfolders in map scan ·
  Start in windowed mode (indented dimmed helper "Applies on next launch") ·
  Slideshow interval ("4 s") · Scroll zoom speed ("1.00×").
- **Appearance:** section **Backdrop** — Backdrop dimming ("75%"), Windowed
  backdrop segmented buttons; section **Overlay** — Show filmstrip, Overlay
  fade-out ("3 s"), Filmstrip size ("100%").
- **Controls → Shortcuts**, content unchanged.
- Slider rows: fixed label column left, slider + value right; time values use
  a " s" suffix; percent and × formatters stay.
- Section labels 10 pt dimmed; row spacing 6 → 9; inner margin 16 → 18.
- Close: borderless × (16 pt, dimmed, hover brightens, tooltip "Close settings
  (Esc)"); panel top margin 48 → 56.
- Reset to defaults: borderless ghost text, right-aligned, dimmed, below the
  divider.
- No preference keys or defaults change.

## Left to the builder

- Exact label-column width.
- Whether helpers under sliders align to the label or the left edge.
- Glyph choice within the system font (× vs ✕).
