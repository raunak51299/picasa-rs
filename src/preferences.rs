//! Persistent preferences stored in `%APPDATA%\picasa-rs\config.toml`.
//!
//! The file is a small, flat TOML document. Unknown keys are ignored so a
//! future version can add settings without breaking an older one.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Serializes preference saves so concurrent writers cannot interleave
/// their temp files/renames even with unique temp names.
static SAVE_LOCK: Mutex<()> = Mutex::new(());
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Unique beside-the-target temp path for one save attempt.
fn temporary_path(parent: &Path) -> PathBuf {
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    parent.join(format!("config.toml.tmp-{}-{counter}", std::process::id()))
}

use anyhow::{Context, Result};

use crate::app::slideshow::{DEFAULT_INTERVAL, clamp_interval};

pub const DEFAULT_SCRIM_OPACITY: f32 = 0.75;
pub const DEFAULT_CONFIRM_DELETE: bool = true;

/// Backdrop shown behind the photo in windowed mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WindowedBackdrop {
    /// Translucent scrim over the desktop (the current behavior).
    #[default]
    Dimmed,
    Black,
    White,
}

impl WindowedBackdrop {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Dimmed => "dimmed",
            Self::Black => "black",
            Self::White => "white",
        }
    }

    /// Parse `"dimmed"` / `"black"` / `"white"` (quoted or bare); unknown
    /// values fall back to `Dimmed`.
    pub fn parse(value: &str) -> Self {
        let value = value.trim().trim_matches(|c| c == '"' || c == '\'');
        match value {
            "black" => Self::Black,
            "white" => Self::White,
            _ => Self::Dimmed,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Preferences {
    pub slideshow_interval: Duration,
    pub scrim_opacity: f32,
    pub confirm_delete: bool,
    pub map_include_subfolders: bool,
    /// Cached-only map tiles: never download, reuse the on-disk tile
    /// cache (unvisited areas stay blank in Map mode).
    pub map_cached_only: bool,
    pub show_filmstrip: bool,
    pub hud_fade_secs: u32,
    pub start_windowed: bool,
    pub wheel_zoom_speed: f32,
    pub windowed_backdrop: WindowedBackdrop,
    pub filmstrip_thumb_scale: f32,
    /// Byte budget for cached photo textures, in MiB.
    pub photo_cache_budget_mb: u64,
    /// In-flight decode reservation budget, in MiB.
    pub decode_budget_mb: u64,
    /// How many neighbouring photos the photo cache retains on each
    /// side of the current one.
    pub photo_cache_radius: usize,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            slideshow_interval: DEFAULT_INTERVAL,
            scrim_opacity: DEFAULT_SCRIM_OPACITY,
            confirm_delete: DEFAULT_CONFIRM_DELETE,
            map_include_subfolders: false,
            map_cached_only: false,
            show_filmstrip: true,
            hud_fade_secs: 3,
            start_windowed: false,
            wheel_zoom_speed: 1.0,
            windowed_backdrop: WindowedBackdrop::Dimmed,
            filmstrip_thumb_scale: 1.0,
            photo_cache_budget_mb: 512,
            decode_budget_mb: 512,
            photo_cache_radius: 4,
        }
    }
}

impl Preferences {
    /// Load the current user's preferences, falling back to defaults when the
    /// file is missing or malformed.
    pub fn load() -> Self {
        let Some(path) = config_path() else {
            return Self::default();
        };
        match Self::load_from(&path) {
            Ok(preferences) => preferences,
            Err(error) => {
                log::warn!(
                    "could not read preferences from {}: {error:#}",
                    path.display()
                );
                Self::default()
            }
        }
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        match fs::read_to_string(path) {
            Ok(text) => Self::parse(&text)
                .with_context(|| format!("invalid preferences in {}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error)
                .with_context(|| format!("could not read preferences from {}", path.display())),
        }
    }

    pub fn save(&self) {
        let Some(path) = config_path() else {
            return;
        };
        if let Err(error) = self.save_to(&path) {
            log::warn!(
                "could not save preferences to {}: {error:#}",
                path.display()
            );
        }
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        let _save_guard = SAVE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!(
                    "could not create the preferences folder {}",
                    parent.display()
                )
            })?;
        }
        let Some(parent) = path.parent() else {
            return fs::write(path, self.to_toml())
                .with_context(|| format!("could not write preferences to {}", path.display()));
        };
        // Write beside the target, sync, and rename so a crash or power
        // loss never leaves a truncated config file behind.
        let temporary = temporary_path(parent);
        let write_result = (|temporary: &Path| -> Result<()> {
            let mut file = fs::File::create(temporary).with_context(|| {
                format!("could not write preferences to {}", temporary.display())
            })?;
            file.write_all(self.to_toml().as_bytes()).with_context(|| {
                format!("could not write preferences to {}", temporary.display())
            })?;
            file.sync_all()
                .with_context(|| format!("could not sync preferences file {}", temporary.display()))
        })(&temporary);
        if let Err(error) = write_result {
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
        fs::rename(&temporary, path).map_err(|error| {
            let _ = fs::remove_file(&temporary);
            anyhow::Error::new(error)
                .context(format!("could not write preferences to {}", path.display()))
        })
    }

    pub fn parse(text: &str) -> Result<Self> {
        let mut preferences = Self::default();
        for (index, raw) in text.lines().enumerate() {
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() || (line.starts_with('[') && line.ends_with(']')) {
                continue;
            }
            // Per-line tolerance: one malformed line (hand edit, future
            // version's syntax) must not discard every other preference.
            let Some((key, value)) = line.split_once('=') else {
                log::warn!(
                    "preferences line {}: expected `key = value`, skipping",
                    index + 1
                );
                continue;
            };
            let key = key.trim();
            let value = value.trim();
            match key {
                "slideshow_interval_secs" => {
                    let seconds: f64 = match value.parse::<f64>() {
                        Ok(seconds) if seconds.is_finite() => seconds,
                        _ => {
                            log::warn!(
                                "preferences line {}: slideshow_interval_secs must be a finite number, skipping",
                                index + 1
                            );
                            continue;
                        }
                    };
                    // Clamp before converting: `from_secs_f64` panics on
                    // overflow, and a hand-edited config must not crash
                    // every launch. `clamp_interval` then applies the
                    // supported 2-30s range.
                    preferences.slideshow_interval =
                        clamp_interval(Duration::from_secs_f64(seconds.clamp(0.0, 30.0)));
                }
                "scrim_opacity" => {
                    let opacity: f32 = match value.parse::<f32>() {
                        Ok(opacity) if opacity.is_finite() => opacity,
                        _ => {
                            log::warn!(
                                "preferences line {}: scrim_opacity must be a finite number, skipping",
                                index + 1
                            );
                            continue;
                        }
                    };
                    preferences.scrim_opacity = opacity.clamp(0.0, 1.0);
                }
                "confirm_delete" => match value {
                    "true" => preferences.confirm_delete = true,
                    "false" => preferences.confirm_delete = false,
                    _ => log::warn!(
                        "preferences line {}: confirm_delete must be true or false, skipping",
                        index + 1
                    ),
                },
                "map_include_subfolders" => match value {
                    "true" => preferences.map_include_subfolders = true,
                    "false" => preferences.map_include_subfolders = false,
                    _ => log::warn!(
                        "preferences line {}: map_include_subfolders must be true or false, skipping",
                        index + 1
                    ),
                },
                "map_cached_only" => match value {
                    "true" => preferences.map_cached_only = true,
                    "false" => preferences.map_cached_only = false,
                    _ => log::warn!(
                        "preferences line {}: map_cached_only must be true or false, skipping",
                        index + 1
                    ),
                },
                "show_filmstrip" => match value {
                    "true" => preferences.show_filmstrip = true,
                    "false" => preferences.show_filmstrip = false,
                    _ => log::warn!(
                        "preferences line {}: show_filmstrip must be true or false, skipping",
                        index + 1
                    ),
                },
                "hud_fade_secs" => {
                    let secs: f64 = match value.parse::<f64>() {
                        Ok(secs) if secs.is_finite() => secs,
                        _ => {
                            log::warn!(
                                "preferences line {}: hud_fade_secs must be a finite number, skipping",
                                index + 1
                            );
                            continue;
                        }
                    };
                    preferences.hud_fade_secs = secs.clamp(1.0, 10.0) as u32;
                }
                "start_windowed" => match value {
                    "true" => preferences.start_windowed = true,
                    "false" => preferences.start_windowed = false,
                    _ => log::warn!(
                        "preferences line {}: start_windowed must be true or false, skipping",
                        index + 1
                    ),
                },
                "wheel_zoom_speed" => {
                    let speed: f32 = match value.parse::<f32>() {
                        Ok(speed) if speed.is_finite() => speed,
                        _ => {
                            log::warn!(
                                "preferences line {}: wheel_zoom_speed must be a finite number, skipping",
                                index + 1
                            );
                            continue;
                        }
                    };
                    preferences.wheel_zoom_speed = speed.clamp(0.25, 3.0);
                }
                "windowed_backdrop" => {
                    preferences.windowed_backdrop = WindowedBackdrop::parse(value);
                }
                "filmstrip_thumb_scale" => {
                    let scale: f32 = match value.parse::<f32>() {
                        Ok(scale) if scale.is_finite() => scale,
                        _ => {
                            log::warn!(
                                "preferences line {}: filmstrip_thumb_scale must be a finite number, skipping",
                                index + 1
                            );
                            continue;
                        }
                    };
                    preferences.filmstrip_thumb_scale = scale.clamp(0.75, 1.75);
                }
                "photo_cache_budget_mb" => {
                    if let Ok(megabytes) = value.parse::<u64>() {
                        preferences.photo_cache_budget_mb = megabytes.clamp(32, 4096);
                    }
                }
                "decode_budget_mb" => {
                    if let Ok(megabytes) = value.parse::<u64>() {
                        preferences.decode_budget_mb = megabytes.clamp(32, 2048);
                    }
                }
                "photo_cache_radius" => {
                    if let Ok(radius) = value.parse::<usize>() {
                        preferences.photo_cache_radius = radius.min(16);
                    }
                }
                _ => {}
            }
        }
        Ok(preferences)
    }

    pub fn to_toml(&self) -> String {
        // Shortest round-trip formatting so fractional values survive a
        // save/load cycle unchanged (4.5s stays 4.5s, 0.757 stays 0.757).
        format!(
            "# picasa-rs preferences\n\
             slideshow_interval_secs = {}\n\
             scrim_opacity = {}\n\
             confirm_delete = {}\n\
             map_include_subfolders = {}\n\
             map_cached_only = {}\n\
             show_filmstrip = {}\n\
             hud_fade_secs = {}\n\
             start_windowed = {}\n\
             wheel_zoom_speed = {}\n\
             windowed_backdrop = \"{}\"\n\
             filmstrip_thumb_scale = {}\n\
             photo_cache_budget_mb = {}\n\
             decode_budget_mb = {}\n\
             photo_cache_radius = {}\n",
            self.slideshow_interval.as_secs_f64(),
            self.scrim_opacity,
            self.confirm_delete,
            self.map_include_subfolders,
            self.map_cached_only,
            self.show_filmstrip,
            self.hud_fade_secs,
            self.start_windowed,
            self.wheel_zoom_speed,
            self.windowed_backdrop.as_str(),
            self.filmstrip_thumb_scale,
            self.photo_cache_budget_mb,
            self.decode_budget_mb,
            self.photo_cache_radius
        )
    }

    /// Photo-cache byte budget (`photo_cache_budget_mb`, in bytes).
    pub fn photo_cache_budget_bytes(&self) -> u64 {
        self.photo_cache_budget_mb.saturating_mul(1024 * 1024)
    }

    /// Decode reservation budget (`decode_budget_mb`, in bytes).
    pub fn decode_budget_bytes(&self) -> u64 {
        self.decode_budget_mb.saturating_mul(1024 * 1024)
    }

    /// Backdrop alpha as the 0-255 value used by the native startup preview.
    pub fn scrim_alpha(&self) -> u8 {
        (self.scrim_opacity.clamp(0.0, 1.0) * 255.0).round() as u8
    }
}

/// `%APPDATA%\picasa-rs\config.toml`, or `None` when `APPDATA` is unavailable.
pub fn config_path() -> Option<PathBuf> {
    std::env::var_os("APPDATA")
        .filter(|value| !value.is_empty())
        .map(|base| PathBuf::from(base).join("picasa-rs").join("config.toml"))
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_SCRIM_OPACITY, Preferences, WindowedBackdrop, temporary_path};
    use std::fs;
    use std::path::PathBuf;
    use std::time::Duration;

    fn temp_path(name: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "picasa-rs-preferences-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&directory);
        directory.join("config.toml")
    }

    #[test]
    fn defaults_round_trip_through_toml() {
        let preferences = Preferences::default();
        assert_eq!(
            Preferences::parse(&preferences.to_toml()).unwrap(),
            preferences
        );
    }

    #[test]
    fn comments_sections_and_unknown_keys_are_ignored() {
        let text = "\
# viewer settings
[slideshow]
slideshow_interval_secs = 9 # seconds

[look]
scrim_opacity = 0.4
future_setting = 'ignored'
confirm_delete = false
";
        let preferences = Preferences::parse(text).unwrap();
        assert_eq!(preferences.slideshow_interval, Duration::from_secs(9));
        assert_eq!(preferences.scrim_opacity, 0.4);
        assert!(!preferences.confirm_delete);
    }

    #[test]
    fn values_are_clamped_to_the_supported_ranges() {
        let preferences =
            Preferences::parse("slideshow_interval_secs = 1\nscrim_opacity = 2.0\n").unwrap();
        assert_eq!(preferences.slideshow_interval, Duration::from_secs(2));
        assert_eq!(preferences.scrim_opacity, 1.0);

        let preferences =
            Preferences::parse("slideshow_interval_secs = 120\nscrim_opacity = -1\n").unwrap();
        assert_eq!(preferences.slideshow_interval, Duration::from_secs(30));
        assert_eq!(preferences.scrim_opacity, 0.0);
        assert_eq!(preferences.scrim_alpha(), 0);
        assert_eq!(Preferences::default().scrim_alpha(), 191);
    }

    #[test]
    fn huge_slideshow_interval_is_clamped_not_a_panic() {
        // `Duration::from_secs_f64` panics on overflow; a hand-edited config
        // must never be able to crash every subsequent launch.
        for text in [
            "slideshow_interval_secs = 1e20\n",
            "slideshow_interval_secs = 1e308\n",
        ] {
            let preferences = Preferences::parse(text).unwrap();
            assert_eq!(preferences.slideshow_interval, Duration::from_secs(30));
        }
    }

    #[test]
    fn malformed_lines_are_skipped_not_fatal() {
        // One bad line must not discard the valid ones around it.
        let preferences = Preferences::parse(
            "slideshow_interval_secs = fast\nscrim_opacity = 0.5\nconfirm_delete = yes\nnot a key value pair\n",
        )
        .unwrap();
        assert_eq!(preferences.slideshow_interval, Duration::from_secs(4));
        assert_eq!(preferences.scrim_opacity, 0.5);
        assert!(preferences.confirm_delete);

        let preferences = Preferences::parse("scrim_opacity = NaN\n").unwrap();
        assert_eq!(preferences.scrim_opacity, DEFAULT_SCRIM_OPACITY);
    }

    #[test]
    fn fractional_values_round_trip_without_loss() {
        let preferences = Preferences {
            slideshow_interval: Duration::from_millis(4500),
            scrim_opacity: 0.757,
            confirm_delete: true,
            ..Preferences::default()
        };
        assert_eq!(
            Preferences::parse(&preferences.to_toml()).unwrap(),
            preferences
        );
    }

    #[test]
    fn preferences_save_and_load_from_disk() {
        let path = temp_path("save");
        let preferences = Preferences {
            slideshow_interval: Duration::from_secs(12),
            scrim_opacity: 0.5,
            confirm_delete: false,
            ..Preferences::default()
        };
        preferences.save_to(&path).unwrap();
        assert_eq!(Preferences::load_from(&path).unwrap(), preferences);

        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn map_preferences_round_trip_and_tolerate_bad_values() {
        let preferences = Preferences {
            map_include_subfolders: true,
            map_cached_only: true,
            ..Preferences::default()
        };
        assert_eq!(
            Preferences::parse(&preferences.to_toml()).unwrap(),
            preferences
        );
        // Online tiles are the default.
        assert!(!Preferences::default().map_cached_only);

        // Malformed map values keep defaults without discarding other
        // keys; a legacy map_basemap line is ignored (unknown key).
        let preferences = Preferences::parse(
            "map_basemap = \"dark\"\nmap_include_subfolders = 3\nmap_cached_only = yes\nscrim_opacity = 0.5\n",
        )
        .unwrap();
        assert!(!preferences.map_include_subfolders);
        assert!(!preferences.map_cached_only);
        assert_eq!(preferences.scrim_opacity, 0.5);
    }

    #[test]
    fn expanded_preferences_parse_all_new_keys_and_round_trip() {
        // Defaults preserve the pre-expansion behavior exactly.
        let defaults = Preferences::parse("").unwrap();
        assert!(defaults.show_filmstrip);
        assert_eq!(defaults.hud_fade_secs, 3);
        assert!(!defaults.start_windowed);
        assert_eq!(defaults.wheel_zoom_speed, 1.0);
        assert_eq!(defaults.windowed_backdrop, WindowedBackdrop::Dimmed);
        assert_eq!(defaults.filmstrip_thumb_scale, 1.0);

        let preferences = Preferences::parse(
            "show_filmstrip = false\n\
             hud_fade_secs = 5\n\
             start_windowed = true\n\
             wheel_zoom_speed = 1.75\n\
             windowed_backdrop = \"white\"\n\
             filmstrip_thumb_scale = 1.5\n",
        )
        .unwrap();
        assert!(!preferences.show_filmstrip);
        assert_eq!(preferences.hud_fade_secs, 5);
        assert!(preferences.start_windowed);
        assert_eq!(preferences.wheel_zoom_speed, 1.75);
        assert_eq!(preferences.windowed_backdrop, WindowedBackdrop::White);
        assert_eq!(preferences.filmstrip_thumb_scale, 1.5);
        assert_eq!(
            Preferences::parse(&preferences.to_toml()).unwrap(),
            preferences
        );
    }

    #[test]
    fn expanded_preferences_are_clamped() {
        assert_eq!(
            Preferences::parse("hud_fade_secs = 0\n")
                .unwrap()
                .hud_fade_secs,
            1
        );
        assert_eq!(
            Preferences::parse("hud_fade_secs = 99\n")
                .unwrap()
                .hud_fade_secs,
            10
        );
        assert_eq!(
            Preferences::parse("hud_fade_secs = -1\n")
                .unwrap()
                .hud_fade_secs,
            1
        );
        assert_eq!(
            Preferences::parse("wheel_zoom_speed = 0.1\n")
                .unwrap()
                .wheel_zoom_speed,
            0.25
        );
        assert_eq!(
            Preferences::parse("wheel_zoom_speed = 9.0\n")
                .unwrap()
                .wheel_zoom_speed,
            3.0
        );
        assert_eq!(
            Preferences::parse("filmstrip_thumb_scale = 5.0\n")
                .unwrap()
                .filmstrip_thumb_scale,
            1.75
        );
        assert_eq!(
            Preferences::parse("filmstrip_thumb_scale = 0.1\n")
                .unwrap()
                .filmstrip_thumb_scale,
            0.75
        );
    }

    #[test]
    fn memory_budget_preferences_parse_round_trip_and_clamp() {
        // Defaults: 512 MiB photo cache, 512 MiB decode budget, radius 4.
        let defaults = Preferences::parse("").unwrap();
        assert_eq!(defaults.photo_cache_budget_mb, 512);
        assert_eq!(defaults.decode_budget_mb, 512);
        assert_eq!(defaults.photo_cache_radius, 4);
        assert_eq!(defaults.photo_cache_budget_bytes(), 512 * 1024 * 1024);
        assert_eq!(defaults.decode_budget_bytes(), 512 * 1024 * 1024);

        // Round-trip through TOML.
        let custom = Preferences::parse(
            "photo_cache_budget_mb = 1024\ndecode_budget_mb = 256\nphoto_cache_radius = 7\n",
        )
        .unwrap();
        assert_eq!(Preferences::parse(&custom.to_toml()).unwrap(), custom);

        // Clamped to the supported ranges.
        let clamped = Preferences::parse(
            "photo_cache_budget_mb = 8\ndecode_budget_mb = 99999\nphoto_cache_radius = 99\n",
        )
        .unwrap();
        assert_eq!(clamped.photo_cache_budget_mb, 32);
        assert_eq!(clamped.decode_budget_mb, 2048);
        assert_eq!(clamped.photo_cache_radius, 16);

        // Malformed values are skipped, keeping the current value.
        let malformed = Preferences::parse(
            "photo_cache_budget_mb = lots\ndecode_budget_mb = -5\nphoto_cache_radius = soon\n",
        )
        .unwrap();
        assert_eq!(malformed.photo_cache_budget_mb, 512);
        assert_eq!(malformed.decode_budget_mb, 512);
        assert_eq!(malformed.photo_cache_radius, 4);
    }

    #[test]
    fn unknown_windowed_backdrop_falls_back_to_dimmed() {
        assert_eq!(
            Preferences::parse("windowed_backdrop = \"purple\"\n")
                .unwrap()
                .windowed_backdrop,
            WindowedBackdrop::Dimmed
        );
        assert_eq!(
            Preferences::parse("windowed_backdrop = \"black\"\n")
                .unwrap()
                .windowed_backdrop,
            WindowedBackdrop::Black
        );
        assert_eq!(WindowedBackdrop::Black.as_str(), "black");
        assert_eq!(WindowedBackdrop::White.as_str(), "white");
        assert_eq!(WindowedBackdrop::Dimmed.as_str(), "dimmed");
    }

    #[test]
    fn temporary_paths_are_unique_per_save() {
        let parent = temp_path("unique").parent().unwrap().to_path_buf();
        assert_ne!(temporary_path(&parent), temporary_path(&parent));
    }

    #[test]
    fn concurrent_saves_do_not_clobber_each_other() {
        let path = temp_path("concurrent");
        let mut handles = Vec::new();
        for index in 0..8u64 {
            let path = path.clone();
            handles.push(std::thread::spawn(move || {
                let preferences = Preferences {
                    slideshow_interval: Duration::from_secs(2 + index),
                    ..Preferences::default()
                };
                preferences.save_to(&path)
            }));
        }
        for handle in handles {
            handle.join().unwrap().unwrap();
        }
        let loaded = Preferences::load_from(&path).unwrap();
        assert!((2..=9).contains(&loaded.slideshow_interval.as_secs()));
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_missing_file_loads_defaults() {
        let path = temp_path("missing");
        assert_eq!(
            Preferences::load_from(&path).unwrap(),
            Preferences::default()
        );
    }
}
