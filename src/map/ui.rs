//! Map panel: walkers basemap, photo dots, hover highlight, click hand-off.
//! Everything renders inside the existing egui pass; screen↔geo conversion
//! goes through walkers' `Projector` so dots never drift from the tiles.

use std::path::PathBuf;

use walkers::{Map, Tiles as _, lon_lat};

use crate::app::{App, UiAction};
use crate::map::MapStatus;
use crate::map::spatial::{hover_radius_mercator, latlon_to_mercator};

fn timeline_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    ui.add(
        egui::Button::new(egui::RichText::new(label).size(12.0))
            .fill(egui::Color32::from_white_alpha(14))
            .corner_radius(egui::CornerRadius::same(9))
            .min_size(egui::vec2(0.0, 24.0)),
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
                        // Green slider handles on the axis (gpspix-style).
                        for hx in [start_x, end_x] {
                            painter.rect_filled(
                                egui::Rect::from_min_size(
                                    egui::pos2(hx - 3.0, axis_y - 6.0),
                                    egui::vec2(6.0, 12.0),
                                ),
                                2.0,
                                egui::Color32::from_rgb(64, 210, 110),
                            );
                        }

                        if response.drag_started()
                            && let Some(pos) = response.interact_pointer_pos()
                        {
                            let near_start = (pos.x - start_x).abs() <= 8.0;
                            let near_end = (pos.x - end_x).abs() <= 8.0;
                            state.timeline_drag = Some(
                                if near_start
                                    && (!near_end
                                        || (pos.x - start_x).abs() <= (pos.x - end_x).abs())
                                {
                                    crate::map::timeline::TimelineDrag::Start
                                } else if near_end {
                                    crate::map::timeline::TimelineDrag::End
                                } else {
                                    crate::map::timeline::TimelineDrag::Pan {
                                        grab_ts: ts_at(pos),
                                    }
                                },
                            );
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
                                    .color(egui::Color32::from_gray(170)),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        egui::RichText::new(crate::info::format_unix_date(view.1))
                                            .size(11.0)
                                            .color(egui::Color32::from_gray(170)),
                                    );
                                },
                            );
                        });
                        ui.label(
                            egui::RichText::new(format!(
                                "{}..{} · {scope_count} shown",
                                crate::info::format_unix_date(range.0),
                                crate::info::format_unix_date(range.1),
                            ))
                            .size(11.0)
                            .color(egui::Color32::from_gray(170)),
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
        let attribution = state
            .tiles
            .as_ref()
            .filter(|tiles| !tiles.attribution().text.is_empty())
            .map(|tiles| tiles.attribution().text.to_string());
        let show_empty = matches!(state.status, MapStatus::Ready { .. }) && state.index.is_empty();
        let mut include_choice: Option<bool> = None;
        ui.horizontal(|ui| {
            let mut include = include_now;
            if ui.checkbox(&mut include, "Include subfolders").changed() {
                include_choice = Some(include);
            }
            ui.label(status);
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
        let mut clicked: Option<PathBuf> = None;
        Map::new(
            Some(tiles as &mut dyn walkers::Tiles),
            &mut state.memory,
            my_position,
        )
        .zoom_with_ctrl(false)
        .show(ui, |ui, response, projector, _memory| {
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
            // the stack identity is unchanged.
            if let Some(pos) = response.hover_pos().filter(|pos| rect.contains(*pos)) {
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
                    state.hover = None;
                } else {
                    let keep = match &state.hover {
                        Some(hover) if hover.stack == stack => hover.index.min(stack.len() - 1),
                        _ => 0,
                    };
                    state.hover = Some(crate::map::HoverState { stack, index: keep });
                }
            } else if state.box_drag.is_none() {
                state.hover = None;
            }

            // Click = press/release within 5 px (a pan drag must not open).
            let (down, press_origin, interact_pos) = ui.input(|input| {
                (
                    input.pointer.primary_down(),
                    input.pointer.press_origin(),
                    input.pointer.interact_pos(),
                )
            });
            if down {
                if state.click_press.is_none() {
                    state.click_press = press_origin;
                }
            } else if let Some(origin) = state.click_press.take()
                && let (Some(release), Some(hover)) = (interact_pos, &state.hover)
                && origin.distance(release) < 5.0
                && rect.contains(release)
            {
                clicked = Some(hover.stack[hover.index].clone());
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
                    painter.circle_stroke(
                        center,
                        11.0,
                        egui::Stroke::new(2.0, egui::Color32::from_rgb(255, 214, 64)),
                    );
                }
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
                            ui.label(
                                egui::RichText::new(attribution)
                                    .size(10.0)
                                    .color(egui::Color32::from_gray(190)),
                            );
                        });
                });
        }

        if let Some(path) = clicked {
            self.open_map_photo(path);
        }
        if include_choice.is_some() {
            self.restart_map_scan();
        }
    }
}
