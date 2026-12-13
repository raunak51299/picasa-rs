//! Loader result handling.

use std::time::Instant;

use crate::loader::LoaderEvent;
use crate::loader::decoder;

use super::{App, PHOTO_CACHE_RADIUS, TOAST_DURATION, Toast, truncate};

/// A loader error must not poison state when a decode of the same kind for
/// the same path has already succeeded: priority upgrades can run two
/// decodes concurrently, and the superseded one may finish (with an error)
/// after the winner. Success handlers clear the failure marks, so without
/// this guard the late error would resurrect them.
fn error_already_resolved(
    kind: crate::loader::JobKind,
    full_cached: bool,
    thumb_cached: bool,
    animation_playing: bool,
) -> bool {
    match kind {
        crate::loader::JobKind::Full => full_cached,
        crate::loader::JobKind::Thumb => thumb_cached,
        crate::loader::JobKind::Animation => animation_playing,
    }
}

/// The startup deferral gate opens on the first presented photo. A failed
/// first photo must open it too, or every later event stays deferred
/// (thumbnails/prefetches never land) until a loadable photo is shown.
fn ends_startup_on_error(
    kind: crate::loader::JobKind,
    is_current: bool,
    startup_presented: bool,
) -> bool {
    kind == crate::loader::JobKind::Full && is_current && !startup_presented
}

impl App {
    pub(super) fn drain_loader_events(&mut self) {
        if self.renderer.is_none() || self.window.is_none() {
            return;
        }
        let events = match &self.loader {
            Some(loader) => loader.drain_events(),
            None => return,
        };
        for event in events {
            self.on_loader_event(event);
        }
    }

    pub(super) fn on_loader_event(&mut self, event: LoaderEvent) {
        let event_path = match &event {
            LoaderEvent::Full(full) => &full.path,
            LoaderEvent::Thumb(thumb) => &thumb.path,
            LoaderEvent::Animation(animation) => &animation.path,
            LoaderEvent::Error { path, .. } | LoaderEvent::Stale { path, .. } => path,
        };
        // Map hover thumbnails route before the nav-index gate below: they
        // are requested by path and may belong to photos outside the
        // current folder listing (recursive scans), which the gate would
        // otherwise drop as stale-index events.
        let map_thumb_path = match &event {
            LoaderEvent::Thumb(thumb) => Some(thumb.path.clone()),
            LoaderEvent::Error { path, kind, .. } | LoaderEvent::Stale { path, kind, .. }
                if *kind == crate::loader::JobKind::Thumb =>
            {
                Some(path.clone())
            }
            _ => None,
        };
        if let Some(path) = map_thumb_path
            && self
                .map_state
                .as_ref()
                .is_some_and(|state| state.thumb_wanted.contains(&path))
        {
            match event {
                LoaderEvent::Thumb(thumb) => {
                    let ctx = self.egui_ctx.clone();
                    if let Some(state) = &mut self.map_state {
                        state.insert_map_thumb(thumb, &ctx);
                    }
                }
                LoaderEvent::Error { path, .. } | LoaderEvent::Stale { path, .. } => {
                    if let Some(state) = &mut self.map_state {
                        state.thumb_wanted.remove(&path);
                    }
                }
                _ => {}
            }
            return;
        }
        // The listing may have been rebuilt while this job was in flight
        // (drop/F5/delete), shifting indices. Always resolve the event's
        // index live; the index stamped at request time can now point at a
        // different photo. A path no longer listed must not resurrect a
        // stale entry.
        let Some(index) = self.nav.index_of(event_path) else {
            return;
        };

        if !self.startup_photo_presented {
            let is_current_full =
                matches!(&event, LoaderEvent::Full(_)) && index == self.nav.current();
            if !is_current_full {
                self.deferred_loader_events.push(event);
                return;
            }
        }

        match event {
            LoaderEvent::Full(full) => {
                let path = full.path.clone();

                if self.photos.contains_key(&path) {
                    return;
                }

                if !self.nav.is_near(index, PHOTO_CACHE_RADIUS + 1) {
                    return;
                }

                let Some(renderer) = &self.renderer else {
                    return;
                };
                let max_texture_side = renderer.max_texture_side();
                let full = if full.width > max_texture_side || full.height > max_texture_side {
                    log::warn!(
                        "{} exceeds the GPU texture limit ({}px); downscaling",
                        full.path.display(),
                        max_texture_side
                    );
                    decoder::downscale_full(full, max_texture_side)
                } else {
                    full
                };
                let gpu = renderer.create_photo(&full);

                let is_current = index == self.nav.current();
                let display_width = gpu.display_width as f32;
                let display_height = gpu.display_height as f32;

                self.photos.insert(path.clone(), gpu);
                self.failed_full.remove(&path);

                if is_current {
                    self.camera.set_image(display_width, display_height);
                    self.apply_session_rotation();
                    if self.startup_photo_ready {
                        self.photo_fade = 0.0;
                        self.photo_fade_start = Instant::now();
                    } else {
                        // The native preview already shows this photo. Present
                        // the GPU version at full opacity so the hand-off is
                        // seamless instead of fading in from the backdrop.
                        self.photo_fade = 1.0;
                        self.startup_photo_ready = true;
                        log::info!(
                            "startup[{:.1}ms]: current photo uploaded",
                            crate::startup_ms()
                        );
                    }
                    self.request_animation_for_current();
                }

                self.evict_photo_cache();
                self.request_window();
            }
            LoaderEvent::Thumb(thumb) => {
                if !self.is_thumb_relevant(index) {
                    return;
                }
                if self.thumbs.contains_key(&thumb.path) {
                    return;
                }

                let image = egui::ColorImage::from_rgba_unmultiplied(
                    [thumb.width as usize, thumb.height as usize],
                    &thumb.rgba,
                );
                let handle = self.egui_ctx.load_texture(
                    format!("thumb:{}", thumb.path.display()),
                    image,
                    egui::TextureOptions::LINEAR,
                );
                self.thumbs.insert(thumb.path.clone(), handle);
                self.failed_thumb.remove(&thumb.path);
                self.evict_thumb_cache();
            }
            LoaderEvent::Animation(animation) => {
                if index != self.nav.current() {
                    return;
                }
                if animation.frames.len() < 2 {
                    self.no_animation.insert(animation.path);
                    return;
                }
                self.start_animation(animation);
            }
            LoaderEvent::Error {
                path,
                kind,
                message,
                ..
            } => {
                let is_current = index == self.nav.current();
                match kind {
                    crate::loader::JobKind::Full => {
                        if is_current {
                            let name = path
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .to_string();
                            self.toast = Some(Toast {
                                text: truncate(&format!("Could not open {name}: {message}"), 150),
                                until: Instant::now() + TOAST_DURATION,
                            });
                            // Keep the error card on screen rather than
                            // presenting an empty backdrop.
                            self.camera.clear_image();
                        }
                        self.failed_full.insert(path, message);
                    }
                    crate::loader::JobKind::Thumb => {
                        if self.is_thumb_relevant(index) {
                            self.failed_thumb.insert(path);
                        }
                    }
                    crate::loader::JobKind::Animation => {
                        self.failed_animation.insert(path.clone());
                        if is_current {
                            let name = path
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .to_string();
                            self.toast = Some(Toast {
                                text: truncate(&format!("Could not play {name}: {message}"), 150),
                                until: Instant::now() + TOAST_DURATION,
                            });
                        }
                    }
                }
                self.request_window();
            }
            LoaderEvent::Stale { path, kind, .. } => {
                log::trace!("skipped stale job for {}", path.display());
                let needed = match kind {
                    crate::loader::JobKind::Full => index == self.nav.current(),
                    crate::loader::JobKind::Thumb => self.is_thumb_relevant(index),
                    crate::loader::JobKind::Animation => index == self.nav.current(),
                };
                if needed {
                    match kind {
                        crate::loader::JobKind::Animation => self.request_animation_for_current(),
                        crate::loader::JobKind::Thumb => {
                            self.request_thumb_range(index..index + 1, 1);
                        }
                        crate::loader::JobKind::Full => self.request_window(),
                    }
                }
            }
        }

        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }
}
