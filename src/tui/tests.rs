use super::*;
use ratatui::backend::TestBackend;
use ratatui::Terminal;

/// Render a frame the way [`run`] does and hand back the raw buffer, so
/// tests can assert on cell colors as well as text.
///
/// `accent` stands in for the album-art derived accent, which cannot be
/// produced in a test without network and image decoding. It is expanded
/// into a full palette exactly the way the real draw path does.
fn render_to_buffer(
    app: &TuiApp,
    snap: &crate::discovery::NavigationSnapshot,
    width: u16,
    height: u16,
    accent: Option<Color>,
) -> ratatui::buffer::Buffer {
    render_to_buffer_with_metrics(app, snap, width, height, accent, None)
}

/// Expand a stand-in accent into the palette the renderer expects.
fn test_palette(accent: Option<Color>) -> Option<ArtPalette> {
    accent.map(ArtPalette::from_base_color)
}

/// A `TuiApp` on in-memory default settings.
///
/// `SettingsHandler::fallback` touches no user config directory and only
/// writes if it is flushed, which these tests never do, so each test starts
/// from documented defaults and leaves nothing behind.
fn test_app() -> TuiApp {
    TuiApp::new(crate::settings::SettingsHandler::fallback())
}

/// As [`render_to_buffer`], but optionally also draws the metrics line the
/// way `run` does, so overlap can be asserted against real cells.
fn render_to_buffer_with_metrics(
    app: &TuiApp,
    snap: &crate::discovery::NavigationSnapshot,
    width: u16,
    height: u16,
    accent: Option<Color>,
    metrics: Option<&crate::discovery::DiscoveryMetrics>,
) -> ratatui::buffer::Buffer {
    let _phase_guard = TestDiscoveryPhaseGuard::new(crate::discovery::DiscoveryPhase::Ready);
    let palette = test_palette(accent);
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    let (layout, _) = app.layout_plan(Rect::new(0, 0, width, height));
    let logs_enabled = app.logs_enabled;
    let frame_app = app.snapshot();

    terminal
        .draw(|frame| {
            if layout.single_line {
                frame.render_widget(
                    Paragraph::new(compact_player_line(&frame_app, palette, Color::Green))
                        .style(Style::default().fg(Color::White)),
                    layout.content,
                );
            } else {
                let (media_widget, title_width) =
                    media_text(&frame_app, &AlbumArt::new(), &layout, Some(snap), palette);
                frame.render_widget(media_widget, layout.text_area);
                frame.render_widget(
                    seek_bar(&frame_app, layout.seek.width, palette, Color::Green),
                    layout.seek,
                );
                if let Some(metrics) = metrics {
                    render_metrics(frame, &layout, title_width, metrics, palette);
                }
                if let Some(help) = layout.help {
                    frame.render_widget(
                        help_line(logs_enabled, palette, Color::Green, help.width),
                        help,
                    );
                }
            }
        })
        .unwrap();

    terminal.backend().buffer().clone()
}

/// Keep rendering tests independent from discovery tests that mutate the
/// process-wide phase while running in parallel.
struct TestDiscoveryPhaseGuard {
    previous: Option<crate::discovery::DiscoveryPhase>,
}

impl TestDiscoveryPhaseGuard {
    fn new(phase: crate::discovery::DiscoveryPhase) -> Self {
        let previous = TEST_DISCOVERY_PHASE.with(|current| current.borrow_mut().replace(phase));
        Self { previous }
    }
}

impl Drop for TestDiscoveryPhaseGuard {
    fn drop(&mut self) {
        TEST_DISCOVERY_PHASE.with(|current| {
            *current.borrow_mut() = self.previous.take();
        });
    }
}

fn buffer_to_string(buffer: &ratatui::buffer::Buffer) -> String {
    let width = buffer.area().width as usize;
    let mut output = String::new();
    for row in buffer.content().chunks(width) {
        for cell in row {
            output.push_str(cell.symbol());
        }
        output.push('\n');
    }
    output
}

fn render_to_string(
    app: &TuiApp,
    snap: &crate::discovery::NavigationSnapshot,
    width: u16,
    height: u16,
) -> String {
    buffer_to_string(&render_to_buffer(app, snap, width, height, None))
}

/// Row index of the first row containing `needle`.
fn row_index_for_text(buffer: &ratatui::buffer::Buffer, needle: &str) -> Option<u16> {
    let area = *buffer.area();
    for y in 0..area.height {
        let mut row = String::new();
        for x in 0..area.width {
            row.push_str(buffer[(x, y)].symbol());
        }
        if row.contains(needle) {
            return Some(y);
        }
    }
    None
}

/// Foreground color of the first cell on row `y` whose symbol is `symbol`.
fn fg_of_symbol_in_row(buffer: &ratatui::buffer::Buffer, y: u16, symbol: &str) -> Option<Color> {
    let area = *buffer.area();
    (0..area.width)
        .find(|&x| buffer[(x, y)].symbol() == symbol)
        .map(|x| buffer[(x, y)].fg)
}
/// Foreground color of the first cell of `needle` itself.
///
/// The text area is inset from the frame edge, so sampling column 0 would
/// read an unstyled cell rather than the rendered row.
fn row_fg_for_text(buffer: &ratatui::buffer::Buffer, needle: &str) -> Option<Color> {
    let area = *buffer.area();
    for y in 0..area.height {
        let mut row = String::new();
        // Map each column to its byte offset in `row`, so a match can be
        // translated back to an x coordinate even with wide/multibyte cells.
        let mut offsets = Vec::new();
        for x in 0..area.width {
            offsets.push((row.len(), x));
            row.push_str(buffer[(x, y)].symbol());
        }
        if let Some(byte_index) = row.find(needle) {
            let x = offsets
                .iter()
                .rev()
                .find(|(offset, _)| *offset <= byte_index)
                .map(|(_, x)| *x)?;
            return Some(buffer[(x, y)].fg);
        }
    }
    None
}

#[test]
fn test_log_visibility_logic() {
    let mut app = test_app();
    let _snap = crate::discovery::NavigationSnapshot {
        cursor: crate::discovery::NavigationCursor::default(),
        unheard: vec![],
        heard: vec![],
    };

    // Case 1: Auto mode, enabled, height < 16 -> not visible
    app.log_mode = LogVisibilityMode::Auto;
    app.logs_enabled = true;
    let (_, visible_auto_small) = LayoutPlan::new(
        Rect::new(0, 0, 80, 10),
        app.log_mode,
        app.logs_enabled,
        ArtworkMode::Auto,
    );
    assert!(!visible_auto_small);

    // Case 2: Auto mode, enabled, height >= 16 -> visible
    let (_, visible_auto_large) = LayoutPlan::new(
        Rect::new(0, 0, 80, 20),
        app.log_mode,
        app.logs_enabled,
        ArtworkMode::Auto,
    );
    assert!(visible_auto_large);

    // Case 3: Manual mode, enabled, height < 16 -> visible (takeover)
    app.log_mode = LogVisibilityMode::Manual;
    let (_, visible_manual_small) = LayoutPlan::new(
        Rect::new(0, 0, 80, 10),
        app.log_mode,
        app.logs_enabled,
        ArtworkMode::Auto,
    );
    assert!(visible_manual_small);

    // Case 4: Manual mode, disabled, height >= 16 -> not visible
    app.logs_enabled = false;
    let (_, visible_manual_disabled) = LayoutPlan::new(
        Rect::new(0, 0, 80, 20),
        app.log_mode,
        app.logs_enabled,
        ArtworkMode::Auto,
    );
    assert!(!visible_manual_disabled);
}

/// Plan a frame with logs left at their default automatic behavior.
fn plan(width: u16, height: u16) -> LayoutPlan {
    LayoutPlan::new(
        Rect::new(0, 0, width, height),
        LogVisibilityMode::Auto,
        true,
        ArtworkMode::Auto,
    )
    .0
}

/// Plan a frame with the log panel forced off, to isolate the art
/// breakpoints from the rows the log panel takes.
fn plan_no_logs(width: u16, height: u16) -> LayoutPlan {
    LayoutPlan::new(
        Rect::new(0, 0, width, height),
        LogVisibilityMode::Manual,
        false,
        ArtworkMode::Auto,
    )
    .0
}

#[test]
fn tall_and_wide_frames_pop_the_cover_out_to_the_whole_frame() {
    for (width, height) in [(100u16, 30u16), (120, 40), (80, 24), (60, 30)] {
        let layout = plan(width, height);
        assert_eq!(
            layout.mode,
            LayoutMode::Background,
            "{width}x{height} is roomy enough for the immersive cover"
        );
        assert_eq!(
            layout.background_area,
            Some(Rect::new(0, 0, width, height)),
            "{width}x{height}: the immersive cover takes the entire frame"
        );
        assert_eq!(
            layout.art_area, None,
            "{width}x{height}: the sidebar must not double up on the cover"
        );
    }
}

#[test]
fn short_frames_drop_the_cover_while_sidebar_art_is_disabled() {
    // Wide but vertically cramped: a full-frame cover here would sit behind
    // little more than the header. Sidebar art is disabled, so these frames
    // show no art at all and keep the full width for text.
    for (width, height) in [(80u16, 14u16), (100, 16), (200, 20), (60, 10)] {
        let layout = plan(width, height);
        assert_eq!(
            layout.mode,
            LayoutMode::Compact,
            "{width}x{height} is too short for the immersive cover"
        );
        assert!(
            !layout.shows_art(),
            "{width}x{height}: no cover while sidebar art is disabled"
        );
        assert_eq!(
            layout.text_area.width, layout.content.width,
            "{width}x{height}: the text keeps the full content width"
        );
    }
}

#[test]
fn growing_height_moves_the_compact_frame_out_to_the_immersive_cover() {
    // At a fixed, roomy width the only thing changing is vertical space. With
    // the sidebar disabled it must walk compact -> background and never back.
    let width = 90;
    let mut seen = Vec::new();
    for height in 4..=40u16 {
        let mode = plan_no_logs(width, height).mode;
        if seen.last() != Some(&mode) {
            seen.push(mode);
        }
    }
    assert_eq!(
        seen,
        vec![LayoutMode::Compact, LayoutMode::Background],
        "vertical growth should promote the cover exactly once"
    );
}

#[test]
fn a_letterboxed_frame_drops_the_cover_however_wide_it_gets() {
    // Very wide and short. Width alone would have promoted this to the
    // immersive cover, which then crops the art to a thin band.
    for width in [160u16, 200, 300, 400] {
        let layout = plan_no_logs(width, 12);
        assert_eq!(
            layout.mode,
            LayoutMode::Compact,
            "{width}x12 is letterboxed and should show no cover"
        );
        assert!(
            !layout.shows_art(),
            "{width}x12: no cover while sidebar art is disabled"
        );
    }
}

#[test]
fn narrow_frames_drop_the_cover_and_keep_the_text_readable() {
    for (width, height) in [(20u16, 5u16), (40, 12), (49, 20), (50, 8)] {
        let layout = plan(width, height);
        assert_eq!(
            layout.mode,
            LayoutMode::Compact,
            "{width}x{height} has no room to spare for a cover"
        );
        assert!(
            !layout.shows_art(),
            "{width}x{height}: compact frames show no cover image"
        );
        assert_eq!(
            layout.text_area.width, layout.content.width,
            "{width}x{height}: compact text keeps the full content width"
        );
    }
}

#[test]
fn no_frame_gets_a_sidebar_cover_while_it_is_disabled() {
    // The automatic choice never picks the sidebar, so across every frame
    // that used to earn one there must be no art strip, and the text must
    // keep the whole content width rather than a squeezed column.
    for width in 50..=300u16 {
        for height in 6..=20u16 {
            let layout = plan_no_logs(width, height);
            assert_eq!(
                layout.art_area, None,
                "{width}x{height}: sidebar art should be disabled"
            );
            assert_ne!(
                layout.mode,
                LayoutMode::SideBySide,
                "{width}x{height}: the sidebar mode should never be chosen"
            );
            if layout.mode == LayoutMode::Compact {
                assert_eq!(
                    layout.text_area.width, layout.content.width,
                    "{width}x{height}: compact text keeps the full content width"
                );
                assert!(
                    layout.text_area.width >= SIDEBAR_MIN_TEXT_WIDTH,
                    "{width}x{height}: only {} text columns left",
                    layout.text_area.width
                );
            }
        }
    }
}

#[test]
fn opening_the_log_panel_can_hand_an_immersive_frame_back_to_compact() {
    // The log panel eats media rows, so the decision has to be made against
    // the rows the cover actually gets, not the raw frame height.
    let width = 90;
    let height = 20;
    assert_eq!(plan_no_logs(width, height).mode, LayoutMode::Background);

    let with_logs = LayoutPlan::new(
        Rect::new(0, 0, width, height),
        LogVisibilityMode::Manual,
        true,
        ArtworkMode::Auto,
    )
    .0;
    assert!(with_logs.logs.is_some(), "the log panel should be present");
    assert_eq!(
        with_logs.mode,
        LayoutMode::Compact,
        "logs shrink the media rows, so the cover steps down"
    );
    assert!(
        !with_logs.shows_art(),
        "no cover once the frame steps down while the sidebar is disabled"
    );
}

#[test]
fn every_frame_size_produces_a_sane_plan() {
    // No panics, no zero-width text, and the cover never escapes the frame.
    for width in 0..=140u16 {
        for height in 0..=44u16 {
            let frame = Rect::new(0, 0, width, height);
            let layout = plan(width, height);

            if let Some(bg) = layout.background_area {
                assert!(
                    frame.union(bg) == frame,
                    "{width}x{height}: cover escapes the frame"
                );
            }
            if let Some(art) = layout.art_area {
                assert!(
                    frame.union(art) == frame,
                    "{width}x{height}: sidebar escapes the frame"
                );
                assert!(art.width > 0 && art.height > 0);
            }
            if width > 0 && height > 0 && !layout.single_line {
                assert!(
                    layout.text_area.width > 0 && layout.text_area.height > 0,
                    "{width}x{height}: text area collapsed"
                );
            }
        }
    }
}

#[test]
fn test_layout_breakpoints() {
    let app = test_app();
    let snap = crate::discovery::NavigationSnapshot {
        cursor: crate::discovery::NavigationCursor::default(),
        unheard: vec![],
        heard: vec![],
    };

    // Each mode still renders readable text, not just a valid plan.
    for (width, height, expected) in [
        (20u16, 5u16, LayoutMode::Compact),
        (80, 14, LayoutMode::Compact),
        (100, 30, LayoutMode::Background),
    ] {
        assert_eq!(plan(width, height).mode, expected);
        let frame = render_to_string(&app, &snap, width, height);
        assert!(
            frame.contains('▶') || frame.contains('Ⅱ'),
            "{width}x{height}: the now-playing line should still be drawn"
        );
    }
}

#[test]
fn test_grouped_list_rendering() {
    let app = test_app();
    let snap = crate::discovery::NavigationSnapshot {
        cursor: crate::discovery::NavigationCursor::default(),
        unheard: vec![
            crate::discovery::Entry {
                name: "Track 1".into(),
                artist: "Artist A".into(),
                album_name: "Album A".into(),
                album_art_url: None,
                url: "url1".into(),
                ..Default::default()
            },
            crate::discovery::Entry {
                name: "Track 2".into(),
                artist: "Artist A".into(),
                album_name: "Album A".into(),
                album_art_url: None,
                url: "url2".into(),
                ..Default::default()
            },
            crate::discovery::Entry {
                name: "Track 3".into(),
                artist: "Artist B".into(),
                album_name: "Album B".into(),
                album_art_url: None,
                url: "url3".into(),
                ..Default::default()
            },
        ],
        heard: vec![],
    };

    let frame = render_to_string(&app, &snap, 80, 20);
    println!("Grouped List Frame:\n{}", frame);

    assert!(frame.contains("Album A"));
    assert!(frame.contains("Track 1"));
    assert!(frame.contains("╚─"));
    assert!(frame.contains("Track 2"));
    assert!(frame.contains("Album B"));
    assert!(frame.contains("Track 3"));
}

fn visual_entry(name: &str, album: &str) -> Entry {
    Entry {
        name: name.into(),
        artist: "Artist".into(),
        album_name: album.into(),
        album_art_url: None,
        url: format!("url-{name}").into(),
        ..Default::default()
    }
}

#[test]
fn visual_rows_keep_section_shapes_and_separator_policy() {
    let empty = crate::discovery::NavigationSnapshot {
        cursor: crate::discovery::NavigationCursor::default(),
        unheard: vec![],
        heard: vec![],
    };
    assert!(build_visual_rows(&empty).is_empty());

    let heard_only = crate::discovery::NavigationSnapshot {
        cursor: crate::discovery::NavigationCursor::default(),
        unheard: vec![],
        heard: vec![visual_entry("heard", "Album")],
    };
    let heard_rows = build_visual_rows(&heard_only);
    assert_eq!(heard_rows.len(), 2);
    assert!(matches!(heard_rows[0], VisualRow::AlbumHeader(ref album) if album == "Album"));
    assert!(matches!(heard_rows[1], VisualRow::Track { .. }));

    let unheard_only = crate::discovery::NavigationSnapshot {
        cursor: crate::discovery::NavigationCursor::default(),
        unheard: vec![visual_entry("unheard", "Album")],
        heard: vec![],
    };
    let unheard_rows = build_visual_rows(&unheard_only);
    assert_eq!(unheard_rows.len(), 2);
    assert!(matches!(unheard_rows[0], VisualRow::AlbumHeader(ref album) if album == "Album"));
    assert!(matches!(unheard_rows[1], VisualRow::Track { .. }));

    let both = crate::discovery::NavigationSnapshot {
        cursor: crate::discovery::NavigationCursor::default(),
        unheard: vec![visual_entry("unheard", "Album")],
        heard: vec![visual_entry("heard", "Album")],
    };
    let both_rows = build_visual_rows(&both);
    assert_eq!(both_rows.len(), 5);
    assert!(matches!(both_rows[2], VisualRow::Separator));
    assert!(matches!(both_rows[0], VisualRow::AlbumHeader(ref album) if album == "Album"));
    assert!(matches!(both_rows[3], VisualRow::AlbumHeader(ref album) if album == "Album"));
}

#[test]
fn invalid_cursor_selects_first_track_not_album_header() {
    let snapshot = crate::discovery::NavigationSnapshot {
        cursor: crate::discovery::NavigationCursor::default(),
        unheard: vec![visual_entry("first", "Album")],
        heard: vec![],
    };

    let rows = build_visual_rows(&snapshot);
    assert!(matches!(rows[0], VisualRow::AlbumHeader(_)));
    assert!(matches!(
        rows[1],
        VisualRow::Track {
            is_current: true,
            ..
        }
    ));
}

#[test]
fn cursor_selects_the_data_index_in_each_section() {
    let heard = vec![
        visual_entry("heard-0", "Shared Album"),
        visual_entry("heard-1", "Other Album"),
        visual_entry("heard-2", "Other Album"),
    ];
    let unheard = vec![
        visual_entry("unheard-0", "Shared Album"),
        visual_entry("unheard-1", "Shared Album"),
        visual_entry("unheard-2", "Other Album"),
    ];

    for (list, entries) in [
        (crate::discovery::ListKind::Heard, heard),
        (crate::discovery::ListKind::Unheard, unheard),
    ] {
        for (index, entry) in entries.iter().enumerate() {
            let cursor =
                crate::discovery::NavigationCursor::new(list, index, entries.len()).unwrap();
            let snapshot = crate::discovery::NavigationSnapshot {
                cursor,
                heard: if list == crate::discovery::ListKind::Heard {
                    entries.clone()
                } else {
                    vec![visual_entry("heard", "Heard Album")]
                },
                unheard: if list == crate::discovery::ListKind::Unheard {
                    entries.clone()
                } else {
                    vec![visual_entry("unheard", "Unheard Album")]
                },
            };

            let rows = build_visual_rows(&snapshot);
            let selected: Vec<&Entry> = rows
                .iter()
                .filter_map(|row| match row {
                    VisualRow::Track {
                        entry,
                        is_current: true,
                        ..
                    } => Some(entry),
                    _ => None,
                })
                .collect();

            assert_eq!(selected.len(), 1, "exactly one track must be selected");
            assert_eq!(selected[0].name, entry.name);
        }
    }
}

#[test]
fn final_track_markers_reset_at_album_and_section_boundaries() {
    let snapshot = crate::discovery::NavigationSnapshot {
        cursor: crate::discovery::NavigationCursor::default(),
        heard: vec![
            visual_entry("heard-shared-1", "Shared Album"),
            visual_entry("heard-shared-2", "Shared Album"),
            visual_entry("heard-next", "Next Heard Album"),
        ],
        unheard: vec![
            visual_entry("unheard-shared-1", "Shared Album"),
            visual_entry("unheard-shared-2", "Shared Album"),
            visual_entry("unheard-next", "Next Unheard Album"),
        ],
    };

    let rows = build_visual_rows(&snapshot);

    assert!(matches!(rows[1], VisualRow::Track { is_last: false, .. }));
    assert!(matches!(rows[2], VisualRow::Track { is_last: true, .. }));
    assert!(matches!(
        rows[3],
        VisualRow::AlbumHeader(ref album) if album == "Next Heard Album"
    ));
    assert!(matches!(rows[4], VisualRow::Track { is_last: true, .. }));

    assert!(matches!(rows[6], VisualRow::AlbumHeader(ref album) if album == "Shared Album"));
    assert!(matches!(rows[7], VisualRow::Track { is_last: false, .. }));
    assert!(matches!(rows[8], VisualRow::Track { is_last: true, .. }));
    assert!(matches!(
        rows[9],
        VisualRow::AlbumHeader(ref album) if album == "Next Unheard Album"
    ));
    assert!(matches!(rows[10], VisualRow::Track { is_last: true, .. }));
}

#[test]
fn buffer_viewport_keeps_selected_tracks_visible_at_both_clamps() {
    let entries: Vec<Entry> = (0..8)
        .map(|index| visual_entry(&format!("viewport-{index}"), "Viewport Album"))
        .collect();

    let snapshot_for = |index| crate::discovery::NavigationSnapshot {
        cursor: crate::discovery::NavigationCursor::new(
            crate::discovery::ListKind::Unheard,
            index,
            entries.len(),
        )
        .unwrap(),
        unheard: entries.clone(),
        heard: vec![],
    };

    let top = render_to_buffer(&test_app(), &snapshot_for(0), 80, 14, None);
    assert!(row_index_for_text(&top, "viewport-0").is_some());
    assert!(
        row_index_for_text(&top, "viewport-7").is_none(),
        "top-clamped viewport should not include the final track"
    );

    let bottom = render_to_buffer(&test_app(), &snapshot_for(7), 80, 14, None);
    assert!(row_index_for_text(&bottom, "viewport-7").is_some());
    assert!(
        row_index_for_text(&bottom, "viewport-0").is_none(),
        "bottom-clamped viewport should not include the first track"
    );

    let one_line = render_to_buffer(&test_app(), &snapshot_for(7), 80, 8, None);
    assert!(row_index_for_text(&one_line, "viewport-7").is_some());
    assert!(
        row_index_for_text(&one_line, "viewport-6").is_none(),
        "one-line viewport should render the selected track"
    );
}

#[test]
fn viewport_start_centers_and_clamps_without_signed_arithmetic() {
    assert_eq!(
        viewport_start(10, Some(0), 4),
        0,
        "first row clamps to the top"
    );
    assert_eq!(viewport_start(10, Some(5), 4), 3, "middle row is centered");
    assert_eq!(
        viewport_start(10, Some(9), 4),
        6,
        "final row clamps to the bottom"
    );
    assert_eq!(
        viewport_start(4, Some(2), 4),
        0,
        "an exact fit starts at zero"
    );
    assert_eq!(
        viewport_start(3, Some(2), 1),
        2,
        "a narrow viewport shows the cursor"
    );
    assert_eq!(
        viewport_start(3, None, 1),
        0,
        "missing cursor starts at the top"
    );
}

#[test]
fn test_heard_list_renders_in_queue_order() {
    let app = test_app();
    let snap = crate::discovery::NavigationSnapshot {
        cursor: crate::discovery::NavigationCursor::default(),
        unheard: vec![],
        heard: vec![
            crate::discovery::Entry {
                name: "Heard First".into(),
                artist: "Artist".into(),
                album_name: "Heard Album".into(),
                album_art_url: None,
                url: "heard-first".into(),
                ..Default::default()
            },
            crate::discovery::Entry {
                name: "Heard Middle".into(),
                artist: "Artist".into(),
                album_name: "Heard Album".into(),
                album_art_url: None,
                url: "heard-middle".into(),
                ..Default::default()
            },
            crate::discovery::Entry {
                name: "Heard Last".into(),
                artist: "Artist".into(),
                album_name: "Heard Album".into(),
                album_art_url: None,
                url: "heard-last".into(),
                ..Default::default()
            },
        ],
    };

    let frame = render_to_string(&app, &snap, 80, 20);
    let first = frame.find("Heard First").unwrap();
    let middle = frame.find("Heard Middle").unwrap();
    let last = frame.find("Heard Last").unwrap();

    assert!(first < middle);
    assert!(middle < last);
}

#[test]
fn test_tui_seek_starts_with_five_second_steps() {
    let app_state = Arc::new(Mutex::new(test_app()));
    let left_inbox = Arc::new(ControlInbox::new([]));
    let right_inbox = Arc::new(ControlInbox::new([]));

    assert!(!handle_key(KeyCode::Left, &app_state, &left_inbox));
    assert!(matches!(
        left_inbox.pop(),
        Some(crate::InboxEvent::SeekToken {
            request: crate::SeekRequest::By(delta),
            ..
        })
            if delta == -(Duration::from_secs(5).as_nanos() as i128)
    ));

    assert!(!handle_key(KeyCode::Right, &app_state, &right_inbox));
    assert!(matches!(
        right_inbox.pop(),
        Some(crate::InboxEvent::SeekToken {
            request: crate::SeekRequest::By(delta),
            ..
        })
            if delta == Duration::from_secs(5).as_nanos() as i128
    ));
}

fn three_track_snapshot() -> crate::discovery::NavigationSnapshot {
    crate::discovery::NavigationSnapshot {
        cursor: crate::discovery::NavigationCursor::default(),
        unheard: vec![
            crate::discovery::Entry {
                name: "Active Track".into(),
                artist: "Artist A".into(),
                album_name: "Album A".into(),
                album_art_url: None,
                url: "url1".into(),
                ..Default::default()
            },
            crate::discovery::Entry {
                name: "Idle Track".into(),
                artist: "Artist A".into(),
                album_name: "Album A".into(),
                album_art_url: None,
                url: "url2".into(),
                ..Default::default()
            },
        ],
        heard: vec![],
    }
}

#[test]
fn active_row_uses_album_art_accent() {
    // The cursor defaults to the first unheard entry, so "Active Track" is
    // the currently playing row.
    let accent = Color::Rgb(7, 200, 199);
    let buffer = render_to_buffer(&test_app(), &three_track_snapshot(), 80, 20, Some(accent));

    assert_eq!(
        row_fg_for_text(&buffer, "Active Track"),
        Some(accent),
        "active row should use the art accent, not a fixed highlight"
    );
    assert_eq!(
        row_fg_for_text(&buffer, "Idle Track"),
        Some(Color::DarkGray),
        "inactive rows keep the muted color so hierarchy is preserved"
    );
}

#[test]
fn active_row_matches_seek_bar_accent() {
    // The regression was the list drifting from the rest of the chrome, so
    // pin the active row to the same color the seek bar draws. Probe the bar
    // glyph itself: the trailing time label is deliberately Gray.
    let accent = Color::Rgb(7, 200, 199);
    let buffer = render_to_buffer(&test_app(), &three_track_snapshot(), 80, 20, Some(accent));

    let seek_row = row_index_for_text(&buffer, "0:00").expect("seek bar row");
    assert_eq!(
        fg_of_symbol_in_row(&buffer, seek_row, "─"),
        Some(accent),
        "seek bar should carry the accent"
    );
    assert_eq!(
        row_fg_for_text(&buffer, "Active Track"),
        Some(accent),
        "active row and seek bar must share the accent"
    );
}

#[test]
fn active_row_falls_back_when_no_accent_available() {
    // Before art resolves there is no accent, and the active row must still
    // stand out from the muted rows.
    let buffer = render_to_buffer(&test_app(), &three_track_snapshot(), 80, 20, None);

    assert_eq!(
        row_fg_for_text(&buffer, "Active Track"),
        Some(Color::Yellow)
    );
    assert_eq!(
        row_fg_for_text(&buffer, "Idle Track"),
        Some(Color::DarkGray)
    );
}

#[test]
fn track_row_color_prefers_accent_only_for_current_row() {
    let accent = Color::Rgb(10, 20, 30);
    assert_eq!(
        track_row_color(true, test_palette(Some(accent))),
        accent,
        "the active row keeps the exact art accent as its primary"
    );
    assert_eq!(track_row_color(true, None), Color::Yellow);
    assert_eq!(
        track_row_color(false, test_palette(Some(accent))),
        Color::DarkGray
    );
    assert_eq!(track_row_color(false, None), Color::DarkGray);
}

#[test]
fn palette_roles_are_distinct_but_all_art_derived() {
    // The point of the palette is hierarchy: the emphasized title, the
    // structural rule, and the active row must not all be one flat color.
    let palette = ArtPalette::from_base_color(Color::Rgb(7, 200, 199));
    assert_ne!(palette.bright, palette.muted);
    assert_ne!(palette.primary, palette.muted);
    assert_eq!(
        track_row_color(true, Some(palette)),
        palette.primary,
        "active row is the primary member"
    );
    assert_eq!(
        rule_color(Some(palette)),
        palette.muted,
        "structural chrome is the muted member"
    );
    assert_eq!(album_header_color(Some(palette)), palette.muted);
}

#[test]
fn palette_absence_preserves_every_previous_fallback() {
    // No art yet: each element must keep the exact color it used before the
    // palette existed.
    assert_eq!(track_row_color(true, None), Color::Yellow);
    assert_eq!(track_row_color(false, None), Color::DarkGray);
    assert_eq!(rule_color(None), Color::DarkGray);
    assert_eq!(album_header_color(None), Color::DarkGray);
    assert_eq!(logs_title_color(None), Color::Gray);
    assert_eq!(logs_count_color(None), Color::DarkGray);
    assert_eq!(
        help_key("p", None, Color::Green).style.fg,
        Some(Color::Green)
    );
}

#[test]
fn logs_title_follows_the_art_palette_instead_of_hardcoded_cyan() {
    // The logs title was the one element that ignored the art entirely.
    let palette = ArtPalette::from_base_color(Color::Rgb(7, 200, 199));
    assert_eq!(
        logs_title_color(Some(palette)),
        palette.secondary,
        "logs title should take the secondary palette member"
    );
    assert_ne!(
        logs_title_color(Some(palette)),
        Color::Cyan,
        "an art palette must replace the hardcoded cyan"
    );
}

#[test]
fn logs_title_outranks_its_line_counter() {
    // Title and counter should read as a pair with a clear hierarchy.
    let palette = ArtPalette::from_base_color(Color::Rgb(180, 90, 40));
    assert_eq!(logs_count_color(Some(palette)), palette.muted);
    assert_ne!(
        logs_title_color(Some(palette)),
        logs_count_color(Some(palette)),
        "title and counter must not flatten into one color"
    );
}

#[test]
fn log_severity_colors_stay_semantic_under_any_palette() {
    // Art may recolor the panel title, but never the meaning of a log line.
    assert_eq!(
        styled_log_line("ERROR boom").spans[0].style.fg,
        Some(Color::Red)
    );
    assert_eq!(
        styled_log_line("WARN careful").spans[0].style.fg,
        Some(Color::Yellow)
    );
    assert_eq!(
        styled_log_line("INFO fine").spans[0].style.fg,
        Some(Color::Gray)
    );
    assert_eq!(
        styled_log_line("DEBUG noisy").spans[0].style.fg,
        Some(Color::DarkGray)
    );
}

#[test]
fn logs_title_is_rendered_in_the_palette_color() {
    // Prove the color actually reaches the buffer, not just the helper.
    let palette = ArtPalette::from_base_color(Color::Rgb(7, 200, 199));
    let buffer = {
        let backend = TestBackend::new(40, 6);
        let mut terminal = Terminal::new(backend).unwrap();
        let buffer = LogBuffer::new();
        terminal
            .draw(|frame| {
                render_logs(frame, frame.area(), &buffer, Some(palette));
            })
            .unwrap();
        terminal.backend().buffer().clone()
    };
    let title_row = row_index_for_text(&buffer, "logs").expect("logs title row");
    assert_eq!(
        fg_of_symbol_in_row(&buffer, title_row, "l"),
        Some(palette.secondary),
        "the rendered logs title should carry the palette secondary"
    );
}

#[test]
fn logs_title_uses_neutral_color_without_art_palette() {
    let buffer = {
        let backend = TestBackend::new(40, 6);
        let mut terminal = Terminal::new(backend).unwrap();
        let log_buffer = LogBuffer::new();
        terminal
            .draw(|frame| {
                render_logs(frame, frame.area(), &log_buffer, None);
            })
            .unwrap();
        terminal.backend().buffer().clone()
    };
    let title_row = row_index_for_text(&buffer, "logs").expect("logs title row");
    assert_eq!(
        fg_of_symbol_in_row(&buffer, title_row, "l"),
        Some(Color::Gray),
        "no-art logs title should use neutral terminal chrome"
    );
}

#[test]
fn status_text_stays_semantic_regardless_of_art_palette() {
    // Paused/playing is meaning, not decoration, so art must never recolor
    // it. Probe the status suffix drawn next to the title.
    let palette = ArtPalette::from_base_color(Color::Rgb(7, 200, 199));
    let paused = {
        let mut app = test_app();
        app.is_paused = true;
        app.snapshot()
    };
    let line = now_playing_line(&paused, " paused".to_string(), Color::Yellow, Some(palette));
    let status_span = line
        .spans
        .iter()
        .find(|span| span.content.contains("paused"))
        .expect("status span");
    assert_eq!(
        status_span.style.fg,
        Some(Color::Yellow),
        "paused status must stay yellow even with an art palette"
    );
}

#[test]
fn seek_bar_separates_elapsed_from_remaining() {
    // Elapsed and remaining must be visually distinct, and remaining must
    // match the active row so the frame still reads as one palette.
    let palette = ArtPalette::from_base_color(Color::Rgb(7, 200, 199));
    let mut app = test_app();
    app.position = Duration::from_secs(30);
    app.duration = Some(Duration::from_secs(60));
    let bar = seek_bar(&app.snapshot(), 40, Some(palette), Color::Green);
    let rendered = format!("{bar:?}");
    assert!(
        rendered.contains(&format!("{:?}", palette.bright)),
        "elapsed portion should use the bright member"
    );
    assert!(
        rendered.contains(&format!("{:?}", palette.primary)),
        "remaining portion should use the primary member"
    );
}

#[test]
fn update_track_refreshes_metadata_when_audio_url_is_unchanged() {
    let mut app = test_app();
    app.current_track = crate::discovery::Entry {
        name: "old".into(),
        artist: "old artist".into(),
        album_name: "old album".into(),
        album_art_url: Some("old-art".into()),
        url: "audio".into(),
        ..Default::default()
    };
    app.position = Duration::from_secs(12);
    app.duration = Some(Duration::from_secs(30));

    app.update_track(crate::discovery::Entry {
        name: "new".into(),
        artist: "new artist".into(),
        album_name: "new album".into(),
        album_art_url: Some("new-art".into()),
        url: "audio".into(),
        ..Default::default()
    });

    assert_eq!(app.current_track.name.as_ref(), "new");
    assert_eq!(app.current_track.album_art_url.as_deref(), Some("new-art"));
    assert_eq!(app.position, Duration::from_secs(12));
    assert_eq!(app.duration, Some(Duration::from_secs(30)));
}

fn sample_metrics() -> crate::discovery::DiscoveryMetrics {
    crate::discovery::DiscoveryMetrics {
        album_urls: 12,
        album_queue: 3,
        albums_total: 40,
        unheard_count: 7,
        heard_count: 5,
        phase: crate::discovery::DiscoveryPhase::Ready,
    }
}

const FULL_METRICS: &str = "URLs: 12 | Q: 3 | Alb: 40 | Unh: 7 | Hrd: 5 | Phase: ready";

/// The now-playing row of a rendered frame, as a string.
fn now_playing_row(buffer: &ratatui::buffer::Buffer, app: &TuiApp) -> String {
    let (layout, _) = app.layout_plan(*buffer.area());
    let y = layout.text_area.y;
    (0..buffer.area().width)
        .map(|x| buffer[(x, y)].symbol())
        .collect()
}

fn track_snapshot(name: &str) -> crate::discovery::NavigationSnapshot {
    crate::discovery::NavigationSnapshot {
        cursor: crate::discovery::NavigationCursor::default(),
        unheard: vec![crate::discovery::Entry {
            name: name.into(),
            artist: "Artist A".into(),
            album_name: "Album A".into(),
            album_art_url: None,
            url: "url1".into(),
            ..Default::default()
        }],
        heard: vec![],
    }
}

fn app_playing(name: &str) -> TuiApp {
    let mut app = test_app();
    app.is_paused = false;
    app.current_track = crate::discovery::Entry {
        name: name.into(),
        artist: "Artist A".into(),
        album_name: "Album A".into(),
        album_art_url: None,
        url: "url1".into(),
        ..Default::default()
    };
    app
}

#[test]
fn metrics_keep_every_field_when_width_allows() {
    let metrics = sample_metrics();

    assert_eq!(
        metrics_line_text(&metrics, 200).as_deref(),
        Some(FULL_METRICS),
        "a wide frame keeps the original full metrics line"
    );
    assert_eq!(
        metrics_line_text(&metrics, text_width(FULL_METRICS)).as_deref(),
        Some(FULL_METRICS),
        "an exact fit is still a clean fit"
    );
}

#[test]
fn metrics_shed_low_value_fields_and_keep_the_valuable_ones() {
    let metrics = sample_metrics();

    // One column short of the full line squeezes the separators before it
    // gives up any field at all.
    let tight = metrics_line_text(&metrics, text_width(FULL_METRICS) - 1).unwrap();
    assert_eq!(tight, "URLs:12 Q:3 Alb:40 Unh:7 Hrd:5 Phase:ready");

    // Narrower still: Phase goes first, then Hrd, and the four valuable
    // counts stay in their original left-to-right order throughout.
    assert_eq!(
        metrics_line_text(&metrics, 41).as_deref(),
        Some("URLs:12 Q:3 Alb:40 Unh:7 Hrd:5"),
        "Phase is the first field given up"
    );
    assert_eq!(
        metrics_line_text(&metrics, 29).as_deref(),
        Some("URLs:12 Q:3 Alb:40 Unh:7"),
        "Hrd is the second field given up"
    );

    // Unh outranks Hrd, so at a width where the spaced form must lose a
    // field, Unh is kept by compacting instead of dropped.
    assert_eq!(
        metrics_line_text(&metrics, 25).as_deref(),
        Some("URLs:12 Q:3 Alb:40 Unh:7"),
        "compacting to keep Unh beats dropping it to keep full labels"
    );

    // URLs is the last field standing, not Phase as the old suffix-based
    // policy produced.
    assert_eq!(metrics_line_text(&metrics, 8).as_deref(), Some("URLs: 12"));
    assert_eq!(metrics_line_text(&metrics, 7).as_deref(), Some("URLs:12"));
}

#[test]
fn metrics_compact_before_dropping_a_field() {
    // The ladder tries both label forms at each drop level before shedding
    // another field, so no field is ever lost while some form that retains
    // it still fits. This is what keeps URLs/Q/Alb/Unh on screen longest.
    let metrics = sample_metrics();
    let ranked = ["URLs", "Q", "Alb", "Unh", "Hrd", "Phase"];

    for budget in 0..=80u16 {
        let Some(text) = metrics_line_text(&metrics, budget) else {
            continue;
        };
        let kept = ranked.iter().filter(|label| text.contains(*label)).count();
        if kept == ranked.len() {
            continue;
        }
        // One more field than was selected, in its most compact form, must
        // genuinely not fit.
        let fields = metrics_fields(&metrics);
        let one_more: Vec<&MetricsField> = fields.iter().take(kept + 1).collect();
        assert!(
            text_width(&metrics_join(&one_more, true)) > budget,
            "budget {budget} produced {text:?} but could have kept another field"
        );
    }
}

#[test]
fn metrics_never_truncate_to_a_suffix() {
    // The regression: dropping from the left threw away URLs/Q/Alb/Unh and
    // kept Hrd/Phase. No selected line may ever omit a higher-value field
    // while keeping a lower-value one.
    let metrics = sample_metrics();
    let ranked = ["URLs", "Q", "Alb", "Unh", "Hrd", "Phase"];

    for budget in 0..=80u16 {
        let Some(text) = metrics_line_text(&metrics, budget) else {
            continue;
        };
        let present: Vec<bool> = ranked.iter().map(|label| text.contains(label)).collect();
        // Present labels must form a prefix of the ranking: once one is
        // missing, every lower-value one is missing too.
        let kept = present.iter().take_while(|p| **p).count();
        assert!(
            present[kept..].iter().all(|p| !*p),
            "budget {budget} produced {text:?}, which kept a low-value field over a high-value one"
        );
        assert!(
            kept > 0,
            "budget {budget} produced {text:?} with no ranked field"
        );
    }
}

#[test]
fn metrics_shrink_monotonically_and_preserve_field_order() {
    // Narrowing must never re-add a field or reorder the line, otherwise the
    // metrics would flicker while a terminal is being resized.
    let metrics = sample_metrics();
    let ranked = ["URLs", "Q", "Alb", "Unh", "Hrd", "Phase"];
    let mut previous_width = u16::MAX;
    let mut previous_kept = usize::MAX;

    for budget in (0..=80u16).rev() {
        let Some(text) = metrics_line_text(&metrics, budget) else {
            continue;
        };
        assert!(
            text_width(&text) <= budget,
            "budget {budget} overflowed with {text:?}"
        );
        assert!(
            text_width(&text) <= previous_width,
            "budget {budget} grew the line back to {text:?}"
        );

        // Selected labels keep their original left-to-right order.
        let mut positions: Vec<usize> =
            ranked.iter().filter_map(|label| text.find(label)).collect();
        let sorted = {
            let mut copy = positions.clone();
            copy.sort_unstable();
            copy
        };
        assert_eq!(
            positions, sorted,
            "budget {budget} reordered fields in {text:?}"
        );
        positions.clear();

        let kept = ranked.iter().filter(|label| text.contains(*label)).count();
        assert!(
            kept <= previous_kept,
            "budget {budget} re-added a field in {text:?}"
        );

        previous_width = text_width(&text);
        previous_kept = kept;
    }
}

#[test]
fn metrics_use_separators_only_between_selected_fields() {
    let metrics = sample_metrics();

    for budget in 0..=80u16 {
        let Some(text) = metrics_line_text(&metrics, budget) else {
            continue;
        };
        assert!(
            !text.starts_with(' ') && !text.ends_with(' '),
            "budget {budget} produced {text:?} with a dangling separator"
        );
        assert!(
            !text.contains("|  |") && !text.starts_with('|') && !text.ends_with('|'),
            "budget {budget} produced {text:?} with an empty field slot"
        );
    }
}

#[test]
fn metrics_hide_entirely_when_even_compact_form_cannot_fit() {
    let metrics = sample_metrics();

    // "URLs:12" is 7 columns; anything narrower has no clean form.
    assert_eq!(metrics_line_text(&metrics, 6), None);
    assert_eq!(metrics_line_text(&metrics, 1), None);
    assert_eq!(metrics_line_text(&metrics, 0), None);
}

#[test]
fn metrics_slot_measures_the_real_gap_after_the_title() {
    // Background-mode geometry: content inset 1, text area inset a further 2
    // and down 1, so the now-playing row is row 1 and not row 0.
    let content = Rect::new(1, 0, 98, 30);
    let text_area = Rect::new(3, 1, 94, 19);

    let slot = metrics_slot(content, text_area, 20).expect("a wide frame has a gap");
    assert_eq!(
        slot.y, 1,
        "metrics share the now-playing row, whichever it is"
    );
    assert_eq!(
        slot.x_min,
        3 + 20 + METRICS_MIN_LEFT_GAP,
        "left edge clears the title text plus the gap"
    );
    assert_eq!(
        slot.x_end,
        1 + 98 - METRICS_RIGHT_PAD,
        "right edge honours the content edge and right padding"
    );
    assert_eq!(slot.budget(), slot.x_end - slot.x_min);

    // Compact/side-by-side geometry puts the now-playing line on row 0. The
    // old fixed offset of 1 landed on the Artist row instead.
    let compact = metrics_slot(Rect::new(1, 0, 48, 15), Rect::new(1, 0, 48, 13), 10).unwrap();
    assert_eq!(compact.y, 0);
    assert_eq!(compact.x_min, 1 + 10 + METRICS_MIN_LEFT_GAP);
    assert_eq!(compact.x_end, 1 + 48 - METRICS_RIGHT_PAD);
}

#[test]
fn metrics_slot_shrinks_as_the_title_grows_and_vanishes_when_it_fills_the_row() {
    let content = Rect::new(1, 0, 98, 30);
    let text_area = Rect::new(3, 1, 94, 19);

    let mut previous = u16::MAX;
    for title_width in 0..=120u16 {
        let budget = metrics_slot(content, text_area, title_width)
            .map(|slot| slot.budget())
            .unwrap_or(0);
        assert!(
            budget <= previous,
            "title width {title_width} grew the metrics budget"
        );
        previous = budget;
    }

    // A title that reaches the right padding leaves no clean gap at all.
    assert_eq!(metrics_slot(content, text_area, 94), None);
    assert_eq!(metrics_slot(content, text_area, 500), None);
}

#[test]
fn metrics_hidden_entirely_when_the_title_fills_the_row() {
    let long = "A Very Long Track Title That Runs The Entire Width Of This Narrow Terminal";
    let app = app_playing(long);
    let buffer = render_to_buffer_with_metrics(
        &app,
        &track_snapshot(long),
        60,
        18,
        None,
        Some(&sample_metrics()),
    );

    let row = now_playing_row(&buffer, &app);
    for label in ["URLs", "Q:", "Alb", "Unh", "Hrd", "Phase"] {
        assert!(
            !row.contains(label),
            "long title should hide the metrics, got {row:?}"
        );
    }
}

#[test]
fn metrics_never_overlap_the_title_or_any_other_row() {
    // The metrics share a row with the track text, so the rendered line must
    // sit strictly to the right of it, on that row and no other.
    let metrics = sample_metrics();
    // A short ASCII title, and a Unicode one whose display width exceeds its
    // char count, so a byte- or char-based measurement would overlap.
    for name in ["Pony", "夜露死苦 夜露死苦 🎶"] {
        let app = app_playing(name);
        let snap = track_snapshot(name);
        for (width, height) in [(40u16, 14u16), (60, 18), (80, 20), (100, 30), (120, 40)] {
            let plain = render_to_buffer(&app, &snap, width, height, None);
            let drawn =
                render_to_buffer_with_metrics(&app, &snap, width, height, None, Some(&metrics));

            let (layout, _) = app.layout_plan(Rect::new(0, 0, width, height));
            let metrics_row = layout.text_area.y;

            for y in 0..height {
                for x in 0..width {
                    if drawn[(x, y)].symbol() == plain[(x, y)].symbol() {
                        continue;
                    }
                    // Any cell the metrics changed must be on the shared row,
                    // and must not have held title text before.
                    assert_eq!(
                        y, metrics_row,
                        "{name:?} at {width}x{height}: metrics wrote to row {y}, \
                         not the now-playing row {metrics_row}"
                    );
                    assert_eq!(
                        plain[(x, y)].symbol(),
                        " ",
                        "{name:?} at {width}x{height}: metrics overwrote title \
                         content at column {x}"
                    );
                }
            }
        }
    }
}

/// Render the settings overlay the way [`run`] does, over a real player
/// frame, so the panel is asserted in the context it actually appears in.
fn render_settings_to_buffer(
    app: &TuiApp,
    width: u16,
    height: u16,
    accent: Option<Color>,
) -> ratatui::buffer::Buffer {
    let palette = test_palette(accent);
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    let (layout, _) = app.layout_plan(Rect::new(0, 0, width, height));
    let frame_app = app.snapshot();

    terminal
        .draw(|frame| {
            if let Some(settings) = frame_app.settings.as_ref() {
                render_settings(frame, settings_area(layout.content), settings, palette);
            }
        })
        .unwrap();

    terminal.backend().buffer().clone()
}

fn press(app_state: &Arc<Mutex<TuiApp>>, keys: &[KeyCode]) {
    let inbox = Arc::new(ControlInbox::new([]));
    for key in keys {
        handle_key(*key, app_state, &inbox);
    }
}

/// Keys the panel does not use must still reach the player, so the inbox is
/// observed rather than only the app state.
fn press_collecting(app_state: &Arc<Mutex<TuiApp>>, keys: &[KeyCode]) -> Arc<ControlInbox> {
    let inbox = Arc::new(ControlInbox::new([]));
    for key in keys {
        handle_key(*key, app_state, &inbox);
    }
    inbox
}

#[test]
fn reactive_visuals_changes_only_when_applied() {
    let app_state = Arc::new(Mutex::new(test_app()));
    assert_eq!(
        app_state.lock().unwrap().settings.current.visuals.reactive,
        ReactiveMode::Off
    );
    press(
        &app_state,
        &[
            KeyCode::Char('s'),
            KeyCode::Down,
            KeyCode::Right,
            KeyCode::Down,
            KeyCode::Down,
            KeyCode::Down,
        ],
    );
    let read_mode = || app_state.lock().unwrap().settings.current.visuals.reactive;
    assert_eq!(
        app_state.lock().unwrap().settings_view.selected_option(),
        Some(SettingsOption::ReactiveVisuals)
    );
    press(
        &app_state,
        &[
            KeyCode::Enter,
            KeyCode::Down,
            KeyCode::Down,
            KeyCode::Enter,
            KeyCode::Esc,
        ],
    );
    assert_eq!(read_mode(), ReactiveMode::Off);
    press(
        &app_state,
        &[
            KeyCode::Enter,
            KeyCode::Down,
            KeyCode::Down,
            KeyCode::Enter,
            KeyCode::Char('a'),
        ],
    );
    assert_eq!(read_mode(), ReactiveMode::Enhanced);
    press(
        &app_state,
        &[
            KeyCode::Enter,
            KeyCode::Up,
            KeyCode::Enter,
            KeyCode::Char('a'),
        ],
    );
    assert_eq!(read_mode(), ReactiveMode::Bands);
    assert_eq!(
        app_state
            .lock()
            .unwrap()
            .settings
            .current
            .visuals
            .refresh_rate,
        20
    );
}

#[test]
fn reactive_stems_picker_stages_applies_cancels_and_shows_status() {
    let app_state = Arc::new(Mutex::new(test_app()));
    let bus = Arc::new(crate::reactive::Bus::default());
    app_state.lock().unwrap().reactive_bus = Some(Arc::clone(&bus));
    assert_eq!(
        app_state.lock().unwrap().settings.current.visuals.reactive,
        ReactiveMode::Off
    );

    // Open Visuals -> reactive visuals picker.
    press(
        &app_state,
        &[
            KeyCode::Char('s'),
            KeyCode::Down,
            KeyCode::Right,
            KeyCode::Down,
            KeyCode::Down,
            KeyCode::Down,
            KeyCode::Enter,
        ],
    );

    // Move to Stems (index 3) and inspect picker rows + disclosure note.
    press(
        &app_state,
        &[KeyCode::Down, KeyCode::Down, KeyCode::Down, KeyCode::Enter],
    );
    {
        let snap = app_state.lock().unwrap().snapshot();
        let picker = snap
            .settings
            .as_ref()
            .and_then(|s| s.picker.as_ref())
            .expect("reactive picker open");
        assert_eq!(picker.title, "reactive visuals");
        let stems_row = picker
            .rows
            .iter()
            .find(|row| row.label == "stems")
            .expect("stems row present");
        assert_eq!(stems_row.mark, "(•)");
        assert!(
            stems_row.detail.contains("157 MB"),
            "detail: {}",
            stems_row.detail
        );
        let note = picker.note.as_deref().unwrap_or("");
        assert!(
            note.contains("157 MB"),
            "note missing weights size: {note:?}"
        );
        assert!(
            note.contains("15-24 MB"),
            "note missing runtime size: {note:?}"
        );
        assert!(
            note.to_lowercase().contains("fallback"),
            "note missing fallback notice: {note:?}"
        );
        assert!(
            note.to_lowercase().contains("removed"),
            "note missing model removal notice: {note:?}"
        );
    }

    // Esc cancels without changing the saved setting.
    press(&app_state, &[KeyCode::Esc]);
    assert_eq!(
        app_state.lock().unwrap().settings.current.visuals.reactive,
        ReactiveMode::Off
    );

    // Reopen, pick Stems, and apply with `a`.
    press(
        &app_state,
        &[
            KeyCode::Enter,
            KeyCode::Down,
            KeyCode::Down,
            KeyCode::Down,
            KeyCode::Enter,
            KeyCode::Char('a'),
        ],
    );
    assert_eq!(
        app_state.lock().unwrap().settings.current.visuals.reactive,
        ReactiveMode::Stems
    );

    // Settings row shows `stems` and renders cleanly in the overlay; when
    // the bus reports a status for Stems, `settings_snapshot` appends it.
    {
        let snap = app_state.lock().unwrap().snapshot();
        let settings = snap.settings.as_ref().expect("settings open");
        let row_val = settings
            .rows
            .iter()
            .find(|(label, _, _)| *label == "reactive visuals")
            .map(|(_, value, _)| value.as_str())
            .unwrap_or("");
        assert!(
            row_val.starts_with("stems"),
            "expected stems row value, got {row_val:?}"
        );
    }

    // Verify the rendered Stems picker fits cleanly at 80x24 without ellipsis clipping.
    press(&app_state, &[KeyCode::Enter]);
    {
        let mut app = app_state.lock().unwrap();
        let mut art = AlbumArt::new();
        let (_, buf) = render_player(&mut app, &mut art, 80, 24);
        let joined = (0..24)
            .map(|y| buffer_row_text(&buf, y))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            joined.contains("157 MB"),
            "rendered picker missing 157 MB: {joined}"
        );
        assert!(
            joined.contains("15-24 MB"),
            "rendered picker missing 15-24 MB: {joined}"
        );
        assert!(
            joined.contains("removed leaving Stems"),
            "rendered picker clipped note: {joined}"
        );
    }

    // Leaving Stems back to Off works cleanly.
    press(
        &app_state,
        &[KeyCode::Home, KeyCode::Enter, KeyCode::Char('a')],
    );
    assert_eq!(
        app_state.lock().unwrap().settings.current.visuals.reactive,
        ReactiveMode::Off
    );
}

#[test]
fn reactive_rule_keeps_width_and_leaves_narrow_or_paused_frames_static() {
    let active = crate::reactive::Cues {
        bands: [1.0; 3],
        onset: 1.0,
        ..Default::default()
    };
    let narrow = reactive::divider_line(10, None, active, crate::settings::VisualLineMode::Sides);
    assert_eq!(narrow.spans[0].content, "──────────");
    let wide = reactive::divider_line(60, None, active, crate::settings::VisualLineMode::Sides);
    assert_eq!(wide.width(), 60);
    assert_eq!(
        wide.spans.iter().filter(|span| span.content == "╋").count(),
        2
    );
    assert!(wide.spans.iter().any(|span| span.content == "━"));

    let mut app = test_app();
    app.settings.current.visuals.reactive = ReactiveMode::Bands;
    app.update_reactive_cues(active);
    assert_eq!(app.snapshot().reactive_cues, Default::default());
    app.update_paused(false);
    assert_eq!(app.snapshot().reactive_cues, active);
    app.settings.current.visuals.reactive = ReactiveMode::Off;
    assert_eq!(app.snapshot().reactive_cues, Default::default());
}

#[test]
fn s_toggles_the_settings_panel() {
    let app_state = Arc::new(Mutex::new(test_app()));
    assert!(!app_state.lock().unwrap().settings_visible);

    press(&app_state, &[KeyCode::Char('s')]);
    assert!(
        app_state.lock().unwrap().settings_visible,
        "s should open the settings panel"
    );

    press(&app_state, &[KeyCode::Char('s')]);
    assert!(
        !app_state.lock().unwrap().settings_visible,
        "s should close the settings panel again"
    );

    press(&app_state, &[KeyCode::Char('S')]);
    assert!(
        app_state.lock().unwrap().settings_visible,
        "capital S opens it too"
    );
}

/// `s` closes the panel from the options column as well, and the panel's
/// own keys keep working until then.
#[test]
fn s_closes_the_panel_from_the_detail_column() {
    let app_state = Arc::new(Mutex::new(test_app()));
    press(
        &app_state,
        &[KeyCode::Char('s'), KeyCode::Down, KeyCode::Right],
    );
    {
        let app = app_state.lock().unwrap();
        assert_eq!(
            app.settings_view.selected_category(),
            SettingsCategory::Visuals
        );
        assert_eq!(app.settings_view.focus, SettingsFocus::Detail);
    }

    let inbox = press_collecting(&app_state, &[KeyCode::Char('s')]);
    assert!(!app_state.lock().unwrap().settings_visible);
    assert!(inbox.pop().is_none(), "s is not sent to the player");
}

/// `:` used to start a command. It is now an ordinary unbound key, so the
/// key after it keeps its usual meaning.
#[test]
fn colon_does_not_swallow_the_next_key() {
    let app_state = Arc::new(Mutex::new(test_app()));
    let inbox = press_collecting(&app_state, &[KeyCode::Char(':'), KeyCode::Char('p')]);

    assert!(!app_state.lock().unwrap().settings_visible);
    assert!(inbox.pop().is_some(), "p after : should still play/pause");
}

#[test]
fn settings_panel_starts_on_the_category_column() {
    let app_state = Arc::new(Mutex::new(test_app()));
    press(&app_state, &[KeyCode::Char('s')]);

    let app = app_state.lock().unwrap();
    assert_eq!(app.settings_view.focus, SettingsFocus::Master);
    assert_eq!(
        app.settings_view.selected_category(),
        SettingsCategory::Audio
    );
}

#[test]
fn arrows_move_within_the_category_column_and_wrap() {
    let app_state = Arc::new(Mutex::new(test_app()));
    press(&app_state, &[KeyCode::Char('s')]);

    press(&app_state, &[KeyCode::Down]);
    assert_eq!(
        app_state.lock().unwrap().settings_view.selected_category(),
        SettingsCategory::Visuals
    );

    // Down from the last category wraps to the first.
    press(&app_state, &[KeyCode::Down, KeyCode::Down, KeyCode::Down]);
    assert_eq!(
        app_state.lock().unwrap().settings_view.selected_category(),
        SettingsCategory::Audio
    );

    // Up from the first wraps to the last.
    press(&app_state, &[KeyCode::Up]);
    assert_eq!(
        app_state.lock().unwrap().settings_view.selected_category(),
        SettingsCategory::Observability
    );
}

#[test]
fn right_and_left_move_between_master_and_detail() {
    let app_state = Arc::new(Mutex::new(test_app()));
    press(&app_state, &[KeyCode::Char('s')]);

    press(&app_state, &[KeyCode::Right]);
    assert_eq!(
        app_state.lock().unwrap().settings_view.focus,
        SettingsFocus::Detail
    );

    // The Audio detail lands on output device, an enum row, so `←` is not
    // claimed as a numeric step and returns focus to the categories.
    press(&app_state, &[KeyCode::Left]);
    assert_eq!(
        app_state.lock().unwrap().settings_view.focus,
        SettingsFocus::Master
    );
}

#[test]
fn space_toggles_a_boolean_and_marks_settings_dirty() {
    let app_state = Arc::new(Mutex::new(test_app()));
    press(&app_state, &[KeyCode::Char('s')]);

    let before = app_state
        .lock()
        .unwrap()
        .settings
        .current
        .observability
        .auto_show_logs;

    // Observability is the fourth category; step into it and onto the first
    // option, which is auto show logs.
    press(
        &app_state,
        &[
            KeyCode::Down,
            KeyCode::Down,
            KeyCode::Down,
            KeyCode::Right,
            KeyCode::Char(' '),
        ],
    );

    let app = app_state.lock().unwrap();
    assert_eq!(
        app.settings.current.observability.auto_show_logs, !before,
        "space should flip the boolean"
    );
    assert!(
        app.settings.is_dirty(),
        "a toggle must mark settings dirty so the debounced write runs"
    );
}

#[test]
fn enter_cycles_an_enum_through_every_value_and_back() {
    let app_state = Arc::new(Mutex::new(test_app()));
    press(&app_state, &[KeyCode::Char('s')]);
    // Visuals -> artwork mode, the first option.
    press(&app_state, &[KeyCode::Down, KeyCode::Right]);

    let seen: Vec<crate::settings::ArtworkMode> = (0..4)
        .map(|_| {
            press(&app_state, &[KeyCode::Enter]);
            app_state
                .lock()
                .unwrap()
                .settings
                .current
                .visuals
                .artwork_mode
        })
        .collect();

    assert_eq!(
        seen,
        vec![
            crate::settings::ArtworkMode::Immersive,
            crate::settings::ArtworkMode::SideBar,
            crate::settings::ArtworkMode::Hidden,
            crate::settings::ArtworkMode::Auto,
        ],
        "enter should walk every artwork mode and wrap back to the default"
    );
}

#[test]
fn arrows_step_a_numeric_option_and_clamp_at_its_bounds() {
    let app_state = Arc::new(Mutex::new(test_app()));
    press(&app_state, &[KeyCode::Char('s')]);
    // Audio -> master volume, the second option.
    press(&app_state, &[KeyCode::Right, KeyCode::Down]);

    press(&app_state, &[KeyCode::Left]);
    assert_eq!(
        app_state
            .lock()
            .unwrap()
            .settings
            .current
            .audio
            .master_volume,
        crate::settings::MASTER_VOLUME_MAX - VOLUME_STEP,
        "left should step the volume down by one step"
    );

    // Far more presses than the range needs: the value must park at the
    // floor rather than wrap around to full volume.
    for _ in 0..40 {
        press(&app_state, &[KeyCode::Left]);
    }
    assert_eq!(
        app_state
            .lock()
            .unwrap()
            .settings
            .current
            .audio
            .master_volume,
        crate::settings::MASTER_VOLUME_MIN,
        "volume must clamp at its floor, never wrap"
    );

    for _ in 0..40 {
        press(&app_state, &[KeyCode::Right]);
    }
    assert_eq!(
        app_state
            .lock()
            .unwrap()
            .settings
            .current
            .audio
            .master_volume,
        crate::settings::MASTER_VOLUME_MAX,
        "volume must clamp at its ceiling, never wrap"
    );
}

#[test]
fn master_volume_effect_uses_latest_watch_value() {
    let (volume_tx, mut volume_rx) = tokio::sync::watch::channel(100);
    let mut app = test_app();
    app.set_volume_sender(volume_tx);
    app.settings_view.focus_detail();
    app.settings_view.option = 1;
    app.step_selected_option(false);
    app.process_pending_effects();
    assert_eq!(*volume_rx.borrow_and_update(), 95);
    assert!(app.pending_effects.is_empty());
}

#[test]
fn refresh_rate_clamps_within_its_documented_bounds() {
    let app_state = Arc::new(Mutex::new(test_app()));
    press(&app_state, &[KeyCode::Char('s')]);
    // Visuals -> refresh rate, the third option.
    press(
        &app_state,
        &[KeyCode::Down, KeyCode::Right, KeyCode::Down, KeyCode::Down],
    );

    for _ in 0..40 {
        press(&app_state, &[KeyCode::Right]);
    }
    assert_eq!(
        app_state
            .lock()
            .unwrap()
            .settings
            .current
            .visuals
            .refresh_rate,
        crate::settings::REFRESH_RATE_UNCAPPED
    );

    // One step left from uncapped lands on the maximum capped FPS.
    press(&app_state, &[KeyCode::Left]);
    assert_eq!(
        app_state
            .lock()
            .unwrap()
            .settings
            .current
            .visuals
            .refresh_rate,
        crate::settings::REFRESH_RATE_MAX
    );

    for _ in 0..40 {
        press(&app_state, &[KeyCode::Left]);
    }
    assert_eq!(
        app_state
            .lock()
            .unwrap()
            .settings
            .current
            .visuals
            .refresh_rate,
        crate::settings::REFRESH_RATE_MIN
    );
}

/// Space on a category, and enter on a non-enum row, must not silently
/// write something.
#[test]
fn editing_keys_do_nothing_while_the_category_column_is_focused() {
    let app_state = Arc::new(Mutex::new(test_app()));
    press(&app_state, &[KeyCode::Char('s')]);

    press(&app_state, &[KeyCode::Char(' ')]);
    assert!(
        !app_state.lock().unwrap().settings.is_dirty(),
        "space on a category must not change any value"
    );

    // Enter on a category steps in rather than editing.
    press(&app_state, &[KeyCode::Enter]);
    let app = app_state.lock().unwrap();
    assert_eq!(app.settings_view.focus, SettingsFocus::Detail);
    assert!(!app.settings.is_dirty());
}

/// The panel takes only the keys it uses; transport keys still reach the
/// player so playback stays controllable with settings open.
#[test]
fn player_keys_still_work_with_the_settings_panel_open() {
    let app_state = Arc::new(Mutex::new(test_app()));
    press(&app_state, &[KeyCode::Char('s')]);

    let inbox = press_collecting(&app_state, &[KeyCode::Char('p')]);
    assert!(
        inbox.pop().is_some(),
        "play/pause must still reach the player with settings open"
    );
}

#[test]
fn quit_still_works_with_the_settings_panel_open() {
    let app_state = Arc::new(Mutex::new(test_app()));
    press(&app_state, &[KeyCode::Char('s')]);

    let inbox = Arc::new(ControlInbox::new([]));
    assert!(
        handle_key(KeyCode::Char('q'), &app_state, &inbox),
        "q must still quit with settings open"
    );
}

/// Left/Right are seek keys in the player. While the panel is open they
/// belong to the panel, so a seek must not fire behind it.
#[test]
fn settings_navigation_does_not_leak_seeks_to_the_player() {
    let app_state = Arc::new(Mutex::new(test_app()));
    press(&app_state, &[KeyCode::Char('s')]);

    let inbox = press_collecting(
        &app_state,
        &[KeyCode::Right, KeyCode::Down, KeyCode::Left, KeyCode::Up],
    );
    assert!(
        inbox.pop().is_none(),
        "panel navigation must not also seek the player"
    );
}

/// With the panel closed, every key must behave exactly as before.
#[test]
fn closed_settings_panel_leaves_player_keys_untouched() {
    let app_state = Arc::new(Mutex::new(test_app()));

    // The inbox coalesces successive seeks into one pending request, so a
    // single left press is what proves the binding still reaches the player.
    let inbox = press_collecting(&app_state, &[KeyCode::Left]);
    assert!(inbox.pop().is_some(), "left should still seek");

    let inbox = press_collecting(&app_state, &[KeyCode::Right]);
    assert!(inbox.pop().is_some(), "right should still seek");
    assert!(!app_state.lock().unwrap().settings_visible);
}

#[test]
fn settings_panel_shows_the_selected_category_options() {
    let mut app = test_app();
    app.settings_visible = true;
    let rendered = buffer_to_string(&render_settings_to_buffer(&app, 80, 24, None));

    // Every category is listed, and the Audio options are the ones shown.
    for category in SettingsCategory::ALL {
        assert!(
            rendered.contains(category.label()),
            "category {} missing from the panel:\n{rendered}",
            category.label()
        );
    }
    assert!(rendered.contains("output device"), "{rendered}");
    assert!(rendered.contains("master volume"), "{rendered}");
    assert!(
        rendered.contains("system default"),
        "the default device should read as the system default:\n{rendered}"
    );
    // A different category's options must not bleed in.
    assert!(!rendered.contains("artwork mode"), "{rendered}");
}

#[test]
fn settings_panel_shows_the_new_value_after_an_edit() {
    let app_state = Arc::new(Mutex::new(test_app()));
    press(&app_state, &[KeyCode::Char('s')]);
    press(&app_state, &[KeyCode::Down, KeyCode::Right, KeyCode::Enter]);

    let rendered = {
        let app = app_state.lock().unwrap();
        buffer_to_string(&render_settings_to_buffer(&app, 80, 24, None))
    };
    assert!(
        rendered.contains("immersive"),
        "the panel should show the cycled value:\n{rendered}"
    );
    assert!(!rendered.contains("auto  "), "{rendered}");
}

/// The overlay must not paint outside its own area, or it would eat the
/// player frame it is supposed to sit on top of.
#[test]
fn settings_panel_stays_inside_its_own_area() {
    let mut app = test_app();
    app.settings_visible = true;
    let (width, height) = (80u16, 24u16);
    let buffer = render_settings_to_buffer(&app, width, height, None);

    let (content, _) = {
        let (layout, _) = app.layout_plan(Rect::new(0, 0, width, height));
        (layout.content, ())
    };
    let panel = settings_area(content);

    for y in 0..height {
        for x in 0..width {
            let inside = x >= panel.x
                && x < panel.x + panel.width
                && y >= panel.y
                && y < panel.y + panel.height;
            if !inside {
                assert_eq!(
                    buffer[(x, y)].symbol(),
                    " ",
                    "the panel drew outside its area at ({x}, {y})"
                );
            }
        }
    }
}

/// A frame too narrow for two usable columns drills down to the focused one
/// rather than clipping both.
#[test]
fn narrow_frames_drill_down_to_one_column() {
    let app_state = Arc::new(Mutex::new(test_app()));
    press(&app_state, &[KeyCode::Char('s')]);
    // Visuals, with the options focused.
    press(&app_state, &[KeyCode::Down, KeyCode::Right]);

    let rendered = {
        let app = app_state.lock().unwrap();
        buffer_to_string(&render_settings_to_buffer(&app, 46, 14, None))
    };

    // The options are readable, and the title supplies the category the
    // hidden master column would have shown.
    assert!(rendered.contains("artwork mode"), "{rendered}");
    assert!(rendered.contains("refresh rate"), "{rendered}");
    assert!(rendered.contains("Visuals"), "{rendered}");
    // The category list is not competing for the same columns.
    assert!(!rendered.contains("Filters"), "{rendered}");
}

/// A frame too small for even one column says so rather than rendering noise.
#[test]
fn tiny_frames_get_a_message_instead_of_a_broken_split() {
    let mut app = test_app();
    app.settings_visible = true;
    let rendered = buffer_to_string(&render_settings_to_buffer(&app, 20, 6, None));

    assert!(
        rendered.contains("too small"),
        "a cramped frame should explain itself:\n{rendered}"
    );
}

/// Rendering at many sizes must never panic on an arithmetic edge.
#[test]
fn settings_panel_renders_at_every_size_without_panicking() {
    let mut app = test_app();
    app.settings_visible = true;
    for width in [1u16, 2, 8, 20, 39, 40, 41, 60, 80, 200] {
        for height in [1u16, 2, 3, 7, 8, 9, 24, 60] {
            let _ = render_settings_to_buffer(&app, width, height, None);
        }
    }
}

/// A truncated value must be marked as truncated, not silently clipped.
#[test]
fn long_values_are_truncated_with_an_ellipsis() {
    assert_eq!(truncate_to_width("system default", 20), "system default");
    assert_eq!(truncate_to_width("system default", 6), "syste…");
    assert_eq!(truncate_to_width("system default", 1), "…");
    assert_eq!(truncate_to_width("system default", 0), "");
}

/// Moving to another category must not leave the option cursor pointing past
/// the end of the new, shorter option list.
#[test]
fn changing_category_resets_the_option_cursor() {
    let app_state = Arc::new(Mutex::new(test_app()));
    press(&app_state, &[KeyCode::Char('s')]);

    // Visuals has three options; land on the last one.
    press(
        &app_state,
        &[KeyCode::Down, KeyCode::Right, KeyCode::Down, KeyCode::Down],
    );
    assert_eq!(
        app_state.lock().unwrap().settings_view.selected_option(),
        Some(SettingsOption::RefreshRate)
    );

    // Back out and move to Filters, which has only one option. The
    // refresh-rate row claims `←`, so `esc` is what steps back out.
    press(&app_state, &[KeyCode::Esc, KeyCode::Down]);
    let app = app_state.lock().unwrap();
    assert_eq!(
        app.settings_view.selected_category(),
        SettingsCategory::Discovery
    );
    assert_eq!(
        app.settings_view.selected_option(),
        Some(SettingsOption::GenreFilters),
        "the option cursor must be valid for the new category"
    );
}

/// A numeric row claims `←` to adjust its value, so `esc` must be able to
/// return focus to the categories or those rows are a dead end.
#[test]
fn esc_backs_out_of_a_numeric_row_without_changing_it() {
    let app_state = Arc::new(Mutex::new(test_app()));
    press(&app_state, &[KeyCode::Char('s')]);
    // Audio -> master volume, a numeric row.
    press(&app_state, &[KeyCode::Right, KeyCode::Down]);

    let before = app_state
        .lock()
        .unwrap()
        .settings
        .current
        .audio
        .master_volume;
    press(&app_state, &[KeyCode::Esc]);

    let app = app_state.lock().unwrap();
    assert_eq!(
        app.settings_view.focus,
        SettingsFocus::Master,
        "esc should return focus to the categories"
    );
    assert_eq!(
        app.settings.current.audio.master_volume, before,
        "backing out must not change the value"
    );
    assert!(
        app.settings_visible,
        "the first esc backs out, it does not close the panel"
    );

    drop(app);
    // A second esc, now on the categories, closes the panel.
    press(&app_state, &[KeyCode::Esc]);
    assert!(!app_state.lock().unwrap().settings_visible);
}

// Staged pickers. Browsing a picker changes only its draft; `a` or the
// apply row saves it and queues its effect once, and `esc` drops it.

fn fake_devices() -> Vec<String> {
    vec!["Speakers".to_string(), "Headset".to_string()]
}

fn picker_app() -> Arc<Mutex<TuiApp>> {
    let mut app = test_app();
    app.device_lister = fake_devices;
    Arc::new(Mutex::new(app))
}

fn reconfigure_effects(app: &TuiApp) -> Vec<Option<String>> {
    app.pending_effects
        .iter()
        .filter_map(|effect| match effect {
            SettingsEffect::ReconfigureAudio(device) => Some(device.clone()),
            _ => None,
        })
        .collect()
}

fn genre_effects(app: &TuiApp) -> Vec<(HashSet<String>, GenreFilterMode)> {
    app.pending_effects
        .iter()
        .filter_map(|effect| match effect {
            SettingsEffect::ApplyGenreFilters { genres, mode } => Some((genres.clone(), *mode)),
            _ => None,
        })
        .collect()
}

fn set(genres: &[&str]) -> HashSet<String> {
    genres.iter().map(|genre| genre.to_string()).collect()
}

/// Open the output device picker: Audio -> output device -> enter.
fn open_output_picker(app_state: &Arc<Mutex<TuiApp>>) {
    open_settings_row(app_state, 0, 0);
    press(app_state, &[KeyCode::Enter]);
    assert!(matches!(
        app_state.lock().unwrap().settings_picker,
        Some(SettingsPicker::Output(_))
    ));
}

/// Open the genre picker: Filters -> genre filters -> enter.
fn open_genre_picker(app_state: &Arc<Mutex<TuiApp>>) {
    open_settings_row(app_state, 2, 0);
    press(app_state, &[KeyCode::Enter]);
    assert!(matches!(
        app_state.lock().unwrap().settings_picker,
        Some(SettingsPicker::Genres(_))
    ));
}

fn render_open_settings(app_state: &Arc<Mutex<TuiApp>>, width: u16, height: u16) -> String {
    let app = app_state.lock().unwrap();
    buffer_to_string(&render_settings_to_buffer(&app, width, height, None))
}

#[test]
fn categories_read_filters_and_ui() {
    assert_eq!(SettingsCategory::Discovery.label(), "Filters");
    assert_eq!(SettingsCategory::Observability.label(), "UI");

    let mut app = test_app();
    app.settings_visible = true;
    let rendered = buffer_to_string(&render_settings_to_buffer(&app, 80, 24, None));
    assert!(rendered.contains("Filters"), "{rendered}");
    assert!(rendered.contains("UI"), "{rendered}");
    assert!(!rendered.contains("Discovery"), "{rendered}");
    assert!(!rendered.contains("Observability"), "{rendered}");
}

#[test]
fn browsing_output_devices_saves_nothing_and_switches_nothing() {
    let app_state = picker_app();
    open_output_picker(&app_state);
    // Move and stage a device, without applying.
    press(
        &app_state,
        &[KeyCode::Down, KeyCode::Enter, KeyCode::Down, KeyCode::Up],
    );

    let app = app_state.lock().unwrap();
    assert_eq!(app.settings.current.audio.output_device, None);
    assert!(!app.settings.is_dirty());
    assert!(reconfigure_effects(&app).is_empty());
    let Some(SettingsPicker::Output(picker)) = app.settings_picker.as_ref() else {
        panic!("the picker should still be open");
    };
    assert_eq!(picker.staged().as_deref(), Some("Speakers"));
}

#[test]
fn applying_the_output_picker_saves_and_reconfigures_once() {
    let app_state = picker_app();
    open_output_picker(&app_state);
    // System default, Speakers, Headset: stage Headset, then apply.
    press(
        &app_state,
        &[
            KeyCode::Down,
            KeyCode::Down,
            KeyCode::Enter,
            KeyCode::Char('a'),
        ],
    );

    let mut app = app_state.lock().unwrap();
    assert!(app.settings_picker.is_none(), "apply closes the picker");
    assert_eq!(
        app.settings.current.audio.output_device.as_deref(),
        Some("Headset")
    );
    assert!(app.settings.is_dirty());
    assert_eq!(reconfigure_effects(&app), vec![Some("Headset".to_string())]);

    // The status line still reads the live manager state, not the draft.
    app.output_status = Some(OutputStatus::Switching);
    app.process_pending_effects();
    assert_eq!(app.output_status, Some(OutputStatus::Switching));
}

#[test]
fn the_apply_row_applies_the_staged_device() {
    let app_state = picker_app();
    open_output_picker(&app_state);
    // Stage Speakers, then move to the apply row (after Headset) and press it.
    press(
        &app_state,
        &[
            KeyCode::Down,
            KeyCode::Char(' '),
            KeyCode::End,
            KeyCode::Enter,
        ],
    );

    let app = app_state.lock().unwrap();
    assert_eq!(
        app.settings.current.audio.output_device.as_deref(),
        Some("Speakers")
    );
    assert_eq!(
        reconfigure_effects(&app),
        vec![Some("Speakers".to_string())]
    );
}

#[test]
fn esc_drops_the_output_draft() {
    let app_state = picker_app();
    app_state
        .lock()
        .unwrap()
        .settings
        .current
        .audio
        .output_device = Some("Speakers".to_string());
    open_output_picker(&app_state);
    {
        let app = app_state.lock().unwrap();
        let Some(SettingsPicker::Output(picker)) = app.settings_picker.as_ref() else {
            panic!("the picker should be open");
        };
        assert_eq!(
            picker.staged().as_deref(),
            Some("Speakers"),
            "the draft starts on the saved device"
        );
    }
    press(&app_state, &[KeyCode::Up, KeyCode::Enter, KeyCode::Esc]);

    let app = app_state.lock().unwrap();
    assert!(app.settings_picker.is_none());
    assert!(app.settings_visible, "esc closes the picker, not the panel");
    assert_eq!(app.settings_view.focus, SettingsFocus::Detail);
    assert_eq!(
        app.settings.current.audio.output_device.as_deref(),
        Some("Speakers")
    );
    assert!(!app.settings.is_dirty());
    assert!(reconfigure_effects(&app).is_empty());
}

#[test]
fn applying_the_saved_device_does_not_reopen_the_stream() {
    let app_state = picker_app();
    open_output_picker(&app_state);
    press(&app_state, &[KeyCode::Char('a')]);

    let app = app_state.lock().unwrap();
    assert!(app.settings_picker.is_none());
    assert!(!app.settings.is_dirty());
    assert!(reconfigure_effects(&app).is_empty());
}

#[test]
fn an_unplugged_saved_device_stays_listed_and_marked() {
    let picker = OutputPicker::new(Some("Old DAC".to_string()), fake_devices());
    assert_eq!(picker.choices.len(), 4);
    assert_eq!(picker.staged().as_deref(), Some("Old DAC"));
    let frame = picker_frame(&SettingsPicker::Output(picker));
    assert_eq!(frame.rows[3].label, "Old DAC");
    assert!(frame.rows[3].detail.contains("not found"));
    assert!(frame.rows[4].action);
}

#[test]
fn the_output_picker_renders_its_choices_and_how_to_apply() {
    let app_state = picker_app();
    open_output_picker(&app_state);
    press(&app_state, &[KeyCode::Down, KeyCode::Enter]);
    let rendered = render_open_settings(&app_state, 80, 24);

    assert!(rendered.contains("output device"), "{rendered}");
    assert!(rendered.contains("( ) system default"), "{rendered}");
    assert!(rendered.contains("(•) Speakers"), "{rendered}");
    assert!(rendered.contains("( ) Headset"), "{rendered}");
    assert!(rendered.contains("[ apply ]"), "{rendered}");
    assert!(rendered.contains("switch to Speakers"), "{rendered}");
    assert!(rendered.contains("a apply"), "{rendered}");
    assert!(rendered.contains("esc cancel"), "{rendered}");
}

#[test]
fn s_closes_the_panel_and_drops_the_draft() {
    let app_state = picker_app();
    open_output_picker(&app_state);
    press(
        &app_state,
        &[KeyCode::Down, KeyCode::Enter, KeyCode::Char('s')],
    );

    let app = app_state.lock().unwrap();
    assert!(!app.settings_visible);
    assert!(app.settings_picker.is_none());
    assert_eq!(app.settings.current.audio.output_device, None);
    assert!(reconfigure_effects(&app).is_empty());
}

#[test]
fn the_picker_keeps_player_keys_and_blocks_seeks() {
    let app_state = picker_app();
    open_output_picker(&app_state);
    let inbox = press_collecting(&app_state, &[KeyCode::Left, KeyCode::Right]);
    assert!(inbox.pop().is_none(), "no seek behind the picker");
    let inbox = press_collecting(&app_state, &[KeyCode::Char('p')]);
    assert!(inbox.pop().is_some(), "play/pause still reaches the player");
}

#[test]
fn the_genre_list_matches_the_bandcamp_genre_enum() {
    use crate::bandcamp::api::Genre;
    use std::str::FromStr;

    assert_eq!(filter_genres().len(), 27);
    for &genre in filter_genres() {
        let parsed = Genre::from_str(genre).expect(genre);
        assert_eq!(parsed.to_string(), genre, "not the canonical name");
        assert_ne!(parsed, Genre::all);
    }
}

#[test]
fn every_genre_is_reachable_by_scrolling() {
    let app_state = picker_app();
    open_genre_picker(&app_state);

    let mut seen: HashSet<String> = HashSet::new();
    for _ in 0..=genre_row_apply() {
        let rendered = render_open_settings(&app_state, 60, 14);
        for &genre in filter_genres() {
            if rendered.contains(&format!("[ ] {genre}")) {
                seen.insert(genre.to_string());
            }
        }
        press(&app_state, &[KeyCode::Down]);
    }
    assert_eq!(
        seen,
        set(filter_genres()),
        "every genre is drawn at some scroll"
    );

    // The cursor wrapped back to the top after a full lap.
    let app = app_state.lock().unwrap();
    let Some(SettingsPicker::Genres(picker)) = app.settings_picker.as_ref() else {
        panic!("the picker should be open");
    };
    assert_eq!(picker.cursor, GENRE_ROW_MODE);
}

#[test]
fn genres_toggle_one_at_a_time_and_all_is_exclusive() {
    let app_state = picker_app();
    open_genre_picker(&app_state);
    let draft = |app_state: &Arc<Mutex<TuiApp>>| {
        let app = app_state.lock().unwrap();
        let Some(SettingsPicker::Genres(picker)) = app.settings_picker.as_ref() else {
            panic!("the picker should be open");
        };
        picker.genres.clone()
    };

    // Mode, all genres, electronic, rock, metal.
    press(
        &app_state,
        &[KeyCode::Down, KeyCode::Down, KeyCode::Char(' ')],
    );
    assert_eq!(draft(&app_state), set(&["electronic"]));
    press(
        &app_state,
        &[KeyCode::Down, KeyCode::Down, KeyCode::Char(' ')],
    );
    assert_eq!(draft(&app_state), set(&["electronic", "metal"]));
    press(&app_state, &[KeyCode::Char(' ')]);
    assert_eq!(draft(&app_state), set(&["electronic"]), "space unchecks");
    press(&app_state, &[KeyCode::Char(' ')]);

    let rendered = render_open_settings(&app_state, 80, 30);
    assert!(rendered.contains("[ ] all genres"), "{rendered}");
    assert!(rendered.contains("[x] electronic"), "{rendered}");

    // Checking "all genres" clears every genre, and checking it again
    // leaves it checked.
    {
        let mut app = app_state.lock().unwrap();
        if let Some(SettingsPicker::Genres(picker)) = app.settings_picker.as_mut() {
            picker.cursor = GENRE_ROW_ALL;
        }
    }
    press(&app_state, &[KeyCode::Char(' ')]);
    assert!(draft(&app_state).is_empty());
    press(&app_state, &[KeyCode::Char(' ')]);
    assert!(draft(&app_state).is_empty());
    let rendered = render_open_settings(&app_state, 80, 30);
    assert!(rendered.contains("[x] all genres"), "{rendered}");

    let app = app_state.lock().unwrap();
    assert!(!app.settings.is_dirty(), "the draft is not saved");
    assert!(genre_effects(&app).is_empty());
}

#[test]
fn the_genre_mode_toggles_in_the_draft_only() {
    let app_state = picker_app();
    open_genre_picker(&app_state);
    let rendered = render_open_settings(&app_state, 80, 30);
    assert!(
        rendered.contains("mode: blacklist"),
        "starts on the default"
    );

    press(&app_state, &[KeyCode::Enter]);
    let rendered = render_open_settings(&app_state, 80, 30);
    assert!(rendered.contains("mode: whitelist"), "{rendered}");
    assert!(rendered.contains("only checked"), "{rendered}");

    let app = app_state.lock().unwrap();
    assert_eq!(
        app.settings.current.discovery.genre_filter_mode,
        GenreFilterMode::Blacklist
    );
    assert!(!app.settings.is_dirty());
    assert!(genre_effects(&app).is_empty());
}

#[test]
fn applying_genres_saves_the_set_and_mode_and_emits_once() {
    let app_state = picker_app();
    // The startup request carries the saved filter: every genre, blacklist.
    assert_eq!(
        app_state.lock().unwrap().take_genre_filter_request(),
        Some((HashSet::new(), GenreFilterMode::Blacklist))
    );
    open_genre_picker(&app_state);
    // Whitelist, then check rock and jazz, then apply.
    press(&app_state, &[KeyCode::Enter]);
    {
        let mut app = app_state.lock().unwrap();
        if let Some(SettingsPicker::Genres(picker)) = app.settings_picker.as_mut() {
            picker.cursor = GENRE_ROW_FIRST + 1;
        }
    }
    press(&app_state, &[KeyCode::Char(' ')]);
    {
        let mut app = app_state.lock().unwrap();
        if let Some(SettingsPicker::Genres(picker)) = app.settings_picker.as_mut() {
            picker.cursor = GENRE_ROW_FIRST + 12;
        }
    }
    press(&app_state, &[KeyCode::Char(' '), KeyCode::Char('a')]);

    let mut app = app_state.lock().unwrap();
    assert!(app.settings_picker.is_none());
    let discovery = &app.settings.current.discovery;
    assert_eq!(discovery.genre_filters, set(&["rock", "jazz"]));
    assert_eq!(discovery.genre_filter_mode, GenreFilterMode::Whitelist);
    assert!(app.settings.is_dirty());
    assert_eq!(
        genre_effects(&app),
        vec![(set(&["rock", "jazz"]), GenreFilterMode::Whitelist)]
    );

    // The applied filter waits, once, for discovery to take it.
    app.process_pending_effects();
    assert!(app.pending_effects.is_empty());
    assert_eq!(
        app.take_genre_filter_request(),
        Some((set(&["rock", "jazz"]), GenreFilterMode::Whitelist))
    );
    assert_eq!(app.take_genre_filter_request(), None);
    drop(app);

    // The row shows the saved filter.
    let rendered = render_open_settings(&app_state, 120, 24);
    assert!(rendered.contains("whitelist: jazz, rock"), "{rendered}");
}

#[test]
fn the_genre_picker_says_a_change_only_reaches_new_albums() {
    let app_state = picker_app();
    open_genre_picker(&app_state);

    // Wide enough for one line.
    let rendered = render_open_settings(&app_state, 120, 30);
    assert!(rendered.contains(GENRE_FILTER_NOTE), "{rendered}");
    assert!(rendered.contains("mode: blacklist"), "{rendered}");

    // Narrower, the note wraps at a space instead of losing its end.
    let rendered = render_open_settings(&app_state, 80, 30);
    assert!(!rendered.contains('…'), "{rendered}");
    let note: Vec<&str> = rendered
        .lines()
        .filter(|line| {
            line.contains("Applies") || line.contains("queued") || line.contains("unchanged")
        })
        .map(|line| line.trim_matches(|ch: char| ch == '│' || ch.is_whitespace()))
        .collect();
    assert_eq!(note.join(" "), GENRE_FILTER_NOTE, "{rendered}");
    assert!(rendered.contains("mode: blacklist"), "{rendered}");
}

#[test]
fn a_narrow_short_picker_clips_the_note_before_the_list() {
    let app_state = picker_app();
    open_genre_picker(&app_state);
    let rendered = render_open_settings(&app_state, 40, 8);
    assert!(rendered.contains("Applies"), "{rendered}");
    assert!(rendered.contains('…'), "the cut is marked: {rendered}");
    assert!(rendered.contains("mode: blacklist"), "{rendered}");
    assert!(rendered.contains("all genres"), "{rendered}");
}

#[test]
fn wrapping_breaks_at_spaces_and_clips_long_words() {
    assert_eq!(wrap_to_width("one two three", 7), ["one two", "three"]);
    assert_eq!(wrap_to_width("one two three", 3), ["one", "two", "th…"]);
    assert_eq!(wrap_to_width("one", 0), Vec::<String>::new());
}

#[test]
fn esc_drops_the_genre_draft() {
    let app_state = picker_app();
    app_state
        .lock()
        .unwrap()
        .settings
        .current
        .discovery
        .genre_filters = set(&["metal"]);
    open_genre_picker(&app_state);
    press(
        &app_state,
        &[
            KeyCode::Enter,
            KeyCode::Down,
            KeyCode::Char(' '),
            KeyCode::Esc,
        ],
    );

    let app = app_state.lock().unwrap();
    assert!(app.settings_picker.is_none());
    let discovery = &app.settings.current.discovery;
    assert_eq!(discovery.genre_filters, set(&["metal"]));
    assert_eq!(discovery.genre_filter_mode, GenreFilterMode::Blacklist);
    assert!(!app.settings.is_dirty());
    assert!(genre_effects(&app).is_empty());
}

#[test]
fn pickers_render_at_every_size_without_panicking() {
    for open in [open_output_picker, open_genre_picker] {
        let app_state = picker_app();
        open(&app_state);
        let app = app_state.lock().unwrap();
        for width in [1u16, 20, 24, 30, 46, 58, 80, 200] {
            for height in [1u16, 6, 7, 8, 9, 24, 60] {
                let _ = render_settings_to_buffer(&app, width, height, None);
            }
        }
    }
}

fn output_candidate(
    generation: u64,
    resolved: &str,
    status: crate::audio_manager::AudioOutputStatus,
) -> crate::audio_manager::OutputCandidate {
    let mut candidate = crate::audio_manager::OutputCandidate::test_candidate();
    candidate.generation = generation;
    candidate.resolved_device = resolved.to_string();
    candidate.status = status;
    candidate
}

/// A snapshot whose request was accepted, with `active` playing.
fn settled_snapshot(
    desired: Option<&str>,
    active: Option<crate::audio_manager::OutputCandidate>,
    status: crate::audio_manager::AudioOutputStatus,
) -> crate::audio_manager::AudioSnapshot {
    let generation = active.as_ref().map_or(1, |active| active.generation);
    crate::audio_manager::AudioSnapshot {
        revision: 1,
        request_generation: generation,
        active_generation: if active.is_some() { generation } else { 0 },
        desired_device: desired.map(str::to_string),
        status,
        active,
        candidate: None,
        candidate_status: None,
    }
}

#[test]
fn output_status_reads_each_manager_state() {
    use crate::audio_manager::AudioOutputStatus as Manager;

    // A named device that opened is active, without repeating its name:
    // the device row above already shows it.
    let snapshot = settled_snapshot(
        Some("Headset"),
        Some(output_candidate(2, "Headset", Manager::Stable)),
        Manager::Stable,
    );
    assert_eq!(
        OutputStatus::from_snapshot(&snapshot),
        OutputStatus::Active {
            default_device: None
        }
    );

    // The system default names what it resolved to.
    let snapshot = settled_snapshot(
        None,
        Some(output_candidate(2, "Speakers", Manager::Stable)),
        Manager::Stable,
    );
    assert_eq!(
        OutputStatus::from_snapshot(&snapshot),
        OutputStatus::Active {
            default_device: Some("Speakers".into())
        }
    );

    // Fallback names the device actually playing, not the saved one.
    let snapshot = settled_snapshot(
        Some("Headset"),
        Some(output_candidate(2, "Speakers", Manager::DegradedFallback)),
        Manager::DegradedFallback,
    );
    assert_eq!(
        OutputStatus::from_snapshot(&snapshot),
        OutputStatus::Fallback {
            playing: "Speakers".into()
        }
    );

    // Nothing accepted yet and nothing failed: still connecting.
    let mut snapshot = settled_snapshot(Some("Headset"), None, Manager::Reconfiguring);
    snapshot.candidate_status = Some(Manager::Reconfiguring);
    assert_eq!(
        OutputStatus::from_snapshot(&snapshot),
        OutputStatus::Connecting
    );

    // Nothing playing and the request failed.
    let mut snapshot = settled_snapshot(Some("Headset"), None, Manager::Failed("gone".into()));
    snapshot.candidate_status = Some(Manager::Failed("gone".into()));
    assert_eq!(
        OutputStatus::from_snapshot(&snapshot),
        OutputStatus::Failed { still_on: None }
    );

    // Nothing playing, nothing failed, nothing opening.
    let mut snapshot = settled_snapshot(None, None, Manager::Stable);
    snapshot.request_generation = 0;
    assert_eq!(
        OutputStatus::from_snapshot(&snapshot),
        OutputStatus::Unavailable
    );
}

/// While a newer request is outstanding, the accepted output is not what was
/// asked for, so it must never read as active.
#[test]
fn output_status_does_not_call_a_pending_request_active() {
    use crate::audio_manager::AudioOutputStatus as Manager;

    let mut snapshot = settled_snapshot(
        Some("Headset"),
        Some(output_candidate(2, "Speakers", Manager::Stable)),
        Manager::Stable,
    );
    snapshot.request_generation = 3;
    snapshot.candidate_status = Some(Manager::Reconfiguring);
    assert_eq!(
        OutputStatus::from_snapshot(&snapshot),
        OutputStatus::Switching
    );

    // An opened but not yet accepted candidate is still a switch in progress.
    snapshot.candidate = Some(output_candidate(3, "Headset", Manager::Stable));
    snapshot.candidate_status = Some(Manager::Stable);
    assert_eq!(
        OutputStatus::from_snapshot(&snapshot),
        OutputStatus::Switching
    );

    // A failed switch says so, and names the output that kept playing.
    snapshot.candidate = None;
    snapshot.candidate_status = Some(Manager::Failed("busy".into()));
    assert_eq!(
        OutputStatus::from_snapshot(&snapshot),
        OutputStatus::Failed {
            still_on: Some("Speakers".into())
        }
    );
}

#[test]
fn output_status_keeps_failure_distinct_from_fallback() {
    let fallback = OutputStatus::Fallback {
        playing: "Speakers".into(),
    };
    let failed = OutputStatus::Failed { still_on: None };
    let unavailable = OutputStatus::Unavailable;

    assert_eq!(fallback.keyword(), "fallback");
    assert_eq!(failed.keyword(), "failed");
    assert_eq!(unavailable.keyword(), "unavailable");
    assert_ne!(fallback.color(), failed.color());
    assert_eq!(failed.color(), Color::Red);
    assert_eq!(unavailable.color(), Color::Red);
    assert_eq!(fallback.detail(), " to Speakers");
    assert_eq!(failed.detail(), "");
}

fn render_audio_settings(status: Option<OutputStatus>, width: u16, height: u16) -> String {
    let mut app = test_app();
    app.settings.current.audio.output_device = Some("Headset".into());
    app.settings_visible = true;
    app.output_status = status;
    buffer_to_string(&render_settings_to_buffer(&app, width, height, None))
}

#[test]
fn audio_settings_show_the_output_status_under_the_options() {
    let rendered = render_audio_settings(
        Some(OutputStatus::Fallback {
            playing: "Speakers".into(),
        }),
        80,
        24,
    );
    assert!(rendered.contains("output status"), "{rendered}");
    assert!(rendered.contains("fallback to Speakers"), "{rendered}");
    // The saved device is still shown as the selection, on its own row.
    let device_row = rendered
        .lines()
        .position(|line| line.contains("output device"))
        .unwrap();
    let status_row = rendered
        .lines()
        .position(|line| line.contains("output status"))
        .unwrap();
    let volume_row = rendered
        .lines()
        .position(|line| line.contains("master volume"))
        .unwrap();
    assert!(rendered
        .lines()
        .nth(device_row)
        .unwrap()
        .contains("Headset"));
    assert!(status_row > volume_row, "{rendered}");

    // The status value starts in the same column as the option values.
    let lines: Vec<&str> = rendered.lines().collect();
    // In characters, not bytes: the cursor glyph is wider than one byte.
    let value_column = |line: &str, value: &str| line[..line.find(value).unwrap()].chars().count();
    assert_eq!(
        value_column(lines[device_row], "Headset"),
        value_column(lines[status_row], "fallback"),
        "{rendered}"
    );
}

#[test]
fn output_status_is_hidden_without_a_manager_or_outside_audio() {
    let rendered = render_audio_settings(None, 80, 24);
    assert!(!rendered.contains("output status"), "{rendered}");

    let app_state = Arc::new(Mutex::new(test_app()));
    app_state.lock().unwrap().output_status = Some(OutputStatus::Unavailable);
    press(&app_state, &[KeyCode::Char('s')]);
    press(&app_state, &[KeyCode::Down]);
    let rendered = {
        let app = app_state.lock().unwrap();
        buffer_to_string(&render_settings_to_buffer(&app, 80, 24, None))
    };
    assert!(rendered.contains("artwork mode"), "{rendered}");
    assert!(!rendered.contains("output status"), "{rendered}");
}

/// On a narrow panel the device name is clipped and the keyword survives.
#[test]
fn narrow_output_status_keeps_its_keyword() {
    let app_state = Arc::new(Mutex::new(test_app()));
    app_state.lock().unwrap().output_status = Some(OutputStatus::Fallback {
        playing: "USB Audio Interface With A Very Long Name".into(),
    });
    press(&app_state, &[KeyCode::Char('s')]);
    press(&app_state, &[KeyCode::Right]);
    let rendered = {
        let app = app_state.lock().unwrap();
        buffer_to_string(&render_settings_to_buffer(&app, 46, 14, None))
    };
    assert!(rendered.contains("fallback"), "{rendered}");
    assert!(!rendered.contains("Very Long Name"), "{rendered}");
    assert!(rendered.contains('…'), "{rendered}");
}

/// The status line only takes rows the options do not need.
#[test]
fn short_panels_drop_the_status_before_any_option() {
    let rendered = render_audio_settings(Some(OutputStatus::Unavailable), 80, 7);
    assert!(rendered.contains("output device"), "{rendered}");
    assert!(rendered.contains("master volume"), "{rendered}");
}

#[test]
fn output_status_follows_published_snapshots() {
    use crate::audio_manager::AudioOutputStatus as Manager;

    let (output_tx, output_rx) = tokio::sync::watch::channel(settled_snapshot(
        Some("Headset"),
        None,
        Manager::Reconfiguring,
    ));
    let mut app = test_app();
    app.watch_output(output_rx);
    assert_eq!(app.output_status, Some(OutputStatus::Connecting));

    output_tx.send_replace(settled_snapshot(
        Some("Headset"),
        Some(output_candidate(1, "Headset", Manager::Stable)),
        Manager::Stable,
    ));
    app.process_pending_effects();
    assert_eq!(
        app.output_status,
        Some(OutputStatus::Active {
            default_device: None
        })
    );

    // A dropped manager reads as unavailable, not as the last good state.
    drop(output_tx);
    app.process_pending_effects();
    assert_eq!(app.output_status, Some(OutputStatus::Unavailable));
}

#[test]
fn output_status_renders_at_every_size_without_panicking() {
    let status = OutputStatus::Failed {
        still_on: Some("Speakers".into()),
    };
    for width in [1u16, 20, 24, 30, 46, 58, 80, 200] {
        for height in [1u16, 6, 7, 8, 9, 24] {
            let _ = render_audio_settings(Some(status.clone()), width, height);
        }
    }
}

// Runtime application of the visual and observability settings. These go
// through `plan_frame`, `snapshot`, and `draw_player`, the same steps `run`
// takes, so they check what reaches the screen rather than the saved value.

const COVER_A: &str = "test://cover-a";
const COVER_B: &str = "test://cover-b";

fn app_with_cover(url: Option<&str>) -> TuiApp {
    let mut app = app_playing("Song A");
    app.current_track.album_art_url = url.map(Into::into);
    app
}

/// Open the settings panel and drive it to the detail row given by
/// `category` and `option`, both counted from zero.
///
/// The panel remembers its cursor across reopening, so it is reset first
/// to make the key path the same every time.
fn open_settings_row(app_state: &Arc<Mutex<TuiApp>>, category: usize, option: usize) {
    {
        let mut app = app_state.lock().unwrap();
        app.settings_visible = false;
        app.settings_view = SettingsView::default();
    }
    press(app_state, &[KeyCode::Char('s')]);
    press(app_state, &vec![KeyCode::Down; category]);
    press(app_state, &[KeyCode::Right]);
    press(app_state, &vec![KeyCode::Down; option]);
}

/// Plan and draw one frame the way `run` does, after applying any effects
/// the last key presses queued.
fn render_player(
    app: &mut TuiApp,
    art: &mut AlbumArt,
    width: u16,
    height: u16,
) -> (LayoutPlan, ratatui::buffer::Buffer) {
    let _phase_guard = TestDiscoveryPhaseGuard::new(crate::discovery::DiscoveryPhase::Ready);
    let layout = app.plan_frame(Rect::new(0, 0, width, height));
    let snap = app.snapshot();
    let (background, foreground) = layout.art_targets();
    art.sync(
        snap.current_track.album_art_url.as_deref(),
        background,
        foreground,
    );
    let nav = track_snapshot(&snap.current_track.name);
    let metrics = sample_metrics();
    let log_buffer = LogBuffer::new();
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| {
            draw_player(
                frame,
                &snap,
                &layout,
                art,
                Some(&nav),
                &metrics,
                &log_buffer,
            )
        })
        .unwrap();
    (layout, terminal.backend().buffer().clone())
}

fn plan_with_artwork(width: u16, height: u16, artwork: ArtworkMode) -> LayoutPlan {
    LayoutPlan::new(
        Rect::new(0, 0, width, height),
        LogVisibilityMode::Manual,
        false,
        artwork,
    )
    .0
}

#[test]
fn auto_artwork_keeps_the_adaptive_layout() {
    for width in 0..=160u16 {
        for height in 0..=40u16 {
            assert_eq!(
                plan_with_artwork(width, height, ArtworkMode::Auto).mode,
                plan_no_logs(width, height).mode,
                "{width}x{height}: auto must match the adaptive choice"
            );
        }
    }
}

#[test]
fn immersive_artwork_forces_the_full_frame_cover_where_art_fits() {
    // 80x14 and the letterbox are compact under auto.
    for (width, height) in [(80u16, 14u16), (300, 12), (100, 30)] {
        let layout = plan_with_artwork(width, height, ArtworkMode::Immersive);
        assert_eq!(layout.mode, LayoutMode::Background, "{width}x{height}");
        assert_eq!(
            layout.art_targets(),
            (Some(Size::new(width, height)), None),
            "{width}x{height}: one full-frame background target"
        );
    }
    // Too narrow or too short for any cover.
    for (width, height) in [(40u16, 30u16), (100, 6)] {
        let layout = plan_with_artwork(width, height, ArtworkMode::Immersive);
        assert_eq!(layout.mode, LayoutMode::Compact, "{width}x{height}");
        assert_eq!(layout.art_targets(), (None, None));
    }
}

#[test]
fn sidebar_artwork_opts_into_the_side_cover_and_keeps_text_readable() {
    for (width, height) in [(100u16, 16u16), (100, 30), (52, 10), (300, 12)] {
        let layout = plan_with_artwork(width, height, ArtworkMode::SideBar);
        assert_eq!(layout.mode, LayoutMode::SideBySide, "{width}x{height}");
        let art = layout.art_area.expect("sidebar plans a cover strip");
        assert_eq!(layout.background_area, None);
        assert_eq!(
            layout.art_targets(),
            (None, Some(Size::new(art.width, art.height)))
        );
        assert!(
            layout.text_area.width >= SIDEBAR_MIN_TEXT_WIDTH,
            "{width}x{height}: only {} text columns",
            layout.text_area.width
        );
        assert!(
            art.right() < layout.text_area.x,
            "the strip sits left of the text"
        );
    }
    for (width, height) in [(49u16, 30u16), (100, 6)] {
        let layout = plan_with_artwork(width, height, ArtworkMode::SideBar);
        assert_eq!(
            layout.mode,
            LayoutMode::Compact,
            "{width}x{height} falls back"
        );
        assert_eq!(layout.text_area.width, layout.content.width);
    }
}

#[test]
fn hidden_artwork_never_plans_a_cover() {
    for width in 0..=160u16 {
        for height in 0..=40u16 {
            let layout = plan_with_artwork(width, height, ArtworkMode::Hidden);
            assert_eq!(layout.mode, LayoutMode::Compact, "{width}x{height}");
            assert_eq!(layout.art_targets(), (None, None), "{width}x{height}");
        }
    }
}

#[test]
fn every_artwork_mode_produces_a_sane_plan() {
    let modes = [
        ArtworkMode::Auto,
        ArtworkMode::Immersive,
        ArtworkMode::SideBar,
        ArtworkMode::Hidden,
    ];
    for artwork in modes {
        for width in 0..=140u16 {
            for height in 0..=44u16 {
                let frame = Rect::new(0, 0, width, height);
                let (layout, _) = LayoutPlan::new(frame, LogVisibilityMode::Auto, true, artwork);
                for area in [layout.background_area, layout.art_area]
                    .into_iter()
                    .flatten()
                {
                    assert!(area.width > 0 && area.height > 0);
                    assert_eq!(frame.union(area), frame, "{artwork:?} {width}x{height}");
                }
                if width > 0 && height > 0 && !layout.single_line {
                    assert!(
                        layout.text_area.width > 0 && layout.text_area.height > 0,
                        "{artwork:?} {width}x{height}: text area collapsed"
                    );
                }
            }
        }
    }
}

#[test]
fn hidden_artwork_sends_no_art_request_and_drops_art_colors() {
    let app_state = Arc::new(Mutex::new(app_with_cover(Some(COVER_A))));
    // Visuals -> artwork mode; three steps from auto lands on hidden.
    open_settings_row(&app_state, 1, 0);
    press(
        &app_state,
        &[KeyCode::Enter, KeyCode::Enter, KeyCode::Enter],
    );
    press(&app_state, &[KeyCode::Esc, KeyCode::Esc]);
    let mut app = app_state.lock().unwrap();
    assert_eq!(
        app.settings.current.visuals.artwork_mode,
        ArtworkMode::Hidden
    );

    let mut art = AlbumArt::new();
    let (layout, buffer) = render_player(&mut app, &mut art, 100, 30);
    assert!(!layout.shows_art());
    assert!(
        !art.is_loading(),
        "no targets means no request was sent to the art worker"
    );
    assert!(art.background_image().is_none() && art.foreground_image().is_none());

    // With art-derived colors and no cover on screen, the chrome keeps its
    // neutral fallbacks even though the track has a cover URL.
    let snap = app.snapshot();
    assert_eq!(snap.palette(&art), None);
    assert_eq!(row_fg_for_text(&buffer, "Song A"), Some(Color::White));
    let text = buffer_to_string(&buffer);
    assert!(
        !text.contains("cover  "),
        "no cover status text when hidden"
    );
}

#[test]
fn art_derived_palette_follows_the_cover_and_fixed_does_not() {
    let mut art = AlbumArt::new();
    let mut palettes = Vec::new();
    for url in [COVER_A, COVER_B] {
        let mut app = app_with_cover(Some(url));
        let (_, buffer) = render_player(&mut app, &mut art, 100, 30);
        let palette = app
            .snapshot()
            .palette(&art)
            .expect("cover URL gives a palette");
        assert_eq!(
            row_fg_for_text(&buffer, "Song A"),
            Some(palette.bright),
            "the title is drawn in the art-derived palette"
        );
        palettes.push(palette);
    }
    assert_ne!(
        palettes[0], palettes[1],
        "art-derived colors track the cover"
    );

    let mut no_cover = app_with_cover(None);
    render_player(&mut no_cover, &mut art, 100, 30);
    assert_eq!(no_cover.snapshot().palette(&art), None);
}

#[test]
fn fixed_palette_is_the_same_for_every_cover_and_without_one() {
    let fixed = ArtPalette::fixed_theme();
    let mut art = AlbumArt::new();
    for url in [Some(COVER_A), Some(COVER_B), None] {
        for artwork in [ArtworkMode::Auto, ArtworkMode::Hidden] {
            let mut app = app_with_cover(url);
            app.settings.current.visuals.palette_mode = PaletteMode::Fixed;
            app.settings.current.visuals.artwork_mode = artwork;
            let (_, buffer) = render_player(&mut app, &mut art, 100, 30);
            assert_eq!(
                app.snapshot().palette(&art),
                Some(fixed),
                "{url:?} {artwork:?}"
            );
            assert_eq!(row_fg_for_text(&buffer, "Song A"), Some(fixed.bright));
            assert_eq!(
                row_fg_for_text(&buffer, "playing"),
                Some(Color::Green),
                "status stays semantic under the fixed palette"
            );
        }
    }
}

#[test]
fn fixed_theme_is_stable_and_keeps_its_roles_apart() {
    let fixed = ArtPalette::fixed_theme();
    assert_eq!(fixed, ArtPalette::fixed_theme());
    let roles = [fixed.primary, fixed.secondary, fixed.muted, fixed.bright];
    for (i, a) in roles.iter().enumerate() {
        assert!(matches!(a, Color::Rgb(..)), "roles are real RGB colors");
        for b in &roles[i + 1..] {
            assert_ne!(a, b, "fixed palette roles must stay distinct");
        }
    }
}

#[test]
fn artwork_and_palette_keys_change_the_next_frame() {
    let app_state = Arc::new(Mutex::new(app_with_cover(Some(COVER_A))));
    open_settings_row(&app_state, 1, 0);

    let mode_after = |presses: usize, width: u16, height: u16| {
        press(&app_state, &vec![KeyCode::Enter; presses]);
        let mut app = app_state.lock().unwrap();
        app.plan_frame(Rect::new(0, 0, width, height)).mode
    };
    // 80x14 is compact under auto and immersive when forced.
    assert_eq!(mode_after(0, 80, 14), LayoutMode::Compact);
    assert_eq!(mode_after(1, 80, 14), LayoutMode::Background);
    assert_eq!(mode_after(1, 100, 16), LayoutMode::SideBySide);
    assert_eq!(mode_after(1, 100, 30), LayoutMode::Compact);
    assert_eq!(mode_after(1, 100, 30), LayoutMode::Background);

    // Palette mode is the next row.
    press(&app_state, &[KeyCode::Down, KeyCode::Enter]);
    let art = AlbumArt::new();
    let mut app = app_state.lock().unwrap();
    app.plan_frame(Rect::new(0, 0, 100, 30));
    assert_eq!(
        app.snapshot().palette(&art),
        Some(ArtPalette::fixed_theme())
    );
    drop(app);
    press(&app_state, &[KeyCode::Enter]);
    let mut app = app_state.lock().unwrap();
    app.plan_frame(Rect::new(0, 0, 100, 30));
    assert_eq!(app.snapshot().palette(&art), Some(art.display_palette()));
}

#[test]
fn startup_settings_seed_the_runtime_view() {
    let mut settings = crate::settings::SettingsHandler::fallback();
    settings.current.observability.auto_show_logs = false;
    settings.current.observability.auto_show_stats = false;
    settings.current.visuals.artwork_mode = ArtworkMode::Hidden;
    settings.current.visuals.palette_mode = PaletteMode::Fixed;
    let mut app = TuiApp::new(settings);
    app.is_paused = false;
    app.current_track = app_with_cover(Some(COVER_A)).current_track;

    let mut art = AlbumArt::new();
    let (layout, buffer) = render_player(&mut app, &mut art, 140, 30);
    assert!(layout.logs.is_none() && !app.logs_visible);
    assert!(app.log_mode == LogVisibilityMode::Auto);
    assert!(
        !buffer_to_string(&buffer).contains("URLs:"),
        "stats start hidden"
    );
    assert_eq!(layout.mode, LayoutMode::Compact);
    assert_eq!(
        app.snapshot().palette(&art),
        Some(ArtPalette::fixed_theme())
    );

    // Defaults show both, matching the previous behavior.
    let mut app = app_with_cover(Some(COVER_A));
    let (layout, buffer) = render_player(&mut app, &mut art, 140, 30);
    assert!(layout.logs.is_some() && app.logs_visible);
    assert!(buffer_to_string(&buffer).contains("URLs:"));
}

#[test]
fn auto_show_keys_apply_to_the_next_frame() {
    let app_state = Arc::new(Mutex::new(app_with_cover(None)));
    let mut art = AlbumArt::new();
    // Observability -> auto show logs, then auto show stats.
    open_settings_row(&app_state, 3, 0);
    press(&app_state, &[KeyCode::Char(' ')]);
    press(&app_state, &[KeyCode::Down, KeyCode::Char(' ')]);
    press(&app_state, &[KeyCode::Esc, KeyCode::Esc]);

    let mut app = app_state.lock().unwrap();
    let (layout, buffer) = render_player(&mut app, &mut art, 140, 30);
    assert!(layout.logs.is_none(), "logs follow the new default");
    assert!(!app.metrics_visible);
    assert!(!buffer_to_string(&buffer).contains("URLs:"));
    drop(app);

    open_settings_row(&app_state, 3, 0);
    press(&app_state, &[KeyCode::Char(' ')]);
    press(&app_state, &[KeyCode::Down, KeyCode::Char(' ')]);
    let mut app = app_state.lock().unwrap();
    let (layout, buffer) = render_player(&mut app, &mut art, 140, 30);
    assert!(layout.logs.is_some());
    assert!(app.metrics_visible);
    assert!(buffer_to_string(&buffer).contains("URLs:"));
}

#[test]
fn manual_log_and_metric_keys_override_without_changing_the_setting() {
    let app_state = Arc::new(Mutex::new(app_with_cover(None)));
    press(&app_state, &[KeyCode::Char('l'), KeyCode::Char('m')]);
    {
        let mut app = app_state.lock().unwrap();
        let layout = app.plan_frame(Rect::new(0, 0, 140, 30));
        assert!(layout.logs.is_none() && !app.metrics_visible);
        assert!(app.log_mode == LogVisibilityMode::Manual);
        let observability = &app.settings.current.observability;
        assert!(observability.auto_show_logs && observability.auto_show_stats);
        assert!(!app.settings.is_dirty(), "l and m are not saved");
    }

    // A manual `l` shows logs even where auto would not have room.
    press(&app_state, &[KeyCode::Char('l')]);
    {
        let mut app = app_state.lock().unwrap();
        assert!(app.plan_frame(Rect::new(0, 0, 80, 10)).logs.is_some());
    }

    // Changing the setting replaces the override with the new default.
    open_settings_row(&app_state, 3, 0);
    press(&app_state, &[KeyCode::Char(' ')]);
    let mut app = app_state.lock().unwrap();
    assert!(app.plan_frame(Rect::new(0, 0, 80, 10)).logs.is_none());
    assert!(app.log_mode == LogVisibilityMode::Auto);
    assert!(!app.logs_enabled);
}

/// The help row of a rendered player frame, as a string.
fn help_row(width: u16, height: u16) -> String {
    let mut app = app_playing("Song A");
    let mut art = AlbumArt::new();
    let (layout, buffer) = render_player(&mut app, &mut art, width, height);
    let help = layout.help.expect("this frame has a help row");
    (0..buffer.area().width)
        .map(|x| buffer[(x, help.y)].symbol())
        .collect::<String>()
        .trim_end()
        .to_string()
}

#[test]
fn the_help_line_advertises_settings() {
    let row = help_row(140, 30);
    assert!(row.contains("s settings"), "help row: {row:?}");
    for hint in ["p play/pause", "n next", "b prev", "q quit", "l "] {
        assert!(row.contains(hint), "{hint:?} missing from {row:?}");
    }
}

#[test]
fn a_narrow_help_line_keeps_settings_and_the_core_keys() {
    // An 80 column terminal is the common case, and must still show every
    // key, shortening labels rather than dropping one.
    let row = help_row(80, 24);
    for hint in ["p ", "←/→ ", "n ", "b ", "s settings", "l ", "q "] {
        assert!(row.contains(hint), "{hint:?} missing from {row:?}");
    }

    // Narrower, seeking goes first and the core keys stay.
    let row = help_row(52, 24);
    for hint in ["p ", "n ", "b ", "s settings", "q "] {
        assert!(row.contains(hint), "{hint:?} missing from {row:?}");
    }
}

#[test]
fn the_help_line_fits_and_drops_settings_last() {
    let order = |segments: &[HelpSegment]| -> Vec<&'static str> {
        segments.iter().map(|segment| segment.key).collect()
    };
    let mut previous = 0;
    for width in 0..=160u16 {
        let (segments, compact) = help_fit(true, width);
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
            .join(if compact {
                HELP_SEPARATOR_COMPACT
            } else {
                HELP_SEPARATOR
            });
        let keys = order(&segments);
        if !keys.is_empty() {
            assert!(text_width(&text) <= width, "{width}: {text:?} overflows");
        }
        assert!(
            keys.len() >= previous,
            "{width}: a wider row must not lose a key"
        );
        previous = keys.len();
        if !keys.is_empty() && width >= 10 {
            assert!(keys.contains(&"s"), "{width}: settings dropped first");
        }
        if keys.len() >= 5 {
            for key in ["p", "n", "b", "s", "q"] {
                assert!(keys.contains(&key), "{width}: {key} dropped too early");
            }
        }
    }
}

fn app_playing_with_tags(name: &str, genre: Option<&str>, secondary_tag: Option<&str>) -> TuiApp {
    let mut app = app_playing(name);
    app.current_track.genre = genre.map(Into::into);
    app.current_track.secondary_tag = secondary_tag.map(Into::into);
    app
}

/// Logical text on row `y`, advancing past the trailing continuation cell
/// that ratatui leaves after width-2 glyphs (emoji and CJK).
fn buffer_row_text(buffer: &ratatui::buffer::Buffer, y: u16) -> String {
    let width = buffer.area().width;
    let mut out = String::new();
    let mut x = 0u16;
    while x < width {
        let sym = buffer[(x, y)].symbol();
        out.push_str(sym);
        let step = text_width(sym).max(1);
        x = x.saturating_add(step);
    }
    out
}

fn logical_row_index_for_text(buffer: &ratatui::buffer::Buffer, needle: &str) -> Option<u16> {
    (0..buffer.area().height).find(|&y| buffer_row_text(buffer, y).contains(needle))
}

fn render_player_with_nav(
    app: &mut TuiApp,
    art: &mut AlbumArt,
    nav: Option<&crate::discovery::NavigationSnapshot>,
    width: u16,
    height: u16,
) -> (LayoutPlan, ratatui::buffer::Buffer) {
    let _phase_guard = TestDiscoveryPhaseGuard::new(crate::discovery::DiscoveryPhase::Ready);
    let layout = app.plan_frame(Rect::new(0, 0, width, height));
    let snap = app.snapshot();
    let (background, foreground) = layout.art_targets();
    art.sync(
        snap.current_track.album_art_url.as_deref(),
        background,
        foreground,
    );
    let metrics = sample_metrics();
    let log_buffer = LogBuffer::new();
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| {
            draw_player(frame, &snap, &layout, art, nav, &metrics, &log_buffer);
        })
        .unwrap();
    (layout, terminal.backend().buffer().clone())
}

fn seek_track_width_for_frame(snap: &TuiFrame, seek_width: u16) -> u16 {
    let label = match snap.duration {
        Some(duration) if !duration.is_zero() => format!(
            "{} / {}",
            format_duration(snap.position),
            format_duration(duration)
        ),
        _ => format_duration(snap.position),
    };
    let bar_width = seek_width.saturating_sub(label.len() as u16 + 2);
    if bar_width > 0 {
        bar_width + 1
    } else {
        0
    }
}

fn changed_cells(a: &ratatui::buffer::Buffer, b: &ratatui::buffer::Buffer) -> Vec<(u16, u16)> {
    let area = a.area();
    let mut out = Vec::new();
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            if a[(x, y)] != b[(x, y)] {
                out.push((x, y));
            }
        }
    }
    out
}

fn region_has_changes(
    rect: Option<Rect>,
    a: &ratatui::buffer::Buffer,
    b: &ratatui::buffer::Buffer,
) -> bool {
    let Some(rect) = rect else {
        return false;
    };
    for y in rect.y..rect.bottom() {
        for x in rect.x..rect.right() {
            if a[(x, y)] != b[(x, y)] {
                return true;
            }
        }
    }
    false
}

#[test]
fn reactive_render_confines_changes_to_intended_chrome_across_layouts() {
    let full_cues = crate::reactive::Cues {
        bands: [0.85, 0.72, 0.78],
        onset: 0.88,
        beat: 0.80,
        bass: 0.90,
        harmony: 0.82,
        pitch_class: Some(9),
        ..Default::default()
    };
    let bands_cues = crate::reactive::Cues {
        bands: [0.85, 0.75, 0.80],
        ..Default::default()
    };

    let modes = [
        (
            ArtworkMode::Immersive,
            LayoutMode::Background,
            100,
            24,
            false,
        ),
        (
            ArtworkMode::Immersive,
            LayoutMode::Background,
            100,
            24,
            true,
        ),
        (ArtworkMode::SideBar, LayoutMode::SideBySide, 100, 24, false),
        (ArtworkMode::Hidden, LayoutMode::Compact, 100, 24, false),
        (ArtworkMode::Hidden, LayoutMode::Compact, 28, 12, false),
    ];

    for (artwork_mode, expected_layout, width, height, logs_enabled) in modes {
        for (reactive_mode, cues) in [
            (ReactiveMode::Enhanced, full_cues),
            (ReactiveMode::Bands, bands_cues),
        ] {
            let mut app =
                app_playing_with_tags("Midnight Sun", Some("Electronic"), Some("synthwave"));
            app.settings.current.visuals.palette_mode = PaletteMode::Fixed;
            app.settings.current.visuals.artwork_mode = artwork_mode;
            app.position = Duration::from_secs(60);
            app.duration = Some(Duration::from_secs(180));
            app.log_mode = LogVisibilityMode::Manual;
            app.logs_enabled = logs_enabled;
            let mut art = AlbumArt::new();

            app.settings.current.visuals.reactive = ReactiveMode::Off;
            let (layout, off) = render_player(&mut app, &mut art, width, height);
            assert_eq!(layout.mode, expected_layout);

            app.settings.current.visuals.reactive = reactive_mode;
            app.update_reactive_cues(cues);
            let (active_layout, active) = render_player(&mut app, &mut art, width, height);
            assert_eq!(active_layout.mode, expected_layout);

            let divider_y = logical_row_index_for_text(&off, "────");
            let seek_track_width = seek_track_width_for_frame(&app.snapshot(), layout.seek.width);
            let regions = reactive::ReactiveRegions::plan(
                Rect::new(0, 0, width, height),
                &layout,
                divider_y,
                seek_track_width,
            );

            let diffs = changed_cells(&off, &active);
            assert!(
                !diffs.is_empty(),
                "{artwork_mode:?}/{reactive_mode:?}/{width}x{height} should visibly react"
            );
            for (x, y) in &diffs {
                assert!(
                    regions.contains(*x, *y),
                    "{artwork_mode:?}/{reactive_mode:?}/{width}x{height} changed unexpected cell ({x}, {y})"
                );
            }

            // Background colors never flash or recolor anywhere in the frame.
            for y in 0..height {
                for x in 0..width {
                    assert_eq!(
                        off[(x, y)].bg,
                        active[(x, y)].bg,
                        "{artwork_mode:?}/{width}x{height} changed bg at ({x}, {y})"
                    );
                }
            }

            // Every mode reacts on the divider and seek track only.
            assert!(region_has_changes(regions.divider, &off, &active));
            assert!(region_has_changes(regions.seek_track, &off, &active));

            // The outer 1-column terminal padding stays clean on every row.
            for y in 0..height {
                assert_eq!(off[(0, y)], active[(0, y)], "left padding at row {y}");
                assert_eq!(
                    off[(width - 1, y)],
                    active[(width - 1, y)],
                    "right padding at row {y}"
                );
            }

            match expected_layout {
                LayoutMode::SideBySide => {
                    assert!(region_has_changes(regions.sidebar_spine, &off, &active));
                    // Cover artwork area itself stays completely untouched.
                    let art_rect = layout.art_area.expect("sidebar art area");
                    assert!(!region_has_changes(Some(art_rect), &off, &active));
                }
                LayoutMode::Background | LayoutMode::Compact => {
                    assert!(regions.sidebar_spine.is_none());
                }
            }

            // Duration label, queue current highlight, and header text stay untouched.
            let seek_text = buffer_row_text(&active, layout.seek.y);
            assert!(
                seek_text.contains("1:00 / 3:00"),
                "duration label must remain intact: {seek_text:?}"
            );
            assert_eq!(row_fg_for_text(&active, "1:00 / 3:00"), Some(Color::Gray));
            assert_eq!(
                row_fg_for_text(&active, "playing"),
                Some(Color::Green),
                "semantic status color stays fixed"
            );
            if width >= 40 && !logs_enabled {
                assert!(
                    logical_row_index_for_text(&active, "╚─ 🔊 Midnight Sun").is_some(),
                    "queue current highlight remains intact"
                );
            }
        }
    }
}

#[test]
fn reactive_render_stays_static_when_compact_paused_or_off() {
    let peak_cues = crate::reactive::Cues {
        bands: [1.0, 1.0, 1.0],
        onset: 1.0,
        beat: 1.0,
        bass: 1.0,
        harmony: 1.0,
        pitch_class: Some(4),
        ..Default::default()
    };

    let mut app = app_playing_with_tags("Midnight Sun", Some("Electronic"), Some("synthwave"));
    app.settings.current.visuals.palette_mode = PaletteMode::Fixed;
    app.settings.current.visuals.artwork_mode = ArtworkMode::Auto;
    app.position = Duration::from_secs(45);
    app.duration = Some(Duration::from_secs(180));
    let mut art = AlbumArt::new();

    // Compact / narrow / single-line sizes stay completely static.
    for (width, height) in [(10, 12), (11, 20), (80, 1), (80, 5)] {
        app.settings.current.visuals.reactive = ReactiveMode::Off;
        let (_, off) = render_player(&mut app, &mut art, width, height);
        app.settings.current.visuals.reactive = ReactiveMode::Enhanced;
        app.update_reactive_cues(peak_cues);
        let (_, active) = render_player(&mut app, &mut art, width, height);
        assert!(
            changed_cells(&off, &active).is_empty(),
            "expected static frame at {width}x{height}"
        );
    }

    // Roomy frame stays completely static when paused, off, or below floor.
    app.settings.current.visuals.reactive = ReactiveMode::Off;
    let (_, off) = render_player(&mut app, &mut art, 100, 24);

    app.update_paused(true);
    app.settings.current.visuals.reactive = ReactiveMode::Off;
    let (_, paused_off) = render_player(&mut app, &mut art, 100, 24);
    app.settings.current.visuals.reactive = ReactiveMode::Enhanced;
    app.update_reactive_cues(peak_cues);
    let (_, paused_active) = render_player(&mut app, &mut art, 100, 24);
    assert!(
        changed_cells(&paused_off, &paused_active).is_empty(),
        "paused frame must stay static even with active cues"
    );

    app.update_paused(false);
    app.update_reactive_cues(crate::reactive::Cues {
        bands: [0.05, 0.06, 0.04],
        ..Default::default()
    });
    let (_, quiet) = render_player(&mut app, &mut art, 100, 24);
    assert!(
        changed_cells(&off, &quiet).is_empty(),
        "below-floor cues must leave frame untouched"
    );
}

#[test]
fn reactive_render_distinguishes_bass_harmony_and_sharp_accents() {
    let mut app = app_playing_with_tags("Midnight Sun", Some("Electronic"), Some("synthwave"));
    app.settings.current.visuals.palette_mode = PaletteMode::Fixed;
    app.settings.current.visuals.artwork_mode = ArtworkMode::Immersive;
    app.position = Duration::from_secs(60);
    app.duration = Some(Duration::from_secs(180));
    let mut art = AlbumArt::new();

    app.settings.current.visuals.reactive = ReactiveMode::Off;
    let (layout, off) = render_player(&mut app, &mut art, 100, 24);
    let divider_y = logical_row_index_for_text(&off, "────");
    let regions = reactive::ReactiveRegions::plan(
        Rect::new(0, 0, 100, 24),
        &layout,
        divider_y,
        seek_track_width_for_frame(&app.snapshot(), layout.seek.width),
    );

    app.settings.current.visuals.reactive = ReactiveMode::Enhanced;

    let divider_row = divider_y.expect("divider row");
    let divider_text = |buf: &ratatui::buffer::Buffer| buffer_row_text(buf, divider_row);

    // 1. Bass-only: heavy center core on the divider plus elapsed seek surge.
    app.update_reactive_cues(crate::reactive::Cues {
        bands: [0.92, 0.0, 0.0],
        bass: 0.94,
        ..Default::default()
    });
    let (_, bass_buf) = render_player(&mut app, &mut art, 100, 24);
    assert!(region_has_changes(regions.divider, &off, &bass_buf));
    assert!(region_has_changes(regions.seek_track, &off, &bass_buf));
    assert!(
        divider_text(&bass_buf).contains('━'),
        "bass should draw a heavy center core on the divider"
    );
    assert!(!divider_text(&bass_buf).contains('═'));

    // 2. Harmony-only: double-line divider wings; pitch_class visibly shifts harmony color.
    app.update_reactive_cues(crate::reactive::Cues {
        bands: [0.0, 0.90, 0.0],
        harmony: 0.92,
        pitch_class: Some(0),
        ..Default::default()
    });
    let (_, harm_c) = render_player(&mut app, &mut art, 100, 24);
    assert!(region_has_changes(regions.divider, &off, &harm_c));
    assert!(divider_text(&harm_c).contains('═'));

    app.update_reactive_cues(crate::reactive::Cues {
        bands: [0.0, 0.90, 0.0],
        harmony: 0.92,
        pitch_class: Some(6),
        ..Default::default()
    });
    let (_, harm_fs) = render_player(&mut app, &mut art, 100, 24);
    assert!(
        region_has_changes(regions.divider, &harm_c, &harm_fs),
        "pitch_class should modulate divider harmony color"
    );

    // 3. Strike-only: divider beacons and playhead beacon; padding corners stay blank.
    app.update_reactive_cues(crate::reactive::Cues {
        bands: [0.0, 0.0, 0.90],
        onset: 0.95,
        beat: 0.90,
        ..Default::default()
    });
    let (_, strike_buf) = render_player(&mut app, &mut art, 100, 24);
    for (x, y) in [(0, 0), (99, 0), (0, 23), (99, 23)] {
        assert_eq!(strike_buf[(x, y)], off[(x, y)], "corner ({x}, {y})");
    }
    assert!(
        buffer_row_text(&strike_buf, layout.seek.y).contains('◆'),
        "sharp strike should ignite the seek playhead beacon"
    );
    assert!(
        buffer_row_text(&strike_buf, divider_y.unwrap()).contains('╋'),
        "sharp strike should ignite divider beacons"
    );

    // All three musical voices produce pairwise distinct visual outputs.
    assert!(!changed_cells(&bass_buf, &harm_c).is_empty());
    assert!(!changed_cells(&bass_buf, &strike_buf).is_empty());
    assert!(!changed_cells(&harm_c, &strike_buf).is_empty());
}

#[test]
fn reactive_render_keeps_settings_overlay_clean() {
    let mut app = app_playing_with_tags("Midnight Sun", Some("Electronic"), Some("synthwave"));
    app.settings.current.visuals.palette_mode = PaletteMode::Fixed;
    app.settings.current.visuals.artwork_mode = ArtworkMode::Immersive;
    app.toggle_settings();
    let mut art = AlbumArt::new();

    app.settings.current.visuals.reactive = ReactiveMode::Off;
    let (layout, off) = render_player(&mut app, &mut art, 100, 24);
    app.settings.current.visuals.reactive = ReactiveMode::Enhanced;
    app.update_reactive_cues(crate::reactive::Cues {
        bands: [0.9, 0.9, 0.9],
        onset: 0.95,
        beat: 0.9,
        bass: 0.95,
        harmony: 0.9,
        pitch_class: Some(3),
        ..Default::default()
    });
    let (_, active) = render_player(&mut app, &mut art, 100, 24);

    let overlay = settings_area(layout.content);
    assert!(
        !region_has_changes(Some(overlay), &off, &active),
        "settings overlay must remain completely clean above reactive chrome"
    );
    assert!(
        !region_has_changes(Some(Rect::new(0, 0, 1, 24)), &off, &active),
        "outer padding stays clean beside the overlay"
    );
}

#[test]
fn reactive_stems_isolated_quartet_quiet_vs_fallback_and_bounds() {
    // Poison all mix fields alongside `stems: Some(...)` to prove zero mix leakage.
    let stems_with_poisoned_mix = |stems: [f32; 4]| crate::reactive::Cues {
        drum_tick: None,
        drum_snap: None,
        bands: [0.95, 0.95, 0.95],
        onset: 0.95,
        beat: 0.95,
        bass: 0.95,
        harmony: 0.95,
        pitch_class: Some(7),
        stems: Some(stems),
        stem_rms: None,
        beat_meter: None,
        stem_fallback: false,
    };

    let modes = [
        (ArtworkMode::Immersive, LayoutMode::Background, 100, 24),
        (ArtworkMode::SideBar, LayoutMode::SideBySide, 100, 24),
        (ArtworkMode::Hidden, LayoutMode::Compact, 100, 24),
        (ArtworkMode::Hidden, LayoutMode::Compact, 28, 12),
    ];

    for (artwork_mode, expected_layout, width, height) in modes {
        let mut app = app_playing_with_tags("Midnight Sun", Some("Electronic"), Some("synthwave"));
        app.settings.current.visuals.palette_mode = PaletteMode::Fixed;
        app.settings.current.visuals.artwork_mode = artwork_mode;
        app.position = Duration::from_secs(60);
        app.duration = Some(Duration::from_secs(180));
        app.log_mode = LogVisibilityMode::Manual;
        app.logs_enabled = false;
        let mut art = AlbumArt::new();

        app.settings.current.visuals.reactive = ReactiveMode::Off;
        let (layout, off) = render_player(&mut app, &mut art, width, height);
        assert_eq!(layout.mode, expected_layout);

        let divider_y = logical_row_index_for_text(&off, "────");
        let seek_track_width = seek_track_width_for_frame(&app.snapshot(), layout.seek.width);
        let regions = reactive::ReactiveRegions::plan(
            Rect::new(0, 0, width, height),
            &layout,
            divider_y,
            seek_track_width,
        );

        app.settings.current.visuals.reactive = ReactiveMode::Stems;

        // 1. Quiet valid stems [0; 4] MUST stay static even with poisoned mix cues.
        app.update_reactive_cues(stems_with_poisoned_mix([0.0; 4]));
        let (_, quiet_stems) = render_player(&mut app, &mut art, width, height);
        assert!(
            changed_cells(&off, &quiet_stems).is_empty(),
            "{artwork_mode:?}/{width}x{height}: quiet valid stems leaked mix cues"
        );

        // 2. Fallback (`stems: None, stem_fallback: true`) MUST fall back to mix cues.
        app.update_reactive_cues(crate::reactive::Cues {
            bands: [0.85, 0.72, 0.78],
            stems: None,
            stem_fallback: true,
            ..Default::default()
        });
        let (_, fallback_buf) = render_player(&mut app, &mut art, width, height);
        let fallback_diffs = changed_cells(&off, &fallback_buf);
        assert!(
            !fallback_diffs.is_empty(),
            "{artwork_mode:?}/{width}x{height}: fallback should render mix bands"
        );
        for (x, y) in &fallback_diffs {
            assert!(regions.contains(*x, *y));
            assert_eq!(off[(*x, *y)].bg, fallback_buf[(*x, *y)].bg);
        }

        // 3. Isolated quartet: drums, bass, vocals, other (each with poisoned mix).
        app.update_reactive_cues(stems_with_poisoned_mix([0.92, 0.0, 0.0, 0.0]));
        let (_, drums_buf) = render_player(&mut app, &mut art, width, height);

        app.update_reactive_cues(stems_with_poisoned_mix([0.0, 0.92, 0.0, 0.0]));
        let (_, bass_buf) = render_player(&mut app, &mut art, width, height);

        app.update_reactive_cues(stems_with_poisoned_mix([0.0, 0.0, 0.92, 0.0]));
        let (_, vocals_buf) = render_player(&mut app, &mut art, width, height);

        app.update_reactive_cues(stems_with_poisoned_mix([0.0, 0.0, 0.0, 0.92]));
        let (_, other_buf) = render_player(&mut app, &mut art, width, height);

        app.update_reactive_cues(stems_with_poisoned_mix([0.90, 0.90, 0.90, 0.90]));
        let (_, full_buf) = render_player(&mut app, &mut art, width, height);

        // Every changed cell across all stem renders stays strictly inside ReactiveRegions
        // with zero bg changes, untouched cover art, untouched duration label, and steady text.
        for (name, buf) in [
            ("drums", &drums_buf),
            ("bass", &bass_buf),
            ("vocals", &vocals_buf),
            ("other", &other_buf),
            ("full", &full_buf),
        ] {
            let diffs = changed_cells(&off, buf);
            assert!(
                !diffs.is_empty(),
                "{artwork_mode:?}/{width}x{height}/{name} should visibly react"
            );
            for (x, y) in &diffs {
                assert!(
                    regions.contains(*x, *y),
                    "{artwork_mode:?}/{width}x{height}/{name} wrote outside chrome at ({x}, {y})"
                );
            }
            for y in 0..height {
                for x in 0..width {
                    assert_eq!(off[(x, y)].bg, buf[(x, y)].bg);
                }
            }
            if let Some(art_rect) = layout.art_area {
                assert!(
                    !region_has_changes(Some(art_rect), &off, buf),
                    "{artwork_mode:?}/{name} must not modify sidebar artwork"
                );
            }
            assert_eq!(row_fg_for_text(buf, "1:00 / 3:00"), Some(Color::Gray));
            assert_eq!(row_fg_for_text(buf, "playing"), Some(Color::Green));
            if width >= 40 {
                assert!(logical_row_index_for_text(buf, "╚─ 🔊 Midnight Sun").is_some());
            }
        }

        // The outer 1-column terminal padding never changes for any stem.
        for buf in [&drums_buf, &bass_buf, &vocals_buf, &other_buf, &full_buf] {
            for y in 0..height {
                assert_eq!(off[(0, y)], buf[(0, y)]);
                assert_eq!(off[(width - 1, y)], buf[(width - 1, y)]);
            }
        }

        let div = |buf: &ratatui::buffer::Buffer| buffer_row_text(buf, divider_y.unwrap());

        // Drums: playhead beacon + divider beacons only; no stem lanes.
        assert!(buffer_row_text(&drums_buf, layout.seek.y).contains('◆'));
        assert!(div(&drums_buf).contains('╋'));
        for glyph in ['━', '═', '╍', '╌'] {
            assert!(!div(&drums_buf).contains(glyph));
        }

        // Bass: heavy divider core + seek elapsed surge; no vocals, other, or beacons.
        assert!(region_has_changes(regions.divider, &off, &bass_buf));
        assert!(region_has_changes(regions.seek_track, &off, &bass_buf));
        assert!(div(&bass_buf).contains('━'));
        for glyph in ['═', '╍', '╌', '╋'] {
            assert!(!div(&bass_buf).contains(glyph));
        }
        assert!(!buffer_row_text(&bass_buf, layout.seek.y).contains('◆'));

        // Vocals: double-line divider wings (+ sidebar spine); the seek bar stays still.
        assert!(region_has_changes(regions.divider, &off, &vocals_buf));
        assert!(div(&vocals_buf).contains('═'));
        for glyph in ['━', '╍', '╌', '╋'] {
            assert!(!div(&vocals_buf).contains(glyph));
        }
        assert!(!region_has_changes(regions.seek_track, &off, &vocals_buf));

        // Other: dashed divider band + seek remaining shade; no playhead beacon.
        assert!(region_has_changes(regions.divider, &off, &other_buf));
        assert!(region_has_changes(regions.seek_track, &off, &other_buf));
        assert!(div(&other_buf).contains('╍') || div(&other_buf).contains('╌'));
        for glyph in ['━', '═', '╋'] {
            assert!(!div(&other_buf).contains(glyph));
        }
        assert!(!buffer_row_text(&other_buf, layout.seek.y).contains('◆'));

        // Full quartet: every lane coexists on one rule, center outward.
        for glyph in ['━', '═', '╋'] {
            assert!(
                div(&full_buf).contains(glyph),
                "full quartet missing {glyph}"
            );
        }
        assert!(div(&full_buf).contains('╍') || div(&full_buf).contains('╌'));

        match expected_layout {
            LayoutMode::SideBySide => {
                assert!(region_has_changes(regions.sidebar_spine, &off, &drums_buf));
                assert!(region_has_changes(regions.sidebar_spine, &off, &bass_buf));
                assert!(region_has_changes(regions.sidebar_spine, &off, &vocals_buf));
                // Other shimmers down from the top of the spine in dashed strokes.
                assert!(region_has_changes(regions.sidebar_spine, &off, &other_buf));
                let spine = regions.sidebar_spine.unwrap();
                assert_eq!(other_buf[(spine.x, spine.y)].symbol(), "╎");
            }
            LayoutMode::Background | LayoutMode::Compact => {
                assert!(regions.sidebar_spine.is_none());
            }
        }

        // All 4 isolated stems produce pairwise distinct frames in every layout mode.
        let quartet = [&drums_buf, &bass_buf, &vocals_buf, &other_buf];
        for i in 0..quartet.len() {
            for j in (i + 1)..quartet.len() {
                assert!(
                    !changed_cells(quartet[i], quartet[j]).is_empty(),
                    "{artwork_mode:?}/{width}x{height}: stem {i} and stem {j} collapsed"
                );
            }
        }
    }

    // Compact / narrow / single-line and paused frames stay static with active Stems cues.
    let mut app = app_playing_with_tags("Midnight Sun", Some("Electronic"), Some("synthwave"));
    app.settings.current.visuals.palette_mode = PaletteMode::Fixed;
    app.settings.current.visuals.artwork_mode = ArtworkMode::Auto;
    let mut art = AlbumArt::new();
    let active_stems = stems_with_poisoned_mix([1.0, 1.0, 1.0, 1.0]);
    for (width, height) in [(10, 12), (80, 1), (80, 5)] {
        app.settings.current.visuals.reactive = ReactiveMode::Off;
        let (_, off) = render_player(&mut app, &mut art, width, height);
        app.settings.current.visuals.reactive = ReactiveMode::Stems;
        app.update_reactive_cues(active_stems);
        let (_, active) = render_player(&mut app, &mut art, width, height);
        assert!(changed_cells(&off, &active).is_empty());
    }
    app.update_paused(true);
    app.settings.current.visuals.reactive = ReactiveMode::Off;
    let (_, paused_off) = render_player(&mut app, &mut art, 100, 24);
    app.settings.current.visuals.reactive = ReactiveMode::Stems;
    app.update_reactive_cues(active_stems);
    let (_, paused_active) = render_player(&mut app, &mut art, 100, 24);
    assert!(changed_cells(&paused_off, &paused_active).is_empty());
}

/// A synthetic cover: a vivid diagonal gradient, square so the sharp cover
/// sits centered with blurred surround on the left and right.
fn synthetic_cover() -> image::DynamicImage {
    image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(64, 64, |x, y| {
        image::Rgb([
            (60 + x * 3) as u8,
            (40 + y * 3) as u8,
            (220 - (x + y)) as u8,
        ])
    }))
}

const TEST_COVER_URL: &str = "test://cover";

fn glow_app(artwork_mode: ArtworkMode) -> TuiApp {
    let mut app = app_playing_with_tags("Midnight Sun", Some("Electronic"), Some("synthwave"));
    app.current_track.album_art_url = Some(TEST_COVER_URL.into());
    app.settings.current.visuals.palette_mode = PaletteMode::Fixed;
    app.settings.current.visuals.artwork_mode = artwork_mode;
    app.position = Duration::from_secs(60);
    app.duration = Some(Duration::from_secs(180));
    app.log_mode = LogVisibilityMode::Manual;
    app.logs_enabled = false;
    app
}

fn glow_art(width: u16, height: u16) -> AlbumArt {
    AlbumArt::background_ready_for_test(
        TEST_COVER_URL,
        Size::new(width, height),
        synthetic_cover(),
        None,
    )
}

fn cell_luma(color: Color) -> f32 {
    match color {
        Color::Rgb(r, g, b) => {
            0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b)
        }
        other => panic!("expected RGB, got {other:?}"),
    }
}

/// Mean background luma of blurred-surround image cells in rows `rows`.
fn surround_luma(buf: &ratatui::buffer::Buffer, cover: Rect, rows: std::ops::Range<u16>) -> f32 {
    let mut sum = 0.0;
    let mut n = 0.0;
    for y in rows {
        for x in 0..buf.area().width {
            let cell = &buf[(x, y)];
            // Wide glyphs leave a reset trailing cell, which is not image.
            if cover.contains(ratatui::layout::Position::new(x, y))
                || !matches!(cell.symbol(), "▀" | "▄" | " ")
                || !matches!(cell.bg, Color::Rgb(..))
            {
                continue;
            }
            sum += cell_luma(cell.bg);
            n += 1.0;
        }
    }
    sum / n
}

/// Whether any image cell of the sharp cover changed color. Chrome that
/// swaps a glyph over the cover (the seek playhead) is judged by its own
/// tests, and the glow never changes glyphs.
fn cover_image_changed(
    cover: Rect,
    a: &ratatui::buffer::Buffer,
    b: &ratatui::buffer::Buffer,
) -> bool {
    (cover.y..cover.bottom()).any(|y| {
        (cover.x..cover.right()).any(|x| {
            let (was, now) = (&a[(x, y)], &b[(x, y)]);
            matches!(was.symbol(), "▀" | "▄" | " ") && was.symbol() == now.symbol() && was != now
        })
    })
}

#[test]
fn blurred_background_reacts_per_stem_and_spares_cover_and_text() {
    let (width, height) = (100, 24);
    let mut app = glow_app(ArtworkMode::Immersive);
    let mut art = glow_art(width, height);

    app.settings.current.visuals.reactive = ReactiveMode::Off;
    let (layout, off) = render_player(&mut app, &mut art, width, height);
    assert_eq!(layout.mode, LayoutMode::Background);
    let cover = art.background_cover().expect("immersive cover bounds");
    assert!(
        cover.x > 0 && cover.right() < width,
        "surround on both sides"
    );
    assert!(
        matches!(off[(1, 12)].bg, Color::Rgb(..)),
        "the blurred image is drawn under the frame"
    );
    // The divider and seek track are reactive chrome with their own tests.
    let chrome = reactive::ReactiveRegions::plan(
        Rect::new(0, 0, width, height),
        &layout,
        logical_row_index_for_text(&off, "────"),
        seek_track_width_for_frame(&app.snapshot(), layout.seek.width),
    );

    let stems = |s: [f32; 4]| crate::reactive::Cues {
        stems: Some(s),
        ..Default::default()
    };
    app.settings.current.visuals.reactive = ReactiveMode::Stems;
    let mut render = |cues| {
        app.update_reactive_cues(cues);
        render_player(&mut app, &mut art, width, height).1
    };
    let drums = render(stems([0.90, 0.0, 0.0, 0.0]));
    let bass = render(stems([0.0, 0.92, 0.0, 0.0]));
    let vocals = render(stems([0.0, 0.0, 0.92, 0.0]));
    let other = render(stems([0.0, 0.0, 0.0, 0.92]));
    let full = render(stems([0.9, 0.9, 0.9, 0.9]));
    let tick = render(crate::reactive::Cues {
        stems: Some([0.0; 4]),
        drum_tick: Some(crate::reactive::DrumTick::Up),
        ..Default::default()
    });

    let top = 0..6;
    let mid = 9..15;
    let low = 18..24;
    let rise = |buf: &ratatui::buffer::Buffer, rows: std::ops::Range<u16>| {
        surround_luma(buf, cover, rows.clone()) - surround_luma(&off, cover, rows)
    };

    // Bass blooms upward from the bottom edge.
    assert!(
        rise(&bass, low.clone()) > 8.0,
        "bass bloom is clearly visible"
    );
    assert!(rise(&bass, low.clone()) > rise(&bass, top.clone()) * 2.0);
    // Other tints the top of the surround.
    assert!(rise(&other, top.clone()) > 4.0);
    assert!(rise(&other, top.clone()) > rise(&other, low.clone()));
    // Vocals glow through the middle band.
    assert!(rise(&vocals, mid.clone()) > 3.0);
    assert!(rise(&vocals, mid.clone()) > rise(&vocals, top.clone()));
    assert!(rise(&vocals, mid.clone()) > rise(&vocals, low.clone()));
    // Drums pulse the whole surround.
    for rows in [top.clone(), mid.clone(), low.clone()] {
        assert!(rise(&drums, rows) > 2.0, "drum pulse reaches every row");
    }
    // The muted drum tick lifts its own side only.
    let side = |buf: &ratatui::buffer::Buffer, xs: std::ops::Range<u16>| -> f32 {
        xs.map(|x| cell_luma(buf[(x, 12)].bg)).sum()
    };
    assert!(side(&tick, 1..6) > side(&off, 1..6));
    assert!(side(&tick, 1..6) - side(&off, 1..6) > side(&tick, 94..99) - side(&off, 94..99));

    let voices = [&drums, &bass, &vocals, &other, &full, &tick];
    for i in 0..4 {
        for j in (i + 1)..4 {
            assert!(
                !changed_cells(voices[i], voices[j]).is_empty(),
                "stem {i} and stem {j} look the same"
            );
        }
    }

    for buf in voices {
        // The sharp cover is never modified.
        assert!(!cover_image_changed(cover, &off, buf));
        for y in 0..height {
            for x in 0..width {
                let (was, now) = (&off[(x, y)], &buf[(x, y)]);
                let is_chrome = chrome.contains(x, y);
                if !is_chrome {
                    assert_eq!(
                        was.symbol(),
                        now.symbol(),
                        "glyphs never change at ({x},{y})"
                    );
                }
                let text = is_chrome || !matches!(was.symbol(), "▀" | "▄" | " ");
                if text {
                    // Text keeps its color and a dark backdrop.
                    if !is_chrome {
                        assert_eq!(was.fg, now.fg, "text fg at ({x},{y})");
                    }
                    if now.bg != was.bg {
                        assert!(
                            cell_luma(now.bg)
                                <= reactive::TEXT_LUMA_CAP.max(cell_luma(was.bg)) + 1.0,
                            "text backdrop too bright at ({x},{y})"
                        );
                    }
                } else if now.bg != was.bg {
                    // Glow peaks stay well short of white.
                    assert!(
                        cell_luma(now.bg) <= reactive::GLOW_LUMA_CAP.max(cell_luma(was.bg)) + 1.0,
                        "glow too bright at ({x},{y})"
                    );
                }
            }
        }
        assert_eq!(row_fg_for_text(buf, "1:00 / 3:00"), Some(Color::Gray));
        assert_eq!(row_fg_for_text(buf, "playing"), Some(Color::Green));
    }
}

#[test]
fn blurred_background_reacts_to_mix_cues_and_stays_still_when_it_should() {
    let (width, height) = (100, 24);
    let peak = crate::reactive::Cues {
        bands: [0.9, 0.9, 0.9],
        onset: 0.9,
        beat: 0.9,
        bass: 0.9,
        harmony: 0.9,
        pitch_class: Some(3),
        ..Default::default()
    };

    let mut app = glow_app(ArtworkMode::Immersive);
    let mut art = glow_art(width, height);
    app.settings.current.visuals.reactive = ReactiveMode::Off;
    let (_, off) = render_player(&mut app, &mut art, width, height);
    let cover = art.background_cover().unwrap();

    // Enhanced and Bands both move the surround.
    for (mode, cues) in [
        (ReactiveMode::Enhanced, peak),
        (
            ReactiveMode::Bands,
            crate::reactive::Cues {
                bands: [0.85, 0.75, 0.8],
                ..Default::default()
            },
        ),
    ] {
        app.settings.current.visuals.reactive = mode;
        app.update_reactive_cues(cues);
        let (_, active) = render_player(&mut app, &mut art, width, height);
        assert!(
            surround_luma(&active, cover, 0..height) > surround_luma(&off, cover, 0..height) + 4.0
        );
        assert!(!cover_image_changed(cover, &off, &active));
    }

    // Off with live cues, below-floor cues, and paused frames stay exact.
    app.settings.current.visuals.reactive = ReactiveMode::Off;
    app.update_reactive_cues(peak);
    let (_, off_live) = render_player(&mut app, &mut art, width, height);
    assert!(changed_cells(&off, &off_live).is_empty());

    app.settings.current.visuals.reactive = ReactiveMode::Enhanced;
    app.update_reactive_cues(crate::reactive::Cues {
        bands: [0.05, 0.06, 0.04],
        ..Default::default()
    });
    let (_, quiet) = render_player(&mut app, &mut art, width, height);
    assert!(changed_cells(&off, &quiet).is_empty());

    app.settings.current.visuals.reactive = ReactiveMode::Stems;
    app.update_reactive_cues(crate::reactive::Cues {
        stems: Some([0.0; 4]),
        ..peak
    });
    let (_, quiet_stems) = render_player(&mut app, &mut art, width, height);
    assert!(changed_cells(&off, &quiet_stems).is_empty());

    app.update_paused(true);
    app.settings.current.visuals.reactive = ReactiveMode::Off;
    let (_, paused_off) = render_player(&mut app, &mut art, width, height);
    app.settings.current.visuals.reactive = ReactiveMode::Enhanced;
    app.update_reactive_cues(peak);
    let (_, paused_active) = render_player(&mut app, &mut art, width, height);
    assert!(changed_cells(&paused_off, &paused_active).is_empty());
    app.update_paused(false);

    // The settings overlay stays clean while the background moves around it.
    app.toggle_settings();
    app.settings.current.visuals.reactive = ReactiveMode::Off;
    let (layout, settings_off) = render_player(&mut app, &mut art, width, height);
    app.settings.current.visuals.reactive = ReactiveMode::Enhanced;
    app.update_reactive_cues(peak);
    let (_, settings_active) = render_player(&mut app, &mut art, width, height);
    let overlay = settings_area(layout.content);
    assert!(!region_has_changes(
        Some(overlay),
        &settings_off,
        &settings_active
    ));
    assert!(!changed_cells(&settings_off, &settings_active).is_empty());
}

#[test]
fn blurred_background_glow_leaves_artless_and_compact_frames_alone() {
    let peak = crate::reactive::Cues {
        bands: [1.0; 3],
        onset: 1.0,
        beat: 1.0,
        bass: 1.0,
        harmony: 1.0,
        stems: Some([1.0; 4]),
        drum_tick: Some(crate::reactive::DrumTick::Down),
        ..Default::default()
    };

    // Background layout whose image has not arrived: every cell is
    // `Color::Reset` and must stay so.
    let mut app = glow_app(ArtworkMode::Immersive);
    let mut art = AlbumArt::new();
    app.settings.current.visuals.reactive = ReactiveMode::Stems;
    app.update_reactive_cues(peak);
    let (layout, buf) = render_player(&mut app, &mut art, 100, 24);
    assert_eq!(layout.mode, LayoutMode::Background);
    for y in 0..24 {
        for x in 0..100 {
            assert_eq!(buf[(x, y)].bg, Color::Reset, "artless bg at ({x},{y})");
        }
    }

    // Called directly over a blank buffer, the glow is a no-op.
    let area = Rect::new(0, 0, 40, 12);
    let mut blank = ratatui::buffer::Buffer::empty(area);
    let before = blank.clone();
    reactive::render_background_glow(
        &mut blank,
        area,
        None,
        None,
        peak,
        crate::settings::GlowPattern::Sparkle,
        100,
    );
    assert_eq!(blank, before);

    // Compact and sidebar plans have no background, even with a ready image.
    for (mode, w, h) in [
        (ArtworkMode::Hidden, 100, 24),
        (ArtworkMode::Auto, 28, 12),
        (ArtworkMode::SideBar, 100, 24),
    ] {
        let mut app = glow_app(mode);
        let mut art = glow_art(w, h);
        app.settings.current.visuals.reactive = ReactiveMode::Stems;
        app.update_reactive_cues(peak);
        let (layout, buf) = render_player(&mut app, &mut art, w, h);
        assert!(layout.background_area.is_none());
        for y in 0..h {
            for x in 0..w {
                if layout
                    .art_area
                    .is_some_and(|a| a.contains(ratatui::layout::Position::new(x, y)))
                {
                    continue;
                }
                assert_eq!(buf[(x, y)].bg, Color::Reset, "{mode:?} bg at ({x},{y})");
            }
        }
    }
}

#[test]
fn header_genre_renders_under_track_and_keeps_top_line_and_metrics_independent() {
    let mut app = app_playing_with_tags("Midnight Sun", Some("Electronic"), Some("synthwave"));
    app.settings.current.visuals.palette_mode = PaletteMode::Fixed;
    let mut art = AlbumArt::new();
    let palette = ArtPalette::fixed_theme();

    let (layout, buffer) = render_player(&mut app, &mut art, 100, 24);
    let top_row = buffer_row_text(&buffer, layout.text_area.y);
    assert!(
        top_row.contains("▶ Midnight Sun playing"),
        "top row keeps title and status: {top_row:?}"
    );
    assert!(
        !top_row.contains("Electronic") && !top_row.contains("synthwave"),
        "genre metadata must not appear on the top playing/status row: {top_row:?}"
    );
    assert!(
        top_row.contains(FULL_METRICS),
        "top-row metrics stay full and independent of the Genre row: {top_row:?}"
    );

    let track_row = logical_row_index_for_text(&buffer, "Track :").expect("Track row");
    let genre_row = logical_row_index_for_text(&buffer, "Genre :").expect("Genre row");
    let divider_row = logical_row_index_for_text(&buffer, "────").expect("divider row");
    assert_eq!(
        genre_row,
        track_row + 1,
        "Genre row must sit immediately below Track"
    );
    assert_eq!(
        divider_row,
        genre_row + 1,
        "divider must sit immediately below Genre without extra blank rows"
    );

    let genre_line = buffer_row_text(&buffer, genre_row);
    assert!(
        genre_line.contains("Genre : 🔖 Electronic · synthwave"),
        "expected aligned Genre row with secondary tag: {genre_line:?}"
    );
    assert_eq!(
        row_fg_for_text(&buffer, "Genre :"),
        Some(palette.muted),
        "Genre label should match meta_row label color"
    );
    assert_eq!(
        row_fg_for_text(&buffer, "Electronic"),
        Some(palette.primary),
        "primary genre value should match meta_row value color"
    );
    assert_eq!(
        row_fg_for_text(&buffer, "synthwave"),
        Some(palette.muted),
        "secondary tag should sit quieter than the primary genre"
    );
    assert_eq!(row_fg_for_text(&buffer, "playing"), Some(Color::Green));
    assert!(logical_row_index_for_text(&buffer, "0:00").is_some());
    assert!(logical_row_index_for_text(&buffer, "s settings").is_some());
    assert!(logical_row_index_for_text(&buffer, "╚─ 🔊 Midnight Sun").is_some());

    // Without art palette, fallbacks match meta_row (DarkGray label/secondary, White primary).
    let no_art = render_to_buffer(&app, &track_snapshot("Midnight Sun"), 100, 20, None);
    assert_eq!(row_fg_for_text(&no_art, "Genre :"), Some(Color::DarkGray));
    assert_eq!(row_fg_for_text(&no_art, "Electronic"), Some(Color::White));
    assert_eq!(row_fg_for_text(&no_art, "synthwave"), Some(Color::DarkGray));
}

#[test]
fn header_genre_resizes_tall_to_short_to_tall_preserving_queue_seek_and_help() {
    let mut app = app_playing_with_tags("Midnight Sun", Some("Electronic"), Some("synthwave"));
    let mut art = AlbumArt::new();

    // 1. Tall frame (100x24): Genre row, divider, queue, metrics, seek, help all present.
    let (_, tall) = render_player(&mut app, &mut art, 100, 24);
    assert!(logical_row_index_for_text(&tall, "Genre :").is_some());
    assert!(logical_row_index_for_text(&tall, "╚─ 🔊 Midnight Sun").is_some());
    assert!(logical_row_index_for_text(&tall, "0:00").is_some());
    assert!(logical_row_index_for_text(&tall, "s settings").is_some());

    // 2. Exact height threshold with queue (60x9 -> Compact text_area.height = 7):
    // 4 base header + 1 Genre + 1 divider + 1 usable queue track row = 7.
    let (layout_7, at_7) = render_player(&mut app, &mut art, 60, 9);
    assert_eq!(layout_7.text_area.height, 7);
    let track_y = logical_row_index_for_text(&at_7, "Track :").expect("Track row");
    let genre_y = logical_row_index_for_text(&at_7, "Genre :").expect("Genre fits at height 7");
    let queue_y =
        logical_row_index_for_text(&at_7, "╚─ 🔊 Midnight Sun").expect("active queue row survives");
    assert_eq!(genre_y, track_y + 1);
    assert_eq!(queue_y, genre_y + 2);
    assert!(logical_row_index_for_text(&at_7, "0:00").is_some());
    assert!(logical_row_index_for_text(&at_7, "q ").is_some());

    // 3. One row shorter (60x8 -> Compact text_area.height = 6):
    // Genre yields so the active queue track row stays visible instead of vanishing.
    let (layout_6, at_6) = render_player(&mut app, &mut art, 60, 8);
    assert_eq!(layout_6.text_area.height, 6);
    assert_eq!(logical_row_index_for_text(&at_6, "Genre :"), None);
    assert!(logical_row_index_for_text(&at_6, "Track :").is_some());
    assert!(
        logical_row_index_for_text(&at_6, "╚─ 🔊 Midnight Sun").is_some(),
        "queue row must take priority over Genre at text_area.height = 6"
    );
    assert!(logical_row_index_for_text(&at_6, "0:00").is_some());
    assert!(logical_row_index_for_text(&at_6, "q ").is_some());

    // 4. Shallow frames (60x6 -> text_area.height = 4, 60x5 -> height = 3):
    // Base header rows take priority; no Genre or clipped divider.
    let (layout_4, at_4) = render_player(&mut app, &mut art, 60, 6);
    assert_eq!(layout_4.text_area.height, 4);
    assert_eq!(logical_row_index_for_text(&at_4, "Genre :"), None);
    assert!(logical_row_index_for_text(&at_4, "Artist:").is_some());
    assert!(logical_row_index_for_text(&at_4, "Album :").is_some());
    assert!(logical_row_index_for_text(&at_4, "Track :").is_some());
    assert!(logical_row_index_for_text(&at_4, "0:00").is_some());

    let (layout_3, at_3) = render_player(&mut app, &mut art, 60, 5);
    assert_eq!(layout_3.text_area.height, 3);
    assert_eq!(logical_row_index_for_text(&at_3, "Genre :"), None);
    assert!(logical_row_index_for_text(&at_3, "Artist:").is_some());
    assert!(logical_row_index_for_text(&at_3, "Album :").is_some());
    assert!(logical_row_index_for_text(&at_3, "0:00").is_some());

    // 5. One-line strip (60x1): never displays genre or tags.
    let (layout_1, at_1) = render_player(&mut app, &mut art, 60, 1);
    assert!(layout_1.single_line);
    let strip = buffer_row_text(&at_1, 0);
    assert!(strip.contains("▶ Midnight Sun"));
    assert!(!strip.contains("Genre"));
    assert!(!strip.contains("Electronic"));
    assert!(!strip.contains("synthwave"));

    // 6. Grow the same app back to tall (100x24): Genre row returns cleanly.
    let (_, back_tall) = render_player(&mut app, &mut art, 100, 24);
    let genre_y = logical_row_index_for_text(&back_tall, "Genre :").expect("Genre returns");
    assert!(buffer_row_text(&back_tall, genre_y).contains("Genre : 🔖 Electronic · synthwave"));
    assert!(logical_row_index_for_text(&back_tall, "╚─ 🔊 Midnight Sun").is_some());

    // 7. With an empty queue, text_area.height = 6 fits 4 base + Genre + divider.
    let empty = crate::discovery::NavigationSnapshot {
        cursor: crate::discovery::NavigationCursor::default(),
        unheard: vec![],
        heard: vec![],
    };
    let (layout_empty_6, empty_6) = render_player_with_nav(&mut app, &mut art, Some(&empty), 60, 8);
    assert_eq!(layout_empty_6.text_area.height, 6);
    assert!(logical_row_index_for_text(&empty_6, "Genre :").is_some());
    assert!(logical_row_index_for_text(&empty_6, "────").is_some());

    let (layout_empty_5, empty_5) = render_player_with_nav(&mut app, &mut art, Some(&empty), 60, 7);
    assert_eq!(layout_empty_5.text_area.height, 5);
    assert_eq!(logical_row_index_for_text(&empty_5, "Genre :"), None);
}

#[test]
fn header_genre_degrades_cleanly_across_tight_widths_and_unicode() {
    let mut app = app_playing_with_tags("Midnight Sun", Some("Electronic"), Some("synthwave"));
    let mut art = AlbumArt::new();

    // Wide (50x12 -> text_area.width = 48): primary + secondary fit on one row.
    let (_, wide) = render_player(&mut app, &mut art, 50, 12);
    let wide_genre = buffer_row_text(&wide, logical_row_index_for_text(&wide, "Genre :").unwrap());
    assert!(wide_genre.contains("Genre : 🔖 Electronic · synthwave"));

    // Medium narrow (30x12 -> text_area.width = 28): secondary dropped, primary intact.
    let (_, medium) = render_player(&mut app, &mut art, 30, 12);
    let medium_genre = buffer_row_text(
        &medium,
        logical_row_index_for_text(&medium, "Genre :").unwrap(),
    );
    assert!(medium_genre.contains("Genre : 🔖 Electronic"));
    assert!(!medium_genre.contains("synthwave"));
    assert!(!medium_genre.contains('·'));

    // Tight narrow (20x12 -> text_area.width = 18, value_budget = 7): primary clipped cleanly.
    let (tight_layout, tight) = render_player(&mut app, &mut art, 20, 12);
    assert_eq!(tight_layout.text_area.width, 18);
    let tight_y = logical_row_index_for_text(&tight, "Genre :").expect("clipped genre fits");
    let tight_genre = buffer_row_text(&tight, tight_y);
    assert!(
        tight_genre.contains("Genre : 🔖 Electr…"),
        "expected readable clipped genre at width 18: {tight_genre:?}"
    );
    assert_eq!(
        logical_row_index_for_text(&tight, "────"),
        Some(tight_y + 1),
        "clipped genre must stay on a single row without wrapping"
    );

    // Ultra-tight (16x12 -> text_area.width = 14, value_budget = 3 < 4): omit row cleanly.
    let (ultra_layout, ultra) = render_player(&mut app, &mut art, 16, 12);
    assert_eq!(ultra_layout.text_area.width, 14);
    assert_eq!(
        logical_row_index_for_text(&ultra, "Genre :"),
        None,
        "must omit Genre row rather than drawing a lone label or stub"
    );
    assert!(!buffer_to_string(&ultra).contains('…'));

    // Wide Unicode fallback tag clips on character display width and omits before bare ellipsis.
    let mut unicode_app = app_playing_with_tags("夜明け", None, Some("エレクトロニカ"));
    let (_, uni_wide) = render_player(&mut unicode_app, &mut art, 40, 12);
    let uni_wide_row = buffer_row_text(
        &uni_wide,
        logical_row_index_for_text(&uni_wide, "Tag   :").unwrap(),
    );
    assert!(uni_wide_row.contains("Tag   : 🔖 エレクトロニカ"));

    // text_area.width = 20 -> value_budget = 9 -> 4 wide chars (8 cols) + '…' (1 col).
    let (_, uni_clip) = render_player(&mut unicode_app, &mut art, 22, 12);
    let uni_clip_row = buffer_row_text(
        &uni_clip,
        logical_row_index_for_text(&uni_clip, "Tag   :").unwrap(),
    );
    assert!(
        uni_clip_row.contains("Tag   : 🔖 エレクト…"),
        "Unicode tag should clip cleanly by display columns: {uni_clip_row:?}"
    );

    // text_area.width = 14 -> value_budget = 3 -> omitted cleanly (never bare '…').
    let (_, uni_omit) = render_player(&mut unicode_app, &mut art, 16, 12);
    assert_eq!(logical_row_index_for_text(&uni_omit, "Tag   :"), None);
    assert!(!buffer_to_string(&uni_omit).contains('…'));
}

#[test]
fn header_genre_handles_missing_fallback_and_alias_duplicates_without_blank_rows() {
    let mut art = AlbumArt::new();

    // Missing, blank, and control-character metadata produce no Genre/Tag row and no blank row.
    for (genre, secondary) in [
        (None, None),
        (Some(""), None),
        (Some("   "), Some("\t\n")),
        (Some("bad\x1btag"), Some("bad\0tag")),
    ] {
        let mut app = app_playing_with_tags("Midnight Sun", genre, secondary);
        let (_, buffer) = render_player(&mut app, &mut art, 80, 20);
        let track_row = logical_row_index_for_text(&buffer, "Track :").expect("Track row");
        let divider_row = logical_row_index_for_text(&buffer, "────").expect("divider row");
        assert_eq!(logical_row_index_for_text(&buffer, "Genre :"), None);
        assert_eq!(logical_row_index_for_text(&buffer, "Tag   :"), None);
        assert_eq!(
            divider_row,
            track_row + 1,
            "missing metadata ({genre:?}, {secondary:?}) must not leave a blank row"
        );
    }

    // Case variants and punctuation aliases deduplicate instead of repeating the same genre.
    for (genre, alias) in [
        ("Electronic", "electronic"),
        ("Hip-hop/Rap", "hip-hop-rap"),
        ("R&B/Soul", "r-b-soul"),
        ("Spoken word", "spoken-word"),
    ] {
        let mut app = app_playing_with_tags("Midnight Sun", Some(genre), Some(alias));
        let (_, buffer) = render_player(&mut app, &mut art, 80, 20);
        let genre_row = logical_row_index_for_text(&buffer, "Genre :").expect("Genre row");
        let line = buffer_row_text(&buffer, genre_row);
        assert!(
            line.contains(&format!("Genre : 🔖 {genre}")),
            "expected primary genre {genre:?} in {line:?}"
        );
        assert!(
            !line.contains('·'),
            "alias {alias:?} must not render as a second tag beside {genre:?}: {line:?}"
        );
    }

    // Fallback without recognized genre uses the distinct `Tag   :` label.
    let mut fallback = app_playing_with_tags("Midnight Sun", None, Some("shoegaze"));
    let (_, fb_buf) = render_player(&mut fallback, &mut art, 80, 20);
    let track_row = logical_row_index_for_text(&fb_buf, "Track :").expect("Track row");
    let tag_row = logical_row_index_for_text(&fb_buf, "Tag   :").expect("Tag fallback row");
    assert_eq!(logical_row_index_for_text(&fb_buf, "Genre :"), None);
    assert_eq!(tag_row, track_row + 1);
    assert!(buffer_row_text(&fb_buf, tag_row).contains("Tag   : 🔖 shoegaze"));
}

#[test]
fn header_genre_respects_sidebar_text_width_and_compact_cover_status_budget() {
    // 1. SideBar artwork mode reduces `text_area.width`; Genre row must budget against
    // `layout.text_area.width` rather than the raw terminal width.
    let mut sidebar_app = app_playing_with_tags(
        "Midnight Sun",
        Some("Electronic"),
        Some("ambient techno dub"),
    );
    sidebar_app.settings.current.visuals.artwork_mode = ArtworkMode::SideBar;
    let mut art = AlbumArt::new();
    // 52x12 -> content.width = 50 (meets ART_MIN_MEDIA_WIDTH), sidebar art = 12,
    // gutter = 1, text_area.width = 37 (too narrow for 42-col secondary tag).
    let (sidebar_layout, sidebar_buf) = render_player(&mut sidebar_app, &mut art, 52, 12);
    assert_eq!(sidebar_layout.mode, LayoutMode::SideBySide);
    assert_eq!(sidebar_layout.text_area.width, 37);
    let sidebar_genre_y = logical_row_index_for_text(&sidebar_buf, "Genre :").expect("Genre row");
    let sidebar_line = buffer_row_text(&sidebar_buf, sidebar_genre_y);
    assert!(sidebar_line.contains("Genre : 🔖 Electronic"));
    assert!(
        !sidebar_line.contains("ambient techno dub"),
        "secondary tag overflowing sidebar text_area.width must be dropped: {sidebar_line:?}"
    );

    // Switching the same app to Hidden artwork frees the sidebar width so both tags fit.
    sidebar_app.settings.current.visuals.artwork_mode = ArtworkMode::Hidden;
    let (hidden_layout, hidden_buf) = render_player(&mut sidebar_app, &mut art, 52, 12);
    assert_eq!(hidden_layout.text_area.width, 50);
    let hidden_genre_y = logical_row_index_for_text(&hidden_buf, "Genre :").expect("Genre row");
    assert!(buffer_row_text(&hidden_buf, hidden_genre_y)
        .contains("Genre : 🔖 Electronic · ambient techno dub"));

    // 2. Compact cover fallback (`cover  unavailable`, art_line_cost = 1) must be accounted
    // for once so Genre never pushes cover status or the queue out of `text_area`.
    let mut cover_app =
        app_playing_with_tags("Midnight Sun", Some("Electronic"), Some("synthwave"));
    cover_app.current_track.album_art_url = Some("test://unavailable-genre-cover".into());
    let mut failed_art = AlbumArt::unavailable_for_test("test://unavailable-genre-cover");

    // 45x10 -> Compact text_area.height = 8: 4 base + 1 Genre + 1 divider + 1 queue + 1 cover = 8.
    let (layout_8, buf_8) = render_player(&mut cover_app, &mut failed_art, 45, 10);
    assert_eq!(layout_8.text_area.height, 8);
    assert!(logical_row_index_for_text(&buf_8, "Genre :").is_some());
    assert!(logical_row_index_for_text(&buf_8, "╚─ 🔊 Midnight Sun").is_some());
    assert!(logical_row_index_for_text(&buf_8, "cover  unavailable").is_some());

    // 45x9 -> Compact text_area.height = 7: Genre yields so queue and cover status both survive.
    let (layout_7, buf_7) = render_player(&mut cover_app, &mut failed_art, 45, 9);
    assert_eq!(layout_7.text_area.height, 7);
    assert_eq!(logical_row_index_for_text(&buf_7, "Genre :"), None);
    assert!(logical_row_index_for_text(&buf_7, "╚─ 🔊 Midnight Sun").is_some());
    assert!(logical_row_index_for_text(&buf_7, "cover  unavailable").is_some());

    // 45x7 -> Compact text_area.height = 5 (4 usable + 1 cover): Track and cover status both fit.
    let (layout_5, buf_5) = render_player(&mut cover_app, &mut failed_art, 45, 7);
    assert_eq!(layout_5.text_area.height, 5);
    assert_eq!(logical_row_index_for_text(&buf_5, "Genre :"), None);
    assert!(logical_row_index_for_text(&buf_5, "Track :").is_some());
    assert!(logical_row_index_for_text(&buf_5, "cover  unavailable").is_some());

    // 45x6 -> Compact text_area.height = 4 (3 usable + 1 cover): Artist, Album, and cover fit.
    let (layout_4, buf_4) = render_player(&mut cover_app, &mut failed_art, 45, 6);
    assert_eq!(layout_4.text_area.height, 4);
    assert_eq!(logical_row_index_for_text(&buf_4, "Genre :"), None);
    assert!(logical_row_index_for_text(&buf_4, "Artist:").is_some());
    assert!(logical_row_index_for_text(&buf_4, "Album :").is_some());
    assert!(logical_row_index_for_text(&buf_4, "cover  unavailable").is_some());
}

fn visuals_settings_app(mode: ReactiveMode, paused: bool) -> TuiApp {
    let mut app = test_app();
    app.is_paused = paused;
    app.settings.current.visuals.reactive = mode;
    app.settings_visible = true;
    app.settings_view.category = 1; // Visuals
    app.settings_view.focus = SettingsFocus::Detail;
    app
}

fn count_bar_fill_cells(row: &str) -> usize {
    row.chars()
        .filter(|ch| matches!(ch, '█' | '▉' | '▊' | '▋' | '▌' | '▍' | '▎' | '▏' | '▸'))
        .count()
}

#[test]
fn visual_meters_render_fixed_dbfs_stems_and_distinct_mix_beat() {
    let mut app = visuals_settings_app(ReactiveMode::Stems, false);
    app.update_reactive_cues(crate::reactive::Cues {
        stems: Some([0.8, 0.5, 0.2, 0.05]),
        stem_rms: Some([0.5, 0.1, 0.01, 0.001]),
        beat_meter: Some(0.72),
        ..Default::default()
    });

    let buf = render_settings_to_buffer(&app, 80, 24, Some(Color::Rgb(7, 200, 199)));
    let rendered = buffer_to_string(&buf);

    // All five Visuals option rows survive above the meters.
    for label in [
        "artwork mode",
        "palette mode",
        "refresh rate",
        "reactive visuals",
        "visual timing",
    ] {
        assert!(
            rendered.contains(label),
            "missing Visuals option {label:?}:\n{rendered}"
        );
    }

    let reactive_y = logical_row_index_for_text(&buf, "reactive visuals").expect("option row");
    let timing_y = logical_row_index_for_text(&buf, "visual timing").expect("timing row");
    let header_y =
        logical_row_index_for_text(&buf, "stems · raw rms (dBFS)").expect("raw stems header row");
    let drums_y = logical_row_index_for_text(&buf, "drums ").expect("drums row");
    let bass_y = logical_row_index_for_text(&buf, "bass  ").expect("bass row");
    let vocals_y = logical_row_index_for_text(&buf, "vocals").expect("vocals row");
    let other_y = logical_row_index_for_text(&buf, "other ").expect("other row");
    let beat_header_y = logical_row_index_for_text(&buf, "beat detector · mix")
        .expect("explicit mix beat detector header");
    let pulse_y = logical_row_index_for_text(&buf, "pulse ").expect("beat pulse row");

    assert_eq!(timing_y, reactive_y + 1);
    assert!(header_y > timing_y);
    assert_eq!(drums_y, header_y + 1);
    assert_eq!(bass_y, drums_y + 1);
    assert_eq!(vocals_y, bass_y + 1);
    assert_eq!(other_y, vocals_y + 1);
    assert!(beat_header_y > other_y);
    assert_eq!(pulse_y, beat_header_y + 1);

    let drums_row = buffer_row_text(&buf, drums_y);
    let bass_row = buffer_row_text(&buf, bass_y);
    let vocals_row = buffer_row_text(&buf, vocals_y);
    let other_row = buffer_row_text(&buf, other_y);
    let ruler_row = buffer_row_text(&buf, other_y + 1);
    let pulse_row = buffer_row_text(&buf, pulse_y);

    assert!(drums_row.contains("-6.0 dB"), "{drums_row:?}");
    assert!(bass_row.contains("-20.0 dB"), "{bass_row:?}");
    assert!(vocals_row.contains("-40.0 dB"), "{vocals_row:?}");
    assert!(other_row.contains("-60.0 dB"), "{other_row:?}");
    assert!(
        ruler_row.contains("-60") && ruler_row.contains("-30") && ruler_row.contains('0'),
        "expected fixed dBFS scale ruler below stem bars: {ruler_row:?}"
    );
    assert!(
        count_bar_fill_cells(&drums_row) > count_bar_fill_cells(&bass_row)
            && count_bar_fill_cells(&bass_row) > count_bar_fill_cells(&vocals_row)
            && count_bar_fill_cells(&vocals_row) > count_bar_fill_cells(&other_row),
        "bar fills should strictly follow fixed dBFS ordering:\n{drums_row}\n{bass_row}\n{vocals_row}\n{other_row}"
    );
    assert_eq!(count_bar_fill_cells(&other_row), 0);

    // Beat meter is visually distinct (diamond + shaded pulse + % instead of dB).
    assert!(pulse_row.contains('◆'), "{pulse_row:?}");
    assert!(pulse_row.contains('▓'), "{pulse_row:?}");
    assert!(pulse_row.contains("72%"), "{pulse_row:?}");
    assert!(!pulse_row.contains("dB"), "{pulse_row:?}");

    // Fixed scale (no auto-gain): changing drums must not alter bass's bar or dB reading.
    app.update_reactive_cues(crate::reactive::Cues {
        stem_rms: Some([0.01, 0.1, 0.001, 0.001]),
        beat_meter: Some(0.72),
        ..Default::default()
    });
    let buf_changed = render_settings_to_buffer(&app, 80, 24, Some(Color::Rgb(7, 200, 199)));
    assert_eq!(
        buffer_row_text(&buf_changed, bass_y),
        bass_row,
        "bass bar must stay fixed with no auto-gain when other stems change"
    );
}

#[test]
fn visual_meters_mark_clipping_and_distinguish_real_silence_from_unavailable() {
    let mut app = visuals_settings_app(ReactiveMode::Stems, false);
    app.update_reactive_cues(crate::reactive::Cues {
        stem_rms: Some([1.5, 1.0, 0.0, 0.0005]),
        beat_meter: Some(0.0),
        ..Default::default()
    });

    let buf = render_settings_to_buffer(&app, 80, 24, None);
    let drums_y = logical_row_index_for_text(&buf, "drums ").expect("drums row");
    let bass_y = logical_row_index_for_text(&buf, "bass  ").expect("bass row");
    let vocals_y = logical_row_index_for_text(&buf, "vocals").expect("vocals row");
    let other_y = logical_row_index_for_text(&buf, "other ").expect("other row");
    let pulse_y = logical_row_index_for_text(&buf, "pulse ").expect("pulse row");

    let drums_row = buffer_row_text(&buf, drums_y);
    let bass_row = buffer_row_text(&buf, bass_y);
    let vocals_row = buffer_row_text(&buf, vocals_y);
    let other_row = buffer_row_text(&buf, other_y);
    let pulse_row = buffer_row_text(&buf, pulse_y);

    // Clipping (> 1.0 linear RMS) clamps bar and marks overflow cap + positive dB in bold red.
    assert!(drums_row.contains('▸'), "expected clip cap: {drums_row:?}");
    assert!(drums_row.contains("+3.5 dB"), "{drums_row:?}");
    assert_eq!(row_fg_for_text(&buf, "+3.5 dB"), Some(Color::Red));
    assert_eq!(row_fg_for_text(&buf, "▸"), Some(Color::Red));

    // Exact 1.0 RMS (0.0 dBFS) fills the bar without marking clipping.
    assert!(bass_row.contains("0.0 dB"), "{bass_row:?}");
    assert!(!bass_row.contains('▸'), "{bass_row:?}");
    assert!(!bass_row.contains("+0.0"), "{bass_row:?}");

    // Real 0.0 RMS is rendered as quiet live meter (-∞ dB), NOT fallback/unavailable.
    assert!(vocals_row.contains("-∞ dB"), "{vocals_row:?}");
    assert_eq!(count_bar_fill_cells(&vocals_row), 0);
    assert!(!buffer_to_string(&buf).contains("fallback"));
    assert!(!buffer_to_string(&buf).contains("unavailable"));

    // Sub-floor nonzero RMS (< -60 dB) keeps empty bar while still reporting exact dBFS.
    assert!(other_row.contains("-66.0 dB"), "{other_row:?}");
    assert_eq!(count_bar_fill_cells(&other_row), 0);

    // Real beat_meter: Some(0.0) is active between beats (◇ + 0%), distinct from None (waiting).
    assert!(pulse_row.contains('◇'), "{pulse_row:?}");
    assert!(pulse_row.contains("0%"), "{pulse_row:?}");
    assert!(!pulse_row.contains("waiting"), "{pulse_row:?}");

    // beat_meter: None alongside live stems honestly shows waiting instead of 0%.
    app.update_reactive_cues(crate::reactive::Cues {
        stem_rms: Some([0.0, 0.0, 0.0, 0.0]),
        beat_meter: None,
        ..Default::default()
    });
    let waiting_beat_buf = render_settings_to_buffer(&app, 80, 24, None);
    let waiting_pulse = buffer_row_text(&waiting_beat_buf, pulse_y);
    assert!(waiting_pulse.contains("waiting"), "{waiting_pulse:?}");
    assert!(!waiting_pulse.contains("0%"), "{waiting_pulse:?}");

    // Non-finite and negative RMS inputs never panic and degrade safely.
    app.update_reactive_cues(crate::reactive::Cues {
        stem_rms: Some([f32::NAN, -1.0, f32::INFINITY, f32::NEG_INFINITY]),
        beat_meter: Some(f32::NAN),
        ..Default::default()
    });
    let edge_buf = render_settings_to_buffer(&app, 80, 24, None);
    let edge_vocals = buffer_row_text(&edge_buf, vocals_y);
    assert!(edge_vocals.contains("+99+ dB"), "{edge_vocals:?}");
    assert!(edge_vocals.contains('▸'), "{edge_vocals:?}");
}

#[test]
fn visual_meters_fallback_waiting_paused_and_modes_never_show_fake_stem_bars() {
    // 1. Stems fallback (stem_rms: None, stem_fallback: true) shows no fake stem bars,
    //    while keeping the live mix beat detector active.
    let mut app = visuals_settings_app(ReactiveMode::Stems, false);
    app.update_reactive_cues(crate::reactive::Cues {
        bands: [0.9, 0.8, 0.7],
        stem_rms: None,
        stem_fallback: true,
        beat_meter: Some(0.65),
        ..Default::default()
    });
    let fb_buf = render_settings_to_buffer(&app, 80, 24, None);
    let fb_text = buffer_to_string(&fb_buf);
    assert!(fb_text.contains("fallback to mix"), "{fb_text}");
    assert!(
        !fb_text.contains("drums "),
        "must not draw fake stem bars:\n{fb_text}"
    );
    assert!(
        !fb_text.contains("vocals"),
        "must not draw fake stem bars:\n{fb_text}"
    );
    assert!(fb_text.contains("beat detector · mix"), "{fb_text}");
    assert!(fb_text.contains("65%"), "{fb_text}");
    assert!(fb_text.contains('◆'), "{fb_text}");

    // 2. Bus status strings (`preparing`, `unavailable`, `cleanup failed`) surface cleanly
    //    in the waiting state without drawing fake stem bars.
    for (status, expected_snippet) in [
        ("preparing · using mix", "preparing model (using mix)"),
        ("unavailable · using mix", "unavailable (using mix)"),
        (
            "model cleanup failed · using mix",
            "model cleanup failed (using mix)",
        ),
    ] {
        let backend = TestBackend::new(44, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        let snap = meters::VisualMetersSnapshot {
            reactive_mode: ReactiveMode::Stems,
            is_paused: false,
            stem_rms: None,
            stem_fallback: true,
            beat_meter: Some(0.45),
            reactive_status: status,
        };
        terminal
            .draw(|frame| {
                meters::render_visual_meters(frame, frame.area(), &snap, None);
            })
            .unwrap();
        let text = buffer_to_string(terminal.backend().buffer());
        assert!(
            text.contains(expected_snippet),
            "status {status:?} missing {expected_snippet:?}:\n{text}"
        );
        assert!(!text.contains("drums "), "{text}");
        assert!(text.contains("beat detector · mix"), "{text}");
        assert!(text.contains("45%"), "{text}");
    }

    // 3. Paused: compact paused state, zero live bars or beat pulse even if cues were populated.
    let mut paused = visuals_settings_app(ReactiveMode::Stems, true);
    paused.update_reactive_cues(crate::reactive::Cues {
        stem_rms: Some([0.8, 0.8, 0.8, 0.8]),
        beat_meter: Some(0.95),
        ..Default::default()
    });
    let paused_text = buffer_to_string(&render_settings_to_buffer(&paused, 80, 24, None));
    assert!(paused_text.contains("meters · paused"), "{paused_text}");
    assert!(!paused_text.contains("drums "), "{paused_text}");
    assert!(!paused_text.contains("95%"), "{paused_text}");

    // 4. Off: compact dormant notice.
    let off = visuals_settings_app(ReactiveMode::Off, false);
    let off_text = buffer_to_string(&render_settings_to_buffer(&off, 80, 24, None));
    assert!(off_text.contains("meters · off"), "{off_text}");
    assert!(!off_text.contains("drums "), "{off_text}");

    // 5. Bands: compact inactive notice, no fake stem bars or beat pulse.
    let bands = visuals_settings_app(ReactiveMode::Bands, false);
    let bands_text = buffer_to_string(&render_settings_to_buffer(&bands, 80, 24, None));
    assert!(
        bands_text.contains("inactive in bands mode"),
        "{bands_text}"
    );
    assert!(!bands_text.contains("drums "), "{bands_text}");

    // 6. Enhanced: no fake stem bars, live mix beat detector when fresh.
    let mut enhanced = visuals_settings_app(ReactiveMode::Enhanced, false);
    enhanced.update_reactive_cues(crate::reactive::Cues {
        beat: 0.80,
        beat_meter: Some(0.80),
        ..Default::default()
    });
    let enh_text = buffer_to_string(&render_settings_to_buffer(&enhanced, 80, 24, None));
    assert!(enh_text.contains("stems · stems mode only"), "{enh_text}");
    assert!(!enh_text.contains("drums "), "{enh_text}");
    assert!(enh_text.contains("beat detector · mix"), "{enh_text}");
    assert!(enh_text.contains("80%"), "{enh_text}");
}

#[test]
fn visual_meters_responsive_geometry_preserves_options_picker_and_audio_status() {
    let mut app = visuals_settings_app(ReactiveMode::Stems, false);
    app.output_status = Some(OutputStatus::Active {
        default_device: Some("Headphones".into()),
    });
    app.update_reactive_cues(crate::reactive::Cues {
        stem_rms: Some([1.2, 0.25, 0.05, 0.0]),
        beat_meter: Some(0.60),
        ..Default::default()
    });

    // 1. Tight panel (46x17 drilled down -> 5 extra rows) fits all 4 stem bars + inline mix beat
    //    while keeping all 8 Visuals options visible.
    let tight_full_text = buffer_to_string(&render_settings_to_buffer(&app, 46, 17, None));
    for opt in [
        "artwork mode",
        "palette mode",
        "refresh rate",
        "reactive visuals",
        "visual timing",
        "visual line",
        "bg pattern",
        "bg glow",
    ] {
        assert!(
            tight_full_text.contains(opt),
            "46x17 dropped {opt}:\n{tight_full_text}"
        );
    }
    assert!(
        tight_full_text.contains("drums ")
            && tight_full_text.contains("+1.6 dB")
            && tight_full_text.contains("60% mix"),
        "expected full stem bars + inline mix beat at 46x17:\n{tight_full_text}"
    );

    // 2. Short panel (46x14 drilled down -> 3 extra rows) switches to 2-row compact summary
    //    while keeping all 8 Visuals options visible.
    let short_buf = render_settings_to_buffer(&app, 46, 14, None);
    let short_text = buffer_to_string(&short_buf);
    for opt in [
        "artwork mode",
        "palette mode",
        "refresh rate",
        "reactive visuals",
        "visual timing",
        "visual line",
        "bg pattern",
        "bg glow",
    ] {
        assert!(
            short_text.contains(opt),
            "46x14 dropped {opt}:\n{short_text}"
        );
    }
    assert!(
        short_text.contains("D:+1.6!") && short_text.contains("O:-∞"),
        "expected compact stem summary at 46x14:\n{short_text}"
    );
    assert!(
        short_text.contains("60%") && short_text.contains("mix"),
        "expected inline mix beat row at 46x14:\n{short_text}"
    );

    // 3. Very short panel (80x13 -> 1 extra row): single-line compact state, all 8 options intact.
    let one_row_text = buffer_to_string(&render_settings_to_buffer(&app, 80, 13, None));
    for opt in [
        "artwork mode",
        "palette mode",
        "refresh rate",
        "reactive visuals",
        "visual timing",
        "visual line",
        "bg pattern",
        "bg glow",
    ] {
        assert!(
            one_row_text.contains(opt),
            "80x13 dropped {opt}:\n{one_row_text}"
        );
    }
    assert!(one_row_text.contains("D:+1.6!"), "{one_row_text}");
    assert!(one_row_text.contains("mix"), "{one_row_text}");

    // 4. Zero extra rows (80x12 -> detail inner height 8): all 8 options survive, meters yield.
    let tight_text = buffer_to_string(&render_settings_to_buffer(&app, 80, 12, None));
    for opt in [
        "artwork mode",
        "palette mode",
        "refresh rate",
        "reactive visuals",
        "visual timing",
        "visual line",
        "bg pattern",
        "bg glow",
    ] {
        assert!(
            tight_text.contains(opt),
            "80x12 dropped {opt}:\n{tight_text}"
        );
    }
    assert!(!tight_text.contains("D:+1.6!"), "{tight_text}");
    assert!(!tight_text.contains("raw rms"), "{tight_text}");
    assert!(!tight_text.contains("drums "), "{tight_text}");

    // 4. Narrow drilled-down tall panel (28x20): short labels (`drm`/`bas`/`vox`/`oth` + `mix`).
    let narrow_text = buffer_to_string(&render_settings_to_buffer(&app, 28, 20, None));
    assert!(narrow_text.contains("drm "), "{narrow_text}");
    assert!(narrow_text.contains("bas "), "{narrow_text}");
    assert!(narrow_text.contains("vox "), "{narrow_text}");
    assert!(narrow_text.contains("oth "), "{narrow_text}");
    assert!(narrow_text.contains("mix "), "{narrow_text}");

    // 5. Never draws outside settings_area(layout.content).
    let (width, height) = (80u16, 24u16);
    let full_buf = render_settings_to_buffer(&app, width, height, None);
    let (layout, _) = app.layout_plan(Rect::new(0, 0, width, height));
    let panel = settings_area(layout.content);
    for y in 0..height {
        for x in 0..width {
            let inside = x >= panel.x
                && x < panel.x + panel.width
                && y >= panel.y
                && y < panel.y + panel.height;
            if !inside {
                assert_eq!(full_buf[(x, y)].symbol(), " ");
            }
        }
    }

    // 6. Audio category keeps output_status untouched and never renders Visuals meters.
    app.settings_view.category = 0; // Audio
    let audio_text = buffer_to_string(&render_settings_to_buffer(&app, 80, 24, None));
    assert!(audio_text.contains("output status"), "{audio_text}");
    assert!(audio_text.contains("Headphones"), "{audio_text}");
    assert!(!audio_text.contains("raw rms"), "{audio_text}");
    assert!(!audio_text.contains("beat detector"), "{audio_text}");

    // 7. Picker open over Visuals replaces detail cleanly without meter bleed.
    let app_state = Arc::new(Mutex::new(visuals_settings_app(ReactiveMode::Stems, false)));
    app_state
        .lock()
        .unwrap()
        .update_reactive_cues(crate::reactive::Cues {
            stem_rms: Some([0.5, 0.5, 0.5, 0.5]),
            beat_meter: Some(0.8),
            ..Default::default()
        });
    // Open ReactiveVisuals picker (option index 3).
    app_state.lock().unwrap().settings_view.option = 3;
    press(&app_state, &[KeyCode::Enter]);
    let picker_text = {
        let guard = app_state.lock().unwrap();
        buffer_to_string(&render_settings_to_buffer(&guard, 80, 24, None))
    };
    assert!(picker_text.contains("reactive visuals"), "{picker_text}");
    assert!(!picker_text.contains("raw rms"), "{picker_text}");
    assert!(!picker_text.contains("beat detector"), "{picker_text}");

    // 8. Size sweep across all modes never panics.
    for mode in [
        ReactiveMode::Off,
        ReactiveMode::Bands,
        ReactiveMode::Enhanced,
        ReactiveMode::Stems,
    ] {
        for paused in [false, true] {
            let mut sweep = visuals_settings_app(mode, paused);
            sweep.update_reactive_cues(crate::reactive::Cues {
                stem_rms: Some([1.3, 0.2, 0.0, 0.01]),
                beat_meter: Some(0.5),
                ..Default::default()
            });
            for w in [1u16, 12, 24, 28, 34, 46, 58, 80, 120] {
                for h in [1u16, 6, 8, 10, 14, 18, 20, 24, 32] {
                    let _ = render_settings_to_buffer(&sweep, w, h, None);
                }
            }
        }
    }
}

#[test]
fn visual_timing_sits_after_reactive_visuals_and_steps_clamps_and_resets() {
    assert_eq!(
        SettingsCategory::Visuals.options(),
        &[
            SettingsOption::ArtworkMode,
            SettingsOption::PaletteMode,
            SettingsOption::RefreshRate,
            SettingsOption::ReactiveVisuals,
            SettingsOption::VisualTiming,
            SettingsOption::VisualLine,
            SettingsOption::GlowPattern,
            SettingsOption::GlowIntensity,
        ]
    );

    let app_state = Arc::new(Mutex::new(test_app()));
    let bus = Arc::new(crate::reactive::Bus::default());
    app_state.lock().unwrap().reactive_bus = Some(Arc::clone(&bus));
    // Visuals -> visual timing (index 4, right after ReactiveVisuals).
    open_settings_row(&app_state, 1, 4);
    assert_eq!(
        app_state.lock().unwrap().settings_view.selected_option(),
        Some(SettingsOption::VisualTiming)
    );
    assert_eq!(
        app_state
            .lock()
            .unwrap()
            .settings
            .current
            .visuals
            .visual_delay_ms,
        0
    );

    // Enter at 0 is a no-op: does not mark dirty or blank cues.
    let sample_cues = crate::reactive::Cues {
        bands: [0.6, 0.5, 0.4],
        beat_meter: Some(0.5),
        ..Default::default()
    };
    app_state.lock().unwrap().update_reactive_cues(sample_cues);
    press(&app_state, &[KeyCode::Enter]);
    {
        let app = app_state.lock().unwrap();
        assert!(!app.settings.is_dirty());
        assert_eq!(app.reactive_cues, sample_cues);
    }

    // Right steps in +10 ms increments (lag), marks dirty, resets displayed cues.
    let inbox = press_collecting(&app_state, &[KeyCode::Right]);
    assert!(inbox.pop().is_none(), "right must not leak a seek");
    {
        let app = app_state.lock().unwrap();
        assert_eq!(
            app.settings.current.visuals.visual_delay_ms,
            crate::settings::VISUAL_DELAY_STEP_MS
        );
        assert_eq!(app.settings.current.visuals.visual_delay_ms, 10);
        assert!(app.settings.is_dirty());
        assert_eq!(app.reactive_cues, crate::reactive::Cues::default());
    }

    // Clamps at +VISUAL_DELAY_LIMIT_MS without wrapping.
    for _ in 0..60 {
        press(&app_state, &[KeyCode::Right]);
    }
    assert_eq!(
        app_state
            .lock()
            .unwrap()
            .settings
            .current
            .visuals
            .visual_delay_ms,
        crate::settings::VISUAL_DELAY_LIMIT_MS
    );

    // Pressing Right again at the upper clamp leaves cues intact.
    app_state.lock().unwrap().update_reactive_cues(sample_cues);
    press(&app_state, &[KeyCode::Right]);
    assert_eq!(app_state.lock().unwrap().reactive_cues, sample_cues);

    // Enter resets positive lag back to 0 and clears displayed cues.
    press(&app_state, &[KeyCode::Enter]);
    {
        let app = app_state.lock().unwrap();
        assert_eq!(app.settings.current.visuals.visual_delay_ms, 0);
        assert_eq!(app.reactive_cues, crate::reactive::Cues::default());
    }

    // Left steps into negative lead (-10 ms) without backing out to master or leaking seeks.
    let inbox = press_collecting(&app_state, &[KeyCode::Left]);
    assert!(inbox.pop().is_none(), "left must not leak a seek");
    {
        let app = app_state.lock().unwrap();
        assert_eq!(app.settings_view.focus, SettingsFocus::Detail);
        assert_eq!(
            app.settings.current.visuals.visual_delay_ms,
            -crate::settings::VISUAL_DELAY_STEP_MS
        );
        assert_eq!(app.settings.current.visuals.visual_delay_ms, -10);
    }

    // Clamps at -VISUAL_DELAY_LIMIT_MS without wrapping.
    for _ in 0..60 {
        press(&app_state, &[KeyCode::Left]);
    }
    assert_eq!(
        app_state
            .lock()
            .unwrap()
            .settings
            .current
            .visuals
            .visual_delay_ms,
        -crate::settings::VISUAL_DELAY_LIMIT_MS
    );

    // Space does nothing; player keys still pass through; Esc backs out without changing value.
    press(&app_state, &[KeyCode::Char(' ')]);
    assert_eq!(
        app_state
            .lock()
            .unwrap()
            .settings
            .current
            .visuals
            .visual_delay_ms,
        -crate::settings::VISUAL_DELAY_LIMIT_MS
    );
    let inbox = press_collecting(&app_state, &[KeyCode::Char('p')]);
    assert!(inbox.pop().is_some(), "play/pause must still pass through");
    press(&app_state, &[KeyCode::Esc]);
    {
        let app = app_state.lock().unwrap();
        assert_eq!(app.settings_view.focus, SettingsFocus::Master);
        assert_eq!(
            app.settings.current.visuals.visual_delay_ms,
            -crate::settings::VISUAL_DELAY_LIMIT_MS
        );
    }

    // Stepping back in and pressing Enter resets negative lead to 0.
    press(&app_state, &[KeyCode::Right, KeyCode::Enter]);
    assert_eq!(
        app_state
            .lock()
            .unwrap()
            .settings
            .current
            .visuals
            .visual_delay_ms,
        0
    );
}

#[test]
fn visual_timing_labels_lag_and_stems_only_lead_without_clamping_persisted_config() {
    let mut app = visuals_settings_app(ReactiveMode::Stems, false);
    app.settings_view.option = 4; // visual timing
    app.update_reactive_cues(crate::reactive::Cues {
        stem_rms: Some([0.4, 0.2, 0.1, 0.05]),
        beat_meter: Some(0.65),
        ..Default::default()
    });

    // 0 ms default across modes.
    assert_eq!(
        SettingsOption::VisualTiming.value(&app.settings.current),
        "0 ms"
    );

    // Positive lag works and labels identically across all modes.
    app.settings.current.visuals.visual_delay_ms = 125;
    for mode in [
        ReactiveMode::Off,
        ReactiveMode::Bands,
        ReactiveMode::Enhanced,
        ReactiveMode::Stems,
    ] {
        app.settings.current.visuals.reactive = mode;
        assert_eq!(
            SettingsOption::VisualTiming.value(&app.settings.current),
            "+125 ms lag"
        );
    }

    // Negative lead in Stems mode notes stems lead while beat stays real-time.
    app.settings.current.visuals.reactive = ReactiveMode::Stems;
    app.settings.current.visuals.visual_delay_ms = -150;
    let stems_val = SettingsOption::VisualTiming.value(&app.settings.current);
    assert!(stems_val.contains("-150 ms lead"), "{stems_val:?}");
    assert!(stems_val.contains("stems"), "{stems_val:?}");
    assert!(stems_val.contains("beat real-time"), "{stems_val:?}");
    assert!(!stems_val.contains("inactive"), "{stems_val:?}");

    let stems_wide = buffer_to_string(&render_settings_to_buffer(&app, 100, 24, None));
    assert!(stems_wide.contains("visual timing"), "{stems_wide}");
    assert!(stems_wide.contains(&stems_val), "{stems_wide}");
    assert!(stems_wide.contains("←/→ adjust"), "{stems_wide}");
    assert!(stems_wide.contains("enter reset"), "{stems_wide}");
    assert!(
        stems_wide.contains("stems · raw rms (dBFS)"),
        "{stems_wide}"
    );
    assert!(stems_wide.contains("beat detector · mix"), "{stems_wide}");

    // Persisted lead in non-Stems modes stays untouched in config and is clearly
    // labeled as inactive / stems-only.
    for mode in [
        ReactiveMode::Off,
        ReactiveMode::Bands,
        ReactiveMode::Enhanced,
    ] {
        app.settings.current.visuals.reactive = mode;
        let inactive_val = SettingsOption::VisualTiming.value(&app.settings.current);
        assert!(inactive_val.contains("-150 ms lead"), "{inactive_val:?}");
        assert!(inactive_val.contains("stems only"), "{inactive_val:?}");
        assert!(inactive_val.contains("inactive"), "{inactive_val:?}");

        // Unselected row shows muted Color::Gray vs active Color::White.
        app.settings_view.option = 0;
        let buf_100 = render_settings_to_buffer(&app, 100, 24, None);
        let text_100 = buffer_to_string(&buf_100);
        assert!(text_100.contains(&inactive_val), "{mode:?}:\n{text_100}");
        assert_eq!(
            row_fg_for_text(&buf_100, "-150 ms lead"),
            Some(Color::Gray),
            "inactive lead should render in a muted tone when not highlighted"
        );
        assert_eq!(
            app.settings.current.visuals.visual_delay_ms, -150,
            "rendering non-Stems must never clamp stored lead to zero"
        );

        // Even at 80x24, active Stems lead and inactive non-Stems lead render distinctly.
        app.settings_view.option = 4;
        let text_80 = buffer_to_string(&render_settings_to_buffer(&app, 80, 24, None));
        assert!(text_80.contains("-150 ms lead"), "{mode:?}:\n{text_80}");
        assert!(text_80.contains("inact"), "{mode:?}:\n{text_80}");
    }

    // Narrow footer keeps `←/→ adjust` and `esc back` cleanly when `enter reset` does not fit.
    app.settings_view.option = 4;
    let narrow_46 = buffer_to_string(&render_settings_to_buffer(&app, 46, 14, None));
    assert!(narrow_46.contains("←/→ adjust"), "{narrow_46}");
    assert!(narrow_46.contains("esc back"), "{narrow_46}");

    // Switching mode via the ReactiveVisuals picker preserves persisted lead untouched.
    let app_state = Arc::new(Mutex::new(visuals_settings_app(ReactiveMode::Stems, false)));
    app_state
        .lock()
        .unwrap()
        .settings
        .current
        .visuals
        .visual_delay_ms = -200;
    open_settings_row(&app_state, 1, 3); // ReactiveVisuals
    press(
        &app_state,
        &[
            KeyCode::Enter,
            KeyCode::Home,
            KeyCode::Down, // Bands
            KeyCode::Enter,
            KeyCode::Char('a'),
        ],
    );
    {
        let guard = app_state.lock().unwrap();
        assert_eq!(guard.settings.current.visuals.reactive, ReactiveMode::Bands);
        assert_eq!(
            guard.settings.current.visuals.visual_delay_ms, -200,
            "leaving Stems must preserve persisted lead offset"
        );
    }
}

#[test]
fn refresh_rate_selector_steps_presets_to_uncapped_and_formats_labels() {
    // Default 20 fps formats cleanly and produces a 50ms frame interval.
    let mut settings = crate::settings::SettingsHandler::fallback();
    assert_eq!(settings.current.visuals.refresh_rate, 20);
    assert_eq!(
        SettingsOption::RefreshRate.value(&settings.current),
        "20 fps"
    );
    assert_eq!(refresh_rate_interval(20), Some(Duration::from_millis(50)));
    assert_eq!(
        refresh_rate_interval(crate::settings::REFRESH_RATE_UNCAPPED),
        None
    );

    // Hand-edited values below min or above max clamp cleanly for capped pacing
    // while stepping moves cleanly onto the bounded preset list.
    assert_eq!(
        refresh_rate_interval(1),
        refresh_rate_interval(crate::settings::REFRESH_RATE_MIN)
    );
    assert_eq!(
        refresh_rate_interval(500),
        refresh_rate_interval(crate::settings::REFRESH_RATE_MAX)
    );
    assert_eq!(step_refresh_rate(37, true), 45);
    assert_eq!(step_refresh_rate(37, false), 30);
    assert_eq!(
        step_refresh_rate(2, true),
        crate::settings::REFRESH_RATE_MIN
    );
    assert_eq!(
        step_refresh_rate(2, false),
        crate::settings::REFRESH_RATE_MIN
    );
    assert_eq!(
        step_refresh_rate(300, true),
        crate::settings::REFRESH_RATE_UNCAPPED
    );
    assert_eq!(
        step_refresh_rate(300, false),
        crate::settings::REFRESH_RATE_MAX
    );

    // Full walk right from 5 fps visits every preset through 240 fps then uncapped (0),
    // then saturates at uncapped.
    let mut current = crate::settings::REFRESH_RATE_MIN;
    let mut visited = vec![current];
    for _ in 0..REFRESH_RATE_PRESETS.len() {
        current = step_refresh_rate(current, true);
        visited.push(current);
    }
    let mut expected = REFRESH_RATE_PRESETS.to_vec();
    expected.push(crate::settings::REFRESH_RATE_UNCAPPED);
    assert_eq!(visited, expected);
    assert_eq!(
        step_refresh_rate(crate::settings::REFRESH_RATE_UNCAPPED, true),
        crate::settings::REFRESH_RATE_UNCAPPED
    );

    // Stepping left from uncapped returns to 240 fps, then walks back down to 5 fps and saturates.
    let mut back = vec![current];
    for _ in 0..REFRESH_RATE_PRESETS.len() {
        current = step_refresh_rate(current, false);
        back.push(current);
    }
    expected.reverse();
    assert_eq!(back, expected);
    assert_eq!(
        step_refresh_rate(crate::settings::REFRESH_RATE_MIN, false),
        crate::settings::REFRESH_RATE_MIN
    );

    // Settings panel displays "uncapped" for persisted 0 and applies None frame_interval.
    settings.current.visuals.refresh_rate = crate::settings::REFRESH_RATE_UNCAPPED;
    let app_state = Arc::new(Mutex::new(TuiApp::new(settings)));
    assert_eq!(app_state.lock().unwrap().frame_interval, None);
    open_settings_row(&app_state, 1, 2); // Visuals -> refresh rate

    // Pressing Right at uncapped consumes key without dirtying or queueing an effect.
    let inbox = press_collecting(&app_state, &[KeyCode::Right]);
    assert!(
        inbox.pop().is_none(),
        "right at uncapped must not leak seek"
    );
    {
        let app = app_state.lock().unwrap();
        assert!(!app.settings.is_dirty());
        let rendered = buffer_to_string(&render_settings_to_buffer(&app, 80, 24, None));
        assert!(rendered.contains("refresh rate"), "{rendered}");
        assert!(rendered.contains("uncapped"), "{rendered}");
    }

    // Stepping Left switches back to 240 fps and updates frame_interval on plan_frame.
    press(&app_state, &[KeyCode::Left]);
    {
        let mut app = app_state.lock().unwrap();
        assert_eq!(
            app.settings.current.visuals.refresh_rate,
            crate::settings::REFRESH_RATE_MAX
        );
        app.process_pending_effects();
        assert_eq!(
            app.frame_interval,
            refresh_rate_interval(crate::settings::REFRESH_RATE_MAX)
        );
    }

    // Stepping Right back to uncapped clears frame_interval to None on plan_frame.
    press(&app_state, &[KeyCode::Right]);
    {
        let mut app = app_state.lock().unwrap();
        assert_eq!(
            app.settings.current.visuals.refresh_rate,
            crate::settings::REFRESH_RATE_UNCAPPED
        );
        app.process_pending_effects();
        assert_eq!(app.frame_interval, None);
    }
}

#[test]
fn frame_scheduling_subtracts_render_time_and_handles_early_or_burst_events() {
    let start = Instant::now();
    let interval = Some(Duration::from_millis(50));

    // Budget measured from frame start subtracts setup/render time and clamps at zero.
    assert_eq!(
        remaining_frame_budget(start, start + Duration::from_millis(12), interval),
        Duration::from_millis(38)
    );
    assert_eq!(
        remaining_frame_budget(start, start + Duration::from_millis(50), interval),
        Duration::ZERO
    );
    assert_eq!(
        remaining_frame_budget(start, start + Duration::from_millis(80), interval),
        Duration::ZERO
    );
    assert_eq!(
        remaining_frame_budget(start, start + Duration::from_millis(10), None),
        Duration::ZERO
    );

    // Capped frame: early key press, key release, and resize are consumed immediately,
    // without causing an early redraw before the interval elapses.
    let clock = std::cell::Cell::new(start + Duration::from_millis(10));
    let scheduled = RefCell::new(VecDeque::from([
        (
            Duration::from_millis(8),
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('p'),
                crossterm::event::KeyModifiers::NONE,
            )),
        ),
        (
            Duration::from_millis(5),
            Event::Key(crossterm::event::KeyEvent::new_with_kind(
                KeyCode::Char('p'),
                crossterm::event::KeyModifiers::NONE,
                KeyEventKind::Release,
            )),
        ),
        (Duration::from_millis(7), Event::Resize(120, 40)),
    ]));
    let mut poll_timeouts = Vec::new();
    let mut handled_keys = Vec::new();
    let mut sleeps = Vec::new();
    let outcome = pump_frame_events(
        start,
        interval,
        || clock.get(),
        |timeout| {
            poll_timeouts.push(timeout);
            if let Some((after, _)) = scheduled.borrow().front() {
                if *after <= timeout {
                    clock.set(clock.get() + *after);
                    return Ok(true);
                }
            }
            clock.set(clock.get() + timeout);
            Ok(false)
        },
        || Ok(scheduled.borrow_mut().pop_front().unwrap().1),
        |d| {
            sleeps.push(d);
            clock.set(clock.get() + d);
        },
        |code| {
            handled_keys.push(code);
            false
        },
    )
    .unwrap();

    assert_eq!(outcome, FrameWaitOutcome::Continue);
    assert_eq!(handled_keys, vec![KeyCode::Char('p')]);
    assert_eq!(
        poll_timeouts,
        vec![
            Duration::from_millis(40),
            Duration::from_millis(32),
            Duration::from_millis(27),
            Duration::from_millis(20),
        ]
    );
    assert!(sleeps.is_empty());
    assert_eq!(clock.get().duration_since(start), Duration::from_millis(50));

    // Capped frame: quit key exits immediately without waiting for the rest of the interval.
    let quit_clock = std::cell::Cell::new(start + Duration::from_millis(10));
    let quit_events = RefCell::new(VecDeque::from([Event::Key(
        crossterm::event::KeyEvent::new(KeyCode::Char('q'), crossterm::event::KeyModifiers::NONE),
    )]));
    let outcome = pump_frame_events(
        start,
        interval,
        || quit_clock.get(),
        |_timeout| {
            quit_clock.set(quit_clock.get() + Duration::from_millis(5));
            Ok(!quit_events.borrow().is_empty())
        },
        || Ok(quit_events.borrow_mut().pop_front().unwrap()),
        |_| panic!("quit must not sleep"),
        |code| matches!(code, KeyCode::Char('q')),
    )
    .unwrap();
    assert_eq!(outcome, FrameWaitOutcome::Quit);
    assert_eq!(
        quit_clock.get().duration_since(start),
        Duration::from_millis(15)
    );

    // Capped frame overrun: draw exceeded interval, yet ready input is still drained with ZERO timeout.
    let overrun_events = RefCell::new(VecDeque::from([Event::Key(
        crossterm::event::KeyEvent::new(KeyCode::Char('n'), crossterm::event::KeyModifiers::NONE),
    )]));
    let mut overrun_polls = Vec::new();
    let mut overrun_keys = Vec::new();
    let outcome = pump_frame_events(
        start,
        interval,
        || start + Duration::from_millis(75),
        |timeout| {
            overrun_polls.push(timeout);
            Ok(!overrun_events.borrow().is_empty())
        },
        || Ok(overrun_events.borrow_mut().pop_front().unwrap()),
        |_| panic!("overrun frame must not sleep"),
        |code| {
            overrun_keys.push(code);
            false
        },
    )
    .unwrap();
    assert_eq!(outcome, FrameWaitOutcome::Continue);
    assert_eq!(overrun_keys, vec![KeyCode::Char('n')]);
    assert_eq!(overrun_polls, vec![Duration::ZERO, Duration::ZERO]);

    // Capped frame flood: stops after MAX_EVENTS_PER_FRAME and sleeps the remaining frame budget
    // so an event burst cannot trigger an early redraw.
    let flood_clock = std::cell::Cell::new(start + Duration::from_millis(10));
    let mut flood_reads = 0usize;
    let mut flood_sleeps = Vec::new();
    let outcome = pump_frame_events(
        start,
        interval,
        || flood_clock.get(),
        |_| Ok(true),
        || {
            flood_reads += 1;
            Ok(Event::Resize(100, 30))
        },
        |d| {
            flood_sleeps.push(d);
            flood_clock.set(flood_clock.get() + d);
        },
        |_| false,
    )
    .unwrap();
    assert_eq!(outcome, FrameWaitOutcome::Continue);
    assert_eq!(flood_reads, MAX_EVENTS_PER_FRAME);
    assert_eq!(flood_sleeps, vec![Duration::from_millis(40)]);
    assert_eq!(
        flood_clock.get().duration_since(start),
        Duration::from_millis(50)
    );

    // Uncapped frame: polls strictly with ZERO timeout, drains bounded events, never sleeps.
    let mut uncapped_polls = Vec::new();
    let mut uncapped_reads = 0usize;
    let outcome = pump_frame_events(
        start,
        None,
        || start + Duration::from_millis(2),
        |timeout| {
            uncapped_polls.push(timeout);
            Ok(true)
        },
        || {
            uncapped_reads += 1;
            Ok(Event::Resize(80, 24))
        },
        |_| panic!("uncapped frame must never sleep"),
        |_| false,
    )
    .unwrap();
    assert_eq!(outcome, FrameWaitOutcome::Continue);
    assert_eq!(uncapped_reads, MAX_EVENTS_PER_FRAME);
    assert!(uncapped_polls.iter().all(|d| d.is_zero()));
}

#[test]
fn live_reactive_cues_interpolate_one_frame_sample_and_reset_on_transitions() {
    let mut app = visuals_settings_app(ReactiveMode::Stems, false);
    let t0 = Instant::now();
    let first = crate::reactive::Cues {
        stems: Some([0.0, 0.2, 0.2, 0.2]),
        stem_rms: Some([0.1, 0.1, 0.1, 0.1]),
        beat_meter: Some(0.25),
        ..Default::default()
    };
    let t1 = t0 + Duration::from_millis(50);
    let second = crate::reactive::Cues {
        stems: Some([0.9, 0.8, 0.8, 0.8]),
        stem_rms: Some([0.4, 0.2, 0.1, 0.05]),
        beat_meter: Some(0.75),
        ..Default::default()
    };

    app.update_live_reactive_cues(1, true, t0, first);
    app.update_live_reactive_cues(1, true, t1, second);

    // Raw field holds the latest pushed cue; snapshot() uses it directly.
    assert_eq!(app.reactive_cues, second);
    assert_eq!(app.snapshot().reactive_cues, second);

    // Live frame snapshot_at() interpolates continuous stem surfaces halfway while
    // feeding the exact same sample to both animation chrome and settings meters.
    let t_mid = t1 + Duration::from_millis(25);
    let mid_snap = app.snapshot_at(t_mid);
    assert_eq!(mid_snap.reactive_cues.stems, Some([0.9, 0.5, 0.5, 0.5]));
    let meters = mid_snap
        .settings
        .as_ref()
        .and_then(|s| s.visual_meters.as_ref())
        .expect("Visuals meters present");
    assert_eq!(meters.stem_rms, mid_snap.reactive_cues.stem_rms);
    assert_eq!(meters.beat_meter, mid_snap.reactive_cues.beat_meter);
    assert_eq!(meters.stem_rms, second.stem_rms);
    assert_eq!(meters.beat_meter, second.beat_meter);

    // Direct update_reactive_cues clears interpolation and behaves instant in snapshot().
    let direct = crate::reactive::Cues {
        stems: Some([0.1, 0.3, 0.4, 0.5]),
        ..Default::default()
    };
    app.update_reactive_cues(direct);
    assert_eq!(app.snapshot().reactive_cues, direct);
    assert_eq!(app.snapshot_at(t_mid).reactive_cues, Default::default());

    // 1. update_track clears both raw and interpolated cues.
    app.update_live_reactive_cues(1, true, t1, second);
    assert_eq!(app.snapshot_at(t1).reactive_cues, second);
    app.update_track(Entry {
        name: "Next Song".into(),
        url: "https://example.com/next".into(),
        ..Default::default()
    });
    assert_eq!(app.reactive_cues, Default::default());
    assert_eq!(app.snapshot_at(t1).reactive_cues, Default::default());

    // 2. apply_visual_delay clears both raw and interpolated cues.
    app.update_live_reactive_cues(1, true, t1, second);
    assert_eq!(app.snapshot_at(t1).reactive_cues, second);
    app.apply_visual_delay(crate::settings::VISUAL_DELAY_STEP_MS);
    assert_eq!(app.reactive_cues, Default::default());
    assert_eq!(app.snapshot_at(t1).reactive_cues, Default::default());

    // 3. Pause gates immediately AND clears interpolation so quick resume before the
    //    next player tick never flashes stale pre-pause cues.
    app.update_live_reactive_cues(1, true, t1, second);
    assert_eq!(app.snapshot_at(t1).reactive_cues, second);
    app.update_paused(true);
    let paused_snap = app.snapshot_at(t1);
    assert_eq!(paused_snap.reactive_cues, Default::default());
    assert_eq!(
        paused_snap
            .settings
            .as_ref()
            .and_then(|s| s.visual_meters.as_ref())
            .unwrap()
            .stem_rms,
        None
    );
    app.update_paused(false);
    assert_eq!(
        app.snapshot_at(t1).reactive_cues,
        Default::default(),
        "resuming before a fresh tick must not replay stale pre-pause interpolation"
    );

    // 4. Reactive mode switch via apply_picker clears both raw and interpolated cues.
    app.update_live_reactive_cues(1, true, t1, second);
    assert_eq!(app.snapshot_at(t1).reactive_cues, second);
    app.settings_picker = Some(SettingsPicker::Reactive {
        staged: ReactiveMode::Bands,
        cursor: 1,
    });
    app.apply_picker();
    assert_eq!(app.settings.current.visuals.reactive, ReactiveMode::Bands);
    assert_eq!(app.reactive_cues, Default::default());
    assert_eq!(app.snapshot_at(t1).reactive_cues, Default::default());
}

#[test]
fn cycling_log_level_emits_apply_log_level_effect() {
    let app_state = picker_app();
    let category = SettingsCategory::ALL
        .iter()
        .position(|c| *c == SettingsCategory::Observability)
        .unwrap();
    let option = SettingsCategory::Observability
        .options()
        .iter()
        .position(|o| *o == SettingsOption::LogLevel)
        .unwrap();
    open_settings_row(&app_state, category, option);

    press(&app_state, &[KeyCode::Enter]);
    let guard = app_state.lock().unwrap();
    assert_eq!(
        guard.settings.current.observability.log_level,
        crate::settings::LogLevel::Debug
    );
    assert!(guard
        .pending_effects
        .contains(&SettingsEffect::ApplyLogLevel(
            crate::settings::LogLevel::Debug
        )));
}

#[test]
fn visual_line_from_sides_grows_inward_and_supports_center_and_off() {
    let bass_only = crate::reactive::Cues {
        bands: [0.6, 0.0, 0.0],
        bass: 0.7,
        ..Default::default()
    };

    let sides = reactive::divider_line(40, None, bass_only, crate::settings::VisualLineMode::Sides);
    assert_eq!(sides.spans[0].content, "━");
    assert_eq!(sides.spans[39].content, "━");
    assert_eq!(sides.spans[20].content, "─");

    let center =
        reactive::divider_line(40, None, bass_only, crate::settings::VisualLineMode::Center);
    assert_eq!(center.spans[0].content, "─");
    assert_eq!(center.spans[39].content, "─");
    assert_eq!(center.spans[20].content, "━");

    let off = reactive::divider_line(40, None, bass_only, crate::settings::VisualLineMode::Off);
    assert_eq!(off.spans.len(), 1);
    assert_eq!(off.spans[0].content, "─".repeat(40));
}

#[test]
fn background_glow_patterns_and_intensity_settings_vary_output_and_respect_off() {
    let mut app = glow_app(ArtworkMode::Immersive);
    let mut art = glow_art(100, 24);
    app.settings.current.visuals.reactive = ReactiveMode::Stems;
    app.update_reactive_cues(crate::reactive::Cues {
        stems: Some([0.85, 0.85, 0.85, 0.85]),
        ..Default::default()
    });

    app.settings.current.visuals.glow_pattern = crate::settings::GlowPattern::Off;
    let (_, off_buf) = render_player(&mut app, &mut art, 100, 24);

    app.settings.current.visuals.glow_pattern = crate::settings::GlowPattern::Sparkle;
    app.settings.current.visuals.glow_intensity_pct = 100;
    let (_, sparkle_buf) = render_player(&mut app, &mut art, 100, 24);

    app.settings.current.visuals.glow_pattern = crate::settings::GlowPattern::Grain;
    let (_, grain_buf) = render_player(&mut app, &mut art, 100, 24);

    app.settings.current.visuals.glow_pattern = crate::settings::GlowPattern::Waves;
    let (_, waves_buf) = render_player(&mut app, &mut art, 100, 24);

    app.settings.current.visuals.glow_pattern = crate::settings::GlowPattern::Smooth;
    app.settings.current.visuals.glow_intensity_pct = 50;
    let (_, smooth_50_buf) = render_player(&mut app, &mut art, 100, 24);
    app.settings.current.visuals.glow_intensity_pct = 150;
    let (_, smooth_150_buf) = render_player(&mut app, &mut art, 100, 24);

    assert_ne!(off_buf, sparkle_buf);
    assert_ne!(sparkle_buf, grain_buf);
    assert_ne!(sparkle_buf, waves_buf);
    assert_ne!(grain_buf, waves_buf);
    assert_ne!(smooth_50_buf, smooth_150_buf);
    assert_ne!(off_buf, smooth_50_buf);

    // Cycle and step controls in Visuals settings update live config, and
    // clamping at the ceiling does not dirty settings.
    let app_state = picker_app();
    open_settings_row(&app_state, 1, 5); // visual line
    press(&app_state, &[KeyCode::Enter]);
    assert_eq!(
        app_state
            .lock()
            .unwrap()
            .settings
            .current
            .visuals
            .visual_line,
        crate::settings::VisualLineMode::Center
    );
    open_settings_row(&app_state, 1, 6); // bg pattern
    press(&app_state, &[KeyCode::Enter]);
    assert_eq!(
        app_state
            .lock()
            .unwrap()
            .settings
            .current
            .visuals
            .glow_pattern,
        crate::settings::GlowPattern::Grain
    );
    open_settings_row(&app_state, 1, 7); // bg glow
    press(&app_state, &[KeyCode::Right, KeyCode::Right]);
    assert_eq!(
        app_state
            .lock()
            .unwrap()
            .settings
            .current
            .visuals
            .glow_intensity_pct,
        150
    );

    let clamped_app = picker_app();
    clamped_app
        .lock()
        .unwrap()
        .settings
        .current
        .visuals
        .glow_intensity_pct = 150;
    open_settings_row(&clamped_app, 1, 7);
    press(&clamped_app, &[KeyCode::Right]);
    assert!(!clamped_app.lock().unwrap().settings.is_dirty());
}
