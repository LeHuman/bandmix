use crate::album_art::{hsv_to_rgb as art_hsv_to_rgb, rgb_to_hsv, ArtPalette};
use crate::reactive::{clamp_unit, Cues, DrumTick};
use crate::settings::{GlowPattern, VisualLineMode, GLOW_INTENSITY_MAX, GLOW_INTENSITY_MIN};
use crate::tui::LayoutPlan;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

const ACTIVE_FLOOR: f32 = 0.13;
const MIN_REACTIVE_WIDTH: u16 = 12;
const MIN_REACTIVE_HEIGHT: u16 = 6;
const MIN_SEEK_TRACK_WIDTH: u16 = 8;
const MIN_DRUM_TICK_TRACK_WIDTH: u16 = 2;

/// Normalized mix-derived visual channels for Bands, Enhanced, and Stems fallback.
///
/// Every field is computed directly from the current snapshot cues with no
/// internal animation clock, so paused, silent, and repeated frames stay exact.
#[derive(Debug, Clone, Copy, Default)]
struct MixSignals {
    bass: f32,
    harmony: f32,
    strike: f32,
    pitch_class: Option<u8>,
}

impl MixSignals {
    fn from_cues(cues: Cues) -> Self {
        let low = clamp_unit(cues.bands[0]);
        let mid = clamp_unit(cues.bands[1]);
        let high = clamp_unit(cues.bands[2]);
        let bass = clamp_unit(cues.bass).max(low);
        let harmony = clamp_unit(cues.harmony).max(mid * 0.72);
        let beat = clamp_unit(cues.beat);
        let strike = clamp_unit(cues.onset).max(beat * 0.88).max(high * 0.82);
        Self {
            bass,
            harmony,
            strike,
            pitch_class: cues.pitch_class.map(|pc| pc.min(11)),
        }
    }

    fn is_active(self) -> bool {
        self.bass.max(self.harmony).max(self.strike) >= ACTIVE_FLOOR
    }
}

/// Isolated model-derived 4-stem channels in drums, bass, vocals, other order.
///
/// Never reads mix-derived fields so silent or single-stem passages cannot leak
/// full-mix energy into unrelated surfaces.
#[derive(Debug, Clone, Copy, Default)]
struct StemSignals {
    drums: f32,
    bass: f32,
    vocals: f32,
    other: f32,
    drum_tick: Option<DrumTick>,
}

impl StemSignals {
    fn from_cues(stems: [f32; 4], drum_tick: Option<DrumTick>) -> Self {
        Self {
            drums: clamp_unit(stems[0]),
            bass: clamp_unit(stems[1]),
            vocals: clamp_unit(stems[2]),
            other: clamp_unit(stems[3]),
            drum_tick,
        }
    }

    fn is_active(self) -> bool {
        self.drums.max(self.bass).max(self.vocals).max(self.other) >= ACTIVE_FLOOR
    }
}

#[derive(Debug, Clone, Copy)]
enum ReactiveSignal {
    Mix(MixSignals),
    Stems(StemSignals),
}

impl ReactiveSignal {
    fn from_cues(cues: Cues) -> Self {
        match cues.stems {
            Some(stems) => Self::Stems(StemSignals::from_cues(stems, cues.drum_tick)),
            None => Self::Mix(MixSignals::from_cues(cues)),
        }
    }

    fn is_active(self) -> bool {
        match self {
            Self::Mix(mix) => mix.is_active(),
            Self::Stems(stems) => stems.is_active(),
        }
    }

    fn has_drum_tick(self) -> bool {
        matches!(self, Self::Stems(stems) if stems.drum_tick.is_some())
    }

    fn pitch_class(self) -> Option<u8> {
        match self {
            Self::Mix(mix) => mix.pitch_class,
            Self::Stems(_) => None,
        }
    }
}

/// Palette-anchored color voices separating bass, harmony/vocals, other, and sharp strikes.
#[derive(Debug, Clone, Copy)]
struct ReactiveColors {
    rest_rule: Color,
    muted: Color,
    bass_low: Color,
    bass_peak: Color,
    harmony_left: Color,
    harmony_right: Color,
    vocal_low: Color,
    vocal_peak: Color,
    other_low: Color,
    other_peak: Color,
    strike_mid: Color,
    strike_peak: Color,
    drum_tick: Color,
}

impl ReactiveColors {
    fn from_palette(palette: Option<ArtPalette>, pitch_class: Option<u8>) -> Self {
        let rest_rule = palette.map_or(Color::DarkGray, |p| p.muted);
        let (muted, primary, secondary, bright) = palette.map_or(
            (
                Color::Rgb(90, 90, 90),
                Color::Rgb(178, 178, 178),
                Color::Rgb(138, 138, 138),
                Color::Rgb(240, 240, 240),
            ),
            |p| (p.muted, p.primary, p.secondary, p.bright),
        );

        let bass_low = blend_color(muted, primary, 0.56);
        let bass_peak = blend_color(primary, bright, 0.26);

        let (harmony_left, harmony_right) =
            harmony_pair(secondary, muted, palette.is_some(), pitch_class);

        let vocal_low = blend_color(muted, secondary, 0.52);
        let vocal_peak = blend_color(secondary, bright, 0.34);

        let (other_low, other_peak) = other_pair(primary, secondary, muted, palette.is_some());

        let strike_mid = blend_color(primary, bright, 0.72);
        let strike_peak = blend_color(bright, Color::Rgb(246, 246, 246), 0.36);
        let drum_tick = blend_color(muted, primary, 0.62);

        Self {
            rest_rule,
            muted,
            bass_low,
            bass_peak,
            harmony_left,
            harmony_right,
            vocal_low,
            vocal_peak,
            other_low,
            other_peak,
            strike_mid,
            strike_peak,
            drum_tick,
        }
    }
}

/// Exact bounded chrome surfaces that reactive visuals are permitted to paint.
///
/// Reactivity lives only in structure the player already draws: the header
/// divider, the seek track, and (beside a sidebar cover) the gutter column
/// between cover and text. The outer terminal padding, the header, the queue,
/// artwork, metrics, logs, help, and the seek duration label are never
/// overwritten.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct ReactiveRegions {
    pub sidebar_spine: Option<Rect>,
    pub divider: Option<Rect>,
    pub seek_track: Option<Rect>,
}

impl ReactiveRegions {
    pub(super) fn plan(
        area: Rect,
        layout: &LayoutPlan,
        divider_y: Option<u16>,
        seek_track_width: u16,
    ) -> Self {
        if !frame_allows_reactive(area, layout) {
            return Self::default();
        }

        let sidebar_spine = layout.art_area.and_then(|art| {
            (layout.text_area.x > art.right() && art.height >= 2)
                .then(|| Rect::new(art.right(), art.y, 1, art.height))
        });

        let divider = divider_y.and_then(|y| {
            (y >= layout.text_area.y
                && y < layout.text_area.bottom()
                && layout.text_area.width >= MIN_REACTIVE_WIDTH)
                .then(|| Rect::new(layout.text_area.x, y, layout.text_area.width, 1))
        });

        let seek_track = (seek_track_width >= MIN_DRUM_TICK_TRACK_WIDTH
            && layout.seek.height == 1
            && seek_track_width <= layout.seek.width)
            .then(|| Rect::new(layout.seek.x, layout.seek.y, seek_track_width, 1));

        Self {
            sidebar_spine,
            divider,
            seek_track,
        }
    }

    #[cfg(test)]
    pub(super) fn contains(&self, x: u16, y: u16) -> bool {
        let pos = ratatui::layout::Position::new(x, y);
        [self.sidebar_spine, self.divider, self.seek_track]
            .into_iter()
            .flatten()
            .any(|rect| rect.contains(pos))
    }
}

/// Gate cues by frame geometry so compact, narrow, and single-line frames stay static.
pub(super) fn effective_cues(area: Rect, layout: &LayoutPlan, cues: Cues) -> Cues {
    if frame_allows_reactive(area, layout) {
        cues
    } else {
        Cues::default()
    }
}

fn frame_allows_reactive(area: Rect, layout: &LayoutPlan) -> bool {
    !layout.single_line && area.width >= MIN_REACTIVE_WIDTH && area.height >= MIN_REACTIVE_HEIGHT
}

/// Build the reactive horizontal divider separating header metadata from the queue.
pub(super) fn divider_line(
    width: u16,
    palette: Option<ArtPalette>,
    cues: Cues,
    mode: VisualLineMode,
) -> Line<'static> {
    let signal = ReactiveSignal::from_cues(cues);
    let colors = ReactiveColors::from_palette(palette, signal.pitch_class());
    if mode == VisualLineMode::Off
        || width < MIN_REACTIVE_WIDTH
        || !(signal.is_active() || signal.has_drum_tick())
    {
        return Line::from(Span::styled("─".repeat(width as usize), colors.rest_rule));
    }

    match signal {
        ReactiveSignal::Mix(mix) => mix_divider_line(width, mix, colors, mode),
        ReactiveSignal::Stems(stems) => stems_divider_line(width, stems, colors, mode),
    }
}

fn mix_divider_line(
    width: u16,
    signals: MixSignals,
    colors: ReactiveColors,
    mode: VisualLineMode,
) -> Line<'static> {
    let bass_max = (u32::from(width) * 2 / 5).clamp(3, 28) as u16;
    let bass_reach = (signals.bass * f32::from(bass_max)).round() as u16;
    let harm_reach = (signals.harmony * (f32::from(width) * 0.48)).round() as u16;
    let tick_dist = if width < 32 {
        0
    } else {
        (width / 4).clamp(4, 20)
    };
    let pitch_tilt = pitch_wing_tilt(signals.pitch_class);
    let bass_end = if signals.bass > 0.20 { bass_reach } else { 0 };
    let harm_end = if signals.harmony > 0.16 {
        harm_reach + 1
    } else {
        0
    };
    let rest = RuleRest {
        lane_end: bass_end.max(harm_end),
        lane_color: if harm_end > bass_end {
            colors.harmony_right
        } else {
            colors.bass_peak
        },
        pulse: if signals.strike > 0.38 {
            signals.strike
        } else {
            0.0
        },
    };

    let spans: Vec<Span<'static>> = (0..width)
        .map(|x| {
            let d = rule_dist(x, width, mode);
            let is_left = x < width / 2;
            let (glyph, color) = if d == tick_dist && signals.strike > 0.38 {
                (
                    if signals.strike > 0.68 { "╋" } else { "┼" },
                    blend_color(colors.strike_mid, colors.strike_peak, signals.strike),
                )
            } else if d < bass_reach && signals.bass > 0.20 {
                let falloff = 1.0 - (f32::from(d) / f32::from(bass_reach.max(1)));
                (
                    "━",
                    blend_color(
                        colors.bass_low,
                        colors.bass_peak,
                        (0.38 + signals.bass * 0.46 + falloff * 0.16).min(1.0),
                    ),
                )
            } else if d <= harm_reach && signals.harmony > 0.16 {
                let wing_color = if is_left {
                    colors.harmony_left
                } else {
                    colors.harmony_right
                };
                let tilt = if is_left {
                    1.0 + pitch_tilt
                } else {
                    1.0 - pitch_tilt
                };
                let falloff = 1.0 - (f32::from(d) / (f32::from(harm_reach.max(1)) + 0.5));
                let glyph = if signals.harmony > 0.54 && d <= (harm_reach * 2) / 3 {
                    "═"
                } else {
                    "─"
                };
                (
                    glyph,
                    blend_color(
                        colors.muted,
                        wing_color,
                        (0.34 + signals.harmony * 0.58 * tilt * (0.55 + 0.45 * falloff)).min(0.95),
                    ),
                )
            } else {
                ("─", rest.color(d, colors))
            };
            Span::styled(glyph, color)
        })
        .collect();
    Line::from(spans)
}

/// Concentric stem lanes grow along `rule_dist` (inward from the edges in
/// `Sides` mode, or outward from the center in `Center` mode): a heavy bass
/// core, a dashed `other` band next, and double-line vocal wings beyond,
/// with drums striking symmetric beacons at fixed quarter points.
fn stems_divider_line(
    width: u16,
    stems: StemSignals,
    colors: ReactiveColors,
    mode: VisualLineMode,
) -> Line<'static> {
    let half = width / 2;
    let bass_max = (u32::from(width) * 18 / 100).clamp(3, 16) as u16;
    let other_max = (u32::from(width) * 20 / 100).clamp(3, 16) as u16;
    let bass_len = if stems.bass > 0.20 {
        (stems.bass * f32::from(bass_max)).round() as u16
    } else {
        0
    };
    let other_len = if stems.other > 0.18 {
        (stems.other * f32::from(other_max)).round() as u16
    } else {
        0
    };
    let other_end = bass_len + other_len;
    let vocal_inner = other_end.max((width / 16).clamp(1, 4));
    let vocal_len = if stems.vocals > 0.16 {
        (stems.vocals * f32::from(half.saturating_sub(vocal_inner))).round() as u16
    } else {
        0
    };
    let vocal_end = vocal_inner + vocal_len;
    let rest = RuleRest {
        lane_end: if vocal_len > 0 { vocal_end } else { other_end },
        lane_color: if vocal_len > 0 {
            colors.vocal_peak
        } else if other_len > 0 {
            colors.other_peak
        } else {
            colors.bass_peak
        },
        pulse: if stems.drums > 0.34 { stems.drums } else { 0.0 },
    };
    let tick_dist = if width < 32 {
        0
    } else {
        (width / 4).clamp(4, 20)
    };

    let spans: Vec<Span<'static>> = (0..width)
        .map(|x| {
            let d = rule_dist(x, width, mode);
            let (glyph, color) = if d == tick_dist && stems.drums > 0.34 {
                (
                    if stems.drums > 0.68 { "╋" } else { "┼" },
                    blend_color(colors.strike_mid, colors.strike_peak, stems.drums),
                )
            } else if d == tick_dist && stems.drum_tick.is_some() {
                drum_tick_divider_cell(stems.drum_tick.unwrap(), colors)
            } else if d < bass_len {
                let falloff = 1.0 - (f32::from(d) / f32::from(bass_len.max(1)));
                (
                    "━",
                    blend_color(
                        colors.bass_low,
                        colors.bass_peak,
                        (0.38 + stems.bass * 0.46 + falloff * 0.16).min(1.0),
                    ),
                )
            } else if d < other_end {
                let falloff = 1.0 - (f32::from(d - bass_len) / f32::from(other_len.max(1)));
                let glyph = if stems.other > 0.52 && falloff > 0.30 {
                    "╍"
                } else {
                    "╌"
                };
                (
                    glyph,
                    blend_color(
                        colors.other_low,
                        colors.other_peak,
                        (0.38 + stems.other * 0.48 + falloff * 0.14).min(1.0),
                    ),
                )
            } else if d >= vocal_inner && d < vocal_end {
                let falloff =
                    1.0 - (f32::from(d - vocal_inner) / (f32::from(vocal_len.max(1)) + 0.5));
                let glyph = if stems.vocals > 0.48 && falloff > 0.28 {
                    "═"
                } else {
                    "─"
                };
                (
                    glyph,
                    blend_color(
                        colors.vocal_low,
                        colors.vocal_peak,
                        (0.34 + stems.vocals * 0.56 * (0.55 + 0.45 * falloff)).min(0.96),
                    ),
                )
            } else if d >= other_end && d < vocal_inner && other_end > 0 {
                // The short gap between the core lanes and the vocal wings.
                ("─", rest.color(vocal_end.max(d), colors))
            } else {
                ("─", rest.color(d, colors))
            };
            Span::styled(glyph, color)
        })
        .collect();
    Line::from(spans)
}

/// Resting cells of an active divider: a soft halo fading out past the last
/// lit lane, plus a whole-rule pulse on a sharp hit.
struct RuleRest {
    /// Coordinate along `rule_dist` where the innermost/outermost lit lane ends; 0 when none.
    lane_end: u16,
    lane_color: Color,
    /// Strike strength above its threshold, else 0.
    pulse: f32,
}

impl RuleRest {
    const HALO_CELLS: u16 = 6;

    fn color(&self, d: u16, colors: ReactiveColors) -> Color {
        let mut color = colors.rest_rule;
        if self.lane_end > 0 && d >= self.lane_end && d < self.lane_end + Self::HALO_CELLS {
            let falloff = 1.0 - f32::from(d - self.lane_end) / f32::from(Self::HALO_CELLS);
            color = blend_color(color, self.lane_color, 0.58 * falloff * falloff);
        }
        if self.pulse > 0.0 {
            color = blend_color(color, colors.strike_mid, self.pulse * 0.42);
        }
        color
    }
}

/// Filled cells just behind the playhead that carry a sharp hit's trail.
const SEEK_COMET_CELLS: usize = 4;

fn comet_color(
    base: Color,
    i: usize,
    filled_len: usize,
    strike: f32,
    colors: ReactiveColors,
) -> Color {
    let behind = filled_len - i;
    if behind > SEEK_COMET_CELLS {
        return base;
    }
    let falloff = 1.0 - (behind - 1) as f32 / SEEK_COMET_CELLS as f32;
    blend_color(base, colors.strike_peak, strike * 0.80 * falloff)
}

/// Build the seek bar line, preserving exact bar geometry and the gray duration label.
pub(super) fn seek_bar_line(
    filled_len: usize,
    empty_len: usize,
    filled_color: Color,
    empty_color: Color,
    label: &str,
    palette: Option<ArtPalette>,
    cues: Cues,
) -> Line<'static> {
    let track_width = filled_len + 1 + empty_len;
    let signal = ReactiveSignal::from_cues(cues);
    let drum_tick = match signal {
        ReactiveSignal::Stems(_) => cues.drum_tick,
        ReactiveSignal::Mix(_) => None,
    };
    if track_width < MIN_SEEK_TRACK_WIDTH as usize || !signal.is_active() {
        let (playhead_glyph, playhead_color) = if track_width >= MIN_DRUM_TICK_TRACK_WIDTH as usize
        {
            drum_tick.map_or((" ", empty_color), |tick| {
                let colors = ReactiveColors::from_palette(palette, None);
                drum_tick_cell(tick, colors)
            })
        } else {
            (" ", empty_color)
        };
        return Line::from(vec![
            Span::styled("━".repeat(filled_len), Style::default().fg(filled_color)),
            Span::styled(playhead_glyph, Style::default().fg(playhead_color)),
            Span::styled("─".repeat(empty_len), Style::default().fg(empty_color)),
            Span::styled(format!(" {label}"), Style::default().fg(Color::Gray)),
        ]);
    }

    let colors = ReactiveColors::from_palette(palette, signal.pitch_class());
    let mut spans = Vec::with_capacity(track_width + 1);

    match signal {
        ReactiveSignal::Mix(signals) => {
            for i in 0..filled_len {
                let color = if signals.bass > 0.18 {
                    let edge_prox = if filled_len <= 1 {
                        1.0
                    } else {
                        let pos = i as f32 / (filled_len - 1) as f32;
                        pos.max(1.0 - pos * 2.0).clamp(0.0, 1.0)
                    };
                    let bass_surge = (signals.bass * (0.45 + 0.55 * edge_prox)).min(1.0);
                    blend_color(filled_color, colors.bass_peak, bass_surge * 0.72)
                } else {
                    filled_color
                };
                let color = if signals.strike > 0.34 {
                    comet_color(color, i, filled_len, signals.strike, colors)
                } else {
                    color
                };
                spans.push(Span::styled("━", Style::default().fg(color)));
            }

            let (playhead_glyph, playhead_color) = if signals.strike > 0.34 {
                (
                    if signals.strike > 0.68 { "◆" } else { "╋" },
                    blend_color(colors.strike_mid, colors.strike_peak, signals.strike),
                )
            } else if signals.bass > 0.30 && signals.bass >= signals.harmony {
                ("┃", colors.bass_peak)
            } else if signals.harmony > 0.28 {
                ("│", colors.harmony_left)
            } else {
                (" ", empty_color)
            };
            spans.push(Span::styled(
                playhead_glyph,
                Style::default().fg(playhead_color),
            ));

            for i in 0..empty_len {
                let color = if signals.harmony > 0.18 {
                    let prox = if empty_len <= 1 {
                        1.0
                    } else {
                        1.0 - (i as f32 / (empty_len - 1) as f32) * 0.55
                    };
                    blend_color(
                        empty_color,
                        colors.harmony_right,
                        (signals.harmony * 0.68 * prox).min(0.85),
                    )
                } else {
                    empty_color
                };
                spans.push(Span::styled("─", Style::default().fg(color)));
            }
        }
        ReactiveSignal::Stems(stems) => {
            for i in 0..filled_len {
                let color = if stems.bass > 0.18 {
                    let edge_prox = if filled_len <= 1 {
                        1.0
                    } else {
                        let pos = i as f32 / (filled_len - 1) as f32;
                        pos.max(1.0 - pos * 2.0).clamp(0.0, 1.0)
                    };
                    let bass_surge = (stems.bass * (0.48 + 0.52 * edge_prox)).min(1.0);
                    blend_color(filled_color, colors.bass_peak, bass_surge * 0.74)
                } else {
                    filled_color
                };
                let color = if stems.drums > 0.34 {
                    comet_color(color, i, filled_len, stems.drums, colors)
                } else {
                    color
                };
                spans.push(Span::styled("━", Style::default().fg(color)));
            }

            let (playhead_glyph, playhead_color) = if stems.drums > 0.34 {
                (
                    if stems.drums > 0.68 { "◆" } else { "╋" },
                    blend_color(colors.strike_mid, colors.strike_peak, stems.drums),
                )
            } else if let Some(tick) = drum_tick {
                drum_tick_cell(tick, colors)
            } else {
                (" ", empty_color)
            };
            spans.push(Span::styled(
                playhead_glyph,
                Style::default().fg(playhead_color),
            ));

            for i in 0..empty_len {
                let color = if stems.other > 0.18 {
                    let prox = if empty_len <= 1 {
                        1.0
                    } else {
                        1.0 - (i as f32 / (empty_len - 1) as f32) * 0.50
                    };
                    blend_color(
                        empty_color,
                        colors.other_peak,
                        (stems.other * 0.78 * prox).min(0.90),
                    )
                } else {
                    empty_color
                };
                spans.push(Span::styled("─", Style::default().fg(color)));
            }
        }
    }

    spans.push(Span::styled(
        format!(" {label}"),
        Style::default().fg(Color::Gray),
    ));
    Line::from(spans)
}

/// Paint the sidebar gutter spine, the only reactive surface outside text rows.
///
/// The spine is the 1-column gutter the layout already reserves between a
/// sidebar cover and the text. It uses thin box-drawing strokes only, joins
/// the header divider at its row, and only modifies `symbol` and `fg`, leaving
/// `bg` untouched so dark terminals stay clean and artwork never flashes.
pub(super) fn render_frame_chrome(
    frame: &mut ratatui::Frame,
    layout: &LayoutPlan,
    divider_y: Option<u16>,
    palette: Option<ArtPalette>,
    cues: Cues,
) {
    let signal = ReactiveSignal::from_cues(cues);
    if !(signal.is_active() || signal.has_drum_tick()) {
        return;
    }

    let area = frame.area();
    let regions = ReactiveRegions::plan(area, layout, divider_y, 0);
    let Some(spine) = regions.sidebar_spine else {
        return;
    };
    let colors = ReactiveColors::from_palette(palette, signal.pitch_class());
    let buf = frame.buffer_mut();

    match signal {
        ReactiveSignal::Mix(signals) => {
            paint_mix_sidebar_spine(buf, spine, divider_y, signals, colors);
        }
        ReactiveSignal::Stems(stems) => {
            paint_stems_sidebar_spine(buf, spine, divider_y, stems, colors);
        }
    }
}

fn paint_mix_sidebar_spine(
    buf: &mut Buffer,
    spine: Rect,
    divider_y: Option<u16>,
    signals: MixSignals,
    colors: ReactiveColors,
) {
    let h = spine.height;
    if h < 2 {
        return;
    }

    let x = spine.x;
    let mid_y = h / 2;
    let spark_y = divider_y
        .filter(|&y| y >= spine.y && y < spine.bottom())
        .unwrap_or(spine.y + mid_y);
    let bass_reach = (signals.bass * (f32::from(h) * 0.42)).round() as u16;
    let harm_reach = (signals.harmony * (f32::from(h) * 0.30)).round() as u16;

    for rel_y in 0..h {
        let y = spine.y + rel_y;
        let dist_bottom = (h - 1) - rel_y;

        let cell_style = if y == spark_y && signals.strike > 0.34 {
            let glyph = if signals.strike > 0.68 { "┣" } else { "├" };
            Some((
                glyph,
                blend_color(colors.strike_mid, colors.strike_peak, signals.strike),
            ))
        } else if signals.bass > 0.20 && dist_bottom < bass_reach {
            Some((
                "┃",
                blend_color(
                    colors.bass_low,
                    colors.bass_peak,
                    (0.40 + signals.bass * 0.55).min(1.0),
                ),
            ))
        } else if signals.harmony > 0.18 && rel_y.abs_diff(mid_y) <= harm_reach {
            Some((
                "│",
                blend_color(
                    colors.muted,
                    colors.harmony_left,
                    (0.36 + signals.harmony * 0.56).min(0.92),
                ),
            ))
        } else {
            None
        };

        if let Some((glyph, fg)) = cell_style {
            set_cell_fg(buf, x, y, glyph, fg);
        }
    }
}

fn paint_stems_sidebar_spine(
    buf: &mut Buffer,
    spine: Rect,
    divider_y: Option<u16>,
    stems: StemSignals,
    colors: ReactiveColors,
) {
    let h = spine.height;
    if h < 2 {
        return;
    }

    let x = spine.x;
    let mid_y = h / 2;
    let spark_y = divider_y
        .filter(|&y| y >= spine.y && y < spine.bottom())
        .unwrap_or(spine.y + mid_y);
    let bass_reach = (stems.bass * (f32::from(h) * 0.42)).round() as u16;
    let vocal_center = (h / 3).max(1);
    let vocal_reach = (stems.vocals * (f32::from(h) * 0.24)).round() as u16;
    let other_reach = (stems.other * (f32::from(h) * 0.22)).round() as u16;

    for rel_y in 0..h {
        let y = spine.y + rel_y;
        let dist_bottom = (h - 1) - rel_y;

        let cell_style = if y == spark_y && stems.drums > 0.34 {
            let glyph = if stems.drums > 0.68 { "┣" } else { "├" };
            Some((
                glyph,
                blend_color(colors.strike_mid, colors.strike_peak, stems.drums),
            ))
        } else if y == spark_y && stems.drum_tick.is_some() {
            Some(("├", colors.drum_tick))
        } else if stems.bass > 0.20 && dist_bottom < bass_reach {
            Some((
                "┃",
                blend_color(
                    colors.bass_low,
                    colors.bass_peak,
                    (0.40 + stems.bass * 0.55).min(1.0),
                ),
            ))
        } else if stems.vocals > 0.17 && rel_y.abs_diff(vocal_center) <= vocal_reach {
            let falloff = 1.0
                - (f32::from(rel_y.abs_diff(vocal_center)) / (f32::from(vocal_reach.max(1)) + 0.5));
            Some((
                "│",
                blend_color(
                    colors.vocal_low,
                    colors.vocal_peak,
                    (0.36 + stems.vocals * 0.58 * (0.5 + 0.5 * falloff)).min(0.95),
                ),
            ))
        } else if stems.other > 0.18 && rel_y < other_reach {
            let falloff = 1.0 - f32::from(rel_y) / f32::from(other_reach.max(1));
            Some((
                "╎",
                blend_color(
                    colors.other_low,
                    colors.other_peak,
                    (0.40 + stems.other * 0.52 * falloff).min(0.95),
                ),
            ))
        } else {
            None
        };

        if let Some((glyph, fg)) = cell_style {
            set_cell_fg(buf, x, y, glyph, fg);
        }
    }
}

/// Highest luma a blurred-surround cell may reach, so peaks glow but never
/// approach white.
pub(super) const GLOW_LUMA_CAP: f32 = 150.0;
/// Highest luma a cell under text may be lifted to, so white and palette text
/// keep clear contrast. Cells that were already brighter are left as they are.
pub(super) const TEXT_LUMA_CAP: f32 = 62.0;
/// Share of the effect cells under or beside text receive.
const TEXT_EFFECT_SCALE: f32 = 0.30;
/// Combined voice energy above which further voices add only 40% as much.
const GLOW_KNEE: f32 = 1.0;
/// Per-channel ceiling for any modulated cell.
const GLOW_CHANNEL_CAP: f32 = 236.0;

/// Per-frame stem voices for the blurred album background, in one shape for
/// both mix and stem cues.
#[derive(Debug, Clone, Copy)]
struct GlowVoices {
    bass: f32,
    vocals: f32,
    other: f32,
    drums: f32,
    tick: Option<DrumTick>,
}

impl GlowVoices {
    fn from_signal(signal: ReactiveSignal, cues: Cues) -> Self {
        match signal {
            ReactiveSignal::Mix(mix) => Self {
                bass: mix.bass,
                vocals: mix.harmony,
                other: clamp_unit(cues.bands[2]) * 0.85,
                drums: clamp_unit(cues.onset).max(clamp_unit(cues.beat) * 0.88),
                tick: None,
            },
            ReactiveSignal::Stems(stems) => Self {
                bass: stems.bass,
                vocals: stems.vocals,
                other: stems.other,
                drums: stems.drums,
                tick: stems.drum_tick,
            },
        }
    }
}

/// RGB tints, as floats, for each background voice.
#[derive(Debug, Clone, Copy)]
struct GlowTints {
    bass: [f32; 3],
    vocals: [f32; 3],
    other: [f32; 3],
    drums: [f32; 3],
    tick: [f32; 3],
}

impl GlowTints {
    fn new(signal: ReactiveSignal, colors: ReactiveColors) -> Self {
        let vocal = match signal {
            ReactiveSignal::Mix(_) => colors.harmony_left,
            ReactiveSignal::Stems(_) => colors.vocal_peak,
        };
        Self {
            // Bass leans warm whatever the cover, so the low bloom reads as heat.
            bass: rgb_f32(blend_color(
                colors.bass_peak,
                Color::Rgb(255, 136, 56),
                0.38,
            )),
            vocals: rgb_f32(vocal),
            other: rgb_f32(colors.other_peak),
            drums: rgb_f32(colors.strike_mid),
            tick: rgb_f32(colors.drum_tick),
        }
    }
}

/// Make the blurred album background react to the music.
///
/// Runs after every player layer is drawn and before the settings overlay, so
/// it can see which cells now hold text. It modulates the halfblock colors the
/// background image already wrote, in place: no image is re-encoded and the
/// cost is a few float operations per cell.
///
/// * The sharp cover (`cover`, relative to `bg_area`) is never touched.
/// * Bass blooms warm from the bottom edge and wraps the cover in a halo.
/// * Vocals (or harmony) lift color through a band across the middle.
/// * Other (or high band) tints the top and sparkles across the surround.
/// * Drums (or onsets) send a ring outward from the cover as the hit decays,
///   with a soft whole-surround pulse; the muted drum tick lifts one side.
///
/// Cells under or beside text get a fraction of the effect and a low
/// brightness ceiling. `Color::Reset` cells are skipped, so a frame without a
/// background image is never changed.
pub(super) fn render_background_glow(
    buf: &mut Buffer,
    bg_area: Rect,
    cover: Option<Rect>,
    palette: Option<ArtPalette>,
    cues: Cues,
    pattern: GlowPattern,
    intensity_pct: u8,
) {
    if pattern == GlowPattern::Off {
        return;
    }
    let signal = ReactiveSignal::from_cues(cues);
    if !(signal.is_active() || signal.has_drum_tick()) {
        return;
    }
    let area = bg_area.intersection(buf.area);
    if area.width < 2 || area.height < 2 {
        return;
    }
    let intensity = f32::from(intensity_pct.clamp(GLOW_INTENSITY_MIN, GLOW_INTENSITY_MAX)) / 100.0;
    let voices = GlowVoices::from_signal(signal, cues);
    let tints = GlowTints::new(
        signal,
        ReactiveColors::from_palette(palette, signal.pitch_class()),
    );

    // Absolute cover rectangle, or a point at the center when the image has
    // no sharp cover, so distances still radiate from the middle.
    let cover = cover
        .map(|c| Rect::new(area.x + c.x, area.y + c.y, c.width, c.height))
        .map(|c| c.intersection(area))
        .filter(|c| !c.is_empty());
    let (cx0, cy0, cx1, cy1) = cover.map_or_else(
        || {
            let cx = f32::from(area.x) + f32::from(area.width) / 2.0;
            let cy = f32::from(area.y) + f32::from(area.height) / 2.0;
            (cx, cy, cx, cy)
        },
        |c| {
            (
                f32::from(c.x),
                f32::from(c.y),
                f32::from(c.right() - 1),
                f32::from(c.bottom() - 1),
            )
        },
    );
    // Farthest surround distance, with rows counted double for the 1:2 cell.
    let max_dx = (cx0 - f32::from(area.x)).max(f32::from(area.right() - 1) - cx1);
    let max_dy = (cy0 - f32::from(area.y)).max(f32::from(area.bottom() - 1) - cy1) * 2.0;
    let max_dist = max_dx.hypot(max_dy).max(1.0);

    let span_x = f32::from(area.width - 1);
    let span_y = f32::from(area.height - 1);
    // Ring travels outward as the drum envelope decays from a hit.
    let ring_radius = 0.08 + (1.0 - voices.drums) * 0.92;
    let bass_reach = 0.30 + voices.bass * 0.62;
    let vocal_sigma = 0.10 + voices.vocals * 0.20;

    for y in area.y..area.bottom() {
        let v = f32::from(y - area.y) / span_y;
        for x in area.x..area.right() {
            if cover.is_some_and(|c| c.contains(ratatui::layout::Position::new(x, y))) {
                continue;
            }
            let Some(cell) = buf.cell((x, y)) else {
                continue;
            };
            let Color::Rgb(br, bg_g, bb) = cell.bg else {
                continue;
            };
            let is_image = is_image_symbol(cell.symbol());
            let near_text = !is_image
                || (x > area.x && is_text_cell(buf, x - 1, y))
                || (x + 1 < area.right() && is_text_cell(buf, x + 1, y));
            let u = f32::from(x - area.x) / span_x;

            let fx = f32::from(x);
            let fy = f32::from(y);
            let dx = (cx0 - fx).max(fx - cx1).max(0.0);
            let dy = (cy0 - fy).max(fy - cy1).max(0.0) * 2.0;
            let dist = (dx.hypot(dy) / max_dist).min(1.0);
            let halo = (1.0 - dist).powi(3);

            let mut gain = 0.0;
            let mut tint = [0.0f32; 3];
            let mut sat = 0.0;
            let mut add = |color: [f32; 3], amount: f32| {
                for (t, c) in tint.iter_mut().zip(color) {
                    *t += c * amount;
                }
            };

            if voices.bass > 0.12 {
                let rise = ((v - (1.0 - bass_reach)) / bass_reach).clamp(0.0, 1.0);
                let w = (rise.powf(1.5) + halo * 0.45) * voices.bass;
                gain += w * 1.05;
                add(tints.bass, w * 0.42);
            }
            if voices.vocals > 0.12 {
                let band = (-((v - 0.5) / vocal_sigma).powi(2)).exp();
                let w = band * voices.vocals * (0.55 + 0.45 * (1.0 - dist).powf(1.5));
                gain += w * 0.40;
                sat += w * 0.95;
                add(tints.vocals, w * 0.36);
            }
            if voices.other > 0.12 {
                let top = (1.0 - v).powf(1.8) * voices.other;
                let sparkle = if matches!(pattern, GlowPattern::Sparkle | GlowPattern::Waves) {
                    ((voices.other * 0.42 - cell_hash(x, y)) / 0.07).clamp(0.0, 1.0)
                        * voices.other
                        * (1.0 - v * 0.55)
                } else {
                    0.0
                };
                gain += top * 0.30 + sparkle * 0.55;
                add(tints.other, top * 0.30 + sparkle * 0.34);
            }
            if voices.drums > 0.20 {
                let ring = (-((dist - ring_radius) / 0.10).powi(2)).exp() * voices.drums;
                let pulse = voices.drums * 0.16;
                gain += ring * 0.95 + pulse;
                add(tints.drums, ring * 0.30);
            }
            if let Some(tick) = voices.tick {
                let edge = match tick {
                    DrumTick::Up => 1.0 - u,
                    DrumTick::Down => u,
                };
                let w = edge.powi(3) * 0.55;
                gain += w * 0.40;
                add(tints.tick, w * 0.14);
            }

            let pattern_scale = match pattern {
                GlowPattern::Grain => {
                    let grain = ((0.62 - cell_hash(x, y)) / 0.34).clamp(0.0, 1.0);
                    0.52 + 0.90 * grain
                }
                GlowPattern::Waves => {
                    let wave = (0.5 + 0.5 * ((dist - ring_radius) * 28.0).cos()).powi(2);
                    0.55 + 0.85 * wave
                }
                GlowPattern::Sparkle | GlowPattern::Smooth | GlowPattern::Off => 1.0,
            };
            if pattern_scale != 1.0 {
                gain *= pattern_scale;
                sat *= pattern_scale;
                for t in &mut tint {
                    *t *= pattern_scale;
                }
            }

            // Soft knee: one strong voice reads in full, but every stem at
            // once compresses instead of washing the art out.
            let energy = (gain + luma(tint) / 96.0) * intensity;
            let knee = if energy > GLOW_KNEE {
                (GLOW_KNEE + (energy - GLOW_KNEE) * 0.4) / energy
            } else {
                1.0
            };
            let scale = knee * intensity * if near_text { TEXT_EFFECT_SCALE } else { 1.0 };
            let luma_cap = if near_text {
                TEXT_LUMA_CAP
            } else {
                GLOW_LUMA_CAP
            };
            let modulate = |r: u8, g: u8, b: u8| {
                glow_color(
                    [r, g, b],
                    gain * scale,
                    tint.map(|t| t * scale),
                    sat * scale,
                    luma_cap,
                )
            };

            let new_bg = modulate(br, bg_g, bb);
            let half_block = matches!(cell.symbol(), "▀" | "▄");
            let new_fg = match (half_block, cell.fg) {
                (true, Color::Rgb(r, g, b)) => Some(modulate(r, g, b)),
                _ => None,
            };
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.bg = new_bg;
                if let Some(fg) = new_fg {
                    cell.fg = fg;
                }
            }
        }
    }
}

fn glow_color(base: [u8; 3], gain: f32, tint: [f32; 3], sat: f32, luma_cap: f32) -> Color {
    let base_f = base.map(f32::from);
    let mut out = [0.0f32; 3];
    for i in 0..3 {
        out[i] = base_f[i] * (1.0 + gain) + tint[i];
    }
    if sat > 0.0 {
        let l = luma(out);
        for c in &mut out {
            *c = l + (*c - l) * (1.0 + sat);
        }
    }
    for c in &mut out {
        *c = c.clamp(0.0, GLOW_CHANNEL_CAP);
    }
    // Never brighten past the cap, but never darken a cell already above it.
    let ceiling = luma_cap.max(luma(base_f));
    let l = luma(out);
    if l > ceiling && l > 0.0 {
        let k = ceiling / l;
        for c in &mut out {
            *c *= k;
        }
    }
    Color::Rgb(
        out[0].round() as u8,
        out[1].round() as u8,
        out[2].round() as u8,
    )
}

fn luma(c: [f32; 3]) -> f32 {
    0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]
}

fn rgb_f32(color: Color) -> [f32; 3] {
    match color {
        Color::Rgb(r, g, b) => [f32::from(r), f32::from(g), f32::from(b)],
        _ => [160.0, 160.0, 160.0],
    }
}

/// Glyphs the halfblock encoder writes. Anything else in the background was
/// drawn over it by a text layer.
fn is_image_symbol(symbol: &str) -> bool {
    matches!(symbol, "▀" | "▄" | " ")
}

fn is_text_cell(buf: &Buffer, x: u16, y: u16) -> bool {
    buf.cell((x, y))
        .is_some_and(|cell| !is_image_symbol(cell.symbol()))
}

/// Stable per-cell value in `[0, 1)` that decides where sparkles appear.
fn cell_hash(x: u16, y: u16) -> f32 {
    let mut h = u32::from(x).wrapping_mul(0x9E37_79B1) ^ u32::from(y).wrapping_mul(0x85EB_CA77);
    h ^= h >> 15;
    h = h.wrapping_mul(0x2C1B_3C6D);
    h ^= h >> 12;
    (h & 0xFFFF) as f32 / 65536.0
}

fn drum_tick_cell(tick: DrumTick, colors: ReactiveColors) -> (&'static str, Color) {
    let glyph = match tick {
        DrumTick::Up => "╹",
        DrumTick::Down => "╻",
    };
    (glyph, colors.drum_tick)
}

fn drum_tick_divider_cell(tick: DrumTick, colors: ReactiveColors) -> (&'static str, Color) {
    let glyph = match tick {
        DrumTick::Up => "┴",
        DrumTick::Down => "┬",
    };
    (glyph, colors.drum_tick)
}

fn set_cell_fg(buf: &mut Buffer, x: u16, y: u16, glyph: &str, fg: Color) {
    if let Some(cell) = buf.cell_mut((x, y)) {
        cell.set_symbol(glyph);
        cell.set_fg(fg);
    }
}

fn harmony_pair(
    secondary: Color,
    muted: Color,
    has_palette: bool,
    pitch_class: Option<u8>,
) -> (Color, Color) {
    if !has_palette {
        return (secondary, blend_color(secondary, muted, 0.14));
    }
    let Some(pc) = pitch_class else {
        return (secondary, blend_color(secondary, muted, 0.12));
    };
    let Color::Rgb(r, g, b) = secondary else {
        return (secondary, secondary);
    };
    let (h, s, v) = rgb_to_hsv(r, g, b);
    if s < 0.08 {
        return (secondary, blend_color(secondary, muted, 0.14));
    }
    // Bounded +/-33 degree hue drift around the artwork's secondary hue.
    let shift = (f32::from(pc.min(11)) - 5.5) * 6.0;
    let left = hsv_color((h + shift).rem_euclid(360.0), s, v);
    let right = hsv_color((h + shift * 0.45).rem_euclid(360.0), s, v);
    (left, right)
}

fn other_pair(primary: Color, secondary: Color, muted: Color, has_palette: bool) -> (Color, Color) {
    if !has_palette {
        return (
            blend_color(muted, secondary, 0.42),
            blend_color(secondary, primary, 0.36),
        );
    }
    let (Color::Rgb(pr, pg, pb), Color::Rgb(sr, sg, sb)) = (primary, secondary) else {
        return (muted, secondary);
    };
    let (hp, sp, _) = rgb_to_hsv(pr, pg, pb);
    let (hs, ss, vs) = rgb_to_hsv(sr, sg, sb);
    if sp < 0.08 && ss < 0.08 {
        return (
            blend_color(muted, secondary, 0.42),
            blend_color(secondary, primary, 0.36),
        );
    }
    // Place `other` on the opposite side of `primary` from `secondary` so all
    // four stems stay visually distinct while remaining inside the art palette.
    let delta = (hs - hp + 540.0).rem_euclid(360.0) - 180.0;
    let dir = if delta >= 0.0 { 1.0 } else { -1.0 };
    let other_hue = (hp - dir * 46.0).rem_euclid(360.0);
    let other_base = hsv_color(other_hue, ss.max(sp * 0.85), vs.max(0.55));
    (
        blend_color(muted, other_base, 0.54),
        blend_color(other_base, Color::Rgb(240, 240, 240), 0.18),
    )
}

fn rule_dist(pos: u16, len: u16, mode: VisualLineMode) -> u16 {
    match mode {
        VisualLineMode::Sides => pos.min(len.saturating_sub(1).saturating_sub(pos)),
        VisualLineMode::Center | VisualLineMode::Off => sym_dist(pos, len),
    }
}

fn sym_dist(pos: u16, len: u16) -> u16 {
    let half = len / 2;
    if len.is_multiple_of(2) {
        if pos < half {
            (half - 1) - pos
        } else {
            pos - half
        }
    } else {
        pos.abs_diff(half)
    }
}

fn pitch_wing_tilt(pitch_class: Option<u8>) -> f32 {
    pitch_class.map_or(0.0, |pc| (f32::from(pc.min(11)) - 5.5) / 28.0)
}

fn blend_color(from: Color, to: Color, amount: f32) -> Color {
    match (from, to) {
        (Color::Rgb(r, g, b), Color::Rgb(tr, tg, tb)) => {
            let t = clamp_unit(amount);
            let mix =
                |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * t).round() as u8;
            Color::Rgb(mix(r, tr), mix(g, tg), mix(b, tb))
        }
        (from, _) => from,
    }
}

fn hsv_color(h: f32, s: f32, v: f32) -> Color {
    let (r, g, b) = art_hsv_to_rgb(h, s, v);
    Color::Rgb(r, g, b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::ArtworkMode;
    use crate::tui::LogVisibilityMode;
    use ratatui::backend::TestBackend;
    use ratatui::style::Modifier;
    use ratatui::Terminal;

    fn render_line(line: &Line<'_>, width: u16) -> Buffer {
        let area = Rect::new(0, 0, width, 1);
        let mut buf = Buffer::empty(area);
        buf.set_line(0, 0, line, width);
        buf
    }

    fn rgb_luminance(color: Color) -> f32 {
        match color {
            Color::Rgb(r, g, b) => {
                0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b)
            }
            other => panic!("expected RGB color, got {other:?}"),
        }
    }

    #[test]
    fn stems_drum_tick_marker_only_paints_muted_percussion_slots() {
        let palette_val = ArtPalette::from_base_color(Color::Rgb(86, 174, 232));
        let palette = Some(palette_val);
        let filled_color = palette_val.bright;
        let empty_color = palette_val.primary;
        let label = "1:00 / 3:00";
        let filled_len = 10;
        let empty_len = 12;
        let total_width = (filled_len + 1 + empty_len + 1 + label.len()) as u16;

        let rest_cues = Cues {
            stems: Some([0.0; 4]),
            ..Default::default()
        };
        let marker_only = Cues {
            bands: [0.95, 0.95, 0.95],
            onset: 0.95,
            beat: 0.95,
            bass: 0.95,
            harmony: 0.95,
            pitch_class: Some(5),
            stems: Some([0.0; 4]),
            drum_tick: Some(DrumTick::Up),
            ..Default::default()
        };

        let rest_line = seek_bar_line(
            filled_len,
            empty_len,
            filled_color,
            empty_color,
            label,
            palette,
            rest_cues,
        );
        let tick_line = seek_bar_line(
            filled_len,
            empty_len,
            filled_color,
            empty_color,
            label,
            palette,
            marker_only,
        );

        assert_eq!(tick_line.width(), rest_line.width());
        assert_eq!(tick_line.width(), usize::from(total_width));

        let rest_buf = render_line(&rest_line, total_width);
        let tick_buf = render_line(&tick_line, total_width);

        let changed: Vec<u16> = (0..total_width)
            .filter(|&x| rest_buf[(x, 0)] != tick_buf[(x, 0)])
            .collect();
        assert_eq!(changed, vec![filled_len as u16]);

        let cell = &tick_buf[(filled_len as u16, 0)];
        let colors = ReactiveColors::from_palette(palette, None);
        assert_eq!(cell.symbol(), "╹");
        assert_eq!(cell.fg, colors.drum_tick);
        assert_eq!(cell.bg, Color::Reset);
        assert_eq!(cell.modifier, Modifier::empty());
        assert!(rgb_luminance(colors.drum_tick) > 40.0);
        assert!(rgb_luminance(colors.drum_tick) < rgb_luminance(colors.strike_mid));

        // Duration label remains untouched and gray.
        let label_start = (filled_len + 1 + empty_len) as u16;
        let rendered_label: String = (label_start..total_width)
            .map(|x| tick_buf[(x, 0)].symbol())
            .collect();
        assert_eq!(rendered_label, format!(" {label}"));
        for x in label_start..total_width {
            assert_eq!(tick_buf[(x, 0)].fg, Color::Gray);
        }

        // Divider renders muted symmetric drum notches without expanding other/vocal bars.
        let rest_div = render_line(
            &divider_line(40, palette, rest_cues, VisualLineMode::Sides),
            40,
        );
        let tick_div = render_line(
            &divider_line(40, palette, marker_only, VisualLineMode::Sides),
            40,
        );
        let div_changed: Vec<u16> = (0..40)
            .filter(|&x| rest_div[(x, 0)] != tick_div[(x, 0)])
            .collect();
        assert_eq!(div_changed, vec![10, 29]);
        for x in div_changed {
            assert_eq!(tick_div[(x, 0)].symbol(), "┴");
            assert_eq!(tick_div[(x, 0)].fg, colors.drum_tick);
        }

        // Frame chrome never paints the outer padding or Immersive art; beside a
        // sidebar cover the gutter spine gets exactly one muted junction tick.
        for artwork_mode in [ArtworkMode::Immersive, ArtworkMode::SideBar] {
            let area = Rect::new(0, 0, 80, 24);
            let (layout, _) = LayoutPlan::new(area, LogVisibilityMode::Manual, false, artwork_mode);
            let divider_row = layout.text_area.y + 2;
            let divider_y = Some(divider_row);
            let regions = ReactiveRegions::plan(area, &layout, divider_y, 0);
            let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
            let baseline = terminal.backend().buffer().clone();
            terminal
                .draw(|frame| {
                    render_frame_chrome(frame, &layout, divider_y, palette, marker_only);
                })
                .unwrap();
            let buf = terminal.backend().buffer();
            let changed: Vec<(u16, u16)> = (0..area.height)
                .flat_map(|y| (0..area.width).map(move |x| (x, y)))
                .filter(|&(x, y)| buf[(x, y)] != baseline[(x, y)])
                .collect();
            match regions.sidebar_spine {
                Some(spine) => {
                    assert_eq!(changed, vec![(spine.x, divider_row)]);
                    let cell = &buf[(spine.x, divider_row)];
                    assert_eq!(cell.symbol(), "├");
                    assert_eq!(cell.fg, colors.drum_tick);
                }
                None => assert!(changed.is_empty()),
            }
        }
    }

    #[test]
    fn stems_drum_tick_uses_opposite_glyphs_with_equal_muted_foreground() {
        let palettes = [
            None,
            Some(ArtPalette::from_base_color(Color::Rgb(220, 128, 72))),
        ];
        let stem_states = [[0.0; 4], [0.0, 0.85, 0.60, 0.75]];

        for palette in palettes {
            let filled_color = palette.map_or(Color::Green, |p| p.bright);
            let empty_color = palette.map_or(Color::Green, |p| p.primary);
            let colors = ReactiveColors::from_palette(palette, None);
            let mut seen_fg = None;

            for stems in stem_states {
                let up_line = seek_bar_line(
                    6,
                    8,
                    filled_color,
                    empty_color,
                    "0:45 / 2:30",
                    palette,
                    Cues {
                        stems: Some(stems),
                        drum_tick: Some(DrumTick::Up),
                        ..Default::default()
                    },
                );
                let down_line = seek_bar_line(
                    6,
                    8,
                    filled_color,
                    empty_color,
                    "0:45 / 2:30",
                    palette,
                    Cues {
                        stems: Some(stems),
                        drum_tick: Some(DrumTick::Down),
                        ..Default::default()
                    },
                );

                assert_eq!(up_line.width(), down_line.width());
                let width = up_line.width() as u16;
                let up_buf = render_line(&up_line, width);
                let down_buf = render_line(&down_line, width);

                let up_cell = &up_buf[(6, 0)];
                let down_cell = &down_buf[(6, 0)];
                assert_eq!(up_cell.symbol(), "╹");
                assert_eq!(down_cell.symbol(), "╻");
                assert_ne!(up_cell.symbol(), down_cell.symbol());
                assert_eq!(up_cell.fg, down_cell.fg);
                assert_eq!(up_cell.fg, colors.drum_tick);
                assert_eq!(up_cell.bg, Color::Reset);
                assert_eq!(down_cell.bg, Color::Reset);
                assert_eq!(up_cell.modifier, Modifier::empty());
                assert_eq!(down_cell.modifier, Modifier::empty());

                if let Some(prev_fg) = seen_fg {
                    assert_eq!(prev_fg, up_cell.fg);
                } else {
                    seen_fg = Some(up_cell.fg);
                }
            }

            assert!(rgb_luminance(colors.drum_tick) > 40.0);
            assert!(rgb_luminance(colors.drum_tick) < rgb_luminance(colors.strike_mid));
        }
    }

    #[test]
    fn stems_drum_tick_renders_on_narrow_seek_bar_without_changing_geometry() {
        let palette_val = ArtPalette::from_base_color(Color::Rgb(110, 200, 140));
        let palette = Some(palette_val);
        let filled_color = palette_val.bright;
        let empty_color = palette_val.primary;
        let label = "1:00 / 3:00";

        for (filled_len, empty_len) in [(2usize, 2usize), (0, 1)] {
            let rest = seek_bar_line(
                filled_len,
                empty_len,
                filled_color,
                empty_color,
                label,
                palette,
                Cues {
                    stems: Some([0.0; 4]),
                    ..Default::default()
                },
            );
            let tick = seek_bar_line(
                filled_len,
                empty_len,
                filled_color,
                empty_color,
                label,
                palette,
                Cues {
                    stems: Some([0.0, 0.90, 0.0, 0.90]),
                    drum_tick: Some(DrumTick::Down),
                    ..Default::default()
                },
            );
            assert_eq!(tick.width(), rest.width());
            let width = tick.width() as u16;
            let rest_buf = render_line(&rest, width);
            let tick_buf = render_line(&tick, width);
            let changed: Vec<u16> = (0..width)
                .filter(|&x| rest_buf[(x, 0)] != tick_buf[(x, 0)])
                .collect();
            assert_eq!(changed, vec![filled_len as u16]);
            assert_eq!(tick_buf[(filled_len as u16, 0)].symbol(), "╻");
        }

        // Zero-bar track (width 1) stays blank so no stray tick appears next to the label.
        let zero_rest = seek_bar_line(
            0,
            0,
            filled_color,
            empty_color,
            label,
            palette,
            Cues {
                stems: Some([0.0; 4]),
                ..Default::default()
            },
        );
        let zero_tick = seek_bar_line(
            0,
            0,
            filled_color,
            empty_color,
            label,
            palette,
            Cues {
                stems: Some([0.0; 4]),
                drum_tick: Some(DrumTick::Up),
                ..Default::default()
            },
        );
        assert_eq!(zero_tick, zero_rest);

        // ReactiveRegions covers narrow seek tracks >= 2 and excludes < 2.
        let area = Rect::new(0, 0, 20, 10);
        let (layout, _) =
            LayoutPlan::new(area, LogVisibilityMode::Manual, false, ArtworkMode::Hidden);
        let narrow_regions = ReactiveRegions::plan(area, &layout, None, 5);
        assert_eq!(
            narrow_regions.seek_track,
            Some(Rect::new(layout.seek.x, layout.seek.y, 5, 1))
        );
        let zero_regions = ReactiveRegions::plan(area, &layout, None, 1);
        assert_eq!(zero_regions.seek_track, None);
    }

    #[test]
    fn mix_mode_ignores_drum_tick() {
        let palette_val = ArtPalette::from_base_color(Color::Rgb(196, 98, 168));
        let palette = Some(palette_val);
        let filled_color = palette_val.bright;
        let empty_color = palette_val.primary;
        let label = "1:00 / 3:00";

        let cases = [
            (8usize, 8usize, Cues::default()),
            (
                8,
                8,
                Cues {
                    bands: [0.80, 0.40, 0.10],
                    bass: 0.85,
                    harmony: 0.35,
                    ..Default::default()
                },
            ),
            (2, 2, Cues::default()),
        ];

        for (filled_len, empty_len, base) in cases {
            let expected = seek_bar_line(
                filled_len,
                empty_len,
                filled_color,
                empty_color,
                label,
                palette,
                base,
            );
            for tick in [DrumTick::Up, DrumTick::Down] {
                let actual = seek_bar_line(
                    filled_len,
                    empty_len,
                    filled_color,
                    empty_color,
                    label,
                    palette,
                    Cues {
                        drum_tick: Some(tick),
                        ..base
                    },
                );
                assert_eq!(actual, expected);
            }
        }
    }

    #[test]
    fn stems_bright_drum_flash_takes_precedence_over_drum_tick() {
        let palette_val = ArtPalette::from_base_color(Color::Rgb(88, 182, 240));
        let palette = Some(palette_val);
        let filled_color = palette_val.bright;
        let empty_color = palette_val.primary;
        let label = "1:00 / 3:00";
        let filled_len = 8;
        let empty_len = 10;

        for (drums, expected_glyph, tick) in
            [(0.50, "╋", DrumTick::Up), (0.85, "◆", DrumTick::Down)]
        {
            let flash_only = seek_bar_line(
                filled_len,
                empty_len,
                filled_color,
                empty_color,
                label,
                palette,
                Cues {
                    stems: Some([drums, 0.0, 0.0, 0.0]),
                    ..Default::default()
                },
            );
            let flash_with_tick = seek_bar_line(
                filled_len,
                empty_len,
                filled_color,
                empty_color,
                label,
                palette,
                Cues {
                    stems: Some([drums, 0.0, 0.0, 0.0]),
                    drum_tick: Some(tick),
                    ..Default::default()
                },
            );
            assert_eq!(flash_with_tick, flash_only);

            let width = flash_with_tick.width() as u16;
            let buf = render_line(&flash_with_tick, width);
            assert_eq!(buf[(filled_len as u16, 0)].symbol(), expected_glyph);

            let label_start = (filled_len + 1 + empty_len) as u16;
            let rendered_label: String =
                (label_start..width).map(|x| buf[(x, 0)].symbol()).collect();
            assert_eq!(rendered_label, format!(" {label}"));
            for x in label_start..width {
                assert_eq!(buf[(x, 0)].fg, Color::Gray);
            }
        }

        // At or below the 0.34 bright threshold, the muted drum tick renders instead.
        let sub_threshold = seek_bar_line(
            filled_len,
            empty_len,
            filled_color,
            empty_color,
            label,
            palette,
            Cues {
                stems: Some([0.34, 0.0, 0.0, 0.0]),
                drum_tick: Some(DrumTick::Up),
                ..Default::default()
            },
        );
        let buf = render_line(&sub_threshold, sub_threshold.width() as u16);
        assert_eq!(buf[(filled_len as u16, 0)].symbol(), "╹");
    }

    #[test]
    fn shared_hsv_helpers_round_trip_and_hue_shift() {
        for (r, g, b) in [
            (255, 48, 24),
            (36, 200, 140),
            (64, 96, 240),
            (120, 120, 120),
        ] {
            let (h, s, v) = rgb_to_hsv(r, g, b);
            assert_eq!(hsv_color(h, s, v), Color::Rgb(r, g, b));
        }
        assert_eq!(hsv_color(360.0, 1.0, 1.0), Color::Rgb(255, 0, 0));
        assert_eq!(hsv_color(-120.0, 1.0, 1.0), Color::Rgb(0, 0, 255));
    }
}
