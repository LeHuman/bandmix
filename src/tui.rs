mod meters;
mod reactive;
mod terminal;

use crate::album_art::{AlbumArt, ArtPalette};
use crate::discovery::Entry;
use crate::log_buffer::LogBuffer;
use crate::settings::{
    ArtworkMode, GenreFilterMode, GlowPattern, PaletteMode, ReactiveMode, VisualLineMode,
};
use crate::ControlInbox;
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind},
    execute,
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Layout, Margin, Rect, Size},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Clear, List, ListItem, ListState, Paragraph},
    Terminal,
};
use souvlaki::{MediaControlEvent, SeekDirection};
use std::{
    collections::{HashSet, VecDeque},
    io,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[cfg(test)]
use std::cell::RefCell;

#[cfg(test)]
thread_local! {
    static TEST_DISCOVERY_PHASE: RefCell<Option<crate::discovery::DiscoveryPhase>> =
        const { RefCell::new(None) };
}

const LOG_PANEL_HEIGHT: u16 = 7;

/// Minimum media-panel width for either cover presentation.
///
/// Below this the frame cannot spare columns for art without shredding the
/// text, so width alone decides *whether* art appears at all; height and aspect
/// then decide *which* presentation is used.
const ART_MIN_MEDIA_WIDTH: u16 = 50;
/// Minimum media-panel height for either cover presentation.
const ART_MIN_MEDIA_HEIGHT: u16 = 6;
/// Media-panel height at which the cover may take over the whole frame.
///
/// Below this the immersive cover would sit behind little more than the header
/// rows, so the art reads as noise under the text instead of atmosphere behind
/// it. This is measured after the seek bar, log panel and help line are taken
/// out, so opening the log panel can hand a frame back to the compact status.
const BACKGROUND_MIN_MEDIA_HEIGHT: u16 = 10;
/// Widest media-panel aspect, in hundredths of `width / height` in cells, that
/// still gets the immersive full-frame cover.
///
/// Terminal cells are roughly twice as tall as they are wide, so a cell ratio of
/// 6.00 is about 3:1 on screen. Past that the panel is a letterbox strip: the
/// cover has to crop away most of the image to fill it, and the text it sits
/// under has nowhere to breathe. Such a panel is wide but not *tall*, so it
/// falls through to the compact one-line status instead.
const BACKGROUND_MAX_ASPECT_X100: u32 = 600;
/// Columns the sidebar cover reserves, before the gutter.
const SIDEBAR_MIN_ART_WIDTH: u16 = 12;
const SIDEBAR_MAX_ART_WIDTH: u16 = 20;
/// Columns of text that must survive next to the sidebar cover.
///
/// The now-playing and meta rows are the reason the frame exists, so the
/// sidebar yields to them rather than squeezing them into a ragged column.
const SIDEBAR_MIN_TEXT_WIDTH: u16 = 32;

/// Columns kept clear to the right of the right-aligned metrics line.
const METRICS_RIGHT_PAD: u16 = 2;
/// Columns kept clear to the left of the metrics line, so it never butts up
/// against the track text it shares a row with.
const METRICS_MIN_LEFT_GAP: u16 = 2;
/// Joiner between metrics fields in the full form.
const METRICS_SEPARATOR: &str = " | ";
/// Joiner between metrics fields in the compact form.
const METRICS_SEPARATOR_COMPACT: &str = " ";
/// Quiet separator between the primary genre and optional secondary tag on the
/// header metadata row.
const HEADER_TAG_SEPARATOR: &str = " · ";
/// Single-scalar width-2 icon for the Genre/Tag metadata row, aligned with the
/// Artist/Album/Track icons.
const GENRE_ROW_ICON: &str = "🔖";
/// Minimum display columns required to show a clipped genre/tag value when the
/// full text does not fit, avoiding a lone label or unreadable one-letter stub.
const MIN_CLIPPED_GENRE_WIDTH: u16 = 4;
/// Effects emitted by settings changes and applied at a frame boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsEffect {
    /// Apply a new `auto_show_logs` default to the live log panel.
    ApplyAutoShowLogs(bool),
    /// Apply a new `auto_show_stats` default to the live metrics line.
    ApplyAutoShowStats(bool),
    /// Apply a new `observability.log_level` to the live tracing subscriber.
    ApplyLogLevel(crate::settings::LogLevel),
    UpdateRefreshRate(u32),
    ReconfigureAudio(Option<String>),
    ApplyMasterVolume(u8),
    /// Apply a new genre filter to discovery. Both fields are already saved,
    /// as `discovery.genre_filters` and `discovery.genre_filter_mode`. An
    /// empty `genres` means every genre, whatever the mode.
    ///
    /// The TUI only keeps the latest one for
    /// [`TuiApp::take_genre_filter_request`]; discovery applies it to later
    /// album admissions without re-filtering current or queued songs.
    ApplyGenreFilters {
        genres: HashSet<String>,
        mode: GenreFilterMode,
    },
}

fn genre_mode_label(mode: GenreFilterMode) -> &'static str {
    match mode {
        GenreFilterMode::Blacklist => "blacklist",
        GenreFilterMode::Whitelist => "whitelist",
    }
}

/// What the mode does, in the words the picker shows beside it.
fn genre_mode_description(mode: GenreFilterMode) -> &'static str {
    match mode {
        GenreFilterMode::Blacklist => "skip checked",
        GenreFilterMode::Whitelist => "only checked",
    }
}

fn genre_mode_toggled(mode: GenreFilterMode) -> GenreFilterMode {
    match mode {
        GenreFilterMode::Blacklist => GenreFilterMode::Whitelist,
        GenreFilterMode::Whitelist => GenreFilterMode::Blacklist,
    }
}

/// Genres the filter picker lists, as the canonical `Display` strings of
/// `bandcamp::api::Genre`, in enum order.
///
/// `all` is left out because it is not a genre to filter. The picker shows it
/// as the "all genres" row, which is the empty filter set.
fn filter_genres() -> &'static [&'static str] {
    crate::bandcamp::api::Genre::filter_slugs()
}

/// Columns the settings category column takes, before the detail pane.
const SETTINGS_MASTER_WIDTH: u16 = 20;
/// Panel width at and above which both columns are shown side by side.
///
/// Below this the two columns would each be too narrow to hold a label and its
/// value, so the panel drills down to the focused column at full width instead
/// of clipping both. The split needs the category column, a value wide enough to
/// read, and the borders and padding around them.
const SETTINGS_SPLIT_MIN_WIDTH: u16 = 58;
/// Smallest frame the settings panel will draw into.
///
/// Below this even a single drilled-down column cannot hold a readable row, so
/// the panel says so in one line instead of rendering noise.
const SETTINGS_MIN_WIDTH: u16 = 24;
const SETTINGS_MIN_HEIGHT: u16 = 6;
/// Step applied to numeric options by `←`/`→` while the detail pane is focused.
const VOLUME_STEP: u8 = 5;
/// Ordered capped refresh-rate presets (in FPS) stepped through by `←`/`→`.
///
/// `REFRESH_RATE_UNCAPPED` (`0`) sits immediately past `REFRESH_RATE_MAX`, so
/// `→` always moves toward higher frame rates and `←` moves toward lower caps,
/// saturating at both ends.
const REFRESH_RATE_PRESETS: &[u32] = &[
    crate::settings::REFRESH_RATE_MIN,
    10,
    15,
    20,
    30,
    45,
    60,
    75,
    90,
    120,
    144,
    165,
    crate::settings::REFRESH_RATE_MAX,
];

#[derive(PartialEq, Clone, Copy)]
pub enum LogVisibilityMode {
    Auto,
    Manual,
}

/// Which of the settings panel's two columns takes arrow keys.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum SettingsFocus {
    /// The category list on the left.
    Master,
    /// The option list for the selected category, on the right.
    Detail,
}

/// A top-level settings category, i.e. one row of the master column.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum SettingsCategory {
    Audio,
    Visuals,
    Discovery,
    Observability,
}

impl SettingsCategory {
    /// Every category, in the order the master column lists them.
    pub const ALL: [Self; 4] = [
        Self::Audio,
        Self::Visuals,
        Self::Discovery,
        Self::Observability,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Audio => "Audio",
            Self::Visuals => "Visuals",
            // The enum names predate the labels; only the labels are shown.
            Self::Discovery => "Filters",
            Self::Observability => "UI",
        }
    }

    /// The options this category shows in the detail pane, in order.
    pub fn options(self) -> &'static [SettingsOption] {
        match self {
            Self::Audio => &[SettingsOption::OutputDevice, SettingsOption::MasterVolume],
            Self::Visuals => &[
                SettingsOption::ArtworkMode,
                SettingsOption::PaletteMode,
                SettingsOption::RefreshRate,
                SettingsOption::ReactiveVisuals,
                SettingsOption::VisualTiming,
                SettingsOption::VisualLine,
                SettingsOption::GlowPattern,
                SettingsOption::GlowIntensity,
            ],
            Self::Discovery => &[SettingsOption::GenreFilters],
            Self::Observability => &[
                SettingsOption::AutoShowLogs,
                SettingsOption::AutoShowStats,
                SettingsOption::LogLevel,
            ],
        }
    }
}

/// A single editable setting, i.e. one row of the detail pane.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum SettingsOption {
    OutputDevice,
    MasterVolume,
    ArtworkMode,
    PaletteMode,
    RefreshRate,
    ReactiveVisuals,
    VisualTiming,
    VisualLine,
    GlowPattern,
    GlowIntensity,
    GenreFilters,
    AutoShowLogs,
    AutoShowStats,
    LogLevel,
}

/// How an option is edited, which is also what the hint row advertises.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
enum OptionKind {
    /// `Enter` cycles through a fixed set of values.
    Enum,
    /// `Space` flips it.
    Toggle,
    /// `←`/`→` step it within its bounds.
    Number,
    /// `Enter` opens a picker that stages a draft. Only its apply key saves.
    Picker,
}

impl SettingsOption {
    fn label(self) -> &'static str {
        match self {
            Self::OutputDevice => "output device",
            Self::MasterVolume => "master volume",
            Self::ArtworkMode => "artwork mode",
            Self::PaletteMode => "palette mode",
            Self::RefreshRate => "refresh rate",
            Self::ReactiveVisuals => "reactive visuals",
            Self::VisualTiming => "visual timing",
            Self::VisualLine => "visual line",
            Self::GlowPattern => "bg pattern",
            Self::GlowIntensity => "bg glow",
            Self::GenreFilters => "genre filters",
            Self::AutoShowLogs => "auto show logs",
            Self::AutoShowStats => "auto show stats",
            Self::LogLevel => "log level",
        }
    }

    fn kind(self) -> OptionKind {
        match self {
            Self::ArtworkMode
            | Self::PaletteMode
            | Self::VisualLine
            | Self::GlowPattern
            | Self::LogLevel => OptionKind::Enum,
            Self::MasterVolume | Self::RefreshRate | Self::VisualTiming | Self::GlowIntensity => {
                OptionKind::Number
            }
            Self::OutputDevice | Self::GenreFilters | Self::ReactiveVisuals => OptionKind::Picker,
            Self::AutoShowLogs | Self::AutoShowStats => OptionKind::Toggle,
        }
    }

    /// The option's current value, rendered for the detail pane.
    fn value(self, settings: &crate::settings::AppSettings) -> String {
        match self {
            Self::OutputDevice => settings
                .audio
                .output_device
                .clone()
                .unwrap_or_else(|| "system default".to_string()),
            Self::MasterVolume => format!("{}%", settings.audio.master_volume),
            Self::ArtworkMode => settings.visuals.artwork_mode.label().to_string(),
            Self::PaletteMode => settings.visuals.palette_mode.label().to_string(),
            Self::RefreshRate => refresh_rate_value(settings.visuals.refresh_rate),
            Self::ReactiveVisuals => settings.visuals.reactive.label().to_owned(),
            Self::VisualTiming => {
                visual_timing_value(settings.visuals.visual_delay_ms, settings.visuals.reactive)
            }
            Self::VisualLine => settings.visuals.visual_line.label().to_string(),
            Self::GlowPattern => settings.visuals.glow_pattern.label().to_string(),
            Self::GlowIntensity => format!("{}%", settings.visuals.glow_intensity_pct),
            Self::GenreFilters => {
                let filters = &settings.discovery.genre_filters;
                if filters.is_empty() {
                    ALL_GENRES_LABEL.to_string()
                } else {
                    // A HashSet has no order of its own, so sort for a stable
                    // row that does not reshuffle between frames.
                    let mut names: Vec<&str> = filters.iter().map(String::as_str).collect();
                    names.sort_unstable();
                    format!(
                        "{}: {}",
                        genre_mode_label(settings.discovery.genre_filter_mode),
                        names.join(", ")
                    )
                }
            }
            Self::AutoShowLogs => bool_label(settings.observability.auto_show_logs),
            Self::AutoShowStats => bool_label(settings.observability.auto_show_stats),
            Self::LogLevel => settings.observability.log_level.label().to_string(),
        }
    }

    /// The key hint shown beside the option, matching its [`OptionKind`].
    fn hint(self) -> &'static str {
        match self.kind() {
            OptionKind::Enum => "enter",
            OptionKind::Toggle => "space",
            OptionKind::Number => "←/→",
            OptionKind::Picker => "enter…",
        }
    }
}

fn bool_label(value: bool) -> String {
    if value {
        "on".to_string()
    } else {
        "off".to_string()
    }
}

fn refresh_rate_value(fps: u32) -> String {
    if fps == crate::settings::REFRESH_RATE_UNCAPPED {
        "uncapped".to_string()
    } else {
        format!("{fps} fps")
    }
}

/// Render the `visual timing` setting value for the detail pane.
///
/// Positive values lag visuals in all modes; negative values lead visuals in
/// Stems mode only (while mix beat and fallback stay real-time). A persisted
/// negative offset in non-Stems modes is left untouched in config and labeled
/// as inactive / stems-only.
fn visual_timing_value(delay_ms: i32, mode: ReactiveMode) -> String {
    match delay_ms.cmp(&0) {
        std::cmp::Ordering::Equal => "0 ms".to_string(),
        std::cmp::Ordering::Greater => format!("+{delay_ms} ms lag"),
        std::cmp::Ordering::Less => match mode {
            ReactiveMode::Stems => format!("{delay_ms} ms lead · stems (beat real-time)"),
            ReactiveMode::Off | ReactiveMode::Bands | ReactiveMode::Enhanced => {
                format!("{delay_ms} ms lead · inactive (stems only)")
            }
        },
    }
}

/// What the audio output is actually doing, shown beside the saved device.
///
/// This is reduced from an `AudioSnapshot` into owned strings, so a frame never
/// holds a stream lease. The saved device is only the request; this is the
/// outcome, and it never names the saved device as playing unless it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OutputStatus {
    /// The requested output is playing. `default_device` names the device the
    /// system default resolved to, and is `None` for a named selection.
    Active { default_device: Option<String> },
    /// The requested device could not be used, so another one is playing.
    Fallback { playing: String },
    /// A new output is opening while the previous one keeps playing.
    Switching,
    /// A new output is opening and nothing is playing yet.
    Connecting,
    /// The latest output request failed. `still_on` names the previous output
    /// if it is still playing.
    Failed { still_on: Option<String> },
    /// Nothing is playing and nothing is being opened.
    Unavailable,
}

/// Label of the output status line in the Audio detail pane. It is as wide as
/// the option labels, so the status lines up with their values.
const OUTPUT_STATUS_LABEL: &str = "output status";

impl OutputStatus {
    pub(crate) fn from_snapshot(snapshot: &crate::audio_manager::AudioSnapshot) -> Self {
        use crate::audio_manager::AudioOutputStatus;

        let active = snapshot.active.as_ref();

        // A request newer than the accepted output is still being worked on, or
        // has failed. Either way the accepted output is not what was asked for.
        if snapshot.request_generation != snapshot.active_generation {
            return match &snapshot.candidate_status {
                Some(AudioOutputStatus::Failed(_)) => Self::Failed {
                    still_on: active.map(|active| active.resolved_device.clone()),
                },
                _ if active.is_some() => Self::Switching,
                _ => Self::Connecting,
            };
        }

        match active {
            Some(active) => match &active.status {
                AudioOutputStatus::Stable => Self::Active {
                    default_device: snapshot
                        .desired_device
                        .is_none()
                        .then(|| active.resolved_device.clone()),
                },
                AudioOutputStatus::DegradedFallback => Self::Fallback {
                    playing: active.resolved_device.clone(),
                },
                AudioOutputStatus::Reconfiguring => Self::Switching,
                AudioOutputStatus::Failed(_) => Self::Failed { still_on: None },
            },
            None => match &snapshot.status {
                AudioOutputStatus::Failed(_) => Self::Failed { still_on: None },
                AudioOutputStatus::Reconfiguring => Self::Connecting,
                _ => Self::Unavailable,
            },
        }
    }

    /// The one word that must survive on any width. It leads the line, so
    /// truncation always cuts the device name before it.
    fn keyword(&self) -> &'static str {
        match self {
            Self::Active { .. } => "active",
            Self::Fallback { .. } => "fallback",
            Self::Switching => "switching",
            Self::Connecting => "connecting",
            Self::Failed { .. } => "failed",
            Self::Unavailable => "unavailable",
        }
    }

    /// What follows the keyword: the device actually playing, where there is
    /// one. Empty when the keyword says everything.
    fn detail(&self) -> String {
        match self {
            Self::Active {
                default_device: Some(device),
            } => format!(" · {device}"),
            Self::Fallback { playing } => format!(" to {playing}"),
            Self::Failed {
                still_on: Some(device),
            } => format!(" · still on {device}"),
            _ => String::new(),
        }
    }

    fn color(&self) -> Color {
        match self {
            Self::Active { .. } => Color::Green,
            Self::Fallback { .. } => Color::Yellow,
            Self::Switching | Self::Connecting => Color::Gray,
            Self::Failed { .. } | Self::Unavailable => Color::Red,
        }
    }
}

/// Cursor position and focus for the settings panel.
///
/// This holds only navigation state. Values live in `SettingsHandler`, so
/// nothing here can drift out of sync with what gets persisted.
pub struct SettingsView {
    category: usize,
    option: usize,
    focus: SettingsFocus,
}

impl Default for SettingsView {
    fn default() -> Self {
        Self {
            category: 0,
            option: 0,
            focus: SettingsFocus::Master,
        }
    }
}

impl SettingsView {
    pub fn selected_category(&self) -> SettingsCategory {
        SettingsCategory::ALL[self.category.min(SettingsCategory::ALL.len() - 1)]
    }

    fn options(&self) -> &'static [SettingsOption] {
        self.selected_category().options()
    }

    /// The highlighted option, or `None` when the category has no options.
    pub fn selected_option(&self) -> Option<SettingsOption> {
        let options = self.options();
        options
            .get(self.option.min(options.len().saturating_sub(1)))
            .copied()
    }

    /// Move down one row in the focused column, wrapping to the top.
    fn select_next(&mut self) {
        match self.focus {
            SettingsFocus::Master => {
                self.category = (self.category + 1) % SettingsCategory::ALL.len();
                // A new category has its own option list, so the old index may
                // not exist in it.
                self.option = 0;
            }
            SettingsFocus::Detail => {
                let len = self.options().len();
                if len > 0 {
                    self.option = (self.option + 1) % len;
                }
            }
        }
    }

    /// Move up one row in the focused column, wrapping to the bottom.
    fn select_previous(&mut self) {
        match self.focus {
            SettingsFocus::Master => {
                let len = SettingsCategory::ALL.len();
                self.category = (self.category + len - 1) % len;
                self.option = 0;
            }
            SettingsFocus::Detail => {
                let len = self.options().len();
                if len > 0 {
                    self.option = (self.option + len - 1) % len;
                }
            }
        }
    }

    /// Hand focus to the detail pane, if the category has anything to edit.
    fn focus_detail(&mut self) {
        if !self.options().is_empty() {
            self.focus = SettingsFocus::Detail;
            self.option = self.option.min(self.options().len() - 1);
        }
    }

    fn focus_master(&mut self) {
        self.focus = SettingsFocus::Master;
    }
}

/// Value of the genre filter row, and the label of the picker row, when no
/// genre is checked. The empty set lets every genre through.
const ALL_GENRES_LABEL: &str = "all genres";

/// Note above the genre picker. Discovery applies a new filter to the albums
/// it admits next, so the picker says so rather than implying a reshuffle.
const GENRE_FILTER_NOTE: &str =
    "Applies to newly discovered albums; current and queued songs stay unchanged.";

/// A staged edit open over the settings panel.
///
/// The picker holds a draft. Moving and checking rows changes only the draft:
/// nothing is saved and no effect is queued until the user applies it, and
/// `Esc` drops it. This is what keeps browsing devices from switching audio.
enum SettingsPicker {
    Output(OutputPicker),
    Genres(GenrePicker),
    Reactive { staged: ReactiveMode, cursor: usize },
}

const REACTIVE_MODES: [ReactiveMode; 4] = [
    ReactiveMode::Off,
    ReactiveMode::Bands,
    ReactiveMode::Enhanced,
    ReactiveMode::Stems,
];

/// What a key press on a picker row asks for.
#[derive(PartialEq, Eq)]
enum PickerAction {
    /// The draft changed, or nothing happened. The picker stays open.
    Stay,
    Apply,
}

impl SettingsPicker {
    fn row_count(&self) -> usize {
        match self {
            Self::Output(picker) => picker.choices.len() + 1,
            Self::Genres(_) => genre_row_apply() + 1,
            Self::Reactive { .. } => REACTIVE_MODES.len() + 1,
        }
    }

    fn cursor_mut(&mut self) -> &mut usize {
        match self {
            Self::Output(picker) => &mut picker.cursor,
            Self::Genres(picker) => &mut picker.cursor,
            Self::Reactive { cursor, .. } => cursor,
        }
    }

    /// Move the cursor, wrapping like the panel's own lists do.
    fn move_cursor(&mut self, forward: bool) {
        let len = self.row_count();
        let cursor = self.cursor_mut();
        *cursor = if forward {
            (*cursor + 1) % len
        } else {
            (*cursor + len - 1) % len
        };
    }

    fn jump(&mut self, to_end: bool) {
        let last = self.row_count() - 1;
        *self.cursor_mut() = if to_end { last } else { 0 };
    }

    /// `Enter` or `Space` on the cursor row.
    fn activate(&mut self) -> PickerAction {
        match self {
            Self::Output(picker) => {
                if picker.cursor >= picker.choices.len() {
                    return PickerAction::Apply;
                }
                picker.staged = picker.cursor;
            }
            Self::Genres(picker) => match picker.cursor {
                GENRE_ROW_MODE => picker.mode = genre_mode_toggled(picker.mode),
                // "All genres" is the empty set, so checking it clears every
                // genre, and it cannot be unchecked on its own.
                GENRE_ROW_ALL => picker.genres.clear(),
                row if row == genre_row_apply() => return PickerAction::Apply,
                row => {
                    if let Some(&genre) = filter_genres().get(row - GENRE_ROW_FIRST) {
                        if !picker.genres.remove(genre) {
                            picker.genres.insert(genre.to_string());
                        }
                    }
                }
            },
            Self::Reactive { staged, cursor } => match REACTIVE_MODES.get(*cursor) {
                Some(mode) => *staged = *mode,
                None => return PickerAction::Apply,
            },
        }
        PickerAction::Stay
    }
}

/// Draft for the output device row.
struct OutputPicker {
    /// `None` is the system default, always the first choice.
    choices: Vec<Option<String>>,
    /// The saved device when the picker opened.
    saved: Option<String>,
    /// Whether the saved device was missing from the enumerated devices and
    /// only listed so the draft can start on it.
    saved_missing: bool,
    /// Index into `choices` of the staged choice.
    staged: usize,
    /// Cursor over `choices`, plus the apply row after them.
    cursor: usize,
}

impl OutputPicker {
    fn new(saved: Option<String>, devices: Vec<String>) -> Self {
        let mut choices: Vec<Option<String>> = vec![None];
        for device in devices {
            let device = Some(device);
            if !choices.contains(&device) {
                choices.push(device);
            }
        }
        // A saved device that is unplugged stays pickable, so the draft starts
        // on what is saved rather than silently on something else.
        let saved_missing = !choices.contains(&saved);
        if saved_missing {
            choices.push(saved.clone());
        }
        let staged = choices
            .iter()
            .position(|choice| *choice == saved)
            .unwrap_or(0);
        Self {
            choices,
            saved,
            saved_missing,
            staged,
            cursor: staged,
        }
    }

    fn staged(&self) -> Option<String> {
        self.choices[self.staged].clone()
    }
}

/// Picker rows for the genre filter: the mode, "all genres", each genre, then
/// apply.
const GENRE_ROW_MODE: usize = 0;
const GENRE_ROW_ALL: usize = 1;
const GENRE_ROW_FIRST: usize = 2;
fn genre_row_apply() -> usize {
    GENRE_ROW_FIRST + filter_genres().len()
}

/// Draft for the genre filter row.
struct GenrePicker {
    genres: HashSet<String>,
    mode: GenreFilterMode,
    saved_genres: HashSet<String>,
    saved_mode: GenreFilterMode,
    cursor: usize,
}

impl GenrePicker {
    fn new(saved_genres: HashSet<String>, saved_mode: GenreFilterMode) -> Self {
        Self {
            genres: saved_genres.clone(),
            mode: saved_mode,
            saved_genres,
            saved_mode,
            cursor: GENRE_ROW_MODE,
        }
    }

    fn changed(&self) -> bool {
        self.genres != self.saved_genres || self.mode != self.saved_mode
    }
}

pub struct TuiApp {
    pub current_track: Entry,
    pub is_paused: bool,
    pub position: Duration,
    pub duration: Option<Duration>,
    pub log_mode: LogVisibilityMode,
    pub logs_enabled: bool,
    pub logs_visible: bool,
    pub metrics_visible: bool,
    pub title_scroll_offset: f64,
    pub capture_frame: bool,
    pub settings: crate::settings::SettingsHandler,
    /// Cursor state for the settings panel. Present even while the panel is
    /// closed so reopening it lands where it was left.
    pub settings_view: SettingsView,
    pub settings_visible: bool,
    /// The staged edit over the panel, if one is open.
    settings_picker: Option<SettingsPicker>,
    /// The genre filter discovery should run with and has not taken yet.
    ///
    /// Seeded from the saved settings at startup, so the first take gets the
    /// persisted filter, then replaced by each explicit apply.
    genre_filter_request: Option<(HashSet<String>, GenreFilterMode)>,
    /// Lists output device names when the device picker opens. A seam so tests
    /// do not depend on the host's audio devices.
    device_lister: fn() -> Vec<String>,
    pending_effects: VecDeque<SettingsEffect>,
    audio_manager: Option<Arc<crate::audio_manager::AudioManager>>,
    /// Output snapshots, read at frame boundaries. Only an owned
    /// [`OutputStatus`] is kept, so the UI never retains a stream lease.
    output_rx: Option<tokio::sync::watch::Receiver<crate::audio_manager::AudioSnapshot>>,
    /// `None` until an audio manager is attached; the status line is hidden
    /// rather than guessing.
    output_status: Option<OutputStatus>,
    volume_tx: Option<tokio::sync::watch::Sender<u8>>,
    frame_interval: Option<Duration>,
    reactive: Option<crate::reactive::Controller>,
    reactive_bus: Option<Arc<crate::reactive::Bus>>,
    reactive_cues: crate::reactive::Cues,
    reactive_interpolation: crate::reactive::CueInterpolation,
}

/// A snapshot of the settings panel, taken alongside the rest of the frame.
///
/// The drawing path runs without the app mutex held, so it reads resolved rows
/// rather than borrowing `SettingsHandler`.
#[derive(Clone)]
pub(crate) struct SettingsFrame {
    category: usize,
    /// Label of the selected category, for the title in the drilled-down layout.
    category_label: &'static str,
    option: usize,
    focus: SettingsFocus,
    /// Label and current value for each option in the selected category.
    rows: Vec<(&'static str, String, &'static str)>,
    /// Read-only line under the Audio options. `None` in other categories.
    output_status: Option<OutputStatus>,
    /// Live stem magnitude and mix beat meters under the Visuals options.
    /// `None` in other categories.
    visual_meters: Option<meters::VisualMetersSnapshot>,
    /// The staged picker drawn over the panel, if one is open.
    picker: Option<PickerFrame>,
}

/// A resolved picker, for the draw path.
#[derive(Clone)]
pub(crate) struct PickerFrame {
    title: &'static str,
    /// Optional line above the list, e.g. the saved device.
    note: Option<String>,
    rows: Vec<PickerRow>,
    cursor: usize,
    /// Footer hint, e.g. "enter stage   a apply   esc cancel".
    hints: Vec<&'static str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PickerRow {
    /// Leading mark: "(•)", "[x]" and so on. Empty for an action row.
    mark: &'static str,
    label: String,
    /// Dim text after the label.
    detail: String,
    /// The apply row, drawn as a button.
    action: bool,
}

#[derive(Clone)]
pub(crate) struct TuiFrame {
    current_track: Entry,
    is_paused: bool,
    position: Duration,
    duration: Option<Duration>,
    logs_visible: bool,
    metrics_visible: bool,
    capture_frame: bool,
    /// Copied from the settings, so the draw path never reads them under the
    /// app mutex.
    artwork_mode: ArtworkMode,
    palette_mode: PaletteMode,
    visual_line: VisualLineMode,
    glow_pattern: GlowPattern,
    glow_intensity_pct: u8,
    reactive_cues: crate::reactive::Cues,
    /// `Some` only while the panel is open, so the draw path has a single
    /// condition to branch on.
    settings: Option<SettingsFrame>,
}

impl TuiFrame {
    /// The URL whose cover state may be shown, or `None` while art is hidden.
    ///
    /// Hidden art also drops the "cover loading…" and "cover unavailable" text,
    /// so the setting removes every trace of the cover rather than only the
    /// image.
    fn shown_art_url(&self) -> Option<&str> {
        if self.artwork_mode == ArtworkMode::Hidden {
            None
        } else {
            self.current_track.album_art_url.as_deref()
        }
    }

    /// The palette for this frame's chrome.
    ///
    /// `Fixed` is the same built-in palette for every track, with or without a
    /// cover. `ArtDerived` follows the cover, so it is `None` when there is no
    /// cover URL or the art is hidden, and the chrome keeps its neutral
    /// fallbacks. Status and log severity colors never read this, so they stay
    /// semantic in every mode.
    fn palette(&self, art: &AlbumArt) -> Option<ArtPalette> {
        match self.palette_mode {
            PaletteMode::Fixed => Some(ArtPalette::fixed_theme()),
            PaletteMode::ArtDerived => self.shown_art_url().map(|_| art.display_palette()),
        }
    }
}

impl TuiApp {
    #[allow(dead_code)]
    pub fn snapshot(&self) -> TuiFrame {
        self.snapshot_with_reactive(self.reactive_cues)
    }

    /// Build one live frame snapshot, sampling cue interpolation once so both
    /// animation chrome and settings meters share the exact same cues.
    fn snapshot_at(&self, now: Instant) -> TuiFrame {
        self.snapshot_with_reactive(self.reactive_interpolation.sample(now))
    }

    fn snapshot_with_reactive(&self, raw_cues: crate::reactive::Cues) -> TuiFrame {
        let reactive_cues =
            if self.is_paused || self.settings.current.visuals.reactive == ReactiveMode::Off {
                crate::reactive::Cues::default()
            } else {
                raw_cues
            };
        TuiFrame {
            current_track: self.current_track.clone(),
            is_paused: self.is_paused,
            position: self.position,
            duration: self.duration,
            logs_visible: self.logs_visible,
            metrics_visible: self.metrics_visible,
            capture_frame: self.capture_frame,
            artwork_mode: self.settings.current.visuals.artwork_mode,
            palette_mode: self.settings.current.visuals.palette_mode,
            visual_line: self.settings.current.visuals.visual_line,
            glow_pattern: self.settings.current.visuals.glow_pattern,
            glow_intensity_pct: self.settings.current.visuals.glow_intensity_pct,
            reactive_cues,
            settings: self.settings_snapshot(reactive_cues),
        }
    }

    /// Apply pending effects and plan the next frame, updating log visibility.
    ///
    /// This is the frame-boundary step [`run`] takes under the app mutex, so a
    /// settings change made by the last key press is already in this plan.
    fn plan_frame(&mut self, area: Rect) -> LayoutPlan {
        self.process_pending_effects();
        let (layout, visible) = self.layout_plan(area);
        self.logs_visible = visible;
        layout
    }

    /// Plan a frame from the live state, without applying pending effects.
    fn layout_plan(&self, area: Rect) -> (LayoutPlan, bool) {
        LayoutPlan::new(
            area,
            self.log_mode,
            self.logs_enabled,
            self.settings.current.visuals.artwork_mode,
        )
    }

    /// Resolve the settings panel's rows for this frame, or `None` when closed.
    fn settings_snapshot(&self, effective_cues: crate::reactive::Cues) -> Option<SettingsFrame> {
        if !self.settings_visible {
            return None;
        }
        let view = &self.settings_view;
        let current = &self.settings.current;
        let reactive_status = self.reactive_bus.as_ref().map_or("", |bus| bus.status());
        Some(SettingsFrame {
            category: view.category,
            category_label: view.selected_category().label(),
            option: view.option,
            focus: view.focus,
            rows: view
                .options()
                .iter()
                .map(|option| {
                    let mut value = option.value(current);
                    if *option == SettingsOption::ReactiveVisuals {
                        let status = reactive_status;
                        if (matches!(
                            current.visuals.reactive,
                            ReactiveMode::Enhanced | ReactiveMode::Stems
                        ) || status == "could not remove model")
                            && !status.is_empty()
                        {
                            value.push_str(" · ");
                            value.push_str(status);
                        }
                    }
                    (option.label(), value, option.hint())
                })
                .collect(),
            output_status: (view.selected_category() == SettingsCategory::Audio)
                .then(|| self.output_status.clone())
                .flatten(),
            visual_meters: (view.selected_category() == SettingsCategory::Visuals).then_some(
                meters::VisualMetersSnapshot {
                    reactive_mode: current.visuals.reactive,
                    is_paused: self.is_paused,
                    stem_rms: effective_cues.stem_rms,
                    stem_fallback: effective_cues.stem_fallback,
                    beat_meter: effective_cues.beat_meter,
                    reactive_status,
                },
            ),
            picker: self.settings_picker.as_ref().map(picker_frame),
        })
    }

    pub fn new(settings: crate::settings::SettingsHandler) -> Self {
        let frame_interval = refresh_rate_interval(settings.current.visuals.refresh_rate);
        // The observability settings are the startup defaults. `l` and `m`
        // override them for this session only.
        let logs_enabled = settings.current.observability.auto_show_logs;
        let metrics_visible = settings.current.observability.auto_show_stats;
        let genre_filter_request = Some((
            settings.current.discovery.genre_filters.clone(),
            settings.current.discovery.genre_filter_mode,
        ));
        Self {
            current_track: Entry::default(),
            is_paused: true,
            position: Duration::ZERO,
            duration: None,
            log_mode: LogVisibilityMode::Auto,
            logs_enabled,
            logs_visible: false,
            metrics_visible,
            title_scroll_offset: 0.0,
            capture_frame: false,
            settings,
            settings_view: SettingsView::default(),
            settings_visible: false,
            settings_picker: None,
            genre_filter_request,
            device_lister: output_device_names,
            pending_effects: VecDeque::new(),
            audio_manager: None,
            output_rx: None,
            output_status: None,
            volume_tx: None,
            frame_interval,
            reactive: None,
            reactive_bus: None,
            reactive_cues: crate::reactive::Cues::default(),
            reactive_interpolation: crate::reactive::CueInterpolation::default(),
        }
    }

    pub(crate) fn enable_reactive_controller(&mut self, bus: Arc<crate::reactive::Bus>) {
        bus.set_visual_delay(self.settings.current.visuals.visual_delay_ms);
        self.reactive = Some(crate::reactive::Controller::new(
            Arc::clone(&bus),
            self.settings.current.visuals.reactive,
        ));
        self.reactive_bus = Some(bus);
    }

    pub(crate) fn update_live_reactive_cues(
        &mut self,
        source: u64,
        playing: bool,
        now: Instant,
        cues: crate::reactive::Cues,
    ) {
        self.reactive_cues = cues;
        self.reactive_interpolation.push(now, source, playing, cues);
    }

    #[cfg(test)]
    pub(crate) fn update_reactive_cues(&mut self, cues: crate::reactive::Cues) {
        self.reactive_interpolation.clear();
        self.reactive_cues = cues;
    }

    fn clear_reactive_cues(&mut self) {
        self.reactive_cues = crate::reactive::Cues::default();
        self.reactive_interpolation.clear();
    }

    pub(crate) fn take_reactive_controller(&mut self) -> Option<crate::reactive::Controller> {
        self.reactive.take()
    }

    pub fn set_audio_manager(&mut self, audio_manager: Arc<crate::audio_manager::AudioManager>) {
        self.watch_output(audio_manager.subscribe());
        self.audio_manager = Some(audio_manager);
    }

    /// Start following output snapshots, taking the current one as the first
    /// status. The borrow is dropped before returning, so no lease outlives it.
    fn watch_output(
        &mut self,
        mut output_rx: tokio::sync::watch::Receiver<crate::audio_manager::AudioSnapshot>,
    ) {
        self.output_status = Some(OutputStatus::from_snapshot(&output_rx.borrow_and_update()));
        self.output_rx = Some(output_rx);
    }

    /// Pick up a newer output snapshot, if one was published since the last
    /// frame. The unchanged case is a single atomic load, so an idle frame takes
    /// no lock the audio manager also uses.
    fn refresh_output_status(&mut self) {
        let Some(output_rx) = self.output_rx.as_mut() else {
            return;
        };
        match output_rx.has_changed() {
            Ok(false) => {}
            Ok(true) => {
                self.output_status =
                    Some(OutputStatus::from_snapshot(&output_rx.borrow_and_update()));
            }
            // The manager is gone, so nothing will play until it is replaced.
            Err(_) => {
                self.output_status = Some(OutputStatus::Unavailable);
                self.output_rx = None;
            }
        }
    }

    pub fn set_volume_sender(&mut self, volume_tx: tokio::sync::watch::Sender<u8>) {
        volume_tx.send_replace(
            self.settings
                .current
                .audio
                .master_volume
                .min(crate::settings::MASTER_VOLUME_MAX),
        );
        self.volume_tx = Some(volume_tx);
    }

    /// Process effects emitted since the previous frame without performing
    /// blocking work on the render loop.
    pub fn process_pending_effects(&mut self) {
        let pending = std::mem::take(&mut self.pending_effects);
        let audio_manager = self.audio_manager.clone();

        for effect in pending {
            match effect {
                // A new default replaces any `l` override, so the panel follows
                // the setting the user just changed.
                SettingsEffect::ApplyAutoShowLogs(show) => {
                    self.log_mode = LogVisibilityMode::Auto;
                    self.logs_enabled = show;
                }
                SettingsEffect::ApplyAutoShowStats(show) => {
                    self.metrics_visible = show;
                }
                SettingsEffect::ApplyLogLevel(level) => {
                    crate::logging::set_log_level(level);
                }
                SettingsEffect::UpdateRefreshRate(fps) => {
                    self.frame_interval = refresh_rate_interval(fps);
                }
                SettingsEffect::ReconfigureAudio(selection) => {
                    if let Some(audio_manager) = audio_manager.as_ref() {
                        audio_manager.set_device(selection);
                    } else {
                        self.pending_effects
                            .push_back(SettingsEffect::ReconfigureAudio(selection));
                    }
                }
                SettingsEffect::ApplyMasterVolume(volume) => {
                    if let Some(volume_tx) = self.volume_tx.as_ref() {
                        volume_tx.send_replace(volume.min(crate::settings::MASTER_VOLUME_MAX));
                    } else {
                        self.pending_effects
                            .push_back(SettingsEffect::ApplyMasterVolume(volume));
                    }
                }
                // Latest only: a newer apply replaces one discovery has not
                // taken yet.
                SettingsEffect::ApplyGenreFilters { genres, mode } => {
                    self.genre_filter_request = Some((genres, mode));
                }
            }
        }

        // After the effects, so a device change made this frame already reads
        // as switching rather than as the old device being active.
        self.refresh_output_status();
    }

    pub fn update_track(&mut self, track: Entry) {
        self.clear_reactive_cues();
        let audio_changed = self.current_track.url != track.url;
        self.current_track = track;
        if audio_changed {
            self.position = Duration::ZERO;
            self.duration = None;
        }
    }

    pub fn update_paused(&mut self, paused: bool) {
        self.is_paused = paused;
        if paused {
            self.reactive_interpolation.clear();
        }
    }

    pub fn update_progress(&mut self, position: Duration, duration: Option<Duration>) {
        self.position = position;
        self.duration = duration;
    }

    pub fn toggle_logs(&mut self) {
        self.log_mode = LogVisibilityMode::Manual;
        self.logs_enabled = !self.logs_enabled;
    }

    pub fn toggle_metrics(&mut self) {
        self.metrics_visible = !self.metrics_visible;
    }

    /// Open or close the settings panel.
    ///
    /// Closing flushes on the debounce timer like any other frame, so nothing is
    /// forced to disk just because the panel went away.
    pub fn toggle_settings(&mut self) {
        self.settings_visible = !self.settings_visible;
        // Closing the panel drops any staged edit, the same as `Esc` would.
        self.settings_picker = None;
        if self.settings_visible {
            // Reopening starts on the category column, so the first arrow press
            // is never a surprise edit of whatever row was last touched.
            self.settings_view.focus_master();
        }
    }

    /// Take a genre filter request for discovery, if one is pending.
    ///
    /// The first take after startup returns the saved filter; after that each
    /// explicit apply is returned once. An empty set means every genre.
    pub(crate) fn take_genre_filter_request(
        &mut self,
    ) -> Option<(HashSet<String>, GenreFilterMode)> {
        self.genre_filter_request.take()
    }

    /// Open the staged picker for a picker row, for `Enter` on it.
    ///
    /// The draft starts from the saved value. Nothing is saved here.
    fn open_picker(&mut self, option: SettingsOption) {
        self.settings_picker = match option {
            SettingsOption::OutputDevice => Some(SettingsPicker::Output(OutputPicker::new(
                self.settings.current.audio.output_device.clone(),
                (self.device_lister)(),
            ))),
            SettingsOption::GenreFilters => {
                let discovery = &self.settings.current.discovery;
                Some(SettingsPicker::Genres(GenrePicker::new(
                    discovery.genre_filters.clone(),
                    discovery.genre_filter_mode,
                )))
            }
            SettingsOption::ReactiveVisuals => {
                let staged = self.settings.current.visuals.reactive;
                Some(SettingsPicker::Reactive {
                    staged,
                    cursor: staged as usize,
                })
            }
            _ => None,
        };
    }

    /// Save the staged draft and queue its effect, once, then close the picker.
    ///
    /// An unchanged draft closes the picker without saving or queuing, so
    /// applying the saved device does not reopen the stream for nothing.
    fn apply_picker(&mut self) {
        let Some(picker) = self.settings_picker.take() else {
            return;
        };
        match picker {
            SettingsPicker::Output(picker) => {
                let device = picker.staged();
                if device == picker.saved {
                    return;
                }
                let result = self.settings.update(|settings| {
                    settings.audio.output_device = device.clone();
                });
                if let Err(e) = result {
                    tracing::error!("settings: failed to apply output device: {e}");
                    return;
                }
                self.pending_effects
                    .push_back(SettingsEffect::ReconfigureAudio(device));
            }
            SettingsPicker::Genres(picker) => {
                if !picker.changed() {
                    return;
                }
                let genres = picker.genres;
                let result = self.settings.update(|settings| {
                    settings.discovery.genre_filters = genres.clone();
                    settings.discovery.genre_filter_mode = picker.mode;
                });
                if let Err(e) = result {
                    tracing::error!("settings: failed to apply genre filters: {e}");
                    return;
                }
                self.pending_effects
                    .push_back(SettingsEffect::ApplyGenreFilters {
                        genres,
                        mode: picker.mode,
                    });
            }
            SettingsPicker::Reactive { staged, .. } => {
                if staged != self.settings.current.visuals.reactive {
                    if let Err(error) = self
                        .settings
                        .update(|settings| settings.visuals.reactive = staged)
                    {
                        tracing::error!("settings: failed to apply reactive visuals: {error}");
                        return;
                    }
                    self.clear_reactive_cues();
                }
                if let Some(controller) = &mut self.reactive {
                    controller.configure(staged);
                }
            }
        }
    }

    /// Persist a new visual timing offset, sync it to the reactive bus, and
    /// reset displayed cues while waiting for the next player tick.
    fn apply_visual_delay(&mut self, next: i32) {
        let clamped = next.clamp(
            -crate::settings::VISUAL_DELAY_LIMIT_MS,
            crate::settings::VISUAL_DELAY_LIMIT_MS,
        );
        if clamped == self.settings.current.visuals.visual_delay_ms {
            return;
        }
        if let Err(error) = self
            .settings
            .update(|settings| settings.visuals.visual_delay_ms = clamped)
        {
            tracing::error!("settings: failed to apply visual timing: {error}");
            return;
        }
        if let Some(bus) = self.reactive_bus.as_ref() {
            bus.set_visual_delay(clamped);
        }
        self.clear_reactive_cues();
    }

    /// Cycle the selected option's value, open its picker, or reset a
    /// resettable numeric option, for `Enter` in the detail pane.
    fn cycle_selected_option(&mut self) {
        let Some(option) = self.settings_view.selected_option() else {
            return;
        };
        if option == SettingsOption::VisualTiming {
            self.apply_visual_delay(0);
            return;
        }
        if option.kind() == OptionKind::Picker {
            self.open_picker(option);
            return;
        }
        if option.kind() != OptionKind::Enum {
            return;
        }

        let result = self.settings.update(|settings| match option {
            SettingsOption::ArtworkMode => {
                settings.visuals.artwork_mode = settings.visuals.artwork_mode.next();
            }
            SettingsOption::PaletteMode => {
                settings.visuals.palette_mode = settings.visuals.palette_mode.next();
            }
            SettingsOption::VisualLine => {
                settings.visuals.visual_line = settings.visuals.visual_line.next();
            }
            SettingsOption::GlowPattern => {
                settings.visuals.glow_pattern = settings.visuals.glow_pattern.next();
            }
            SettingsOption::LogLevel => {
                settings.observability.log_level = settings.observability.log_level.next();
            }
            // Non-enum rows are filtered out above.
            _ => {}
        });
        if let Err(e) = result {
            tracing::error!("settings: failed to cycle {}: {e}", option.label());
            return;
        }
        if option == SettingsOption::LogLevel {
            self.pending_effects
                .push_back(SettingsEffect::ApplyLogLevel(
                    self.settings.current.observability.log_level,
                ));
        }
    }

    /// Flip the selected option, for `Space` on a boolean row.
    fn toggle_selected_option(&mut self) {
        let Some(option) = self.settings_view.selected_option() else {
            return;
        };
        if option.kind() != OptionKind::Toggle {
            return;
        }

        let result = self.settings.update(|settings| match option {
            SettingsOption::AutoShowLogs => {
                settings.observability.auto_show_logs = !settings.observability.auto_show_logs;
            }
            SettingsOption::AutoShowStats => {
                settings.observability.auto_show_stats = !settings.observability.auto_show_stats;
            }
            _ => {}
        });
        if let Err(e) = result {
            tracing::error!("settings: failed to toggle {}: {e}", option.label());
            return;
        }

        let observability = &self.settings.current.observability;
        match option {
            SettingsOption::AutoShowLogs => {
                self.pending_effects
                    .push_back(SettingsEffect::ApplyAutoShowLogs(
                        observability.auto_show_logs,
                    ))
            }
            SettingsOption::AutoShowStats => {
                self.pending_effects
                    .push_back(SettingsEffect::ApplyAutoShowStats(
                        observability.auto_show_stats,
                    ))
            }
            _ => {}
        }
    }

    /// Step the selected numeric option, for `←`/`→` in the detail pane.
    ///
    /// Returns whether the key was consumed, so a non-numeric row can fall
    /// through to moving focus between the columns instead.
    fn step_selected_option(&mut self, forward: bool) -> bool {
        let Some(option) = self.settings_view.selected_option() else {
            return false;
        };
        if option.kind() != OptionKind::Number {
            return false;
        }
        if option == SettingsOption::VisualTiming {
            let next = step_visual_delay(self.settings.current.visuals.visual_delay_ms, forward);
            self.apply_visual_delay(next);
            return true;
        }
        if option == SettingsOption::RefreshRate {
            let current = self.settings.current.visuals.refresh_rate;
            let next = step_refresh_rate(current, forward);
            if next == current {
                return true;
            }
            if let Err(e) = self
                .settings
                .update(|settings| settings.visuals.refresh_rate = next)
            {
                tracing::error!("settings: failed to step {}: {e}", option.label());
                return true;
            }
            self.pending_effects
                .push_back(SettingsEffect::UpdateRefreshRate(next));
            return true;
        }

        if option == SettingsOption::GlowIntensity {
            let current = self.settings.current.visuals.glow_intensity_pct;
            let next = step_glow_intensity(current, forward);
            if next == current {
                return true;
            }
            if let Err(e) = self
                .settings
                .update(|settings| settings.visuals.glow_intensity_pct = next)
            {
                tracing::error!("settings: failed to step {}: {e}", option.label());
            }
            return true;
        }

        let result = self.settings.update(|settings| {
            if option == SettingsOption::MasterVolume {
                let volume = &mut settings.audio.master_volume;
                *volume = step_u8(*volume, forward, VOLUME_STEP);
            }
        });
        if let Err(e) = result {
            tracing::error!("settings: failed to step {}: {e}", option.label());
            return true;
        }

        if option == SettingsOption::MasterVolume {
            self.pending_effects
                .push_back(SettingsEffect::ApplyMasterVolume(
                    self.settings.current.audio.master_volume,
                ));
        }
        true
    }
}

/// Resolve a picker's rows for the draw path.
fn picker_frame(picker: &SettingsPicker) -> PickerFrame {
    match picker {
        SettingsPicker::Output(picker) => {
            let device_label = |choice: &Option<String>| {
                choice
                    .clone()
                    .unwrap_or_else(|| "system default".to_string())
            };
            let last = picker.choices.len() - 1;
            let mut rows: Vec<PickerRow> = picker
                .choices
                .iter()
                .enumerate()
                .map(|(index, choice)| {
                    let mut detail = Vec::new();
                    if *choice == picker.saved {
                        detail.push("saved");
                    }
                    if picker.saved_missing && index == last {
                        detail.push("not found");
                    }
                    PickerRow {
                        mark: if index == picker.staged {
                            "(•)"
                        } else {
                            "( )"
                        },
                        label: device_label(choice),
                        detail: detail.join(", "),
                        action: false,
                    }
                })
                .collect();
            let staged = picker.staged();
            rows.push(PickerRow {
                mark: "",
                label: "apply".to_string(),
                detail: if staged == picker.saved {
                    "no change".to_string()
                } else {
                    format!("switch to {}", device_label(&staged))
                },
                action: true,
            });
            PickerFrame {
                title: "output device",
                note: Some(format!("saved: {}", device_label(&picker.saved))),
                rows,
                cursor: picker.cursor,
                hints: vec!["↑/↓ move", "enter pick", "a apply", "esc cancel"],
            }
        }
        SettingsPicker::Genres(picker) => {
            let check = |checked: bool| if checked { "[x]" } else { "[ ]" };
            let mut rows = vec![
                PickerRow {
                    mark: "⇄",
                    label: format!("mode: {}", genre_mode_label(picker.mode)),
                    detail: genre_mode_description(picker.mode).to_string(),
                    action: false,
                },
                PickerRow {
                    mark: check(picker.genres.is_empty()),
                    label: ALL_GENRES_LABEL.to_string(),
                    detail: "no filter".to_string(),
                    action: false,
                },
            ];
            rows.extend(filter_genres().iter().map(|genre| PickerRow {
                mark: check(picker.genres.contains(*genre)),
                label: (*genre).to_string(),
                detail: String::new(),
                action: false,
            }));
            rows.push(PickerRow {
                mark: "",
                label: "apply".to_string(),
                detail: if !picker.changed() {
                    "no change".to_string()
                } else if picker.genres.is_empty() {
                    ALL_GENRES_LABEL.to_string()
                } else {
                    format!(
                        "{} {} checked",
                        genre_mode_label(picker.mode),
                        picker.genres.len()
                    )
                },
                action: true,
            });
            PickerFrame {
                title: "genre filters",
                note: Some(GENRE_FILTER_NOTE.to_string()),
                rows,
                cursor: picker.cursor,
                hints: vec!["↑/↓ move", "space check", "a apply", "esc cancel"],
            }
        }
        SettingsPicker::Reactive { staged, cursor } => {
            let focused = REACTIVE_MODES.get(*cursor).copied().unwrap_or(*staged);
            let mut rows: Vec<_> = REACTIVE_MODES
                .iter()
                .map(|&mode| PickerRow {
                    mark: if mode == *staged { "(•)" } else { "( )" },
                    label: mode.label().to_owned(),
                    detail: match mode {
                        ReactiveMode::Off => "no animation; removes the model",
                        ReactiveMode::Bands => "frequency bands; no download",
                        ReactiveMode::Enhanced => "beat + pitch; downloads model and runtime",
                        ReactiveMode::Stems => "drums, bass, vocals, other; ~157 MB + runtime",
                    }
                    .to_owned(),
                    action: false,
                })
                .collect();
            rows.push(PickerRow {
                mark: "",
                label: "apply".to_owned(),
                detail: staged.label().to_owned(),
                action: true,
            });
            let note = if focused == ReactiveMode::Stems {
                "Stems: ~157 MB weights + possible 15-24 MB shared runtime. Uses mix fallback; model removed leaving Stems."
            } else {
                "Enhanced downloads up to 24 MB. Stems: ~157 MB + 15-24 MB runtime, removed leaving Stems. Audio stays local."
            };
            PickerFrame {
                title: "reactive visuals",
                note: Some(note.to_owned()),
                rows,
                cursor: *cursor,
                hints: vec!["↑/↓ move", "enter pick", "a apply", "esc cancel"],
            }
        }
    }
}

fn refresh_rate_interval(fps: u32) -> Option<Duration> {
    if fps == crate::settings::REFRESH_RATE_UNCAPPED {
        None
    } else {
        let clamped = fps.clamp(
            crate::settings::REFRESH_RATE_MIN,
            crate::settings::REFRESH_RATE_MAX,
        );
        Some(Duration::from_secs_f64(1.0 / f64::from(clamped)))
    }
}

/// Clamped step for a `u8` setting, saturating at its bounds rather than
/// wrapping, so holding a key parks the value at the limit.
fn step_u8(value: u8, forward: bool, step: u8) -> u8 {
    let stepped = if forward {
        value.saturating_add(step)
    } else {
        value.saturating_sub(step)
    };
    stepped.clamp(
        crate::settings::MASTER_VOLUME_MIN,
        crate::settings::MASTER_VOLUME_MAX,
    )
}

/// Step `VisualSettings::refresh_rate` along the bounded preset list
/// `[REFRESH_RATE_MIN, ..., REFRESH_RATE_MAX, REFRESH_RATE_UNCAPPED]`.
///
/// Stepping forward (`→`) moves toward higher frame rates and then
/// `REFRESH_RATE_UNCAPPED` (`0`); stepping backward (`←`) moves back to
/// `REFRESH_RATE_MAX` and down to `REFRESH_RATE_MIN`. Both ends saturate.
fn step_refresh_rate(value: u32, forward: bool) -> u32 {
    if value == crate::settings::REFRESH_RATE_UNCAPPED {
        return if forward {
            crate::settings::REFRESH_RATE_UNCAPPED
        } else {
            crate::settings::REFRESH_RATE_MAX
        };
    }

    if forward {
        REFRESH_RATE_PRESETS
            .iter()
            .copied()
            .find(|&preset| preset > value)
            .unwrap_or(crate::settings::REFRESH_RATE_UNCAPPED)
    } else {
        REFRESH_RATE_PRESETS
            .iter()
            .copied()
            .rfind(|&preset| preset < value)
            .unwrap_or(crate::settings::REFRESH_RATE_MIN)
    }
}

/// Clamped step for `VisualSettings::visual_delay_ms`, saturating at
/// `[-VISUAL_DELAY_LIMIT_MS, VISUAL_DELAY_LIMIT_MS]` in
/// `VISUAL_DELAY_STEP_MS` increments.
fn step_visual_delay(value: i32, forward: bool) -> i32 {
    let stepped = if forward {
        value.saturating_add(crate::settings::VISUAL_DELAY_STEP_MS)
    } else {
        value.saturating_sub(crate::settings::VISUAL_DELAY_STEP_MS)
    };
    stepped.clamp(
        -crate::settings::VISUAL_DELAY_LIMIT_MS,
        crate::settings::VISUAL_DELAY_LIMIT_MS,
    )
}

fn step_glow_intensity(value: u8, forward: bool) -> u8 {
    let stepped = if forward {
        value.saturating_add(crate::settings::GLOW_INTENSITY_STEP)
    } else {
        value.saturating_sub(crate::settings::GLOW_INTENSITY_STEP)
    };
    stepped.clamp(
        crate::settings::GLOW_INTENSITY_MIN,
        crate::settings::GLOW_INTENSITY_MAX,
    )
}

/// Names of the host's output devices, for the device picker.
///
/// Enumeration can fail or come back empty on a machine with no usable audio
/// device; an empty list leaves only "system default" to pick.
fn output_device_names() -> Vec<String> {
    use rodio::cpal::traits::{DeviceTrait, HostTrait};

    let host = rodio::cpal::default_host();
    match host.output_devices() {
        Ok(devices) => devices
            .filter_map(|device| {
                device
                    .description()
                    .ok()
                    .map(|desc| desc.name().to_string())
            })
            .collect(),
        Err(e) => {
            tracing::warn!("settings: could not enumerate output devices: {e}");
            Vec::new()
        }
    }
}

/// Upper bound on terminal events drained during a single frame so a burst of
/// resize or key events never starves rendering.
const MAX_EVENTS_PER_FRAME: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameWaitOutcome {
    Continue,
    Quit,
}

/// Remaining frame budget measured from `frame_started_at`.
///
/// Returns `Duration::ZERO` when uncapped (`None`) or when setup and rendering
/// already met or exceeded the target interval.
fn remaining_frame_budget(
    frame_started_at: Instant,
    now: Instant,
    frame_interval: Option<Duration>,
) -> Duration {
    let Some(interval) = frame_interval else {
        return Duration::ZERO;
    };
    interval.saturating_sub(now.saturating_duration_since(frame_started_at))
}

/// Poll and handle terminal events for the rest of the current frame.
///
/// In capped mode, the target interval is measured from `frame_started_at` and
/// early inputs are handled immediately without triggering an early redraw.
/// In uncapped mode, polling is strictly non-blocking (`Duration::ZERO`) with
/// no FPS sleep. Event handling is bounded to `MAX_EVENTS_PER_FRAME` per frame.
fn pump_frame_events<Now, Poll, Read, Sleep, OnKey>(
    frame_started_at: Instant,
    frame_interval: Option<Duration>,
    mut now: Now,
    mut poll: Poll,
    mut read: Read,
    mut sleep: Sleep,
    mut on_key: OnKey,
) -> io::Result<FrameWaitOutcome>
where
    Now: FnMut() -> Instant,
    Poll: FnMut(Duration) -> io::Result<bool>,
    Read: FnMut() -> io::Result<Event>,
    Sleep: FnMut(Duration),
    OnKey: FnMut(KeyCode) -> bool,
{
    let mut events_handled = 0usize;
    loop {
        let remaining = remaining_frame_budget(frame_started_at, now(), frame_interval);
        if events_handled >= MAX_EVENTS_PER_FRAME {
            if !remaining.is_zero() {
                sleep(remaining);
            }
            return Ok(FrameWaitOutcome::Continue);
        }
        if !poll(remaining)? {
            return Ok(FrameWaitOutcome::Continue);
        }
        let event = read()?;
        events_handled += 1;
        if let Event::Key(key) = event {
            if key.kind == KeyEventKind::Press && on_key(key.code) {
                return Ok(FrameWaitOutcome::Quit);
            }
        }
    }
}

pub fn run(
    app_state: Arc<Mutex<TuiApp>>,
    inbox: Arc<ControlInbox>,
    log_buffer: LogBuffer,
) -> anyhow::Result<()> {
    let _guard = terminal::TerminalGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    let mut album_art = AlbumArt::new();
    let mut last_scroll_update = Instant::now();
    let mut last_window_title: Option<String> = None;
    let mut slow_frame_log = crate::playback_diagnostics::SlowLoopLog::default();

    loop {
        let frame_started_at = Instant::now();
        tracing::trace!("tui: frame start");

        let (snap, layout, window_title, frame_interval) = {
            let mut app = app_state.lock().unwrap();
            let full = terminal.size()?;
            let layout = app.plan_frame(Rect::new(0, 0, full.width, full.height));
            if let Err(error) = app.settings.try_flush() {
                tracing::warn!("settings: failed to flush settings: {error}");
            }

            let track_info = (!app.current_track.url.is_empty())
                .then(|| format!("{} - {}", app.current_track.artist, app.current_track.name));

            // Update title scroll offset
            if let Some(track_info) = track_info.as_deref() {
                let separator = "  |  ";
                let len = (track_info.chars().count() + separator.chars().count()) as f64;

                if last_scroll_update.elapsed() > Duration::from_millis(33) {
                    if len > 0.0 {
                        let relative_pos = (app.title_scroll_offset % len) / len;
                        let speed_mod = 0.2 + 0.8 * (relative_pos * std::f64::consts::PI).sin();
                        app.title_scroll_offset = (app.title_scroll_offset + 1.0 * speed_mod) % len;
                    }
                    last_scroll_update = Instant::now();
                }
            }

            let window_title = if let Some(track_info) = track_info {
                let time_left = app.duration.map(|d| {
                    let left = d.saturating_sub(app.position);
                    format!("{}:{:02}", left.as_secs() / 60, left.as_secs() % 60)
                });

                let scrolled_info = scroll_text(&track_info, 40, app.title_scroll_offset as usize);
                match time_left {
                    // Unknown duration: omit the time segment entirely rather than
                    // showing a placeholder, so no dangling delimiter is left behind.
                    None => format!("Bandmix - {}", scrolled_info),
                    Some(time_left) => format!("Bandmix - {} - {}", time_left, scrolled_info),
                }
            } else {
                "Bandmix".to_string()
            };

            let sample_at = Instant::now();
            (
                app.snapshot_at(sample_at),
                layout,
                window_title,
                app.frame_interval,
            )
        };
        let snapshot_finished_at = Instant::now();

        tracing::trace!("tui: mutex released, preparing draw");

        // A plan without art areas, including hidden art, sends no targets, so
        // the worker gets no request and stale covers are cleared.
        let (background_target, foreground_target) = layout.art_targets();
        album_art.sync(
            snap.current_track.album_art_url.as_deref(),
            background_target,
            foreground_target,
        );

        if last_window_title.as_deref() != Some(window_title.as_str())
            && execute!(io::stdout(), crossterm::terminal::SetTitle(&window_title)).is_ok()
        {
            last_window_title = Some(window_title);
        }

        let draw_started_at = Instant::now();
        terminal.draw(|frame| {
            // Use the pre-calculated layout
            let snap_nav = crate::discovery::get_navigation_snapshot_with_limit(
                layout.text_area.height as usize * 2 + 16,
            );
            let metrics = crate::discovery::get_metrics();
            draw_player(
                frame,
                &snap,
                &layout,
                &album_art,
                snap_nav.as_ref(),
                &metrics,
                &log_buffer,
            );

            if snap.capture_frame {
                if let Err(e) = terminal::capture_frame_to_file(frame.buffer_mut()) {
                    tracing::error!("Failed to capture frame: {e}");
                }
            }
        })?;
        let draw_finished_at = Instant::now();

        if snap.capture_frame {
            if let Ok(mut app) = app_state.lock() {
                app.capture_frame = false;
            }
        }
        // Mutex released here

        let input_started_at = Instant::now();
        let poll_budget =
            remaining_frame_budget(frame_started_at, input_started_at, frame_interval);
        let outcome = pump_frame_events(
            frame_started_at,
            frame_interval,
            Instant::now,
            event::poll,
            event::read,
            std::thread::sleep,
            |code| handle_key(code, &app_state, &inbox),
        )?;
        if outcome == FrameWaitOutcome::Quit {
            break;
        }
        if frame_interval.is_none() {
            std::thread::yield_now();
        }
        let frame_finished_at = Instant::now();
        let elapsed = frame_finished_at - frame_started_at;
        if slow_frame_log.should_report(frame_finished_at, elapsed) {
            tracing::warn!(
                operation = "tui_frame_slow",
                elapsed_ms = elapsed.as_millis() as u64,
                snapshot_ms = (snapshot_finished_at - frame_started_at).as_millis() as u64,
                setup_ms = (draw_started_at - snapshot_finished_at).as_millis() as u64,
                draw_ms = (draw_finished_at - draw_started_at).as_millis() as u64,
                post_draw_ms = (input_started_at - draw_finished_at).as_millis() as u64,
                input_ms = (frame_finished_at - input_started_at).as_millis() as u64,
                poll_budget_ms = poll_budget.as_millis() as u64,
                "Terminal frame took longer than expected"
            );
        }
    }

    Ok(())
}

/// Draw one player frame from a snapshot and its plan.
///
/// Shared by [`run`] and the render tests, so the tests exercise the same
/// artwork, palette, logs and metrics decisions the real frame makes.
fn draw_player(
    frame: &mut ratatui::Frame,
    snap: &TuiFrame,
    layout: &LayoutPlan,
    album_art: &AlbumArt,
    nav: Option<&crate::discovery::NavigationSnapshot>,
    metrics: &crate::discovery::DiscoveryMetrics,
    log_buffer: &LogBuffer,
) {
    let palette = snap.palette(album_art);
    let status_color = if snap.is_paused {
        Color::Yellow
    } else {
        Color::Green
    };

    if layout.single_line {
        frame.render_widget(
            Paragraph::new(compact_player_line(snap, palette, status_color)),
            layout.content,
        );
        return;
    }

    if let Some(bg_area) = layout.background_area {
        if let Some(image) = album_art.background_image() {
            frame.render_widget(image, bg_area);
        }
    }
    if let Some(art_area) = layout.art_area {
        if let Some(image) = album_art.foreground_image() {
            frame.render_widget(image, art_area);
        }
    }

    // One palette for the whole frame: the media text (including the
    // active list row), the seek bar, the metrics, and the help keys all
    // read from `palette` so they cannot drift apart.
    let active_cues = reactive::effective_cues(frame.area(), layout, snap.reactive_cues);
    let (media_widget, title_width, divider_y) =
        media_text_with_cues(snap, album_art, layout, nav, palette, active_cues);
    frame.render_widget(media_widget, layout.text_area);
    frame.render_widget(
        seek_bar_with_cues(snap, layout.seek.width, palette, status_color, active_cues),
        layout.seek,
    );

    if let Some(log_area) = layout.logs {
        render_logs(frame, log_area, log_buffer, palette);
    }
    if snap.metrics_visible {
        render_metrics(frame, layout, title_width, metrics, palette);
    }
    if let Some(help) = layout.help {
        frame.render_widget(
            help_line(snap.logs_visible, palette, status_color, help.width),
            help,
        );
    }

    reactive::render_frame_chrome(frame, layout, divider_y, palette, active_cues);

    // The blurred cover reacts after the text layers are down, so it can see
    // which cells hold text and keep them legible.
    if let Some(bg_area) = layout.background_area {
        if album_art.background_image().is_some() {
            reactive::render_background_glow(
                frame.buffer_mut(),
                bg_area,
                album_art.background_cover(),
                palette,
                active_cues,
                snap.glow_pattern,
                snap.glow_intensity_pct,
            );
        }
    }

    // Drawn last so it sits over the player frame, including the cover.
    if let Some(settings) = snap.settings.as_ref() {
        render_settings(frame, settings_area(layout.content), settings, palette);
    }
}

fn handle_key(key: KeyCode, app_state: &Arc<Mutex<TuiApp>>, inbox: &Arc<ControlInbox>) -> bool {
    {
        let mut app = app_state.lock().unwrap();
        if app.settings_visible && handle_settings_key(key, &mut app) {
            return false;
        }
    }

    let event = match key {
        KeyCode::Char('q' | 'Q') => return true,
        // The settings panel does not claim `s`, so the same key that opens it
        // also closes it.
        KeyCode::Char('s' | 'S') => {
            app_state.lock().unwrap().toggle_settings();
            return false;
        }
        KeyCode::Char('l' | 'L') => {
            app_state.lock().unwrap().toggle_logs();
            return false;
        }
        KeyCode::Char('m' | 'M') => {
            app_state.lock().unwrap().toggle_metrics();
            return false;
        }
        KeyCode::F(2) => {
            if let Ok(mut app) = app_state.lock() {
                app.capture_frame = true;
            }
            return false;
        }
        KeyCode::Char('p' | 'P') => MediaControlEvent::Toggle,
        KeyCode::Char('n' | 'N') => MediaControlEvent::Next,
        KeyCode::Char('b' | 'B') => MediaControlEvent::Previous,
        KeyCode::Left => MediaControlEvent::Seek(SeekDirection::Backward),
        KeyCode::Right => MediaControlEvent::Seek(SeekDirection::Forward),
        _ => return false,
    };

    inbox.push(event);
    false
}

/// Handle a key while the settings panel owns input.
///
/// Returns whether the key was consumed. Unconsumed keys fall through to the
/// player bindings, so `p`, `n` and `q` keep working with the panel open.
fn handle_settings_key(key: KeyCode, app: &mut TuiApp) -> bool {
    if app.settings_picker.is_some() {
        return handle_picker_key(key, app);
    }
    match key {
        KeyCode::Up => {
            app.settings_view.select_previous();
            true
        }
        KeyCode::Down => {
            app.settings_view.select_next();
            true
        }
        KeyCode::Right => {
            match app.settings_view.focus {
                // From the categories, `→` steps into the options.
                SettingsFocus::Master => {
                    app.settings_view.focus_detail();
                    true
                }
                // Within the options, `→` first belongs to a numeric row; only
                // rows that cannot use it let the seek binding through.
                SettingsFocus::Detail => app.step_selected_option(true),
            }
        }
        KeyCode::Left => match app.settings_view.focus {
            SettingsFocus::Master => false,
            SettingsFocus::Detail => {
                if app.step_selected_option(false) {
                    true
                } else {
                    app.settings_view.focus_master();
                    true
                }
            }
        },
        KeyCode::Enter => {
            match app.settings_view.focus {
                // `Enter` on a category is the same step-in as `→`, so the panel
                // can be driven with one hand.
                SettingsFocus::Master => app.settings_view.focus_detail(),
                SettingsFocus::Detail => app.cycle_selected_option(),
            }
            true
        }
        KeyCode::Char(' ') => {
            if app.settings_view.focus == SettingsFocus::Detail {
                app.toggle_selected_option();
            }
            true
        }
        // `Esc` steps back out one level, then closes.
        //
        // A numeric row claims `←` to adjust its value, so `←` alone cannot be
        // the only way back to the categories or those rows would be a dead end.
        KeyCode::Esc => {
            match app.settings_view.focus {
                SettingsFocus::Detail => app.settings_view.focus_master(),
                SettingsFocus::Master => app.toggle_settings(),
            }
            true
        }
        _ => false,
    }
}

/// Handle a key while a staged picker is open.
///
/// Only `a` and the apply row save anything; `Esc` drops the draft. Keys the
/// picker does not use fall through like the panel's do, so `s` still closes
/// the panel (dropping the draft) and `p` and `q` still reach the player.
fn handle_picker_key(key: KeyCode, app: &mut TuiApp) -> bool {
    let Some(picker) = app.settings_picker.as_mut() else {
        return false;
    };
    match key {
        KeyCode::Up => picker.move_cursor(false),
        KeyCode::Down => picker.move_cursor(true),
        KeyCode::Home | KeyCode::PageUp => picker.jump(false),
        KeyCode::End | KeyCode::PageDown => picker.jump(true),
        KeyCode::Enter | KeyCode::Char(' ') => {
            if picker.activate() == PickerAction::Apply {
                app.apply_picker();
            }
        }
        KeyCode::Char('a' | 'A') => app.apply_picker(),
        KeyCode::Esc => app.settings_picker = None,
        // Claimed so a seek does not fire behind the picker.
        KeyCode::Left | KeyCode::Right => {}
        _ => return false,
    }
    true
}

#[derive(PartialEq, Debug, Clone, Copy)]
enum LayoutMode {
    Background,
    /// Narrow vertical cover strip beside the text.
    ///
    /// Only the `sidebar` artwork setting picks this. The adaptive `auto`
    /// choice never does, so short frames there stay compact.
    SideBySide,
    Compact,
}

impl LayoutMode {
    /// Pick the cover presentation for the media rows it would occupy.
    ///
    /// Width decides whether a cover appears at all. Height and shape then
    /// decide which one, because the two presentations answer opposite shapes:
    ///
    /// * **Background** needs a panel that is tall *and* wide. There the cover
    ///   can pop out to the full frame and the text still has room to sit over
    ///   it, so this is the mode a roomy terminal gets.
    /// * **SideBySide** is never chosen here. A short or letterboxed frame
    ///   shows no art and spends every column on readable text. The `sidebar`
    ///   setting opts into it through [`Self::for_setting`].
    /// * **Compact** is everything that does not earn the full-frame cover, and
    ///   drops the cover for a one-line status instead.
    ///
    /// Growing a terminal taller therefore moves it compact -> background, and
    /// shrinking it moves background -> compact.
    fn for_media(media: Rect) -> Self {
        if media.width < ART_MIN_MEDIA_WIDTH || media.height < ART_MIN_MEDIA_HEIGHT {
            return Self::Compact;
        }

        let tall_enough = media.height >= BACKGROUND_MIN_MEDIA_HEIGHT;
        let not_letterboxed = media_aspect_x100(media) <= BACKGROUND_MAX_ASPECT_X100;
        if tall_enough && not_letterboxed {
            Self::Background
        } else {
            // Auto never picks the sidebar; short and letterboxed panels go
            // compact.
            Self::Compact
        }
    }

    /// Pick the cover presentation the artwork setting asks for.
    ///
    /// * `Auto` is the adaptive choice in [`Self::for_media`].
    /// * `Immersive` takes the full-frame cover whenever the panel meets the
    ///   minimum art size, even when `Auto` would call it too short or
    ///   letterboxed. Below that size it is `Compact`.
    /// * `SideBar` takes the sidebar whenever the panel meets the minimum art
    ///   size and still leaves [`SIDEBAR_MIN_TEXT_WIDTH`] columns for text.
    ///   Otherwise it is `Compact`.
    /// * `Hidden` is always `Compact`, so no cover target is ever planned.
    fn for_setting(media: Rect, artwork: ArtworkMode) -> Self {
        let fits_art = media.width >= ART_MIN_MEDIA_WIDTH && media.height >= ART_MIN_MEDIA_HEIGHT;
        match artwork {
            ArtworkMode::Auto => Self::for_media(media),
            ArtworkMode::Immersive if fits_art => Self::Background,
            ArtworkMode::SideBar if fits_art && sidebar_art_width(media.width) > 0 => {
                Self::SideBySide
            }
            ArtworkMode::Immersive | ArtworkMode::SideBar | ArtworkMode::Hidden => Self::Compact,
        }
    }
}

/// Media-panel `width / height` in hundredths, so the aspect test stays in
/// integer math and cannot drift with float rounding.
fn media_aspect_x100(media: Rect) -> u32 {
    if media.height == 0 {
        return u32::MAX;
    }
    u32::from(media.width) * 100 / u32::from(media.height)
}

struct LayoutPlan {
    /// The chosen presentation. Rendering is driven by `background_area` and
    /// `art_area` rather than by this field, so it is kept for tests and for
    /// reading a plan back during diagnosis.
    #[allow(dead_code)]
    mode: LayoutMode,
    content: Rect,
    background_area: Option<Rect>,
    art_area: Option<Rect>,
    text_area: Rect,
    seek: Rect,
    logs: Option<Rect>,
    help: Option<Rect>,
    single_line: bool,
}

impl LayoutPlan {
    fn new(
        area: Rect,
        mode: LogVisibilityMode,
        enabled: bool,
        artwork: ArtworkMode,
    ) -> (Self, bool) {
        if area.width == 0 || area.height == 0 {
            return (
                Self {
                    mode: LayoutMode::Compact,
                    content: area,
                    background_area: None,
                    art_area: None,
                    text_area: area,
                    seek: area,
                    logs: None,
                    help: None,
                    single_line: true,
                },
                false,
            );
        }

        let content = area.inner(Margin {
            horizontal: if area.width >= 8 { 1 } else { 0 },
            vertical: 0,
        });
        if content.height <= 1 {
            return (
                Self {
                    mode: LayoutMode::Compact,
                    content,
                    background_area: None,
                    art_area: None,
                    text_area: content,
                    seek: content,
                    logs: None,
                    help: None,
                    single_line: true,
                },
                false,
            );
        }

        let help_height = u16::from(content.height >= 4);
        let visible = match mode {
            LogVisibilityMode::Manual => enabled,
            LogVisibilityMode::Auto => enabled && content.height >= 16,
        };
        let log_height = if visible {
            LOG_PANEL_HEIGHT.min(content.height.saturating_sub(help_height + 1))
        } else {
            0
        };
        let media_height = content
            .height
            .saturating_sub(help_height + log_height + 1)
            .max(1);

        let mut y = content.y;

        let media_rect = take_row(&mut y, content, media_height).unwrap_or(content);
        let seek = take_row(&mut y, content, 1).unwrap_or(media_rect);
        let logs = take_row(&mut y, content, log_height);
        let help = take_row(&mut y, content, help_height);

        // The mode is decided from the media rows the cover would actually
        // occupy, not from the raw frame, so opening the log panel cannot leave
        // a full-frame cover behind three lines of text.
        let mode = LayoutMode::for_setting(media_rect, artwork);

        let (bg_area, art_area, text_area) = match mode {
            // The cover takes the entire frame, including under the seek bar,
            // logs and help, and the text is inset so it reads against it.
            LayoutMode::Background => (
                Some(area),
                None,
                media_rect.inner(Margin {
                    horizontal: 2,
                    vertical: 1,
                }),
            ),
            LayoutMode::SideBySide => {
                let art_w = sidebar_art_width(media_rect.width);
                let art = Rect::new(media_rect.x, media_rect.y, art_w, media_rect.height);
                let text = Rect::new(
                    media_rect.x + art_w + 1,
                    media_rect.y,
                    media_rect.width.saturating_sub(art_w + 1),
                    media_rect.height,
                );
                (None, Some(art), text)
            }
            LayoutMode::Compact => (None, None, media_rect),
        };

        (
            Self {
                mode,
                content,
                background_area: bg_area,
                art_area,
                text_area,
                seek,
                logs,
                help,
                single_line: false,
            },
            visible,
        )
    }

    /// Whether a cover image is on screen anywhere in this plan.
    ///
    /// The text-only "cover loading…" / "cover unavailable" line is the fallback
    /// for when it is not, so this reads the plan's own decision rather than
    /// re-guessing it from the text area.
    fn shows_art(&self) -> bool {
        self.background_area.is_some() || self.art_area.is_some()
    }

    /// The background and foreground sizes to request from [`AlbumArt`].
    ///
    /// Both are `None` when the plan has no cover, so the worker is not asked
    /// to fetch or scale anything and any older image is cleared.
    fn art_targets(&self) -> (Option<Size>, Option<Size>) {
        let size = |area: Rect| Size::new(area.width, area.height);
        (self.background_area.map(size), self.art_area.map(size))
    }
}

/// Columns the sidebar cover takes out of a media panel `width` wide.
///
/// The cover scales with the panel between its bounds, then yields whatever the
/// text needs to stay readable. Returning 0 means the sidebar does not fit,
/// which the caller treats as a fall back to compact.
fn sidebar_art_width(width: u16) -> u16 {
    let scaled = (width / 4).clamp(SIDEBAR_MIN_ART_WIDTH, SIDEBAR_MAX_ART_WIDTH);
    // The gutter column between the cover and the text is part of the cost.
    let affordable = width.saturating_sub(SIDEBAR_MIN_TEXT_WIDTH + 1);
    if affordable < SIDEBAR_MIN_ART_WIDTH {
        0
    } else {
        scaled.min(affordable)
    }
}

fn scroll_text(text: &str, max_width: usize, offset: usize) -> String {
    if text.chars().count() <= max_width {
        return text.to_string();
    }

    let separator = "  |  ";
    let full_text = format!("{}{}{}", text, separator, text);
    let char_len = text.chars().count() + separator.chars().count();

    let start_char = offset % char_len;
    let chars: Vec<char> = full_text.chars().collect();

    let end_char = (start_char + max_width).min(chars.len());
    chars[start_char..end_char].iter().collect()
}

fn take_row(y: &mut u16, content: Rect, height: u16) -> Option<Rect> {
    if height == 0 {
        return None;
    }
    let row = Rect::new(content.x, *y, content.width, height);
    *y = y.saturating_add(height);
    Some(row)
}

#[derive(Clone)]
enum VisualRow {
    AlbumHeader(String),
    Track {
        entry: Entry,
        is_current: bool,
        is_last: bool,
    },
    Separator,
}

/// Build the rows for one navigation section in its existing data order.
///
/// Album grouping is deliberately local to the section. The heard and unheard
/// lists are separate visual sections even when their first albums have the
/// same name, so each section gets its own header and final-track marker.
fn build_section_rows(
    entries: &[Entry],
    list: crate::discovery::ListKind,
    cursor: crate::discovery::NavigationCursor,
) -> Vec<VisualRow> {
    let mut rows = Vec::with_capacity(entries.len() * 2);
    let mut last_album: Option<Arc<str>> = None;

    for (index, track) in entries.iter().enumerate() {
        if last_album.as_ref() != Some(&track.album_name) {
            rows.push(VisualRow::AlbumHeader(track.album_name.to_string()));
            last_album = Some(track.album_name.clone());
        }

        let is_last = entries
            .get(index + 1)
            .is_none_or(|next| next.album_name != track.album_name);
        let is_current = cursor.is_valid() && cursor.list() == list && cursor.index() == index;

        rows.push(VisualRow::Track {
            entry: track.clone(),
            is_current,
            is_last,
        });
    }

    rows
}

/// Build the complete list while preserving the heard-first, forward order.
///
/// A stale or missing cursor is possible while a discovery snapshot changes.
/// In that case the first track, rather than an album header, becomes the
/// deterministic visual selection. Empty snapshots remain empty.
fn build_visual_rows(snap: &crate::discovery::NavigationSnapshot) -> Vec<VisualRow> {
    let mut rows = build_section_rows(&snap.heard, crate::discovery::ListKind::Heard, snap.cursor);

    if !snap.heard.is_empty() && !snap.unheard.is_empty() {
        rows.push(VisualRow::Separator);
    }

    rows.extend(build_section_rows(
        &snap.unheard,
        crate::discovery::ListKind::Unheard,
        snap.cursor,
    ));

    let has_selected_track = rows.iter().any(|row| {
        matches!(
            row,
            VisualRow::Track {
                is_current: true,
                ..
            }
        )
    });
    if !rows.is_empty() && !has_selected_track {
        tracing::debug!(
            cursor_list = ?snap.cursor.list(),
            cursor_index = snap.cursor.index(),
            cursor_valid = snap.cursor.is_valid(),
            "navigation cursor did not match a rendered track; selecting first track"
        );
        if let Some(VisualRow::Track { is_current, .. }) = rows
            .iter_mut()
            .find(|row| matches!(row, VisualRow::Track { .. }))
        {
            *is_current = true;
        }
    }

    rows
}

/// Return the first row of the centered viewport, using unsigned saturating
/// arithmetic so a short viewport cannot underflow while centering.
fn viewport_start(
    total_visual_lines: usize,
    current_visual_pos: Option<usize>,
    available_lines: usize,
) -> usize {
    let Some(position) = current_visual_pos else {
        return 0;
    };

    let max_start = total_visual_lines.saturating_sub(available_lines);
    let half = available_lines / 2;
    position.saturating_sub(half).min(max_start)
}

/// Color for a single track row in the list.
///
/// The active (currently playing) row is the one place in the list that carries
/// emphasis, and it uses the same album-art palette as the rest of the chrome
/// (header, seek bar, help keys) so the whole frame reads as one palette. When
/// no art palette is available yet, fall back to the previous fixed highlight so
/// the list still separates the active row from the rest.
fn track_row_color(is_current: bool, palette: Option<ArtPalette>) -> Color {
    if is_current {
        palette.map_or(Color::Yellow, |palette| palette.primary)
    } else {
        Color::DarkGray
    }
}

/// Render the media panel, and report the display width of the now-playing line
/// it drew on its first row.
///
/// The width is returned rather than recomputed by the caller so the metrics row
/// budgets against the line that was actually drawn, and so the discovery phase
/// is read once per frame.
#[cfg(test)]
fn media_text(
    app: &TuiFrame,
    art: &AlbumArt,
    layout: &LayoutPlan,
    snap: Option<&crate::discovery::NavigationSnapshot>,
    palette: Option<ArtPalette>,
) -> (Paragraph<'static>, u16) {
    let (widget, title_width, _) =
        media_text_with_cues(app, art, layout, snap, palette, app.reactive_cues);
    (widget, title_width)
}

fn media_text_with_cues(
    app: &TuiFrame,
    art: &AlbumArt,
    layout: &LayoutPlan,
    snap: Option<&crate::discovery::NavigationSnapshot>,
    palette: Option<ArtPalette>,
    cues: crate::reactive::Cues,
) -> (Paragraph<'static>, u16, Option<u16>) {
    let phase = {
        #[cfg(test)]
        {
            TEST_DISCOVERY_PHASE
                .with(|phase| phase.borrow().clone())
                .or_else(crate::discovery::phase)
        }
        #[cfg(not(test))]
        {
            crate::discovery::phase()
        }
    };
    let phase_status = match phase {
        Some(crate::discovery::DiscoveryPhase::Loading) => " loading",
        Some(crate::discovery::DiscoveryPhase::Error(e)) => {
            tracing::error!("Discovery error: {e}");
            " error"
        }
        _ => "",
    };
    let status = if app.is_paused { "paused" } else { "playing" };
    let status_color = if app.is_paused {
        Color::Yellow
    } else {
        Color::Green
    };
    let total_height = layout.text_area.height as usize;
    let art_line = (!layout.shows_art())
        .then(|| compact_art_line(art, app.shown_art_url()))
        .flatten();
    let art_line_cost = usize::from(art_line.is_some());
    let all_rows = snap.map(build_visual_rows).unwrap_or_default();
    let has_queue = !all_rows.is_empty();

    let genre_line = genre_meta_row(&app.current_track, layout.text_area.width, palette);
    // Require room for the four base header rows, the Genre/Tag row, the
    // divider, any reserved cover fallback, and at least one usable queue row
    // when a queue exists.
    let min_height_for_genre = 6 + art_line_cost + usize::from(has_queue);
    let show_genre_row = genre_line.is_some() && total_height >= min_height_for_genre;

    let usable_height = total_height.saturating_sub(art_line_cost);
    let (meta_rows_to_show, show_divider, available_lines) = if usable_height >= 5 {
        let header_rows = 5 + usize::from(show_genre_row);
        (3, true, usable_height.saturating_sub(header_rows))
    } else if usable_height == 4 {
        (3, false, 0)
    } else if usable_height == 3 {
        (2, false, 0)
    } else {
        (0, false, 0)
    };

    let mut lines = Vec::new();

    let full_status = format!(" {status}{phase_status}");
    let now_playing = now_playing_line(app, full_status, status_color, palette);
    // Measure the assembled line, so the icon, the (possibly Unicode) track name
    // and the status suffix are all accounted for in display columns.
    let now_playing_width = u16::try_from(now_playing.width()).unwrap_or(u16::MAX);
    lines.push(now_playing);

    if meta_rows_to_show >= 1 {
        lines.push(meta_row("Artist", "👤", &app.current_track.artist, palette));
    }
    if meta_rows_to_show >= 2 {
        lines.push(meta_row(
            "Album ",
            "🎵",
            &app.current_track.album_name,
            palette,
        ));
    }
    if meta_rows_to_show >= 3 {
        lines.push(meta_row("Track ", "💿", &app.current_track.name, palette));
    }
    if show_genre_row {
        if let Some(line) = genre_line {
            lines.push(line);
        }
    }

    let mut divider_y = None;
    if show_divider {
        if let Ok(offset) = u16::try_from(lines.len()) {
            divider_y = Some(layout.text_area.y.saturating_add(offset));
        }
        lines.push(reactive::divider_line(
            layout.text_area.width,
            palette,
            cues,
            app.visual_line,
        ));
    }

    if available_lines > 0 && has_queue {
        // Find cursor's visual position
        let current_visual_pos = all_rows.iter().position(|row| {
            matches!(
                row,
                VisualRow::Track {
                    is_current: true,
                    ..
                }
            )
        });

        let total_visual_lines = all_rows.len();
        let viewport_start =
            viewport_start(total_visual_lines, current_visual_pos, available_lines);

        // Render the slice
        for row in all_rows.iter().skip(viewport_start).take(available_lines) {
            match row {
                VisualRow::AlbumHeader(album) => {
                    lines.push(Line::from(vec![Span::styled(
                        format!("🎵 {}", album),
                        Style::default().fg(album_header_color(palette)),
                    )]));
                }
                VisualRow::Track {
                    entry,
                    is_current,
                    is_last,
                    ..
                } => {
                    let prefix = if *is_last { "╚─ " } else { "╠─ " };
                    let icon = if *is_current {
                        if app.is_paused {
                            "🔈"
                        } else {
                            "🔊"
                        }
                    } else {
                        "💿"
                    };
                    let color = track_row_color(*is_current, palette);

                    lines.push(Line::from(vec![
                        Span::styled(prefix, color),
                        Span::styled(icon, color),
                        Span::styled(" ", color),
                        Span::styled(entry.name.to_string(), color),
                    ]));
                }
                VisualRow::Separator => {
                    lines.push(Line::from(vec![Span::styled("---", Color::DarkGray)]));
                }
            }
        }
    }

    if let Some(line) = art_line {
        if lines.len() < total_height {
            lines.push(line);
        }
    }
    (Paragraph::new(lines), now_playing_width, divider_y)
}

/// Color for the rule that separates the header from the track list.
///
/// Structural chrome takes the muted palette member so it frames the content
/// without competing with it, and falls back to the previous fixed grey.
fn rule_color(palette: Option<ArtPalette>) -> Color {
    palette.map_or(Color::DarkGray, |palette| palette.muted)
}

/// Color for an album grouping header in the track list.
///
/// Shares the muted member with the rule, so groupings read as one structural
/// layer distinct from the tracks themselves.
fn album_header_color(palette: Option<ArtPalette>) -> Color {
    palette.map_or(Color::DarkGray, |palette| palette.muted)
}

fn clean_header_tag(tag: Option<&str>) -> Option<&str> {
    let trimmed = tag?.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        None
    } else {
        Some(trimmed)
    }
}

fn normalize_tag_key(tag: &str) -> String {
    tag.chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn tags_equivalent(a: &str, b: &str) -> bool {
    if a.to_lowercase() == b.to_lowercase() {
        return true;
    }
    let key_a = normalize_tag_key(a);
    !key_a.is_empty() && key_a == normalize_tag_key(b)
}

struct HeaderGenreMeta<'a> {
    label: &'static str,
    primary: &'a str,
    secondary: Option<&'a str>,
}

/// Extract presentation-only tag metadata for the `Genre:` / `Tag:` header row.
///
/// Uses `Genre ` when a recognized genre is available (with an optional
/// distinct secondary tag), and falls back to `Tag   ` when only an
/// unrecognized tag is present so the row never claims an unverified genre.
fn header_genre_meta(entry: &Entry) -> Option<HeaderGenreMeta<'_>> {
    let genre = clean_header_tag(entry.genre.as_deref());
    let secondary = clean_header_tag(entry.secondary_tag.as_deref());
    match (genre, secondary) {
        (Some(primary), Some(other)) if !tags_equivalent(primary, other) => Some(HeaderGenreMeta {
            label: "Genre ",
            primary,
            secondary: Some(other),
        }),
        (Some(primary), _) => Some(HeaderGenreMeta {
            label: "Genre ",
            primary,
            secondary: None,
        }),
        (None, Some(fallback)) => Some(HeaderGenreMeta {
            label: "Tag   ",
            primary: fallback,
            secondary: None,
        }),
        (None, None) => None,
    }
}

/// Build the single-line `Genre :` (or fallback `Tag   :`) metadata row sized
/// for `max_width` display columns.
///
/// Matches the label/icon/value styling of [`meta_row`]. When width is tight,
/// the optional secondary tag is dropped first; the primary value is then
/// clipped with [`truncate_to_width`] only while enough width remains for a
/// readable value. Returns `None` when no metadata exists or when only a lone
/// label or bare ellipsis would fit.
fn genre_meta_row(
    entry: &Entry,
    max_width: u16,
    palette: Option<ArtPalette>,
) -> Option<Line<'static>> {
    let meta = header_genre_meta(entry)?;
    let label_prefix = format!("{}: ", meta.label);
    let prefix_width = text_width(&label_prefix)
        .saturating_add(text_width(GENRE_ROW_ICON))
        .saturating_add(1);
    let value_budget = max_width.saturating_sub(prefix_width);
    if value_budget == 0 {
        return None;
    }

    let primary_width = text_width(meta.primary);
    let (primary_text, allow_secondary) = if primary_width <= value_budget {
        (meta.primary.to_string(), true)
    } else if value_budget >= MIN_CLIPPED_GENRE_WIDTH {
        let clipped = truncate_to_width(meta.primary, value_budget);
        let has_readable_prefix = clipped
            .strip_suffix('…')
            .is_some_and(|prefix| !prefix.is_empty());
        if !has_readable_prefix {
            return None;
        }
        (clipped, false)
    } else {
        return None;
    };

    let text_color = palette.map_or(Color::White, |palette| palette.primary);
    let label_color = palette.map_or(Color::DarkGray, |palette| palette.muted);
    let icon_color = palette.map_or(text_color, |palette| palette.secondary);

    let mut spans = vec![
        Span::styled(label_prefix, Style::default().fg(label_color)),
        Span::styled(GENRE_ROW_ICON.to_string(), Style::default().fg(icon_color)),
        Span::styled(" ".to_string(), Style::default().fg(text_color)),
        Span::styled(primary_text, Style::default().fg(text_color)),
    ];

    if allow_secondary {
        if let Some(secondary) = meta.secondary {
            let remaining = value_budget.saturating_sub(primary_width);
            let secondary_cost =
                text_width(HEADER_TAG_SEPARATOR).saturating_add(text_width(secondary));
            if secondary_cost <= remaining {
                spans.push(Span::styled(
                    HEADER_TAG_SEPARATOR,
                    Style::default().fg(label_color),
                ));
                spans.push(Span::styled(
                    secondary.to_string(),
                    Style::default().fg(label_color),
                ));
            }
        }
    }

    Some(Line::from(spans))
}

fn now_playing_line(
    app: &TuiFrame,
    status: String,
    color: Color,
    palette: Option<ArtPalette>,
) -> Line<'static> {
    // The title is the most emphasized text in the frame, so it takes the
    // brightest palette member; the icon takes the related secondary hue.
    let text_color = palette.map_or(Color::White, |palette| palette.bright);
    let icon_color = palette.map_or(color, |palette| palette.secondary);
    Line::from(vec![
        Span::styled(
            if app.is_paused { "Ⅱ " } else { "▶ " },
            Style::default().fg(icon_color),
        ),
        Span::styled(
            app.current_track.name.to_string(),
            Style::default().fg(text_color),
        ),
        // Playing/paused/error stays semantic: status is never recolored by art.
        Span::styled(status, Style::default().fg(color)),
    ])
}

#[cfg(test)]
fn seek_bar(
    app: &TuiFrame,
    width: u16,
    palette: Option<ArtPalette>,
    status_color: Color,
) -> Paragraph<'static> {
    seek_bar_with_cues(app, width, palette, status_color, app.reactive_cues)
}

fn seek_bar_with_cues(
    app: &TuiFrame,
    width: u16,
    palette: Option<ArtPalette>,
    status_color: Color,
    cues: crate::reactive::Cues,
) -> Paragraph<'static> {
    // The remaining track carries the primary accent, the same color as the
    // active list row, so the chrome reads as one palette. Elapsed time sits on
    // top in the brighter member, so progress reads at a glance instead of
    // relying on glyph shape alone.
    let filled_color = palette.map_or(status_color, |palette| palette.bright);
    let empty_color = palette.map_or(status_color, |palette| palette.primary);
    let (ratio, label) = match app.duration {
        Some(duration) if !duration.is_zero() => (
            (app.position.as_secs_f64() / duration.as_secs_f64()).clamp(0.0, 1.0),
            format!(
                "{} / {}",
                format_duration(app.position),
                format_duration(duration)
            ),
        ),
        _ => (0.0, format_duration(app.position)),
    };

    let label_len = label.len() as u16;
    let bar_width = width.saturating_sub(label_len + 2);

    let filled_len = (ratio * bar_width as f64).round() as usize;
    let empty_len = bar_width as usize - filled_len;

    Paragraph::new(reactive::seek_bar_line(
        filled_len,
        empty_len,
        filled_color,
        empty_color,
        &label,
        palette,
        cues,
    ))
}

fn compact_player_line(
    app: &TuiFrame,
    palette: Option<ArtPalette>,
    status_color: Color,
) -> Line<'static> {
    let bar_color = palette.map_or(status_color, |palette| palette.primary);
    let ratio = app
        .duration
        .filter(|duration| !duration.is_zero())
        .map(|duration| (app.position.as_secs_f64() / duration.as_secs_f64()).clamp(0.0, 1.0))
        .unwrap_or(0.0);
    let fill = (ratio * 6.0).round() as usize;
    let bar = format!(
        "{}{}",
        "■".repeat(fill),
        "·".repeat(6usize.saturating_sub(fill))
    );
    Line::from(vec![
        Span::styled(
            if app.is_paused { "Ⅱ " } else { "▶ " },
            Style::default().fg(bar_color),
        ),
        Span::styled(
            app.current_track.name.to_string(),
            Style::default().fg(Color::White),
        ),
        Span::styled(bar, Style::default().fg(bar_color)),
    ])
}

fn compact_art_line(art: &AlbumArt, url: Option<&str>) -> Option<Line<'static>> {
    url?;
    if art.is_loading() {
        return Some(Line::from(Span::styled(
            "cover  loading…",
            Style::default().fg(Color::DarkGray),
        )));
    }
    if art.is_unavailable() {
        return Some(Line::from(Span::styled(
            "cover  unavailable",
            Style::default().fg(Color::DarkGray),
        )));
    }
    None
}

fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

#[allow(dead_code)]
fn meta_row(label: &str, icon: &str, value: &str, palette: Option<ArtPalette>) -> Line<'static> {
    let text_color = palette.map_or(Color::White, |palette| palette.primary);
    let label_color = palette.map_or(Color::DarkGray, |palette| palette.muted);
    let icon_color = palette.map_or(text_color, |palette| palette.secondary);
    Line::from(vec![
        Span::styled(format!("{label}: "), Style::default().fg(label_color)),
        Span::styled(icon.to_string(), Style::default().fg(icon_color)),
        Span::styled(" ".to_string(), Style::default().fg(text_color)),
        Span::styled(value.to_string(), Style::default().fg(text_color)),
    ])
}

/// Color for the "logs" panel title.
///
/// The panel title is structural chrome for a secondary panel, so it takes the
/// `secondary` member: art-derived and clearly related to the rest of the frame,
/// but not competing with the now-playing title, which owns `bright`. This was
/// a hardcoded `Color::Cyan`, which was the one element that ignored the art
/// entirely and clashed with any cover whose palette was not cyan. The cyan
/// fallback also made the no-art and compact states look like they had a blue
/// theme of their own. Use the terminal's neutral grey until art supplies a
/// palette instead.
fn logs_title_color(palette: Option<ArtPalette>) -> Color {
    palette.map_or(Color::Gray, |palette| palette.secondary)
}

/// Color for the "N lines" counter beside the logs title.
///
/// Stays the quietest thing on the row, but takes the muted palette member so
/// the title and its counter read as one art-derived pair with a clear
/// hierarchy between them rather than an art color next to a fixed grey.
fn logs_count_color(palette: Option<ArtPalette>) -> Color {
    palette.map_or(Color::DarkGray, |palette| palette.muted)
}

fn render_logs(
    frame: &mut ratatui::Frame,
    area: Rect,
    log_buffer: &LogBuffer,
    palette: Option<ArtPalette>,
) {
    let visible_rows = area.height.saturating_sub(1) as usize;
    let recent = log_buffer.recent(visible_rows.max(1));
    let mut lines = Vec::with_capacity(recent.len() + 1);
    lines.push(Line::from(vec![
        Span::styled("logs", Style::default().fg(logs_title_color(palette))),
        Span::styled(
            format!("  {} lines", log_buffer.len()),
            Style::default().fg(logs_count_color(palette)),
        ),
    ]));
    lines.extend(recent.iter().map(|line| styled_log_line(line)));
    frame.render_widget(Paragraph::new(lines), area);
}

/// Display width of `text` in terminal columns.
///
/// Byte length and `chars().count()` both mis-measure emoji and CJK, which is
/// how the metrics line used to end up a column or two wide of its own box and
/// bleed into the track text. This defers to the same measurement ratatui uses
/// when it lays the text out.
fn text_width(text: &str) -> u16 {
    u16::try_from(Span::raw(text).width()).unwrap_or(u16::MAX)
}

/// One metrics field, plus how readily it is given up on a narrow row.
struct MetricsField {
    label: &'static str,
    value: String,
    /// Drop rank: the largest rank is shed first. Ranks are unique, so the drop
    /// order is total and does not lean on sort stability.
    drop_rank: u8,
}

impl MetricsField {
    /// Full form, e.g. `URLs: 12`.
    fn full(&self) -> String {
        format!("{}: {}", self.label, self.value)
    }

    /// Compact form, e.g. `URLs:12`. Only the padding is squeezed; the label
    /// itself is kept whole so a narrow row still reads as words rather than
    /// initials.
    fn compact(&self) -> String {
        format!("{}:{}", self.label, self.value)
    }
}

/// Metrics fields in display order, tagged with their drop rank.
///
/// Display order and value happen to agree today: the counts that show
/// discovery actually making progress (`URLs`, `Q`, `Alb`, `Unh`) sit to the
/// left of the two that are cheap to lose (`Hrd`, `Phase`). The rank is spelled
/// out anyway so the two can diverge later without quietly changing which
/// fields survive a narrow frame.
///
/// Ranks are fixed rather than data dependent, so a field never reappears while
/// the terminal keeps shrinking and the line does not shuffle between frames.
fn metrics_fields(metrics: &crate::discovery::DiscoveryMetrics) -> Vec<MetricsField> {
    let phase_str = match metrics.phase {
        crate::discovery::DiscoveryPhase::Loading => "loading",
        crate::discovery::DiscoveryPhase::Ready => "ready",
        crate::discovery::DiscoveryPhase::Error(_) => "error",
        crate::discovery::DiscoveryPhase::Exhausted => "exhausted",
        crate::discovery::DiscoveryPhase::Uninitialized => "init",
    };

    vec![
        MetricsField {
            label: "URLs",
            value: metrics.album_urls.to_string(),
            drop_rank: 0,
        },
        MetricsField {
            label: "Q",
            value: metrics.album_queue.to_string(),
            drop_rank: 1,
        },
        MetricsField {
            label: "Alb",
            value: metrics.albums_total.to_string(),
            drop_rank: 2,
        },
        MetricsField {
            label: "Unh",
            value: metrics.unheard_count.to_string(),
            drop_rank: 3,
        },
        MetricsField {
            label: "Hrd",
            value: metrics.heard_count.to_string(),
            drop_rank: 4,
        },
        MetricsField {
            label: "Phase",
            value: phase_str.to_string(),
            drop_rank: 5,
        },
    ]
}

/// Join the still-selected fields, preserving their original left-to-right
/// order and putting separators only between them.
fn metrics_join(fields: &[&MetricsField], compact: bool) -> String {
    let separator = if compact {
        METRICS_SEPARATOR_COMPACT
    } else {
        METRICS_SEPARATOR
    };
    fields
        .iter()
        .map(|field| {
            if compact {
                field.compact()
            } else {
                field.full()
            }
        })
        .collect::<Vec<_>>()
        .join(separator)
}

/// Build the most valuable metrics line that fits `budget` columns.
///
/// The policy, widest form first:
///
/// 1. every field, full labels: the wide-frame line is unchanged;
/// 2. every field, compact labels;
/// 3. the same two forms again with the lowest-value field dropped, then the
///    next lowest, and so on.
///
/// So width is paid for by shedding `Phase` and `Hrd` first, and `URLs` is the
/// last field standing. There is deliberately no suffix truncation: the old
/// behaviour dropped fields from the left, which threw away exactly the counts
/// worth watching. Returns `None` when no selected form fits, because a clipped
/// line would collide with the track text it shares a row with; hiding it is
/// the cleaner outcome.
fn metrics_line_text(metrics: &crate::discovery::DiscoveryMetrics, budget: u16) -> Option<String> {
    if budget == 0 {
        return None;
    }

    let fields = metrics_fields(metrics);
    let mut drop_order: Vec<usize> = (0..fields.len()).collect();
    drop_order.sort_by_key(|&index| std::cmp::Reverse(fields[index].drop_rank));

    let mut kept = vec![true; fields.len()];
    for dropped in 0..=fields.len() {
        let selected: Vec<&MetricsField> = fields
            .iter()
            .zip(&kept)
            .filter(|(_, keep)| **keep)
            .map(|(field, _)| field)
            .collect();
        if selected.is_empty() {
            return None;
        }

        for compact in [false, true] {
            let text = metrics_join(&selected, compact);
            if text_width(&text) <= budget {
                return Some(text);
            }
        }

        if let Some(&index) = drop_order.get(dropped) {
            kept[index] = false;
        }
    }
    None
}

/// Where the metrics line may draw: the row it shares with the now-playing
/// text, and the columns still free on that row.
#[derive(Debug, PartialEq, Eq)]
struct MetricsSlot {
    /// Row shared with the now-playing/status line.
    y: u16,
    /// First column the metrics may use.
    x_min: u16,
    /// One past the last column the metrics may use.
    x_end: u16,
}

impl MetricsSlot {
    fn budget(&self) -> u16 {
        self.x_end.saturating_sub(self.x_min)
    }
}

/// Measure the real horizontal gap left on the now-playing row.
///
/// The now-playing line is drawn at the text area's own origin, which is inset
/// from the frame edge and, in side-by-side mode, sits to the right of the
/// album art. Budgeting against the full frame width instead (as this used to)
/// let the metrics run straight over the track text, and a fixed row offset put
/// them on the `Artist` row in the layouts where the now-playing line is not on
/// row 1. Both are derived here instead of assumed.
///
/// Returns `None` when there is no clean gap, in which case nothing is drawn.
fn metrics_slot(content: Rect, text_area: Rect, title_width: u16) -> Option<MetricsSlot> {
    let y = text_area.y;
    if y < content.y || y >= content.y.saturating_add(content.height) {
        return None;
    }

    // Left edge: past the track text, plus the gap that keeps the two apart.
    let x_min = text_area
        .x
        .saturating_add(title_width)
        .saturating_add(METRICS_MIN_LEFT_GAP);
    // Right edge: the content edge, less the reserved right padding.
    let x_end = content
        .x
        .saturating_add(content.width)
        .saturating_sub(METRICS_RIGHT_PAD);

    if x_end <= x_min || x_end <= content.x {
        return None;
    }
    Some(MetricsSlot { y, x_min, x_end })
}

fn render_metrics(
    frame: &mut ratatui::Frame,
    layout: &LayoutPlan,
    title_width: u16,
    metrics: &crate::discovery::DiscoveryMetrics,
    palette: Option<ArtPalette>,
) {
    // No clean gap beside the track text, e.g. a long title: draw nothing
    // rather than over the title.
    let Some(slot) = metrics_slot(layout.content, layout.text_area, title_width) else {
        return;
    };
    let Some(text) = metrics_line_text(metrics, slot.budget()) else {
        // Too narrow for even the compact single-field form.
        return;
    };

    // Metrics are ambient information, so they take the secondary hue: present
    // but not competing with the title or the active row.
    let color = palette.map_or(Color::DarkGray, |palette| palette.secondary);
    let width = text_width(&text);
    // Right-align within the slot, which already reserves the right padding and
    // the gap on the left.
    let x = slot.x_end.saturating_sub(width).max(slot.x_min);

    frame.render_widget(
        Paragraph::new(Line::from(vec![Span::styled(
            text,
            Style::default().fg(color),
        )])),
        Rect::new(x, slot.y, width, 1),
    );
}

/// Draw the settings panel over the player frame.
///
/// The panel is an overlay rather than a replacement view: it clears its own
/// area and leaves the rest of the frame alone, so the cover and the seek bar
/// stay put behind it and closing the panel needs no redraw of state it changed.
fn render_settings(
    frame: &mut ratatui::Frame,
    area: Rect,
    settings: &SettingsFrame,
    palette: Option<ArtPalette>,
) {
    frame.render_widget(Clear, area);

    let border = rule_color(palette);
    let accent = palette.map_or(Color::Yellow, |palette| palette.primary);

    if area.width < SETTINGS_MIN_WIDTH || area.height < SETTINGS_MIN_HEIGHT {
        // Too small for two readable columns: say why, rather than drawing a
        // split neither side can use. The message is trimmed to the box so it
        // cannot itself be clipped into nonsense.
        let block = Block::bordered()
            .border_style(Style::default().fg(border))
            .title(Span::styled(" settings ", Style::default().fg(accent)));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_to_width("too small", inner.width),
                Style::default().fg(accent),
            ))),
            inner,
        );
        return;
    }

    let outer = Block::bordered()
        .border_style(Style::default().fg(border))
        .title(Span::styled(
            format!(" {} ", settings_title(settings, area)),
            Style::default().fg(accent),
        ))
        .title_bottom(Span::styled(
            format!(" {} ", settings_hint(settings, area.width)),
            Style::default().fg(Color::DarkGray),
        ));
    let inner = outer.inner(area);
    frame.render_widget(outer, area);

    // A picker takes the whole panel, so a long device name gets every column
    // and the list gets every row.
    if let Some(picker) = settings.picker.as_ref() {
        render_settings_picker(frame, inner, picker, palette);
        return;
    }

    if inner.width + 2 < SETTINGS_SPLIT_MIN_WIDTH {
        // Too narrow for a split that either column could use: show only the
        // focused one, at full width, so its rows stay readable. The title names
        // the category, which is the context the hidden column would have given.
        match settings.focus {
            SettingsFocus::Master => render_settings_master(frame, inner, settings, palette, false),
            SettingsFocus::Detail => render_settings_detail(frame, inner, settings, palette),
        }
        return;
    }

    // On a narrow panel the category column yields rather than holding its full
    // width, because the option rows are what the reader came for.
    let master_width = SETTINGS_MASTER_WIDTH.min(inner.width / 2);
    let [master_area, detail_area] =
        Layout::horizontal([Constraint::Length(master_width), Constraint::Min(0)]).areas(inner);

    render_settings_master(frame, master_area, settings, palette, true);
    render_settings_detail(frame, detail_area, settings, palette);
}

/// The panel title. In the drilled-down layout it names the category, since the
/// category list itself is off screen there.
fn settings_title(settings: &SettingsFrame, area: Rect) -> String {
    if let Some(picker) = settings.picker.as_ref() {
        return format!("settings · {}", picker.title);
    }
    let drilled = area.width < SETTINGS_SPLIT_MIN_WIDTH;
    if drilled && settings.focus == SettingsFocus::Detail {
        format!("settings · {}", settings.category_label)
    } else {
        "settings".to_string()
    }
}

/// The category column. Focus is shown by which column's cursor is bright, so
/// the two lists never both look active.
///
/// `divider` draws the rule between the two columns, and is off when this column
/// is the only one on screen.
fn render_settings_master(
    frame: &mut ratatui::Frame,
    area: Rect,
    settings: &SettingsFrame,
    palette: Option<ArtPalette>,
    divider: bool,
) {
    let focused = settings.focus == SettingsFocus::Master;
    let items: Vec<ListItem> = SettingsCategory::ALL
        .iter()
        .map(|category| {
            ListItem::new(Line::from(Span::styled(
                category.label(),
                Style::default().fg(Color::Gray),
            )))
        })
        .collect();

    let borders = if divider {
        ratatui::widgets::Borders::RIGHT
    } else {
        ratatui::widgets::Borders::NONE
    };

    let mut state = ListState::default().with_selected(Some(settings.category));
    frame.render_stateful_widget(
        List::new(items)
            .block(
                Block::new()
                    .borders(borders)
                    .border_style(Style::default().fg(rule_color(palette)))
                    .padding(ratatui::widgets::Padding::horizontal(1)),
            )
            .highlight_style(selection_style(focused, palette))
            .highlight_symbol(if focused { "› " } else { "  " }),
        area,
        &mut state,
    );
}

/// The option column for the selected category.
fn render_settings_detail(
    frame: &mut ratatui::Frame,
    area: Rect,
    settings: &SettingsFrame,
    palette: Option<ArtPalette>,
) {
    let focused = settings.focus == SettingsFocus::Detail;
    let block = Block::new().padding(ratatui::widgets::Padding::horizontal(1));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if settings.rows.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "no options",
                Style::default().fg(Color::DarkGray),
            ))),
            inner,
        );
        return;
    }

    // The cursor and hint columns are fixed, so the value column takes whatever
    // is left and is what gets truncated on a narrow frame.
    let hint_width = settings
        .rows
        .iter()
        .map(|(_, _, hint)| text_width(hint))
        .max()
        .unwrap_or(0);
    let label_width = settings
        .rows
        .iter()
        .map(|(label, _, _)| text_width(label))
        .chain(
            settings
                .output_status
                .is_some()
                .then(|| text_width(OUTPUT_STATUS_LABEL)),
        )
        .max()
        .unwrap_or(0);

    // The status line (Audio) or live meters (Visuals) sit under the options.
    // They only take rows the options do not need, so on a short panel they
    // yield before any option is scrolled out of view.
    let option_rows = u16::try_from(settings.rows.len()).unwrap_or(u16::MAX);
    let (list_area, status_area, meters_area) = match (
        settings.output_status.as_ref(),
        settings.visual_meters.as_ref(),
    ) {
        (Some(_), _) if inner.height > option_rows => {
            let spacer = u16::from(inner.height > option_rows + 1);
            let [list_area, _, status_area, _] = Layout::vertical([
                Constraint::Length(option_rows),
                Constraint::Length(spacer),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .areas(inner);
            (list_area, Some(status_area), None)
        }
        (_, Some(_)) if inner.height > option_rows => {
            let [list_area, meters_area] =
                Layout::vertical([Constraint::Length(option_rows), Constraint::Min(0)])
                    .areas(inner);
            (list_area, None, Some(meters_area))
        }
        _ => (inner, None, None),
    };

    let items: Vec<ListItem> = settings
        .rows
        .iter()
        .map(|(label, value, hint)| {
            let spans = settings_row_spans(
                label,
                value,
                hint,
                label_width,
                hint_width,
                inner.width,
                palette,
            );
            ListItem::new(Line::from(spans))
        })
        .collect();

    let mut state = ListState::default().with_selected(Some(settings.option));
    frame.render_stateful_widget(
        List::new(items)
            .highlight_style(selection_style(focused, palette))
            .highlight_symbol(if focused { "› " } else { "  " }),
        list_area,
        &mut state,
    );

    if let (Some(status), Some(status_area)) = (settings.output_status.as_ref(), status_area) {
        frame.render_widget(
            Paragraph::new(Line::from(output_status_spans(
                status,
                label_width,
                status_area.width,
                palette,
            ))),
            status_area,
        );
    }

    if let (Some(visual_meters), Some(meters_area)) = (settings.visual_meters.as_ref(), meters_area)
    {
        meters::render_visual_meters(frame, meters_area, visual_meters, palette);
    }
}

/// Draw a staged picker: an optional note, then a list that scrolls to keep
/// the cursor in view.
fn render_settings_picker(
    frame: &mut ratatui::Frame,
    area: Rect,
    picker: &PickerFrame,
    palette: Option<ArtPalette>,
) {
    let inner = Block::new()
        .padding(ratatui::widgets::Padding::horizontal(1))
        .inner(area);

    // The note wraps to at most two lines rather than clipping its end. The
    // list keeps two rows; the note gives up its spacer, then its last line,
    // before it takes them.
    let room = usize::from(inner.height.saturating_sub(2));
    let budget = room.min(2);
    let mut note_lines = picker
        .note
        .as_deref()
        .map_or_else(Vec::new, |note| wrap_to_width(note, inner.width));
    if note_lines.len() > budget {
        // Fold the lines that do not fit into the last one, so the cut is
        // marked with an ellipsis.
        let rest = note_lines.split_off(budget.saturating_sub(1)).join(" ");
        if budget > 0 {
            note_lines.push(truncate_to_width(&rest, inner.width));
        }
    }
    let spacer = usize::from(!note_lines.is_empty() && room > note_lines.len());
    let note_rows = u16::try_from(note_lines.len() + spacer).unwrap_or(u16::MAX);
    let [note_area, list_area] =
        Layout::vertical([Constraint::Length(note_rows), Constraint::Min(0)]).areas(inner);
    if !note_lines.is_empty() {
        let style = Style::default().fg(Color::DarkGray);
        frame.render_widget(
            Paragraph::new(
                note_lines
                    .into_iter()
                    .map(|line| Line::from(Span::styled(line, style)))
                    .collect::<Vec<_>>(),
            ),
            note_area,
        );
    }

    let accent = palette.map_or(Color::Yellow, |palette| palette.primary);
    let value_color = palette.map_or(Color::White, |palette| palette.bright);
    // The highlight symbol takes two columns from every row.
    let width = list_area.width.saturating_sub(2);
    let items: Vec<ListItem> = picker
        .rows
        .iter()
        .map(|row| {
            ListItem::new(Line::from(picker_row_spans(
                row,
                width,
                value_color,
                accent,
            )))
        })
        .collect();

    let mut state = ListState::default().with_selected(Some(picker.cursor));
    frame.render_stateful_widget(
        List::new(items)
            .highlight_style(selection_style(true, palette))
            .highlight_symbol("› "),
        list_area,
        &mut state,
    );
}

/// One picker row: mark, label, then dim detail. The detail goes first as the
/// row narrows, then the label is clipped; the mark is what shows the draft.
fn picker_row_spans(
    row: &PickerRow,
    width: u16,
    value_color: Color,
    accent: Color,
) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut used = 0u16;
    if row.action {
        let button = truncate_to_width(&format!("[ {} ]", row.label), width);
        used += text_width(&button);
        spans.push(Span::styled(
            button,
            Style::default().fg(accent).add_modifier(Modifier::BOLD),
        ));
    } else {
        if !row.mark.is_empty() {
            let mark = format!("{} ", row.mark);
            used += text_width(&mark);
            spans.push(Span::styled(mark, Style::default().fg(Color::Gray)));
        }
        let label = truncate_to_width(&row.label, width.saturating_sub(used));
        used += text_width(&label);
        spans.push(Span::styled(label, Style::default().fg(value_color)));
    }

    let rest = width.saturating_sub(used + 2);
    if !row.detail.is_empty() && rest >= 5 {
        spans.push(Span::raw("  "));
        spans.push(Span::styled(
            truncate_to_width(&row.detail, rest),
            Style::default().fg(Color::DarkGray),
        ));
    }
    spans
}

/// Build one option row: label, value, then a right-aligned key hint.
///
/// The row sheds decoration in a fixed order as it narrows: the hint goes first,
/// then the label's alignment padding, then the label itself is clipped. The
/// value is defended longest, because a row showing a label with no value tells
/// the reader nothing at all.
fn settings_row_spans(
    label: &str,
    value: &str,
    hint: &str,
    label_width: u16,
    hint_width: u16,
    total_width: u16,
    palette: Option<ArtPalette>,
) -> Vec<Span<'static>> {
    // The highlight symbol takes two columns from every row, selected or not.
    let available = total_width.saturating_sub(2);
    let gap = 2u16;
    let value_color = if label == SettingsOption::VisualTiming.label() && value.contains("inactive")
    {
        Color::Gray
    } else {
        palette.map_or(Color::White, |palette| palette.bright)
    };

    // Aligned label column, unless holding the alignment would starve the value.
    let label_column = settings_label_column(label, label_width, available, gap);

    let shown_label = truncate_to_width(label, label_column);
    let label_pad = usize::from(label_column.saturating_sub(text_width(&shown_label)));

    let mut spans = vec![
        Span::styled(shown_label, Style::default().fg(Color::Gray)),
        Span::raw(" ".repeat(label_pad + usize::from(gap))),
    ];

    let value_budget = available.saturating_sub(label_column + gap);
    // Room for the hint plus a gap in front of it, or the value takes the rest.
    let hint_cost = hint_width + gap;

    if value_budget > hint_cost + SETTINGS_VALUE_MIN_WIDTH
        && text_width(value) <= value_budget - hint_cost
    {
        let value_room = value_budget - hint_cost;
        let shown = truncate_to_width(value, value_room);
        let value_pad = usize::from(value_room.saturating_sub(text_width(&shown)));
        spans.push(Span::styled(shown, Style::default().fg(value_color)));
        spans.push(Span::raw(" ".repeat(value_pad + usize::from(gap))));
        spans.push(Span::styled(
            hint.to_string(),
            Style::default().fg(Color::DarkGray),
        ));
    } else {
        spans.push(Span::styled(
            truncate_to_width(value, value_budget),
            Style::default().fg(value_color),
        ));
    }

    spans
}

/// Columns a row's value keeps before the label may claim its alignment
/// padding. Enough for a short value ("on", "20 fps") or a marked clip.
const SETTINGS_VALUE_MIN_WIDTH: u16 = 8;

/// Width of a row's label column: the shared aligned width, unless holding it
/// would starve the value, in which case the label is clipped instead.
fn settings_label_column(label: &str, label_width: u16, available: u16, gap: u16) -> u16 {
    if available.saturating_sub(label_width + gap) >= SETTINGS_VALUE_MIN_WIDTH {
        label_width
    } else {
        text_width(label)
            .min(available.saturating_sub(SETTINGS_VALUE_MIN_WIDTH + gap))
            .max(1)
    }
}

/// Build the read-only output status line, aligned with the option rows above.
///
/// It has no key hint, so the status takes the whole value column. As it
/// narrows the device name goes first; the keyword is what says whether audio
/// is actually reaching the device, so it is kept longest.
fn output_status_spans(
    status: &OutputStatus,
    label_width: u16,
    total_width: u16,
    palette: Option<ArtPalette>,
) -> Vec<Span<'static>> {
    let available = total_width.saturating_sub(2);
    let gap = 2u16;
    let label_column = settings_label_column(OUTPUT_STATUS_LABEL, label_width, available, gap);

    let shown_label = truncate_to_width(OUTPUT_STATUS_LABEL, label_column);
    let label_pad = usize::from(label_column.saturating_sub(text_width(&shown_label)));
    let mut spans = vec![
        // Matches the highlight-symbol column the list reserves on every row.
        Span::raw("  "),
        Span::styled(shown_label, Style::default().fg(Color::DarkGray)),
        Span::raw(" ".repeat(label_pad + usize::from(gap))),
    ];

    let budget = available.saturating_sub(label_column + gap);
    let keyword = status.keyword();
    let shown_keyword = truncate_to_width(keyword, budget);
    let keyword_fits = shown_keyword == keyword;
    spans.push(Span::styled(
        shown_keyword,
        Style::default()
            .fg(status.color())
            .add_modifier(Modifier::BOLD),
    ));

    // A detail clipped to a lone separator or ellipsis says nothing, so it is
    // only drawn when a few characters of the device name can follow.
    let rest = budget.saturating_sub(text_width(keyword));
    let detail = status.detail();
    if keyword_fits && !detail.is_empty() && rest >= 5 {
        spans.push(Span::styled(
            truncate_to_width(&detail, rest),
            Style::default().fg(palette.map_or(Color::Gray, |palette| palette.bright)),
        ));
    }

    spans
}

/// Clip `text` to `width` columns, marking the cut with an ellipsis so a
/// truncated value cannot be misread as the whole value.
fn truncate_to_width(text: &str, width: u16) -> String {
    if text_width(text) <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    if width == 1 {
        return "…".to_string();
    }

    let budget = width - 1;
    let mut out = String::new();
    let mut used = 0u16;
    for ch in text.chars() {
        let ch_width = text_width(&ch.to_string());
        if used + ch_width > budget {
            break;
        }
        out.push(ch);
        used += ch_width;
    }
    out.push('…');
    out
}

/// Break `text` into lines of at most `width` columns, at spaces. A word wider
/// than a whole line is clipped with [`truncate_to_width`].
fn wrap_to_width(text: &str, width: u16) -> Vec<String> {
    if width == 0 {
        return Vec::new();
    }
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let word = truncate_to_width(word, width);
        if line.is_empty() {
            line = word;
        } else if text_width(&line) + 1 + text_width(&word) <= width {
            line.push(' ');
            line.push_str(&word);
        } else {
            lines.push(std::mem::replace(&mut line, word));
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// Highlight for the cursor row. The unfocused column keeps a dim marker so the
/// panel still shows where returning focus will land.
fn selection_style(focused: bool, palette: Option<ArtPalette>) -> Style {
    if focused {
        Style::default()
            .fg(palette.map_or(Color::Yellow, |palette| palette.primary))
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    }
}

/// Key hints for the panel footer, matched to what the cursor row can do.
///
/// The hint shares the bottom border with the box corners, so it is built to fit
/// `width` and drops its least important segment first. A hint clipped mid-word
/// is worse than a shorter hint, so it is never simply truncated.
fn settings_hint(settings: &SettingsFrame, width: u16) -> String {
    // Two corners, plus the space each side of the text inside the border.
    let budget = usize::from(width.saturating_sub(4));

    let segments: Vec<String> = match settings.focus {
        _ if settings.picker.is_some() => settings
            .picker
            .iter()
            .flat_map(|picker| picker.hints.iter().map(|hint| hint.to_string()))
            .collect(),
        SettingsFocus::Master => vec![
            "↑/↓ category".to_string(),
            "→ options".to_string(),
            "esc close".to_string(),
        ],
        SettingsFocus::Detail => {
            let (label, row) = settings
                .rows
                .get(settings.option)
                .map(|(label, _, hint)| (*label, *hint))
                .unwrap_or(("", ""));
            let action = match row {
                "enter" => "enter cycle",
                "space" => "space toggle",
                "←/→" => "←/→ adjust",
                "enter…" => "enter choose",
                _ => "read only",
            };
            if label == SettingsOption::VisualTiming.label() {
                let candidates: [&[&str]; 5] = [
                    &["↑/↓ option", "←/→ adjust", "enter reset", "esc back"],
                    &["←/→ adjust", "enter reset", "esc back"],
                    &["←/→ adjust", "esc back"],
                    &["esc back"],
                    &[],
                ];
                for candidate in candidates {
                    let joined = candidate.join("   ");
                    if usize::from(text_width(&joined)) <= budget {
                        return joined;
                    }
                }
                return String::new();
            }
            vec![
                "↑/↓ option".to_string(),
                action.to_string(),
                "esc back".to_string(),
            ]
        }
    };

    // Drop from the front: the last segment is the one that gets the reader
    // unstuck, so it is the one worth keeping on a cramped frame.
    for skip in 0..segments.len() {
        let candidate = segments[skip..].join("   ");
        if usize::from(text_width(&candidate)) <= budget {
            return candidate;
        }
    }
    String::new()
}

/// The settings panel's area: centered, and inset from the frame so the player
/// behind it still reads as the thing the panel is sitting on top of.
///
/// The inset is a luxury, not a requirement, so it is given up before the panel
/// is. A frame with only just enough room for the two columns spends all of it
/// on them rather than insetting itself below the minimum and reporting that it
/// is too small.
fn settings_area(content: Rect) -> Rect {
    let width = content
        .width
        .saturating_sub(content.width / 6)
        .max(SETTINGS_MIN_WIDTH.min(content.width))
        .max(1);
    let height = content
        .height
        .saturating_sub(content.height / 6)
        .max(SETTINGS_MIN_HEIGHT.min(content.height))
        .max(1);
    let x = content.x + (content.width.saturating_sub(width)) / 2;
    let y = content.y + (content.height.saturating_sub(height)) / 2;
    Rect::new(x, y, width, height)
}

/// One key and its label in the help line.
struct HelpSegment {
    key: &'static str,
    full: &'static str,
    compact: &'static str,
}

/// Joiner between help segments in the full form.
const HELP_SEPARATOR: &str = "   ";
/// Joiner between help segments in the compact form.
const HELP_SEPARATOR_COMPACT: &str = "  ";

/// Help segments in display order, and the order they are dropped in.
///
/// Seeking and the log toggle go first. Play/pause, next, previous, quit and
/// settings are what a new user needs, so they stay longest, and `s settings`
/// stays last because nothing else in the frame says how to open the panel.
fn help_segments(show_logs: bool) -> (Vec<HelpSegment>, [&'static str; 7]) {
    let segments = vec![
        HelpSegment {
            key: "p",
            full: "play/pause",
            compact: "play",
        },
        HelpSegment {
            key: "←/→",
            full: "seek 5s, repeat faster",
            compact: "seek",
        },
        HelpSegment {
            key: "n",
            full: "next",
            compact: "next",
        },
        HelpSegment {
            key: "b",
            full: "prev",
            compact: "prev",
        },
        HelpSegment {
            key: "s",
            full: "settings",
            compact: "settings",
        },
        HelpSegment {
            key: "l",
            full: if show_logs { "hide logs" } else { "show logs" },
            compact: "logs",
        },
        HelpSegment {
            key: "q",
            full: "quit",
            compact: "quit",
        },
    ];
    let drop_order = ["←/→", "l", "b", "n", "p", "q", "s"];
    (segments, drop_order)
}

/// Pick the help segments that fit `width`, and whether to use their compact
/// form.
///
/// Every segment is tried in full, then all in compact form, and only then is
/// a segment dropped, so the line shortens its labels before it loses a key.
/// The result is never clipped mid-word.
fn help_fit(show_logs: bool, width: u16) -> (Vec<HelpSegment>, bool) {
    let (mut segments, drop_order) = help_segments(show_logs);
    let measure = |segments: &[HelpSegment], compact: bool| {
        let separator = if compact {
            HELP_SEPARATOR_COMPACT
        } else {
            HELP_SEPARATOR
        };
        let text = segments
            .iter()
            .map(|segment| {
                let label = if compact {
                    segment.compact
                } else {
                    segment.full
                };
                format!("{} {label}", segment.key)
            })
            .collect::<Vec<_>>()
            .join(separator);
        text_width(&text)
    };

    if measure(&segments, false) <= width {
        return (segments, false);
    }
    for key in drop_order {
        if measure(&segments, true) <= width {
            return (segments, true);
        }
        segments.retain(|segment| segment.key != key);
    }
    (segments, true)
}

fn help_line(
    show_logs: bool,
    palette: Option<ArtPalette>,
    status_color: Color,
    width: u16,
) -> Paragraph<'static> {
    let (segments, compact) = help_fit(show_logs, width);
    let separator = if compact {
        HELP_SEPARATOR_COMPACT
    } else {
        HELP_SEPARATOR
    };
    let mut spans = Vec::with_capacity(segments.len() * 2);
    for (index, segment) in segments.iter().enumerate() {
        let label = if compact {
            segment.compact
        } else {
            segment.full
        };
        let gap = if index + 1 < segments.len() {
            separator
        } else {
            ""
        };
        spans.push(help_key(segment.key, palette, status_color));
        spans.push(help_label(&format!(" {label}{gap}")));
    }
    Paragraph::new(Line::from(spans))
}

fn help_key(key: &str, palette: Option<ArtPalette>, status_color: Color) -> Span<'static> {
    let color = palette.map_or(status_color, |palette| palette.primary);
    Span::styled(key.to_string(), Style::default().fg(color))
}

fn help_label(text: &str) -> Span<'static> {
    Span::styled(text.to_string(), Style::default().fg(Color::DarkGray))
}

fn styled_log_line(raw: &str) -> Line<'static> {
    let color = if raw.starts_with("ERROR") {
        Color::Red
    } else if raw.starts_with("WARN") {
        Color::Yellow
    } else if raw.starts_with("DEBUG") || raw.starts_with("TRACE") {
        Color::DarkGray
    } else {
        Color::Gray
    };
    Line::from(Span::styled(raw.to_string(), Style::default().fg(color)))
}

#[cfg(test)]
mod tests;
