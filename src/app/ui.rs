//! HUD, filmstrip, help, and error overlays.

use std::time::{Duration, Instant};

use crate::preferences::WindowedBackdrop;

use super::filmstrip::{
    controls_bottom_offset, filmstrip_width, thumb_spacing, thumb_stride, thumb_tile, visible_range,
};
use super::{
    ARROW_CLICK_PAD, ARROW_EDGE_OFFSET, ARROW_HIT_MARGIN, ARROW_SIZE, App, CAPTION_BUTTON_WIDTH,
    SettingsTab, TITLE_BAR_HEIGHT, UiAction, truncate,
};

impl App {
    pub(super) fn build_ui(&mut self, ctx: &egui::Context) -> Vec<UiAction> {
        if self.view_mode == super::ViewMode::Map {
            self.help_visible = false;
            self.toast_visible = false;
            return self.build_map_area(ctx);
        }
        let mut actions = Vec::new();
        let now = Instant::now();
        let screen = ctx.viewport_rect();
        let screen_size = screen.size();
        let Some(current_path) = self.nav.current_path().map(|path| path.to_path_buf()) else {
            return actions;
        };
        let current_index = self.nav.current();
        let windowed = self
            .window
            .as_ref()
            .is_some_and(|window| window.fullscreen().is_none());
        let loading =
            self.current_photo().is_none() && !self.failed_full.contains_key(&current_path);
        let error = self.failed_full.get(&current_path).cloned();
        let show_help = now < self.show_help_until;
        let toast = self
            .toast
            .as_ref()
            .filter(|toast| now < toast.until)
            .map(|toast| toast.text.clone());
        // Remember what this frame shows so `about_to_wait` can request the
        // single redraw that removes each overlay when it expires.
        self.help_visible = show_help;
        self.toast_visible = toast.is_some();
        let deletion = self.pending_delete.as_ref().map(|path| {
            path.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string()
        });
        let show_controls = self.hud_alpha > 0.01;

        // The windowed caption is always visible (like a native title
        // bar) but transparent, so it blends with the backdrop.
        if windowed {
            let title = format!(
                "{} — picasa-rs",
                current_path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
            );
            title_bar(ctx, &title, screen_size.x, &mut actions);
        }

        if show_controls {
            let alpha = self.hud_alpha;
            // Clear the filmstrip's top edge when it is shown (the edge
            // grows with the thumb scale); hidden, the offset stays at
            // its historical value so the bar does not reflow.
            let filmstrip_shown = self.preferences.show_filmstrip && !self.nav.is_empty();
            let bottom_offset =
                controls_bottom_offset(self.preferences.filmstrip_thumb_scale, filmstrip_shown);
            let photo = self.current_photo();
            let file_name = current_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let dimensions = photo
                .map(|photo| format!("{} × {}", photo.display_width, photo.display_height))
                .unwrap_or_else(|| "—".to_string());
            let zoom = if self.camera.has_image() {
                format!("{:.0}%", self.camera.zoom_percent())
            } else {
                "—".to_string()
            };
            let rotation = self.camera.rotation_degrees();
            let index_label = format!("{} / {}", current_index + 1, self.nav.len());

            egui::Area::new(egui::Id::unique("controls"))
                .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -bottom_offset))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    egui::Frame::NONE
                        .fill(egui::Color32::from_rgba_unmultiplied(
                            24,
                            25,
                            28,
                            (226.0 * alpha) as u8,
                        ))
                        .stroke(egui::Stroke::new(
                            1.0,
                            egui::Color32::from_white_alpha((31.0 * alpha) as u8),
                        ))
                        .shadow(egui::Shadow {
                            offset: [0, 4],
                            blur: 18,
                            spread: 0,
                            color: egui::Color32::from_black_alpha((110.0 * alpha) as u8),
                        })
                        .corner_radius(egui::CornerRadius::same(12))
                        .inner_margin(egui::Margin::symmetric(14, 8))
                        .show(ui, |ui| {
                            ui.set_opacity(alpha);
                            // In a photo-sized window the single HUD row can be
                            // wider than the window. Wrap it instead of letting
                            // the edges clip.
                            ui.set_max_width((ctx.content_rect().width() - 40.0).max(200.0));
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.horizontal_wrapped(|ui| {
                                hud_icon_glyph(ui, HudIcon::Image, egui::Color32::from_gray(190));
                                hud_name(
                                    ui,
                                    &file_name,
                                    hud_metadata_name_width(ui, &dimensions, &index_label),
                                );
                                hud_muted_text(ui, &dimensions);
                                hud_muted_text(ui, "•");
                                hud_muted_text(ui, &index_label);
                                hud_divider(ui);

                                // Playback and interval controls live in the
                                // panel this button opens, not on the bar.
                                if hud_icon_button(ui, HudIcon::Play, "Slideshow (S or Space)")
                                    .clicked()
                                {
                                    actions.push(UiAction::ToggleSlideshowPanel);
                                }
                                hud_divider(ui);

                                if hud_icon_button(ui, HudIcon::Minus, "Zoom out (−)").clicked() {
                                    actions.push(UiAction::ZoomOut);
                                }

                                let (min_zoom, max_zoom) = if self.camera.has_image() {
                                    (
                                        (self.camera.min_scale * 100.0).max(1.0),
                                        (self.camera.max_scale * 100.0).max(2.0),
                                    )
                                } else {
                                    (10.0, 400.0)
                                };
                                let zoom_value = if self.camera.has_image() {
                                    self.camera.zoom_percent().clamp(min_zoom, max_zoom)
                                } else {
                                    100.0
                                };
                                if let Some(value) =
                                    hud_zoom_slider(ui, zoom_value, min_zoom, max_zoom)
                                {
                                    actions.push(UiAction::SetZoom(value / 100.0));
                                }

                                if hud_icon_button(ui, HudIcon::Plus, "Zoom in (+)").clicked() {
                                    actions.push(UiAction::ZoomIn);
                                }
                                hud_value_pill(ui, &zoom);

                                let actual_size = self.camera.has_image()
                                    && !self.camera.fit_mode
                                    && (self.camera.zoom_percent() - 100.0).abs() < 0.5;
                                match hud_segmented(
                                    ui,
                                    "bar-fit",
                                    38.0,
                                    [("Fit", "Fit to window (0)"), ("1:1", "Actual size (1)")],
                                    if self.camera.fit_mode {
                                        Some(0)
                                    } else if actual_size {
                                        Some(1)
                                    } else {
                                        None
                                    },
                                ) {
                                    Some(0) => actions.push(UiAction::Fit),
                                    Some(_) => actions.push(UiAction::ActualSize),
                                    None => {}
                                }
                                let rotation_hint = if rotation == 0 {
                                    String::new()
                                } else {
                                    format!(" — now {rotation}°")
                                };
                                if hud_icon_button(
                                    ui,
                                    HudIcon::RotateCcw,
                                    &format!(
                                        "Rotate counter-clockwise (L, session only){rotation_hint}"
                                    ),
                                )
                                .clicked()
                                {
                                    actions.push(UiAction::RotateView(false));
                                }
                                if hud_icon_button(
                                    ui,
                                    HudIcon::RotateCw,
                                    &format!("Rotate clockwise (R, session only){rotation_hint}"),
                                )
                                .clicked()
                                {
                                    actions.push(UiAction::RotateView(true));
                                }
                                hud_divider(ui);
                                if let Some(scope) = &self.map_scope {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "Map filter: {} photos",
                                            scope.len()
                                        ))
                                        .size(12.0)
                                        .color(egui::Color32::from_rgb(88, 166, 255)),
                                    );
                                    if small_button(ui, "Clear").clicked() {
                                        actions.push(UiAction::ClearMapFilter);
                                    }
                                    hud_divider(ui);
                                }
                                if hud_icon_button(ui, HudIcon::Pin, "Map (M)").clicked() {
                                    actions.push(UiAction::ToggleMap);
                                }
                                if hud_icon_button(ui, HudIcon::Share, "Share (C)").clicked() {
                                    actions.push(UiAction::ToggleShare);
                                }
                                if hud_icon_button(ui, HudIcon::Info, "Info (I)").clicked() {
                                    actions.push(UiAction::ToggleInfo);
                                }
                                if hud_icon_button(ui, HudIcon::Gear, "Settings").clicked() {
                                    actions.push(UiAction::ToggleSettings);
                                }
                                hud_divider(ui);
                                if hud_pill_button(
                                    ui,
                                    HudIcon::Trash,
                                    "Delete",
                                    0.0,
                                    HudButtonStyle::Destructive,
                                )
                                .on_hover_text("Delete (Del)")
                                .clicked()
                                {
                                    actions.push(UiAction::Delete);
                                }
                            });
                        });
                });
        }

        let close_alpha = self.hud_alpha;
        if !windowed && close_alpha > 0.01 {
            egui::Area::new(egui::Id::unique("viewer-close"))
                .anchor(egui::Align2::RIGHT_TOP, egui::Vec2::ZERO)
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    // A quarter disc tucked into the top-right corner, with a
                    // cross centred in it.
                    const SIZE: f32 = 58.0;
                    let (rect, response) =
                        ui.allocate_exact_size(egui::vec2(SIZE, SIZE), egui::Sense::click());
                    let pointer_inside = response
                        .hover_pos()
                        .is_some_and(|pos| (pos - rect.right_top()).length() <= SIZE);
                    let response = response.on_hover_text("Close viewer");
                    let fill_alpha = if pointer_inside { 205.0 } else { 160.0 };
                    let fill = egui::Color32::from_black_alpha((fill_alpha * close_alpha) as u8);
                    let painter = ui.painter().with_clip_rect(rect);
                    painter.circle_filled(rect.right_top(), SIZE, fill);

                    let center = rect.right_top() + egui::vec2(-SIZE * 0.42, SIZE * 0.42);
                    let arm = 10.0;
                    let stroke = egui::Stroke::new(
                        2.0,
                        egui::Color32::from_white_alpha((235.0 * close_alpha) as u8),
                    );
                    painter.line_segment(
                        [
                            center + egui::vec2(-arm, -arm),
                            center + egui::vec2(arm, arm),
                        ],
                        stroke,
                    );
                    painter.line_segment(
                        [
                            center + egui::vec2(-arm, arm),
                            center + egui::vec2(arm, -arm),
                        ],
                        stroke,
                    );

                    let clicked_inside = response.clicked()
                        && response
                            .interact_pointer_pos()
                            .is_some_and(|pos| (pos - rect.right_top()).length() <= SIZE);
                    if clicked_inside {
                        actions.push(UiAction::Close);
                    }
                });
        }

        // The filmstrip shares the control bar's fade so both disappear
        // together after the pointer goes idle.
        let filmstrip_alpha = self.hud_alpha;
        if self.preferences.show_filmstrip && !self.nav.is_empty() && filmstrip_alpha > 0.01 {
            let alpha = filmstrip_alpha;
            let mut scroll_to_current = self.scroll_filmstrip;
            let count = self.nav.len();
            // Display scale only: thumbnails are decoded at a fixed size
            // by the loader, egui draws them into scaled rects.
            let thumb_scale = self.preferences.filmstrip_thumb_scale;
            let tile_size = thumb_tile(thumb_scale);
            let spacing = thumb_spacing(thumb_scale);
            let stride = thumb_stride(thumb_scale);
            let content_width = filmstrip_width(count, thumb_scale);
            let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
            let mut visible = None;

            egui::Area::new(egui::Id::unique("filmstrip"))
                .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -12.0))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    egui::Frame::NONE
                        .fill(egui::Color32::from_black_alpha((180.0 * alpha) as u8))
                        .stroke(egui::Stroke::new(
                            1.0,
                            egui::Color32::from_white_alpha((18.0 * alpha) as u8),
                        ))
                        .corner_radius(egui::CornerRadius::same(16))
                        .inner_margin(egui::Margin::symmetric(9, 7))
                        .show(ui, |ui| {
                            ui.set_opacity(alpha);
                            ui.spacing_mut().item_spacing = egui::vec2(spacing, 0.0);
                            let output = egui::ScrollArea::horizontal()
                                .id_salt("filmstrip_scroll")
                                .scroll_bar_visibility(
                                    egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                                )
                                .scroll_source(egui::scroll_area::ScrollSource::ALL)
                                .on_hover_cursor(egui::CursorIcon::Grab)
                                .on_drag_cursor(egui::CursorIcon::Grabbing)
                                .max_height(tile_size + 10.0 * thumb_scale)
                                .show_viewport(ui, |ui, viewport| {
                                    ui.set_min_size(egui::vec2(content_width, tile_size));
                                    let origin = ui.max_rect().min;
                                    let range = visible_range(viewport, count, thumb_scale);

                                    for index in range.clone() {
                                        let Some(path) = self.nav.path(index) else {
                                            continue;
                                        };
                                        let selected = index == current_index;
                                        let rect = egui::Rect::from_min_size(
                                            origin + egui::vec2(index as f32 * stride, 0.0),
                                            egui::vec2(tile_size, tile_size),
                                        );
                                        let response = ui.interact(
                                            rect,
                                            ui.make_persistent_id(("filmstrip_thumb", index)),
                                            egui::Sense::click(),
                                        );

                                        if let Some(texture) = self.thumbs.get(path) {
                                            let texture_size = texture.size_vec2();
                                            let fit_scale = (tile_size / texture_size.x.max(1.0))
                                                .min(tile_size / texture_size.y.max(1.0))
                                                .min(1.0);
                                            let draw_size = texture_size * fit_scale;
                                            let draw_rect = egui::Rect::from_center_size(
                                                rect.center(),
                                                draw_size,
                                            );
                                            ui.painter().image(
                                                texture.id(),
                                                draw_rect,
                                                uv,
                                                egui::Color32::WHITE,
                                            );
                                        } else {
                                            ui.painter().rect_filled(
                                                rect,
                                                6.0,
                                                egui::Color32::from_gray(28),
                                            );
                                            let extension = path
                                                .extension()
                                                .and_then(|extension| extension.to_str())
                                                .unwrap_or("?")
                                                .to_uppercase();
                                            ui.painter().text(
                                                rect.center(),
                                                egui::Align2::CENTER_CENTER,
                                                extension,
                                                egui::FontId::proportional(9.0),
                                                egui::Color32::from_gray(105),
                                            );
                                        }

                                        if selected {
                                            // Inside, not Outside: the
                                            // expanded rect already sits
                                            // 1pt past the tile, so an
                                            // outside stroke reached 3pt
                                            // past it and crossed the
                                            // filmstrip pill's rounded
                                            // corners at the strip ends
                                            // (1-2 photo folders), looking
                                            // cut off. Inside keeps the
                                            // ring within +1pt of the tile.
                                            ui.painter().rect_stroke(
                                                rect.expand(1.0),
                                                7.0,
                                                egui::Stroke::new(
                                                    2.0,
                                                    egui::Color32::from_rgb(118, 186, 255),
                                                ),
                                                egui::StrokeKind::Inside,
                                            );
                                        } else if response.hovered() {
                                            ui.painter().rect_stroke(
                                                rect,
                                                6.0,
                                                egui::Stroke::new(
                                                    1.0,
                                                    egui::Color32::from_white_alpha(55),
                                                ),
                                                egui::StrokeKind::Inside,
                                            );
                                        }

                                        if response.clicked() {
                                            actions.push(UiAction::Navigate(index));
                                        }

                                        let name = path
                                            .file_name()
                                            .unwrap_or_default()
                                            .to_string_lossy()
                                            .to_string();
                                        response.on_hover_text(name);
                                    }

                                    if scroll_to_current {
                                        let current_rect = egui::Rect::from_min_size(
                                            origin + egui::vec2(current_index as f32 * stride, 0.0),
                                            egui::vec2(tile_size, tile_size),
                                        );
                                        ui.scroll_to_rect(current_rect, Some(egui::Align::Center));
                                        scroll_to_current = false;
                                    }

                                    range
                                });
                            visible = Some(output.inner);
                        });
                });

            self.scroll_filmstrip = scroll_to_current;
            if let Some(range) = visible {
                self.update_thumb_viewport(range);
            }
        }

        // Previous/next edge arrows: the on-screen equivalent of browsing
        // with the arrow keys. They fade on their own 2s timer
        // (`arrow_alpha`). The allocated rect carries an invisible
        // absorption margin around the circle: egui consuming presses
        // anywhere in it keeps near-misses in the dimmed margin from
        // starting a pan or dropping fullscreen into windowed mode,
        // while only clicks within the tight circle (+4px pad) page.
        if nav_arrows_visible(
            self.nav.len(),
            self.arrow_alpha,
            self.show_settings || self.show_info || self.show_share,
        ) {
            let alpha = self.arrow_alpha;
            // The offset positions the *expanded* rect so the visible
            // circle keeps its original inset from the screen edge.
            let inset = ARROW_EDGE_OFFSET - ARROW_HIT_MARGIN;
            for (id, anchor, offset, points_left, hover, action) in [
                (
                    "viewer-previous",
                    egui::Align2::LEFT_CENTER,
                    egui::vec2(inset, 0.0),
                    true,
                    "Previous photo (Left arrow)",
                    UiAction::Previous,
                ),
                (
                    "viewer-next",
                    egui::Align2::RIGHT_CENTER,
                    egui::vec2(-inset, 0.0),
                    false,
                    "Next photo (Right arrow)",
                    UiAction::Next,
                ),
            ] {
                egui::Area::new(egui::Id::unique(id))
                    .anchor(anchor, offset)
                    .order(egui::Order::Foreground)
                    .show(ctx, |ui| {
                        let outer = ARROW_SIZE + ARROW_HIT_MARGIN * 2.0;
                        let (rect, response) =
                            ui.allocate_exact_size(egui::vec2(outer, outer), egui::Sense::click());
                        let center = rect.center();
                        let click_radius = ARROW_SIZE * 0.5 + ARROW_CLICK_PAD;
                        let inner_hovered = response
                            .hover_pos()
                            .is_some_and(|pos| (pos - center).length() <= click_radius);
                        let fill_alpha = if inner_hovered { 205.0 } else { 160.0 };
                        let painter = ui.painter().with_clip_rect(rect);
                        painter.circle_filled(
                            center,
                            ARROW_SIZE / 2.0,
                            egui::Color32::from_black_alpha((fill_alpha * alpha) as u8),
                        );
                        painter.circle_stroke(
                            center,
                            ARROW_SIZE / 2.0 - 0.5,
                            egui::Stroke::new(
                                1.0,
                                egui::Color32::from_white_alpha((40.0 * alpha) as u8),
                            ),
                        );
                        // The chevron is drawn as strokes (like the corner
                        // ×) so it never depends on a font having ‹/› glyphs.
                        let dir = if points_left { -1.0 } else { 1.0 };
                        let tip = center + egui::vec2(dir * 7.0, 0.0);
                        let top = center + egui::vec2(-dir * 4.0, -13.0);
                        let bottom = center + egui::vec2(-dir * 4.0, 13.0);
                        let stroke = egui::Stroke::new(
                            3.0,
                            egui::Color32::from_white_alpha((235.0 * alpha) as u8),
                        );
                        painter.line_segment([top, tip], stroke);
                        painter.line_segment([tip, bottom], stroke);

                        // Tooltip and pointer cursor only over the tight
                        // target; the surrounding margin swallows silently.
                        let mut response = response;
                        if inner_hovered {
                            response = response
                                .on_hover_text(hover)
                                .on_hover_cursor(egui::CursorIcon::PointingHand);
                        }
                        let clicked_inside = response.clicked()
                            && response
                                .interact_pointer_pos()
                                .is_some_and(|pos| (pos - center).length() <= click_radius);
                        if clicked_inside {
                            actions.push(action);
                        }
                    });
            }
        }

        if loading {
            let file_name = current_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            if let Some(texture) = self.thumbs.get(&current_path) {
                // Skeleton: the incoming photo's thumbnail — already
                // decoded for the filmstrip — shown at photo size until
                // the full image lands, instead of a blank translucent
                // scrim. A compact pill carries the spinner.
                let draw_size = loading_thumb_draw_size(texture.size_vec2(), screen_size);
                let rect = egui::Rect::from_center_size(screen.center(), draw_size);
                let painter = ctx.layer_painter(egui::LayerId::new(
                    egui::Order::Foreground,
                    egui::Id::unique("loading-skeleton"),
                ));
                painter.image(
                    texture.id(),
                    rect,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    // Fully opaque: any transparency here lets the
                    // scrim/desktop bleed through the skeleton.
                    egui::Color32::WHITE,
                );
                egui::Area::new(egui::Id::unique("loading-pill"))
                    .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -168.0))
                    .order(egui::Order::Foreground)
                    .show(ctx, |ui| {
                        egui::Frame::NONE
                            .fill(egui::Color32::from_black_alpha(190))
                            .corner_radius(egui::CornerRadius::same(99))
                            .inner_margin(egui::Margin::symmetric(14, 7))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::Spinner::new()
                                            .size(14.0)
                                            .color(egui::Color32::from_rgb(118, 186, 255)),
                                    );
                                    ui.label(
                                        egui::RichText::new(format!("Loading {file_name}…"))
                                            .size(12.0)
                                            .color(egui::Color32::from_gray(215)),
                                    );
                                });
                            });
                    });
            } else {
                egui::Area::new(egui::Id::unique("loading"))
                    .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                    .order(egui::Order::Foreground)
                    .show(ctx, |ui| {
                        egui::Frame::NONE
                            .fill(egui::Color32::from_black_alpha(150))
                            .corner_radius(egui::CornerRadius::same(16))
                            .inner_margin(egui::Margin::same(18))
                            .show(ui, |ui| {
                                ui.vertical_centered(|ui| {
                                    ui.add(
                                        egui::Spinner::new()
                                            .size(22.0)
                                            .color(egui::Color32::from_rgb(118, 186, 255)),
                                    );
                                    ui.add_space(4.0);
                                    ui.label(
                                        egui::RichText::new(format!("Loading {file_name}…"))
                                            .size(12.0)
                                            .color(egui::Color32::from_gray(200)),
                                    );
                                });
                            });
                    });
            }
        }

        if let Some(message) = error {
            let file_name = current_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            egui::Area::new(egui::Id::unique("error"))
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    egui::Frame::NONE
                        .fill(egui::Color32::from_black_alpha(190))
                        .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(180, 80, 80)))
                        .corner_radius(egui::CornerRadius::same(16))
                        .inner_margin(egui::Margin::same(18))
                        .show(ui, |ui| {
                            ui.set_max_width(460.0);
                            ui.label(
                                egui::RichText::new(format!("Could not open {file_name}"))
                                    .size(14.0)
                                    .strong(),
                            );
                            ui.add_space(6.0);
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(message)
                                        .size(11.0)
                                        .color(egui::Color32::from_gray(170)),
                                )
                                .wrap(),
                            );
                            ui.add_space(8.0);
                            ui.label(
                                egui::RichText::new("Press Esc to close, or F5 to retry.")
                                    .size(11.0)
                                    .color(egui::Color32::from_gray(130)),
                            );
                        });
                });
        }

        if self.show_share {
            let file_name = current_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            egui::Area::new(egui::Id::unique("share-panel"))
                .anchor(egui::Align2::LEFT_BOTTOM, egui::vec2(18.0, -18.0))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    egui::Frame::NONE
                        .fill(egui::Color32::from_black_alpha(205))
                        .stroke(egui::Stroke::new(1.0, egui::Color32::from_white_alpha(24)))
                        .corner_radius(egui::CornerRadius::same(16))
                        .inner_margin(egui::Margin::same(16))
                        .show(ui, |ui| {
                            ui.set_max_width(300.0);
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new("Share").size(14.0).strong());
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if small_button(ui, "Close").clicked() {
                                            actions.push(UiAction::ToggleShare);
                                        }
                                    },
                                );
                            });
                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new(truncate(&file_name, 42))
                                    .size(11.0)
                                    .color(egui::Color32::from_gray(170)),
                            );
                            ui.add_space(8.0);
                            ui.horizontal_wrapped(|ui| {
                                if small_button(ui, "Copy image").clicked() {
                                    actions.push(UiAction::CopyImage);
                                }
                                if small_button(ui, "Copy path").clicked() {
                                    actions.push(UiAction::CopyPath);
                                }
                            });
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                if small_button(ui, "Open").clicked() {
                                    actions.push(UiAction::OpenDefault);
                                }
                                if small_button(ui, "Show in folder").clicked() {
                                    actions.push(UiAction::Reveal);
                                }
                                if small_button(ui, "Print").clicked() {
                                    actions.push(UiAction::Print);
                                }
                            });
                            ui.add_space(6.0);
                            ui.label(
                                egui::RichText::new(
                                    "Copy image copies the photo with its EXIF orientation applied. \
                                     Ctrl+C / Ctrl+Shift+C / Ctrl+E / Ctrl+Enter / Ctrl+P.",
                                )
                                .size(10.0)
                                .color(egui::Color32::from_gray(145)),
                            );
                        });
                });
        }

        if self.show_slideshow_panel {
            egui::Area::new(egui::Id::unique("slideshow-panel"))
                .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -152.0))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    hud_frame(1.0)
                        .inner_margin(egui::Margin::symmetric(16, 12))
                        .show(ui, |ui| {
                            const WIDTH: f32 = 260.0;
                            ui.spacing_mut().item_spacing = egui::vec2(6.0, 9.0);
                            ui.set_min_width(WIDTH);
                            ui.set_max_width(WIDTH);
                            if hud_panel_header(ui, HudIcon::Play, "Slideshow", "Close (Esc)") {
                                actions.push(UiAction::ToggleSlideshowPanel);
                            }
                            hud_rule(ui);
                            ui.horizontal(|ui| {
                                ui.set_min_height(HUD_ROW_HEIGHT);
                                ui.label(egui::RichText::new("Interval").size(12.0));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if hud_icon_button(ui, HudIcon::Plus, "Longer interval (])")
                                            .clicked()
                                        {
                                            actions.push(UiAction::SlideshowFaster);
                                        }
                                        hud_value_pill(
                                            ui,
                                            &format!("{} s", self.slideshow_interval.as_secs()),
                                        );
                                        if hud_icon_button(
                                            ui,
                                            HudIcon::Minus,
                                            "Shorter interval ([)",
                                        )
                                        .clicked()
                                        {
                                            actions.push(UiAction::SlideshowSlower);
                                        }
                                    },
                                );
                            });
                            let (icon, label) = if self.slideshow.is_some() {
                                (HudIcon::Pause, "Pause")
                            } else {
                                (HudIcon::Play, "Play")
                            };
                            if hud_pill_button(ui, icon, label, WIDTH, HudButtonStyle::Neutral)
                                .on_hover_text("Space or S")
                                .clicked()
                            {
                                actions.push(UiAction::ToggleSlideshow);
                            }
                            ui.label(
                                egui::RichText::new("[ / ] changes interval · Esc stops the show")
                                    .size(11.0)
                                    .color(egui::Color32::from_gray(150)),
                            );
                        });
                });
        }

        if self.show_settings {
            egui::Area::new(egui::Id::unique("settings-panel"))
                .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-18.0, 56.0))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    hud_frame(1.0)
                        .inner_margin(egui::Margin::symmetric(16, 12))
                        .show(ui, |ui| {
                            apply_hud_style(ui);
                            ui.spacing_mut().item_spacing.y = 9.0;
                            ui.set_min_width(SETTINGS_WIDTH);
                            ui.set_max_width(SETTINGS_WIDTH);
                            if hud_panel_header(
                                ui,
                                HudIcon::Gear,
                                "Settings",
                                "Close settings (Esc)",
                            ) {
                                actions.push(UiAction::ToggleSettings);
                            }
                            let tabs = [
                                (SettingsTab::Preferences, "Preferences"),
                                (SettingsTab::Appearance, "Appearance"),
                                (SettingsTab::Shortcuts, "Shortcuts"),
                                (SettingsTab::About, "About"),
                            ];
                            if let Some(index) = hud_segmented(
                                ui,
                                "settings-tabs",
                                (SETTINGS_WIDTH - 4.0) / 4.0,
                                tabs.map(|(_, label)| (label, "")),
                                tabs.iter().position(|(tab, _)| *tab == self.settings_tab),
                            ) {
                                self.settings_tab = tabs[index].0;
                            }
                            hud_rule(ui);
                            match self.settings_tab {
                                SettingsTab::Preferences => {
                                    let mut confirm_delete = self.preferences.confirm_delete;
                                    if ui
                                        .checkbox(&mut confirm_delete, "Confirm before deleting")
                                        .changed()
                                    {
                                        self.preferences.confirm_delete = confirm_delete;
                                        self.save_preferences_async();
                                    }
                                    ui.add_space(8.0);
                                    let mut include_subfolders =
                                        self.preferences.map_include_subfolders;
                                    if ui
                                        .checkbox(
                                            &mut include_subfolders,
                                            "Include subfolders in map scan",
                                        )
                                        .changed()
                                    {
                                        self.set_map_include_subfolders_pref(include_subfolders);
                                        if let Some(state) = &mut self.map_state {
                                            state.include_subfolders = include_subfolders;
                                        }
                                    }
                                    ui.add_space(8.0);
                                    let mut cached_only = self.preferences.map_cached_only;
                                    if ui
                                        .checkbox(
                                            &mut cached_only,
                                            "Map tiles: cached only (no downloads)",
                                        )
                                        .changed()
                                    {
                                        self.set_map_cached_only_pref(cached_only);
                                    }
                                    checkbox_helper(
                                        ui,
                                        "Reuses tiles already downloaded; unvisited areas stay blank",
                                    );
                                    ui.add_space(8.0);
                                    let mut start_windowed = self.preferences.start_windowed;
                                    if ui
                                        .checkbox(&mut start_windowed, "Start in windowed mode")
                                        .changed()
                                    {
                                        self.preferences.start_windowed = start_windowed;
                                        self.save_preferences_async();
                                    }
                                    ui.add_space(4.0);
                                    checkbox_helper(ui, "Applies on next launch");
                                    ui.add_space(8.0);
                                    let mut secs = self.slideshow_interval.as_secs();
                                    setting_row(ui, "Slideshow interval", |ui| {
                                        let response = ui.add(
                                            egui::Slider::new(&mut secs, 2..=30)
                                                .suffix(" s")
                                                .custom_parser(parse_seconds),
                                        );
                                        if response.changed() {
                                            self.slideshow_interval =
                                                Duration::from_secs(secs);
                                            if let Some(show) = &mut self.slideshow {
                                                show.set_interval(
                                                    self.slideshow_interval,
                                                    Instant::now(),
                                                );
                                            }
                                            self.preferences.slideshow_interval =
                                                self.slideshow_interval;
                                        }
                                        if response.drag_stopped() {
                                            self.save_preferences_async();
                                        }
                                        response
                                    });
                                    ui.add_space(8.0);
                                    section_label(ui, "Memory");
                                    let mut photo_cache_mb = self.preferences.photo_cache_budget_mb;
                                    setting_row(ui, "Photo cache size", |ui| {
                                        let response = ui.add(
                                            egui::Slider::new(&mut photo_cache_mb, 32..=4096)
                                                .suffix(" MB")
                                                .custom_parser(parse_megabytes),
                                        );
                                        if response.changed() {
                                            self.preferences.photo_cache_budget_mb = photo_cache_mb;
                                        }
                                        if response.drag_stopped() {
                                            self.save_preferences_async();
                                            self.evict_photo_cache();
                                        }
                                        response
                                    });
                                    ui.add_space(4.0);
                                    let mut decode_mb = self.preferences.decode_budget_mb;
                                    setting_row(ui, "Decode memory budget", |ui| {
                                        let response = ui.add(
                                            egui::Slider::new(&mut decode_mb, 32..=2048)
                                                .suffix(" MB")
                                                .custom_parser(parse_megabytes),
                                        );
                                        if response.changed() {
                                            self.preferences.decode_budget_mb = decode_mb;
                                            if let Some(loader) = &self.loader {
                                                loader.set_decode_budget(
                                                    self.preferences.decode_budget_bytes(),
                                                );
                                            }
                                        }
                                        if response.drag_stopped() {
                                            self.save_preferences_async();
                                        }
                                        response
                                    });
                                    ui.add_space(4.0);
                                    let mut cache_radius =
                                        self.preferences.photo_cache_radius as u64;
                                    setting_row(ui, "Nearby photos kept (each side)", |ui| {
                                        let response =
                                            ui.add(egui::Slider::new(&mut cache_radius, 0..=16));
                                        if response.changed() {
                                            self.preferences.photo_cache_radius =
                                                cache_radius as usize;
                                        }
                                        if response.drag_stopped() {
                                            self.save_preferences_async();
                                            self.evict_photo_cache();
                                        }
                                        response
                                    });
                                    ui.add_space(8.0);
                                    let mut wheel_zoom_speed = self.preferences.wheel_zoom_speed;
                                    setting_row(ui, "Scroll zoom speed", |ui| {
                                        let response = ui.add(
                                            egui::Slider::new(&mut wheel_zoom_speed, 0.25..=3.0)
                                                .custom_formatter(|value, _| {
                                                    format!("{:.2}×", value)
                                                })
                                                .custom_parser(parse_multiplier),
                                        );
                                        if response.changed() {
                                            self.preferences.wheel_zoom_speed =
                                                wheel_zoom_speed;
                                        }
                                        if response.drag_stopped() {
                                            self.save_preferences_async();
                                        }
                                        response
                                    });
                                }
                                SettingsTab::Appearance => {
                                    section_label(ui, "Backdrop");
                                    let mut opacity = self.preferences.scrim_opacity;
                                    setting_row(ui, "Backdrop dimming", |ui| {
                                        let response = ui.add(
                                            egui::Slider::new(&mut opacity, 0.0..=1.0)
                                                .custom_formatter(|value, _| {
                                                    format!("{:.0}%", value * 100.0)
                                                })
                                                .custom_parser(parse_percent_fraction),
                                        );
                                        if response.changed() {
                                            self.preferences.scrim_opacity = opacity;
                                            if let Some(renderer) = self.renderer.as_mut() {
                                                renderer.set_backdrop_alpha(opacity);
                                            }
                                        }
                                        if response.drag_stopped() {
                                            self.save_preferences_async();
                                        }
                                        response
                                    });
                                    ui.add_space(8.0);
                                    ui.label(egui::RichText::new("Windowed backdrop").size(12.0));
                                    let backdrops = [
                                        (WindowedBackdrop::Dimmed, "Dimmed desktop"),
                                        (WindowedBackdrop::Black, "Solid black"),
                                        (WindowedBackdrop::White, "Solid white"),
                                    ];
                                    if let Some(index) = hud_segmented(
                                        ui,
                                        "windowed-backdrop",
                                        (SETTINGS_WIDTH - 4.0) / 3.0,
                                        backdrops.map(|(_, label)| (label, "")),
                                        backdrops.iter().position(|(backdrop, _)| {
                                            *backdrop == self.preferences.windowed_backdrop
                                        }),
                                    ) {
                                        actions.push(UiAction::SetWindowedBackdrop(
                                            backdrops[index].0,
                                        ));
                                    }
                                    section_label(ui, "Overlay");
                                    let mut show_filmstrip = self.preferences.show_filmstrip;
                                    if ui.checkbox(&mut show_filmstrip, "Show filmstrip").changed()
                                    {
                                        self.preferences.show_filmstrip = show_filmstrip;
                                        self.save_preferences_async();
                                    }
                                    ui.add_space(8.0);
                                    let mut hud_fade_secs = self.preferences.hud_fade_secs;
                                    setting_row(ui, "Overlay fade-out", |ui| {
                                        let response = ui.add(
                                            egui::Slider::new(&mut hud_fade_secs, 1..=10)
                                                .suffix(" s")
                                                .custom_parser(parse_seconds),
                                        );
                                        if response.changed() {
                                            self.preferences.hud_fade_secs = hud_fade_secs;
                                            self.hud_fade =
                                                Duration::from_secs(u64::from(hud_fade_secs));
                                        }
                                        if response.drag_stopped() {
                                            self.save_preferences_async();
                                        }
                                        response
                                    });
                                    ui.add_space(8.0);
                                    let mut filmstrip_pct =
                                        self.preferences.filmstrip_thumb_scale * 100.0;
                                    setting_row(ui, "Filmstrip size", |ui| {
                                        let response = ui.add(
                                            egui::Slider::new(&mut filmstrip_pct, 75.0..=175.0)
                                                .custom_formatter(|value, _| {
                                                    format!("{:.0}%", value)
                                                })
                                                .custom_parser(parse_percent),
                                        );
                                        if response.changed() {
                                            self.preferences.filmstrip_thumb_scale =
                                                filmstrip_pct / 100.0;
                                        }
                                        if response.drag_stopped() {
                                            self.save_preferences_async();
                                        }
                                        response
                                    });
                                }
                                SettingsTab::Shortcuts => {
                                    egui::ScrollArea::vertical()
                                        .id_salt("settings-controls-scroll")
                                        .max_height(340.0)
                                        .auto_shrink([false, true])
                                        .show(ui, |ui| {
                                            controls_group(
                                                ui,
                                                "Browse",
                                                &[
                                                    ("← / →", "Previous / next photo (wraps around)"),
                                                    ("Home / End", "First / last photo"),
                                                    (
                                                        "Click ‹ / › arrows",
                                                        "Previous / next (screen-edge arrows)",
                                                    ),
                                                    (
                                                        "Scroll filmstrip",
                                                        "Jump anywhere in the folder",
                                                    ),
                                                    (
                                                        "Drag photo or folder",
                                                        "Open it in the viewer",
                                                    ),
                                                ],
                                            );
                                            controls_group(
                                                ui,
                                                "Zoom and pan",
                                                &[
                                                    ("Mouse wheel", "Zoom in/out around the cursor"),
                                                    (
                                                        "↑ / ↓",
                                                        "Zoom in/out around the centre",
                                                    ),
                                                    (
                                                        "Drag",
                                                        "Pan — also works at fit size, like in Picasa",
                                                    ),
                                                    (
                                                        "Double-click, 1, or 0",
                                                        "Toggle fit ↔ actual pixels (1:1), or reset the view",
                                                    ),
                                                    (
                                                        "R / L",
                                                        "Rotate the view 90° (this session only)",
                                                    ),
                                                    (
                                                        "Ctrl + S",
                                                        "Save the rotation permanently to the file",
                                                    ),
                                                ],
                                            );
                                            controls_group(
                                                ui,
                                                "Panels and actions",
                                                &[
                                                    (
                                                        "I",
                                                        "Photo info: camera data, all EXIF fields, and a Google Maps link if the photo has GPS",
                                                    ),
                                                    (
                                                        "C",
                                                        "Share panel: copy, open, reveal in Explorer, print",
                                                    ),
                                                    (
                                                        "Ctrl+C / Ctrl+Shift+C",
                                                        "Copy the image / copy its file path",
                                                    ),
                                                    (
                                                        "Ctrl+E, Ctrl+Enter, Ctrl+P",
                                                        "Show in Explorer, open in the default app, print",
                                                    ),
                                                    (
                                                        "Delete",
                                                        "Move to the Recycle Bin (asks first, unless disabled in settings)",
                                                    ),
                                                    (
                                                        "F5",
                                                        "Refresh the folder listing and retry anything that failed to load",
                                                    ),
                                                    ("H", "Show a help hint"),
                                                    (
                                                        "Esc or Q",
                                                        "Close (stops a slideshow first)",
                                                    ),
                                                ],
                                            );
                                            controls_group(
                                                ui,
                                                "Slideshow and window",
                                                &[
                                                    (
                                                        "Space or S",
                                                        "Start/pause the slideshow; [ and ] shorten/lengthen the interval (2–30 s). The bar's play button opens a panel with the same controls. Esc stops the show without closing.",
                                                    ),
                                                    (
                                                        "Click dimmed background",
                                                        "In fullscreen, drop into a borderless, resizable, photo-sized window. Drag its transparent title bar to move it; its maximize button (or double-clicking it) returns to fullscreen. Drag the window edges to resize.",
                                                    ),
                                                    (
                                                        "Launch again",
                                                        "While already open, focuses the existing window and opens the new photo there — there is only ever one picasa-rs window.",
                                                    ),
                                                ],
                                            );
                                            controls_group(
                                                ui,
                                                "Map essentials",
                                                &[
                                                    ("M", "Toggle the GPS map"),
                                                    (
                                                        "← / →",
                                                        "Cycle co-located photos at a dot",
                                                    ),
                                                    (
                                                        "Click dot or badge",
                                                        "Open that photo in the viewer",
                                                    ),
                                                    (
                                                        "Right-click dot",
                                                        "Open in Google Maps / copy coordinates",
                                                    ),
                                                    ("F5", "Rescan the folder"),
                                                    (
                                                        "Timeline",
                                                        "Filters photos by date",
                                                    ),
                                                    (
                                                        "Esc / Back",
                                                        "Return to the viewer",
                                                    ),
                                                ],
                                            );
                                            ui.add_space(4.0);
                                        });
                                }
                                SettingsTab::About => {
                                    ui.label(egui::RichText::new("picasa-rs").size(16.0).strong());
                                    ui.label(format!("Version {}", env!("CARGO_PKG_VERSION")));
                                    ui.add_space(6.0);
                                    ui.horizontal_wrapped(|ui| {
                                        let checking = matches!(
                                            self.update_status,
                                            super::UpdateStatus::Checking
                                        );
                                        let button = neutral_button("Check for updates");
                                        if ui.add_enabled(!checking, button).clicked() {
                                            actions.push(UiAction::CheckForUpdates);
                                        }
                                        match &self.update_status {
                                            super::UpdateStatus::Idle => {}
                                            super::UpdateStatus::Checking => {
                                                ui.label(
                                                    egui::RichText::new("Checking…")
                                                        .size(11.0)
                                                        .color(egui::Color32::from_gray(170)),
                                                );
                                            }
                                            super::UpdateStatus::UpToDate => {
                                                ui.label(
                                                    egui::RichText::new(format!(
                                                        "You're up to date (v{})",
                                                        env!("CARGO_PKG_VERSION")
                                                    ))
                                                    .size(11.0)
                                                    .color(egui::Color32::from_gray(170)),
                                                );
                                            }
                                            super::UpdateStatus::Available { tag, .. } => {
                                                if small_button(
                                                    ui,
                                                    &format!(
                                                        "{tag} available — open release page"
                                                    ),
                                                )
                                                .clicked()
                                                {
                                                    actions.push(UiAction::OpenLatestRelease);
                                                }
                                            }
                                            super::UpdateStatus::Failed(message) => {
                                                ui.label(
                                                    egui::RichText::new(format!(
                                                        "Update check failed: {}",
                                                        truncate(message, 64)
                                                    ))
                                                    .size(11.0)
                                                    .color(egui::Color32::from_rgb(220, 130, 120)),
                                                );
                                            }
                                        }
                                    });
                                    ui.add_space(8.0);
                                    ui.label(
                                        "A fast, transparent, Picasa-inspired photo viewer \
                                         for Windows.",
                                    );
                                    ui.add_space(8.0);
                                    ui.horizontal_wrapped(|ui| {
                                        if small_button(ui, "GitHub repository").clicked() {
                                            ui.ctx().open_url(egui::OpenUrl::new_tab(
                                                "https://github.com/raunak51299/picasa-rs",
                                            ));
                                        }
                                        if small_button(ui, "Releases").clicked() {
                                            ui.ctx().open_url(egui::OpenUrl::new_tab(
                                                "https://github.com/raunak51299/picasa-rs/releases",
                                            ));
                                        }
                                    });
                                    ui.add_space(8.0);
                                    ui.label(
                                        egui::RichText::new(
                                            "Built with Rust, wgpu (DX12), egui and winit.",
                                        )
                                        .size(11.0)
                                        .color(egui::Color32::from_gray(160)),
                                    );
                                    ui.label(
                                        egui::RichText::new("Licensed under the MIT License.")
                                            .size(11.0)
                                            .color(egui::Color32::from_gray(160)),
                                    );
                                    ui.add_space(8.0);
                                    hud_rule(ui);
                                    ui.add_space(6.0);
                                    let gpu_name = self
                                        .renderer
                                        .as_ref()
                                        .map(|renderer| renderer.gpu_name())
                                        .filter(|name| !name.is_empty())
                                        .unwrap_or("Unknown");
                                    ui.label(
                                        egui::RichText::new(format!("GPU: {gpu_name}"))
                                            .size(11.0)
                                            .color(egui::Color32::from_gray(160)),
                                    );
                                    let config_folder = crate::preferences::config_path()
                                        .and_then(|path| {
                                            path.parent().map(|parent| parent.display().to_string())
                                        });
                                    let config_text = match &config_folder {
                                        Some(folder) => truncate(folder, 44),
                                        None => "Unknown".to_string(),
                                    };
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "Config folder: {config_text}"
                                        ))
                                        .size(11.0)
                                        .color(egui::Color32::from_gray(160)),
                                    );
                                    if small_button(ui, "Open config folder").clicked() {
                                        actions.push(UiAction::OpenConfigFolder);
                                    }
                                    section_label(ui, "Storage");
                                    let (gps_text, tiles_text) = match &self.storage_info {
                                        Some(info) => {
                                            let gps = match info.gps_cache_bytes {
                                                Some(bytes) => {
                                                    crate::info::format_file_size(bytes)
                                                }
                                                None => "Not present".to_string(),
                                            };
                                            let tiles = format!(
                                                "{} ({} {})",
                                                crate::info::format_file_size(info.tiles_bytes),
                                                info.tiles_count,
                                                if info.tiles_count == 1 {
                                                    "file"
                                                } else {
                                                    "files"
                                                },
                                            );
                                            (gps, tiles)
                                        }
                                        None => ("—".to_string(), "—".to_string()),
                                    };
                                    ui.label(
                                        egui::RichText::new(format!("GPS cache: {gps_text}"))
                                            .size(11.0)
                                            .color(egui::Color32::from_gray(160)),
                                    );
                                    ui.label(
                                        egui::RichText::new(format!("Map tiles: {tiles_text}"))
                                            .size(11.0)
                                            .color(egui::Color32::from_gray(160)),
                                    );
                                    ui.add_space(4.0);
                                    ui.horizontal_wrapped(|ui| {
                                        if small_button(ui, "Clear GPS cache").clicked() {
                                            actions.push(UiAction::ClearGpsCache);
                                        }
                                        if small_button(ui, "Clear map tiles").clicked() {
                                            actions.push(UiAction::ClearMapTiles);
                                        }
                                    });
                                }
                            }
                            ui.add_space(10.0);
                            hud_rule(ui);
                            ui.add_space(6.0);
                            // Bound the row height with `horizontal` (like
                            // the panel headers above): a bare
                            // `with_layout(Center)` here would center the
                            // button in all the panel's leftover height,
                            // stranding it far below the separator on
                            // short tabs like Preferences.
                            ui.horizontal(|ui| {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ghost_button(ui, "Reset to defaults").clicked() {
                                            actions.push(UiAction::ResetPreferences);
                                        }
                                    },
                                );
                            });
                        });
                });
        }

        if self.show_info {
            egui::Area::new(egui::Id::unique("info-panel"))
                .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-18.0, 64.0))
                // Give the first sizing pass enough height for the scroll area;
                // otherwise the area freezes at egui's default 400-point height.
                .default_height(info_panel_height(screen_size.y))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    hud_frame(1.0)
                        .inner_margin(egui::Margin::symmetric(16, 12))
                        .show(ui, |ui| {
                            apply_hud_style(ui);
                            ui.set_max_width(340.0);
                            if hud_panel_header(ui, HudIcon::Info, "Photo info", "Close (I)") {
                                actions.push(UiAction::ToggleInfo);
                            }
                            hud_rule(ui);

                            if let Some(info) = &self.photo_info {
                                let max_height = info_panel_scroll_height(screen_size.y);
                                // Force the scroll viewport height rather
                                // than relying on the Area's stored size:
                                // egui Areas persist the previous frame's
                                // content size, and the first frame here
                                // (still loading) is one label tall, which
                                // would freeze the panel at that height.
                                ui.scope(|ui| {
                                    ui.set_height(max_height);
                                    egui::ScrollArea::vertical()
                                        .id_salt("photo-info-scroll")
                                        .max_height(max_height)
                                        .auto_shrink([false, true])
                                        .show(ui, |ui| {
                                            egui::Grid::new("photo-info-grid")
                                                .num_columns(2)
                                                .spacing([12.0, 5.0])
                                                .show(ui, |ui| {
                                                    info_row(ui, "File", &info.file_name);
                                                    if let Some((width, height)) = info.dimensions {
                                                        info_row(
                                                            ui,
                                                            "Dimensions",
                                                            &format!("{width} × {height}"),
                                                        );
                                                    }
                                                    if let Some(size) = info.file_size {
                                                        info_row(
                                                            ui,
                                                            "Size",
                                                            &crate::info::format_file_size(size),
                                                        );
                                                    }
                                                    if let Some(date) = &info.date {
                                                        info_row(ui, "Date", date);
                                                    }
                                                    if let Some(camera) = &info.camera {
                                                        info_row(ui, "Camera", camera);
                                                    }
                                                    if let Some(lens) = &info.lens {
                                                        info_row(ui, "Lens", lens);
                                                    }
                                                    if let Some(exposure) = &info.exposure {
                                                        info_row(ui, "Exposure", exposure);
                                                    }
                                                    if let Some(aperture) = &info.aperture {
                                                        info_row(ui, "Aperture", aperture);
                                                    }
                                                    if let Some(iso) = info.iso {
                                                        info_row(ui, "ISO", &iso.to_string());
                                                    }
                                                    if let Some(focal) = &info.focal_length {
                                                        info_row(ui, "Focal length", focal);
                                                    }
                                                    if let Some(gps) = &info.gps {
                                                        info_row(ui, "GPS", gps);
                                                    }
                                                    if info.gps_map_url.is_some() {
                                                        ui.label(
                                                            egui::RichText::new("Map")
                                                                .size(11.0)
                                                                .color(egui::Color32::from_gray(
                                                                    150,
                                                                )),
                                                        );
                                                        if small_button(ui, "Open in Google Maps")
                                                            .clicked()
                                                        {
                                                            actions.push(UiAction::OpenGpsMap);
                                                        }
                                                        ui.end_row();
                                                    }
                                                });

                                            if info.metadata.is_empty() {
                                                ui.add_space(8.0);
                                                ui.label(
                                                    egui::RichText::new("No EXIF metadata")
                                                        .size(10.0)
                                                        .color(egui::Color32::from_gray(145)),
                                                );
                                            } else {
                                                let count = info
                                                    .metadata
                                                    .iter()
                                                    .map(|section| section.entries.len())
                                                    .sum::<usize>();
                                                ui.add_space(10.0);
                                                hud_rule(ui);
                                                section_label(
                                                    ui,
                                                    &format!("All metadata ({count})"),
                                                );
                                                for (index, section) in
                                                    info.metadata.iter().enumerate()
                                                {
                                                    ui.add_space(6.0);
                                                    ui.label(
                                                        egui::RichText::new(&section.label)
                                                            .size(10.0)
                                                            .strong()
                                                            .color(egui::Color32::from_gray(165)),
                                                    );
                                                    ui.add_space(2.0);
                                                    egui::Grid::new(("photo-info-section", index))
                                                        .num_columns(2)
                                                        .spacing([12.0, 4.0])
                                                        .show(ui, |ui| {
                                                            for entry in &section.entries {
                                                                info_row(
                                                                    ui,
                                                                    &entry.tag,
                                                                    &entry.value,
                                                                );
                                                            }
                                                        });
                                                }
                                            }
                                            // Keep the last row off the panel
                                            // border when scrolled to the end.
                                            ui.add_space(6.0);
                                        });
                                });
                            } else {
                                ui.label(
                                    egui::RichText::new("Reading metadata…")
                                        .size(11.0)
                                        .color(egui::Color32::from_gray(160)),
                                );
                            }
                        });
                });
        }

        if let Some(file_name) = deletion {
            egui::Area::new(egui::Id::unique("delete-confirm"))
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    egui::Frame::NONE
                        .fill(egui::Color32::from_black_alpha(210))
                        .stroke(egui::Stroke::new(1.0, egui::Color32::from_white_alpha(30)))
                        .corner_radius(egui::CornerRadius::same(16))
                        .inner_margin(egui::Margin::same(18))
                        .show(ui, |ui| {
                            ui.set_max_width(430.0);
                            ui.label(
                                egui::RichText::new(format!(
                                    "Move {file_name} to the Recycle Bin?"
                                ))
                                .size(14.0)
                                .strong(),
                            );
                            ui.add_space(5.0);
                            ui.label(
                                egui::RichText::new(
                                    "You can restore the file from the Recycle Bin. \
                                     The viewer advances to the next photo.",
                                )
                                .size(11.0)
                                .color(egui::Color32::from_gray(170)),
                            );
                            ui.add_space(12.0);
                            ui.horizontal(|ui| {
                                if small_button(ui, "Delete").clicked() {
                                    actions.push(UiAction::ConfirmDelete);
                                }
                                if small_button(ui, "Cancel").clicked() {
                                    actions.push(UiAction::CancelDelete);
                                }
                            });
                        });
                });
        }

        if let Some(text) = toast {
            egui::Area::new(egui::Id::unique("toast"))
                .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 64.0))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    egui::Frame::NONE
                        .fill(egui::Color32::from_black_alpha(200))
                        .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(190, 92, 92)))
                        .corner_radius(egui::CornerRadius::same(12))
                        .inner_margin(egui::Margin::symmetric(14, 8))
                        .show(ui, |ui| {
                            ui.set_max_width(520.0);
                            ui.label(
                                egui::RichText::new(text)
                                    .size(12.0)
                                    .color(egui::Color32::from_gray(225)),
                            );
                        });
                });
        }

        if show_help {
            let remaining = self.show_help_until.saturating_duration_since(now);
            let fade = (remaining.as_secs_f32() / 0.6).clamp(0.0, 1.0);
            egui::Area::new(egui::Id::unique("help"))
                .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 22.0))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    egui::Frame::NONE
                        .fill(egui::Color32::from_black_alpha((155.0 * fade) as u8))
                        .stroke(egui::Stroke::new(
                            1.0,
                            egui::Color32::from_white_alpha((18.0 * fade) as u8),
                        ))
                        .corner_radius(egui::CornerRadius::same(14))
                        .inner_margin(egui::Margin::symmetric(14, 8))
                        .show(ui, |ui| {
                            ui.set_opacity(fade);
                            ui.label(
                                egui::RichText::new(
                                    "Scroll: zoom   |   Left/Right: browse   |   Space: slideshow   |   M: map   |   I: info   |   C: share   |   Del: recycle   |   Esc: close panel / stop / exit   |   Drop a file or folder to open",
                                )
                                .size(12.0)
                                .color(egui::Color32::from_gray(215)),
                            );
                        });
                });
        }

        if self.drag_hover {
            let rect = ctx.viewport_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::unique("drop-hint"),
            ));
            painter.rect_filled(rect, 0.0, egui::Color32::from_black_alpha(120));

            let card = egui::Rect::from_center_size(rect.center(), egui::vec2(380.0, 82.0));
            painter.rect_filled(card, 16.0, egui::Color32::from_black_alpha(225));
            painter.rect_stroke(
                card,
                egui::CornerRadius::same(16),
                egui::Stroke::new(1.0, egui::Color32::from_white_alpha(45)),
                egui::StrokeKind::Inside,
            );
            painter.text(
                card.center() + egui::vec2(0.0, -10.0),
                egui::Align2::CENTER_CENTER,
                "Drop to open",
                egui::FontId::proportional(18.0),
                egui::Color32::from_gray(240),
            );
            painter.text(
                card.center() + egui::vec2(0.0, 15.0),
                egui::Align2::CENTER_CENTER,
                "A photo, or the first image in a folder",
                egui::FontId::proportional(12.0),
                egui::Color32::from_gray(175),
            );
        }

        actions
    }
}

/// One labelled group of shortcut rows on the Settings Shortcuts tab,
/// styled like the About tab's small labels.
fn controls_group(ui: &mut egui::Ui, heading: &str, rows: &[(&str, &str)]) {
    ui.label(
        egui::RichText::new(heading)
            .size(11.0)
            .strong()
            .color(egui::Color32::from_gray(190)),
    );
    ui.add_space(2.0);
    egui::Grid::new(heading)
        .num_columns(2)
        .spacing([10.0, 4.0])
        .show(ui, |ui| {
            for (input, action) in rows {
                ui.label(
                    egui::RichText::new(*input)
                        .size(11.0)
                        .strong()
                        .color(egui::Color32::from_gray(200)),
                );
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(*action)
                            .size(11.0)
                            .color(egui::Color32::from_gray(160)),
                    )
                    .wrap(),
                );
                ui.end_row();
            }
        });
    ui.add_space(8.0);
}

fn info_row(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.label(
        egui::RichText::new(label)
            .size(11.0)
            .color(egui::Color32::from_gray(150)),
    );
    ui.add(
        egui::Label::new(
            egui::RichText::new(value)
                .size(13.0)
                .color(egui::Color32::from_gray(225)),
        )
        .wrap(),
    );
    ui.end_row();
}

/// Edge navigation arrows are pointless for a single photo, fade on
/// their own shorter idle timer (`arrow_alpha`, see `App::arrow_target`),
/// and hide while a side panel (Settings/Info/Share) is open — the
/// arrows sit at the screen edges those panels occupy and would
/// paint over them.
fn nav_arrows_visible(photo_count: usize, arrow_alpha: f32, panel_open: bool) -> bool {
    photo_count > 1 && arrow_alpha > 0.01 && !panel_open
}

/// Size at which the loading skeleton (the incoming photo's thumbnail)
/// is drawn: fitted to most of the screen at photo size — upscaling a
/// 128px thumbnail included, since a soft preview of the right image
/// beats a blank scrim — and capped by the HUD area at the bottom.
fn loading_thumb_draw_size(texture_size: egui::Vec2, screen_size: egui::Vec2) -> egui::Vec2 {
    let max_width = (screen_size.x * 0.94).max(1.0);
    let max_height = (screen_size.y * 0.78).max(1.0);
    let scale = (max_width / texture_size.x.max(1.0)).min(max_height / texture_size.y.max(1.0));
    texture_size * scale
}

/// Top offset of the photo-info panel (see its `Area` anchor).
const INFO_PANEL_TOP: f32 = 64.0;
/// Space kept below the info panel: the panel ends just above the
/// bottom control bar (anchored 96px from the bottom, ~38px tall)
/// plus a small gap, so it never overlaps the bar or filmstrip.
const INFO_PANEL_BOTTOM: f32 = 144.0;

/// Total height of the photo-info panel for a viewport of this height:
/// everything between its top offset and the bottom margin.
fn info_panel_height(screen_height: f32) -> f32 {
    (screen_height - INFO_PANEL_TOP - INFO_PANEL_BOTTOM).max(160.0)
}

/// Height available to the info scroll area inside the panel: the frame's
/// vertical margins plus the header row, its divider, and spacing.
fn info_panel_scroll_height(screen_height: f32) -> f32 {
    (info_panel_height(screen_height) - 24.0 - 42.0).max(80.0)
}

const SETTINGS_WIDTH: f32 = 368.0;

/// The dark translucent surface shared by the control bar and its panels.
fn hud_frame(alpha: f32) -> egui::Frame {
    egui::Frame::NONE
        .fill(egui::Color32::from_rgba_unmultiplied(
            24,
            25,
            28,
            (226.0 * alpha) as u8,
        ))
        .stroke(egui::Stroke::new(
            1.0,
            egui::Color32::from_white_alpha((31.0 * alpha) as u8),
        ))
        .shadow(egui::Shadow {
            offset: [0, 4],
            blur: 18,
            spread: 0,
            color: egui::Color32::from_black_alpha((110.0 * alpha) as u8),
        })
        .corner_radius(egui::CornerRadius::same(12))
}

/// Restyles egui's stock widgets (checkbox, slider, value box, link) inside a
/// panel to match the control bar.
fn apply_hud_style(ui: &mut egui::Ui) {
    let visuals = ui.visuals_mut();
    visuals.slider_trailing_fill = true;
    visuals.handle_shape = egui::style::HandleShape::Circle;
    visuals.selection.bg_fill = egui::Color32::from_gray(190);
    visuals.selection.stroke = egui::Stroke::new(1.0, egui::Color32::from_gray(20));
    for (widget, fill, border) in [
        (&mut visuals.widgets.inactive, 18, 38),
        (&mut visuals.widgets.hovered, 34, 60),
        (&mut visuals.widgets.active, 44, 90),
    ] {
        widget.bg_fill = egui::Color32::from_white_alpha(fill);
        widget.weak_bg_fill = egui::Color32::from_white_alpha(fill);
        widget.bg_stroke = egui::Stroke::new(1.0, egui::Color32::from_white_alpha(border));
        widget.corner_radius = egui::CornerRadius::same(6);
    }
    // Sliders paint their handle disc with the interacted state's
    // bg_fill (see egui's paint_handle), so a translucent hovered
    // fill makes the disc see-through under the pointer. Keep the
    // handle solid gray in every state (the rail stays translucent);
    // inactive already gets this in `setting_row`, but every state
    // matters, not just the resting one.
    for widget in [
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
    ] {
        widget.bg_fill = egui::Color32::from_gray(96);
    }
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.5, egui::Color32::from_gray(225));
    ui.spacing_mut().slider_rail_height = 3.0;
}

/// Panel title row: the bar's icon and type, with a close button at the far
/// end. Returns true when close was clicked.
fn hud_panel_header(ui: &mut egui::Ui, icon: HudIcon, title: &str, close_tooltip: &str) -> bool {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.set_min_height(HUD_ROW_HEIGHT);
        hud_icon_glyph(ui, icon, HUD_ICON_COLOR);
        ui.label(
            egui::RichText::new(title)
                .size(13.0)
                .strong()
                .color(egui::Color32::WHITE),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            hud_icon_button(ui, HudIcon::Close, close_tooltip).clicked()
        })
        .inner
    })
    .inner
}

/// Horizontal counterpart of `hud_divider`.
fn hud_rule(ui: &mut egui::Ui) {
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), egui::Sense::hover());
    ui.painter()
        .rect_filled(rect, 0.0, egui::Color32::from_white_alpha(31));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HudIcon {
    Image,
    Play,
    Pause,
    Close,
    Minus,
    Plus,
    RotateCcw,
    RotateCw,
    Pin,
    Share,
    Info,
    Gear,
    Trash,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HudButtonStyle {
    Neutral,
    Destructive,
}

const HUD_ROW_HEIGHT: f32 = 26.0;
/// Fixed total width of the metadata group (image icon + filename +
/// `dimensions • index`, including inter-item spacing). The group
/// on the right of the filename is packed tightly with the row's
/// uniform spacing and right-aligned against the divider; the
/// filename absorbs whatever width remains (truncating as needed),
/// so the divider and everything after it stay pinned while
/// flipping through photos.
const HUD_METADATA_WIDTH: f32 = 414.0;
const HUD_ICON_GLYPH_WIDTH: f32 = 18.0;
const HUD_ICON_COLOR: egui::Color32 = egui::Color32::from_gray(205);

/// Strokes `icon` centred on `center` within roughly a 16px box.
fn paint_hud_icon(
    painter: &egui::Painter,
    icon: HudIcon,
    center: egui::Pos2,
    color: egui::Color32,
) {
    let stroke = egui::Stroke::new(1.5, color);
    let p = |x: f32, y: f32| center + egui::vec2(x, y);
    let line = |a: egui::Pos2, b: egui::Pos2| {
        painter.line_segment([a, b], stroke);
    };
    let poly = |points: Vec<egui::Pos2>| {
        painter.add(egui::Shape::line(points, stroke));
    };
    match icon {
        HudIcon::Image => {
            painter.rect_stroke(
                egui::Rect::from_center_size(center, egui::vec2(12.0, 15.0)),
                2.0,
                stroke,
                egui::StrokeKind::Inside,
            );
            poly(vec![
                p(-4.0, 4.5),
                p(-1.0, 0.5),
                p(1.0, 3.0),
                p(2.5, 1.5),
                p(4.0, 4.5),
            ]);
            painter.circle_filled(p(-2.0, -3.5), 1.4, color);
        }
        HudIcon::Play => {
            painter.add(egui::Shape::convex_polygon(
                vec![p(-4.0, -6.0), p(-4.0, 6.0), p(6.0, 0.0)],
                color,
                egui::Stroke::NONE,
            ));
        }
        HudIcon::Pause => {
            painter.rect_filled(
                egui::Rect::from_center_size(p(-3.2, 0.0), egui::vec2(3.0, 11.0)),
                0.0,
                color,
            );
            painter.rect_filled(
                egui::Rect::from_center_size(p(3.2, 0.0), egui::vec2(3.0, 11.0)),
                0.0,
                color,
            );
        }
        HudIcon::Close => {
            line(p(-5.0, -5.0), p(5.0, 5.0));
            line(p(-5.0, 5.0), p(5.0, -5.0));
        }
        HudIcon::Minus => line(p(-5.0, 0.0), p(5.0, 0.0)),
        HudIcon::Plus => {
            line(p(-5.0, 0.0), p(5.0, 0.0));
            line(p(0.0, -5.0), p(0.0, 5.0));
        }
        HudIcon::RotateCcw | HudIcon::RotateCw => {
            let mirror = if icon == HudIcon::RotateCw { 1.0 } else { -1.0 };
            let radius = 6.5_f32;
            let at = |angle: f32| p(mirror * radius * angle.cos(), radius * angle.sin());
            let (start, sweep) = (-60.0_f32.to_radians(), 300.0_f32.to_radians());
            let steps = 24;
            poly(
                (0..=steps)
                    .map(|i| at(start + sweep * i as f32 / steps as f32))
                    .collect(),
            );
            let end = start + sweep;
            let tip = at(end);
            let tangent = egui::vec2(-mirror * end.sin(), end.cos()).normalized();
            let normal = egui::vec2(-tangent.y, tangent.x);
            let head = tip + tangent * 2.5;
            painter.add(egui::Shape::convex_polygon(
                vec![
                    head,
                    tip - tangent * 2.5 + normal * 3.4,
                    tip - tangent * 2.5 - normal * 3.4,
                ],
                color,
                egui::Stroke::NONE,
            ));
        }
        HudIcon::Pin => {
            // Filled tail below the ring (no gap), but the triangle
            // starts at the ring's lower edge so nothing pokes into
            // the circle interior.
            painter.add(egui::Shape::convex_polygon(
                vec![p(-2.4, 1.2), p(2.4, 1.2), p(0.0, 7.0)],
                color,
                egui::Stroke::NONE,
            ));
            painter.circle_stroke(p(0.0, -2.5), 4.8, stroke);
            painter.circle_filled(p(0.0, -2.5), 1.5, color);
        }
        HudIcon::Share => {
            poly(vec![
                p(-4.0, -1.0),
                p(-6.0, -1.0),
                p(-6.0, 6.5),
                p(6.0, 6.5),
                p(6.0, -1.0),
                p(4.0, -1.0),
            ]);
            line(p(0.0, 3.5), p(0.0, -7.0));
            poly(vec![p(-3.5, -3.5), p(0.0, -7.0), p(3.5, -3.5)]);
        }
        HudIcon::Info => {
            painter.circle_stroke(center, 7.5, stroke);
            painter.circle_filled(p(0.0, -3.2), 1.0, color);
            line(p(0.0, -0.5), p(0.0, 4.2));
        }
        HudIcon::Gear => {
            painter.circle_stroke(center, 2.6, stroke);
            painter.circle_stroke(center, 5.4, stroke);
            for tooth in 0..8 {
                let direction = egui::Vec2::angled(tooth as f32 * std::f32::consts::FRAC_PI_4);
                painter.line_segment(
                    [center + direction * 5.4, center + direction * 7.6],
                    egui::Stroke::new(2.2, color),
                );
            }
        }
        HudIcon::Trash => {
            line(p(-6.0, -4.0), p(6.0, -4.0));
            poly(vec![
                p(-2.0, -4.0),
                p(-2.0, -6.5),
                p(2.0, -6.5),
                p(2.0, -4.0),
            ]);
            poly(vec![p(-4.5, -4.0), p(-3.7, 6.5), p(3.7, 6.5), p(4.5, -4.0)]);
            line(p(-1.5, -1.0), p(-1.5, 4.0));
            line(p(1.5, -1.0), p(1.5, 4.0));
        }
    }
}

/// A non-interactive icon, e.g. the file glyph before the name.
fn hud_icon_glyph(ui: &mut egui::Ui, icon: HudIcon, color: egui::Color32) {
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(HUD_ICON_GLYPH_WIDTH, HUD_ROW_HEIGHT),
        egui::Sense::hover(),
    );
    paint_hud_icon(ui.painter(), icon, rect.center(), color);
}

/// A borderless icon button that lights up on hover; the tooltip carries the
/// action name and its shortcut.
fn hud_icon_button(ui: &mut egui::Ui, icon: HudIcon, tooltip: &str) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(HUD_ROW_HEIGHT, HUD_ROW_HEIGHT),
        egui::Sense::click(),
    );
    let hovered = response.hovered();
    if hovered {
        ui.painter().rect_filled(
            rect,
            egui::CornerRadius::same(8),
            egui::Color32::from_white_alpha(22),
        );
    }
    response
        .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), tooltip));
    let color = if hovered {
        egui::Color32::WHITE
    } else {
        HUD_ICON_COLOR
    };
    paint_hud_icon(ui.painter(), icon, rect.center(), color);
    response
        .on_hover_text(tooltip)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Rounded button with an icon and a label. The destructive style carries a
/// muted red tint so it reads as separate from the neutral controls.
fn hud_pill_button(
    ui: &mut egui::Ui,
    icon: HudIcon,
    label: &str,
    min_width: f32,
    style: HudButtonStyle,
) -> egui::Response {
    let font = egui::FontId::proportional(13.0);
    let text_width = ui
        .painter()
        .layout_no_wrap(label.into(), font.clone(), egui::Color32::WHITE)
        .rect
        .width();
    let content_width = 14.0 + 6.0 + text_width;
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2((content_width + 24.0).max(min_width), HUD_ROW_HEIGHT),
        egui::Sense::click(),
    );
    let content_left = rect.center().x - content_width / 2.0;
    let hovered = response.hovered();
    let (fill, border, text_color) = match (style, hovered) {
        (HudButtonStyle::Neutral, false) => (
            egui::Color32::from_white_alpha(18),
            egui::Color32::from_white_alpha(38),
            egui::Color32::from_gray(238),
        ),
        (HudButtonStyle::Neutral, true) => (
            egui::Color32::from_white_alpha(34),
            egui::Color32::from_white_alpha(60),
            egui::Color32::WHITE,
        ),
        (HudButtonStyle::Destructive, false) => (
            egui::Color32::from_rgba_unmultiplied(200, 58, 66, 190),
            egui::Color32::from_rgba_unmultiplied(236, 100, 106, 200),
            egui::Color32::WHITE,
        ),
        (HudButtonStyle::Destructive, true) => (
            egui::Color32::from_rgba_unmultiplied(222, 70, 78, 225),
            egui::Color32::from_rgba_unmultiplied(255, 130, 134, 240),
            egui::Color32::WHITE,
        ),
    };
    let painter = ui.painter();
    painter.rect(
        rect,
        egui::CornerRadius::same(8),
        fill,
        egui::Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    );
    paint_hud_icon(
        painter,
        icon,
        egui::pos2(content_left + 7.0, rect.center().y),
        text_color,
    );
    painter.text(
        egui::pos2(content_left + 14.0 + 6.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        font,
        text_color,
    );
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// 1px vertical rule separating logical groups of the bar.
fn hud_divider(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(1.0, 20.0), egui::Sense::hover());
    ui.painter()
        .rect_filled(rect, 0.0, egui::Color32::from_white_alpha(31));
}

fn hud_muted_text(ui: &mut egui::Ui, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .size(13.0)
            .color(egui::Color32::from_gray(150)),
    );
}

/// Width left for the filename inside the fixed-width metadata group
/// once the tightly packed `dimensions • index` group (right-aligned
/// against the divider) and the image icon are measured. The row has
/// four inter-item gaps (icon–name–dimensions–•–index). There is no
/// separator before the dimensions: the filename's slack already
/// separates the two sides, and a lone dot there would float.
fn hud_metadata_name_width(ui: &egui::Ui, dimensions: &str, index: &str) -> f32 {
    let font = egui::FontId::proportional(13.0);
    let text_width = |text: &str| {
        ui.painter()
            .layout_no_wrap(text.into(), font.clone(), egui::Color32::WHITE)
            .rect
            .width()
    };
    let right_group = text_width(dimensions) + text_width("•") + text_width(index);
    let spacing = ui.spacing().item_spacing.x;
    (HUD_METADATA_WIDTH - HUD_ICON_GLYPH_WIDTH - right_group - spacing * 4.0).max(48.0)
}

/// Shorten `name` to fit `max_width`, keeping the file extension at
/// the end: `long_name.png` becomes `long_na….png`. Returns `name`
/// unchanged when it fits; when even the extension does not fit,
/// collapses to a bare ellipsis. `measure` returns rendered widths.
fn ellipsize_name(
    name: &str,
    extension: &str,
    max_width: f32,
    measure: &dyn Fn(&str) -> f32,
) -> String {
    if measure(name) <= max_width {
        return name.to_string();
    }
    let suffix = if extension.is_empty() {
        "…".to_string()
    } else {
        format!("…{extension}")
    };
    if measure(&suffix) > max_width {
        return "…".to_string();
    }
    let budget = max_width - measure(&suffix);
    let prefix_at = |count: usize| name.chars().take(count).collect::<String>();
    // Longest char prefix whose measured width fits the budget.
    let (mut lo, mut hi) = (0usize, name.chars().count());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if measure(&prefix_at(mid)) <= budget {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    format!("{}{suffix}", prefix_at(lo))
}

/// File name in a slot of the given width (the metadata group's fixed
/// total minus the packed right group; see `hud_metadata_name_width`),
/// so the bar keeps one width from photo to photo. Overlong names are
/// ellipsized while keeping the extension (`long_na….png`); the full
/// name is available on hover.
fn hud_name(ui: &mut egui::Ui, name: &str, width: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, HUD_ROW_HEIGHT), egui::Sense::hover());
    // The label is strong (bold); measure with the regular font and
    // pad for bold growth so the ellipsized text still fits the slot.
    let measure = |text: &str| {
        ui.painter()
            .layout_no_wrap(
                text.into(),
                egui::FontId::proportional(13.0),
                egui::Color32::WHITE,
            )
            .rect
            .width()
            * 1.08
    };
    let extension = match name.rfind('.') {
        Some(index) if index > 0 => &name[index..],
        _ => "",
    };
    let display = ellipsize_name(name, extension, width, &measure);
    let truncated = display != name;
    let mut label_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    let response = label_ui.add(egui::Label::new(
        egui::RichText::new(display)
            .size(13.0)
            .strong()
            .color(egui::Color32::WHITE),
    ));
    if truncated {
        response.on_hover_text(name.to_string());
    }
}

/// Fixed-width rounded badge, so a changing value does not resize the bar.
fn hud_value_pill(ui: &mut egui::Ui, text: &str) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(52.0, HUD_ROW_HEIGHT), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(
        rect,
        egui::CornerRadius::same(8),
        egui::Color32::from_white_alpha(20),
    );
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        text,
        egui::FontId::proportional(13.0),
        egui::Color32::from_gray(225),
    );
}

/// Segmented toggle of `(label, tooltip)` options; the active one gets a
/// raised pill. Returns the index clicked this frame. `active` is `None` when
/// no option applies; an empty tooltip shows none.
///
/// `salt` scopes the segment Ids: sibling `Ui`s share one `scope_id`, so
/// without a distinct salt per call site, two controls in the same parent
/// layout would produce identical Ids and egui would treat their
/// same-index segments as a single widget (clicks lost/misrouted).
fn hud_segmented<const N: usize>(
    ui: &mut egui::Ui,
    salt: &str,
    segment_width: f32,
    options: [(&str, &str); N],
    active: Option<usize>,
) -> Option<usize> {
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(segment_width * N as f32 + 4.0, HUD_ROW_HEIGHT),
        egui::Sense::hover(),
    );
    ui.painter().rect(
        rect,
        egui::CornerRadius::same(8),
        egui::Color32::from_black_alpha(70),
        egui::Stroke::new(1.0, egui::Color32::from_white_alpha(31)),
        egui::StrokeKind::Inside,
    );
    let mut clicked = None;
    for (index, (label, tooltip)) in options.into_iter().enumerate() {
        let segment = egui::Rect::from_min_size(
            rect.min + egui::vec2(2.0 + segment_width * index as f32, 2.0),
            egui::vec2(segment_width, HUD_ROW_HEIGHT - 4.0),
        );
        let mut response = ui
            .interact(
                segment,
                ui.scope_id().with(("hud-segment", salt, index)),
                egui::Sense::click(),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        if !tooltip.is_empty() {
            response = response.on_hover_text(tooltip);
        }
        response
            .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), label));
        let is_active = active == Some(index);
        if is_active || response.hovered() {
            ui.painter().rect_filled(
                segment,
                egui::CornerRadius::same(6),
                egui::Color32::from_white_alpha(if is_active { 38 } else { 14 }),
            );
        }
        ui.painter().text(
            segment.center(),
            egui::Align2::CENTER_CENTER,
            label,
            egui::FontId::proportional(13.0),
            if is_active {
                egui::Color32::WHITE
            } else {
                egui::Color32::from_gray(160)
            },
        );
        if response.clicked() {
            clicked = Some(index);
        }
    }
    clicked
}

/// Thin logarithmic zoom slider with a filled active portion and a round
/// thumb. Returns the new value (in percent) when the user changed it.
fn hud_zoom_slider(ui: &mut egui::Ui, value: f32, min: f32, max: f32) -> Option<f32> {
    const WIDTH: f32 = 120.0;
    const THUMB_RADIUS: f32 = 7.0;
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(WIDTH, HUD_ROW_HEIGHT),
        egui::Sense::click_and_drag(),
    );
    let (log_min, log_max) = (min.max(0.01).ln(), max.max(min + 0.01).ln());
    let track_left = rect.left() + THUMB_RADIUS;
    let track_right = rect.right() - THUMB_RADIUS;
    let mut changed = None;
    if (response.is_pointer_button_down_on() || response.dragged())
        && let Some(pos) = response.interact_pointer_pos()
    {
        let t = ((pos.x - track_left) / (track_right - track_left)).clamp(0.0, 1.0);
        let new_value = (log_min + t * (log_max - log_min)).exp();
        if (new_value - value).abs() > f32::EPSILON {
            changed = Some(new_value.clamp(min, max));
        }
    }
    let shown = changed.unwrap_or(value).clamp(min, max);
    let t = ((shown.ln() - log_min) / (log_max - log_min)).clamp(0.0, 1.0);
    let thumb_x = track_left + t * (track_right - track_left);
    let y = rect.center().y;
    let painter = ui.painter();
    let track = egui::Rect::from_min_max(
        egui::pos2(track_left, y - 1.5),
        egui::pos2(track_right, y + 1.5),
    );
    painter.rect_filled(track, 1.5, egui::Color32::from_white_alpha(46));
    painter.rect_filled(
        egui::Rect::from_min_max(track.min, egui::pos2(thumb_x, track.max.y)),
        1.5,
        egui::Color32::from_gray(190),
    );
    let thumb_stroke = if response.hovered() || response.dragged() {
        egui::Color32::WHITE
    } else {
        egui::Color32::from_gray(225)
    };
    painter.circle(
        egui::pos2(thumb_x, y),
        THUMB_RADIUS - 1.0,
        egui::Color32::from_gray(172),
        egui::Stroke::new(1.5, thumb_stroke),
    );
    changed
}

#[derive(Clone, Copy)]
enum CaptionButton {
    Minimize,
    Maximize,
    Close,
}

/// The windowed-mode caption, custom-drawn so the title bar is
/// transparent and blends seamlessly with the backdrop instead of
/// showing the native frame. Always visible while windowed (like a
/// native caption); the buttons paint their own glyphs.
fn title_bar(ctx: &egui::Context, title: &str, screen_width: f32, actions: &mut Vec<UiAction>) {
    let buttons_width = CAPTION_BUTTON_WIDTH * 3.0;
    egui::Area::new(egui::Id::unique("title_text"))
        .anchor(egui::Align2::LEFT_TOP, egui::vec2(10.0, 8.0))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            let max_width = (screen_width - buttons_width - 28.0).max(60.0);
            let text = truncate(title, (max_width / 6.5) as usize);
            ui.label(
                egui::RichText::new(text)
                    .size(12.0)
                    .color(egui::Color32::from_white_alpha(205)),
            );
        });
    egui::Area::new(egui::Id::unique("caption_buttons"))
        .anchor(egui::Align2::RIGHT_TOP, egui::vec2(0.0, 0.0))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
            ui.horizontal(|ui| {
                if caption_button(ui, CaptionButton::Minimize) {
                    actions.push(UiAction::MinimizeWindow);
                }
                if caption_button(ui, CaptionButton::Maximize) {
                    actions.push(UiAction::MaximizeWindow);
                }
                if caption_button(ui, CaptionButton::Close) {
                    actions.push(UiAction::Close);
                }
            });
        });
}

fn caption_button(ui: &mut egui::Ui, kind: CaptionButton) -> bool {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(CAPTION_BUTTON_WIDTH, TITLE_BAR_HEIGHT),
        egui::Sense::click(),
    );
    let fill = match (kind, response.hovered()) {
        (CaptionButton::Close, true) => egui::Color32::from_rgb(232, 17, 35),
        (_, true) => egui::Color32::from_white_alpha(26),
        _ => egui::Color32::TRANSPARENT,
    };
    let painter = ui.painter().with_clip_rect(rect);
    painter.rect_filled(rect, 0.0, fill);
    let stroke = egui::Stroke::new(1.5, egui::Color32::from_white_alpha(230));
    let center = rect.center();
    match kind {
        CaptionButton::Minimize => {
            painter.line_segment(
                [
                    center + egui::vec2(-5.0, 0.0),
                    center + egui::vec2(5.0, 0.0),
                ],
                stroke,
            );
        }
        CaptionButton::Maximize => {
            painter.rect_stroke(
                egui::Rect::from_center_size(center, egui::vec2(10.0, 10.0)),
                1.0,
                stroke,
                egui::StrokeKind::Inside,
            );
        }
        CaptionButton::Close => {
            let arm = 5.5;
            painter.line_segment(
                [
                    center + egui::vec2(-arm, -arm),
                    center + egui::vec2(arm, arm),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    center + egui::vec2(-arm, arm),
                    center + egui::vec2(arm, -arm),
                ],
                stroke,
            );
        }
    }
    let label = match kind {
        CaptionButton::Minimize => "Minimize",
        CaptionButton::Maximize => "Fullscreen",
        CaptionButton::Close => "Close",
    };
    response
        .on_hover_text(label)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

fn small_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    ui.add(neutral_button(label))
}

/// Text button with the fill, border and shape of the bar's neutral pill.
fn neutral_button(label: &str) -> egui::Button<'_> {
    egui::Button::new(egui::RichText::new(label).size(12.0))
        .fill(egui::Color32::from_white_alpha(18))
        .stroke(egui::Stroke::new(1.0, egui::Color32::from_white_alpha(38)))
        .corner_radius(egui::CornerRadius::same(8))
        .min_size(egui::vec2(0.0, HUD_ROW_HEIGHT))
}

/// Horizontal settings row: a fixed-width label column on the left and the
/// control on the right. Slider rows share one value-box width so their
/// tracks line up across rows.
fn setting_row(
    ui: &mut egui::Ui,
    label: &str,
    control: impl FnOnce(&mut egui::Ui) -> egui::Response,
) {
    const LABEL_WIDTH: f32 = 176.0;
    const VALUE_WIDTH: f32 = 60.0;
    ui.horizontal(|ui| {
        let label_response = ui
            .allocate_ui_with_layout(
                egui::vec2(LABEL_WIDTH, ui.spacing().interact_size.y),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_min_width(LABEL_WIDTH);
                    ui.add(egui::Label::new(egui::RichText::new(label).size(12.0)).truncate())
                },
            )
            .inner;
        let control_width = ui.available_width();
        // egui paints a slider's rail and thumb from this one fill, which
        // needs to be opaque for the thumb.
        ui.visuals_mut().widgets.inactive.bg_fill = egui::Color32::from_gray(96);
        ui.spacing_mut().interact_size.x = VALUE_WIDTH;
        ui.spacing_mut().slider_width =
            (control_width - VALUE_WIDTH - ui.spacing().item_spacing.x).max(40.0);
        ui.allocate_ui_with_layout(
            egui::vec2(control_width, ui.spacing().interact_size.y),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                let response = control(ui);
                let _ = response.labelled_by(label_response.id);
            },
        );
    });
}

/// Dimmed uppercase heading above a group of related settings.
fn section_label(ui: &mut egui::Ui, label: &str) {
    ui.add_space(10.0);
    ui.label(
        egui::RichText::new(label.to_uppercase())
            .size(10.0)
            .color(egui::Color32::from_gray(140)),
    );
}

/// Dimmed helper line aligned with the text of the checkbox above it.
fn checkbox_helper(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let indent = ui.spacing().icon_width + ui.spacing().icon_spacing;
    ui.horizontal(|ui| {
        ui.add_space(indent);
        ui.label(
            egui::RichText::new(text)
                .size(10.0)
                .color(egui::Color32::from_gray(145)),
        )
    })
    .inner
}

/// Borderless quiet text button that brightens on hover; used for Reset.
fn ghost_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        egui::FontId::proportional(11.0),
        egui::Color32::PLACEHOLDER,
    );
    let height = ui.spacing().interact_size.y.max(galley.size().y);
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(galley.size().x, height), egui::Sense::click());
    let color = if response.hovered() || response.is_pointer_button_down_on() {
        egui::Color32::from_gray(235)
    } else {
        egui::Color32::from_gray(150)
    };
    ui.painter().galley(
        egui::pos2(rect.left(), rect.center().y - galley.size().y * 0.5),
        galley,
        color,
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), label));
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Restore all settings to their defaults")
}

/// Parse the seconds field when it still carries the displayed " s" suffix.
fn parse_seconds(text: &str) -> Option<f64> {
    let text = text.trim();
    let text = text
        .strip_suffix('s')
        .or_else(|| text.strip_suffix('S'))
        .unwrap_or(text)
        .trim();
    text.parse().ok()
}

/// Parse the zoom-speed field when it still carries the displayed "×" suffix.
fn parse_multiplier(text: &str) -> Option<f64> {
    let text = text.trim();
    let text = text
        .strip_suffix('×')
        .or_else(|| text.strip_suffix('x'))
        .or_else(|| text.strip_suffix('X'))
        .unwrap_or(text)
        .trim();
    text.parse().ok()
}

/// Parse a megabytes field when it still carries the " MB" suffix.
fn parse_megabytes(text: &str) -> Option<f64> {
    let text = text.trim();
    let text = text
        .strip_suffix("MB")
        .or_else(|| text.strip_suffix("mb"))
        .unwrap_or(text)
        .trim();
    text.parse().ok()
}

/// Parse a percent field shown in whole percent ("100%" → 100).
fn parse_percent(text: &str) -> Option<f64> {
    let text = text.trim();
    text.strip_suffix('%').unwrap_or(text).trim().parse().ok()
}

/// Parse a percent field for a 0..=1 value ("75%" → 0.75).
fn parse_percent_fraction(text: &str) -> Option<f64> {
    parse_percent(text).map(|percent| percent / 100.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Width a HUD widget takes in a fresh row.
    fn widget_width(mut add: impl FnMut(&mut egui::Ui)) -> f32 {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 100.0),
            )),
            ..Default::default()
        };
        let mut width = 0.0;
        let mut output = ctx.run_ui(input, |ui| {
            width = ui
                .horizontal(|ui| {
                    add(ui);
                    ui.min_rect().width()
                })
                .inner;
        });
        output.textures_delta.clear();
        width
    }

    #[test]
    fn zoom_pill_keeps_the_bar_width_static() {
        assert_eq!(
            widget_width(|ui| hud_value_pill(ui, "7%")),
            widget_width(|ui| hud_value_pill(ui, "1600%"))
        );
    }

    #[test]
    fn metadata_group_keeps_a_fixed_total_width() {
        // The whole group (icon + filename + packed `• dims • index`)
        // must measure the same for short and long values: the filename
        // slot absorbs the variance so the divider stays pinned.
        let row = |name: &str, dimensions: &str, index: &str| {
            widget_width(|ui| {
                hud_icon_glyph(ui, HudIcon::Image, egui::Color32::WHITE);
                hud_name(ui, name, hud_metadata_name_width(ui, dimensions, index));
                hud_muted_text(ui, dimensions);
                hud_muted_text(ui, "•");
                hud_muted_text(ui, index);
            })
        };
        let short = row("a.jpg", "800 × 600", "1 / 3");
        let long = row(&"x".repeat(300), "99999 × 99999", "99999 / 99999");
        assert_eq!(short, long);
        assert!(
            (short - HUD_METADATA_WIDTH).abs() < 0.5,
            "group width {short} != HUD_METADATA_WIDTH {HUD_METADATA_WIDTH}"
        );
    }

    #[test]
    fn ellipsize_name_keeps_the_extension() {
        // Fake measure: 10px per char, ellipsis included.
        let measure = |text: &str| text.chars().count() as f32 * 10.0;
        // Fits unchanged.
        assert_eq!(
            ellipsize_name("short.png", ".png", 200.0, &measure),
            "short.png"
        );
        // Long name: stem truncated, extension preserved, fits budget.
        let cut = ellipsize_name(
            "A_large_blank_world_map_with_oceans.png",
            ".png",
            120.0,
            &measure,
        );
        assert!(cut.ends_with("….png"), "{cut}");
        assert!(measure(&cut) <= 120.0, "{cut} too wide");
        assert_eq!(cut.chars().count(), 12);
        // No extension: plain trailing ellipsis.
        let no_ext = ellipsize_name("a_very_long_file_name", "", 100.0, &measure);
        assert!(no_ext.ends_with('…') && !no_ext.contains('.'), "{no_ext}");
        assert!(measure(&no_ext) <= 100.0);
        // Budget smaller than the extension: bare ellipsis fallback.
        assert_eq!(ellipsize_name("photo.png", ".png", 25.0, &measure), "…");
    }

    #[test]
    fn nav_arrows_hide_without_a_second_photo() {
        assert!(!nav_arrows_visible(0, 1.0, false));
        assert!(!nav_arrows_visible(1, 1.0, false));
    }

    #[test]
    fn nav_arrows_hide_when_the_hud_has_faded() {
        assert!(!nav_arrows_visible(5, 0.0, false));
        assert!(!nav_arrows_visible(5, 0.01, false));
    }

    #[test]
    fn nav_arrows_hide_while_a_panel_is_open() {
        assert!(!nav_arrows_visible(5, 1.0, true));
    }

    #[test]
    fn nav_arrows_show_for_multiple_photos_with_a_visible_hud() {
        assert!(nav_arrows_visible(2, 1.0, false));
        assert!(nav_arrows_visible(400, 0.5, false));
    }

    #[test]
    fn loading_skeleton_upscales_the_thumbnail_to_photo_size() {
        // A 128px filmstrip thumbnail on a 1600x900 screen is upscaled
        // until the height cap (0.78 of the screen, so the HUD area at
        // the bottom stays clear) binds, keeping its aspect ratio
        // instead of sitting at native size.
        let draw = loading_thumb_draw_size(egui::vec2(128.0, 96.0), egui::vec2(1600.0, 900.0));
        assert!((draw.y - 900.0 * 0.78).abs() < 0.01, "{draw}");
        assert!((draw.x - draw.y * (4.0 / 3.0)).abs() < 0.01, "{draw}");
        assert!(draw.x > 128.0, "{draw}");
    }

    #[test]
    fn loading_skeleton_never_exceeds_the_screen_caps() {
        let draw = loading_thumb_draw_size(egui::vec2(4000.0, 3000.0), egui::vec2(800.0, 600.0));
        assert!(draw.x <= 800.0 * 0.94 + 0.01, "{draw}");
        assert!(draw.y <= 600.0 * 0.78 + 0.01, "{draw}");
        assert!((draw.x / draw.y - 4.0 / 3.0).abs() < 0.01, "{draw}");
    }

    #[test]
    fn info_panel_uses_the_full_height_between_its_margins() {
        // 800pt viewport: top offset 64, bottom reserve 144 (ends just
        // above the bottom control bar).
        assert_eq!(info_panel_height(800.0), 592.0);
        // Panel height minus frame margins (24) and header block (42).
        assert_eq!(info_panel_scroll_height(800.0), 526.0);
    }

    #[test]
    fn info_panel_keeps_a_usable_minimum_on_tiny_viewports() {
        assert_eq!(info_panel_height(150.0), 160.0);
        assert_eq!(info_panel_scroll_height(150.0), 94.0);
        // The scroll area always fits inside the panel height.
        for screen_height in [200.0, 300.0, 480.0, 1080.0] {
            assert!(info_panel_scroll_height(screen_height) < info_panel_height(screen_height));
        }
    }

    #[test]
    fn setting_rows_share_a_fixed_label_column_and_fill_the_width() {
        fn render(width: f32) -> (Vec<egui::Rect>, f32) {
            let ctx = egui::Context::default();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                ..Default::default()
            };
            let mut rows: Vec<egui::Rect> = Vec::new();
            let mut content_width = 0.0;
            let mut output = ctx.run_ui(input, |ui| {
                egui::Frame::NONE
                    .inner_margin(egui::Margin::same(18))
                    .show(ui, |ui| {
                        ui.set_min_width(width);
                        ui.set_max_width(width);
                        let mut secs = 4u64;
                        setting_row(ui, "Slideshow interval", |ui| {
                            let response =
                                ui.add(egui::Slider::new(&mut secs, 2..=30).suffix(" s"));
                            rows.push(response.rect);
                            response
                        });
                        let mut zoom = 1.0f32;
                        setting_row(
                            ui,
                            "A label long enough that it must be truncated in the column",
                            |ui| {
                                let response = ui.add(
                                    egui::Slider::new(&mut zoom, 0.25..=3.0)
                                        .custom_formatter(|value, _| format!("{:.2}×", value)),
                                );
                                rows.push(response.rect);
                                response
                            },
                        );
                        content_width = ui.min_rect().width();
                    });
            });
            output.textures_delta.clear();
            (rows, content_width)
        }

        // The real panel content is SETTINGS_WIDTH - 32 (frame margins)
        // = 336pt; 320 also exercises the narrower end.
        for width in [320.0, SETTINGS_WIDTH - 32.0] {
            let (rows, content_width) = render(width);
            assert_eq!(rows.len(), 2);
            // Same label column and value-box column: the control rect starts
            // and ends at the same x on both rows, even with an oversized label.
            assert!((rows[0].left() - rows[1].left()).abs() < 0.01, "{rows:?}");
            assert!((rows[0].right() - rows[1].right()).abs() < 0.01, "{rows:?}");
            assert!(rows[0].left() >= 176.0, "{rows:?}");
            assert!(rows[0].width() >= 120.0, "{rows:?}");
            assert!(
                content_width <= width + 0.01,
                "content width {content_width} at {width}"
            );
        }
    }

    #[test]
    fn next_launch_helper_aligns_with_checkbox_text() {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        let mut checked = false;
        let mut text_left = 0.0;
        let mut helper_left = 0.0;
        let mut output = ctx.run_ui(input, |ui| {
            let response = ui.checkbox(&mut checked, "Start in windowed mode");
            text_left = response.rect.left() + ui.spacing().icon_width + ui.spacing().icon_spacing;
            helper_left = checkbox_helper(ui, "Applies on next launch").rect.left();
        });
        output.textures_delta.clear();
        assert!(
            (text_left - helper_left).abs() < 0.01,
            "checkbox text at {text_left}, helper at {helper_left}"
        );
    }

    #[test]
    fn two_segmented_controls_in_one_layout_do_not_share_clicks() {
        // Regression: the bar's Fit/1:1 and the Settings tabs both call
        // hud_segmented in the same frame/parent scope. With a shared
        // per-index Id, egui treats same-index segments as one widget
        // and clicks on the second control never register on it.
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let frame = |events: Vec<egui::Event>, ctx: &egui::Context| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let mut clicks = (None, None);
            let mut output = ctx.run_ui(input, |ui| {
                ui.vertical(|ui| {
                    clicks.0 =
                        hud_segmented(ui, "bar-fit", 38.0, [("Fit", ""), ("1:1", "")], Some(0));
                    clicks.1 = hud_segmented(
                        ui,
                        "settings-tabs",
                        90.0,
                        [("Preferences", ""), ("Appearance", "")],
                        Some(1),
                    );
                });
            });
            output.textures_delta.clear();
            clicks
        };
        // Lay out once to learn where the second control's first
        // segment lands, then press and release there.
        let mut second_first: Option<egui::Pos2> = None;
        {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let mut clicked = None;
                ui.vertical(|ui| {
                    clicked =
                        hud_segmented(ui, "bar-fit", 38.0, [("Fit", ""), ("1:1", "")], Some(0));
                    // Record the second control's first segment centre
                    // by interacting with the same rect hud_segmented
                    // uses: x = 2, width 90, y after the first row.
                    if let Some(first) = second_first {
                        let _ = first;
                    }
                    let _ = hud_segmented(
                        ui,
                        "settings-tabs",
                        90.0,
                        [("Preferences", ""), ("Appearance", "")],
                        Some(1),
                    );
                });
                let _ = clicked;
            });
            output.textures_delta.clear();
            // Geometry: first control is HUD_ROW_HEIGHT tall at y=0;
            // second control's segment 0 centre is (2 + 45, 26 + 13).
            second_first = Some(egui::pos2(47.0, HUD_ROW_HEIGHT + HUD_ROW_HEIGHT / 2.0));
        }
        let pos = second_first.unwrap();
        let press = vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::default(),
            },
        ];
        let release = vec![egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::default(),
        }];
        let _ = frame(press, &ctx);
        let clicks = frame(release, &ctx);
        assert_eq!(clicks.1, Some(0), "click must land on the second control");
        assert_eq!(clicks.0, None, "first control must not see the click");
    }

    #[test]
    fn value_box_parsers_round_trip_displayed_units() {
        assert_eq!(parse_seconds("5 s"), Some(5.0));
        assert_eq!(parse_seconds(" 5 s "), Some(5.0));
        assert_eq!(parse_seconds("5s"), Some(5.0));
        assert_eq!(parse_seconds("5 S"), Some(5.0));
        assert_eq!(parse_seconds("4"), Some(4.0));
        assert_eq!(parse_seconds("bogus"), None);
        assert_eq!(parse_percent_fraction("75%"), Some(0.75));
        assert_eq!(parse_percent_fraction(" 75% "), Some(0.75));
        assert_eq!(parse_percent_fraction("75 %"), Some(0.75));
        assert_eq!(parse_percent_fraction("75"), Some(0.75));
        assert_eq!(parse_percent_fraction("bogus"), None);
        assert_eq!(parse_percent("100%"), Some(100.0));
        assert_eq!(parse_percent("100"), Some(100.0));
        assert_eq!(parse_percent("bogus"), None);
        assert_eq!(parse_multiplier("1.25×"), Some(1.25));
        assert_eq!(parse_multiplier(" 1.25× "), Some(1.25));
        assert_eq!(parse_multiplier("1.25x"), Some(1.25));
        assert_eq!(parse_multiplier("1.25 X"), Some(1.25));
        assert_eq!(parse_multiplier("0.75"), Some(0.75));
        assert_eq!(parse_multiplier("bogus"), None);
    }
}
