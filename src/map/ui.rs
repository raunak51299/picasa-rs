//! Map panel: walkers basemap, photo dots, hover highlight, click hand-off.
//! Everything renders inside the existing egui pass; screen↔geo conversion
//! goes through walkers' `Projector` so dots never drift from the tiles.

use std::path::PathBuf;

use walkers::{Map, Tiles as _, lon_lat};

use crate::app::{App, UiAction};
use crate::map::MapStatus;
use crate::map::spatial::{hover_radius_mercator, latlon_to_mercator, mercator_to_latlon};

fn timeline_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    ui.add(
        egui::Button::new(egui::RichText::new(label).size(12.0))
            .fill(egui::Color32::from_white_alpha(14))
            .corner_radius(egui::CornerRadius::same(9))
            .min_size(egui::vec2(0.0, 24.0)),
    )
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

fn status_text(status: &MapStatus, geotagged: usize) -> String {
    match status {
        MapStatus::Idle => "Ready".to_string(),
        MapStatus::Scanning { done, total } => {
            format!("Scanning photos… {done} / {total}")
        }
        MapStatus::Ready { scanned, .. } => {
            format!("{geotagged} geotagged photos ({scanned} scanned)")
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
    /// histogram background pans the axis window.
    fn render_timeline_panel(&mut self, ctx: &egui::Context) {
        let nav_paths = self.nav_path_list();
        let mut view_filtered: Option<Vec<PathBuf>> = None;
        egui::Area::new(egui::Id::unique("map-timeline"))
            .anchor(egui::Align2::LEFT_TOP, egui::vec2(10.0, 38.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                let Some(state) = &mut self.map_state else {
                    return;
                };
                let full = crate::map::timeline::full_range(&state.index);
                if full.1 <= full.0 {
                    return; // empty/degenerate: no panel
                }
                if state.time_range == (0, 0) {
                    state.time_range = full;
                }
                if state.timeline_view == (0, 0) {
                    state.timeline_view = full;
                }
                let view = state.timeline_view;
                let range = state.time_range;
                let view_span = (view.1 - view.0).max(1);
                let (bins, _) = state.timeline_data(view);
                let filtered: Vec<PathBuf> = state
                    .index
                    .query_viewport([0.0, 0.0], [1.0, 1.0], range)
                    .iter()
                    .map(|&i| state.index.photos()[i as usize].path.clone())
                    .collect();
                let scope_count = crate::map::scope_intersection(&filtered, &nav_paths).len();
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
                        let (rect, response) =
                            ui.allocate_exact_size(egui::vec2(bars_w, 44.0), egui::Sense::drag());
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
                        let max_count = bins.iter().copied().max().unwrap_or(1).max(1) as f32;
                        let bin_w = rect.width() / bins.len() as f32;
                        let axis_y = rect.bottom() - 8.0;
                        for (i, &count) in bins.iter().enumerate() {
                            if count == 0 {
                                continue;
                            }
                            let bin_start_ts = view.0 + (i as i64 * view_span) / bins.len() as i64;
                            let inside = bin_start_ts >= range.0 && bin_start_ts <= range.1;
                            let color = if inside {
                                egui::Color32::from_rgb(110, 165, 225)
                            } else {
                                egui::Color32::from_rgb(95, 100, 110)
                            };
                            let h = (axis_y - rect.top() - 2.0) * count as f32 / max_count;
                            let bar = egui::Rect::from_min_size(
                                egui::pos2(rect.min.x + i as f32 * bin_w, axis_y - h),
                                egui::vec2((bin_w - 1.0).max(1.0), h),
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
                                    egui::pos2(start_x - 3.0, axis_y - 6.0),
                                    egui::vec2(6.0, 12.0),
                                ),
                                2.0,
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
                                    egui::pos2(end_x - 3.0, axis_y - 6.0),
                                    egui::vec2(6.0, 12.0),
                                ),
                                2.0,
                                handle_color,
                            );
                        }

                        if response.drag_started()
                            && let Some(pos) = response.interact_pointer_pos()
                        {
                            let near_start = (pos.x - start_x).abs() <= 8.0;
                            let near_end = (pos.x - end_x).abs() <= 8.0;
                            // Grabbing an off-view edge (chevron side) starts
                            // setting that bound directly.
                            let near_left_edge = start_out && pos.x - rect.min.x <= 8.0;
                            let near_right_edge = end_out && rect.right() - pos.x <= 8.0;
                            state.timeline_drag = Some(if near_left_edge {
                                crate::map::timeline::TimelineDrag::Start
                            } else if near_right_edge {
                                crate::map::timeline::TimelineDrag::End
                            } else if near_start
                                && (!near_end || (pos.x - start_x).abs() <= (pos.x - end_x).abs())
                            {
                                crate::map::timeline::TimelineDrag::Start
                            } else if near_end {
                                crate::map::timeline::TimelineDrag::End
                            } else {
                                crate::map::timeline::TimelineDrag::Pan {
                                    grab_ts: ts_at(pos),
                                }
                            });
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
                                view_filtered = Some(filtered.clone());
                            }
                        });
                    });
                // Wheel over the whole panel zooms the axis (consumed
                // here, before the map widget renders and sees it).
                if ui.rect_contains_pointer(ui.min_rect()) {
                    let delta =
                        ui.input_mut(|input| std::mem::take(&mut input.smooth_scroll_delta));
                    if delta.y != 0.0
                        && let Some(pos) = ui.input(|input| input.pointer.latest_pos())
                        && hist_rect != egui::Rect::NOTHING
                    {
                        let f = ((pos.x - hist_rect.min.x) / hist_rect.width()).clamp(0.0, 1.0);
                        let center_ts = view.0 + (f * view_span as f32) as i64;
                        state.timeline_view = crate::map::timeline::zoom_axis(
                            view,
                            full,
                            center_ts,
                            crate::map::timeline::wheel_factor(delta.y),
                        );
                        state.hover = None;
                    }
                }
            });
        if let Some(filtered) = view_filtered {
            self.apply_map_filter_scope(&filtered);
        }
    }

    fn render_map(&mut self, ui: &mut egui::Ui) {
        // Consume a queued center target and build tiles (first render only)
        // before borrowing state for the widget.
        {
            let ctx = ui.ctx().clone();
            let Some(state) = &mut self.map_state else {
                ui.label("Map unavailable");
                return;
            };
            if let Some((lat, lon)) = state.pending_center.take() {
                state.center_on(lat, lon);
                if state.memory.zoom() < 10.0 {
                    let _ = state.memory.set_zoom(13.0);
                }
            }
            if (state.my_position.is_none() || state.fallback_center)
                && let Some(first) = state.index.photos().first()
            {
                let (lat, lon) = (first.lat, first.lon);
                state.center_on(lat, lon);
                state.fallback_center = false;
                if state.memory.zoom() < 10.0 {
                    let _ = state.memory.set_zoom(13.0);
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
                state.ensure_tiles(&ctx, &dir);
            }
        }

        let Some(state) = &self.map_state else {
            return;
        };
        let (include_now, status) = (
            state.include_subfolders,
            status_text(&state.status, state.index.len()),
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

        let current_path = self.nav_current_path();
        let target_format = self.renderer.as_ref().map(|r| r.surface_format());
        let Some(state) = &mut self.map_state else {
            return;
        };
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
        }
        enum BoxBarAction {
            View,
            Copy,
            Clear,
        }
        let mut box_action: Option<BoxBarAction> = None;
        let mut menu_action: Option<(MenuAction, PathBuf)> = None;
        let mut clicked: Option<PathBuf> = None;
        let suppress_pan = state.box_drag.is_some() || ui.input(|input| input.modifiers.shift);
        let map_widget = Map::new(
            Some(tiles as &mut dyn walkers::Tiles),
            &mut state.memory,
            my_position,
        )
        .zoom_with_ctrl(false);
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
            let visible = state.index.query_viewport(min, max, state.time_range);

            // Density heatmap between tiles and dots; skipped entirely
            // once zoomed in past the crossfade (opacity 0 at z>=16).
            let opacity = crate::map::heatmap::zoom_opacity(projector.zoom());
            if opacity > 0.0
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
                            max_density: crate::map::heatmap::estimate_dmax(visible.len()),
                            opacity,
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

            // Hover stack (nearest within ~12 px), index preserved while
            // the stack identity is unchanged. While the pointer is over
            // the preview card or a context menu is open, the stack is
            // kept alive instead of being re-queried/cleared.
            let pointer_pos = ui.input(|input| input.pointer.latest_pos());
            let over_card = pointer_pos.is_some_and(|pos| {
                state
                    .hover_card_rect
                    .is_some_and(|card_rect| card_rect.contains(pos))
            });
            if state.box_drag.is_none()
                && !over_card
                && let Some(pos) = response.hover_pos().filter(|pos| rect.contains(*pos))
            {
                let geo = projector.unproject(pos.to_vec2());
                let point = latlon_to_mercator(geo.y(), geo.x());
                let radius = hover_radius_mercator(min, max, rect.width(), 12.0);
                let stack: Vec<PathBuf> = state
                    .index
                    .query_nearest_stack(point, radius, state.time_range)
                    .into_iter()
                    .map(|i| state.index.photos()[i as usize].path.clone())
                    .collect();
                if stack.is_empty() {
                    // Grace frames: keep the last stack briefly while
                    // the pointer travels (e.g. dot -> top-right card).
                    state.hover_miss_frames = state.hover_miss_frames.saturating_add(1);
                    if state.hover_miss_frames > 90 {
                        state.hover = None;
                    }
                } else {
                    state.hover_miss_frames = 0;
                    let keep = match &state.hover {
                        Some(hover) if hover.stack == stack => hover.index.min(stack.len() - 1),
                        _ => 0,
                    };
                    state.hover = Some(crate::map::HoverState { stack, index: keep });
                }
            } else if state.box_drag.is_none() {
                if over_card || state.context_menu_open {
                    state.hover_miss_frames = 0;
                } else {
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
            if down {
                if state.click_press.is_none() {
                    state.click_press = press_origin;
                }
            } else if !boxed
                && let Some(origin) = state.click_press.take()
                && let (Some(release), Some(hover)) = (interact_pos, &state.hover)
                && origin.distance(release) < 5.0
                && rect.contains(release)
            {
                clicked = Some(hover.stack[hover.index].clone());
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

            // Photo dots at projector-exact positions.
            let painter = ui.painter();
            let stride = if visible.len() > 4000 {
                visible.len() / 4000 + 1
            } else {
                1
            };
            for (n, &idx) in visible.iter().enumerate() {
                if n % stride != 0 {
                    continue;
                }
                let photo = &state.index.photos()[idx as usize];
                let center = projector.project(lon_lat(photo.lon, photo.lat)).to_pos2();
                if !rect.contains(center) {
                    continue;
                }
                painter.circle_filled(center, 4.5, egui::Color32::from_rgb(24, 24, 28));
                painter.circle_stroke(center, 4.5, egui::Stroke::new(1.4, egui::Color32::WHITE));
                if current_path.as_deref() == Some(photo.path.as_path()) {
                    painter.circle_stroke(
                        center,
                        9.0,
                        egui::Stroke::new(2.0, egui::Color32::from_rgb(88, 166, 255)),
                    );
                }
            }
            // Hover ring on the displayed photo.
            if let Some(hover) = &state.hover
                && let Some(path) = hover.stack.get(hover.index)
                && let Some(photo) = state.index.photos().iter().find(|p| &p.path == path)
            {
                let center = projector.project(lon_lat(photo.lon, photo.lat)).to_pos2();
                if rect.contains(center) {
                    // Bright double ring so the hovered pin is unmistakable
                    // against busy basemap tiles (matches the preview card).
                    painter.circle_stroke(
                        center,
                        13.5,
                        egui::Stroke::new(2.5, egui::Color32::from_rgb(0, 210, 255)),
                    );
                    painter.circle_stroke(
                        center,
                        10.5,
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

            // Right-click menu bound to a snapshot of the displayed
            // photo taken on the right-press, so cursor drift onto a
            // neighboring dot while reaching for a menu item cannot
            // retarget the actions (egui owns popup placement/dismissal).
            if ui.input(|input| input.pointer.secondary_pressed()) {
                state.context_menu_target = state
                    .hover
                    .as_ref()
                    .and_then(|hover| hover.stack.get(hover.index).cloned());
            }
            let displayed = state
                .hover
                .as_ref()
                .and_then(|hover| hover.stack.get(hover.index).cloned());
            let menu_target = if state.context_menu_open {
                state.context_menu_target.clone().or(displayed)
            } else {
                state
                    .context_menu_target
                    .clone()
                    .filter(|_| displayed.is_some())
                    .or(displayed)
            };
            if let Some(target_path) = menu_target {
                response.context_menu(|ui| {
                    let header = target_path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string();
                    ui.label(
                        egui::RichText::new(header)
                            .size(11.0)
                            .color(egui::Color32::from_gray(150)),
                    );
                    ui.separator();
                    if ui.button("Open in Google Maps").clicked() {
                        menu_action = Some((MenuAction::GoogleMaps, target_path.clone()));
                    }
                    if ui.button("Copy coordinates").clicked() {
                        menu_action = Some((MenuAction::CopyCoords, target_path.clone()));
                    }
                });
            }
            state.context_menu_open = response.context_menu_opened();
            if !state.context_menu_open {
                state.context_menu_target = None;
            }
        });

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
        }
        let hover_snapshot = state.hover.as_ref().and_then(|hover| {
            let path = hover.stack.get(hover.index)?.clone();
            let photo = state
                .index
                .photos()
                .iter()
                .find(|p| p.path.as_path() == path.as_path())?;
            Some(HoverSnapshot {
                texture: state.map_thumbs.get(&path).cloned(),
                timestamp: photo.timestamp,
                path,
                stack_len: hover.stack.len(),
                index: hover.index,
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
        let menu_photo = menu_action.as_ref().and_then(|(action, path)| {
            let photo = state
                .index
                .photos()
                .iter()
                .find(|p| p.path.as_path() == path.as_path())?;
            Some((
                match action {
                    MenuAction::GoogleMaps => 0,
                    MenuAction::CopyCoords => 1,
                },
                photo.lat,
                photo.lon,
            ))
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

        if hover_snapshot.is_none()
            && let Some(mstate) = &mut self.map_state
        {
            mstate.hover_card_rect = None;
            mstate.context_menu_open = false;
            mstate.context_menu_target = None;
        }

        // Hover preview card, fixed top-right (gpspix-style): hovering
        // only previews; clicking the dot (or the card) opens the photo.
        let mut card_rect: Option<egui::Rect> = None;
        if let Some(snap) = &hover_snapshot {
            // Card width follows the thumbnail aspect at a fixed image
            // height, so portrait photos don't sit narrow inside a wide
            // empty box (and landscape ones fill the card).
            let img_h = 200.0;
            let img_w = match &snap.texture {
                Some(texture) => {
                    let size = texture.size_vec2();
                    (img_h * (size.x.max(1.0) / size.y.max(1.0))).clamp(150.0, 300.0)
                }
                None => 264.0,
            };
            let viewport_w = ui.ctx().viewport_rect().width();
            let card_w = (img_w + 16.0).clamp(160.0, (viewport_w - 20.0).max(160.0));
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
                            if snap.stack_len > 1 {
                                ui.label(
                                    egui::RichText::new("← → cycle photos")
                                        .size(10.0)
                                        .color(egui::Color32::from_gray(185)),
                                );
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

        // Box-selection action bar (top-center): total found, view the
        // in-folder subset as the navigation scope, copy all paths
        // (tree-wide), or clear the selection.
        if let Some(paths) = &box_snapshot {
            let nav_paths = self.nav_path_list();
            let scope_count = crate::map::scope_intersection(paths, &nav_paths).len();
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
                    self.apply_map_filter_scope(paths);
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
                _ => self.copy_map_coordinates(lat, lon),
            }
        }
        if attribution_clicked {
            self.open_osm_copyright();
        }
        if let Some(path) = card_clicked.or(clicked) {
            self.open_map_photo(path);
        }
        if include_choice.is_some() {
            self.restart_map_scan();
        }
    }
}
