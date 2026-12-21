//! Loader result handling.

use std::time::Instant;

use crate::loader::LoaderEvent;
use crate::loader::decoder;

use super::{App, TOAST_DURATION, Toast, truncate};

/// A loader error must not poison state when a decode of the same kind for
/// the same path has already succeeded: priority upgrades can run two
/// decodes concurrently, and the superseded one may finish (with an error)
/// after the winner. Success handlers clear the failure marks, so without
/// this guard the late error would resurrect them.
fn error_already_resolved(
    kind: crate::loader::JobKind,
    fit_cached: bool,
    full_level_cached: bool,
    thumb_cached: bool,
    animation_playing: bool,
) -> bool {
    match kind {
        crate::loader::JobKind::Full => fit_cached,
        crate::loader::JobKind::FullRes => full_level_cached,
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

    /// End the startup deferral phase and replay everything it held back.
    /// Called when the first photo presents, when it errors, and when its
    /// load times out — otherwise a failed first photo wedges the gate.
    pub(super) fn flush_deferred_loader_events(&mut self) {
        self.startup_photo_presented = true;
        let deferred = std::mem::take(&mut self.deferred_loader_events);
        for event in deferred {
            self.on_loader_event(event);
        }
    }

    pub(super) fn on_loader_event(&mut self, event: LoaderEvent) {
        let event_path = match &event {
            LoaderEvent::Full(full) => &full.path,
            LoaderEvent::FullRes(full) => &full.path,
            LoaderEvent::Thumb(thumb) => &thumb.path,
            LoaderEvent::Animation(animation) => &animation.path,
            LoaderEvent::Error { path, .. } | LoaderEvent::Stale { path, .. } => path,
        };
        // Map hover thumbnails route before the nav-index gate below: they
        // are requested by path and may belong to photos outside the
        // current folder listing (recursive scans), which the gate would
        // otherwise drop as stale-index events. This is a fan-out, not an
        // exclusive route: after serving the map we fall through so a
        // listed photo also lands in the filmstrip caches below (and a
        // filmstrip-relevant error/stale still marks/reports there); an
        // unlisted photo is then dropped by the index gate as before.
        let is_thumb_event = matches!(&event, LoaderEvent::Thumb(_))
            || matches!(
                &event,
                LoaderEvent::Error {
                    kind: crate::loader::JobKind::Thumb,
                    ..
                } | LoaderEvent::Stale {
                    kind: crate::loader::JobKind::Thumb,
                    ..
                }
            );
        if is_thumb_event
            && self
                .map_state
                .as_ref()
                .is_some_and(|state| state.thumb_wanted.contains(event_path))
        {
            match &event {
                LoaderEvent::Thumb(thumb) => {
                    let ctx = self.egui_ctx.clone();
                    if let Some(state) = &mut self.map_state {
                        state.insert_map_thumb(thumb, &ctx);
                    }
                }
                LoaderEvent::Error { path, .. } | LoaderEvent::Stale { path, .. } => {
                    if let Some(state) = &mut self.map_state {
                        state.thumb_wanted.remove(path);
                    }
                }
                _ => {}
            }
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
            let is_current_full = matches!(&event, LoaderEvent::Full(_) | LoaderEvent::FullRes(_))
                && index == self.nav.current();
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

                if !self
                    .nav
                    .is_near(index, self.preferences.photo_cache_radius + 1)
                {
                    return;
                }

                let Some(renderer) = &self.renderer else {
                    return;
                };
                let is_current = index == self.nav.current();
                let gpu = match renderer.create_photo_from_fit(full) {
                    Ok(gpu) => gpu,
                    Err(error) => {
                        log::error!("could not upload {}: {error:#}", path.display());
                        let message = format!("{error:#}");
                        // Mirror the Error handler's ordering: record the
                        // failure first (only when no copy is loaded — a
                        // duplicate decode may have landed meanwhile),
                        // then end the startup gate and flush, so a
                        // deferred success replayed by the flush cannot be
                        // poisoned by a stale failed_full insert afterwards.
                        if !self.photos.contains_key(&path) {
                            self.failed_full.insert(path.clone(), message.clone());
                            if is_current {
                                let name = path
                                    .file_name()
                                    .unwrap_or_default()
                                    .to_string_lossy()
                                    .to_string();
                                self.toast = Some(Toast {
                                    text: truncate(
                                        &format!("Could not open {name}: {message}"),
                                        150,
                                    ),
                                    until: Instant::now() + TOAST_DURATION,
                                });
                                self.camera.clear_image();
                            }
                        }
                        if ends_startup_on_error(
                            crate::loader::JobKind::Full,
                            is_current,
                            self.startup_photo_presented,
                        ) {
                            self.flush_deferred_loader_events();
                        }
                        self.request_window();
                        if let Some(window) = &self.window {
                            window.request_redraw();
                        }
                        return;
                    }
                };
                let display_width = gpu.display_width as f32;
                let display_height = gpu.display_height as f32;

                self.photos.insert(path.clone(), gpu);
                self.failed_full.remove(&path);

                if is_current {
                    self.camera.set_image(display_width, display_height);
                    self.apply_session_rotation();
                    if !self.startup_photo_ready {
                        // The native preview already shows this photo; the
                        // GPU version takes over at full opacity (photos
                        // never fade in — over the transparent scrim that
                        // would show the desktop through the photo).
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
            LoaderEvent::FullRes(full) => {
                let path = full.path.clone();
                // Attach only when the fit entry still exists (the user
                // may have navigated away, or the entry may have been
                // evicted, while the full level decoded); display dims
                // are untouched so framing never pops. A failed upload
                // is log-only: the fit photo stays on screen and the
                // `full_requested_for` latch is kept until navigation.
                if self.photos.contains_key(&path) && self.renderer.is_some() {
                    let result = {
                        let renderer = self.renderer.as_ref().expect("renderer checked above");
                        // `decode_full` caps at the loader's limit, but
                        // guard against the actual GPU limit too (the
                        // loader's placeholder cap can be stale).
                        let max_texture_side = renderer.max_texture_side();
                        let full =
                            if full.width > max_texture_side || full.height > max_texture_side {
                                log::warn!(
                                    "{} exceeds the GPU texture limit ({}px); downscaling",
                                    full.path.display(),
                                    max_texture_side
                                );
                                decoder::downscale_full(full, max_texture_side)
                            } else {
                                full
                            };
                        let photo = self.photos.get_mut(&path).expect("entry checked above");
                        renderer.add_full_level(photo, full)
                    };
                    match result {
                        Ok(()) => self.evict_photo_cache(),
                        Err(error) => {
                            log::warn!(
                                "could not upload full-res level for {}: {error:#}",
                                path.display()
                            );
                        }
                    }
                }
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
                self.failed_animation.remove(&animation.path);
                self.start_animation(animation);
            }
            LoaderEvent::Error {
                path,
                kind,
                message,
                ..
            } => {
                let is_current = index == self.nav.current();
                // A superseded concurrent decode may error after the
                // winner already landed; don't let it poison that success.
                let already_resolved = error_already_resolved(
                    kind,
                    self.photos.contains_key(&path),
                    self.photos.get(&path).is_some_and(|photo| photo.has_full()),
                    self.thumbs.contains_key(&path),
                    self.animation
                        .as_ref()
                        .is_some_and(|playback| playback.path() == path.as_path()),
                );
                let end_startup =
                    ends_startup_on_error(kind, is_current, self.startup_photo_presented);
                if !already_resolved {
                    match kind {
                        crate::loader::JobKind::Full => {
                            if is_current {
                                let name = path
                                    .file_name()
                                    .unwrap_or_default()
                                    .to_string_lossy()
                                    .to_string();
                                self.toast = Some(Toast {
                                    text: truncate(
                                        &format!("Could not open {name}: {message}"),
                                        150,
                                    ),
                                    until: Instant::now() + TOAST_DURATION,
                                });
                                // Keep the error card on screen rather than
                                // presenting an empty backdrop.
                                self.camera.clear_image();
                            }
                            self.failed_full.insert(path, message);
                        }
                        crate::loader::JobKind::FullRes => {
                            // The fit level is fine; only the zoomed
                            // full level failed. Log it and keep the fit
                            // photo on screen (no error card, no failed
                            // mark, no retry loop: `full_requested_for`
                            // stays latched until navigation).
                            log::warn!("full-res level failed for {}: {message}", path.display());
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
                                    text: truncate(
                                        &format!("Could not play {name}: {message}"),
                                        150,
                                    ),
                                    until: Instant::now() + TOAST_DURATION,
                                });
                            }
                        }
                    }
                }
                self.request_window();
                if end_startup {
                    self.flush_deferred_loader_events();
                }
            }
            LoaderEvent::Stale { path, kind, .. } => {
                log::trace!("skipped stale job for {}", path.display());
                let needed = match kind {
                    crate::loader::JobKind::Full | crate::loader::JobKind::FullRes => {
                        index == self.nav.current()
                    }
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
                        crate::loader::JobKind::FullRes => {
                            // Unlatch so the zoom trigger in
                            // `about_to_wait` can re-request for the
                            // still-current, still-zoomed photo.
                            if self.full_requested_for.as_deref() == Some(path.as_path()) {
                                self.full_requested_for = None;
                            }
                        }
                    }
                }
            }
        }

        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::JobKind;

    #[test]
    fn only_the_matching_success_suppresses_an_error() {
        // (fit_cached, full_level_cached, thumb_cached, animation_playing)
        assert!(error_already_resolved(
            JobKind::Full,
            true,
            false,
            false,
            false
        ));
        assert!(error_already_resolved(
            JobKind::FullRes,
            false,
            true,
            false,
            false
        ));
        assert!(error_already_resolved(
            JobKind::Thumb,
            false,
            false,
            true,
            false
        ));
        assert!(error_already_resolved(
            JobKind::Animation,
            false,
            false,
            false,
            true
        ));
        // A success of a different kind must not suppress the error.
        assert!(!error_already_resolved(
            JobKind::Full,
            false,
            true,
            true,
            true
        ));
        assert!(!error_already_resolved(
            JobKind::FullRes,
            true,
            false,
            true,
            true
        ));
        assert!(!error_already_resolved(
            JobKind::Thumb,
            true,
            true,
            false,
            true
        ));
        assert!(!error_already_resolved(
            JobKind::Animation,
            true,
            true,
            true,
            false
        ));
        assert!(!error_already_resolved(
            JobKind::Full,
            false,
            false,
            false,
            false
        ));
    }

    #[test]
    fn startup_ends_only_on_current_full_error_before_presenting() {
        assert!(ends_startup_on_error(JobKind::Full, true, false));
        assert!(!ends_startup_on_error(JobKind::Full, false, false));
        assert!(!ends_startup_on_error(JobKind::Full, true, true));
        assert!(!ends_startup_on_error(JobKind::Thumb, true, false));
        assert!(!ends_startup_on_error(JobKind::Animation, true, false));
        assert!(!ends_startup_on_error(JobKind::FullRes, true, false));
    }
}
