//! Terminal rendering and the input/playback loop.
//!
//! This is the only module that knows about `ratatui`; everything it draws and
//! every key it forwards is handled by [`crate::app`].

use std::io;
use std::time::{Duration, Instant};

use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::crossterm::event::{
    self, Event as CtEvent, KeyCode as CtKeyCode, KeyEvent, KeyEventKind, KeyModifiers,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::layout::{Constraint, Direction, Layout, Rect as Area};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::{Frame, Terminal};

use crate::app::{App, Mode, Screen};
use crate::browser::{Browser, Entry};
use crate::chooser::ChooserKind;
use crate::code::{highlight, TokenKind};
use crate::key::{Key, KeyCode};

/// Longest the loop sleeps before polling input again. This caps how long a
/// key press can wait while playback is idle, and bounds redraw latency.
const FRAME: Duration = Duration::from_millis(16);

/// Background used to band the row the engine is currently playing.
const PLAY_ROW_BG: Color = Color::Rgb(0, 64, 40);
/// Foreground for text on the currently playing row.
const PLAY_ROW_FG: Color = Color::White;
/// Marks the row the engine is currently playing, left of the first column.
const PLAY_ROW_MARK: char = '▶';
/// Marks the configured playback start row in the same column as the playhead
/// marker; its color distinguishes it.
const START_ROW_MARK: char = '▶';
/// Foreground of the playback start-row marker.
const START_ROW_FG: Color = Color::Yellow;
/// Background of the brush (edit-mode cursor rectangle).
const BRUSH_BG: Color = Color::Rgb(0, 48, 96);
/// Background of a selection outside the brush.
const SELECTION_BG: Color = Color::Rgb(0, 40, 90);
/// Background where the brush and selection overlap.
const BRUSH_SELECTION_BG: Color = Color::Rgb(0, 56, 108);
/// Separates the hex coordinate labels of the chooser grid.
const CHOOSER_MARK: char = '·';
/// Background of the row/column a partially typed chooser byte selects.
const CHOOSER_AXIS_BG: Color = Color::Rgb(24, 48, 72);

/// Runs the interactive application until the user quits.
pub fn run(app: &mut App) -> io::Result<()> {
    run_with(app, |_| {})
}

/// Runs the application, calling `on_tick` once per frame for side effects.
pub fn run_with(app: &mut App, mut on_tick: impl FnMut(&mut App)) -> io::Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    let result = event_loop(&mut terminal, app, &mut on_tick);
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    result
}

fn event_loop<B: Backend>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    on_tick: &mut impl FnMut(&mut App),
) -> io::Result<()> {
    let mut last = Instant::now();
    let mut playing_row = app.playhead_row();
    let mut dirty = true;
    while !app.should_quit() {
        on_tick(app);
        // Redrawing is what costs time, and it happens *before* the poll, so a
        // slow frame would delay the next event. Only repaint when something
        // visible changed: a key, a resize, or the playing row moving.
        if dirty {
            terminal.draw(|frame| draw(frame, app))?;
            dirty = false;
        }
        // Sleep only as long as the next event allows, so events leave when
        // they are due instead of at the end of the next frame. `FRAME` caps
        // the wait so input stays responsive when nothing is scheduled.
        let timeout = app.next_event_in().map_or(FRAME, |next| next.min(FRAME));
        if event::poll(timeout)? {
            match event::read()? {
                CtEvent::Key(key) if key.kind == KeyEventKind::Press => {
                    if let Some(converted) = convert_key(key) {
                        app.handle_key(converted);
                    }
                }
                CtEvent::Resize(..) => {}
                _ => {}
            }
            dirty = true;
        }
        let now = Instant::now();
        let delta = now.duration_since(last);
        last = now;
        if app.is_playing() {
            app.tick_playback(delta.as_micros() as u64);
            if app.playhead_row() != playing_row {
                playing_row = app.playhead_row();
                dirty = true;
            }
            if !app.is_playing() {
                // The pattern ended: repaint once to clear the playhead.
                dirty = true;
            }
        }
    }
    Ok(())
}

fn convert_key(key: KeyEvent) -> Option<Key> {
    let code = match key.code {
        CtKeyCode::Char(c) => KeyCode::Char(c),
        CtKeyCode::Enter => KeyCode::Enter,
        CtKeyCode::Esc => KeyCode::Esc,
        CtKeyCode::Backspace => KeyCode::Backspace,
        CtKeyCode::Delete => KeyCode::Delete,
        CtKeyCode::Insert => KeyCode::Insert,
        CtKeyCode::Left => KeyCode::Left,
        CtKeyCode::Right => KeyCode::Right,
        CtKeyCode::Up => KeyCode::Up,
        CtKeyCode::Down => KeyCode::Down,
        CtKeyCode::PageUp => KeyCode::PageUp,
        CtKeyCode::PageDown => KeyCode::PageDown,
        CtKeyCode::Home => KeyCode::Home,
        CtKeyCode::End => KeyCode::End,
        CtKeyCode::Tab | CtKeyCode::BackTab => KeyCode::Tab,
        CtKeyCode::F(n) => KeyCode::Function(n),
        _ => return None,
    };
    let back_tab = matches!(key.code, CtKeyCode::BackTab);
    Some(Key {
        code,
        ctrl: key.modifiers.contains(KeyModifiers::CONTROL),
        shift: key.modifiers.contains(KeyModifiers::SHIFT) || back_tab,
        alt: key.modifiers.contains(KeyModifiers::ALT),
    })
}

fn draw(frame: &mut Frame, app: &App) {
    let area = frame.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
        ])
        .split(area);
    draw_header(frame, app, chunks[0]);
    match app.screen() {
        Screen::Help => draw_help(frame, chunks[1]),
        Screen::Browser => draw_browser(frame, app, chunks[1]),
        Screen::Pattern => draw_pattern(frame, app, chunks[1]),
        Screen::Code => draw_code(frame, app, chunks[1]),
    }
    if app.mode() == Mode::Chooser {
        draw_chooser(frame, app, area);
    }
    draw_status(frame, app, chunks[2]);
    if app.mode() == Mode::Command {
        draw_completions(frame, app, area);
    }
}

fn draw_header(frame: &mut Frame, app: &App, area: Area) {
    let composition = &app.project().composition;
    let (mode_label, mode_style) = match app.mode() {
        Mode::Play => (
            "PLAY",
            Style::default()
                .fg(Color::White)
                .bg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        ),
        Mode::Rec => (
            "REC",
            Style::default()
                .fg(Color::White)
                .bg(Color::Red)
                .add_modifier(Modifier::BOLD),
        ),
        Mode::Edit => (
            "EDIT",
            Style::default()
                .fg(Color::White)
                .bg(Color::Blue)
                .add_modifier(Modifier::BOLD),
        ),
        Mode::Command => ("CMD", Style::default().fg(Color::Yellow)),
        Mode::Chooser => ("CHOOSE", Style::default().fg(Color::Yellow)),
    };
    let screen = match app.screen() {
        Screen::Help => "HELP".to_string(),
        Screen::Browser => "FILES".to_string(),
        Screen::Pattern => format!(
            "PAT {:02X}  LPB {}",
            app.current_pattern().value(),
            app.pattern().lpb()
        ),
        Screen::Code => format!("MOD {:02X}", app.module_id()),
    };
    let line = Line::from(vec![
        Span::styled(" mtrak ", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(format!(
            " BPM {}  TPB {}  {}  ROOT {}  ",
            composition.bpm(),
            composition.tpb(),
            screen,
            mtrak_core::settings::format_note(app.settings().root),
        )),
        Span::raw(if app.transpose() == 0 {
            String::new()
        } else {
            format!("TRANS {:+}  ", app.transpose())
        }),
        Span::styled(format!("{mode_label:<4}"), mode_style),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn draw_help(frame: &mut Frame, area: Area) {
    let block = Block::default().borders(Borders::ALL).title(" help ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let text = vec![
        Line::raw("F1 help   F2 files   F3 pattern   F4 code"),
        Line::raw(""),
        Line::raw("Files:   arrows move  enter open  left/right directory"),
        Line::raw("         type to filter  bksp/alt-bksp edit  esc clears"),
        Line::raw("Pattern: arrows move  hex types  enter edits  alt-enter choose"),
        Line::raw("         ctrl-p play  ctrl-r record  ctrl-e edit"),
        Line::raw("         space play  S start row  o offsets  : command"),
        Line::raw("         alt-0..9 record step  ctrl-y redo  ctrl-s save"),
        Line::raw("         F7/F8 transpose -/+ octave  :transpose N"),
        Line::raw("         alt-. all notes off  esc stops playback"),
        Line::raw("Code:    alt-enter choose module  F5 reload  ctrl-z undo"),
        Line::raw("Command: tab completes :r and :w paths (type to filter)"),
        Line::raw("         arrows pick, tab/enter use, esc closes"),
        Line::raw("         ctrl-a/e home/end  ctrl-k/u kill  alt-bksp word"),
    ];
    frame.render_widget(Paragraph::new(text), inner);
}

fn draw_browser(frame: &mut Frame, app: &App, area: Area) {
    let block = Block::default().borders(Borders::ALL).title(" files ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let Some(browser) = app.browser() else {
        return;
    };
    if inner.width < 2 || inner.height < 1 {
        return;
    }
    let path: String = browser
        .directory()
        .display()
        .to_string()
        .chars()
        .take(inner.width as usize)
        .collect();
    let mut lines = vec![Line::from(Span::styled(
        path,
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    ))];
    let rows = inner.height.saturating_sub(1) as usize;
    if rows == 0 {
        frame.render_widget(Paragraph::new(lines), inner);
        return;
    }
    let visible = browser.visible_entries();
    let selected = visible
        .iter()
        .position(|entry| browser.is_selected(&entry.name));
    let offset = selected.map_or(0, |index| scroll_offset(index, visible.len(), rows));
    for entry in visible.iter().skip(offset).take(rows) {
        let line = Line::from(browser_entry_spans(
            browser,
            entry,
            browser.is_selected(&entry.name),
        ));
        lines.push(line);
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn browser_entry_spans(browser: &Browser, entry: &Entry, selected: bool) -> Vec<Span<'static>> {
    let base = if selected {
        Style::default()
            .fg(Color::White)
            .bg(Color::Blue)
            .add_modifier(Modifier::BOLD)
    } else if entry.is_dir() {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default()
    };
    let highlight = base.fg(Color::Yellow).add_modifier(Modifier::BOLD);
    let chars: Vec<char> = entry.name.chars().collect();
    let mut spans = Vec::new();
    let mut cursor = 0;
    for (start, end) in browser.highlights(&entry.name) {
        if start > cursor {
            spans.push(Span::styled(
                chars[cursor..start].iter().collect::<String>(),
                base,
            ));
        }
        spans.push(Span::styled(
            chars[start..end.min(chars.len())]
                .iter()
                .collect::<String>(),
            highlight,
        ));
        cursor = end;
    }
    if cursor < chars.len() {
        spans.push(Span::styled(
            chars[cursor..].iter().collect::<String>(),
            base,
        ));
    }
    if entry.is_dir() {
        spans.push(Span::styled("/", base));
    }
    spans
}

fn draw_pattern(frame: &mut Frame, app: &App, area: Area) {
    let title = format!(" pattern {:02X} ", app.current_pattern().value());
    let block = Block::default().borders(Borders::ALL).title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 8 || inner.height < 2 {
        return;
    }

    let pattern = app.pattern();
    let rows = pattern.row_count();
    let tracks = pattern.track_count();
    let lpb = pattern.lpb() as usize;
    let offsets = app.offsets_visible();
    let npc = app.nibbles_per_cell();
    // Each rendered track cell has one trailing separator. Offset-visible
    // cells also contain the `+` separator between event and offset nibbles.
    let cell_w = npc + if offsets { 2 } else { 1 };
    // Row number, play marker, and the separating space.
    let label_w = 6usize;
    let visible_tracks = (((inner.width as usize).saturating_sub(label_w)) / cell_w)
        .max(1)
        .min(tracks);
    let visible_rows = (inner.height as usize).saturating_sub(1).max(1);
    let (cursor_row, cursor_track, cursor_nibble) = app.cursor();
    let view_row = if app.is_playing() && app.follows_playhead() {
        app.playhead_row()
    } else {
        cursor_row
    };
    let row_off = scroll_offset(view_row, rows, visible_rows);
    let track_off = app.track_view_offset(visible_tracks);
    let selection = app.selection_bounds();
    let brush = app.brush_rect();
    let note_mode = matches!(app.mode(), Mode::Play | Mode::Rec);
    let cursor_char = if cursor_nibble < 8 {
        cursor_nibble
    } else {
        cursor_nibble + 1
    };

    let mut lines: Vec<Line> = Vec::new();
    let mut header = vec![Span::styled(
        format!("{:>4}  ", "row"),
        Style::default().fg(Color::DarkGray),
    )];
    for track in track_off..(track_off + visible_tracks).min(tracks) {
        let label = format!("{track:02X}");
        let padding = " ".repeat(cell_w.saturating_sub(label.len()));
        header.push(Span::styled(
            format!("{label}{padding}"),
            Style::default().fg(Color::Yellow),
        ));
    }
    lines.push(Line::from(header));

    for row in row_off..(row_off + visible_rows).min(rows) {
        let playing = app.is_playing() && row == app.playhead_row();
        let row_style = if lpb != 0 && row % lpb == 0 {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let row_style = if playing {
            row_style.bg(PLAY_ROW_BG)
        } else {
            row_style
        };
        let mut spans = vec![Span::styled(format!("{row:04X}"), row_style)];
        let starting = row == app.start_row();
        let (marker_style, marker) = if playing {
            (
                Style::default()
                    .fg(PLAY_ROW_FG)
                    .bg(PLAY_ROW_BG)
                    .add_modifier(Modifier::BOLD),
                PLAY_ROW_MARK,
            )
        } else if starting {
            (
                Style::default()
                    .fg(START_ROW_FG)
                    .add_modifier(Modifier::BOLD),
                START_ROW_MARK,
            )
        } else {
            (Style::default(), ' ')
        };
        spans.push(Span::styled(marker.to_string(), marker_style));
        spans.push(Span::styled(" ", row_style));
        for track in track_off..(track_off + visible_tracks).min(tracks) {
            let text = app.cell_text(row, track);
            let invalid_offset =
                offsets && row == cursor_row && track == cursor_track && app.offset_invalid();
            for (i, ch) in text.chars().enumerate() {
                // Map a character index to its nibble column (`+` is the
                // offset separator and has no column).
                let nibble = if i < 8 {
                    Some(i)
                } else if offsets {
                    if i == 8 {
                        None
                    } else {
                        Some(i - 1)
                    }
                } else {
                    Some(i)
                };
                let column = nibble.map(|n| track * npc + n);
                let in_selection = column
                    .map(|c| selection.map(|s| s.contains(row, c)).unwrap_or(false))
                    .unwrap_or(false);
                let in_brush = column.map(|c| brush.contains(row, c)).unwrap_or(false);
                let mut style = match (in_selection, in_brush) {
                    (true, true) => Style::default().bg(BRUSH_SELECTION_BG),
                    (true, false) => Style::default().bg(SELECTION_BG),
                    (false, true) => Style::default().bg(BRUSH_BG),
                    (false, false) => Style::default(),
                };
                // The offset separator and nibbles are dimmer than event
                // characters unless the cursor or an invalid offset overrides
                // the foreground.
                if offsets && i >= 8 {
                    style = style.fg(Color::DarkGray);
                }
                if invalid_offset && i >= 8 {
                    style = style.fg(Color::Red);
                }
                if row == cursor_row && track == cursor_track && i == cursor_char {
                    let cursor_bg = if note_mode {
                        Color::Magenta
                    } else {
                        Color::Blue
                    };
                    style = style
                        .bg(cursor_bg)
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD);
                } else if playing {
                    style = style.fg(PLAY_ROW_FG).add_modifier(Modifier::BOLD);
                    // Keep selection and brush backgrounds visible on top of
                    // the playback band.
                    if !in_selection && !in_brush {
                        style = style.bg(PLAY_ROW_BG);
                    }
                }
                spans.push(Span::styled(ch.to_string(), style));
            }
            spans.push(Span::styled(
                " ",
                if playing {
                    Style::default().bg(PLAY_ROW_BG)
                } else {
                    Style::default()
                },
            ));
        }
        lines.push(Line::from(spans));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn draw_code(frame: &mut Frame, app: &App, area: Area) {
    let readonly = app.module_readonly(app.module_id());
    let title = format!(
        " module {:02X}{} ",
        app.module_id(),
        if readonly { " (built-in)" } else { "" }
    );
    let block = Block::default().borders(Borders::ALL).title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 4 || inner.height < 1 {
        return;
    }
    let editor = app.code_editor();
    let (cursor_line, cursor_col) = editor.cursor();
    let visible = inner.height as usize;
    let scroll = viewport_scroll(app.code_scroll(), cursor_line, editor.line_count(), visible);
    let mut lines: Vec<Line> = Vec::new();
    for line_index in scroll..(scroll + visible).min(editor.line_count()) {
        let chars = editor.line(line_index);
        let spans = highlight_line(chars);
        let mut rendered = vec![Span::styled(
            format!("{:>4} ", line_index + 1),
            Style::default().fg(Color::DarkGray),
        )];
        if line_index == cursor_line {
            rendered.extend(cursor_spans(&spans, cursor_col));
        } else {
            rendered.extend(spans);
        }
        lines.push(Line::from(rendered));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn highlight_line(chars: &[char]) -> Vec<Span<'static>> {
    let spans = highlight(chars);
    let mut rendered = Vec::new();
    let mut cursor = 0;
    for span in spans {
        if span.start > cursor {
            let text: String = chars[cursor..span.start].iter().collect();
            rendered.push(Span::raw(text));
        }
        let text: String = chars[span.start..span.end.min(chars.len())]
            .iter()
            .collect();
        rendered.push(Span::styled(text, token_style(span.kind)));
        cursor = span.end;
    }
    if cursor < chars.len() {
        let text: String = chars[cursor..].iter().collect();
        rendered.push(Span::raw(text));
    }
    rendered
}

/// Draws `spans` with the cursor cell highlighted, preserving token colors.
///
/// A cursor at (or past) the end of the line is shown as a reversed space, so
/// empty lines have a visible cursor too.
fn cursor_spans(spans: &[Span<'static>], cursor_col: usize) -> Vec<Span<'static>> {
    let cursor_style = Style::default().bg(Color::Blue).fg(Color::White);
    let mut rendered = Vec::new();
    let mut index = 0usize;
    let mut cursor_drawn = false;
    for span in spans {
        let chars: Vec<char> = span.content.chars().collect();
        let mut chunk_start = 0usize;
        for (i, ch) in chars.iter().enumerate() {
            if index + i == cursor_col {
                if chunk_start < i {
                    let text: String = chars[chunk_start..i].iter().collect();
                    rendered.push(Span::styled(text, span.style));
                }
                rendered.push(Span::styled(ch.to_string(), span.style.patch(cursor_style)));
                chunk_start = i + 1;
                cursor_drawn = true;
            }
        }
        if chunk_start < chars.len() {
            let text: String = chars[chunk_start..].iter().collect();
            rendered.push(Span::styled(text, span.style));
        }
        index += chars.len();
    }
    if !cursor_drawn {
        rendered.push(Span::styled(" ", cursor_style));
    }
    rendered
}

fn token_style(kind: TokenKind) -> Style {
    match kind {
        TokenKind::Keyword => Style::default().fg(Color::Magenta),
        TokenKind::Symbol => Style::default().fg(Color::Cyan),
        TokenKind::Number => Style::default().fg(Color::Yellow),
        TokenKind::String => Style::default().fg(Color::Green),
        TokenKind::Comment => Style::default().fg(Color::DarkGray),
        TokenKind::Punctuation => Style::default().fg(Color::Gray),
    }
}

fn draw_chooser(frame: &mut Frame, app: &App, area: Area) {
    let Some(chooser) = app.chooser() else {
        return;
    };
    // A row label (`0·`), sixteen two-digit cells with a separating space
    // each, and the popup borders.
    let label_w = 3;
    let width = label_w + 16 * 3 + 2;
    let height = 1 + 16 + 2;
    let popup = centered(area, width as u16, height as u16);
    frame.render_widget(Clear, popup);
    let title = match chooser.kind {
        ChooserKind::Pattern => " patterns ",
        ChooserKind::Code => " modules ",
    };
    let block = Block::default().borders(Borders::ALL).title(title);
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let label_style = Style::default().fg(Color::DarkGray);
    let axis_label_style = label_style.fg(Color::Cyan).add_modifier(Modifier::BOLD);
    // The row (and, after the second digit, the column) picked out by the hex
    // digits typed so far.
    let typed = chooser.typed_row_col();
    let mut lines = Vec::new();
    let mut header = vec![Span::styled(" ".repeat(label_w), label_style)];
    for col in 0..16u8 {
        let style = if typed.is_some_and(|(_, column)| column == Some(col)) {
            axis_label_style
        } else {
            label_style
        };
        header.push(Span::styled(format!("{CHOOSER_MARK}{col:X} "), style));
    }
    lines.push(Line::from(header));
    for row in 0..16u8 {
        let in_row = typed.is_some_and(|(typed_row, _)| typed_row == row);
        let mut spans = vec![Span::styled(
            format!("{row:X}{CHOOSER_MARK} "),
            if in_row {
                axis_label_style
            } else {
                label_style
            },
        )];
        for col in 0..16u8 {
            let id = row * 16 + col;
            let (label, style) = chooser_cell(app, chooser.kind, id);
            let mut style = style;
            let in_col = typed.is_some_and(|(_, column)| column == Some(col));
            if in_row || in_col {
                style = style.bg(CHOOSER_AXIS_BG);
            }
            if id == chooser.cursor {
                style = style
                    .bg(Color::Blue)
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD);
            }
            spans.push(Span::styled(label, style));
            // Keep the guide band continuous across the column gaps.
            spans.push(Span::styled(
                " ",
                if in_row || in_col {
                    Style::default().bg(CHOOSER_AXIS_BG)
                } else {
                    Style::default()
                },
            ));
        }
        lines.push(Line::from(spans));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn chooser_cell(app: &App, kind: ChooserKind, id: u8) -> (String, Style) {
    match kind {
        ChooserKind::Pattern => {
            if app.pattern_exists(id) {
                (format!("{id:02X}"), Style::default().fg(Color::Green))
            } else {
                ("..".to_string(), Style::default().fg(Color::DarkGray))
            }
        }
        ChooserKind::Code => {
            let style = if id == 0 {
                Style::default().fg(Color::Green)
            } else if app.module_readonly(id) {
                Style::default().fg(Color::Yellow)
            } else if id >= 0x80 {
                Style::default().fg(Color::Red)
            } else if app.module_available(id) {
                Style::default().fg(Color::Cyan)
            } else {
                Style::default().fg(Color::DarkGray)
            };
            let label = if app.module_source(id).is_some() {
                format!("{id:02X}")
            } else {
                "..".to_string()
            };
            (label, style)
        }
    }
}

fn draw_status(frame: &mut Frame, app: &App, area: Area) {
    if app.mode() == Mode::Command {
        let style = if app.command_failed() {
            Style::default().fg(Color::Red)
        } else {
            Style::default().fg(Color::Yellow)
        };
        let text = app.input_text();
        let cursor = app.input_cursor();
        let mut spans = vec![Span::styled(":", style)];
        for (i, ch) in text.chars().enumerate() {
            let mut char_style = style;
            if i == cursor {
                char_style = char_style.add_modifier(Modifier::REVERSED);
            }
            spans.push(Span::styled(ch.to_string(), char_style));
        }
        if cursor >= text.chars().count() {
            spans.push(Span::styled(" ", style.add_modifier(Modifier::REVERSED)));
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
        return;
    }
    if app.mode() == Mode::Chooser {
        let line = Line::from(Span::styled(
            "arrows move  hex jumps  enter accept  esc cancel  ctrl-c/x/v copy/cut/paste",
            Style::default().fg(Color::DarkGray),
        ));
        frame.render_widget(Paragraph::new(line), area);
        return;
    }
    let line = match app.message() {
        Some(message) if message.is_error => Line::from(Span::styled(
            message.text.clone(),
            Style::default().fg(Color::Red),
        )),
        Some(message) => Line::from(Span::styled(
            message.text.clone(),
            Style::default().fg(Color::Green),
        )),
        None => {
            let hint = match app.screen() {
                Screen::Help => "F2 files  F3 pattern  F4 code  ctrl-q quit",
                Screen::Browser => {
                    "arrows move  enter open  left/right dir  type filter  : command  esc clear"
                }
                Screen::Pattern => {
                    "space play  S start  F7/F8 trsp  ctrl-p/r/e  : command  esc stop"
                }
                Screen::Code => "alt-enter choose module  F5 reload  ctrl-z undo  ctrl-s save",
            };
            Line::from(Span::styled(hint, Style::default().fg(Color::DarkGray)))
        }
    };
    frame.render_widget(Paragraph::new(line), area);
}

/// Draws the open path-completion menu just above the status line.
fn draw_completions(frame: &mut Frame, app: &App, area: Area) {
    let Some((values, matches, selected)) = app.path_completions() else {
        return;
    };
    if matches.is_empty() {
        return;
    }
    let mut visible = matches.len().min(10);
    let max_height = area.height.saturating_sub(1);
    let height = (visible as u16 + 2).min(max_height);
    if height < 3 {
        return;
    }
    visible = (height - 2) as usize;
    let offset = selected.saturating_sub(visible.saturating_sub(1));
    // Only the rows that fit on screen matter for the width: measuring every
    // candidate would be wasteful in directories with tens of thousands of
    // entries.
    let width = matches
        .iter()
        .skip(offset)
        .take(visible)
        .map(|index| completion_label(&values[*index]).chars().count())
        .max()
        .unwrap_or(0)
        .saturating_add(4) as u16;
    let width = width.max(20).min(area.width);
    if width < 4 {
        return;
    }
    let x = area.x + (area.width.saturating_sub(width)) / 2;
    let y = area.y + area.height.saturating_sub(1 + height);
    let popup = Area {
        x,
        y,
        width,
        height,
    };
    frame.render_widget(Clear, popup);
    let block = Block::default().borders(Borders::ALL).title(format!(
        " completions {}/{} ",
        selected + 1,
        matches.len()
    ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let lines: Vec<Line> = matches
        .iter()
        .enumerate()
        .skip(offset)
        .take(visible)
        .map(|(index, value)| {
            let style = if index == selected {
                Style::default()
                    .bg(Color::Blue)
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            Line::from(Span::styled(completion_label(&values[*value]), style))
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}

/// The last path component of a completion, keeping a directory's slash.
fn completion_label(value: &str) -> String {
    let trimmed = value.trim_end_matches('/');
    let name = trimmed.rsplit('/').next().unwrap_or(trimmed);
    if value.ends_with('/') {
        format!("{name}/")
    } else {
        name.to_string()
    }
}

fn centered(area: Area, width: u16, height: u16) -> Area {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Area {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    }
}

fn scroll_offset(cursor: usize, total: usize, visible: usize) -> usize {
    if total <= visible {
        return 0;
    }
    let half = visible / 2;
    if cursor < half {
        0
    } else if cursor + half >= total {
        total - visible
    } else {
        cursor - half
    }
}

fn viewport_scroll(current: usize, cursor: usize, total: usize, visible: usize) -> usize {
    if total <= visible {
        return 0;
    }
    let max = total - visible;
    if cursor < current {
        cursor
    } else if cursor >= current + visible {
        (cursor + 1 - visible).min(max)
    } else {
        current.min(max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{cwd_guard, cwd_lock};
    use crate::Action;
    use mtrak_core::composition::{Composition, PatternId};
    use ratatui::backend::TestBackend;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static DIR_COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mtrak-ui-browser-{}-{}-{}",
            std::process::id(),
            DIR_COUNTER.fetch_add(1, Ordering::SeqCst),
            name
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn app_with(rows: usize, tracks: usize) -> App {
        let mut project = mtrak_midi_io::Project::new(Composition::new());
        {
            let pattern = project
                .composition
                .pattern_mut(PatternId(0))
                .expect("pattern 0 exists");
            pattern.resize_rows(rows).unwrap();
            pattern.resize_tracks(tracks).unwrap();
        }
        App::new(project)
    }

    #[test]
    fn playing_row_shows_a_marker_and_a_background_band() {
        let mut app = app_with(8, 2);
        app.start_playback();
        assert!(app.is_playing());

        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer();

        let (x, y) = (0..buffer.area.width)
            .flat_map(|x| (0..buffer.area.height).map(move |y| (x, y)))
            .find(|&(x, y)| buffer[(x, y)].symbol() == PLAY_ROW_MARK.to_string())
            .expect("the playing row is marked");
        assert_eq!(buffer[(x, y)].bg, PLAY_ROW_BG);
        // The row number to the left is part of the same band.
        assert_eq!(buffer[(x - 1, y)].bg, PLAY_ROW_BG);
        // Only the playing row is banded.
        let other_bg = buffer[(x, y + 1)].bg;
        assert_ne!(other_bg, PLAY_ROW_BG);
    }

    fn screen_rows(buffer: &ratatui::buffer::Buffer) -> Vec<String> {
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn start_row_marker_shares_the_playhead_column_with_its_own_color() {
        use crate::key::Action;

        let mut app = app_with(8, 1);
        app.apply(Action::MoveDown);
        app.apply(Action::MoveDown);
        app.apply(Action::SetStartRow);
        app.apply(Action::Home);

        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        let row_marks = |terminal: &mut Terminal<TestBackend>, app: &App, label: &str| {
            terminal.draw(|frame| draw(frame, app)).unwrap();
            let buffer = terminal.backend().buffer();
            let rows = screen_rows(buffer);
            let y = rows
                .iter()
                .position(|line| line.contains(label))
                .unwrap_or_else(|| panic!("row {label} is visible"));
            let chars: Vec<char> = rows[y].chars().collect();
            (chars[5], chars[6], buffer[(5, y as u16)].fg)
        };

        assert_eq!(
            row_marks(&mut terminal, &app, "0002"),
            (START_ROW_MARK, ' ', START_ROW_FG),
            "the start row uses the playhead column with its own color"
        );
        assert_eq!(
            row_marks(&mut terminal, &app, "0000"),
            (' ', ' ', Color::Reset)
        );

        app.start_playback();
        assert_eq!(
            row_marks(&mut terminal, &app, "0002"),
            (PLAY_ROW_MARK, ' ', PLAY_ROW_FG),
            "the playhead marker wins when it reaches the start row"
        );
    }

    #[test]
    fn chooser_renders_hex_row_and_column_labels() {
        let mut app = app_with(4, 2);
        app.handle_key(Key::alt(KeyCode::Enter));
        assert_eq!(app.mode(), Mode::Chooser);

        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let rows = screen_rows(terminal.backend().buffer());

        assert!(
            rows.iter()
                .any(|line| line.contains("·0 ·1 ·2 ·3 ·4 ·5 ·6 ·7 ·8 ·9 ·A ·B ·C ·D ·E ·F")),
            "column labels: {rows:#?}"
        );
        assert!(
            rows.iter().any(|line| line.contains("0· 00 .. ..")),
            "row labels and cells: {rows:#?}"
        );
        assert!(rows.iter().any(|line| line.contains("F· ")));
    }

    #[test]
    fn typing_a_byte_bands_its_row_and_then_its_column() {
        let mut app = app_with(4, 2);
        app.handle_key(Key::alt(KeyCode::Enter));

        // Coordinates of cell (row, col): the popup is centered, has a border,
        // and a three-cell label before the 3-cell-wide cells.
        let popup = centered(
            Area {
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            },
            53,
            19,
        );
        let cell = |row: u16, col: u16| (popup.x + 1 + 3 + 3 * col, popup.y + 1 + 1 + row);

        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        app.handle_key(Key::ch('4'));
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        assert_eq!(buffer[cell(4, 0)].bg, CHOOSER_AXIS_BG, "row 4 is banded");
        assert_eq!(buffer[cell(4, 15)].bg, CHOOSER_AXIS_BG);
        assert_ne!(buffer[cell(3, 0)].bg, CHOOSER_AXIS_BG);
        assert_ne!(
            buffer[cell(0, 15)].bg,
            CHOOSER_AXIS_BG,
            "no column is known yet"
        );

        app.handle_key(Key::ch('F'));
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        assert_eq!(
            buffer[cell(0, 15)].bg,
            CHOOSER_AXIS_BG,
            "column F is banded"
        );
        assert_eq!(buffer[cell(4, 0)].bg, CHOOSER_AXIS_BG, "row 4 stays");
        assert_eq!(
            buffer[cell(4, 15)].bg,
            Color::Blue,
            "the jumped-to cell keeps the cursor highlight"
        );
        assert_ne!(buffer[cell(0, 14)].bg, CHOOSER_AXIS_BG);

        // Moving abandons the typed byte and its bands.
        app.handle_key(Key::new(KeyCode::Right));
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        assert_ne!(buffer[cell(0, 15)].bg, CHOOSER_AXIS_BG);
        assert_ne!(buffer[cell(4, 0)].bg, CHOOSER_AXIS_BG);
    }

    #[test]
    fn follow_playhead_is_derived_from_the_musical_mode() {
        use crate::key::Action;

        let mut app = app_with(64, 2);
        for _ in 0..50 {
            app.apply(Action::MoveDown);
        }
        app.apply(Action::SetStartRow);
        app.apply(Action::Home);
        assert_eq!(app.cursor().0, 0);
        assert_eq!(app.mode(), Mode::Play);
        assert!(app.follows_playhead());
        app.start_playback();
        assert_eq!(app.cursor().0, 50, "PLAY snaps the cursor to the start row");

        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let marker_visible = |terminal: &mut Terminal<TestBackend>, app: &App| {
            terminal.draw(|frame| draw(frame, app)).unwrap();
            let buffer = terminal.backend().buffer();
            (0..buffer.area.width)
                .flat_map(|x| (0..buffer.area.height).map(move |y| (x, y)))
                .any(|(x, y)| buffer[(x, y)].symbol() == PLAY_ROW_MARK.to_string())
        };

        assert!(marker_visible(&mut terminal, &app), "playhead is in view");
        app.handle_key(Key::ctrl(KeyCode::Char('e')));
        assert_eq!(app.mode(), Mode::Edit);
        assert!(!app.follows_playhead());
        app.apply(Action::Home);
        assert!(
            !marker_visible(&mut terminal, &app),
            "EDIT does not scroll to the playhead"
        );
    }

    #[test]
    fn completion_menu_lists_candidates_above_the_status_line() {
        let dir = std::env::temp_dir().join(format!("mtrak-ui-complete-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("aa.mid"), b"").unwrap();
        std::fs::write(dir.join("bb.mid"), b"").unwrap();
        let dir = dir.to_string_lossy().into_owned();

        let mut app = app_with(4, 1);
        app.handle_key(Key::ch(':'));
        for ch in format!("r {dir}/").chars() {
            app.handle_key(Key::ch(ch));
        }
        app.handle_key(Key::new(KeyCode::Tab));

        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer();
        let rows = screen_rows(buffer);
        assert!(
            rows.iter().any(|line| line.contains("completions")),
            "menu title: {rows:#?}"
        );
        let row = rows
            .iter()
            .position(|line| line.contains("aa.mid"))
            .expect("first candidate row");
        assert!(rows.iter().any(|line| line.contains("bb.mid")));
        let x = rows[row].find("aa.mid").unwrap() as u16;
        assert_eq!(
            buffer[(x, row as u16)].bg,
            Color::Blue,
            "the highlighted candidate is selected"
        );
        // The status line is still drawn below the menu.
        assert!(rows[23].starts_with(':'));
    }

    #[test]
    fn horizontal_scrolling_waits_for_both_viewport_edges() {
        let mut app = app_with(4, 32);
        let visible = 8;

        assert_eq!(app.track_view_offset(visible), 0);
        for _ in 0..7 {
            app.apply(Action::NextTrack);
        }
        assert_eq!(app.track_view_offset(visible), 0);
        app.apply(Action::NextTrack);
        assert_eq!(app.track_view_offset(visible), 1);

        // Moving within the viewport does not pull it back toward the cursor.
        app.apply(Action::PrevTrack);
        assert_eq!(app.track_view_offset(visible), 1);
        for _ in 0..7 {
            app.apply(Action::PrevTrack);
        }
        assert_eq!(app.track_view_offset(visible), 0);
    }

    #[test]
    fn track_headers_follow_rendered_track_widths() {
        let mut app = app_with(4, 3);
        app.set_mode(Mode::Edit);
        let mut terminal = Terminal::new(TestBackend::new(80, 8)).unwrap();

        terminal
            .draw(|frame| draw_pattern(frame, &app, frame.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        // The bordered pattern's inner area starts at x=1; its row label is
        // six columns wide, and each event-only track occupies nine columns.
        assert_eq!(buffer[(7, 1)].symbol(), "0");
        assert_eq!(buffer[(16, 1)].symbol(), "0");
        assert_eq!(buffer[(25, 1)].symbol(), "0");

        app.apply(Action::ToggleOffsets);
        terminal
            .draw(|frame| draw_pattern(frame, &app, frame.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        // With offsets visible, each track occupies fourteen columns.
        assert_eq!(buffer[(7, 1)].symbol(), "0");
        assert_eq!(buffer[(21, 1)].symbol(), "0");
        assert_eq!(buffer[(35, 1)].symbol(), "0");
    }

    #[test]
    fn header_shows_the_active_musical_mode() {
        let mut app = app_with(4, 2);
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        let header = |terminal: &mut Terminal<TestBackend>, app: &App| {
            terminal.draw(|frame| draw(frame, app)).unwrap();
            screen_rows(terminal.backend().buffer())[0].clone()
        };

        assert!(header(&mut terminal, &app).contains("PLAY"));
        assert!(
            header(&mut terminal, &app).contains("PAT 00  LPB 4"),
            "the pattern's LPB is shown after its ID"
        );

        app.handle_key(Key::ctrl(KeyCode::Char('r')));
        assert_eq!(app.mode(), Mode::Rec);
        assert!(header(&mut terminal, &app).contains("REC"));

        app.handle_key(Key::ctrl(KeyCode::Char('e')));
        assert_eq!(app.mode(), Mode::Edit);
        assert!(header(&mut terminal, &app).contains("EDIT"));

        app.handle_key(Key::ch(':'));
        assert!(header(&mut terminal, &app).contains("CMD"));

        app.set_transpose(12);
        assert!(header(&mut terminal, &app).contains("TRANS +12"));
    }

    fn cells_with_bg(buffer: &ratatui::buffer::Buffer, bg: Color) -> Vec<(u16, u16)> {
        (0..buffer.area.width)
            .flat_map(|x| (0..buffer.area.height).map(move |y| (x, y)))
            .filter(|&(x, y)| buffer[(x, y)].bg == bg)
            .collect()
    }

    #[test]
    fn browser_renders_the_path_entries_and_selection() {
        let _lock = cwd_lock();
        let _guard = cwd_guard();
        let dir = temp_dir("render");
        std::fs::create_dir(dir.join("samples")).unwrap();
        std::fs::write(dir.join("song.mid"), b"").unwrap();
        std::fs::write(dir.join(".hidden.mid"), b"").unwrap();
        std::env::set_current_dir(&dir).unwrap();
        let shown = std::fs::canonicalize(&dir).unwrap();
        let shown = shown.to_string_lossy().into_owned();

        let mut app = app_with(4, 1);
        app.handle_key(Key::new(KeyCode::Function(2)));
        assert_eq!(app.screen(), Screen::Browser);
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let rows = screen_rows(terminal.backend().buffer());
        assert!(rows[0].contains("FILES"), "header: {rows:#?}");
        assert!(
            rows.iter().any(|line| line.contains(&shown)),
            "path: {rows:#?}"
        );
        assert!(
            rows.iter().any(|line| line.contains("samples/")),
            "dir indicator: {rows:#?}"
        );
        assert!(
            rows.iter().any(|line| line.contains(".hidden.mid")),
            "hidden entry: {rows:#?}"
        );
        assert!(rows.iter().any(|line| line.contains("song.mid")));

        let selected = rows
            .iter()
            .position(|line| line.contains("samples/"))
            .unwrap();
        let x = rows[selected].find("samples/").unwrap() as u16;
        assert_eq!(
            terminal.backend().buffer()[(x, selected as u16)].bg,
            Color::Blue,
            "the first entry is selected"
        );
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_highlights_every_filter_match() {
        let _lock = cwd_lock();
        let _guard = cwd_guard();
        let dir = temp_dir("highlight");
        std::fs::write(dir.join("alpha.mid"), b"").unwrap();
        std::fs::write(dir.join("beta.mid"), b"").unwrap();
        std::env::set_current_dir(&dir).unwrap();

        let mut app = app_with(4, 1);
        app.handle_key(Key::new(KeyCode::Function(2)));
        for ch in "mid".chars() {
            app.handle_key(Key::ch(ch));
        }
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer();
        let rows = screen_rows(buffer);
        let beta = rows
            .iter()
            .position(|line| line.contains("beta.mid"))
            .expect("beta stays visible");
        let x = rows[beta].find("mid").unwrap() as u16;
        assert_eq!(
            buffer[(x, beta as u16)].fg,
            Color::Yellow,
            "the match is highlighted"
        );
        let alpha = rows
            .iter()
            .position(|line| line.contains("alpha.mid"))
            .unwrap();
        assert_eq!(
            buffer[(1, alpha as u16)].bg,
            Color::Blue,
            "the first match is selected"
        );
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_rendering_handles_narrow_empty_long_and_scrolled_fixtures() {
        let _lock = cwd_lock();
        let _guard = cwd_guard();
        let dir = temp_dir("edge");
        std::env::set_current_dir(&dir).unwrap();

        {
            let mut app = app_with(4, 1);
            app.handle_key(Key::new(KeyCode::Function(2)));
            let mut terminal = Terminal::new(TestBackend::new(8, 3)).unwrap();
            terminal.draw(|frame| draw(frame, &app)).unwrap();
            assert!(app.browser().unwrap().visible_entries().is_empty());
        }

        let long = "z".repeat(200);
        std::fs::write(dir.join(&long), b"").unwrap();
        for index in 0..40 {
            std::fs::write(dir.join(format!("file-{index:02}.mid")), b"").unwrap();
        }
        let mut app = app_with(4, 1);
        app.handle_key(Key::new(KeyCode::Function(2)));
        app.handle_key(Key::new(KeyCode::End));
        assert_eq!(app.browser().unwrap().selected(), Some(long.as_str()));
        let mut terminal = Terminal::new(TestBackend::new(20, 6)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let rows = screen_rows(terminal.backend().buffer());
        assert!(
            rows.iter().any(|line| line.contains("zzzz")),
            "the selection scrolls into view: {rows:#?}"
        );
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn code_cursor_is_visible_on_empty_lines_without_highlighting_the_line() {
        let mut app = app_with(4, 2);
        app.handle_key(Key::new(KeyCode::Function(4)));
        assert_eq!(app.screen(), Screen::Code);
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        let render = |terminal: &mut Terminal<TestBackend>, app: &App| {
            terminal.draw(|frame| draw(frame, app)).unwrap();
            terminal.backend().buffer().clone()
        };

        // On the `(local M {})` line the cursor sits on `(` and the rest of
        // the line keeps its syntax colors.
        let buffer = render(&mut terminal, &app);
        let cursor = cells_with_bg(&buffer, Color::Blue);
        assert_eq!(cursor.len(), 1, "exactly one cursor cell");
        let (x, y) = cursor[0];
        assert_eq!(buffer[(x, y)].symbol(), "(");
        assert_eq!(buffer[(x + 1, y)].symbol(), "l");
        assert_eq!(
            buffer[(x + 1, y)].fg,
            Color::Magenta,
            "the cursor line keeps syntax colors"
        );

        // The second line of the module template is empty; the cursor must
        // still be drawn there, without lighting up the whole line.
        app.handle_key(Key::new(KeyCode::Down));
        let buffer = render(&mut terminal, &app);
        let cursor = cells_with_bg(&buffer, Color::Blue);
        assert_eq!(cursor.len(), 1, "the cursor is visible on an empty line");
        assert_eq!(cursor[0], (x, y + 1));
        assert_eq!(buffer[cursor[0]].symbol(), " ");
    }

    #[test]
    fn offsets_render_dim_gray_and_keep_their_separator() {
        let mut app = app_with(4, 1);
        app.handle_key(Key::ctrl(KeyCode::Char('e')));
        for c in "00903C64".chars() {
            app.handle_key(Key::ch(c));
        }
        app.handle_key(Key::ch('o'));
        assert!(app.offsets_visible());

        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer();
        let rows = screen_rows(buffer);
        let y = rows
            .iter()
            .position(|line| line.contains("00903C64"))
            .expect("the committed call is rendered");
        let x = rows[y]
            .chars()
            .position(|c| c == '+')
            .expect("the offset separator is rendered");
        // The separator and offset characters are dim; the event characters
        // are not.
        assert_eq!(buffer[(x as u16, y as u16)].fg, Color::DarkGray);
        assert_eq!(buffer[(x as u16 + 1, y as u16)].fg, Color::DarkGray);
        assert_eq!(buffer[(x as u16 + 4, y as u16)].fg, Color::DarkGray);
        assert_ne!(buffer[(x as u16 - 1, y as u16)].fg, Color::DarkGray);
    }
}
