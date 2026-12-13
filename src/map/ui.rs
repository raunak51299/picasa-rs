//! Map panel: walkers basemap, photo dots, hover highlight, click hand-off.
//! Everything renders inside the existing egui pass; screen↔geo conversion
//! goes through walkers' `Projector` so dots never drift from the tiles.

use std::path::PathBuf;

use walkers::{Map, Tiles as _, lon_lat};

use crate::app::{App, UiAction};
use crate::map::MapStatus;
use crate::map::spatial::{hover_radius_mercator, latlon_to_mercator};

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
                        ui.vertical(|ui| {
                            self.render_map(ui);
                        });
                    });
            });
        Vec::new()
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
