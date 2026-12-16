//! Animated photo playback and its GPU uploads.

use std::path::Path;
use std::time::Instant;

use crate::animation::Playback;
use crate::loader::decoder;

use super::{App, JobResult};

impl App {
    /// Ask the loader for the current photo's frames when the still image is
    /// already cached. When it is not cached yet, the full-image handler calls
    /// this again after the texture exists.
    pub(super) fn request_animation_for_current(&mut self) {
        let Some(path) = self.nav.current_path().map(std::path::Path::to_path_buf) else {
            return;
        };
        if self
            .animation
            .as_ref()
            .is_some_and(|show| show.path() == path)
        {
            return;
        }
        if self.no_animation.contains(&path) || self.failed_animation.contains(&path) {
            return;
        }
        if !decoder::supports_animation(&path) || !self.photos.contains_key(&path) {
            return;
        }
        if let Some(loader) = &self.loader {
            loader.request_animation(&path, self.nav.current(), 3);
        }
    }

    /// Whether animation playback is currently running for `path`.
    /// Animation frames upload into the fit level only, so the render
    /// path must not select the full level while this is true.
    pub(super) fn animation_playing_for(&self, path: &Path) -> bool {
        self.animation
            .as_ref()
            .is_some_and(|playback| playback.path() == path)
    }

    /// Upload the next frame when its delay has elapsed. Returns true when the
    /// texture changed and the window needs a redraw.
    pub(super) fn advance_animation(&mut self, now: Instant) -> bool {
        // Playback for a photo that is no longer current (or whose texture
        // was evicted) must not keep uploading frames or forcing redraws.
        let stale = self.animation.as_ref().is_some_and(|playback| {
            self.nav
                .current_path()
                .is_none_or(|current| current != playback.path())
                || !self.photos.contains_key(playback.path())
        });
        if stale {
            self.animation = None;
            return false;
        }
        let Some(playback) = self.animation.as_mut() else {
            return false;
        };
        if !playback.is_due(now) {
            return false;
        }

        let path = playback.path().to_path_buf();
        let (width, height) = (playback.width(), playback.height());
        let frame = playback.advance(now);
        if let (Some(renderer), Some(photo)) = (&self.renderer, self.photos.get_mut(&path)) {
            renderer.update_photo(photo, &frame.rgba, width, height);
        }
        true
    }

    /// Start (or restart) playback from the first frame. The still texture must
    /// already exist; its dimensions are used to resize any animation frames
    /// that were decoded before the real GPU limit was known. The resize
    /// itself (Lanczos over every frame) runs on a background job so a
    /// 600-frame animation cannot freeze the UI thread; playback begins
    /// when the resized frames come back.
    pub(super) fn start_animation(&mut self, animation: decoder::Animation) {
        let path = animation.path.clone();
        let Some(photo) = self.photos.get(&path) else {
            return;
        };
        let (width, height) = (photo.texture_width, photo.texture_height);
        if animation.width == width && animation.height == height {
            self.begin_animation(animation);
        } else {
            self.spawn_job(move || JobResult::AnimationResized {
                animation: Box::new(decoder::resize_animation(animation, width, height)),
            });
        }
    }

    /// Resized frames arrived: start playback unless the user has moved
    /// on or the still texture is gone.
    pub(super) fn finish_animation_resize(&mut self, animation: decoder::Animation) {
        if self.nav.current_path() != Some(animation.path.as_path())
            || !self.photos.contains_key(&animation.path)
        {
            return;
        }
        self.begin_animation(animation);
    }

    fn begin_animation(&mut self, animation: decoder::Animation) {
        let path = animation.path.clone();
        let Some(photo) = self.photos.get_mut(&path) else {
            return;
        };
        let (width, height) = (photo.texture_width, photo.texture_height);
        let Some(playback) = Playback::new(animation, Instant::now()) else {
            return;
        };

        if let Some(renderer) = &self.renderer {
            renderer.update_photo(photo, &playback.frame().rgba, width, height);
        }
        self.animation = Some(playback);
    }
}
