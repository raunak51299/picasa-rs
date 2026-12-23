//! Map panel: walkers basemap, photo dots, hover highlight, click hand-off.
//! Everything renders inside the existing egui pass; screen↔geo conversion
//! goes through walkers' `Projector` so dots never drift from the tiles.

use std::path::PathBuf;

use walkers::{Map, lon_lat};

use crate::app::{App, UiAction};
use crate::map::spatial::{latlon_to_mercator, mercator_to_latlon};
use crate::map::{MapLayerMode, MapStatus, TimelineScopeKey};

/// Fixed hover-preview card size (logical px): the panel never
/// resizes with the hovered thumbnail's aspect ratio — images are
/// letterboxed (centered, never upscaled) inside the fixed image
/// area, and the hint row is reserved even for single-photo hovers
/// so the height doesn't jump either.
const HOVER_CARD_W: f32 = 280.0;
const HOVER_CARD_IMG_H: f32 = 200.0;

/// Hover-card width for a viewport: fixed `HOVER_CARD_W`, clamped
/// only so a tiny window can't push the card off-screen.
fn hover_card_width(viewport_w: f32) -> f32 {
    HOVER_CARD_W.clamp(160.0, (viewport_w - 20.0).max(160.0))
}

fn timeline_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    ui.add(
        egui::Button::new(egui::RichText::new(label).size(12.0))
            .fill(egui::Color32::from_white_alpha(14))
            .corner_radius(egui::CornerRadius::same(9))
            .min_size(egui::vec2(0.0, 24.0)),
    )
}

/// One segment of the top-bar layer-mode pill; the active segment is
/// filled brighter and set in strong white.
fn layer_mode_button(ui: &mut egui::Ui, label: &str, active: bool) -> egui::Response {
    let text = egui::RichText::new(label).size(12.0).color(if active {
        egui::Color32::WHITE
    } else {
        egui::Color32::from_gray(185)
    });
    let text = if active { text.strong() } else { text };
    ui.add(
        egui::Button::new(text)
            .fill(egui::Color32::from_white_alpha(if active {
                52
            } else {
                14
            }))
            .corner_radius(egui::CornerRadius::same(9))
            .min_size(egui::vec2(0.0, 24.0)),
    )
}

/// `color` with its alpha multiplied by `factor` (marker crossfade).
fn scaled_alpha(color: egui::Color32, factor: f32) -> egui::Color32 {
    let alpha = (color.a() as f32 * factor).round().clamp(0.0, 255.0) as u8;
    egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

/// Ring around a marker badge: a circle for round badges/dots, a
/// stadium outline (expanded by `expand`) for 3+ char pill badges.
fn badge_ring(
    painter: &egui::Painter,
    center: egui::Pos2,
    badge_size: egui::Vec2,
    expand: f32,
    stroke: egui::Stroke,
) {
    if badge_size.x > badge_size.y {
        let rect = egui::Rect::from_center_size(center, badge_size).expand(expand);
        painter.rect_stroke(rect, rect.height() / 2.0, stroke, egui::StrokeKind::Inside);
    } else {
        painter.circle_stroke(center, badge_size.x / 2.0 + expand, stroke);
    }
}

/// Red location pin marking the current photo's GPS point: a
/// teardrop whose tip sits exactly on the projected point, drawn
/// over the heatmap and markers so the photo being viewed is
/// unmistakable at any zoom (the blue current-bucket ring alone
/// disappears into the heat blob at entry zoom).
fn draw_current_photo_pin(painter: &egui::Painter, tip: egui::Pos2) {
    let red = egui::Color32::from_rgb(229, 37, 37);
    // Soft ground shadow under the tip.
    painter.add(egui::Shape::ellipse_filled(
        tip + egui::vec2(0.0, 1.5),
        egui::vec2(8.0, 2.8),
        egui::Color32::from_rgba_unmultiplied(0, 0, 0, 70),
    ));
    let head = tip + egui::vec2(0.0, -19.0);
    // Teardrop body tapering from the head's sides to the tip; the
    // base corners sit just inside the head circle so the union
    // reads as one smooth pin silhouette.
    painter.add(egui::Shape::convex_polygon(
        vec![
            head + egui::vec2(-9.0, 5.0),
            head + egui::vec2(9.0, 5.0),
            tip,
        ],
        red,
        egui::Stroke::NONE,
    ));
    painter.circle_filled(head, 11.0, red);
    painter.circle_stroke(
        head,
        11.0,
        egui::Stroke::new(
            1.25,
            egui::Color32::from_rgba_unmultiplied(120, 10, 10, 160),
        ),
    );
    // Gloss highlight + the white centre hole of a classic map pin.
    painter.circle_filled(
        head + egui::vec2(-4.5, -5.0),
        2.6,
        egui::Color32::from_rgba_unmultiplied(255, 255, 255, 70),
    );
    painter.circle_filled(head, 5.0, egui::Color32::WHITE);
}

/// `YYYY-MM-DD HH:MM` for hover-card timestamps (naive, as-if-UTC).
fn format_unix_datetime(timestamp: i64) -> String {
    let secs = timestamp.rem_euclid(86_400);
    format!(
        "{} {:02}:{:02}",
        crate::info::format_unix_date(timestamp),
        secs / 3_600,
        (secs % 3_600) / 60
    )
}

fn status_text(status: &MapStatus, geotagged: usize, current_has_geo: bool) -> String {
    match status {
        MapStatus::Idle => "Ready".to_string(),
        MapStatus::Scanning { done, total } => {
            format!("Scanning photos… {done} / {total}")
        }
        MapStatus::Ready { scanned, .. } => {
            let suffix = if current_has_geo {
                ""
            } else {
                " · current photo has no GPS"
            };
            format!("{geotagged} geotagged photos ({scanned} scanned){suffix}")
        }
        MapStatus::Failed(message) => format!("Scan failed: {message}"),
    }
}

impl App {
    /// Full-window Map-mode surface (called from `build_ui`).
    pub(crate) fn build_map_area(&mut self, ctx: &egui::Context) -> Vec<UiAction> {
        let viewport = ctx.viewport_rect();
        egui::Area::new(egui::Id::unique("map-root"))
            .fixed_pos(viewport.min)
            .order(egui::Order::Background)
            .show(ctx, |ui| {
                ui.set_width(viewport.width());
                ui.set_height(viewport.height());
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(18, 18, 22))
                    .show(ui, |ui| {
                        // Timeline panel first: it consumes wheel events
                        // over itself before the map widget sees them.
                        self.render_timeline_panel(ctx);
                        self.render_map(ui);
                    });
            });
        Vec::new()
    }

    /// Floating top-left timeline panel (gpspix-style): histogram over
    /// the axis window, wheel zooms the axis around the cursor, green
    /// handles on the axis select the date range, dragging the
    /// histogram background pans the axis window. While a map hover
    /// preview is shown, its photo's date is marked on the axis.
    fn render_timeline_panel(&mut self, ctx: &egui::Context) {
        if let Some(state) = &mut self.map_state {
            state.timeline_panel_rect = None;
        }
        let mut view_filtered: Option<Vec<PathBuf>> = None;
        // Range defaults + the "shown" count are resolved before the Area
        // closure (and memoized on the map state), so stationary frames
        // neither recount the library nor clone every filtered path just
        // to render a label. The filtered paths themselves are only
        // materialized if the user actually clicks "View filtered".
        let scope_count = {
            // Phase 1: listing identity (immutable borrow, released here).
            let nav_paths = self.nav_paths();
            let nav_identity = (
                self.nav_generation(),
                nav_paths.len(),
                nav_paths.as_ptr() as usize,
                nav_paths.first().cloned().unwrap_or_default(),
                nav_paths.last().cloned().unwrap_or_default(),
            );
            // Phase 2 (mutable state borrow): defaults, cache lookup, and
            // — only on a miss — the filtered paths as owned clones.
            let mut pending: Option<(TimelineScopeKey, Vec<PathBuf>)> = None;
            let mut resolved: Option<usize> = None;
            if let Some(state) = &mut self.map_state {
                let full = crate::map::timeline::full_range(&state.index);
                if full.1 <= full.0 {
                    resolved = Some(0);
                } else {
                    if state.time_range == (0, 0) {
                        state.time_range = full;
                    }
                    if state.timeline_view == (0, 0) {
                        state.timeline_view = full;
                    }
                    let key = TimelineScopeKey {
                        generation: state.photos_generation,
                        range: state.time_range,
                        nav_generation: nav_identity.0,
                        nav_len: nav_identity.1,
                        nav_ptr: nav_identity.2,
                        nav_first: nav_identity.3.clone(),
                        nav_last: nav_identity.4.clone(),
                    };
                    match &state.timeline_scope_cache {
                        Some((cached_key, count)) if *cached_key == key => {
                            resolved = Some(*count);
                        }
                        _ => {
                            let filtered: Vec<PathBuf> = state
                                .index
                                .query_viewport([0.0, 0.0], [1.0, 1.0], state.time_range)
                                .iter()
                                .map(|&i| state.index.photos()[i as usize].path.clone())
                                .collect();
                            pending = Some((key, filtered));
                        }
                    }
                }
            }
            // Phase 3: count against the (again immutably borrowed)
            // listing, then memoize.
            match (resolved, pending) {
                (Some(count), _) => count,
                (None, Some((key, filtered))) => {
                    let count = crate::map::scope_count(&filtered, self.nav_paths());
                    if let Some(state) = &mut self.map_state {
                        state.timeline_scope_cache = Some((key, count));
                    }
                    count
                }
                (None, None) => 0,
            }
        };
        egui::Area::new(egui::Id::unique("map-timeline"))
            .anchor(egui::Align2::LEFT_TOP, egui::vec2(10.0, 38.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                let Some(state) = &mut self.map_state else {
                    return;
                };
                let view = state.timeline_view;
                let range = state.time_range;
                let view_span = (view.1 - view.0).max(1);
                let (buckets, full) = state.timeline_data(view);
                if full.1 <= full.0 {
                    return; // empty/degenerate: no panel
                }
                let panel_w = (ctx.viewport_rect().width() - 20.0).clamp(160.0, 400.0);
                ui.set_width(panel_w);
                let mut hist_rect = egui::Rect::NOTHING;
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgba_unmultiplied(24, 24, 30, 215))
                    .corner_radius(egui::CornerRadius::same(10))
                    .stroke(egui::Stroke::new(1.0, egui::Color32::from_white_alpha(28)))
                    .inner_margin(egui::Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.set_width(panel_w - 20.0);
                        let bars_w = ui.available_width();
                        // The allocated rect is the painted histogram
                        // plus invisible side padding (HANDLE_GRAB_PAD
                        // each side): a bound flush at the edge paints
                        // its handle half outside the histogram, and
                        // that half must still be pressable.
                        let (alloc_rect, response) =
                            ui.allocate_exact_size(egui::vec2(bars_w, 44.0), egui::Sense::drag());
                        let rect = alloc_rect
                            .shrink2(egui::vec2(crate::map::timeline::HANDLE_GRAB_PAD, 0.0));
                        hist_rect = rect;
                        let painter = ui.painter();
                        painter.rect_filled(rect, 4.0, egui::Color32::from_rgb(30, 30, 36));
                        let frac = |ts: i64| -> f32 {
                            ((ts - view.0) as f32 / view_span as f32).clamp(0.0, 1.0)
                        };
                        let ts_at = |pos: egui::Pos2| -> i64 {
                            let f = ((pos.x - rect.min.x) / rect.width()).clamp(0.0, 1.0);
                            view.0 + (f * view_span as f32) as i64
                        };
                        // Bar heights ease toward the current max
                        // bucket (`smooth_scale`) instead of snapping
                        // to it every frame — with absolute-grid
                        // buckets a pan only slides bars sideways, and
                        // the eased scale keeps the one remaining
                        // rescale (max bucket entering/leaving, zoom
                        // settling) from reading as jiggle.
                        // Max over drawable buckets only, using the
                        // same clamp test as the draw loop below: a
                        // partial edge bucket can be counted here yet
                        // have a sub-pixel sliver in view (skipped when
                        // drawn), and must not inflate the scale —
                        // that halved every bar at some zoom levels.
                        let target_max = buckets
                            .iter()
                            .filter(|(id, _)| {
                                let start_ts = full.0
                                    + ((*id as i128 * view_span as i128)
                                        / crate::map::timeline::HISTOGRAM_BINS as i128)
                                        as i64;
                                let x0 = rect.min.x
                                    + ((start_ts - view.0) as f32 / view_span as f32)
                                        * rect.width();
                                let bin_w =
                                    rect.width() / crate::map::timeline::HISTOGRAM_BINS as f32;
                                // ≥1px actually drawn: a sub-pixel
                                // sliver passes a `> 0` test but
                                // renders invisibly while still
                                // inflating the scale.
                                (x0 + bin_w - 1.0).min(rect.right()) - x0.max(rect.min.x) >= 1.0
                            })
                            .map(|(_, count)| *count)
                            .max()
                            .unwrap_or(1)
                            .max(1) as f32;
                        let raw_span = view.1 - view.0;
                        let span_changed = state.histogram_span != Some(raw_span);
                        let generation_changed =
                            state.histogram_generation != state.photos_generation;
                        // Zoom steps are discrete (see the wheel
                        // handler below), so on a step frame span,
                        // buckets, scale, and heights all change once
                        // together — no per-frame churn, no lag dip.
                        // On pan frames (span constant) the scale
                        // eases so a max bucket entering/leaving
                        // doesn't rescale every bar in one frame. A
                        // generation change snaps the scale too.
                        if generation_changed || span_changed {
                            state.histogram_scale = target_max;
                        } else {
                            state.histogram_scale = crate::map::timeline::smooth_scale(
                                state.histogram_scale,
                                target_max,
                            );
                        }
                        let scale = state.histogram_scale.max(1.0);
                        state.histogram_span = Some(raw_span);
                        state.histogram_generation = state.photos_generation;
                        let bin_w = rect.width() / crate::map::timeline::HISTOGRAM_BINS as f32;
                        let axis_y = rect.bottom() - 8.0;
                        let bar_avail = axis_y - rect.top() - 2.0;
                        // Hovered-photo highlight: while the map shows
                        // a hover preview, that photo's own histogram
                        // bar is recolored amber in the loop below (no
                        // overlay marker). Uses the previous frame's
                        // hover (the panel renders before the map
                        // widget), invisible in practice. Dates outside
                        // a zoomed axis window highlight nothing rather
                        // than clamping to an edge bucket.
                        let hover_id = state
                            .hover_timestamp()
                            .and_then(|ts| crate::map::timeline::hover_bucket(ts, view, full.0));
                        for &(id, count) in buckets.iter() {
                            if count == 0 {
                                continue;
                            }
                            let h = (bar_avail * count as f32 / scale).min(bar_avail);
                            let bin_start_ts = full.0
                                + ((id as i128 * view_span as i128)
                                    / crate::map::timeline::HISTOGRAM_BINS as i128)
                                    as i64;
                            let inside = bin_start_ts >= range.0 && bin_start_ts <= range.1;
                            let color = if count > 0 && Some(id) == hover_id {
                                egui::Color32::from_rgb(255, 190, 60)
                            } else if inside {
                                egui::Color32::from_rgb(110, 165, 225)
                            } else {
                                egui::Color32::from_rgb(95, 100, 110)
                            };
                            // Absolute bucket: x from its start time,
                            // clamped to the histogram rect (edge
                            // buckets are partial while panning).
                            let x0 = rect.min.x
                                + ((bin_start_ts - view.0) as f32 / view_span as f32)
                                    * rect.width();
                            let bx0 = x0.max(rect.min.x);
                            let bx1 = (x0 + bin_w - 1.0).min(rect.right());
                            if bx1 <= bx0 {
                                continue;
                            }
                            let bar = egui::Rect::from_min_max(
                                egui::pos2(bx0, axis_y - h),
                                egui::pos2(bx1, axis_y),
                            );
                            painter.rect_filled(bar, 1.0, color);
                        }
                        // Dim parts of the axis outside the selection.
                        let start_x = rect.min.x + frac(range.0) * rect.width();
                        let end_x = rect.min.x + frac(range.1) * rect.width();
                        let dim = egui::Color32::from_black_alpha(140);
                        if start_x > rect.min.x {
                            painter.rect_filled(
                                egui::Rect::from_min_max(
                                    rect.left_top(),
                                    egui::pos2(start_x, rect.bottom()),
                                ),
                                0.0,
                                dim,
                            );
                        }
                        if end_x < rect.right() {
                            painter.rect_filled(
                                egui::Rect::from_min_max(
                                    egui::pos2(end_x, rect.top()),
                                    rect.right_bottom(),
                                ),
                                0.0,
                                dim,
                            );
                        }
                        // Axis line + tick marks.
                        painter.line_segment(
                            [
                                egui::pos2(rect.min.x, axis_y),
                                egui::pos2(rect.right(), axis_y),
                            ],
                            egui::Stroke::new(1.0, egui::Color32::from_white_alpha(90)),
                        );
                        for tick in 0..=6 {
                            let tx = rect.min.x + rect.width() * tick as f32 / 6.0;
                            painter.line_segment(
                                [egui::pos2(tx, axis_y), egui::pos2(tx, axis_y + 4.0)],
                                egui::Stroke::new(1.0, egui::Color32::from_white_alpha(90)),
                            );
                        }
                        // Green slider handles on the axis (gpspix-style),
                        // but only where the bound is inside the visible
                        // zoomed window. Off-view bounds get an edge tint +
                        // chevron instead of a handle flush at the edge
                        // (which would falsely imply the filter follows
                        // the zoom).
                        let (start_out, end_out) =
                            crate::map::timeline::selection_outside(range, view);
                        let handle_color = egui::Color32::from_rgb(64, 210, 110);
                        if start_out {
                            painter.rect_filled(
                                egui::Rect::from_min_size(
                                    egui::pos2(rect.min.x, rect.top()),
                                    egui::vec2(10.0, rect.height()),
                                ),
                                0.0,
                                egui::Color32::from_rgba_unmultiplied(64, 210, 110, 30),
                            );
                            painter.line_segment(
                                [
                                    egui::pos2(rect.min.x + 8.0, axis_y - 6.0),
                                    egui::pos2(rect.min.x + 3.0, axis_y),
                                ],
                                egui::Stroke::new(2.0, handle_color),
                            );
                            painter.line_segment(
                                [
                                    egui::pos2(rect.min.x + 3.0, axis_y),
                                    egui::pos2(rect.min.x + 8.0, axis_y + 6.0),
                                ],
                                egui::Stroke::new(2.0, handle_color),
                            );
                        } else {
                            painter.rect_filled(
                                egui::Rect::from_min_size(
                                    egui::pos2(start_x - 5.0, axis_y - 8.0),
                                    egui::vec2(10.0, 16.0),
                                ),
                                3.0,
                                handle_color,
                            );
                        }
                        if end_out {
                            painter.rect_filled(
                                egui::Rect::from_min_size(
                                    egui::pos2(rect.right() - 10.0, rect.top()),
                                    egui::vec2(10.0, rect.height()),
                                ),
                                0.0,
                                egui::Color32::from_rgba_unmultiplied(64, 210, 110, 30),
                            );
                            painter.line_segment(
                                [
                                    egui::pos2(rect.right() - 8.0, axis_y - 6.0),
                                    egui::pos2(rect.right() - 3.0, axis_y),
                                ],
                                egui::Stroke::new(2.0, handle_color),
                            );
                            painter.line_segment(
                                [
                                    egui::pos2(rect.right() - 3.0, axis_y),
                                    egui::pos2(rect.right() - 8.0, axis_y + 6.0),
                                ],
                                egui::Stroke::new(2.0, handle_color),
                            );
                        } else {
                            painter.rect_filled(
                                egui::Rect::from_min_size(
                                    egui::pos2(end_x - 5.0, axis_y - 8.0),
                                    egui::vec2(10.0, 16.0),
                                ),
                                3.0,
                                handle_color,
                            );
                        }

                        if response.drag_started()
                            && let Some(pos) = response.interact_pointer_pos()
                        {
                            state.timeline_drag = Some(crate::map::timeline::timeline_drag_at(
                                pos,
                                rect,
                                start_x,
                                end_x,
                                start_out,
                                end_out,
                                ts_at(pos),
                            ));
                        }
                        if response.dragged()
                            && let Some(pos) = response.interact_pointer_pos()
                        {
                            match state.timeline_drag {
                                Some(crate::map::timeline::TimelineDrag::Start) => {
                                    state.time_range = crate::map::timeline::clamp_time_range(
                                        (ts_at(pos), range.1),
                                        full,
                                    );
                                    state.hover = None;
                                }
                                Some(crate::map::timeline::TimelineDrag::End) => {
                                    state.time_range = crate::map::timeline::clamp_time_range(
                                        (range.0, ts_at(pos)),
                                        full,
                                    );
                                    state.hover = None;
                                }
                                Some(crate::map::timeline::TimelineDrag::Pan { grab_ts }) => {
                                    state.timeline_view = crate::map::timeline::pan_axis(
                                        view,
                                        full,
                                        grab_ts - ts_at(pos),
                                    );
                                    state.hover = None;
                                }
                                None => {}
                            }
                        }
                        if response.drag_stopped() {
                            state.timeline_drag = None;
                        }

                        // Cursor affordance for the (invisible) grab
                        // zones: horizontal-resize over a handle, grab
                        // over the histogram background, grabbing while
                        // a pan drag is in flight.
                        let cursor_icon = if response.dragged() {
                            match state.timeline_drag {
                                Some(crate::map::timeline::TimelineDrag::Start)
                                | Some(crate::map::timeline::TimelineDrag::End) => {
                                    Some(egui::CursorIcon::ResizeHorizontal)
                                }
                                Some(crate::map::timeline::TimelineDrag::Pan { .. }) => {
                                    Some(egui::CursorIcon::Grabbing)
                                }
                                None => None,
                            }
                        } else if let Some(pos) = ui.input(|input| input.pointer.latest_pos())
                            && alloc_rect.contains(pos)
                        {
                            Some(
                                match crate::map::timeline::timeline_drag_at(
                                    pos, rect, start_x, end_x, start_out, end_out, 0,
                                ) {
                                    crate::map::timeline::TimelineDrag::Start
                                    | crate::map::timeline::TimelineDrag::End => {
                                        egui::CursorIcon::ResizeHorizontal
                                    }
                                    crate::map::timeline::TimelineDrag::Pan { .. } => {
                                        egui::CursorIcon::Grab
                                    }
                                },
                            )
                        } else {
                            None
                        };
                        if let Some(icon) = cursor_icon {
                            ui.ctx().set_cursor_icon(icon);
                        }

                        // Hovering the histogram background scrubs the
                        // map preview (the reverse of the amber bar
                        // above): the visible, in-selection photo
                        // nearest the pointer's timestamp becomes the
                        // hover stack, so the map widget rings its
                        // bucket and the preview card follows. The map
                        // widget keeps this stack alive while the
                        // pointer is over this panel (see `over_ui`);
                        // handle/pan drags own the pointer meanwhile.
                        if !response.dragged()
                            && state.timeline_drag.is_none()
                            && let Some(pos) = ui.input(|input| input.pointer.latest_pos())
                            && rect.contains(pos)
                            && matches!(
                                crate::map::timeline::timeline_drag_at(
                                    pos, rect, start_x, end_x, start_out, end_out, 0,
                                ),
                                crate::map::timeline::TimelineDrag::Pan { .. }
                            )
                        {
                            let (min, max) =
                                state.viewport_mercator.unwrap_or(([0.0, 0.0], [1.0, 1.0]));
                            let candidates = state.index.query_viewport(min, max, state.time_range);
                            if let Some(idx) = crate::map::timeline::nearest_photo_at(
                                &state.index,
                                &candidates,
                                ts_at(pos),
                            ) {
                                let photo = &state.index.photos()[idx as usize];
                                state.hover = Some(crate::map::HoverState {
                                    stack: vec![photo.path.clone()],
                                    index: 0,
                                    bucket_anchor: photo.mercator,
                                    photo_indices: vec![idx],
                                });
                                state.hover_miss_frames = 0;
                            }
                        }

                        // Axis-window end dates.
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(crate::info::format_unix_date(view.0))
                                    .size(11.0)
                                    .color(egui::Color32::from_gray(190)),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        egui::RichText::new(crate::info::format_unix_date(view.1))
                                            .size(11.0)
                                            .color(egui::Color32::from_gray(190)),
                                    );
                                },
                            );
                        });
                        ui.label(
                            egui::RichText::new(format!(
                                "{} – {} · {scope_count} shown",
                                crate::info::format_unix_date(range.0),
                                crate::info::format_unix_date(range.1),
                            ))
                            .size(11.0)
                            .color(egui::Color32::from_gray(205)),
                        );
                        ui.horizontal(|ui| {
                            if timeline_button(ui, "Reset").clicked() {
                                state.timeline_view = full;
                                state.time_range = full;
                                state.hover = None;
                            }
                            if timeline_button(ui, &format!("View filtered ({scope_count})"))
                                .clicked()
                            {
                                // Materialize the filtered paths only now,
                                // on the click that needs them.
                                let filtered_now: Vec<PathBuf> = state
                                    .index
                                    .query_viewport([0.0, 0.0], [1.0, 1.0], range)
                                    .iter()
                                    .map(|&i| state.index.photos()[i as usize].path.clone())
                                    .collect();
                                view_filtered = Some(filtered_now);
                            }
                        });
                    });
                state.timeline_panel_rect = Some(ui.min_rect());
                // Wheel over the whole panel zooms the axis (consumed
                // here, before the map widget renders and sees it).
                // Delta accumulates into whole-notch steps so the span
                // only ever changes discretely — applying egui's
                // per-frame smooth-scroll micro-deltas directly made
                // bucket widths (hence every bar) churn each frame
                // while the wheel settled.
                if ui.rect_contains_pointer(ui.min_rect()) {
                    let delta =
                        ui.input_mut(|input| std::mem::take(&mut input.smooth_scroll_delta));
                    if delta.y != 0.0
                        && let Some(pos) = ui.input(|input| input.pointer.latest_pos())
                        && hist_rect != egui::Rect::NOTHING
                    {
                        let (accum, steps) = crate::map::timeline::timeline_wheel_steps(
                            state.timeline_wheel_accum,
                            delta.y,
                        );
                        state.timeline_wheel_accum = accum;
                        if steps != 0 {
                            let factor = crate::map::timeline::wheel_factor(if steps > 0 {
                                crate::map::timeline::WHEEL_STEP_DELTA
                            } else {
                                -crate::map::timeline::WHEEL_STEP_DELTA
                            });
                            for _ in 0..steps.unsigned_abs() {
                                let current_view = state.timeline_view;
                                let current_span = (current_view.1 - current_view.0).max(1);
                                let f =
                                    ((pos.x - hist_rect.min.x) / hist_rect.width()).clamp(0.0, 1.0);
                                let center_ts = current_view.0 + (f * current_span as f32) as i64;
                                state.timeline_view = crate::map::timeline::zoom_axis(
                                    current_view,
                                    full,
                                    center_ts,
                                    factor,
                                );
                            }
                            state.hover = None;
                        }
                    }
                }
            });
        if let Some(filtered) = view_filtered {
            self.open_scoped_map_selection(&filtered);
        }
    }

    fn render_map(&mut self, ui: &mut egui::Ui) {
        // Consume a queued center target and build tiles (first render only)
        // before borrowing state for the widget.
        {
            let ctx = ui.ctx().clone();
            // Snapshot before the mutable state borrow (the accessor
            // borrows all of `self`, which would conflict with it).
            let current = self.nav_current_path();
            let cached_only = self.map_cached_only();
            let Some(state) = &mut self.map_state else {
                ui.label("Map unavailable");
                return;
            };
            if let Some((lat, lon)) = state.pending_center.take() {
                state.center_on(lat, lon);
                if state.memory.zoom() < 10.0 {
                    let _ = state.memory.set_zoom(10.5);
                }
            }
            // Center on the current photo on every entry to Map mode.
            // The pending-center path above covers scans that complete
            // after toggling; this covers a scan that was already
            // running (or finished) when Map was opened.
            if state.center_on_current
                && let Some(cur) = current.as_deref()
                && let Some(photo) = state.index.photos().iter().find(|p| p.path == cur)
            {
                let (lat, lon) = (photo.lat, photo.lon);
                state.center_on(lat, lon);
                if state.memory.zoom() < 10.0 {
                    let _ = state.memory.set_zoom(10.5);
                }
                state.center_on_current = false;
            } else if state.center_on_current && matches!(state.status, MapStatus::Ready { .. }) {
                // Scan finished and the current photo has no GPS
                // coordinates to center on.
                state.center_on_current = false;
            }
            if (state.my_position.is_none() || state.fallback_center)
                && let Some(first) = state.index.photos().first()
            {
                let (lat, lon) = (first.lat, first.lon);
                state.center_on(lat, lon);
                state.fallback_center = false;
                if state.memory.zoom() < 10.0 {
                    let _ = state.memory.set_zoom(10.5);
                }
            }
            // Completed scan with no geotagged photos: park at a world
            // view once (20N, 0E) instead of walkers' zoom-16 default.
            if state.my_position.is_none()
                && !state.fallback_center
                && state.index.is_empty()
                && matches!(state.status, MapStatus::Ready { .. })
            {
                state.center_on(20.0, 0.0);
                let _ = state.memory.set_zoom(3.0);
                state.fallback_center = true;
            }
            if let Some(dir) = crate::map::tiles_dir() {
                state.ensure_tiles(&ctx, &dir, cached_only);
            }
        }

        let Some(state) = &self.map_state else {
            return;
        };
        let current_has_geo = self
            .nav_current_path()
            .is_some_and(|cur| state.index.photos().iter().any(|p| p.path == cur));
        let (include_now, status, layer_now) = (
            state.include_subfolders,
            status_text(&state.status, state.index.len(), current_has_geo),
            state.layer_mode,
        );
        // Attribution text is ours (compliance wording), shown whenever
        // a tile source exists; the pill itself is clickable (below).
        let attribution = state
            .tiles
            .as_ref()
            .filter(|tiles| !tiles.attribution().text.is_empty())
            .map(|_| "© OpenStreetMap contributors".to_string());
        let show_empty = matches!(state.status, MapStatus::Ready { .. }) && state.index.is_empty();
        let mut include_choice: Option<bool> = None;
        let mut layer_choice: Option<MapLayerMode> = None;
        ui.horizontal(|ui| {
            let mut include = include_now;
            if ui.checkbox(&mut include, "Include subfolders").changed() {
                include_choice = Some(include);
            }
            ui.label(status);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if timeline_button(ui, "Back to Photo (Esc)").clicked() {
                    self.view_mode = crate::app::ViewMode::Photo;
                }
                ui.add_space(10.0);
                // Right-to-left: Pins/Heat/Auto land leftwards in that
                // order, reading Auto | Heat | Pins left of Back.
                if layer_mode_button(ui, "Pins", layer_now == MapLayerMode::Pins).clicked() {
                    layer_choice = Some(MapLayerMode::Pins);
                }
                if layer_mode_button(ui, "Heat", layer_now == MapLayerMode::Heat).clicked() {
                    layer_choice = Some(MapLayerMode::Heat);
                }
                if layer_mode_button(ui, "Auto", layer_now == MapLayerMode::Auto).clicked() {
                    layer_choice = Some(MapLayerMode::Auto);
                }
            });
        });
        if let Some(include) = include_choice
            && include != include_now
        {
            if let Some(state) = &mut self.map_state {
                state.include_subfolders = include;
            }
            self.set_map_include_subfolders_pref(include);
        }
        if let Some(mode) = layer_choice
            && mode != layer_now
        {
            if let Some(state) = &mut self.map_state {
                state.layer_mode = mode;
            }
            ui.ctx().request_repaint();
        }

        let current_path = self.nav_current_path();
        // (No owned nav_paths clone here: scope computations below borrow
        // `self.nav_paths()` in statement scope, and the map-widget
        // closure captures a slice taken just before it.)

        // Pinned-stack drawer snapshot, rendered BEFORE the map widget
        // below so wheel-over-drawer is consumed here and never zooms
        // the underlying map. Replaces the hover card slot while open.
        struct PinnedSnapshot {
            entries: Vec<(PathBuf, i64)>,
            textures: Vec<Option<egui::TextureHandle>>,
            photo_indices: Vec<u32>,
            reset_scroll: bool,
        }
        let pinned_snapshot = self.map_state.as_ref().and_then(|state| {
            let pinned = state.pinned_stack.as_ref()?;
            let entries: Vec<(PathBuf, i64)> = pinned
                .photo_indices
                .iter()
                .filter_map(|&i| {
                    state
                        .index
                        .photos()
                        .get(i as usize)
                        .map(|photo| (photo.path.clone(), photo.timestamp))
                })
                .collect();
            if entries.is_empty() {
                return None;
            }
            let textures = entries
                .iter()
                .map(|(path, _)| state.map_thumbs.get(path).cloned())
                .collect();
            Some(PinnedSnapshot {
                entries,
                textures,
                photo_indices: pinned.photo_indices.clone(),
                reset_scroll: pinned.reset_scroll,
            })
        });
        enum DrawerAction {
            Close,
            OpenStack,
        }
        let mut drawer_action: Option<DrawerAction> = None;
        let mut drawer_tile_clicked: Option<PathBuf> = None;
        let mut drawer_thumb_requests: Vec<PathBuf> = Vec::new();
        let mut drawer_rect: Option<egui::Rect> = None;
        if let Some(snap) = &pinned_snapshot {
            let viewport = ui.ctx().viewport_rect();
            let drawer_w = 320.0f32.clamp(200.0, (viewport.width() - 20.0).max(200.0));
            let max_h = (viewport.height() * 0.65).min(460.0);
            let paths: Vec<PathBuf> = snap.entries.iter().map(|entry| entry.0.clone()).collect();
            let scope_paths = crate::map::scope_intersection(&paths, self.nav_paths());
            let m_count = scope_paths.len();
            let first_ts = snap.entries.iter().map(|entry| entry.1).min().unwrap_or(0);
            let last_ts = snap.entries.iter().map(|entry| entry.1).max().unwrap_or(0);
            let first_date = crate::info::format_unix_date(first_ts);
            let last_date = crate::info::format_unix_date(last_ts);
            let span_text = if first_date == last_date {
                first_date
            } else {
                format!("{first_date} – {last_date}")
            };
            egui::Area::new(egui::Id::unique("map-pinned-drawer"))
                .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-10.0, 38.0))
                .order(egui::Order::Foreground)
                .show(ui.ctx(), |ui| {
                    ui.set_width(drawer_w);
                    let frame_response = egui::Frame::NONE
                        .fill(egui::Color32::from_rgba_unmultiplied(24, 24, 30, 242))
                        .corner_radius(egui::CornerRadius::same(10))
                        .stroke(egui::Stroke::new(1.0, egui::Color32::from_white_alpha(28)))
                        .inner_margin(egui::Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.set_width(drawer_w - 20.0);
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "{} photos",
                                            snap.entries.len()
                                        ))
                                        .size(13.0)
                                        .strong()
                                        .color(egui::Color32::WHITE),
                                    );
                                    ui.label(
                                        egui::RichText::new(span_text)
                                            .size(11.0)
                                            .color(egui::Color32::from_gray(185)),
                                    );
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if timeline_button(ui, "×").clicked() {
                                            drawer_action = Some(DrawerAction::Close);
                                        }
                                        let open_resp = ui.add_enabled(
                                            m_count > 0,
                                            egui::Button::new(
                                                egui::RichText::new(format!(
                                                    "Open stack ({m_count})"
                                                ))
                                                .size(12.0),
                                            )
                                            .fill(egui::Color32::from_white_alpha(14))
                                            .corner_radius(egui::CornerRadius::same(9))
                                            .min_size(egui::vec2(0.0, 24.0)),
                                        );
                                        if m_count == 0 {
                                            open_resp.clone().on_hover_text(
                                                "None of these photos are in the current folder",
                                            );
                                        }
                                        if open_resp.clicked() {
                                            drawer_action = Some(DrawerAction::OpenStack);
                                        }
                                    },
                                );
                            });
                            let num_rows = snap.entries.len().div_ceil(3);
                            let salt = if snap.reset_scroll {
                                "map_pinned_stack_reset"
                            } else {
                                "map_pinned_stack"
                            };
                            egui::ScrollArea::vertical()
                                .id_salt(salt)
                                .scroll_bar_visibility(
                                    egui::scroll_area::ScrollBarVisibility::AlwaysVisible,
                                )
                                .max_height((max_h - 64.0).max(120.0))
                                .show_rows(ui, 92.0, num_rows, |ui, row_range| {
                                    // Only visible rows (+1 lookahead row)
                                    // request thumbnails — never the whole stack.
                                    let req_start = row_range.start * 3;
                                    let req_end = ((row_range.end + 1) * 3).min(snap.entries.len());
                                    for idx in req_start..req_end {
                                        if snap.textures[idx].is_none() {
                                            drawer_thumb_requests.push(snap.entries[idx].0.clone());
                                        }
                                    }
                                    for row in row_range {
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 8.0;
                                            for col in 0..3 {
                                                let idx = row * 3 + col;
                                                if idx >= snap.entries.len() {
                                                    break;
                                                }
                                                let (path, ts) = &snap.entries[idx];
                                                let (rect, resp) = ui.allocate_exact_size(
                                                    egui::vec2(92.0, 92.0),
                                                    egui::Sense::click(),
                                                );
                                                let painter = ui.painter();
                                                painter.rect_filled(
                                                    rect,
                                                    6.0,
                                                    egui::Color32::from_rgb(30, 30, 36),
                                                );
                                                if let Some(texture) = &snap.textures[idx] {
                                                    let texture_size = texture.size_vec2();
                                                    let scale = ((rect.width() - 8.0)
                                                        / texture_size.x.max(1.0))
                                                    .min(
                                                        (rect.height() - 8.0)
                                                            / texture_size.y.max(1.0),
                                                    )
                                                    .min(1.0);
                                                    let draw_rect = egui::Rect::from_center_size(
                                                        rect.center(),
                                                        texture_size * scale,
                                                    );
                                                    painter.image(
                                                        texture.id(),
                                                        draw_rect,
                                                        egui::Rect::from_min_max(
                                                            egui::pos2(0.0, 0.0),
                                                            egui::pos2(1.0, 1.0),
                                                        ),
                                                        egui::Color32::WHITE,
                                                    );
                                                }
                                                // Subtle always-on frame so very dark
                                                // thumbnails stay delineated on the
                                                // dark drawer; hover stroke below
                                                // paints over it.
                                                painter.rect_stroke(
                                                    rect,
                                                    6.0,
                                                    egui::Stroke::new(
                                                        1.0,
                                                        egui::Color32::from_white_alpha(26),
                                                    ),
                                                    egui::StrokeKind::Inside,
                                                );
                                                if resp.hovered() {
                                                    painter.rect_stroke(
                                                        rect,
                                                        6.0,
                                                        egui::Stroke::new(
                                                            2.0,
                                                            egui::Color32::from_rgb(88, 166, 255),
                                                        ),
                                                        egui::StrokeKind::Inside,
                                                    );
                                                }
                                                if resp.clicked() {
                                                    drawer_tile_clicked = Some(path.clone());
                                                }
                                                let file_name = path
                                                    .file_name()
                                                    .unwrap_or_default()
                                                    .to_string_lossy()
                                                    .to_string();
                                                resp.on_hover_text(format!(
                                                    "{file_name}\n{}",
                                                    format_unix_datetime(*ts)
                                                ));
                                            }
                                        });
                                    }
                                });
                        });
                    drawer_rect = Some(frame_response.response.rect);
                    // Consume leftover wheel delta so the map widget
                    // (rendered later) never zooms from drawer scrolls.
                    if ui.rect_contains_pointer(ui.min_rect()) {
                        let _ =
                            ui.input_mut(|input| std::mem::take(&mut input.smooth_scroll_delta));
                    }
                });
            let mut to_request: Vec<PathBuf> = Vec::new();
            if let Some(mstate) = &mut self.map_state {
                mstate.pinned_drawer_rect = drawer_rect;
                if snap.reset_scroll
                    && let Some(pinned) = &mut mstate.pinned_stack
                {
                    pinned.reset_scroll = false;
                }
                for path in drawer_thumb_requests {
                    if !mstate.map_thumbs.contains_key(&path)
                        && mstate.thumb_wanted.insert(path.clone())
                    {
                        to_request.push(path);
                    }
                }
            }
            if let Some(loader) = &self.loader {
                for path in to_request {
                    loader.request_map_thumb(&path, 2);
                }
            }
        } else if let Some(mstate) = &mut self.map_state {
            mstate.pinned_drawer_rect = None;
        }
        match drawer_action {
            Some(DrawerAction::Close) => {
                if let Some(mstate) = &mut self.map_state {
                    mstate.pinned_stack = None;
                    mstate.pinned_drawer_rect = None;
                }
            }
            Some(DrawerAction::OpenStack) => {
                if let Some(snap) = &pinned_snapshot {
                    self.open_pinned_stack(&snap.photo_indices);
                }
            }
            None => {}
        }
        if let Some(path) = drawer_tile_clicked
            && let Some(snap) = &pinned_snapshot
        {
            let paths: Vec<PathBuf> = snap.entries.iter().map(|entry| entry.0.clone()).collect();
            let scope = crate::map::scope_intersection(&paths, self.nav_paths());
            if scope.len() >= 2 && scope.contains(&path) {
                self.apply_map_filter_scope(&paths);
            }
            self.open_map_photo(path);
        }

        let target_format = self.renderer.as_ref().map(|r| r.surface_format());
        // Listing storage identity for the widget closure below, which
        // captures `state` (&mut self.map_state) and therefore cannot
        // also borrow `self` to reach the listing. The closure
        // reconstructs the slice from these raw parts (see the SAFETY
        // note at the use site).
        let nav_ptr_len = {
            let paths = self.nav_paths();
            (paths.as_ptr(), paths.len())
        };
        let Some(state) = &mut self.map_state else {
            return;
        };
        // Keep the pinned stack in sync with the timeline filter:
        // trim indices outside the active range, dismiss when empty.
        if state.time_range != (0, 0)
            && let Some(pinned) = &mut state.pinned_stack
        {
            crate::map::markers::retain_in_range(
                &mut pinned.photo_indices,
                state.index.photos(),
                state.time_range,
            );
            if pinned.photo_indices.is_empty() {
                state.pinned_stack = None;
            }
        }
        let Some(tiles) = state.tiles.as_mut() else {
            ui.label("Map tiles unavailable");
            return;
        };
        let my_position = state
            .my_position
            .map(|(lat, lon)| lon_lat(lon, lat))
            .unwrap_or_else(|| lon_lat(0.0, 20.0));
        enum MenuAction {
            GoogleMaps,
            CopyCoords,
            ViewStack,
        }
        enum BoxBarAction {
            View,
            Copy,
            Clear,
        }
        let mut box_action: Option<BoxBarAction> = None;
        let mut menu_action: Option<(MenuAction, crate::map::markers::MarkerBucket)> = None;
        let mut clicked: Option<PathBuf> = None;
        // Anchor queued by a drill-down click inside the map widget;
        // applied after the widget (it holds `&mut state.memory`).
        let mut drill_target: Option<[f64; 2]> = None;
        let suppress_pan = state.box_drag.is_some() || ui.input(|input| input.modifiers.shift);
        let map_widget =
            Map::new(Some(tiles.as_mut()), &mut state.memory, my_position).zoom_with_ctrl(false);
        let map_widget = if suppress_pan {
            map_widget.drag_pan_buttons(egui::DragPanButtons::empty())
        } else {
            map_widget
        };
        // Warm-grey canvas behind not-yet-loaded tiles (matches the
        // OSM Standard land tone) instead of the dark frame flashing
        // through while tiles stream in. Painted before the widget so
        // tiles draw over it.
        let canvas_rect = ui.available_rect_before_wrap();
        ui.painter()
            .rect_filled(canvas_rect, 0.0, egui::Color32::from_rgb(232, 229, 223));
        map_widget.show(ui, |ui, response, projector, _memory| {
            let rect = projector.map_rect();
            let nw = projector.unproject(rect.left_top().to_vec2());
            let se = projector.unproject(rect.right_bottom().to_vec2());
            let nw_m = latlon_to_mercator(nw.y(), nw.x());
            let se_m = latlon_to_mercator(se.y(), se.x());
            let min = [nw_m[0].min(se_m[0]), nw_m[1].min(se_m[1])];
            let max = [nw_m[0].max(se_m[0]), nw_m[1].max(se_m[1])];
            // Remembered for next frame's timeline panel, which
            // renders before this widget (histogram-hover scrubbing
            // only highlights visible photos).
            state.viewport_mercator = Some((min, max));
            // Screen-space marker buckets (cached behind the quantized
            // viewport key; anchors re-projected fresh each frame). On a
            // cache hit, skip the viewport query and the per-photo
            // screen projections entirely — they are only consumed on a
            // miss.
            let cache_key = crate::map::markers::marker_cache_key(
                min,
                max,
                state.time_range,
                state.photos_generation,
                current_path.as_deref(),
            );
            // The heatmap's density estimate needs the visible count even
            // on a bucket-cache hit; there it is exactly the sum of the
            // cached buckets' member counts (every visible photo is in
            // precisely one bucket), so no query is needed either way.
            let (buckets, visible_len) = match &state.marker_cache {
                Some((cached_key, cached)) if *cached_key == cache_key => {
                    let count: usize = cached.iter().map(|bucket| bucket.photo_indices.len()).sum();
                    (std::sync::Arc::clone(cached), count)
                }
                _ => {
                    let visible = state.index.query_viewport(min, max, state.time_range);
                    let screen_positions: Vec<egui::Pos2> = visible
                        .iter()
                        .map(|&idx| {
                            let photo = &state.index.photos()[idx as usize];
                            projector.project(lon_lat(photo.lon, photo.lat)).to_pos2()
                        })
                        .collect();
                    let buckets = crate::map::markers::buckets_for_viewport(
                        &state.index,
                        min,
                        max,
                        state.time_range,
                        state.photos_generation,
                        current_path.as_deref(),
                        &screen_positions,
                        &mut state.marker_cache,
                    );
                    (buckets, visible.len())
                }
            };
            let bucket_screen: Vec<egui::Pos2> = buckets
                .iter()
                .map(|bucket| {
                    let (lat, lon) = mercator_to_latlon(bucket.anchor_mercator);
                    projector.project(lon_lat(lon, lat)).to_pos2()
                })
                .collect();
            let hit_bucket = |pos: egui::Pos2| -> Option<usize> {
                buckets
                    .iter()
                    .zip(&bucket_screen)
                    .enumerate()
                    .map(|(i, (bucket, sp))| {
                        (
                            sp.distance(pos),
                            i,
                            crate::map::markers::bucket_hit_radius(bucket.photo_indices.len()),
                        )
                    })
                    .filter(|(dist, _, radius)| *dist <= *radius)
                    .min_by(|a, b| a.0.total_cmp(&b.0))
                    .map(|(_, i, _)| i)
            };
            let overlay_rects = [
                state.hover_card_rect,
                state.pinned_drawer_rect,
                state.timeline_panel_rect,
            ];
            let over_overlay = |pos: egui::Pos2| {
                overlay_rects
                    .iter()
                    .any(|r| r.is_some_and(|rect| rect.contains(pos)))
            };

            // Density heatmap between tiles and dots; skipped entirely
            // (no GPU callback, no points rebuild) whenever its layer
            // opacity is effectively zero: Pins mode, or Auto past z13.
            let zoom = projector.zoom();
            let heat_opacity = crate::map::heatmap::heatmap_opacity(zoom, state.layer_mode);
            let markers_opacity = crate::map::heatmap::markers_opacity(zoom, state.layer_mode);
            if heat_opacity > 0.001
                && let Some(target_format) = target_format
            {
                let points = crate::map::heatmap::points_for_viewport(
                    &state.index,
                    min,
                    max,
                    state.time_range,
                    state.photos_generation,
                    &mut state.heatmap_key,
                    &mut state.heatmap_points,
                );
                if !points.is_empty() {
                    let paint = crate::map::heatmap::HeatmapPaint {
                        uniforms: crate::map::heatmap::HeatmapUniforms {
                            view_min: [min[0] as f32, min[1] as f32],
                            view_max: [max[0] as f32, max[1] as f32],
                            viewport_size: [0.0, 0.0], // filled in prepare
                            point_radius_px: crate::map::heatmap::point_radius_px(projector.zoom()),
                            max_density: crate::map::heatmap::estimate_dmax(visible_len),
                            opacity: heat_opacity,
                            rect_min: [rect.min.x, rect.min.y],
                            rect_size: [rect.width(), rect.height()],
                            _pad: [0.0; 7],
                        },
                        points,
                        logical_rect: rect,
                        target_format,
                    };
                    ui.painter()
                        .add(egui_wgpu::Callback::new_paint_callback(rect, paint));
                }
            }

            // Hover from the rendered buckets (hit radius per bucket),
            // index preserved while the stack identity is unchanged.
            // While the pointer is over the preview card / pinned drawer
            // / timeline panel or a context menu is open, the stack is
            // kept alive instead of being re-queried/cleared.
            let pointer_pos = ui.input(|input| input.pointer.latest_pos());
            let over_ui = pointer_pos.is_some_and(over_overlay);
            let hover_hit = if state.box_drag.is_none() && !over_ui {
                pointer_pos
                    .filter(|pos| rect.contains(*pos))
                    .and_then(hit_bucket)
            } else {
                None
            };
            if let Some(bi) = hover_hit {
                let bucket = &buckets[bi];
                let stack: Vec<PathBuf> = bucket
                    .photo_indices
                    .iter()
                    .map(|&i| state.index.photos()[i as usize].path.clone())
                    .collect();
                state.hover_miss_frames = 0;
                let keep = match &state.hover {
                    Some(hover) if hover.stack == stack => hover.index.min(stack.len() - 1),
                    _ => 0,
                };
                state.hover = Some(crate::map::HoverState {
                    stack,
                    index: keep,
                    bucket_anchor: bucket.anchor_mercator,
                    photo_indices: bucket.photo_indices.clone(),
                });
            } else if state.box_drag.is_none() {
                if over_ui || state.context_menu_open {
                    state.hover_miss_frames = 0;
                } else {
                    // Grace frames: keep the last stack briefly while
                    // the pointer travels (e.g. dot -> top-right card).
                    state.hover_miss_frames = state.hover_miss_frames.saturating_add(1);
                    if state.hover_miss_frames > 90 {
                        state.hover = None;
                    }
                }
            }

            // Shift-drag box selection. Endpoints are unprojected at
            // their own moments (press stored as mercator, release
            // unprojected on release), so the query result stays
            // correct even if walkers also pans during the drag.
            let (down, pressed, press_origin, interact_pos, shift) = ui.input(|input| {
                (
                    input.pointer.primary_down(),
                    input.pointer.primary_pressed(),
                    input.pointer.press_origin(),
                    input.pointer.interact_pos(),
                    input.modifiers.shift,
                )
            });
            let mut boxed = false;
            // Start only on the press edge: after Esc cancels a drag,
            // the still-held button must not restart it from the old
            // press origin.
            if state.box_drag.is_none()
                && shift
                && pressed
                && let Some(origin) = press_origin
                && !over_overlay(origin)
                && rect.contains(origin)
            {
                let geo = projector.unproject(origin.to_vec2());
                state.box_drag = Some(crate::map::BoxDrag {
                    start_px: origin,
                    start_mercator: latlon_to_mercator(geo.y(), geo.x()),
                    current_px: origin,
                });
                state.box_paths = None;
                state.box_bounds = None;
                state.hover = None;
            }
            let mut finalize: Option<([f64; 2], [f64; 2])> = None;
            if let Some(drag) = &mut state.box_drag {
                if let Some(pos) = interact_pos {
                    drag.current_px = pos;
                }
                if !down {
                    let end_pos = interact_pos.unwrap_or(drag.current_px);
                    let geo = projector.unproject(end_pos.to_vec2());
                    let end_mercator = latlon_to_mercator(geo.y(), geo.x());
                    finalize = Some((
                        [
                            drag.start_mercator[0].min(end_mercator[0]),
                            drag.start_mercator[1].min(end_mercator[1]),
                        ],
                        [
                            drag.start_mercator[0].max(end_mercator[0]),
                            drag.start_mercator[1].max(end_mercator[1]),
                        ],
                    ));
                }
            }
            if let Some((bmin, bmax)) = finalize {
                state.box_paths = Some(state.index.query_box(bmin, bmax, state.time_range));
                state.box_bounds = Some((bmin, bmax));
                state.box_drag = None;
                state.click_press = None;
                boxed = true;
            }

            // Click = press/release within 5 px (a pan drag must not open).
            // Single bucket opens its photo; stacked bucket pins the
            // drawer — except in Auto at the pure-heatmap end (zoom
            // <= 11), where it drill-zooms to the bucket instead.
            // Empty map dismisses the pin.
            if down {
                if state.click_press.is_none() {
                    state.click_press = press_origin;
                }
            } else if !boxed
                && let Some(origin) = state.click_press.take()
                && let Some(release) = interact_pos
                && origin.distance(release) < 5.0
                && rect.contains(release)
                && !over_overlay(origin)
            {
                // Any click on the map dismisses the current-photo pin
                // (pan drags and wheel zoom never reach this branch).
                state.show_current_pin = false;
                match hit_bucket(release) {
                    Some(bi) if buckets[bi].photo_indices.len() >= 2 => {
                        if crate::map::should_drill_down(projector.zoom(), state.layer_mode) {
                            // Auto at the pure-heatmap end: drill-zoom to
                            // the bucket (applied after the widget) so
                            // the individual badges fade into view,
                            // instead of pinning the stack here.
                            drill_target = Some(buckets[bi].anchor_mercator);
                            state.pinned_stack = None;
                            state.pinned_drawer_rect = None;
                            state.hover = None;
                        } else {
                            state.pinned_stack = Some(crate::map::PinnedStack {
                                anchor_mercator: buckets[bi].anchor_mercator,
                                photo_indices: buckets[bi].photo_indices.clone(),
                                reset_scroll: true,
                            });
                            state.hover = None;
                        }
                    }
                    Some(bi) => {
                        let index = buckets[bi].photo_indices[0];
                        clicked = Some(state.index.photos()[index as usize].path.clone());
                    }
                    None => {
                        state.pinned_stack = None;
                        state.pinned_drawer_rect = None;
                    }
                }
            }

            // Persistent outline of the completed box selection (geo
            // bounds re-projected each frame, so it tracks pan/zoom
            // until Clear).
            if let Some((bmin, bmax)) = state.box_bounds {
                let (lat1, lon1) = mercator_to_latlon(bmin);
                let (lat2, lon2) = mercator_to_latlon(bmax);
                let p1 = projector.project(lon_lat(lon1, lat1)).to_pos2();
                let p2 = projector.project(lon_lat(lon2, lat2)).to_pos2();
                let bounds_rect = egui::Rect::from_two_pos(p1, p2).intersect(rect);
                if bounds_rect.is_positive() {
                    let painter = ui.painter();
                    painter.rect_filled(
                        bounds_rect,
                        0.0,
                        egui::Color32::from_rgba_unmultiplied(88, 166, 255, 36),
                    );
                    painter.rect_stroke(
                        bounds_rect,
                        0.0,
                        egui::Stroke::new(1.5, egui::Color32::from_rgb(88, 166, 255)),
                        egui::StrokeKind::Inside,
                    );
                }
            }

            // Marker buckets at projector-exact anchor positions:
            // single photos are dots, stacks are counted badges.
            // When markers_opacity is effectively zero (Heat mode, or
            // Auto below z11) no dots/badges paint — but the pinned,
            // current-photo, and hovered rings still draw (here) and
            // the box-selection highlights draw regardless, so every
            // interaction keeps a visual anchor in heat-only view.
            // During the Auto 11..13 crossfade, marker fill, stroke,
            // and badge-text alpha scale with markers_opacity.
            let painter = ui.painter();
            let show_markers = markers_opacity > 0.001;
            for (bi, bucket) in buckets.iter().enumerate() {
                let center = bucket_screen[bi];
                if !rect.contains(center) {
                    continue;
                }
                let count = bucket.photo_indices.len();
                let radius = crate::map::markers::badge_radius(count);
                let badge_size = crate::map::markers::badge_size(count);
                // Hovered by anchor equality (map-dot hover), or by
                // containing the hovered photo (timeline hover: its
                // photo usually sits inside a merged bucket whose
                // centroid anchor differs from the photo's mercator).
                let is_hovered = state.hover.as_ref().is_some_and(|hover| {
                    hover.bucket_anchor == bucket.anchor_mercator
                        || hover
                            .photo_indices
                            .get(hover.index)
                            .is_some_and(|idx| bucket.photo_indices.contains(idx))
                });
                let is_pinned = state.pinned_stack.as_ref().is_some_and(|pinned| {
                    pinned.anchor_mercator == bucket.anchor_mercator
                        && pinned.photo_indices == bucket.photo_indices
                });
                if is_pinned {
                    // Stronger solid accent ring + subtle outer halo.
                    badge_ring(
                        painter,
                        center,
                        badge_size,
                        7.0,
                        egui::Stroke::new(2.0, egui::Color32::from_white_alpha(110)),
                    );
                    badge_ring(
                        painter,
                        center,
                        badge_size,
                        3.5,
                        egui::Stroke::new(3.0, egui::Color32::from_rgb(88, 166, 255)),
                    );
                }
                if show_markers {
                    let stroke_color = scaled_alpha(egui::Color32::WHITE, markers_opacity);
                    if count == 1 {
                        painter.circle_filled(
                            center,
                            4.5,
                            scaled_alpha(egui::Color32::from_rgb(24, 24, 28), markers_opacity),
                        );
                        painter.circle_stroke(center, 4.5, egui::Stroke::new(1.4, stroke_color));
                    } else {
                        let label = crate::map::markers::badge_text(count);
                        let fill = egui::Color32::from_rgba_unmultiplied(
                            24,
                            24,
                            28,
                            (242.0 * markers_opacity).round() as u8,
                        );
                        if label.len() >= 3 {
                            // Short stadium pill so `99+` clears the stroke.
                            let badge_rect = egui::Rect::from_center_size(center, badge_size);
                            let corner = badge_rect.height() / 2.0;
                            painter.rect_filled(badge_rect, corner, fill);
                            painter.rect_stroke(
                                badge_rect,
                                corner,
                                egui::Stroke::new(1.75, stroke_color),
                                egui::StrokeKind::Inside,
                            );
                        } else {
                            painter.circle_filled(center, radius, fill);
                            painter.circle_stroke(
                                center,
                                radius,
                                egui::Stroke::new(1.75, stroke_color),
                            );
                        }
                        painter.text(
                            center,
                            egui::Align2::CENTER_CENTER,
                            label,
                            egui::FontId::proportional(11.0),
                            stroke_color,
                        );
                    }
                }
                if bucket.contains_current {
                    badge_ring(
                        painter,
                        center,
                        badge_size,
                        3.0,
                        egui::Stroke::new(2.0, egui::Color32::from_rgb(88, 166, 255)),
                    );
                }
                if is_hovered && !is_pinned {
                    // Bright double ring so the hovered pin is unmistakable
                    // against busy basemap tiles (matches the preview card).
                    // Expands are relative to the badge size: dots get the
                    // wide 13.5px ring, badges sit 4px / 1px outside.
                    let (outer_expand, inner_expand) =
                        if count == 1 { (9.0, 6.0) } else { (4.0, 1.0) };
                    badge_ring(
                        painter,
                        center,
                        badge_size,
                        outer_expand,
                        egui::Stroke::new(2.5, egui::Color32::from_rgb(0, 210, 255)),
                    );
                    badge_ring(
                        painter,
                        center,
                        badge_size,
                        inner_expand,
                        egui::Stroke::new(1.8, egui::Color32::from_rgb(255, 190, 0)),
                    );
                }
            }

            // Live box-selection rect.
            if let Some(drag) = &state.box_drag {
                let box_rect = egui::Rect::from_two_pos(drag.start_px, drag.current_px);
                painter.rect_filled(
                    box_rect.intersect(rect),
                    0.0,
                    egui::Color32::from_rgba_unmultiplied(88, 166, 255, 40),
                );
                painter.rect_stroke(
                    box_rect.intersect(rect),
                    0.0,
                    egui::Stroke::new(1.5, egui::Color32::from_rgb(88, 166, 255)),
                    egui::StrokeKind::Inside,
                );
            }

            // Current-photo location pin, over heatmap and markers at
            // every zoom and regardless of the timeline filter: the
            // photo being viewed stays unmistakable on the density map.
            // Hidden after the first map click (see the click branch).
            if state.show_current_pin
                && let Some(cur) = current_path.as_deref()
                && let Some(photo) = state.index.photos().iter().find(|p| p.path == cur)
            {
                let tip = projector.project(lon_lat(photo.lon, photo.lat)).to_pos2();
                if rect.contains(tip) {
                    draw_current_photo_pin(painter, tip);
                }
            }

            // Right-click menu bound to a snapshot of the hit bucket
            // taken on the right-press, so cursor drift onto a
            // neighboring pin while reaching for a menu item cannot
            // retarget the actions (egui owns popup placement/dismissal).
            if ui.input(|input| input.pointer.secondary_pressed()) {
                state.context_menu_suppressed = false;
                state.context_menu_target = pointer_pos
                    .filter(|pos| rect.contains(*pos))
                    .and_then(hit_bucket)
                    .map(|bi| buckets[bi].clone());
            }
            let hit_now = pointer_pos
                .filter(|pos| rect.contains(*pos))
                .and_then(hit_bucket);
            // The snapshot is the menu's bucket for its whole life; the
            // hit-under-cursor is only a fallback for the opening frame
            // (adopted into the snapshot below, so the menu does not
            // depend on the pointer staying over the bucket — reaching
            // for a menu item always leaves it). egui keeps its popup
            // only while `context_menu` is called every frame, so while
            // egui reports it open we must render it unconditionally.
            let menu_target = state
                .context_menu_target
                .clone()
                .or_else(|| hit_now.map(|bi| buckets[bi].clone()));
            let show_menu = crate::map::context_menu_should_show(
                state.context_menu_suppressed,
                menu_target.is_some(),
                response.context_menu_opened(),
                response.secondary_clicked(),
            );
            if show_menu && state.context_menu_target.is_none() {
                state.context_menu_target = menu_target.clone();
            }
            if show_menu && let Some(bucket) = menu_target {
                response.context_menu(|ui| {
                    let header = if bucket.photo_indices.len() == 1 {
                        state.index.photos()[bucket.photo_indices[0] as usize]
                            .path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string()
                    } else {
                        format!("{} photos at this spot", bucket.photo_indices.len())
                    };
                    ui.label(
                        egui::RichText::new(header)
                            .size(11.0)
                            .color(egui::Color32::from_gray(150)),
                    );
                    ui.separator();
                    if ui.button("Open in Google Maps").clicked() {
                        menu_action = Some((MenuAction::GoogleMaps, bucket.clone()));
                    }
                    if ui.button("Copy coordinates").clicked() {
                        menu_action = Some((MenuAction::CopyCoords, bucket.clone()));
                    }
                    if bucket.photo_indices.len() >= 2 {
                        let bucket_paths: Vec<PathBuf> = bucket
                            .photo_indices
                            .iter()
                            .map(|&i| state.index.photos()[i as usize].path.clone())
                            .collect();
                        // SAFETY: `nav_ptr_len` was captured from
                        // `self.nav` immediately before the widget; the
                        // listing storage cannot be mutated or reallocated
                        // while this synchronous closure runs (nav
                        // mutations occur in event/job handlers on this
                        // thread outside render_map, and the closure only
                        // touches MapState).
                        let nav_paths: &[PathBuf] =
                            unsafe { std::slice::from_raw_parts(nav_ptr_len.0, nav_ptr_len.1) };
                        let m = crate::map::scope_count(&bucket_paths, nav_paths);
                        let view_resp = ui.add_enabled(
                            m > 0,
                            egui::Button::new(egui::RichText::new(format!("View stack ({m})"))),
                        );
                        if view_resp.clicked() {
                            menu_action = Some((MenuAction::ViewStack, bucket.clone()));
                        }
                    }
                });
            }
            if state.context_menu_suppressed {
                state.context_menu_open = false;
            } else {
                // Sync with egui, but do not drop the snapshot just
                // because the popup is not open *yet*: on the
                // right-press frame egui has not opened it (that
                // happens on release), and clearing the target there
                // left the menu bound to the bucket under the cursor —
                // gone as soon as the pointer headed for an item.
                let is_open = response.context_menu_opened();
                let secondary_down = ui.input(|input| input.pointer.secondary_down());
                if crate::map::context_menu_target_expired(
                    state.context_menu_open,
                    is_open,
                    secondary_down,
                ) {
                    state.context_menu_target = None;
                }
                state.context_menu_open = is_open;
            }
        });

        // Drill-down queued by a hotspot click in Auto at zoom <= 11:
        // center on the bucket and zoom to 13.5 so the individual
        // badges fade in (markers_opacity is 1.0 there in Auto).
        if let Some(anchor) = drill_target {
            let (lat, lon) = mercator_to_latlon(anchor);
            state.center_on(lat, lon);
            let _ = state.memory.set_zoom(13.5);
        }

        if show_empty {
            egui::Area::new(egui::Id::unique("map-empty"))
                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .show(ui.ctx(), |ui| {
                    egui::Frame::NONE
                        .fill(egui::Color32::from_black_alpha(170))
                        .corner_radius(egui::CornerRadius::same(10))
                        .inner_margin(egui::Margin::symmetric(14, 8))
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new("No geotagged photos in this folder")
                                    .size(15.0),
                            );
                        });
                });
        }

        let mut attribution_clicked = false;
        if let Some(attribution) = attribution {
            egui::Area::new(egui::Id::unique("map-attribution"))
                .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-8.0, -8.0))
                .order(egui::Order::Foreground)
                .show(ui.ctx(), |ui| {
                    egui::Frame::NONE
                        .fill(egui::Color32::from_black_alpha(140))
                        .corner_radius(egui::CornerRadius::same(4))
                        .inner_margin(egui::Margin::symmetric(6, 3))
                        .show(ui, |ui| {
                            let resp = ui
                                .add(
                                    egui::Label::new(
                                        egui::RichText::new(attribution)
                                            .size(10.0)
                                            .color(egui::Color32::from_gray(190)),
                                    )
                                    .sense(egui::Sense::click()),
                                )
                                .on_hover_text("OpenStreetMap copyright")
                                .on_hover_cursor(egui::CursorIcon::PointingHand);
                            if resp.clicked() {
                                attribution_clicked = true;
                            }
                        });
                });
        }

        // Hover preview snapshot: clone everything the top-right card
        // (and the context-menu actions) need, then drop the state
        // borrow so the loader/`&mut self` calls below are free to run.
        struct HoverSnapshot {
            path: PathBuf,
            timestamp: i64,
            texture: Option<egui::TextureHandle>,
            stack_len: usize,
            index: usize,
            anchor_mercator: [f64; 2],
            photo_indices: Vec<u32>,
        }
        let hover_snapshot = state.hover.as_ref().and_then(|hover| {
            let path = hover.stack.get(hover.index)?.clone();
            // O(1) via the hover stack's own photo index (the linear
            // find is only a fallback for a stale stack/index pair).
            let photo = hover
                .photo_indices
                .get(hover.index)
                .and_then(|&i| state.index.photos().get(i as usize))
                .filter(|p| p.path.as_path() == path.as_path())
                .or_else(|| {
                    state
                        .index
                        .photos()
                        .iter()
                        .find(|p| p.path.as_path() == path.as_path())
                })?;
            Some(HoverSnapshot {
                texture: state.map_thumbs.get(&path).cloned(),
                timestamp: photo.timestamp,
                path,
                stack_len: hover.stack.len(),
                index: hover.index,
                anchor_mercator: hover.bucket_anchor,
                photo_indices: hover.photo_indices.clone(),
            })
        });
        let box_snapshot = state.box_paths.clone();
        let mut card_clicked: Option<PathBuf> = None;
        let wants_thumb = match &hover_snapshot {
            Some(snap)
                if snap.texture.is_none()
                    && state.hover_thumb_path.as_deref() != Some(snap.path.as_path())
                    && !state.map_thumbs.contains_key(&snap.path) =>
            {
                Some(snap.path.clone())
            }
            _ => None,
        };
        let menu_bucket = menu_action.as_ref().map(|(action, bucket)| {
            (
                match action {
                    MenuAction::GoogleMaps => 0,
                    MenuAction::CopyCoords => 1,
                    MenuAction::ViewStack => 2,
                },
                bucket.clone(),
            )
        });
        let menu_photo = menu_bucket.as_ref().and_then(|(kind, bucket)| {
            let photo = state.index.photos().get(bucket.photo_indices[0] as usize)?;
            Some((*kind, photo.lat, photo.lon))
        });
        // Last uses of `state` above end its borrow (NLL); request the
        // preview thumbnail through fresh field borrows.
        if let Some(path) = wants_thumb {
            let mut request = false;
            if let Some(mstate) = &mut self.map_state {
                mstate.thumb_wanted.insert(path.clone());
                mstate.hover_thumb_path = Some(path.clone());
                request = true;
            }
            if request && let Some(loader) = &self.loader {
                loader.request_map_thumb(&path, 2);
            }
        }

        // The hover card's rect dies with the hover stack, but the
        // context menu's lifetime is governed by egui's popup state
        // (synced in the map widget above), not by hover: tying the
        // two together also killed the menu mid-reach whenever the
        // hover snapshot happened to be absent.
        if hover_snapshot.is_none()
            && let Some(mstate) = &mut self.map_state
        {
            mstate.hover_card_rect = None;
        }

        // Hover preview card, fixed top-right (gpspix-style): hovering
        // only previews; clicking the dot (or the card) opens the photo.
        let mut card_rect: Option<egui::Rect> = None;
        // While a stack is pinned, the drawer owns the top-right slot;
        // the hover card is suppressed so pins can't hijack it.
        if let Some(snap) = &hover_snapshot
            && pinned_snapshot.is_none()
        {
            // Fixed-size card (see `hover_card_width`): thumbnails are
            // letterboxed into the fixed image area below instead of
            // sizing the card to their aspect ratio.
            let img_h = HOVER_CARD_IMG_H;
            let viewport_w = ui.ctx().viewport_rect().width();
            let card_w = hover_card_width(viewport_w);
            egui::Area::new(egui::Id::unique("map-hover-card"))
                .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-10.0, 38.0))
                .order(egui::Order::Foreground)
                .show(ui.ctx(), |ui| {
                    ui.set_width(card_w);
                    let frame_response = egui::Frame::NONE
                        .fill(egui::Color32::from_rgba_unmultiplied(24, 24, 30, 242))
                        .corner_radius(egui::CornerRadius::same(10))
                        .stroke(egui::Stroke::new(1.0, egui::Color32::from_white_alpha(28)))
                        .inner_margin(egui::Margin::symmetric(8, 8))
                        .show(ui, |ui| {
                            ui.set_width(card_w - 16.0);
                            let (rect, response) = ui.allocate_exact_size(
                                egui::vec2(card_w - 16.0, img_h),
                                egui::Sense::click(),
                            );
                            let painter = ui.painter();
                            painter.rect_filled(rect, 6.0, egui::Color32::from_rgb(30, 30, 36));
                            if let Some(texture) = &snap.texture {
                                let texture_size = texture.size_vec2();
                                let scale = ((rect.width() - 8.0) / texture_size.x.max(1.0))
                                    .min((rect.height() - 8.0) / texture_size.y.max(1.0))
                                    .min(1.0);
                                let draw_rect = egui::Rect::from_center_size(
                                    rect.center(),
                                    texture_size * scale,
                                );
                                painter.image(
                                    texture.id(),
                                    draw_rect,
                                    egui::Rect::from_min_max(
                                        egui::pos2(0.0, 0.0),
                                        egui::pos2(1.0, 1.0),
                                    ),
                                    egui::Color32::WHITE,
                                );
                            } else {
                                painter.text(
                                    rect.center(),
                                    egui::Align2::CENTER_CENTER,
                                    "Loading preview…",
                                    egui::FontId::proportional(12.0),
                                    egui::Color32::from_gray(170),
                                );
                            }
                            if response.clicked() {
                                card_clicked = Some(snap.path.clone());
                            }
                            let file_name = snap
                                .path
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .to_string();
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new(file_name)
                                        .size(12.0)
                                        .color(egui::Color32::WHITE),
                                );
                                if snap.stack_len > 1 {
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                egui::RichText::new(format!(
                                                    "{} / {}",
                                                    snap.index + 1,
                                                    snap.stack_len
                                                ))
                                                .size(11.0)
                                                .color(egui::Color32::from_gray(170)),
                                            );
                                        },
                                    );
                                }
                            });
                            ui.label(
                                egui::RichText::new(format_unix_datetime(snap.timestamp))
                                    .size(11.0)
                                    .color(egui::Color32::from_gray(170)),
                            );
                            // Reserve the hint row even for single-photo
                            // hovers so the card height never jumps.
                            if snap.stack_len > 1 {
                                ui.label(
                                    egui::RichText::new("← → cycle · click to expand")
                                        .size(10.0)
                                        .color(egui::Color32::from_gray(185)),
                                );
                            } else {
                                ui.label(egui::RichText::new("").size(10.0));
                            }
                        });
                    card_rect = Some(frame_response.response.rect);
                });
            if let Some(rect) = card_rect
                && let Some(mstate) = &mut self.map_state
            {
                mstate.hover_card_rect = Some(rect);
            }
        }

        // Box-selection action bar (top-center): total found, open the
        // in-folder subset in Photo mode as the navigation scope, copy
        // all paths (tree-wide), or clear the selection.
        if let Some(paths) = &box_snapshot {
            let scope_count = crate::map::scope_count(paths, self.nav_paths());
            let total = paths.len();
            egui::Area::new(egui::Id::unique("map-box-bar"))
                .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 38.0))
                .order(egui::Order::Foreground)
                .show(ui.ctx(), |ui| {
                    egui::Frame::NONE
                        .fill(egui::Color32::from_rgba_unmultiplied(24, 24, 30, 215))
                        .corner_radius(egui::CornerRadius::same(10))
                        .stroke(egui::Stroke::new(1.0, egui::Color32::from_white_alpha(28)))
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new(format!("{total} photos in selection"))
                                        .size(12.0)
                                        .color(egui::Color32::WHITE),
                                );
                                let view_button = ui.add_enabled(
                                    scope_count > 0,
                                    egui::Button::new(
                                        egui::RichText::new(format!(
                                            "View selection ({scope_count})"
                                        ))
                                        .size(12.0),
                                    )
                                    .fill(egui::Color32::from_white_alpha(14))
                                    .corner_radius(egui::CornerRadius::same(9))
                                    .min_size(egui::vec2(0.0, 24.0)),
                                );
                                if view_button.clicked() {
                                    box_action = Some(BoxBarAction::View);
                                }
                                let copy_button = ui.add_enabled(
                                    total > 0,
                                    egui::Button::new(egui::RichText::new("Copy paths").size(12.0))
                                        .fill(egui::Color32::from_white_alpha(14))
                                        .corner_radius(egui::CornerRadius::same(9))
                                        .min_size(egui::vec2(0.0, 24.0)),
                                );
                                if copy_button.clicked() {
                                    box_action = Some(BoxBarAction::Copy);
                                }
                                if timeline_button(ui, "Clear").clicked() {
                                    box_action = Some(BoxBarAction::Clear);
                                }
                            });
                        });
                });
        }

        match box_action {
            Some(BoxBarAction::View) => {
                if let Some(paths) = &box_snapshot {
                    self.open_scoped_map_selection(paths);
                }
            }
            Some(BoxBarAction::Copy) => {
                if let Some(paths) = &box_snapshot {
                    self.copy_map_selection(paths.clone());
                }
            }
            Some(BoxBarAction::Clear) => {
                if let Some(mstate) = &mut self.map_state {
                    mstate.box_paths = None;
                    mstate.box_bounds = None;
                }
            }
            None => {}
        }

        if let Some((kind, lat, lon)) = menu_photo {
            match kind {
                0 => self.open_map_gps(lat, lon),
                1 => self.copy_map_coordinates(lat, lon),
                _ => {}
            }
        }
        if let Some((2, bucket)) = &menu_bucket {
            self.open_pinned_stack(&bucket.photo_indices);
        }
        if attribution_clicked {
            self.open_osm_copyright();
        }
        let pin_from_card = card_clicked.is_some()
            && hover_snapshot
                .as_ref()
                .is_some_and(|snap| snap.stack_len >= 2);
        if pin_from_card && let Some(snap) = &hover_snapshot {
            if let Some(mstate) = &mut self.map_state {
                mstate.pinned_stack = Some(crate::map::PinnedStack {
                    anchor_mercator: snap.anchor_mercator,
                    photo_indices: snap.photo_indices.clone(),
                    reset_scroll: true,
                });
                mstate.hover = None;
            }
        } else if let Some(path) = card_clicked.or(clicked) {
            self.open_map_photo(path);
        }
        if include_choice.is_some() {
            self.restart_map_scan();
        }
    }

    /// Scope navigation to a pinned stack's in-current-folder photos
    /// and open the earliest such photo in Photo mode. No-op when the
    /// stack has no photos in the current folder.
    fn open_pinned_stack(&mut self, indices: &[u32]) {
        let paths: Vec<PathBuf> = match &self.map_state {
            Some(state) => indices
                .iter()
                .filter_map(|&i| state.index.photos().get(i as usize))
                .map(|photo| photo.path.clone())
                .collect(),
            None => return,
        };
        let scope = crate::map::scope_intersection(&paths, self.nav_paths());
        if scope.is_empty() {
            return;
        }
        self.apply_map_filter_scope(&paths);
        if let Some(first) = paths.iter().find(|path| scope.contains(path)) {
            let first = first.clone();
            self.open_map_photo(first);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::hover_card_width;

    #[test]
    fn hover_card_width_is_fixed_at_any_normal_viewport() {
        // The card must not resize with the hovered thumbnail's aspect
        // ratio; the only adjustment is the tiny-window safety clamp.
        assert_eq!(hover_card_width(1920.0), 280.0);
        assert_eq!(hover_card_width(1280.0), 280.0);
        assert_eq!(hover_card_width(800.0), 280.0);
        assert_eq!(hover_card_width(260.0), 240.0);
        assert_eq!(hover_card_width(100.0), 160.0);
    }
}
