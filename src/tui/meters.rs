use crate::album_art::ArtPalette;
use crate::reactive::clamp_unit;
use crate::settings::ReactiveMode;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

/// Fixed lower bound of the raw stem RMS bar graph, in dBFS.
pub(super) const STEM_DB_FLOOR: f32 = -60.0;
/// Fixed upper bound of the raw stem RMS bar graph, in dBFS.
pub(super) const STEM_DB_CEIL: f32 = 0.0;
/// Hot-zone threshold above which bar cells highlight in warning yellow.
const STEM_HOT_DB: f32 = -6.0;
/// Beat pulse threshold for a lit diamond indicator.
const BEAT_LIT_FLOOR: f32 = 0.15;
/// Beat pulse threshold for a bold strike emphasis.
const BEAT_STRIKE_FLOOR: f32 = 0.55;

const STEM_LABELS_FULL: [&str; 4] = ["drums ", "bass  ", "vocals", "other "];
const STEM_LABELS_SHORT: [&str; 4] = ["drm", "bas", "vox", "oth"];
const STEM_TAGS_COMPACT: [&str; 4] = ["D", "B", "V", "O"];
const SUB_BLOCKS: [char; 8] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉'];

/// Snapshot of live meter data rendered below the Visuals settings options.
///
/// Captured once per frame under the app mutex so the draw path never reads
/// audio state or performs DSP.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct VisualMetersSnapshot {
    pub reactive_mode: ReactiveMode,
    pub is_paused: bool,
    /// Unsmoothed, band-limited linear PCM RMS in `[drums, bass, vocals, other]` order.
    pub stem_rms: Option<[f32; 4]>,
    /// True when Stems mode is active but the current position fell back to mix cues.
    pub stem_fallback: bool,
    /// Fresh mix-derived rhythmic cadence pulse in `[0.0, 1.0]`. `Some(0.0)` is live
    /// between beats; `None` means the tracker has no fresh data.
    pub beat_meter: Option<f32>,
    /// Concise bus status string from `reactive::Bus::status()`.
    pub reactive_status: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct StemReading {
    pub db: f32,
    pub fill: f32,
    pub clipping: bool,
    pub silent: bool,
}

impl StemReading {
    /// Convert a linear PCM RMS magnitude to a fixed `-60..0 dBFS` meter reading.
    ///
    /// No auto-gain or smoothing is applied: a given RMS always maps to the exact
    /// same dBFS value and bar fill regardless of the other stems.
    pub(super) fn from_rms(rms: f32) -> Self {
        if rms.is_nan() || rms <= 0.0 {
            return Self {
                db: f32::NEG_INFINITY,
                fill: 0.0,
                clipping: false,
                silent: true,
            };
        }
        if rms.is_infinite() {
            return Self {
                db: f32::INFINITY,
                fill: 1.0,
                clipping: true,
                silent: false,
            };
        }

        let db = 20.0 * rms.log10();
        let clipping = rms > 1.0;
        let span = STEM_DB_CEIL - STEM_DB_FLOOR;
        let fill = ((db - STEM_DB_FLOOR) / span).clamp(0.0, 1.0);
        Self {
            db,
            fill,
            clipping,
            silent: db <= -99.95,
        }
    }

    /// Format the reading to an exact 8-column dBFS string (e.g. `"-28.4 dB"`,
    /// `"  0.0 dB"`, `" +3.5 dB"`, `"   -∞ dB"`).
    pub(super) fn format_db_wide(self) -> String {
        if self.silent || !self.db.is_finite() {
            if self.clipping {
                return " +99+ dB".to_string();
            }
            return "   -∞ dB".to_string();
        }
        if self.clipping {
            if self.db >= 99.95 {
                return " +99+ dB".to_string();
            }
            let rounded = rounded_tenths(self.db.max(0.0));
            return format!("{:>8}", format!("+{rounded:.1} dB"));
        }
        let rounded = rounded_tenths(self.db);
        format!("{:>8}", format!("{rounded:.1} dB"))
    }

    /// Format the reading to a compact 5-column dBFS string for narrow panes.
    pub(super) fn format_db_narrow(self) -> String {
        if self.silent || !self.db.is_finite() {
            if self.clipping {
                return "+99+!".to_string();
            }
            return "   -∞".to_string();
        }
        if self.clipping {
            if self.db >= 99.95 {
                return "+99+!".to_string();
            }
            if self.db >= 9.95 {
                return format!("{:>5}", format!("+{:.0}!", self.db));
            }
            let rounded = rounded_tenths(self.db.max(0.0));
            return format!("{:>5}", format!("+{rounded:.1}!"));
        }
        let rounded = rounded_tenths(self.db);
        format!("{:>5}", format!("{rounded:.1}"))
    }

    /// Short integer/clip token for single-line compact summaries (e.g. `-28`, `0`, `+3.5!`, `-∞`).
    fn format_db_token(self) -> String {
        if self.silent || !self.db.is_finite() {
            if self.clipping {
                return "+99+!".to_string();
            }
            return "-∞".to_string();
        }
        if self.clipping {
            if self.db >= 99.95 {
                return "+99+!".to_string();
            }
            let rounded = rounded_tenths(self.db.max(0.0));
            return format!("+{rounded:.1}!");
        }
        let rounded = self.db.round();
        let rounded = if rounded == 0.0 { 0.0 } else { rounded };
        format!("{rounded:.0}")
    }
}

fn rounded_tenths(value: f32) -> f32 {
    let rounded = (value * 10.0).round() / 10.0;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

struct MeterPalette {
    header: Color,
    label: Color,
    dim: Color,
    track: Color,
    value: Color,
    stems: [Color; 4],
    hot: Color,
    clip: Color,
    beat_active: Color,
    beat_idle: Color,
    status_warn: Color,
}

impl MeterPalette {
    fn from_palette(palette: Option<ArtPalette>) -> Self {
        let track = super::rule_color(palette);
        match palette {
            Some(p) => Self {
                header: p.secondary,
                label: Color::Gray,
                dim: Color::DarkGray,
                track,
                value: p.bright,
                stems: [p.bright, p.primary, p.secondary, Color::Gray],
                hot: Color::Yellow,
                clip: Color::Red,
                beat_active: p.primary,
                beat_idle: p.muted,
                status_warn: Color::Yellow,
            },
            None => Self {
                header: Color::Gray,
                label: Color::Gray,
                dim: Color::DarkGray,
                track,
                value: Color::White,
                stems: [Color::White, Color::Yellow, Color::Cyan, Color::Gray],
                hot: Color::Yellow,
                clip: Color::Red,
                beat_active: Color::Yellow,
                beat_idle: Color::DarkGray,
                status_warn: Color::Yellow,
            },
        }
    }
}

/// Render the Visuals settings meter visualization into `area`.
///
/// The caller guarantees `area` only consumes rows left over beneath the
/// Visuals option list, so this widget never hides an option row.
pub(super) fn render_visual_meters(
    frame: &mut ratatui::Frame,
    area: Rect,
    meters: &VisualMetersSnapshot,
    palette: Option<ArtPalette>,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let colors = MeterPalette::from_palette(palette);
    let lines = build_meter_lines(meters, area.width, area.height, &colors);
    if lines.is_empty() {
        return;
    }

    frame.render_widget(Paragraph::new(lines), area);
}

fn build_meter_lines(
    meters: &VisualMetersSnapshot,
    width: u16,
    height: u16,
    colors: &MeterPalette,
) -> Vec<Line<'static>> {
    if meters.reactive_mode == ReactiveMode::Off {
        return dormant_lines(
            "meters · off",
            "choose stems for raw stem bars, or enhanced for mix beat",
            colors.dim,
            width,
            height,
            colors,
        );
    }

    if meters.is_paused {
        return dormant_lines(
            "meters · paused",
            "resume playback for live stem levels and mix beat",
            colors.status_warn,
            width,
            height,
            colors,
        );
    }

    match meters.reactive_mode {
        ReactiveMode::Off => Vec::new(),
        ReactiveMode::Bands => dormant_lines(
            "meters · inactive in bands mode",
            "stems need stems mode · mix beat needs enhanced or stems",
            colors.dim,
            width,
            height,
            colors,
        ),
        ReactiveMode::Enhanced => enhanced_lines(meters, width, height, colors),
        ReactiveMode::Stems => match meters.stem_rms {
            Some(rms) => live_stems_lines(rms, meters.beat_meter, width, height, colors),
            None => stems_waiting_lines(meters, width, height, colors),
        },
    }
}

/// Compact 1-to-2-line dormant summary for Off, Paused, and Bands modes.
fn dormant_lines(
    headline: &str,
    detail: &str,
    headline_color: Color,
    width: u16,
    height: u16,
    colors: &MeterPalette,
) -> Vec<Line<'static>> {
    let indent = if width >= 22 { "  " } else { "" };
    let budget = width.saturating_sub(super::text_width(indent));
    let mut lines = Vec::new();
    if height >= 3 {
        lines.push(Line::default());
    }
    lines.push(Line::from(vec![
        Span::raw(indent),
        Span::styled(
            super::truncate_to_width(headline, budget),
            Style::default().fg(headline_color),
        ),
    ]));
    if height >= 2 && lines.len() < usize::from(height) {
        lines.push(Line::from(vec![
            Span::raw(indent),
            Span::styled(
                super::truncate_to_width(detail, budget),
                Style::default().fg(colors.dim),
            ),
        ]));
    }
    lines
}

/// Enhanced mode: no fake stem bars, plus live mix beat detector when fresh.
fn enhanced_lines(
    meters: &VisualMetersSnapshot,
    width: u16,
    height: u16,
    colors: &MeterPalette,
) -> Vec<Line<'static>> {
    let indent = if width >= 22 { "  " } else { "" };
    let budget = width.saturating_sub(super::text_width(indent));

    if height == 1 {
        let summary = format!(
            "stems: off · beat mix {}",
            compact_beat_token(meters.beat_meter)
        );
        return vec![Line::from(vec![
            Span::raw(indent),
            Span::styled(
                super::truncate_to_width(&summary, budget),
                Style::default().fg(colors.dim),
            ),
        ])];
    }

    let mut lines = Vec::new();
    if height >= 5 {
        lines.push(Line::default());
    }
    lines.push(Line::from(vec![
        Span::raw(indent),
        Span::styled(
            super::truncate_to_width("stems · stems mode only", budget),
            Style::default().fg(colors.dim),
        ),
    ]));

    let separate_beat_header = height >= 4 && width >= 22;
    if height >= 6 {
        lines.push(Line::default());
    }
    if separate_beat_header && lines.len() + 2 <= usize::from(height) {
        lines.push(beat_header_line(width, colors));
        lines.push(beat_bar_line(meters.beat_meter, width, false, colors));
    } else if lines.len() < usize::from(height) {
        lines.push(beat_bar_line(meters.beat_meter, width, true, colors));
    }
    lines
}

/// Stems mode while waiting for stem frames or falling back to mix cues.
///
/// Explicitly avoids drawing empty/fake stem bars so unavailable stems can
/// never be misread as `-∞ dB` silence.
fn stems_waiting_lines(
    meters: &VisualMetersSnapshot,
    width: u16,
    height: u16,
    colors: &MeterPalette,
) -> Vec<Line<'static>> {
    let indent = if width >= 22 { "  " } else { "" };
    let budget = width.saturating_sub(super::text_width(indent));
    let (headline, short_tag, accent) = stem_waiting_copy(meters, colors);

    if height == 1 {
        let summary = format!(
            "stems: {short_tag} · beat mix {}",
            compact_beat_token(meters.beat_meter)
        );
        return vec![Line::from(vec![
            Span::raw(indent),
            Span::styled(
                super::truncate_to_width(&summary, budget),
                Style::default().fg(accent),
            ),
        ])];
    }

    let mut lines = Vec::new();
    if height >= 5 {
        lines.push(Line::default());
    }
    lines.push(Line::from(vec![
        Span::raw(indent),
        Span::styled(
            super::truncate_to_width(headline, budget),
            Style::default().fg(accent),
        ),
    ]));

    if height >= 6 {
        lines.push(Line::from(vec![
            Span::raw(indent),
            Span::styled(
                super::truncate_to_width("raw stem bars appear once stem frames arrive", budget),
                Style::default().fg(colors.dim),
            ),
        ]));
    }

    if height >= 7 {
        lines.push(Line::default());
    }

    let separate_beat_header = height >= 4 && width >= 22;
    if separate_beat_header && lines.len() + 2 <= usize::from(height) {
        lines.push(beat_header_line(width, colors));
        lines.push(beat_bar_line(meters.beat_meter, width, false, colors));
    } else if lines.len() < usize::from(height) {
        lines.push(beat_bar_line(meters.beat_meter, width, true, colors));
    }
    lines
}

fn stem_waiting_copy(
    meters: &VisualMetersSnapshot,
    colors: &MeterPalette,
) -> (&'static str, &'static str, Color) {
    let status = meters.reactive_status;
    if status.contains("unavailable") {
        (
            "stems · unavailable (using mix)",
            "unavailable",
            colors.status_warn,
        )
    } else if status.contains("preparing") {
        (
            "stems · preparing model (using mix)",
            "preparing",
            colors.status_warn,
        )
    } else if status.contains("cleanup failed") {
        (
            "stems · model cleanup failed (using mix)",
            "fallback",
            colors.status_warn,
        )
    } else if meters.stem_fallback {
        (
            "stems · fallback to mix (no stem frames)",
            "fallback",
            colors.status_warn,
        )
    } else {
        ("stems · waiting for stem frames", "waiting", colors.dim)
    }
}

/// Live Stems mode with valid per-stem RMS readings (including real `0.0` silence).
fn live_stems_lines(
    rms: [f32; 4],
    beat_meter: Option<f32>,
    width: u16,
    height: u16,
    colors: &MeterPalette,
) -> Vec<Line<'static>> {
    let readings = rms.map(StemReading::from_rms);

    // Short vertical budget (`1..=4` rows): compact numerical summary + mix beat row.
    if height < 5 {
        return compact_live_lines(readings, beat_meter, width, height, colors);
    }

    let show_top_spacer = height >= 7;
    let show_stems_header = height >= 6;
    let show_beat_header = height >= 8 && width >= 22;
    let show_ruler = height >= 9 && stem_bar_geometry(width).is_some_and(|(_, bw)| bw >= 10);
    let show_mid_spacer = height >= 10 && show_beat_header;

    let mut lines = Vec::with_capacity(usize::from(height));
    if show_top_spacer {
        lines.push(Line::default());
    }
    if show_stems_header {
        lines.push(stems_header_line(width, colors));
    }
    for (idx, reading) in readings.into_iter().enumerate() {
        lines.push(stem_bar_line(idx, reading, width, colors));
    }
    if show_ruler {
        if let Some((prefix_width, bar_width)) = stem_bar_geometry(width) {
            lines.push(scale_ruler_line(prefix_width, bar_width, colors.dim));
        }
    }
    if show_mid_spacer {
        lines.push(Line::default());
    }
    if show_beat_header {
        lines.push(beat_header_line(width, colors));
        lines.push(beat_bar_line(beat_meter, width, false, colors));
    } else {
        lines.push(beat_bar_line(beat_meter, width, true, colors));
    }

    lines.truncate(usize::from(height));
    lines
}

fn compact_live_lines(
    readings: [StemReading; 4],
    beat_meter: Option<f32>,
    width: u16,
    height: u16,
    colors: &MeterPalette,
) -> Vec<Line<'static>> {
    let indent = if width >= 22 { "  " } else { "" };
    let budget = width.saturating_sub(super::text_width(indent));

    if height == 1 {
        let stems_text = compact_stems_plain(readings, true);
        let combined = format!("{stems_text} · mix {}", compact_beat_token(beat_meter));
        let any_clip = readings.iter().any(|r| r.clipping);
        let style = if any_clip {
            Style::default()
                .fg(colors.clip)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(colors.label)
        };
        return vec![Line::from(vec![
            Span::raw(indent),
            Span::styled(super::truncate_to_width(&combined, budget), style),
        ])];
    }

    let mut lines = Vec::new();
    if height >= 3 {
        lines.push(Line::default());
    }
    lines.push(compact_stems_line(readings, width, colors));
    if lines.len() < usize::from(height) {
        lines.push(beat_bar_line(beat_meter, width, true, colors));
    }
    lines
}

fn compact_stems_plain(readings: [StemReading; 4], short: bool) -> String {
    let mut parts = Vec::with_capacity(4);
    for (idx, reading) in readings.into_iter().enumerate() {
        parts.push(format!(
            "{}:{}",
            STEM_TAGS_COMPACT[idx],
            reading.format_db_token()
        ));
    }
    if short {
        parts.join(" ")
    } else {
        format!("stems dB  {}", parts.join(" "))
    }
}

fn compact_stems_line(
    readings: [StemReading; 4],
    width: u16,
    colors: &MeterPalette,
) -> Line<'static> {
    let indent = if width >= 22 { "  " } else { "" };
    let budget = width.saturating_sub(super::text_width(indent));

    let full_plain = compact_stems_plain(readings, false);
    let include_prefix = super::text_width(&full_plain) <= budget;
    let chosen_plain = if include_prefix {
        full_plain
    } else {
        compact_stems_plain(readings, true)
    };

    if super::text_width(&chosen_plain) > budget {
        let any_clip = readings.iter().any(|r| r.clipping);
        let style = if any_clip {
            Style::default()
                .fg(colors.clip)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(colors.label)
        };
        return Line::from(vec![
            Span::raw(indent),
            Span::styled(super::truncate_to_width(&chosen_plain, budget), style),
        ]);
    }

    let mut spans = vec![Span::raw(indent)];
    if include_prefix {
        spans.push(Span::styled(
            "stems dB  ",
            Style::default().fg(colors.header),
        ));
    }
    for (idx, reading) in readings.into_iter().enumerate() {
        if idx > 0 {
            spans.push(Span::raw(" "));
        }
        spans.push(Span::styled(
            format!("{}:", STEM_TAGS_COMPACT[idx]),
            Style::default().fg(colors.dim),
        ));
        let val_style = if reading.clipping {
            Style::default()
                .fg(colors.clip)
                .add_modifier(Modifier::BOLD)
        } else if reading.silent {
            Style::default().fg(colors.dim)
        } else {
            Style::default().fg(colors.stems[idx])
        };
        spans.push(Span::styled(reading.format_db_token(), val_style));
    }
    Line::from(spans)
}

fn stems_header_line(width: u16, colors: &MeterPalette) -> Line<'static> {
    let (indent, title, scale) = if width >= 32 {
        ("  ", "stems · raw rms (dBFS)", "-60..0")
    } else if width >= 20 {
        (" ", "stems (dBFS)", "-60..0")
    } else {
        return Line::from(Span::styled(
            super::truncate_to_width("stems dBFS", width),
            Style::default().fg(colors.header),
        ));
    };

    let used = super::text_width(indent) + super::text_width(title) + super::text_width(scale);
    let pad = usize::from(width.saturating_sub(used));
    if width > used {
        Line::from(vec![
            Span::raw(indent),
            Span::styled(title, Style::default().fg(colors.header)),
            Span::raw(" ".repeat(pad)),
            Span::styled(scale, Style::default().fg(colors.dim)),
        ])
    } else {
        let budget = width.saturating_sub(super::text_width(indent));
        Line::from(vec![
            Span::raw(indent),
            Span::styled(
                super::truncate_to_width(title, budget),
                Style::default().fg(colors.header),
            ),
        ])
    }
}

fn beat_header_line(width: u16, colors: &MeterPalette) -> Line<'static> {
    let (indent, text) = if width >= 24 {
        ("  ", "beat detector · mix")
    } else {
        (" ", "beat · mix")
    };
    let budget = width.saturating_sub(super::text_width(indent));
    Line::from(vec![
        Span::raw(indent),
        Span::styled(
            super::truncate_to_width(text, budget),
            Style::default().fg(colors.header),
        ),
    ])
}

/// Returns `(prefix_width, bar_width)` for a horizontal stem bar at `width`,
/// or `None` when `width` is too narrow for a bar track.
fn stem_bar_geometry(width: u16) -> Option<(usize, usize)> {
    if width >= 30 {
        // `"  "` (2) + 6-col label + `" "` (1) = 9 prefix; `" "` (1) + 8-col readout = 9 suffix.
        Some((9, usize::from(width - 18)))
    } else if width >= 20 {
        // `" "` (1) + 3-col label + `" "` (1) = 5 prefix; `" "` (1) + 5-col readout = 6 suffix.
        Some((5, usize::from(width - 11)))
    } else {
        None
    }
}

fn stem_bar_line(
    index: usize,
    reading: StemReading,
    width: u16,
    colors: &MeterPalette,
) -> Line<'static> {
    let Some((_, bar_width)) = stem_bar_geometry(width) else {
        let text = format!(
            "{} {}",
            STEM_LABELS_SHORT[index],
            reading.format_db_narrow().trim()
        );
        let style = if reading.clipping {
            Style::default()
                .fg(colors.clip)
                .add_modifier(Modifier::BOLD)
        } else if reading.silent {
            Style::default().fg(colors.dim)
        } else {
            Style::default().fg(colors.stems[index])
        };
        return Line::from(Span::styled(super::truncate_to_width(&text, width), style));
    };

    let wide = width >= 30;
    let indent = if wide { "  " } else { " " };
    let label = if wide {
        STEM_LABELS_FULL[index]
    } else {
        STEM_LABELS_SHORT[index]
    };
    let readout = if wide {
        reading.format_db_wide()
    } else {
        reading.format_db_narrow()
    };

    let label_style = if reading.silent {
        Style::default().fg(colors.dim)
    } else {
        Style::default().fg(colors.label)
    };
    let readout_style = if reading.clipping {
        Style::default()
            .fg(colors.clip)
            .add_modifier(Modifier::BOLD)
    } else if reading.silent {
        Style::default().fg(colors.dim)
    } else if reading.db > STEM_HOT_DB {
        Style::default().fg(colors.hot)
    } else {
        Style::default().fg(colors.value)
    };

    let mut spans = Vec::with_capacity(8);
    spans.push(Span::raw(indent));
    spans.push(Span::styled(label, label_style));
    spans.push(Span::raw(" "));
    push_stem_bar_spans(
        &mut spans,
        reading,
        bar_width,
        colors.stems[index],
        colors.hot,
        colors.clip,
        colors.track,
    );
    spans.push(Span::raw(" "));
    spans.push(Span::styled(readout, readout_style));
    Line::from(spans)
}

fn push_stem_bar_spans(
    spans: &mut Vec<Span<'static>>,
    reading: StemReading,
    bar_width: usize,
    base_color: Color,
    hot_color: Color,
    clip_color: Color,
    track_color: Color,
) {
    if bar_width == 0 {
        return;
    }

    let hot_ratio = (STEM_HOT_DB - STEM_DB_FLOOR) / (STEM_DB_CEIL - STEM_DB_FLOOR);
    let hot_start = ((bar_width as f32) * hot_ratio)
        .floor()
        .clamp(0.0, bar_width as f32) as usize;

    if reading.clipping {
        let filled_body = bar_width.saturating_sub(1);
        let base_cells = filled_body.min(hot_start);
        let hot_cells = filled_body.saturating_sub(base_cells);
        if base_cells > 0 {
            spans.push(Span::styled(
                "█".repeat(base_cells),
                Style::default().fg(base_color),
            ));
        }
        if hot_cells > 0 {
            spans.push(Span::styled(
                "█".repeat(hot_cells),
                Style::default().fg(hot_color),
            ));
        }
        spans.push(Span::styled(
            "▸",
            Style::default().fg(clip_color).add_modifier(Modifier::BOLD),
        ));
        return;
    }

    let total_eighths =
        ((reading.fill * (bar_width * 8) as f32).round() as usize).min(bar_width * 8);
    let full_cells = total_eighths / 8;
    let partial_eighths = total_eighths % 8;

    let base_full = full_cells.min(hot_start);
    let hot_full = full_cells.saturating_sub(base_full);
    if base_full > 0 {
        spans.push(Span::styled(
            "█".repeat(base_full),
            Style::default().fg(base_color),
        ));
    }
    if hot_full > 0 {
        spans.push(Span::styled(
            "█".repeat(hot_full),
            Style::default().fg(hot_color),
        ));
    }

    let mut used = full_cells;
    if partial_eighths > 0 && used < bar_width {
        let tip_color = if used >= hot_start {
            hot_color
        } else {
            base_color
        };
        spans.push(Span::styled(
            SUB_BLOCKS[partial_eighths].to_string(),
            Style::default().fg(tip_color),
        ));
        used += 1;
    }

    let empty = bar_width.saturating_sub(used);
    if empty > 0 {
        spans.push(Span::styled(
            "·".repeat(empty),
            Style::default().fg(track_color),
        ));
    }
}

/// Fixed dBFS tick ruler aligned directly beneath the stem bar track.
fn scale_ruler_line(prefix_width: usize, bar_width: usize, color: Color) -> Line<'static> {
    let mut cells = vec![' '; bar_width];
    let ticks: &[(f32, &str)] = if bar_width >= 18 {
        &[(-60.0, "-60"), (0.0, "0"), (-30.0, "-30"), (-12.0, "-12")]
    } else if bar_width >= 10 {
        &[(-60.0, "-60"), (0.0, "0"), (-30.0, "-30")]
    } else {
        &[(-60.0, "-60"), (0.0, "0")]
    };

    let span = STEM_DB_CEIL - STEM_DB_FLOOR;
    for &(db, label) in ticks {
        let len = label.len();
        if len > bar_width {
            continue;
        }
        let start = if (db - STEM_DB_FLOOR).abs() < 0.01 {
            0
        } else if (db - STEM_DB_CEIL).abs() < 0.01 {
            bar_width - len
        } else {
            let ratio = ((db - STEM_DB_FLOOR) / span).clamp(0.0, 1.0);
            let center = (ratio * (bar_width.saturating_sub(1)) as f32).round() as usize;
            center.saturating_sub(len / 2).min(bar_width - len)
        };

        let guard_start = start.saturating_sub(1);
        let guard_end = (start + len + 1).min(bar_width);
        if cells[guard_start..guard_end].iter().all(|&c| c == ' ') {
            for (offset, ch) in label.chars().enumerate() {
                cells[start + offset] = ch;
            }
        }
    }

    let ruler: String = cells.into_iter().collect();
    Line::from(vec![
        Span::raw(" ".repeat(prefix_width)),
        Span::styled(ruler, Style::default().fg(color)),
    ])
}

fn beat_bar_line(
    beat_meter: Option<f32>,
    width: u16,
    inline_mix_tag: bool,
    colors: &MeterPalette,
) -> Line<'static> {
    if width < 20 {
        let text = format!("mix {}", compact_beat_token(beat_meter));
        let style = match beat_meter.map(clamp_unit) {
            Some(v) if v >= BEAT_LIT_FLOOR => Style::default().fg(colors.beat_active),
            _ => Style::default().fg(colors.dim),
        };
        return Line::from(Span::styled(super::truncate_to_width(&text, width), style));
    }

    let wide = width >= 30;
    let indent = if wide { "  " } else { " " };
    let label = if wide {
        if inline_mix_tag {
            "beat  "
        } else {
            "pulse "
        }
    } else {
        "mix"
    };
    let track_width = if wide {
        // 2 indent + 6 label + 1 gap + 2 pip + 1 gap + 8 readout = 20 cols.
        usize::from(width - 20)
    } else {
        // 1 indent + 3 label + 1 gap + 2 pip + 1 gap + 4 readout = 12 cols.
        usize::from(width - 12)
    };

    let (pip, pip_style, filled_cells, partial, value_spans) = match beat_meter {
        Some(raw) => {
            let v = clamp_unit(raw);
            let pct = (v * 100.0).round().clamp(0.0, 100.0) as u16;
            let (pip, pip_style) = if v >= BEAT_STRIKE_FLOOR {
                (
                    "◆",
                    Style::default()
                        .fg(colors.beat_active)
                        .add_modifier(Modifier::BOLD),
                )
            } else if v >= BEAT_LIT_FLOOR {
                ("◆", Style::default().fg(colors.beat_active))
            } else {
                ("◇", Style::default().fg(colors.beat_idle))
            };
            let exact = v * track_width as f32;
            let full = (exact.floor() as usize).min(track_width);
            let partial = full < track_width && (exact - full as f32) >= 0.35;

            let num_style = if v >= BEAT_STRIKE_FLOOR {
                Style::default()
                    .fg(colors.value)
                    .add_modifier(Modifier::BOLD)
            } else if v >= BEAT_LIT_FLOOR {
                Style::default().fg(colors.value)
            } else {
                Style::default().fg(colors.dim)
            };

            let value_spans = if wide {
                if inline_mix_tag {
                    vec![
                        Span::styled(format!("{pct:>3}%"), num_style),
                        Span::styled(" mix", Style::default().fg(colors.header)),
                    ]
                } else {
                    vec![Span::styled(format!("{pct:>7}%"), num_style)]
                }
            } else {
                vec![Span::styled(format!("{pct:>3}%"), num_style)]
            };
            (pip, pip_style, full, partial, value_spans)
        }
        None => {
            let dim = Style::default().fg(colors.dim);
            let value_spans = if wide {
                if inline_mix_tag {
                    vec![
                        Span::styled(" -- ", dim),
                        Span::styled(" mix", Style::default().fg(colors.dim)),
                    ]
                } else {
                    vec![Span::styled(" waiting", dim)]
                }
            } else {
                vec![Span::styled("  --", dim)]
            };
            ("·", dim, 0, false, value_spans)
        }
    };

    let label_style = if beat_meter.is_some() {
        Style::default().fg(colors.label)
    } else {
        Style::default().fg(colors.dim)
    };

    let mut spans = Vec::with_capacity(9);
    spans.push(Span::raw(indent));
    spans.push(Span::styled(label, label_style));
    spans.push(Span::raw(" "));
    spans.push(Span::styled(pip, pip_style));
    spans.push(Span::raw(" "));

    if filled_cells > 0 {
        spans.push(Span::styled("▓".repeat(filled_cells), pip_style));
    }
    if partial {
        spans.push(Span::styled("▒", Style::default().fg(colors.beat_active)));
    }
    let empty = track_width.saturating_sub(filled_cells + usize::from(partial));
    if empty > 0 {
        spans.push(Span::styled(
            "─".repeat(empty),
            Style::default().fg(colors.track),
        ));
    }

    spans.push(Span::raw(" "));
    spans.extend(value_spans);
    Line::from(spans)
}

fn compact_beat_token(beat_meter: Option<f32>) -> String {
    match beat_meter {
        Some(raw) => {
            let v = clamp_unit(raw);
            let pct = (v * 100.0).round().clamp(0.0, 100.0) as u16;
            let pip = if v >= BEAT_LIT_FLOOR { '◆' } else { '◇' };
            format!("{pip}{pct}%")
        }
        None => "--".to_string(),
    }
}
