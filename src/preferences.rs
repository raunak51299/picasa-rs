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

#[derive(Clone, Debug, PartialEq)]
pub struct Preferences {
    pub slideshow_interval: Duration,
    pub scrim_opacity: f32,
    pub confirm_delete: bool,
    #[allow(dead_code)] // read by MapState from Task 8
    pub map_include_subfolders: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            slideshow_interval: DEFAULT_INTERVAL,
            scrim_opacity: DEFAULT_SCRIM_OPACITY,
            confirm_delete: DEFAULT_CONFIRM_DELETE,
            map_include_subfolders: false,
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
             map_include_subfolders = {}\n",
            self.slideshow_interval.as_secs_f64(),
            self.scrim_opacity,
            self.confirm_delete,
            self.map_include_subfolders
        )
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
    use super::{DEFAULT_SCRIM_OPACITY, Preferences, temporary_path};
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
            ..Preferences::default()
        };
        assert_eq!(
            Preferences::parse(&preferences.to_toml()).unwrap(),
            preferences
        );

        // Malformed map values keep defaults without discarding other
        // keys; a legacy map_basemap line is ignored (unknown key).
        let preferences = Preferences::parse(
            "map_basemap = \"dark\"\nmap_include_subfolders = 3\nscrim_opacity = 0.5\n",
        )
        .unwrap();
        assert!(!preferences.map_include_subfolders);
        assert_eq!(preferences.scrim_opacity, 0.5);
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
