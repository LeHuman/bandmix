use atomic_config::{ConfigError, ConfigManager, VersionedConfig};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::time::{Duration, Instant};

/// Inclusive bounds for `AudioSettings::master_volume`.
pub const MASTER_VOLUME_MIN: u8 = 0;
pub const MASTER_VOLUME_MAX: u8 = 100;

/// Convert the persisted 0..=100 master-volume level to linear audio gain.
///
/// Zero is exact mute. Positive values are spaced evenly in decibels, with
/// level 1 at -60 dB and level 100 at 0 dB (unity gain).
pub fn master_volume_gain(level: u8) -> f32 {
    let level = level.min(MASTER_VOLUME_MAX);
    if level == MASTER_VOLUME_MIN {
        return 0.0;
    }

    let decibels = -60.0 * f32::from(MASTER_VOLUME_MAX - level) / f32::from(MASTER_VOLUME_MAX - 1);
    10.0_f32.powf(decibels / 20.0)
}

/// Inclusive bounds for `VisualSettings::refresh_rate`, in frames per second.
///
/// The floor keeps the seek bar and title scroll from stuttering into
/// uselessness, and the ceiling keeps a redraw loop from burning a core on a
/// terminal that cannot show the frames anyway.
pub const REFRESH_RATE_MIN: u32 = 5;
pub const REFRESH_RATE_MAX: u32 = 240;
pub(crate) const REFRESH_RATE_UNCAPPED: u32 = 0;
pub(crate) const VISUAL_DELAY_LIMIT_MS: i32 = 500;
pub(crate) const VISUAL_DELAY_STEP_MS: i32 = 10;

pub const GLOW_INTENSITY_MIN: u8 = 25;
pub const GLOW_INTENSITY_MAX: u8 = 150;
pub const GLOW_INTENSITY_DEFAULT: u8 = 100;
pub const GLOW_INTENSITY_STEP: u8 = 25;

pub const HTTP_TIMEOUT_SECS_DEFAULT: u64 = 60;
pub const HTTP_TIMEOUT_SECS_MIN: u64 = 1;
pub const HTTP_TIMEOUT_SECS_MAX: u64 = 600;
pub const HTTP_MAX_RETRIES_DEFAULT: u32 = 12;
pub const HTTP_MAX_RETRIES_MAX: u32 = 100;

fn deserialize_visual_delay<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<i32, D::Error> {
    Ok(i32::deserialize(deserializer)?.clamp(-VISUAL_DELAY_LIMIT_MS, VISUAL_DELAY_LIMIT_MS))
}

fn default_glow_intensity() -> u8 {
    GLOW_INTENSITY_DEFAULT
}

fn deserialize_glow_intensity<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<u8, D::Error> {
    Ok(u16::deserialize(deserializer)?
        .clamp(u16::from(GLOW_INTENSITY_MIN), u16::from(GLOW_INTENSITY_MAX)) as u8)
}

fn deserialize_http_timeout_secs<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<u64, D::Error> {
    Ok(u64::deserialize(deserializer)?.clamp(HTTP_TIMEOUT_SECS_MIN, HTTP_TIMEOUT_SECS_MAX))
}

fn deserialize_http_max_retries<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<u32, D::Error> {
    Ok(u32::deserialize(deserializer)?.min(HTTP_MAX_RETRIES_MAX))
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArtworkMode {
    #[default]
    Auto,
    Immersive,
    SideBar,
    Hidden,
}

impl ArtworkMode {
    /// Label shown in the settings panel.
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Immersive => "immersive",
            Self::SideBar => "sidebar",
            Self::Hidden => "hidden",
        }
    }

    /// Next value in the cycle, wrapping back to the first.
    pub fn next(self) -> Self {
        match self {
            Self::Auto => Self::Immersive,
            Self::Immersive => Self::SideBar,
            Self::SideBar => Self::Hidden,
            Self::Hidden => Self::Auto,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PaletteMode {
    #[default]
    ArtDerived,
    Fixed,
}

impl PaletteMode {
    /// Label shown in the settings panel.
    pub fn label(self) -> &'static str {
        match self {
            Self::ArtDerived => "art derived",
            Self::Fixed => "fixed",
        }
    }

    /// Next value in the cycle, wrapping back to the first.
    pub fn next(self) -> Self {
        match self {
            Self::ArtDerived => Self::Fixed,
            Self::Fixed => Self::ArtDerived,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GenreFilterMode {
    #[default]
    Blacklist,
    Whitelist,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogLevel {
    Error,
    Warning,
    #[default]
    Info,
    Debug,
}

impl LogLevel {
    /// Label shown in the settings panel.
    pub fn label(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Info => "info",
            Self::Debug => "debug",
        }
    }

    /// Next value in the cycle, wrapping back to the first.
    ///
    /// Ordered least to most verbose so repeated `Enter` reads as opening the
    /// firehose one notch at a time rather than jumping around.
    pub fn next(self) -> Self {
        match self {
            Self::Error => Self::Warning,
            Self::Warning => Self::Info,
            Self::Info => Self::Debug,
            Self::Debug => Self::Error,
        }
    }

    /// `tracing_subscriber::EnvFilter` directive corresponding to this level.
    ///
    /// Keeps third-party crates at `info` when Bandmix `debug` logging is
    /// enabled so dependency noise does not flood the log buffer.
    pub fn filter_directive(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warn",
            Self::Info => "info",
            Self::Debug => "info,bandmix=debug",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioSettings {
    pub output_device: Option<String>, // None = System Default
    pub master_volume: u8,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            output_device: None,
            master_volume: 100,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u64)]
pub(crate) enum ReactiveMode {
    #[default]
    Off = 0,
    Bands = 1,
    Enhanced = 2,
    Stems = 3,
}

impl ReactiveMode {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Bands => "bands",
            Self::Enhanced => "enhanced",
            Self::Stems => "stems",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisualLineMode {
    #[default]
    Sides,
    Center,
    Off,
}

impl VisualLineMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Sides => "from sides",
            Self::Center => "from center",
            Self::Off => "off",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Sides => Self::Center,
            Self::Center => Self::Off,
            Self::Off => Self::Sides,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GlowPattern {
    #[default]
    Sparkle,
    Grain,
    Waves,
    Smooth,
    Off,
}

impl GlowPattern {
    pub fn label(self) -> &'static str {
        match self {
            Self::Sparkle => "sparkle",
            Self::Grain => "grain",
            Self::Waves => "waves",
            Self::Smooth => "smooth",
            Self::Off => "off",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Sparkle => Self::Grain,
            Self::Grain => Self::Waves,
            Self::Waves => Self::Smooth,
            Self::Smooth => Self::Off,
            Self::Off => Self::Sparkle,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VisualSettings {
    pub artwork_mode: ArtworkMode,
    pub palette_mode: PaletteMode,
    pub refresh_rate: u32, // FPS
    #[serde(default)]
    pub(crate) reactive: ReactiveMode,
    #[serde(default, deserialize_with = "deserialize_visual_delay")]
    pub(crate) visual_delay_ms: i32,
    #[serde(default)]
    pub visual_line: VisualLineMode,
    #[serde(default)]
    pub glow_pattern: GlowPattern,
    #[serde(
        default = "default_glow_intensity",
        deserialize_with = "deserialize_glow_intensity"
    )]
    pub glow_intensity_pct: u8,
}

impl Default for VisualSettings {
    fn default() -> Self {
        Self {
            artwork_mode: ArtworkMode::default(),
            palette_mode: PaletteMode::default(),
            refresh_rate: 20,
            reactive: ReactiveMode::Off,
            visual_delay_ms: 0,
            visual_line: VisualLineMode::default(),
            glow_pattern: GlowPattern::default(),
            glow_intensity_pct: GLOW_INTENSITY_DEFAULT,
        }
    }
}

#[cfg(test)]
#[test]
fn existing_visual_settings_without_reactive_field_stay_disabled() {
    let mut fields = toml::Value::try_from(VisualSettings::default()).unwrap();
    let table = fields.as_table_mut().unwrap();
    table.remove("reactive");
    table.remove("visual_delay_ms");
    table.remove("visual_line");
    table.remove("glow_pattern");
    table.remove("glow_intensity_pct");
    let decoded: VisualSettings = fields.try_into().unwrap();
    assert_eq!(decoded.reactive, ReactiveMode::Off);
    assert_eq!(decoded.visual_delay_ms, 0);
    assert_eq!(decoded.visual_line, VisualLineMode::Sides);
    assert_eq!(decoded.glow_pattern, GlowPattern::Sparkle);
    assert_eq!(decoded.glow_intensity_pct, GLOW_INTENSITY_DEFAULT);

    let clamped: VisualSettings = toml::from_str(
        r#"
artwork_mode = "Auto"
palette_mode = "ArtDerived"
refresh_rate = 20
glow_intensity_pct = 256
"#,
    )
    .unwrap();
    assert_eq!(clamped.glow_intensity_pct, GLOW_INTENSITY_MAX);
}

#[cfg(test)]
#[test]
fn visual_delay_round_trips_and_bounds_hand_edited_values() {
    for (requested, expected) in [(175, 175), (-225, -225), (900, 500), (-900, -500)] {
        let source = VisualSettings {
            visual_delay_ms: requested,
            ..VisualSettings::default()
        };
        let saved = toml::to_string(&source).unwrap();
        let recovered: VisualSettings = toml::from_str(&saved).unwrap();
        assert_eq!(recovered.visual_delay_ms, expected);
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscoverySettings {
    pub genre_filters: HashSet<String>,
    #[serde(default)]
    pub genre_filter_mode: GenreFilterMode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObservabilitySettings {
    pub auto_show_logs: bool,
    pub auto_show_stats: bool,
    pub log_level: LogLevel,
}

impl Default for ObservabilitySettings {
    fn default() -> Self {
        Self {
            auto_show_logs: true,
            auto_show_stats: true,
            log_level: LogLevel::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetworkSettings {
    #[serde(deserialize_with = "deserialize_http_timeout_secs")]
    pub request_timeout_secs: u64,
    #[serde(deserialize_with = "deserialize_http_max_retries")]
    pub max_retries: u32,
}

impl Default for NetworkSettings {
    fn default() -> Self {
        Self {
            request_timeout_secs: HTTP_TIMEOUT_SECS_DEFAULT,
            max_retries: HTTP_MAX_RETRIES_DEFAULT,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
    pub version: u32,
    pub audio: AudioSettings,
    pub visuals: VisualSettings,
    pub discovery: DiscoverySettings,
    pub observability: ObservabilitySettings,
    #[serde(default)]
    pub network: NetworkSettings,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            version: 2,
            audio: AudioSettings::default(),
            visuals: VisualSettings::default(),
            discovery: DiscoverySettings::default(),
            observability: ObservabilitySettings::default(),
            network: NetworkSettings::default(),
        }
    }
}

impl VersionedConfig for AppSettings {
    fn version() -> u32 {
        2
    }

    fn migrate(old_version: u32, raw_content: &str) -> Result<Self, ConfigError> {
        match old_version {
            // The V0 format is unknown. Preserve the existing behavior rather
            // than guessing how its settings were represented.
            0 => Ok(AppSettings::default()),
            1 => {
                #[derive(Deserialize)]
                struct V1ConfigEnvelope {
                    version: u32,
                    config: V1AppSettings,
                }

                #[derive(Deserialize, Default)]
                #[serde(default)]
                struct V1AppSettings {
                    version: u32,
                    audio: V1AudioSettings,
                    visuals: V1VisualSettings,
                    discovery: V1DiscoverySettings,
                    observability: V1ObservabilitySettings,
                }

                #[derive(Deserialize)]
                #[serde(default)]
                struct V1AudioSettings {
                    output_device: Option<String>,
                    master_volume: u8,
                }

                impl Default for V1AudioSettings {
                    fn default() -> Self {
                        Self {
                            output_device: AudioSettings::default().output_device,
                            master_volume: AudioSettings::default().master_volume,
                        }
                    }
                }

                #[derive(Deserialize)]
                #[serde(default)]
                struct V1VisualSettings {
                    artwork_mode: ArtworkMode,
                    palette_mode: PaletteMode,
                    refresh_rate: u32,
                }

                impl Default for V1VisualSettings {
                    fn default() -> Self {
                        let defaults = VisualSettings::default();
                        Self {
                            artwork_mode: defaults.artwork_mode,
                            palette_mode: defaults.palette_mode,
                            refresh_rate: defaults.refresh_rate,
                        }
                    }
                }

                #[derive(Deserialize)]
                #[serde(default)]
                struct V1ObservabilitySettings {
                    auto_show_logs: bool,
                    auto_show_stats: bool,
                    log_level: LogLevel,
                }

                impl Default for V1ObservabilitySettings {
                    fn default() -> Self {
                        let defaults = ObservabilitySettings::default();
                        Self {
                            auto_show_logs: defaults.auto_show_logs,
                            auto_show_stats: defaults.auto_show_stats,
                            log_level: defaults.log_level,
                        }
                    }
                }

                #[derive(Deserialize, Default)]
                #[serde(default)]
                struct V1DiscoverySettings {
                    genre_filters: HashSet<String>,
                }

                let envelope: V1ConfigEnvelope = toml::from_str(raw_content)?;
                if envelope.version != 1 {
                    return Err(ConfigError::Migration(format!(
                        "expected version 1 envelope, found {}",
                        envelope.version
                    )));
                }

                let old = envelope.config;
                let _old_config_version = old.version;
                Ok(AppSettings {
                    version: Self::version(),
                    audio: AudioSettings {
                        output_device: old.audio.output_device,
                        master_volume: old.audio.master_volume,
                    },
                    visuals: VisualSettings {
                        artwork_mode: old.visuals.artwork_mode,
                        palette_mode: old.visuals.palette_mode,
                        refresh_rate: old.visuals.refresh_rate,
                        reactive: ReactiveMode::Off,
                        visual_delay_ms: 0,
                        visual_line: VisualLineMode::default(),
                        glow_pattern: GlowPattern::default(),
                        glow_intensity_pct: GLOW_INTENSITY_DEFAULT,
                    },
                    discovery: DiscoverySettings {
                        genre_filters: old.discovery.genre_filters,
                        genre_filter_mode: GenreFilterMode::Blacklist,
                    },
                    observability: ObservabilitySettings {
                        auto_show_logs: old.observability.auto_show_logs,
                        auto_show_stats: old.observability.auto_show_stats,
                        log_level: old.observability.log_level,
                    },
                    network: NetworkSettings::default(),
                })
            }
            unsupported => Err(ConfigError::Migration(format!(
                "unsupported old version {unsupported}"
            ))),
        }
    }
}

pub struct SettingsHandler {
    manager: Option<ConfigManager<AppSettings>>,
    pub current: AppSettings,
    dirty: bool,
    last_updated: Instant,
    debounce_duration: Duration,
}

impl SettingsHandler {
    pub fn load() -> Result<Self, ConfigError> {
        let manager = match crate::temp::trial_root() {
            Some(root) => ConfigManager::with_path(root.join("config").join("settings.toml")),
            None => ConfigManager::new("com", "lehuman", "bandmix", "settings.toml")?,
        };
        Self::load_from_manager(manager, Duration::from_secs(2))
    }

    fn load_from_manager(
        manager: ConfigManager<AppSettings>,
        debounce_duration: Duration,
    ) -> Result<Self, ConfigError> {
        if let Some(parent) = manager.path().parent() {
            crate::persistent_files::copy_legacy_if_missing(
                &parent.join("bandmix_settings.toml"),
                manager.path(),
            )?;
        }
        let current = manager.load_or_default()?;
        Ok(Self {
            manager: Some(manager),
            current,
            dirty: false,
            last_updated: Instant::now(),
            debounce_duration,
        })
    }

    #[cfg(test)]
    fn with_manager(manager: ConfigManager<AppSettings>, debounce_duration: Duration) -> Self {
        Self {
            manager: Some(manager),
            current: AppSettings::default(),
            dirty: false,
            last_updated: Instant::now(),
            debounce_duration,
        }
    }

    pub fn flush(&mut self) -> Result<(), ConfigError> {
        if self.dirty {
            if let Some(manager) = &self.manager {
                manager.save(&self.current)?;
                self.dirty = false;
            }
        }
        Ok(())
    }

    pub fn try_flush(&mut self) -> Result<(), ConfigError> {
        if self.dirty && self.last_updated.elapsed() >= self.debounce_duration {
            self.flush()
        } else {
            Ok(())
        }
    }

    /// Whether there are in-memory changes not yet written to disk.
    ///
    /// The debounce timer is what normally acts on this; it is exposed so a
    /// caller (and the tests) can confirm a mutation was actually recorded.
    #[cfg(test)]
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn update<F>(&mut self, f: F) -> Result<(), ConfigError>
    where
        F: FnOnce(&mut AppSettings),
    {
        f(&mut self.current);
        self.dirty = true;
        self.last_updated = Instant::now();
        Ok(())
    }

    pub fn fallback() -> Self {
        Self {
            // A fallback has no known authoritative config path. Keep changes
            // in memory rather than creating a settings.toml in the CWD.
            manager: None,
            current: AppSettings::default(),
            dirty: false,
            last_updated: Instant::now(),
            debounce_duration: Duration::from_secs(2),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    const TEST_DEBOUNCE: Duration = Duration::from_secs(10);

    #[test]
    fn master_volume_gain_has_equal_decibel_steps_and_exact_endpoints() {
        assert_eq!(master_volume_gain(0), 0.0);
        assert_eq!(master_volume_gain(1), 10.0_f32.powf(-60.0 / 20.0));
        assert_eq!(master_volume_gain(100), 1.0);
        assert_eq!(master_volume_gain(u8::MAX), 1.0);

        let expected_ratio = 10.0_f32.powf(60.0 / (20.0 * 99.0));
        let mut previous_gain = master_volume_gain(0);
        for level in 1..=100 {
            let gain = master_volume_gain(level);
            assert!(
                gain > previous_gain,
                "gain should increase at level {level}"
            );
            assert!((0.0..=1.0).contains(&gain));
            if level > 1 {
                let ratio = gain / previous_gain;
                assert!(
                    (ratio - expected_ratio).abs() < 1e-6,
                    "level {level} has an unequal dB step: ratio {ratio}"
                );
            }
            previous_gain = gain;
        }
    }

    fn handler(path: impl Into<std::path::PathBuf>) -> SettingsHandler {
        SettingsHandler::with_manager(ConfigManager::with_path(path), TEST_DEBOUNCE)
    }

    #[test]
    fn genre_filter_mode_defaults_to_blacklist() {
        assert_eq!(
            DiscoverySettings::default().genre_filter_mode,
            GenreFilterMode::Blacklist
        );
        assert_eq!(
            AppSettings::default().discovery.genre_filter_mode,
            GenreFilterMode::Blacklist
        );
    }

    #[test]
    fn v0_migration_keeps_legacy_default_behavior_and_rejects_unsupported_versions() {
        assert_eq!(
            AppSettings::migrate(0, "unknown legacy content")
                .unwrap()
                .version,
            2
        );
        assert!(matches!(
            AppSettings::migrate(7, "version = 7\nconfig = {}\n"),
            Err(ConfigError::Migration(_))
        ));
    }

    #[test]
    fn whitelist_mode_serializes_and_reloads() {
        let dir = tempdir().unwrap();
        let manager = ConfigManager::<AppSettings>::with_path(dir.path().join("settings.toml"));
        let mut settings = AppSettings::default();
        settings.discovery.genre_filter_mode = GenreFilterMode::Whitelist;

        manager.save(&settings).unwrap();
        let loaded = manager.load().unwrap();

        assert_eq!(loaded.version, 2);
        assert_eq!(
            loaded.discovery.genre_filter_mode,
            GenreFilterMode::Whitelist
        );
    }

    #[test]
    fn v1_migration_preserves_settings_and_backs_up_original_envelope() {
        #[derive(Serialize)]
        struct V1Envelope<'a> {
            version: u32,
            config: &'a V1AppSettings,
        }

        #[derive(Serialize)]
        struct V1AppSettings {
            version: u32,
            audio: AudioSettings,
            visuals: VisualSettings,
            discovery: V1DiscoverySettings,
            observability: ObservabilitySettings,
        }

        #[derive(Serialize)]
        struct V1DiscoverySettings {
            genre_filters: HashSet<String>,
        }

        let mut genre_filters = HashSet::new();
        genre_filters.insert("ambient".to_owned());
        genre_filters.insert("jazz".to_owned());
        let v1_config = V1AppSettings {
            version: 1,
            audio: AudioSettings {
                output_device: Some("USB DAC".to_owned()),
                master_volume: 63,
            },
            visuals: VisualSettings {
                artwork_mode: ArtworkMode::SideBar,
                palette_mode: PaletteMode::Fixed,
                refresh_rate: 37,
                ..VisualSettings::default()
            },
            discovery: V1DiscoverySettings { genre_filters },
            observability: ObservabilitySettings {
                auto_show_logs: false,
                auto_show_stats: true,
                log_level: LogLevel::Debug,
            },
        };
        let original = toml::to_string_pretty(&V1Envelope {
            version: 1,
            config: &v1_config,
        })
        .unwrap()
        .into_bytes();
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        fs::write(&path, &original).unwrap();
        let manager = ConfigManager::<AppSettings>::with_path(&path);

        let migrated = manager.load().unwrap();

        assert_eq!(migrated.version, 2);
        assert_eq!(migrated.audio.output_device.as_deref(), Some("USB DAC"));
        assert_eq!(migrated.audio.master_volume, 63);
        assert_eq!(migrated.visuals.artwork_mode, ArtworkMode::SideBar);
        assert_eq!(migrated.visuals.palette_mode, PaletteMode::Fixed);
        assert_eq!(migrated.visuals.refresh_rate, 37);
        assert_eq!(
            migrated.discovery.genre_filters,
            v1_config.discovery.genre_filters
        );
        assert_eq!(
            migrated.discovery.genre_filter_mode,
            GenreFilterMode::Blacklist
        );
        assert!(!migrated.observability.auto_show_logs);
        assert!(migrated.observability.auto_show_stats);
        assert_eq!(migrated.observability.log_level, LogLevel::Debug);
        assert_eq!(fs::read(path.with_extension("toml.bak")).unwrap(), original);

        let canonical: toml::Value = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            canonical.get("version").and_then(toml::Value::as_integer),
            Some(2)
        );
        assert_eq!(
            manager.load().unwrap().discovery.genre_filter_mode,
            GenreFilterMode::Blacklist
        );
    }

    #[test]
    fn load_migrates_legacy_config_and_never_writes_back_to_it() {
        let dir = tempdir().unwrap();
        let canonical_path = dir.path().join("settings.toml");
        let legacy_path = dir.path().join("bandmix_settings.toml");
        let legacy_manager = ConfigManager::<AppSettings>::with_path(&legacy_path);
        let mut legacy_settings = AppSettings::default();
        legacy_settings.audio.master_volume = 64;
        legacy_manager.save(&legacy_settings).unwrap();
        let original_bytes = fs::read(&legacy_path).unwrap();

        let mut settings = SettingsHandler::load_from_manager(
            ConfigManager::with_path(&canonical_path),
            TEST_DEBOUNCE,
        )
        .unwrap();

        assert_eq!(settings.current.audio.master_volume, 64);
        assert_eq!(fs::read(&canonical_path).unwrap(), original_bytes);
        assert_eq!(fs::read(&legacy_path).unwrap(), original_bytes);

        settings
            .update(|current| current.audio.master_volume = 29)
            .unwrap();
        settings.flush().unwrap();

        assert_eq!(
            ConfigManager::<AppSettings>::with_path(&canonical_path)
                .load()
                .unwrap()
                .audio
                .master_volume,
            29
        );
        assert_eq!(fs::read(&legacy_path).unwrap(), original_bytes);
    }

    #[test]
    fn canonical_config_wins_without_reading_or_changing_legacy_file() {
        let dir = tempdir().unwrap();
        let canonical_path = dir.path().join("settings.toml");
        let legacy_path = dir.path().join("bandmix_settings.toml");
        let mut canonical_settings = AppSettings::default();
        canonical_settings.audio.master_volume = 31;
        ConfigManager::<AppSettings>::with_path(&canonical_path)
            .save(&canonical_settings)
            .unwrap();
        fs::write(&legacy_path, b"legacy bytes remain exactly as-is").unwrap();
        let original_legacy = fs::read(&legacy_path).unwrap();

        let settings = SettingsHandler::load_from_manager(
            ConfigManager::with_path(&canonical_path),
            TEST_DEBOUNCE,
        )
        .unwrap();

        assert_eq!(settings.current.audio.master_volume, 31);
        assert_eq!(fs::read(&legacy_path).unwrap(), original_legacy);
    }

    #[test]
    fn legacy_config_migration_error_preserves_source_and_is_returned() {
        let dir = tempdir().unwrap();
        let canonical_path = dir.path().join("settings.toml");
        let legacy_path = dir.path().join("bandmix_settings.toml");
        let invalid_contents = b"not a valid config";
        fs::write(&legacy_path, invalid_contents).unwrap();

        assert!(SettingsHandler::load_from_manager(
            ConfigManager::with_path(&canonical_path),
            TEST_DEBOUNCE,
        )
        .is_err());
        assert_eq!(fs::read(&legacy_path).unwrap(), invalid_contents);
        assert_eq!(fs::read(&canonical_path).unwrap(), invalid_contents);
    }

    #[test]
    fn copied_legacy_config_schema_migration_backs_up_at_canonical_path() {
        let dir = tempdir().unwrap();
        let canonical_path = dir.path().join("settings.toml");
        let legacy_path = dir.path().join("bandmix_settings.toml");
        let old_schema = b"version = 0\n[config]\n";
        fs::write(&legacy_path, old_schema).unwrap();

        let settings = SettingsHandler::load_from_manager(
            ConfigManager::with_path(&canonical_path),
            TEST_DEBOUNCE,
        )
        .unwrap();

        assert_eq!(
            settings.current.audio.master_volume,
            AppSettings::default().audio.master_volume
        );
        assert_eq!(fs::read(&legacy_path).unwrap(), old_schema);
        assert_eq!(
            fs::read(canonical_path.with_extension("toml.bak")).unwrap(),
            old_schema
        );
        assert_eq!(
            ConfigManager::<AppSettings>::with_path(&canonical_path)
                .load()
                .unwrap()
                .audio
                .master_volume,
            AppSettings::default().audio.master_volume
        );
    }

    #[test]
    fn load_initializes_missing_config_at_injected_path() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("settings.toml");
        let settings = SettingsHandler::load_from_manager(
            ConfigManager::with_path(&config_path),
            TEST_DEBOUNCE,
        )
        .unwrap();

        assert_eq!(
            settings.current.audio.master_volume,
            AppSettings::default().audio.master_volume
        );
        assert!(!settings.is_dirty());
        assert!(config_path.exists());
        assert_eq!(
            ConfigManager::<AppSettings>::with_path(&config_path)
                .load()
                .unwrap()
                .audio
                .master_volume,
            AppSettings::default().audio.master_volume
        );
    }

    #[test]
    fn failed_injected_load_fallback_stays_memory_only() {
        let dir = tempdir().unwrap();
        let invalid_parent = dir.path().join("not-a-directory");
        fs::write(&invalid_parent, b"block directory creation").unwrap();
        let invalid_path = invalid_parent.join("settings.toml");

        assert!(SettingsHandler::load_from_manager(
            ConfigManager::with_path(&invalid_path),
            TEST_DEBOUNCE,
        )
        .is_err());

        let mut settings = SettingsHandler::fallback();
        settings
            .update(|current| current.audio.master_volume = 55)
            .unwrap();
        settings.flush().unwrap();

        assert!(settings.manager.is_none());
        assert!(settings.is_dirty());
        assert_eq!(settings.current.audio.master_volume, 55);
    }

    #[test]
    fn update_marks_dirty_and_changes_only_memory() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("settings.toml");
        let mut settings = handler(&config_path);

        settings
            .update(|current| current.audio.master_volume = 37)
            .unwrap();

        assert!(settings.is_dirty());
        assert_eq!(settings.current.audio.master_volume, 37);
        assert!(!config_path.exists());
        assert!(!dir.path().join("settings.toml.lock").exists());
    }

    #[test]
    fn try_flush_waits_for_debounce_then_persists_and_clears_dirty() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("settings.toml");
        let mut settings = handler(&config_path);
        settings
            .update(|current| current.audio.master_volume = 61)
            .unwrap();

        settings.try_flush().unwrap();

        assert!(settings.is_dirty());
        assert!(!config_path.exists());

        settings.last_updated = Instant::now() - TEST_DEBOUNCE - Duration::from_secs(1);
        settings.try_flush().unwrap();

        assert!(!settings.is_dirty());
        assert_eq!(
            ConfigManager::<AppSettings>::with_path(&config_path)
                .load()
                .unwrap()
                .audio
                .master_volume,
            61
        );
        fs::write(&config_path, b"write count sentinel").unwrap();
        settings.try_flush().unwrap();
        assert_eq!(fs::read(&config_path).unwrap(), b"write count sentinel");
    }

    #[test]
    fn explicit_flush_persists_latest_update_and_round_trips() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("settings.toml");
        let mut settings = handler(&config_path);
        settings
            .update(|current| current.audio.master_volume = 20)
            .unwrap();
        settings
            .update(|current| {
                current.audio.master_volume = 82;
                current.visuals.refresh_rate = 45;
            })
            .unwrap();

        settings.flush().unwrap();

        assert!(!settings.is_dirty());
        let loaded = ConfigManager::<AppSettings>::with_path(&config_path)
            .load()
            .unwrap();
        assert_eq!(loaded.audio.master_volume, 82);
        assert_eq!(loaded.visuals.refresh_rate, 45);
    }

    #[test]
    fn no_op_flush_does_not_write_or_rewrite_config() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("settings.toml");
        let mut settings = handler(&config_path);

        settings.flush().unwrap();
        assert!(!config_path.exists());
        assert!(!dir.path().join("settings.toml.lock").exists());

        settings
            .update(|current| current.audio.master_volume = 73)
            .unwrap();
        settings.flush().unwrap();
        fs::write(&config_path, b"external replacement").unwrap();

        settings.flush().unwrap();

        assert_eq!(fs::read(&config_path).unwrap(), b"external replacement");
        assert!(!settings.is_dirty());
    }

    #[test]
    fn failed_save_preserves_dirty_state_for_retry() {
        let dir = tempdir().unwrap();
        let blocked_parent = dir.path().join("blocked");
        fs::write(&blocked_parent, b"not a directory").unwrap();
        let config_path = blocked_parent.join("settings.toml");
        let mut settings = handler(&config_path);
        settings
            .update(|current| current.audio.master_volume = 48)
            .unwrap();

        assert!(settings.flush().is_err());
        assert!(settings.is_dirty());

        fs::remove_file(&blocked_parent).unwrap();
        fs::create_dir(&blocked_parent).unwrap();
        settings.flush().unwrap();

        assert!(!settings.is_dirty());
        assert_eq!(
            ConfigManager::<AppSettings>::with_path(&config_path)
                .load()
                .unwrap()
                .audio
                .master_volume,
            48
        );
    }

    #[test]
    fn network_settings_default_and_clamp_hand_edited_values() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("settings.toml");
        let manager = ConfigManager::<AppSettings>::with_path(&config_path);
        manager.save(&AppSettings::default()).unwrap();
        let mut doc: toml::Value =
            toml::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
        doc.get_mut("config")
            .unwrap()
            .as_table_mut()
            .unwrap()
            .remove("network");
        fs::write(&config_path, toml::to_string(&doc).unwrap()).unwrap();

        let loaded = SettingsHandler::load_from_manager(
            ConfigManager::with_path(&config_path),
            TEST_DEBOUNCE,
        )
        .unwrap();
        assert_eq!(loaded.current.network.request_timeout_secs, 60);
        assert_eq!(loaded.current.network.max_retries, 12);

        let clamped_toml = r#"
request_timeout_secs = 0
max_retries = 999
"#;
        let clamped: NetworkSettings = toml::from_str(clamped_toml).unwrap();
        assert_eq!(clamped.request_timeout_secs, HTTP_TIMEOUT_SECS_MIN);
        assert_eq!(clamped.max_retries, HTTP_MAX_RETRIES_MAX);
    }
}
