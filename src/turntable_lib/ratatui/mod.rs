//! The status TUI, and the terminal half of the input layer.
//!
//! The terminal is an input source as well as a display: dropping a file on it
//! makes the terminal paste the path, which arrives here as a
//! [`TermEvent::Paste`] and leaves as an [`AppEvent::PrepareRecord`]. Typed
//! characters collect into a card or track id, and Enter sends it as an
//! [`AppEvent::TrackRequested`]. Ctrl-C quits, since raw mode never turns it
//! into SIGINT and a run with no SDL window has no other way out. Ctrl-R starts
//! and stops recording the set.

use ratatui::{
    Frame,
    crossterm::{
        ExecutableCommand,
        event::{
            self, DisableBracketedPaste, EnableBracketedPaste, Event as TermEvent, KeyCode,
            KeyModifiers,
        },
    },
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Paragraph, Row, Table},
};
use std::io::stdout;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use crossbeam::channel::Sender;
use percent_encoding::percent_decode_str;

use crate::{
    deck_controller::{DeckState, RecordInfo},
    input_event::{AppEvent, InputEvent},
    notices::{Level, Notice, Notices},
    record::{INanos, TrackRef, UNanos},
    recorder::{RecorderState, Signal, clock},
    tray::TrayState,
    virtual_platter::ReadablePlatter,
};

pub mod platter_dial;
mod waveform;

use platter_dial::{DIAL_COLS, DIAL_ROWS, dial_area, platter_dial};
use waveform::{column_of, waveform};

/// Green phosphor on a dark machine. One hue carries everything the engine is
/// doing, at four brightnesses; amber marks a cue point, and red appears only
/// when audio is being lost.
mod palette {
    use ratatui::style::Color;

    /// Borders, a stopped deck, an empty tray.
    pub const CHROME: Color = Color::Rgb(74, 84, 76);
    /// Panel names, table headers, a deck sitting there loaded.
    pub const LABEL: Color = Color::Rgb(124, 136, 126);
    /// Running: a playing deck, a track ready, the part already heard.
    pub const LIT: Color = Color::Rgb(51, 230, 71);
    /// The playhead, the one thing on screen that moves.
    pub const NEEDLE: Color = Color::Rgb(230, 255, 233);
    /// The part of a track still ahead of the needle.
    pub const SUBMERGED: Color = Color::Rgb(30, 42, 34);
    /// Behind the cue point, the whole height of a waveform.
    pub const CUE: Color = Color::Rgb(230, 176, 45);
    /// Waiting on something, or losing a little audio.
    pub const CAUTION: Color = Color::Rgb(200, 208, 196);
    /// Audio is being lost, or a track will not load.
    pub const ALARM: Color = Color::Rgb(224, 43, 24);
    /// Behind the deck the keyboard is pointed at.
    pub const SELECTED: Color = Color::Rgb(16, 26, 18);
}

use palette::*;

/// A panel in the chassis grey, with its name stamped on the border.
fn panel(title: &'static str) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(CHROME))
        .title(title)
        .title_style(Style::default().fg(LABEL))
}

/// Converts nanoseconds to a "mm:ss" string (e.g. 185_000_000_000 -> "03:05")
fn format_nanos(nanos: INanos) -> String {
    let total_secs = nanos.0 / 1_000_000_000;
    let minutes = total_secs / 60;
    let seconds = total_secs % 60;
    format!("{minutes:02}:{seconds:02}")
}

/// `active_deck` is `None` when no input device has such a concept - a MIDI
/// controller addresses decks directly - and the display drops the marker and
/// the keyboard hint accordingly.
pub fn spawn_tui_thread<const DECKS: usize>(
    active_deck: Option<Arc<AtomicUsize>>,
    deck_states: [Arc<DeckState>; DECKS],
    platters: [ReadablePlatter; DECKS],
    tray_state: Arc<RwLock<TrayState>>,
    notices: Notices,
    recording: Option<Arc<RwLock<RecorderState>>>,
    events: Sender<InputEvent>,
    shutdown: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut terminal = ratatui::init();

        // Without this the terminal injects a dropped path as plain keystrokes
        // and we cannot tell it apart from typing.
        if let Err(e) = stdout().execute(EnableBracketedPaste) {
            log::error!("cannot enable bracketed paste, drag and drop will not work: {e}");
        }

        // Doubles as the terminal poll timeout, so also the worst-case delay
        // before a dropped file is noticed.
        let tick_rate = Duration::from_millis(66); // ~15 FPS

        let mut typed = String::new();

        while !shutdown.load(Ordering::Relaxed) {
            let frame_start = Instant::now();

            let current_active = active_deck
                .as_ref()
                .map(|deck| deck.load(Ordering::Relaxed));
            let notice = notices.current();
            let recording = recording
                .as_ref()
                .and_then(|state| state.read().ok().map(|state| state.clone()));
            let tray = tray_state.read().ok().map(|tray| tray.clone());

            terminal
                .draw(|frame| {
                    render_tui(
                        frame,
                        &deck_states,
                        &platters,
                        current_active,
                        tray,
                        &typed,
                        notice,
                        recording,
                    );
                })
                .expect("Failed to draw TUI frame");

            // Waiting for input doubles as the frame delay, so reading the
            // terminal costs neither a thread nor any added latency.
            let remaining = tick_rate
                .saturating_sub(frame_start.elapsed())
                .max(Duration::from_millis(1));

            match poll_terminal(remaining, &mut typed) {
                Ok(input_events) => {
                    for event in input_events {
                        if events.send(event).is_err() {
                            log::error!("Dispatcher is gone, stopping terminal input");
                            break;
                        }
                    }
                }
                Err(e) => {
                    log::error!("Cannot read the terminal, stopping terminal input: {e}");
                    break;
                }
            }
        }

        let _ = stdout().execute(DisableBracketedPaste);
        ratatui::restore();
    })
}

/// Waits up to `timeout` for terminal input, then drains whatever else is
/// already queued. Terminal events we have no use for are dropped.
fn poll_terminal(timeout: Duration, typed: &mut String) -> std::io::Result<Vec<InputEvent>> {
    let mut input_events = Vec::new();

    if !event::poll(timeout)? {
        return Ok(input_events);
    }

    loop {
        if let Some(event) = to_input_event(event::read()?, typed) {
            input_events.push(event);
        }
        if !event::poll(Duration::ZERO)? {
            return Ok(input_events);
        }
    }
}

/// `typed` is the id being typed, which the keys that are not commands edit.
fn to_input_event(event: TermEvent, typed: &mut String) -> Option<InputEvent> {
    match event {
        // A file dropped on the terminal arrives as a paste of its path.
        TermEvent::Paste(text) => {
            let path = parse_dropped_path(&text)?;
            log::info!("Track dropped on the terminal: {path}");
            Some(InputEvent::App(AppEvent::PrepareRecord(TrackRef {
                path,
                meta: None,
            })))
        }

        // Raw mode means the tty never turns this into SIGINT, so it is on us.
        TermEvent::Key(key)
            if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) =>
        {
            Some(InputEvent::App(AppEvent::Quit))
        }

        TermEvent::Key(key)
            if key.code == KeyCode::Char('r') && key.modifiers.contains(KeyModifiers::CONTROL) =>
        {
            Some(InputEvent::App(AppEvent::ToggleRecording))
        }

        TermEvent::Key(key) => match key.code {
            KeyCode::Char(c)
                if !c.is_whitespace()
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                typed.push(c);
                None
            }
            KeyCode::Backspace => {
                typed.pop();
                None
            }
            KeyCode::Enter if !typed.is_empty() => Some(InputEvent::App(AppEvent::TrackRequested(
                std::mem::take(typed),
            ))),
            _ => None,
        },

        _ => None,
    }
}

/// Pulls a usable path out of what a terminal sends when a file is dropped on
/// it. Terminals disagree on the format, so both real ones are handled: the
/// path as text, shell-quoted or backslash-escaped, or a `file://` URI with the
/// awkward characters percent-encoded. Several files dropped at once arrive
/// space separated, and we take the first.
///
/// The shell half is [`shlex`]'s job rather than ours because one token can mix
/// quoting styles: a name with an apostrophe arrives as
/// `'Jesse James - 50'\''s Japan.mp3'` - quoted, then an escaped quote, then
/// quoted again, because a single-quoted string cannot contain a single quote.
///
/// Returns `None` for a paste that is empty or not lexable at all (an
/// unterminated quote, say), which loads nothing rather than a guessed path.
fn parse_dropped_path(paste: &str) -> Option<String> {
    let token = shlex::split(paste)?.into_iter().next()?;

    let path = match token.strip_prefix("file://") {
        // an optional host sits between the scheme and the path
        Some(rest) => percent_decode_str(&rest[rest.find('/')?..])
            .decode_utf8_lossy()
            .into_owned(),
        None => token,
    };

    (!path.is_empty()).then_some(path)
}

/// Just the file name, so a long path does not eat the whole row.
fn file_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

/// What to call a track on screen. Artists and titles come from the library, so
/// a dropped file falls back to its file name.
fn track_label(track: &TrackRef) -> String {
    match &track.meta {
        Some(meta) => format!("{} — {}", meta.artist, meta.title),
        None => file_name(&track.path),
    }
}

fn spinner(elapsed: Duration) -> char {
    const FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
    FRAMES[(elapsed.as_millis() / 80) as usize % FRAMES.len()]
}

/// One line describing what is in the tray, and how it should be coloured.
fn tray_line(
    tray: Option<TrayState>,
    typed: &str,
    active_deck_idx: Option<usize>,
) -> (String, Style) {
    if !typed.is_empty() {
        return (
            format!("›  {typed}▌   Enter: look up"),
            Style::default().fg(CAUTION),
        );
    }

    let Some(tray) = tray else {
        return (
            "tray state unavailable, lock poisoned (tray thread may be dead)".to_string(),
            Style::default().fg(ALARM).add_modifier(Modifier::BOLD),
        );
    };

    match tray {
        TrayState::Empty => (
            "·  empty      scan a card, type a track id, or drop a track onto this window"
                .to_string(),
            Style::default().fg(CHROME),
        ),

        TrayState::Preparing {
            track,
            since,
            queued,
        } => {
            let elapsed = since.elapsed();
            let next = match &queued {
                Some(_) => "   +1 queued",
                None => "",
            };
            (
                format!(
                    "{}  preparing  {}  {:.1}s{next}",
                    spinner(elapsed),
                    track_label(&track),
                    elapsed.as_secs_f64(),
                ),
                Style::default().fg(CAUTION),
            )
        }

        TrayState::Ready { info } => {
            let hint = match active_deck_idx {
                Some(idx) => format!("Enter → load on Deck {}", idx + 1),
                None => "press LOAD on a deck".to_string(),
            };
            (
                format!("●  ready      {}   {hint}", track_label(&info.track)),
                Style::default().fg(LIT).add_modifier(Modifier::BOLD),
            )
        }

        TrayState::Failed { track, error } => (
            format!("✗  failed     {}   {error}", track_label(&track)),
            Style::default().fg(ALARM).add_modifier(Modifier::BOLD),
        ),
    }
}

/// Wide enough for `● REC 1:05:09  -10.3 dBFS  41G left` inside its border.
const RECORDING_COLS: u16 = 38;

fn recording_line(state: &RecorderState) -> Line<'static> {
    let dim = Style::default().fg(CHROME);
    let alarm = Style::default().fg(ALARM).add_modifier(Modifier::BOLD);

    match state {
        RecorderState::Idle => Line::styled("Ctrl+R to record", dim),
        RecorderState::Starting { .. } => {
            Line::styled("waiting for audio…", Style::default().fg(CAUTION))
        }
        RecorderState::Recording {
            since,
            signal,
            free_bytes,
            ..
        } => {
            let level = match signal {
                Signal::Peak(peak) => Span::raw(format!("{peak:.1} dBFS")),
                Signal::Silent => Span::styled("NO SIGNAL", alarm),
                Signal::NotWriting => Span::styled("NOT WRITING", alarm),
            };
            let mut spans = vec![
                Span::styled("● ", Style::default().fg(ALARM)),
                Span::raw(format!("REC {}  ", clock(since.elapsed()))),
                level,
            ];
            if let Some(free) = free_bytes {
                spans.push(Span::styled(format!("  {} left", size_label(*free)), dim));
            }
            Line::from(spans)
        }
        RecorderState::Stopping { .. } => Line::styled("stopping…", dim),
        RecorderState::Saved { length, .. } => {
            Line::styled(format!("saved {}", clock(*length)), dim)
        }
    }
}

/// `41G`, `4.2G` or `850M`, in powers of 1024 as `df -h` prints them.
fn size_label(bytes: u64) -> String {
    let gib = bytes as f64 / (1u64 << 30) as f64;
    if gib >= 10. {
        format!("{gib:.0}G")
    } else if gib >= 1. {
        format!("{gib:.1}G")
    } else {
        format!("{:.0}M", bytes as f64 / (1u64 << 20) as f64)
    }
}

/// 2 borders, a header and its bottom margin. The deck rows are added on top.
const DECK_TABLE_ROWS: u16 = 4;

/// One strip per deck: the whole track across the panel, played part filled in.
fn render_waveforms<const DECKS: usize>(
    frame: &mut Frame,
    area: Rect,
    deck_states: &[Arc<DeckState>; DECKS],
    platters: &[ReadablePlatter; DECKS],
) {
    let block = panel(" Waveforms ");
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let strips = Layout::default()
        .direction(Direction::Vertical)
        .constraints(vec![Constraint::Fill(1); DECKS])
        .split(inner);

    for (idx, strip) in strips.iter().enumerate() {
        let columns = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Length(2),
                Constraint::Length(DIAL_COLS),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .split(*strip);

        frame.render_widget(
            Paragraph::new(format!("{}", idx + 1)).fg(CHROME),
            columns[0],
        );

        let record = deck_states[idx].cur_record.read().ok();
        let record = record.as_deref().and_then(|record| record.as_ref());
        let pos = platters[idx].get_playhead().record_pos;

        let disk_color = if record.is_some() { LIT } else { CHROME };
        frame.render_widget(platter_dial(pos, disk_color, NEEDLE), dial_area(columns[1]));

        frame.render_widget(waveform(record, pos, columns[3]), columns[3]);

        if let Some(cue) = deck_states[idx].cue.load() {
            render_cue(frame, columns[3], record, cue);
        }
    }
}

/// The cue point, as a stripe behind the full height of the waveform. Only the
/// background is touched, so the waveform and the needle stay readable where
/// they cross it.
fn render_cue(frame: &mut Frame, area: Rect, record: Option<&RecordInfo>, cue: INanos) {
    let Some(record) = record else { return };
    let Some(column) = column_of(cue, record.duration, area.width) else {
        return;
    };

    let buffer = frame.buffer_mut();
    for y in area.top()..area.bottom() {
        if let Some(cell) = buffer.cell_mut((area.x + column, y)) {
            cell.set_bg(CUE);
        }
    }
}

fn render_tui<const DECKS: usize>(
    frame: &mut Frame,
    deck_states: &[Arc<DeckState>; DECKS],
    platters: &[ReadablePlatter; DECKS],
    active_deck_idx: Option<usize>,
    tray: Option<TrayState>,
    typed: &str,
    notice: Option<Notice>,
    recording: Option<RecorderState>,
) {
    // 1. Split layout vertically into deck table, waveforms, the tray row, and
    //    the status bar
    //
    // The table has a natural size and the waveforms use every row they are
    // given, so the waveforms are the panel that absorbs the leftover height.
    let panels = [
        Constraint::Length(DECK_TABLE_ROWS + DECKS as u16),
        Constraint::Min(2 + DECKS as u16 * DIAL_ROWS),
        Constraint::Length(3),
        // Kept even with nothing to report, so a warning arriving mid-set does
        // not shift every panel above it.
        Constraint::Length(3),
    ];

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(panels)
        .split(frame.area());

    let header_cells = ["", "Deck", "State", "Pitch", "Track", "Position / Duration"]
        .into_iter()
        .map(|h| Cell::from(h).bold().fg(LABEL));
    let header = Row::new(header_cells).height(1).bottom_margin(1);

    let rows = (0..DECKS).map(|idx| {
        let state = &deck_states[idx];
        let platter = &platters[idx];

        let is_target = active_deck_idx == Some(idx);

        // 1. Highlight active control deck
        let (prefix, row_style) = if is_target {
            (
                ">",
                Style::default()
                    .bg(SELECTED)
                    .fg(LIT)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            (" ", Style::default().fg(LABEL))
        };

        // 2. Playback state
        let (play_str, play_style) = if state.is_playing() {
            ("▶ PLAYING", Style::default().fg(LIT))
        } else {
            ("⏸ STOPPED", Style::default().fg(CHROME))
        };

        // 3. Target pitch/speed
        let pitch = state.pitch.load(Ordering::Relaxed);
        let pitch_str = {
            // A pitch just under 1.0 rounds to -0.0, which prints as "-0.0%".
            // Adding zero turns that back into a plain 0.0.
            let percent = ((pitch - 1.) * 1000.).round() / 10. + 0.;
            format!("{percent:+.1}%")
        };

        // 4. Record Info & Playhead Position
        let (file_display, duration_nanos) = match state.cur_record.read() {
            Ok(guard) => match guard.as_ref() {
                Some(record) => (track_label(&record.track), record.duration),
                None => ("[ No Record Loaded ]".to_string(), UNanos(0)),
            },
            Err(_) => (
                "[ Lock Contended, deck worker thread could be dead ]".to_string(),
                UNanos(0),
            ),
        };

        let time_display = format!(
            "{} / {}",
            format_nanos(platter.get_playhead().record_pos),
            format_nanos(INanos(duration_nanos.0 as i64))
        );

        Row::new(vec![
            Cell::from(prefix),
            Cell::from(format!("Deck {}", idx + 1)),
            Cell::from(play_str).style(play_style),
            Cell::from(pitch_str),
            Cell::from(file_display),
            Cell::from(time_display),
        ])
        .style(row_style)
    });

    let table = Table::new(
        rows,
        [
            Constraint::Length(2),  // '>' indicator
            Constraint::Length(8),  // Deck label
            Constraint::Length(11), // Play state
            Constraint::Length(9),  // Pitch
            Constraint::Min(24),    // Track
            Constraint::Length(18), // Playhead / Duration
        ],
    )
    .header(header)
    .block(panel(" Turntable Engine Status "));

    // Render deck status table in top chunk
    frame.render_widget(table, chunks[0]);

    // 2. Where each deck is in its track, and what is coming
    render_waveforms(frame, chunks[1], deck_states, platters);

    // 3. What is waiting to be loaded, and what is being recorded
    let row = Layout::default()
        .direction(Direction::Horizontal)
        .constraints(match recording {
            Some(_) => vec![Constraint::Fill(1), Constraint::Length(RECORDING_COLS)],
            None => vec![Constraint::Fill(1)],
        })
        .split(chunks[2]);

    let (tray_text, tray_style) = tray_line(tray, typed, active_deck_idx);
    let tray_widget = Paragraph::new(tray_text)
        .style(tray_style)
        .block(panel(" Record Tray "));
    frame.render_widget(tray_widget, row[0]);

    if let Some(recording) = recording {
        let recording_widget =
            Paragraph::new(recording_line(&recording)).block(panel(" Recording "));
        frame.render_widget(recording_widget, row[1]);
    }

    // 4. Anything that went wrong, for as long as it is worth reading
    let (title, message, style) = match notice {
        Some(Notice {
            message,
            level: Level::Warning,
        }) => (" Warning ", message, Style::default().fg(CAUTION)),

        Some(Notice {
            message,
            level: Level::Error,
        }) => (
            " Problem ",
            message,
            Style::default().fg(ALARM).add_modifier(Modifier::BOLD),
        ),

        None => (" Notices ", "".to_string(), Style::default().fg(CHROME)),
    };

    let notice_widget = Paragraph::new(message).style(style).block(panel(title));
    frame.render_widget(notice_widget, chunks[3]);
}

#[cfg(test)]
mod tests {
    use super::{CUE, parse_dropped_path, render_cue, to_input_event, track_label, tray_line};
    use crate::deck_controller::RecordInfo;
    use crate::input_event::{AppEvent, InputEvent};
    use crate::record::{INanos, TrackMeta, TrackRef, UNanos, envelope};
    use crate::tray::TrayState;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{Event as TermEvent, KeyCode, KeyEvent, KeyModifiers};
    use ratatui::layout::Rect;
    use ratatui::style::Color;
    use std::sync::Arc;
    use std::time::Instant;

    /// Half way through a five minute track, on a strip ten columns wide.
    #[test]
    fn the_cue_stripe_tints_one_column_and_writes_no_glyph() {
        let record = RecordInfo {
            track: TrackRef {
                path: "/music/cued.flac".to_string(),
                meta: None,
            },
            duration: UNanos(300_000_000_000),
            envelope: Arc::new([0.; envelope::BUCKETS]),
        };

        let area = Rect::new(0, 0, 10, 2);
        let mut terminal = Terminal::new(TestBackend::new(10, 2)).expect("test terminal");
        terminal
            .draw(|frame| {
                render_cue(frame, area, Some(&record), INanos(150_000_000_000));
            })
            .expect("a frame");

        let buffer = terminal.backend().buffer();
        for y in 0..area.height {
            for x in 0..area.width {
                let cell = &buffer[(x, y)];
                let expected = if x == 5 { CUE } else { Color::Reset };
                assert_eq!(cell.bg, expected, "cell {x},{y}");
                assert_eq!(cell.symbol(), " ", "cell {x},{y}");
            }
        }
    }

    fn press(code: KeyCode, modifiers: KeyModifiers) -> TermEvent {
        TermEvent::Key(KeyEvent::new(code, modifiers))
    }

    #[test]
    fn ctrl_r_toggles_recording_and_r_alone_is_typed() {
        let mut typed = String::new();

        assert!(matches!(
            to_input_event(press(KeyCode::Char('r'), KeyModifiers::CONTROL), &mut typed),
            Some(InputEvent::App(AppEvent::ToggleRecording))
        ));
        assert!(typed.is_empty());

        assert!(
            to_input_event(press(KeyCode::Char('r'), KeyModifiers::NONE), &mut typed).is_none()
        );
        assert_eq!(typed, "r");
    }

    #[test]
    fn a_typed_id_is_requested_on_enter() {
        let mut typed = String::new();

        for key in ['5', '8', '7'] {
            assert!(
                to_input_event(press(KeyCode::Char(key), KeyModifiers::NONE), &mut typed).is_none()
            );
        }
        to_input_event(press(KeyCode::Backspace, KeyModifiers::NONE), &mut typed);

        assert!(matches!(
            to_input_event(press(KeyCode::Enter, KeyModifiers::NONE), &mut typed),
            Some(InputEvent::App(AppEvent::TrackRequested(id))) if id == "58"
        ));
        assert!(typed.is_empty(), "the id stayed after it was sent");
    }

    /// Quitting must not depend on what has been typed, and an empty Enter has
    /// nothing to look up.
    #[test]
    fn ctrl_c_quits_mid_id_and_an_empty_enter_sends_nothing() {
        let mut typed = "5".to_string();

        assert!(matches!(
            to_input_event(press(KeyCode::Char('c'), KeyModifiers::CONTROL), &mut typed),
            Some(InputEvent::App(AppEvent::Quit))
        ));

        typed.clear();
        assert!(to_input_event(press(KeyCode::Enter, KeyModifiers::NONE), &mut typed).is_none());
    }

    #[test]
    fn a_track_from_the_library_is_named_by_its_artist_and_title() {
        let track = TrackRef {
            path: "/music/04 - untitled_master_v3.flac".to_string(),
            meta: Some(TrackMeta {
                artist: "Loraine James".to_string(),
                title: "Glitch the System".to_string(),
            }),
        };

        assert_eq!(track_label(&track), "Loraine James — Glitch the System");
    }

    #[test]
    fn the_tray_names_the_track_it_holds() {
        let track = TrackRef {
            path: "/music/04 - untitled_master_v3.flac".to_string(),
            meta: Some(TrackMeta {
                artist: "Loraine James".to_string(),
                title: "Glitch the System".to_string(),
            }),
        };
        let states = [
            TrayState::Preparing {
                track: track.clone(),
                since: Instant::now(),
                queued: None,
            },
            TrayState::Ready {
                info: RecordInfo {
                    track: track.clone(),
                    duration: UNanos(1_000_000_000),
                    envelope: Arc::new([0.; envelope::BUCKETS]),
                },
            },
            TrayState::Failed {
                track,
                error: "no playable file".to_string(),
            },
        ];

        for state in states {
            let (line, _) = tray_line(Some(state), "", Some(0));
            assert!(line.contains("Loraine James — Glitch the System"), "{line}");
        }
    }

    /// A dropped file arrives as a bare path, so its file name is what shows.
    #[test]
    fn a_dropped_track_is_named_by_its_file() {
        let track = TrackRef {
            path: "/music/04 - untitled_master_v3.flac".to_string(),
            meta: None,
        };

        assert_eq!(track_label(&track), "04 - untitled_master_v3.flac");
    }

    #[test]
    fn plain_path() {
        assert_eq!(
            parse_dropped_path("/home/me/track.mp3 ").as_deref(),
            Some("/home/me/track.mp3")
        );
    }

    #[test]
    fn backslash_escaped_spaces() {
        assert_eq!(
            parse_dropped_path("/home/me/my\\ track.mp3").as_deref(),
            Some("/home/me/my track.mp3")
        );
    }

    #[test]
    fn single_quoted_keeps_backslashes_literal() {
        assert_eq!(
            parse_dropped_path("'/home/me/back\\slash.mp3'").as_deref(),
            Some("/home/me/back\\slash.mp3")
        );
    }

    #[test]
    fn double_quoted_with_space() {
        assert_eq!(
            parse_dropped_path("\"/home/me/my track.mp3\"").as_deref(),
            Some("/home/me/my track.mp3")
        );
    }

    #[test]
    fn file_uri_is_decoded() {
        assert_eq!(
            parse_dropped_path("file:///home/me/a%20track%2B1.mp3\n").as_deref(),
            Some("/home/me/a track+1.mp3")
        );
    }

    #[test]
    fn several_files_take_the_first() {
        assert_eq!(
            parse_dropped_path("'/a/one.mp3' '/a/two.mp3' ").as_deref(),
            Some("/a/one.mp3")
        );
        assert_eq!(
            parse_dropped_path("/a/one.mp3 /a/two.mp3").as_deref(),
            Some("/a/one.mp3")
        );
    }

    #[test]
    fn apostrophe_in_single_quotes() {
        // how a shell-quoting terminal sends "Jesse James - 50's Japan.mp3"
        assert_eq!(
            parse_dropped_path("'/music/Jesse James - 50'\\''s Japan.mp3' ").as_deref(),
            Some("/music/Jesse James - 50's Japan.mp3")
        );
    }

    #[test]
    fn apostrophe_backslash_escaped() {
        assert_eq!(
            parse_dropped_path("/music/Jesse\\ James\\ -\\ 50\\'s\\ Japan.mp3").as_deref(),
            Some("/music/Jesse James - 50's Japan.mp3")
        );
    }

    #[test]
    fn apostrophe_in_file_uri() {
        assert_eq!(
            parse_dropped_path("file:///music/50%27s%20Japan.mp3").as_deref(),
            Some("/music/50's Japan.mp3")
        );
    }

    #[test]
    fn nothing_usable() {
        assert_eq!(parse_dropped_path(""), None);
        assert_eq!(parse_dropped_path("   \n"), None);
    }

    #[test]
    fn unlexable_paste_loads_nothing() {
        // No terminal sends these; loading nothing beats loading a guess.
        assert_eq!(parse_dropped_path("'/music/unterminated.mp3"), None);
        assert_eq!(parse_dropped_path("/music/trailing\\"), None);
    }
}
