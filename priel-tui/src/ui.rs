// SPDX-License-Identifier: GPL-3.0-or-later
//
// priel — hi-res terminal client for TIDAL
// Copyright (C) 2026 Guy Boldon
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program.  If not, see <https://www.gnu.org/licenses/>.

//! Rendering. Also records list/progress rects into `App` for mouse hit-testing.

use crossterm::event::KeyCode;
use ratatui::prelude::*;
use ratatui::widgets::{Block, BorderType, Borders, Clear, Gauge, Paragraph};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use std::fmt::Write as _;

use priel_player::graph::SinkStage;
use priel_player::{Alteration, BAND_COUNT, Fidelity, Link, OutputAccess, StreamVolume, Verdict};

use crate::app::{
    App, CodecStep, Focus, GraphRow, GraphRowKind, Hit, Mode, QUEUE_ROWS_PER_ENTRY, Repeat,
    SetupReason, SetupStep, SetupWhat, View,
};
use crate::cli::ThemeName;
use crate::theme::{self, Theme};
use crate::worker::DeviceRates;

/// The width at which the queue gets a column of its own beside the list.
///
/// **One breakpoint, not a ladder.** A second one would be a third layout to
/// keep the hit boxes right in, and the row's own drop order (`track_columns`)
/// already covers the list being narrower once the column is there - the two
/// decisions compose rather than fight, which is why the column hands the
/// reduced width straight on rather than adding a rule of its own.
///
/// 120 because that is where a list still reads comfortably after giving
/// [`QUEUE_COLS`] away: it leaves the box wider than an 80-column terminal
/// gives it today, so the queue never costs the list more than it was already
/// living with.
///
/// The now-playing block is *not* on either side of this line. It is a box
/// along the bottom at every width, because the four facts it carries are the
/// ones a listener glances at without looking for them, and a fact that moves
/// with the terminal has to be looked for.
const WIDE_COLS: u16 = 120;

/// The cells the queue column occupies, borders included.
///
/// Fixed rather than a share of the width: a queue entry is a mark, a title, and
/// the artist on the row beneath it - all short - so a column that grew with the
/// terminal would be padding those lines while taking the width from the list -
/// which carries a title, an artist, an album, a tier and a duration, and is the
/// one part of the screen that can always use
/// more.
const QUEUE_COLS: u16 = 36;

/// Cells reserved at the right of each queue entry's title for its two per-row
/// controls: a heart and a `+`, with a space before each.
const QUEUE_ROW_CONTROLS: u16 = 4;

/// Cell offset of the heart within a browse-list track row, from the row's left
/// edge. [`row_text`] prints a two-cell mark (`♪ ` or two spaces) and then the
/// heart, so the heart sits at cell two - and the click box registered over it
/// has to be measured from the same figure, never guessed, or the two drift.
const LIST_HEART_COL: u16 = 2;

/// The album cover, when it is drawn, is this many rows tall and twice that wide.
///
/// A cell is one pixel wide and two tall, so `COVER_ROWS` rows is `2*COVER_ROWS`
/// pixels, and a square cover wants a column `2*COVER_ROWS` wide - see
/// [`crate::art`]. Eight rows is where a cover stops being a colour smear and
/// starts being recognisably itself.
const COVER_ROWS: u16 = 8;

/// The terminal must be at least this tall before the cover is drawn.
///
/// The row breakpoint, the same shape [`WIDE_COLS`] is one axis over: below it
/// the box stays three rows and the list keeps every row it has, so a listener
/// on a short terminal never pays for the art. Above it the extra height buys
/// the cover rather than more list.
const COVER_MIN_HEIGHT: u16 = 30;

/// How tall the now-playing box is on this frame: three rows plus its border, or
/// taller when the cover or the spectrum is drawn.
///
/// The one place the height is decided, because two callers need to agree on
/// it: [`render`] splits the screen by it, and [`now_playing`] fills what it is
/// given. See [`cover_wanted`] and [`spectrum_wanted`] for when each asks.
fn now_playing_rows(area: Rect, app: &App) -> u16 {
    if cover_wanted(area, app) || spectrum_wanted(area, app) {
        COVER_ROWS.saturating_add(2)
    } else {
        5
    }
}

/// Whether the cover column is reserved this frame: wanted, room for it, and the
/// track has art.
///
/// Reserved on whether the track *has* art, not on whether the image has
/// decoded yet ([`App::now_playing_has_cover`]): a track with a cover still on
/// its way holds the column and shows a placeholder, so the box does not
/// collapse and then jump back on the moment between a track change and its art
/// arriving - nearly every change. Only a track with no art at all folds it,
/// like the queue column when there is nothing to show.
fn cover_wanted(area: Rect, app: &App) -> bool {
    app.cover_box_shown() && area.height >= COVER_MIN_HEIGHT && app.now_playing_has_cover()
}

/// The columns the cover takes in a box `width` by `rows` inside its border, the
/// blank one after it included.
///
/// Twice as wide as tall for a square picture, but never wider than half the
/// box - a narrow terminal keeps the words legible ahead of the art.
fn cover_cols(width: u16, rows: u16) -> u16 {
    rows.saturating_mul(2)
        .min(width.saturating_sub(width / 2))
        .saturating_add(1)
}

/// Whether the spectrum is drawn this frame: asked for, something to draw it of,
/// and room for enough bars beside whatever the cover takes.
fn spectrum_wanted(area: Rect, app: &App) -> bool {
    let inside = area.width.saturating_sub(2);
    let cover = if cover_wanted(area, app) {
        cover_cols(inside, COVER_ROWS)
    } else {
        0
    };
    app.spectrum_on
        && area.height >= COVER_MIN_HEIGHT
        && app.now_playing.is_some()
        && bars_across(inside.saturating_sub(cover)).is_some()
}

/// A bar of the spectrum and the blank column before it, in cells.
const BAR_PITCH: u16 = 3;

/// The fewest bars worth calling a spectrum. The narrowest layout the interface
/// is held to is 60 columns, which leaves room for 13 beside the cover.
const BARS_MIN: u16 = 12;

/// The most: two to a band. Past that a wider window gets wider bars.
#[allow(
    clippy::cast_possible_truncation,
    reason = "under a hundred, and a const cannot call try_from"
)]
const BARS_MAX: u16 = 2 * BAND_COUNT as u16;

/// How many bars fill `width` columns, and how many each takes with the blank
/// one before it. `None` where too few would fit.
fn bars_across(width: u16) -> Option<(u16, u16)> {
    let pitch = BAR_PITCH.max(width.div_ceil(BARS_MAX));
    let count = width / pitch;
    (count >= BARS_MIN).then_some((count, pitch))
}

/// The three widths every overlay is one of, and the margin all of them keep.
///
/// There were eight caps and two margin rules before: two overlays shared a cap
/// of 76 and still came out different widths because one subtracted a margin and
/// the other did not, and three ran to the edges of the screen while the other
/// seven floated. No evidence says any particular number is better than any
/// other - which is why this is three buckets rather than ten tuned figures.
///
/// `OVERLAY_MEDIUM` is 84 and not 80 because that is the width the keyboard
/// reference's rows were laid out for. Anything narrower starts wrapping the one
/// overlay whose whole job is to be read.
const OVERLAY_WIDE: u16 = 120;
const OVERLAY_MEDIUM: u16 = 84;
const OVERLAY_NARROW: u16 = 64;

/// How the running version is spelled wherever it is shown.
///
/// One spelling, used in both places it appears, so a screenshot and an overlay
/// cannot disagree about which build is on screen.
const VERSION_TAG: &str = concat!("v", env!("CARGO_PKG_VERSION"));
/// Cells kept clear each side, so an overlay never touches the screen edge.
const OVERLAY_MARGIN: u16 = 2;

/// One piece of an overlay's footer: a key that can be clicked, or the prose
/// between the keys.
enum Foot {
    /// What is printed, and the key it presses. The two are separate because
    /// `Esc` is four cells and one key, and `g G` reads as a pair.
    Key(&'static str, KeyCode),
    Text(&'static str),
}

/// Draw an overlay's footer with every key in it live.
///
/// The bottom row's rule - **every key printed is itself the button** - applied
/// to the overlays, which printed theirs as flat dim text. That was not a parity
/// defect, since every action in these boxes is reachable with the mouse by
/// other means, but in two of them it was worse than dead: any click closed the
/// overlay, so clicking `j k scroll` did the opposite of what the words said.
///
/// The hit boxes come out of the same left-to-right walk that paints the spans,
/// like every other control here, and the hit is [`Hit::Key`] - so a click here
/// runs the key handler rather than a parallel implementation of it.
///
/// The caller must have cleared the frame's own hit boxes first: an overlay is
/// modal, and the header behind it must not answer to a click that lands on the
/// box drawn over it.
fn overlay_footer(f: &mut Frame, app: &mut App, area: Rect, parts: &[Foot]) {
    let t = app.theme();
    let mut bar = ControlBar::new(area);
    for part in parts {
        match part {
            Foot::Key(label, code) => {
                bar.button(*label, Hit::Key(*code), Style::default().fg(t.text));
            }
            Foot::Text(text) => bar.label(*text, Style::default().fg(t.faint)),
        }
    }
    app.hits.extend(bar.hits);
    f.render_widget(Paragraph::new(Line::from(bar.spans)), area);
}

/// How wide an overlay is on this terminal: its bucket, or the room there is.
fn overlay_width(area: Rect, cap: u16) -> u16 {
    area.width
        .saturating_sub(OVERLAY_MARGIN.saturating_mul(2))
        .min(cap)
}

pub fn render(f: &mut Frame, app: &mut App) {
    let rows = Layout::vertical([
        Constraint::Length(1),                               // header / tabs
        Constraint::Min(1),                                  // the list, and the queue beside it
        Constraint::Length(now_playing_rows(f.area(), app)), // the now-playing box
        Constraint::Length(1), // the keyboard reference, outside the box
    ])
    .split(f.area());

    // The surface first, so a theme's background is the background rather than
    // a suggestion. `Clear` resets the cells it covers back to the terminal's
    // own colours, so every overlay repaints this on its own block.
    f.render_widget(Block::default().style(app.theme().surface()), f.area());

    // Hit boxes are geometry, so the renderer owns them. Rebuilt every frame.
    app.hits.clear();
    // And so is where the cover went. Cleared here and set only where a picture
    // is actually painted, so a frame that draws none says so - `cover_paint`
    // reads a zero rect as "no picture wanted", which is what takes one off the
    // screen when the box folds away or an overlay stands over it.
    app.cover_rect = Rect::default();
    // The same for the bars, and a zero rect is what has the player stop
    // measuring what nobody can see.
    app.spectrum_rect = Rect::default();
    header(f, app, rows[0]);
    if f.area().width >= WIDE_COLS && app.queue_shown {
        let cols =
            Layout::horizontal([Constraint::Min(1), Constraint::Length(QUEUE_COLS)]).split(rows[1]);
        // The queue first, because it is what publishes its own rect and both
        // the list's cursor and the bottom row's focus hint are drawn by
        // whether that rect exists. Reading last frame's would put them a frame
        // behind the layout on the one frame a resize crosses the breakpoint.
        queue_column(f, app, cols[1]);
        list(f, app, cols[0]);
    } else {
        // No column means no second region: the queue's rect goes away with it,
        // so a narrow terminal and a collapsed column are alike in the one way
        // that matters - nothing there is focusable or clickable, and the list
        // keeps the single cursor it has always had.
        app.queue_inner = Rect::default();
        list(f, app, rows[1]);
    }
    now_playing(f, app, rows[2]);
    key_row(f, app, rows[3]);
    tooltip(f, app);

    // Drawn last so it sits over everything, and after the hit boxes above have
    // been registered - `App` ignores them while the overlay is up.
    if app.mode == Mode::Help {
        let area = f.area();
        help_overlay(f, app, area);
    }
    if app.mode == Mode::Log {
        let area = f.area();
        log_overlay(f, area, app);
    }
    if app.mode == Mode::Graph {
        let area = f.area();
        graph_overlay(f, area, app);
    }
    if app.mode == Mode::SetupAudio {
        let area = f.area();
        setup_overlay(f, area, app);
    }
    if app.mode == Mode::CodecSwitch {
        let area = f.area();
        codec_switch_overlay(f, area, app);
    }
    if app.mode == Mode::Devices {
        device_overlay(f, f.area(), app);
    }
    if app.mode == Mode::Themes {
        theme_overlay(f, f.area(), app);
    }
    if app.mode == Mode::Credentials {
        let area = f.area();
        credentials_overlay(f, app, area);
    }
    if app.mode == Mode::Login {
        let area = f.area();
        login_overlay(f, app, area);
    }
    if app.mode == Mode::AddTo {
        add_to_overlay(f, f.area(), app);
    }
    if app.mode == Mode::Prompt {
        let area = f.area();
        prompt_overlay(f, app, area);
    }
    if app.mode == Mode::Confirm {
        let area = f.area();
        confirm_overlay(f, app, area);
    }
}

/// The box a playlist name is typed into.
///
/// Modal like the consent screen, and for a milder version of the same reason:
/// the keys being pressed are text, so anything behind this that answered to a
/// letter would answer to the name being typed.
fn prompt_overlay(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme();
    let Some(question) = app.prompt_question() else {
        return;
    };
    // Whatever the header and the bottom row registered this frame is behind
    // this box; clearing before anything else means a terminal too short to
    // draw the controls leaves nothing clickable rather than last frame's.
    app.hits.clear();
    let width = overlay_width(area, OVERLAY_NARROW);
    let height = 5u16.min(area.height);
    let rect = centred(area, width, height);

    f.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .style(t.surface())
        .border_style(Style::default().fg(t.accent))
        .title(format!(" {question} "));
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    if inner.height == 0 {
        return;
    }

    // The tail rather than the head, and the same cursor glyph the paste box
    // uses: a name longer than the box should show what is still being typed.
    let room = usize::from(inner.width).saturating_sub(3);
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(" ".to_string(), Style::default()),
            Span::styled(tail(&app.prompt_text, room), Style::default().fg(t.text)),
            Span::styled("▏".to_string(), Style::default().fg(t.accent)),
        ])),
        Rect { height: 1, ..inner },
    );

    if inner.height < 3 {
        return;
    }
    let line = Rect {
        y: inner.y.saturating_add(2),
        height: 1,
        ..inner
    };
    let dim = Style::default().fg(t.faint);
    let key = Style::default().fg(t.accent);
    let mut bar = ControlBar::new(line);
    bar.label(" [", dim);
    bar.button("Enter", Hit::SubmitPrompt, key);
    bar.label("] save   [", dim);
    bar.button("Esc", Hit::CancelPrompt, key);
    bar.label("] cancel", dim);
    app.hits.extend(bar.hits.iter().copied());
    f.render_widget(Paragraph::new(Line::from(bar.spans)), line);
}

/// The question asked before something that cannot be taken back.
///
/// **Nothing outside the two controls answers it.** `App::on_mouse` swallows
/// every other click while this is up, and the hit boxes are the only way in -
/// so a click that lands on the prose, on the border, or on the list behind
/// does nothing at all. The one control that destroys something is drawn in the
/// error colour and says what it will destroy, rather than reading "OK".
fn confirm_overlay(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme();
    let Some(lines) = app.confirm_question() else {
        return;
    };
    let verb = app.confirm_verb().unwrap_or("do it");
    app.hits.clear();
    let rows = u16::try_from(lines.len()).unwrap_or(u16::MAX);
    let width = overlay_width(area, OVERLAY_NARROW);
    let height = rows.saturating_add(4).min(area.height);
    let rect = centred(area, width, height);

    f.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .style(t.surface())
        // The error colour, not the accent: this box is the one place in priel
        // where saying yes cannot be walked back.
        .border_style(Style::default().fg(t.error))
        .title(" Are you sure? ");
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    if inner.height == 0 {
        return;
    }

    let body: Vec<Line<'static>> = lines
        .iter()
        .enumerate()
        .map(|(i, text)| {
            // The first line names the thing; the rest say what it means.
            let style = if i == 0 {
                Style::default().fg(t.text)
            } else {
                Style::default().fg(t.muted)
            };
            Line::from(Span::styled(format!(" {text}"), style))
        })
        .collect();
    f.render_widget(Paragraph::new(body), inner);

    let choices = rows.saturating_add(1);
    if choices >= inner.height {
        return; // too short to draw them, so there is nothing to click either
    }
    let line = Rect {
        y: inner.y.saturating_add(choices),
        height: 1,
        ..inner
    };
    let dim = Style::default().fg(t.faint);
    let mut bar = ControlBar::new(line);
    bar.label(" [", dim);
    bar.button("y", Hit::ConfirmYes, Style::default().fg(t.error));
    bar.label(format!("] {verb}   ["), dim);
    // Backing out is the easy one to reach, and the one every other key here
    // already means.
    bar.button("n", Hit::ConfirmNo, Style::default().fg(t.accent));
    bar.label("] keep it   (Esc)", dim);
    app.hits.extend(bar.hits.iter().copied());
    f.render_widget(Paragraph::new(Line::from(bar.spans)), line);
}

/// The picker that chooses which playlist a track goes into.
///
/// The output picker's shape, windowed the same way and hit-boxed in the same
/// left-to-right walk, so the gesture a listener already knows works here.
fn add_to_overlay(f: &mut Frame, area: Rect, app: &mut App) {
    let t = app.theme();
    let width = overlay_width(area, OVERLAY_WIDE);
    let height = area.height.saturating_sub(2);
    let rect = centred(area, width, height);

    f.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .style(t.surface())
        .border_style(Style::default().fg(t.accent))
        .title(" Add to playlist ");
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    // Cleared before the early return, so a terminal too short to draw a row
    // cannot leave the last frame's boxes behind to be clicked.
    app.add_rows.clear();
    if inner.height <= 1 {
        return;
    }

    let body = Rect {
        height: inner.height.saturating_sub(1),
        ..inner
    };
    if app.playlists.is_empty() {
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "  Fetching your playlists…",
                Style::default().fg(t.faint),
            ))),
            body,
        );
    } else {
        add_to_rows(f, app, body);
    }

    overlay_footer(
        f,
        app,
        Rect {
            y: inner.y + inner.height.saturating_sub(1),
            height: 1,
            ..inner
        },
        &[
            Foot::Text("  "),
            Foot::Key("j", KeyCode::Char('j')),
            Foot::Text(" "),
            Foot::Key("k", KeyCode::Char('k')),
            Foot::Text(" move \u{b7} "),
            Foot::Key("g", KeyCode::Char('g')),
            Foot::Text(" "),
            Foot::Key("G", KeyCode::Char('G')),
            Foot::Text(" ends \u{b7} "),
            Foot::Key("Enter", KeyCode::Enter),
            Foot::Text(" add \u{b7} click \u{b7} "),
            Foot::Key("Esc", KeyCode::Esc),
            Foot::Text(" or "),
            Foot::Key("q", KeyCode::Char('q')),
            Foot::Text(" to close"),
        ],
    );
}

/// The picker's rows, windowed onto the selection.
fn add_to_rows(f: &mut Frame, app: &mut App, body: Rect) {
    let t = app.theme();
    let total = app.playlists.len();
    let h = body.height as usize;
    let selected = app.add_selected_row();
    if selected < app.add_offset {
        app.add_offset = selected;
    } else if selected >= app.add_offset + h {
        app.add_offset = selected + 1 - h;
    }
    if app.add_offset >= total {
        app.add_offset = 0;
    }

    let name_width = usize::from(body.width).saturating_sub(14);
    let mut rows = Vec::new();
    for (i, index) in (app.add_offset..(app.add_offset + h).min(total)).enumerate() {
        let p = &app.playlists[index];
        let text = format!(
            "  {}  {:>5} tracks",
            field(&p.title, name_width),
            p.num_tracks
        );
        let style = if index == selected {
            t.selection()
        } else {
            Style::default()
        };
        let rect = Rect {
            x: body.x,
            y: body.y + u16::try_from(i).unwrap_or(u16::MAX),
            width: body.width,
            height: 1,
        };
        f.render_widget(Paragraph::new(text).style(style), rect);
        rows.push((rect, index));
    }
    app.add_rows = rows;
}

/// How far an overlay's content sits from its own border.
///
/// Two cells, everywhere. Every footer already used it and most bodies did; the
/// two that did not gave their box a left edge of its own.
const OVERLAY_INDENT: u16 = 2;

/// `area` moved in from the left by [`OVERLAY_INDENT`], never past its own end.
fn indented(area: Rect) -> Rect {
    Rect {
        x: area.x.saturating_add(OVERLAY_INDENT),
        width: area.width.saturating_sub(OVERLAY_INDENT),
        ..area
    }
}

/// A box of the given size in the middle of `area`.
///
/// Extracted because five overlays did the same arithmetic, and one of them
/// getting it subtly wrong is a box that hangs off the edge of the terminal.
fn centred(area: Rect, width: u16, height: u16) -> Rect {
    Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    }
}

/// The sign-in screen.
///
/// The redirect lands on the service's own site, which priel cannot listen on,
/// so the last step is unavoidably a paste. Everything around it is made as
/// short as possible: the browser is already open, the box is already focused,
/// and one paste plus Enter finishes the job.
fn login_overlay(f: &mut Frame, app: &mut App, area: Rect) {
    // Read before the mutable borrow the hit boxes need, as the header does.
    let t = app.theme();
    let flow = app
        .login()
        .map(|f| (f.is_busy(), f.pasted.clone(), f.status.clone()));
    // Modal: whatever the header and the bottom row registered this frame is
    // behind this screen and must not be reachable through it. Cleared before
    // the guard below, so a mode with no flow to draw is not a mode in which the
    // header underneath quietly answers to clicks.
    app.hits.clear();
    let Some((busy, pasted, status)) = flow else {
        return;
    };
    let width = overlay_width(area, OVERLAY_MEDIUM);
    let height = 16u16.min(area.height);
    let rect = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };

    f.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .style(t.surface())
        .border_style(Style::default().fg(t.accent))
        .title(" Sign in ");
    let inner = block.inner(rect);
    f.render_widget(block, rect);

    let dim = Style::default().fg(t.muted);
    let key = Style::default().fg(t.accent);
    let mut lines = vec![
        Line::from(Span::styled(
            "A browser should have opened. Sign in there.",
            dim,
        )),
        Line::raw(""),
        Line::from(Span::styled(
            "You will land on a page that looks like an error. That is",
            dim,
        )),
        Line::from(Span::styled(
            "expected. Copy its address and paste it below.",
            dim,
        )),
        Line::raw(""),
    ];

    if busy {
        lines.push(Line::from(Span::styled(
            "    signing in…",
            Style::default().fg(t.notice),
        )));
    } else {
        // A pasted URL is far wider than the box; show the tail, which is where
        // the code sits, so the user can see something arrived.
        let shown = tail(&pasted, inner.width.saturating_sub(6) as usize);
        lines.push(Line::from(vec![
            Span::styled("    ", dim),
            Span::styled(
                if shown.is_empty() {
                    "paste here…".to_string()
                } else {
                    shown
                },
                if pasted.is_empty() {
                    Style::default().fg(t.faint)
                } else {
                    Style::default().fg(t.text)
                },
            ),
            Span::styled("▏", key),
        ]));
    }

    lines.push(Line::raw(""));
    if let Some(status) = &status {
        lines.push(Line::from(Span::styled(
            format!("    {status}"),
            Style::default().fg(t.notice),
        )));
        lines.push(Line::raw(""));
    }
    // The rows of actions are placed by hand rather than pushed onto the
    // paragraph, because a control needs a rect of its own to register the hit
    // box that makes it one. Everything above is prose.
    let used = u16::try_from(lines.len()).unwrap_or(u16::MAX);
    f.render_widget(Paragraph::new(lines), inner);
    login_controls(f, app, inner, used);
}

/// The sign-in screen's four actions, as controls.
///
/// Laid out and hit-boxed in the same left-to-right walk the header's are, from
/// the row `used` lines down. A row the box was too short to draw registers
/// nothing: a control that was never painted must not answer to a click.
fn login_controls(f: &mut Frame, app: &mut App, inner: Rect, used: u16) {
    let t = app.theme();
    let dim = Style::default().fg(t.muted);
    let key = Style::default().fg(t.accent);
    let mut row = |y: u16, build: &dyn Fn(&mut ControlBar)| {
        if y >= inner.height {
            return;
        }
        let line = Rect {
            y: inner.y.saturating_add(y),
            height: 1,
            ..inner
        };
        let mut bar = ControlBar::new(line);
        build(&mut bar);
        app.hits.extend(bar.hits.iter().copied());
        f.render_widget(Paragraph::new(Line::from(bar.spans)), line);
    };

    row(used, &|bar: &mut ControlBar| {
        bar.label("    [", dim);
        bar.button("Enter", Hit::SubmitLogin, key);
        bar.label("] sign in   [", dim);
        bar.button("Ctrl-O", Hit::ReopenBrowser, key);
        bar.label("] reopen browser   [", dim);
        bar.button("Ctrl-U", Hit::ClearPaste, key);
        bar.label("] clear", dim);
    });
    row(used.saturating_add(1), &|bar: &mut ControlBar| {
        bar.label("    [", dim);
        bar.button("Esc", Hit::CancelLogin, key);
        bar.label("] cancel", dim);
    });
}

/// The last `width` characters, so a long URL shows its tail.
fn tail(s: &str, width: usize) -> String {
    let count = s.chars().count();
    if count <= width {
        return s.to_string();
    }
    s.chars().skip(count - width).collect()
}

/// Draw the client-key screen.
///
/// Not a consent prompt: priel fetches the key it needs automatically (a single
/// unauthenticated GET of a public client id). This screen reports progress and,
/// if the fetch fails, explains why and offers a retry. Its controls are
/// hit-boxed in the same walk the header's are, so the mouse reaches them too.
fn credentials_overlay(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme();
    let fetching = app.credentials_fetching();
    // Modal: whatever the header and the bottom row registered this frame is
    // behind this screen and must not be reachable through it.
    app.hits.clear();
    let text = if fetching {
        CREDENTIALS_FETCHING
    } else {
        CREDENTIALS_FAILED
    };
    let rows = u16::try_from(text.len()).unwrap_or(u16::MAX);
    let width = overlay_width(area, OVERLAY_MEDIUM);
    let height = rows.saturating_add(6).min(area.height);
    let rect = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };

    f.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .style(t.surface())
        .border_style(Style::default().fg(t.notice))
        .title(" priel needs a client key ");
    let inner = block.inner(rect);
    f.render_widget(block, rect);

    let lines: Vec<Line<'static>> = text
        .iter()
        .map(|l| {
            // The one fact a reader may need to act on is where to put a key of
            // their own, so that line is the one picked out.
            let emphasised = l.contains("credentials.json");
            let style = if emphasised {
                Style::default().fg(t.accent)
            } else {
                Style::default().fg(t.muted)
            };
            Line::from(Span::styled((*l).to_string(), style))
        })
        .collect();
    f.render_widget(Paragraph::new(lines), inner);

    // A blank line after the prose, then the controls. Retry only appears when
    // nothing is in flight; quit is always there. Placed by hand rather than
    // pushed onto the paragraph because the controls need a rect of their own to
    // register hit boxes in.
    let dim = Style::default().fg(t.muted);
    let key = Style::default().fg(t.accent);
    let choices = rows.saturating_add(1);
    if choices >= inner.height {
        return; // too short to draw them, so nothing to click either
    }
    let line = Rect {
        y: inner.y.saturating_add(choices),
        height: 1,
        ..inner
    };
    let mut bar = ControlBar::new(line);
    bar.label("    [", dim);
    if !fetching {
        bar.button("r", Hit::FetchCredentials, key);
        bar.label("] retry   [", dim);
    }
    bar.button("q", Hit::Quit, key);
    bar.label("] quit", dim);
    app.hits.extend(bar.hits.iter().copied());
    f.render_widget(Paragraph::new(Line::from(bar.spans)), line);
}

/// The client-key screen while the automatic fetch is in flight.
const CREDENTIALS_FETCHING: &[&str] = &[
    "priel needs a client key to sign you in, and fetches",
    "one automatically from the open-source project the",
    "native Linux players share - not priel's own key.",
    "",
    "Fetching it now…",
];

/// The client-key screen when the automatic fetch has failed.
///
/// It carries what a user can act on: the likely cause, that a retry may help,
/// and how to supply a key by hand instead.
const CREDENTIALS_FAILED: &[&str] = &[
    "priel could not fetch the client key it needs to",
    "sign you in.",
    "",
    "The upstream credentials may have changed; new ones",
    "can take a little while to appear - retry in a moment.",
    "",
    "Prefer to set it yourself? Put a client_id (and",
    "client_secret) in",
    "~/.local/state/priel/credentials.json",
    "and restart priel.",
];

/// One line of the reference: the keys it names, and what they do.
///
/// A key carries the action it runs, so the reference is not a description of
/// the interface but the interface itself - clicking `M` here opens the log the
/// same way pressing `M` does. `None` marks a line that names no action: the
/// vocabulary of the fidelity badges, and the mouse gestures that have no key.
struct HelpRow {
    keys: &'static [(&'static str, Option<Hit>)],
    what: &'static str,
}

const fn row(keys: &'static [(&'static str, Option<Hit>)], what: &'static str) -> HelpRow {
    HelpRow { keys, what }
}

/// The complete reference, in two columns.
///
/// **This is where the mouse reaches everything.** The bottom row carries only
/// what is used constantly and drops hints as the terminal narrows, and the
/// header runs out of width too; this overlay is sized to the terminal and is
/// opened by a `[?]` that is never dropped, so a key that is listed here can be
/// clicked at any width. That is what lets rarely-used actions stay out of the
/// competition for space down there without becoming keyboard-only.
const HELP_LEFT: &[(&str, &[HelpRow])] = &[
    (
        "Views",
        &[
            row(&[("Tab", Some(Hit::CycleView))], "cycle views"),
            row(
                &[
                    ("1", Some(Hit::View(View::Favorites))),
                    ("2", Some(Hit::View(View::Playlists))),
                    ("3", Some(Hit::View(View::Search))),
                    ("4", Some(Hit::View(View::Mixes))),
                ],
                "jump to a view",
            ),
            row(&[("Enter", Some(Hit::Enter))], "open playlist or mix"),
            // Named for what it does rather than for one of the two lists it
            // can land on: a control that promised the playlists would be wrong
            // half the time it was clicked.
            row(&[("Esc", Some(Hit::Back))], "back to the list"),
            row(&[("r", Some(Hit::Reload))], "reload this list"),
            row(&[("M", Some(Hit::Log))], "recent log messages"),
        ],
    ),
    (
        "Move",
        &[
            row(
                &[("j", Some(Hit::MoveDown)), ("k", Some(Hit::MoveUp))],
                "move the selection",
            ),
            row(
                &[("Down", Some(Hit::MoveDown)), ("Up", Some(Hit::MoveUp))],
                "move the selection",
            ),
            row(
                &[("J", Some(Hit::PageDown)), ("K", Some(Hit::PageUp))],
                "page down / up",
            ),
            row(
                &[
                    ("Ctrl-D", Some(Hit::HalfPageDown)),
                    ("Ctrl-U", Some(Hit::HalfPageUp)),
                ],
                "half page down / up",
            ),
            row(
                &[("g", Some(Hit::Top)), ("G", Some(Hit::Bottom))],
                "first / last row",
            ),
            // The keys above all act on whichever of the two lists this one
            // last pointed at, which is why it sits at the end of them.
            row(&[("Ctrl-W", Some(Hit::CycleFocus))], "browse list / queue"),
            // Its shifted sibling, and the only place either is named at an
            // ordinary width: the bottom row gives the focus hint up first and
            // never had room for this one.
            row(&[("W", Some(Hit::QueueColumn))], "show / hide the queue"),
            row(&[("C", Some(Hit::CoverArt))], "cycle the cover"),
            row(&[("v", Some(Hit::Spectrum))], "show / hide the spectrum"),
        ],
    ),
    (
        "Output",
        &[
            row(&[("D", Some(Hit::Graph))], "the output report"),
            row(&[("d", Some(Hit::Devices))], "choose the device"),
            // The picker carries its own toggle, and `x` outside the picker is
            // not an action at all, so this line names a key rather than
            // offering a control that would do nothing where it was clicked.
            row(&[("x", None)], "exclusive, in the picker"),
            // Last of the actions, and deliberately above the glossary below
            // it: a short terminal clips this column from the bottom, and what
            // it may take is a word being explained, never a control.
            row(&[("0", Some(Hit::VolUnity))], "restore unity gain"),
            row(&[("exclusive", None)], "the device is priel's"),
            row(&[("direct", None)], "the card itself, no mixer"),
            row(&[("DAC", None)], "live from the device"),
            row(&[("OUT", None)], "what the server took"),
            row(&[("bit-perfect", None)], "nothing altered"),
            row(&[("near", None)], "level changed only"),
            row(&[("resampled", None)], "rate changed"),
            row(&[("truncated", None)], "format too narrow"),
            // The mark decision nine turns on: a stage that cannot exist is
            // fully evidenced, so this appears only where one that could exist
            // went unread.
            row(&[("✓?", None)], "a stage went unread"),
            row(&[("sink", None)], "the shared output level"),
            row(&[("⚠ in D", None)], "the node that did it"),
            row(&[("permitted", None)], "rates the server may use"),
        ],
    ),
];

const HELP_RIGHT: &[(&str, &[HelpRow])] = &[
    (
        "Play",
        &[
            row(&[("Enter", Some(Hit::Enter))], "play selected track"),
            row(&[("space", Some(Hit::PlayPause))], "pause / resume"),
            row(
                &[("h", Some(Hit::SeekBack)), ("l", Some(Hit::SeekFwd))],
                "seek -5s / +5s",
            ),
            row(
                &[("L", Some(Hit::Next)), ("H", Some(Hit::Prev))],
                "next / previous track",
            ),
            row(
                &[("n", Some(Hit::Next)), ("p", Some(Hit::Prev))],
                "next / previous track",
            ),
            row(&[("s", Some(Hit::Shuffle))], "shuffle the play order"),
            row(&[("e", Some(Hit::Repeat))], "repeat: off / all / one"),
            row(&[("c", Some(Hit::Continue))], "keep playing at the end"),
            // The vocabulary, not an action: the three marks the one control
            // wears, so which of three it is in is readable here as well as on
            // screen - and the one interaction between the two keys above it,
            // which is why the `∞` goes dark under a repeat.
            row(&[("⟳- ⟳A ⟳1", None)], "none / queue / track"),
            row(&[("repeat", None)], "outranks the radio"),
            // The vocabulary, not an action: this is the word the queue counter
            // wears once the music stopped being something anybody picked.
            row(&[("radio", None)], "suggested, not chosen"),
            // The vocabulary again: the mark the queue puts on the entries the
            // radio added, so the glyph is explained where the keys are read as
            // well as in the column it appears in.
            row(&[("~", None)], "the radio queued it"),
            row(
                &[("f", Some(Hit::FavoriteSelected))],
                "favorite selected track",
            ),
            row(
                &[("F", Some(Hit::FavoriteNowPlaying))],
                "favorite playing track",
            ),
            // The vocabulary, not an action: the glyphs are what the two keys
            // above put on a row, and hollow means "not, as far as priel has
            // been told" - it loads the favorites a page at a time.
            row(&[("♥ ♡", None)], "kept / not kept"),
            row(
                &[("+", Some(Hit::VolUp)), ("-", Some(Hit::VolDown))],
                "volume up / down",
            ),
        ],
    ),
    (
        // Every one of these is reachable only from here with the mouse: none
        // of them is common enough to earn width on the bottom row, and the
        // reference is where an action that is not constantly used belongs.
        "Playlists",
        &[
            row(&[("N", Some(Hit::NewPlaylist))], "new playlist"),
            row(&[("R", Some(Hit::RenamePlaylist))], "rename this playlist"),
            row(
                &[
                    ("a", Some(Hit::AddToPlaylist)),
                    ("A", Some(Hit::AddNowPlaying)),
                ],
                "add selected / playing track",
            ),
            row(
                &[("X", Some(Hit::RemoveSelected))],
                "delete playlist / track",
            ),
            // The vocabulary again: `X` asks first, and this says so where the
            // key is read rather than only where it is pressed.
            row(&[("y", None), ("n", None)], "answer that question"),
        ],
    ),
    (
        "Find",
        &[
            row(&[("/", Some(Hit::Filter))], "filter this list"),
            row(&[("i", Some(Hit::EditSearch))], "edit search query"),
            // Accepting or cancelling what has been typed belongs to the box
            // being typed in. There is nothing to point at here, and no control
            // that could stand for a keystroke aimed at a text field.
            row(&[("Enter", None), ("Esc", None)], "accept / cancel"),
        ],
    ),
    (
        "Session",
        &[
            row(&[("S", Some(Hit::SignIn))], "sign in again"),
            row(&[("t", Some(Hit::Themes))], "colour theme"),
            row(&[("q", Some(Hit::Quit))], "quit priel"),
            // Not an action, and the only place the running program says where
            // a remembered palette, device or exclusivity actually goes. The
            // path is the XDG default; $XDG_CONFIG_HOME moves it, which is what
            // the man page is for.
            row(&[("settings.conf", None)], "in ~/.config/priel"),
        ],
    ),
    (
        "Mouse",
        &[
            // The gestures themselves: these have no key and need none, because
            // every action they reach is bound above.
            row(&[("wheel", None)], "move the selection"),
            row(&[("double-click", None)], "play a row"),
            row(&[("click drag", None)], "seek on progress bar"),
            row(&[("click", None)], "any key printed here"),
        ],
    ),
];

/// How many lines a column of the reference occupies, blank separators included.
fn help_height(sections: &[(&str, &[HelpRow])]) -> usize {
    sections
        .iter()
        .map(|(_, rows)| rows.len() + 1)
        .sum::<usize>()
        + sections.len().saturating_sub(1)
}

/// Where the description column starts, in cells from the left of the overlay.
const HELP_KEY_FIELD: u16 = 16;

/// Draw one column of the reference, registering a hit box for every key that
/// names an action.
///
/// The hit boxes are built in the same left-to-right walk that lays the spans
/// out, through the same `ControlBar` the header uses, so what was painted and
/// what is clickable are the same cells. Rows past the bottom of `area` are
/// neither drawn nor registered: a control clipped off the overlay must not
/// still answer to a click at the place it would have been.
fn help_column(
    f: &mut Frame,
    area: Rect,
    sections: &[(&str, &[HelpRow])],
    hits: &mut Vec<(Rect, Hit)>,
    t: &Theme,
    skip: usize,
) {
    let dim = Style::default().fg(t.faint);
    // Laid out in content lines, drawn in screen rows. Every line is counted
    // whether or not it is drawn - a header scrolled off the top still moves
    // its own rows down - and a line outside the window registers no hit box,
    // so a control that is not on screen does not answer to a click where it
    // used to be.
    let mut line = 0usize;
    let place = |line: &mut usize| {
        let at = *line;
        *line = line.saturating_add(1);
        let offset = at.checked_sub(skip)?;
        let y = area
            .y
            .checked_add(u16::try_from(offset).unwrap_or(u16::MAX))?;
        (y < area.y.saturating_add(area.height)).then_some(Rect {
            y,
            height: 1,
            ..area
        })
    };
    for (i, (title, rows)) in sections.iter().enumerate() {
        if i > 0 {
            let _ = place(&mut line); // a blank line between sections
        }
        if let Some(head) = place(&mut line) {
            f.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    (*title).to_string(),
                    Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
                ))),
                head,
            );
        }
        for r in *rows {
            let Some(row) = place(&mut line) else {
                continue;
            };
            let mut bar = ControlBar::new(row);
            bar.label("  ", Style::default());
            for (n, (key, hit)) in r.keys.iter().enumerate() {
                if n > 0 {
                    bar.label(" ", Style::default());
                }
                let style = Style::default().fg(t.text);
                match hit {
                    Some(h) => bar.button(*key, *h, style),
                    None => bar.label(*key, style),
                }
            }
            // Pad to the description column, and never to nothing: a key field
            // wider than the column must not run into the description.
            let used = bar.x.saturating_sub(area.x);
            let pad = usize::from(HELP_KEY_FIELD.saturating_sub(used)).max(1);
            bar.label(" ".repeat(pad), Style::default());
            bar.label(r.what, dim);
            hits.extend(bar.hits.iter().copied());
            f.render_widget(Paragraph::new(Line::from(bar.spans)), row);
        }
    }
}

/// The recent diagnostics, newest last.
///
/// Modal and deliberately plain. This is the answer to "something just went
/// wrong and I do not want to leave the player to find out what" - the same
/// lines that are in the log file, without going to look for it.
fn log_overlay(f: &mut Frame, area: Rect, app: &mut App) {
    let t = app.theme();
    // Modal: whatever the header and the key row registered this frame is behind
    // this box, and must not answer to a click that lands on the box drawn over
    // it. Cleared before the footer registers its own.
    app.hits.clear();
    let width = overlay_width(area, OVERLAY_WIDE);
    let height = area.height.saturating_sub(2);
    let rect = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };

    f.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .style(t.surface())
        .border_style(Style::default().fg(t.accent))
        .title(" Recent log ");
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    if inner.height == 0 {
        return;
    }

    // One row goes to the way out, as in the help overlay: an overlay that does
    // not say how to close it is a trap.
    //
    // Indented two cells to the same left edge the footer below and every other
    // overlay's body already use. Without it this box had two left edges of its
    // own, the lines against the border and the footer clear of it.
    let body = indented(Rect {
        height: inner.height.saturating_sub(1),
        ..inner
    });
    let all = app.log_lines();
    let lines: Vec<Line> = if all.is_empty() {
        vec![Line::from(Span::styled(
            "Nothing recorded yet.",
            Style::default().fg(t.faint),
        ))]
    } else {
        // Windowed from the end: the newest line is the one that is always on
        // screen, and scrolling moves that window back through history.
        let end = all.len().saturating_sub(app.log_offset()).max(1);
        let start = end.saturating_sub(usize::from(body.height));
        all[start..end].iter().map(|l| log_line(l, &t)).collect()
    };
    f.render_widget(Paragraph::new(lines), body);

    if inner.height > 0 {
        overlay_footer(
            f,
            app,
            Rect {
                y: inner.y + inner.height.saturating_sub(1),
                height: 1,
                ..inner
            },
            &[
                Foot::Text("  "),
                Foot::Key("j", KeyCode::Char('j')),
                Foot::Text(" "),
                Foot::Key("k", KeyCode::Char('k')),
                Foot::Text(" scroll · "),
                Foot::Key("g", KeyCode::Char('g')),
                Foot::Text(" "),
                Foot::Key("G", KeyCode::Char('G')),
                Foot::Text(" oldest / newest · "),
                Foot::Key("M", KeyCode::Char('M')),
                Foot::Text(", "),
                Foot::Key("Esc", KeyCode::Esc),
                Foot::Text(" or "),
                Foot::Key("q", KeyCode::Char('q')),
                Foot::Text(" to close"),
            ],
        );
    }
}

/// The chain between priel and the output device.
///
/// The DAC badge on the bottom row says whether the chain is clean, because it
/// reads the device's own live parameters. It cannot say *what* made it that
/// way. This is that answer: every node on the path, in order, with the format
/// each one settled on, and a `⚠` on the node where the track's rate or width is
/// first lost.
///
/// Which node that is - or that no node explains it - is decided in the player
/// crate, by `AudioGraph::attribute`. Nothing here judges anything; it colours
/// what it was handed.
///
/// Modal and scrolled like the log overlay, and for the same reason - a second
/// idiom for the same gesture is its own bug.
fn graph_overlay(f: &mut Frame, area: Rect, app: &mut App) {
    let t = app.theme();
    // Modal, like the log: the frame's own hit boxes go before the footer
    // registers the keys it prints.
    app.hits.clear();
    let rows = app.graph_rows();
    let width = overlay_width(area, OVERLAY_MEDIUM);
    // Two for the border, one for the way out. Sized to the content rather than
    // to the screen: this is a short list and a full-height box around three
    // lines reads as something failing to load.
    let wanted = u16::try_from(rows.len().saturating_add(3)).unwrap_or(u16::MAX);
    let height = wanted.min(area.height);
    let rect = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };

    f.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .style(t.surface())
        .border_style(Style::default().fg(t.accent))
        .title(" Output report ");
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    if inner.height == 0 {
        return;
    }

    // One row goes to the way out, as in the other overlays: an overlay that
    // does not say how to close it is a trap.
    let body = Rect {
        height: inner.height.saturating_sub(1),
        ..inner
    };
    let start = app.graph_offset().min(rows.len().saturating_sub(1));
    let end = start
        .saturating_add(usize::from(body.height))
        .min(rows.len());
    // The actions in the body are the buttons, so their hit boxes come out of
    // the same walk that paints them - like every other control here. A row too
    // far down to be on screen registers nothing, because it was not drawn.
    let mut lines: Vec<Line> = Vec::with_capacity(end.saturating_sub(start));
    for (offset, row) in rows[start..end].iter().enumerate() {
        let y = body
            .y
            .saturating_add(u16::try_from(offset).unwrap_or(u16::MAX));
        let rect = Rect {
            y,
            height: 1,
            ..body
        };
        lines.push(match row.kind {
            GraphRowKind::Action(code) => action_line(row, code, rect, &t, &mut app.hits),
            _ => graph_line(row, body.width, &t),
        });
    }
    f.render_widget(Paragraph::new(lines), body);

    // Navigation and the way out, and nothing else: the actions moved into the
    // body, where they sit beside the finding each one answers. Printing them
    // here as well would be two places to keep in step, and on a narrow terminal
    // this row drops what does not fit - which is how an offer would go missing
    // from the one screen that exists to say what can be done.
    let footer_rect = Rect {
        y: inner.y + inner.height.saturating_sub(1),
        height: 1,
        ..inner
    };
    let mut footer = vec![
        Foot::Text("  "),
        Foot::Key("j", KeyCode::Char('j')),
        Foot::Text(" "),
        Foot::Key("k", KeyCode::Char('k')),
        Foot::Text(" scroll \u{b7} "),
        Foot::Key("g", KeyCode::Char('g')),
        Foot::Text(" "),
        Foot::Key("G", KeyCode::Char('G')),
        Foot::Text(" top / bottom \u{b7} "),
    ];
    footer.extend([
        Foot::Key("D", KeyCode::Char('D')),
        Foot::Text(", "),
        Foot::Key("Esc", KeyCode::Esc),
        Foot::Text(" or "),
        Foot::Key("q", KeyCode::Char('q')),
        Foot::Text(" to close"),
    ]);
    overlay_footer(f, app, footer_rect, &footer);
}

/// One row of the graph overlay: what the node is on the left, what it
/// negotiated on the right.
///
/// The gap between them is measured with `Span::width`, the same unicode-width
/// measurement ratatui draws with, so a description with wide glyphs in it does
/// not push the format column off the edge.
fn graph_line(row: &GraphRow, width: u16, t: &Theme) -> Line<'static> {
    let (label_style, detail_style) = match row.kind {
        GraphRowKind::Node => (
            Style::default().fg(t.text).add_modifier(Modifier::BOLD),
            Style::default().fg(t.accent),
        ),
        // The same role the fidelity badge grades an altered stream with: the
        // badge says the samples were rebuilt and this says which node did it,
        // and two colours for one answer would read as two opinions.
        GraphRowKind::Culprit => (
            Style::default()
                .fg(t.verdict_altered)
                .add_modifier(Modifier::BOLD),
            Style::default().fg(t.verdict_altered),
        ),
        GraphRowKind::Link => (Style::default().fg(t.faint), Style::default().fg(t.faint)),
        // An action reaching here has no hit box, so it would print as a key
        // that cannot be clicked - the dead control `overlay_footer` exists to
        // stop. `graph_overlay` routes them to `action_line` instead; this arm
        // is only what the compiler needs to know the match is total.
        GraphRowKind::Note | GraphRowKind::Action(_) => {
            (Style::default().fg(t.muted), Style::default().fg(t.muted))
        }
    };
    let label = Span::styled(row.label.clone(), label_style);
    if row.detail.is_empty() {
        return Line::from(label);
    }
    let detail = Span::styled(row.detail.clone(), detail_style);
    // One cell short of the full width so the format column does not sit
    // against the border, and at least one space even when the two do not fit,
    // so they never run together into one unreadable word; the paragraph clips
    // whatever overflows.
    let gap = usize::from(width.saturating_sub(1))
        .saturating_sub(label.width() + detail.width())
        .max(1);
    Line::from(vec![label, Span::raw(" ".repeat(gap)), detail])
}

/// One action row: `[A] set up audio`, with the key itself as the button.
///
/// Built with a [`ControlBar`] like every other control, so the hit box comes
/// out of the same left-to-right walk that lays out the spans and cannot drift
/// from what was painted. The hit is [`Hit::Key`], so the click runs the key
/// handler rather than a second implementation of the action.
///
/// The bracketed spelling is the bottom row's, deliberately: `[q] quit` down
/// there is a button, and a reader who has learnt that reads these the same way.
fn action_line(
    row: &GraphRow,
    code: KeyCode,
    area: Rect,
    t: &Theme,
    hits: &mut Vec<(Rect, Hit)>,
) -> Line<'static> {
    let mut bar = ControlBar::new(area);
    bar.label("    [", Style::default().fg(t.faint));
    bar.button(
        key_label(code),
        Hit::Key(code),
        Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
    );
    bar.label("] ", Style::default().fg(t.faint));
    bar.label(row.label.clone(), Style::default().fg(t.text));
    // The right column, if it still fits: what this action would change. Dropped
    // rather than wrapped on a narrow box, exactly as the readings above are
    // clipped - the label is the part that has to survive.
    if !row.detail.is_empty() {
        let detail = Span::styled(row.detail.clone(), Style::default().fg(t.muted));
        let width = u16::try_from(detail.width()).unwrap_or(u16::MAX);
        // One cell short of the edge, so it does not sit against the border.
        if let Some(gap) = bar.remaining().checked_sub(width.saturating_add(2)) {
            bar.label(
                " ".repeat(usize::from(gap).saturating_add(1)),
                Style::default(),
            );
            bar.label(detail.content.into_owned(), detail.style);
        }
    }
    hits.append(&mut bar.hits);
    Line::from(bar.spans)
}

/// How a key prints in an action row, matching the bottom row's spelling.
fn key_label(code: KeyCode) -> String {
    match code {
        KeyCode::Char(c) => c.to_string(),
        KeyCode::Esc => "Esc".to_string(),
        KeyCode::Enter => "Enter".to_string(),
        other => format!("{other:?}"),
    }
}

/// What the confirm step says, and the file it would write, for one action.
///
/// Every action previews the same three things - what was found, which file
/// priel would write, and the exact bytes - so a listener reads one shape
/// whatever they are approving. The pin is the exception on both counts: it
/// writes nothing, so it answers `None` for the file and says what it will run
/// instead.
/// The words and the files of a rates pass, pushed onto the preview's body.
///
/// Split out of [`confirm_view`] because it is the one action that writes more
/// than one file and has to explain why - and because what it may *say* depends
/// on what was read, which is a paragraph of its own.
fn rates_preview(
    adding_hz: &[u32],
    reason: SetupReason,
    allowed_hz: &[u32],
    device: Option<&DeviceRates>,
    t: &Theme,
    body: &mut Vec<Line<'static>>,
) -> Vec<((String, String), String)> {
    let styled = |s: String, c| Line::from(Span::styled(s, Style::default().fg(c)));
    // What may be said depends on what was read. The device's rates come from
    // the kernel, so that sentence can claim what the hardware does; a rate the
    // server refused is known only from the server's own setting, and a sink
    // whose rates were never read - every Bluetooth and network sink - must not
    // be described as capable of anything on the strength of it.
    body.push(styled(
        match reason {
            SetupReason::DeviceRates => format!(
                "Your DAC can do {} rate{} PipeWire is not using: {}.",
                adding_hz.len(),
                if adding_hz.len() == 1 { "" } else { "s" },
                fmt_khz_list(adding_hz)
            ),
            SetupReason::ThisTrack => format!(
                "This track plays at {}, which PipeWire is not set to use.",
                fmt_khz_list(adding_hz)
            ),
        },
        t.text,
    ));
    // Every rate the DAC does goes in at once - there is no adding them one
    // track at a time - so say that where the rates were read, and say what the
    // second file is for. The permitted list is one list shared by the whole
    // machine, which is why the DAC needs a rule of its own.
    if let Some(d) = device {
        body.push(Line::default());
        body.push(styled(
            format!(
                "That is every rate it supports: {}.",
                fmt_khz_list(&d.rates_hz)
            ),
            t.muted,
        ));
        body.push(styled(
            "The permitted list is shared by every device here, so the".to_string(),
            t.muted,
        ));
        body.push(styled(
            "second file holds this one to the rates above.".to_string(),
            t.muted,
        ));
    }
    let mut files = vec![(
        preview_path(
            priel_player::setup::conf_dir(),
            priel_player::setup::RATES_CONF,
        ),
        priel_player::setup::rates_conf_text(allowed_hz),
    )];
    if let Some(d) = device {
        files.push((
            preview_path(
                priel_player::setup::reserve_conf_dir(),
                &priel_player::setup::device_rates_conf(&d.node_name),
            ),
            priel_player::setup::device_rates_conf_text(&d.node_name, &d.rates_hz),
        ));
    }
    files
}

/// A file the preview will name, as its directory and then its basename.
///
/// Two pieces, kept apart so neither can be cut off. Both halves are unbounded -
/// a per-device rule is named after a node the listener plugged in - and the
/// preview box clips rather than wrapping, so one path on one line is a promise
/// kept only for short names.
fn preview_path(dir: Option<std::path::PathBuf>, name: &str) -> (String, String) {
    dir.map_or_else(
        || {
            (
                "(priel could not find your config directory)".to_string(),
                name.to_string(),
            )
        },
        |d| (format!("{}/", d.display()), name.to_string()),
    )
}

fn confirm_view(what: &SetupWhat, t: &Theme) -> Vec<Line<'static>> {
    let styled = |s: String, c| Line::from(Span::styled(s, Style::default().fg(c)));
    let mut body = Vec::new();
    // Every file this action would write, in the order it writes them. A list,
    // because a rates pass writes two where it can: the permitted list the graph
    // reads, and the rule that holds this one output to its own rates.
    let files: Vec<((String, String), String)> = match what {
        SetupWhat::Rates {
            adding_hz,
            reason,
            allowed_hz,
            device,
        } => rates_preview(
            adding_hz,
            *reason,
            allowed_hz,
            device.as_ref(),
            t,
            &mut body,
        ),
        SetupWhat::Reserve { card_name, device } => {
            body.push(styled(
                format!("The sound server is holding {device} and mixing into it."),
                t.text,
            ));
            body.push(Line::default());
            // The cost, in the strongest words the box has, because this is the
            // one action that takes something away from the rest of the machine
            // - and the only one whose consequence is not obvious from its name.
            body.push(styled(
                "Nothing else on this machine will be able to play through it.".to_string(),
                t.verdict_altered,
            ));
            vec![(
                preview_path(
                    priel_player::setup::reserve_conf_dir(),
                    priel_player::setup::RESERVE_CONF,
                ),
                priel_player::setup::reserve_conf_text(card_name),
            )]
        }
        SetupWhat::ClearPin { at_hz } => {
            body.push(styled(
                format!(
                    "PipeWire is pinned to {}, whatever its permitted list says.",
                    fmt_khz(*at_hz)
                ),
                t.text,
            ));
            let (cmd, args) = priel_player::setup::clear_pin_argv();
            body.push(Line::default());
            body.push(styled(
                "priel will run this. It writes no file and takes effect now:".to_string(),
                t.muted,
            ));
            body.push(styled(format!("  {cmd} {}", args.join(" ")), t.accent));
            Vec::new()
        }
    };
    if !files.is_empty() {
        body.push(Line::default());
        body.push(styled(
            format!(
                "priel will write {} \u{2014} its own; nothing else is touched:",
                if files.len() == 1 {
                    "this file".to_string()
                } else {
                    format!("these {} files", files.len())
                }
            ),
            t.muted,
        ));
        for ((dir, name), contents) in files {
            body.push(styled(format!("  {dir}"), t.muted));
            body.push(styled(format!("    {name}"), t.accent));
            body.push(Line::default());
            for line in contents.lines() {
                body.push(styled(format!("  {line}"), t.faint));
            }
            body.push(Line::default());
        }
    }
    body
}

/// The body lines and footer keys of the setup overlay for one step.
///
/// Split out so [`setup_overlay`] is just the box around it, and so what each
/// step says is one place to read. The preview reads only what the flow settled
/// when it opened - never the graph again.
fn setup_step_view(
    step: &SetupStep,
    what: &SetupWhat,
    t: &Theme,
) -> (Vec<Line<'static>>, Vec<Foot>) {
    let styled = |s: String, c| Line::from(Span::styled(s, Style::default().fg(c)));
    let mut body: Vec<Line<'static>> = Vec::new();
    let footer = match step {
        SetupStep::Confirm => {
            body.extend(confirm_view(what, t));
            vec![
                Foot::Text("  ["),
                Foot::Key("y", KeyCode::Char('y')),
                Foot::Text(match what {
                    // The verb is the one the action uses, so the key that ends
                    // the confirm names what it is about to do rather than
                    // describing every action as writing something.
                    SetupWhat::ClearPin { .. } => "] clear it   [",
                    _ => "] write it   [",
                }),
                Foot::Key("n", KeyCode::Char('n')),
                Foot::Text("] cancel"),
            ]
        }
        // One in-flight step for all three actions, taking its words from what
        // is in flight - a second waiting state would be a second thing to keep
        // in step with the requests.
        SetupStep::Writing => {
            body.push(styled(
                match what {
                    SetupWhat::ClearPin { .. } => "Clearing the pin\u{2026}".to_string(),
                    _ => "Writing\u{2026}".to_string(),
                },
                t.muted,
            ));
            Vec::new()
        }
        SetupStep::Restart { paths } => {
            // Every path, one per line. A pass that wrote two files and reported
            // one would leave the second unaccounted for on the only screen that
            // says what priel put on the machine.
            body.push(styled(
                if paths.len() == 1 {
                    "Written to:"
                } else {
                    "Written:"
                }
                .to_string(),
                t.text,
            ));
            for path in paths {
                body.push(styled(format!("  {path}"), t.accent));
            }
            body.push(Line::default());
            body.push(styled(
                format!("PipeWire has to restart to {}.", what.restart_promise()),
                t.muted,
            ));
            vec![
                Foot::Text("  ["),
                Foot::Key("r", KeyCode::Char('r')),
                Foot::Text("] restart now   ["),
                Foot::Key("n", KeyCode::Char('n')),
                Foot::Text("] I'll do it later"),
            ]
        }
        SetupStep::Restarting => {
            body.push(styled("Restarting PipeWire\u{2026}".to_string(), t.muted));
            Vec::new()
        }
        SetupStep::Done { message } => {
            body.push(styled(message.clone(), t.text));
            vec![
                Foot::Text("  ["),
                Foot::Key("q", KeyCode::Char('q')),
                Foot::Text("] close"),
            ]
        }
    };
    (body, footer)
}

/// The "switch codec" confirm-and-apply overlay.
///
/// Built like [`setup_overlay`]: the flow is cloned so the frame is free to
/// borrow `app` mutably, one box around a per-step body, and the footer keys are
/// real hit boxes so a click runs the same action the key does.
fn codec_switch_overlay(f: &mut Frame, area: Rect, app: &mut App) {
    let Some(switch) = app.codec_switch() else {
        return;
    };
    let step = switch.step.clone();
    let target = switch.target.clone();
    let t = app.theme();
    app.hits.clear();

    let (body, footer) = codec_switch_step_view(&step, &target, &t);

    let width = overlay_width(area, OVERLAY_MEDIUM);
    let body_h = u16::try_from(body.len()).unwrap_or(u16::MAX);
    let height = body_h.saturating_add(3).min(area.height);
    let rect = centred(area, width, height);

    f.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .style(t.surface())
        .border_style(Style::default().fg(t.accent))
        .title(" Switch codec ");
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    if inner.height == 0 {
        return;
    }
    let text_area = indented(Rect {
        height: inner.height.saturating_sub(1),
        ..inner
    });
    f.render_widget(Paragraph::new(body), text_area);
    overlay_footer(
        f,
        app,
        Rect {
            y: inner.y + inner.height.saturating_sub(1),
            height: 1,
            ..inner
        },
        &footer,
    );
}

/// The body and footer of the "switch codec" overlay for one step. Split out so
/// the overlay is just the box around it, like [`setup_step_view`].
fn codec_switch_step_view(
    step: &CodecStep,
    target: &str,
    t: &Theme,
) -> (Vec<Line<'static>>, Vec<Foot>) {
    let styled = |s: String, c| Line::from(Span::styled(s, Style::default().fg(c)));
    let mut body: Vec<Line<'static>> = Vec::new();
    let footer = match step {
        CodecStep::Confirm => {
            body.push(styled(
                format!("Switch the Bluetooth codec to {}?", codec_label(target)),
                t.text,
            ));
            body.push(Line::default());
            body.push(styled(
                "This briefly re-negotiates the link (about a second of silence).".to_string(),
                t.muted,
            ));
            vec![
                Foot::Text("  ["),
                Foot::Key("y", KeyCode::Char('y')),
                Foot::Text("] switch   ["),
                Foot::Key("n", KeyCode::Char('n')),
                Foot::Text("] cancel"),
            ]
        }
        CodecStep::Switching => {
            body.push(styled("Switching\u{2026}".to_string(), t.muted));
            Vec::new()
        }
        CodecStep::Done { message } => {
            body.push(styled(message.clone(), t.text));
            vec![
                Foot::Text("  ["),
                Foot::Key("q", KeyCode::Char('q')),
                Foot::Text("] close"),
            ]
        }
    };
    (body, footer)
}

/// The "set up audio" confirm-and-apply overlay.
///
/// One box for the whole flow: the preview to approve, then what the write and
/// the restart came to. Modal like the other overlays, and its footer keys are
/// live [`overlay_footer`] buttons, so [y]/[n]/[r] click as well as press - the
/// parity every action in priel keeps.
fn setup_overlay(f: &mut Frame, area: Rect, app: &mut App) {
    let Some(setup) = app.setup() else {
        return;
    };
    // Cloned so the frame below is free to borrow `app` mutably; the preview is
    // settled, so a copy cannot go stale under it.
    let step = setup.step.clone();
    let what = setup.what.clone();
    let t = app.theme();
    app.hits.clear();

    let (body, footer) = setup_step_view(&step, &what, &t);

    let width = overlay_width(area, OVERLAY_MEDIUM);
    let body_h = u16::try_from(body.len()).unwrap_or(u16::MAX);
    // Two for the border, one for the footer.
    let height = body_h.saturating_add(3).min(area.height);
    let rect = centred(area, width, height);

    f.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .style(t.surface())
        .border_style(Style::default().fg(t.accent))
        .title(" Set up audio ");
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    if inner.height == 0 {
        return;
    }
    let text_area = indented(Rect {
        height: inner.height.saturating_sub(1),
        ..inner
    });
    f.render_widget(Paragraph::new(body), text_area);
    overlay_footer(
        f,
        app,
        Rect {
            y: inner.y + inner.height.saturating_sub(1),
            height: 1,
            ..inner
        },
        &footer,
    );
}

/// How much of the overlay the identifier column may take.
///
/// Device identifiers run to sixty characters and the description is what makes
/// one recognisable, so neither may crowd the other out entirely.
const DEVICE_NAME_SHARE: u16 = 2;

/// The output device picker.
///
/// Modal like the log overlay and scrolled with the same keys. Two things it
/// must always say: which device is in use, and that a choice made here is kept
/// for the next start - with the flags that override it for one run, because a
/// setting that is remembered has to be answerable from the command line in
/// both directions.
fn device_overlay(f: &mut Frame, area: Rect, app: &mut App) {
    let t = app.theme();
    // Modal, like the log. The rows are hit-tested by rect rather than by hit
    // box, so what this clears is only what the frame behind registered.
    app.hits.clear();
    let width = overlay_width(area, OVERLAY_WIDE);
    let height = area.height.saturating_sub(2);
    let rect = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };

    f.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .style(t.surface())
        .border_style(Style::default().fg(t.accent))
        .title(" Output device ");
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    // Rebuilt every frame, exactly as the header's hit boxes are - and cleared
    // before the early return below, so a terminal too short to draw the
    // toggle does not leave the last frame's hit box behind to be clicked.
    app.device_rows.clear();
    app.device_exclusive_rect = Rect::default();
    if inner.height <= 2 {
        return;
    }

    // Two rows go to the footer: what choosing does, and how to leave. An
    // overlay that says neither is a trap.
    let body = Rect {
        height: inner.height.saturating_sub(2),
        ..inner
    };
    match app.device_notice() {
        // Indented to where a device row's own two-cell mark starts, and to
        // where the footer starts, rather than against the border.
        Some(notice) => f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                notice,
                Style::default().fg(t.faint),
            ))),
            indented(body),
        ),
        None => device_rows(f, app, body),
    }

    exclusive_toggle(
        f,
        app,
        Rect {
            y: inner.y + inner.height.saturating_sub(2),
            height: 1,
            ..inner
        },
    );
    overlay_footer(
        f,
        app,
        Rect {
            y: inner.y + inner.height.saturating_sub(1),
            height: 1,
            ..inner
        },
        &[
            Foot::Text("  "),
            Foot::Key("j", KeyCode::Char('j')),
            Foot::Text(" "),
            Foot::Key("k", KeyCode::Char('k')),
            Foot::Text(" move \u{b7} "),
            Foot::Key("g", KeyCode::Char('g')),
            Foot::Text(" "),
            Foot::Key("G", KeyCode::Char('G')),
            Foot::Text(" ends \u{b7} "),
            Foot::Key("Enter", KeyCode::Enter),
            Foot::Text(" choose \u{b7} "),
            Foot::Key("x", KeyCode::Char('x')),
            Foot::Text(" exclusive \u{b7} click \u{b7} "),
            Foot::Key("d", KeyCode::Char('d')),
            Foot::Text(", "),
            Foot::Key("Esc", KeyCode::Esc),
            Foot::Text(" or "),
            Foot::Key("q", KeyCode::Char('q')),
            Foot::Text(" to close"),
        ],
    );
}

/// The exclusivity toggle, and what choosing anything here is worth.
///
/// Laid out and hit-boxed in the same left-to-right walk the header controls
/// are, and measured with `Span::width` for the same reason: a hit box that
/// drifted from what was painted would take the device on a click meant for
/// something else. Exclusivity is *not* implied by picking a row, so it is its
/// own control rather than a spelling of one of them.
fn exclusive_toggle(f: &mut Frame, app: &mut App, row: Rect) {
    let t = app.theme();
    let on = app.exclusive();
    let mut bar = ControlBar::new(row);
    bar.label("  ", Style::default());
    let control = bar.push(Span::styled(
        if on {
            " x exclusive: on  ".to_string()
        } else {
            " x exclusive: off ".to_string()
        },
        t.toggle(on),
    ));
    bar.label(
        "  kept for next time — --device and --shared override it for one run",
        Style::default().fg(t.faint),
    );
    // Do not offer a control the row was too narrow to draw.
    app.device_exclusive_rect = if control.x < row.x.saturating_add(row.width) {
        control
    } else {
        Rect::default()
    };
    f.render_widget(Paragraph::new(Line::from(bar.spans)), row);
}

/// The device rows themselves, windowed onto the selection.
///
/// Each row's hit box is registered in the same walk that draws it, so a click
/// cannot land on a device other than the one under the pointer.
fn device_rows(f: &mut Frame, app: &mut App, body: Rect) {
    let t = app.theme();
    let devices = app.devices().len();
    let h = body.height as usize;
    let selected = app.device_selected();
    if selected < app.device_offset {
        app.device_offset = selected;
    } else if selected >= app.device_offset + h {
        app.device_offset = selected + 1 - h;
    }
    if app.device_offset >= devices {
        app.device_offset = 0;
    }

    let name_width = usize::from(body.width / DEVICE_NAME_SHARE);
    let in_use = app.status.audio_device.clone();
    let mut rows = Vec::new();
    for (i, index) in (app.device_offset..(app.device_offset + h).min(devices)).enumerate() {
        let d = &app.devices()[index];
        let here = d.name == in_use;
        let mark = if here { "* " } else { "  " };
        let text = format!(
            "{mark}{:name_width$}  {}",
            trunc(&d.name, name_width),
            d.description
        );
        let style = if index == selected {
            t.selection()
        } else if here {
            Style::default().fg(t.active)
        } else {
            Style::default()
        };
        let rect = Rect {
            x: body.x,
            y: body.y + u16::try_from(i).unwrap_or(u16::MAX),
            width: body.width,
            height: 1,
        };
        f.render_widget(Paragraph::new(text).style(style), rect);
        rows.push((rect, index));
    }
    app.device_rows = rows;
}

/// How wide the name column is, in cells.
///
/// `gruvbox-light` is the longest name on offer and the descriptions read as a
/// column only if they all start in the same place.
const THEME_NAME_FIELD: usize = 15;

/// The colour theme picker.
///
/// Modal like the output picker and scrolled with the same keys. Two things it
/// must always say, for the same reason that one does: which palette is in use,
/// and that a choice made here is kept for the next start, with `--theme` as the
/// way to override it for one run.
///
/// **Each row previews the palette it offers rather than the one in force.**
/// The three fidelity grades are the reason a palette is a decision and not a
/// preference, so every row carries `✓ ≈ ⚠` in that theme's own three colours,
/// on that theme's own background. Painting them in the current theme would
/// draw one identical row per palette and answer none of the question the
/// picker is for.
fn theme_overlay(f: &mut Frame, area: Rect, app: &mut App) {
    let t = app.theme();
    // Modal, like the picker it is modelled on.
    app.hits.clear();
    let current = app.theme_name();
    let selected = app.theme_selected();
    let width = overlay_width(area, OVERLAY_MEDIUM);
    // Two for the border, two for the footer. Sized to the content, as the
    // graph overlay is: a full-height box around a handful of rows reads as a failure
    // to load.
    let wanted = u16::try_from(theme::OFFERED.len().saturating_add(4)).unwrap_or(u16::MAX);
    let height = wanted.min(area.height);
    let rect = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };

    f.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .style(t.surface())
        .border_style(Style::default().fg(t.accent))
        .title(" Colour theme ");
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    // Rebuilt every frame, exactly as the device picker's are - and cleared
    // before the early return below, so a terminal too short to draw a row does
    // not leave the last frame's hit box behind to be clicked.
    app.theme_rows.clear();
    if inner.height <= 2 {
        return;
    }

    let body = Rect {
        height: inner.height.saturating_sub(2),
        ..inner
    };
    theme_rows(f, app, body, current, selected);

    let footer = Style::default().fg(t.faint);
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "  kept for next time — --theme overrides it for one run",
            footer,
        ))),
        Rect {
            y: inner.y + inner.height.saturating_sub(2),
            height: 1,
            ..inner
        },
    );
    overlay_footer(
        f,
        app,
        Rect {
            y: inner.y + inner.height.saturating_sub(1),
            height: 1,
            ..inner
        },
        &[
            Foot::Text("  "),
            Foot::Key("j", KeyCode::Char('j')),
            Foot::Text(" "),
            Foot::Key("k", KeyCode::Char('k')),
            Foot::Text(" move \u{b7} "),
            Foot::Key("g", KeyCode::Char('g')),
            Foot::Text(" "),
            Foot::Key("G", KeyCode::Char('G')),
            Foot::Text(" ends \u{b7} "),
            Foot::Key("Enter", KeyCode::Enter),
            Foot::Text(" choose \u{b7} click \u{b7} "),
            Foot::Key("t", KeyCode::Char('t')),
            Foot::Text(", "),
            Foot::Key("Esc", KeyCode::Esc),
            Foot::Text(" or "),
            Foot::Key("q", KeyCode::Char('q')),
            Foot::Text(" to close"),
        ],
    );
}

/// The theme rows, each registering its hit box in the walk that draws it.
///
/// No windowing: the list is the built-in palettes and cannot grow past what a
/// usable
/// terminal shows, so a row that does not fit is simply not drawn - and not
/// registered either, since a control that was never painted must not answer to
/// a click.
fn theme_rows(f: &mut Frame, app: &mut App, body: Rect, current: ThemeName, selected: usize) {
    let t = app.theme();
    let mut rows = Vec::with_capacity(theme::OFFERED.len());
    for (i, name) in theme::OFFERED.iter().enumerate() {
        let Ok(offset) = u16::try_from(i) else { break };
        if offset >= body.height {
            break;
        }
        let line = Rect {
            y: body.y.saturating_add(offset),
            height: 1,
            ..body
        };
        let mut bar = ControlBar::new(line);
        let here = *name == current;
        let label = format!(
            "{}{:THEME_NAME_FIELD$}",
            if here { "* " } else { "  " },
            theme::label(*name)
        );
        bar.label(
            label,
            if i == selected {
                t.selection()
            } else if here {
                Style::default().fg(t.active)
            } else {
                Style::default()
            },
        );
        theme_swatch(&mut bar, *name);
        bar.label(
            format!("  {}", theme::note(*name)),
            Style::default().fg(t.faint),
        );
        f.render_widget(Paragraph::new(Line::from(bar.spans)), line);
        rows.push((line, *name));
    }
    app.theme_rows = rows;
}

/// The three grades as the palette on this row would paint them.
///
/// The glyphs are the ones the badge itself uses, so what is previewed here is
/// literally what will be on the bottom row - including the fact that each mark
/// says what it means with no colour at all.
fn theme_swatch(bar: &mut ControlBar, name: ThemeName) {
    let p = Theme::of(name);
    let marks = [
        ("✓", p.verdict_clean),
        ("≈", p.verdict_near),
        ("⚠", p.verdict_altered),
    ];
    for (glyph, colour) in marks {
        bar.label(" ", Style::default());
        bar.label(glyph, Style::default().fg(colour).bg(p.background));
    }
}

/// One log line, coloured by how much it wants to be noticed.
fn log_line<'a>(raw: &'a str, t: &Theme) -> Line<'a> {
    let text = raw.trim_end_matches('\n');
    let colour = if text.contains(" ERROR ") {
        t.error
    } else if text.contains(" WARN ") {
        t.notice
    } else {
        t.muted
    };
    Line::from(Span::styled(text, Style::default().fg(colour)))
}

/// The full reference, and the mouse's way to everything in it.
///
/// Modal, and the hit boxes it publishes replace the ones the header and the
/// bottom row registered for this frame - so a click cannot reach a control
/// underneath it, and every key it prints can be clicked instead of pressed.
fn help_overlay(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme();
    let left = help_height(HELP_LEFT);
    let right = help_height(HELP_RIGHT);
    let width = overlay_width(area, OVERLAY_MEDIUM);
    // Two columns need a 14-cell key field plus a description, twice over.
    // Below that, stacking beats clipping every description in half.
    let stacked = width.saturating_sub(2) < 76;
    let rows = if stacked {
        u16::try_from(left + right + 1).unwrap_or(u16::MAX)
    } else {
        u16::try_from(left.max(right)).unwrap_or(u16::MAX)
    };

    // Fit the terminal rather than assume it: a short window clips the overlay
    // otherwise, and the one thing it must always show is how to close it.
    let height = rows.saturating_add(4).min(area.height);
    let rect = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };

    f.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .style(t.surface())
        .border_style(Style::default().fg(t.accent))
        // The version rides in the title because the bottom row can drop it on a
        // narrow terminal, and a title is the one place on screen nothing else
        // is competing for width.
        .title(format!(" Keyboard and mouse \u{b7} {VERSION_TAG} "));
    let inner = block.inner(rect);
    f.render_widget(block, rect);

    // The overlay owns the frame's hit boxes while it is up: the header and the
    // bottom row registered theirs before this ran, and a click reaching one of
    // them through a modal overlay is exactly the bug modality prevents.
    app.hits.clear();
    let body = Rect {
        height: inner.height.saturating_sub(1),
        ..inner
    };
    // Clamped here because only the renderer knows how tall the box came out.
    // `G` sets the scroll to its maximum and lets this decide what that is,
    // which is the same trick `device_offset` uses.
    let shown = usize::from(body.height);
    let content = if stacked {
        left + right + 1
    } else {
        left.max(right)
    };
    let furthest = content.saturating_sub(shown);
    app.help_scroll = app.help_scroll.min(furthest);
    let skip = app.help_scroll;

    let cols =
        Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).split(body);
    let mut found = Vec::new();
    help_column(f, cols[0], HELP_LEFT, &mut found, &t, skip);
    help_column(f, cols[1], HELP_RIGHT, &mut found, &t, skip);
    app.hits = found;

    if inner.height > 0 {
        // The way out is always shown, and so is the way down when there is
        // more below: a reference that silently ended would be a reference that
        // silently lost bindings.
        // The scrolling keys are only printed where there is something below
        // to scroll to, so they are only clickable there either - a live key
        // that did nothing would be worse than the dim text it replaced.
        let scrolling = [
            Foot::Text("  "),
            Foot::Key("j", KeyCode::Char('j')),
            Foot::Text(" "),
            Foot::Key("k", KeyCode::Char('k')),
            Foot::Text(" scroll \u{b7} "),
            Foot::Key("g", KeyCode::Char('g')),
            Foot::Text(" "),
            Foot::Key("G", KeyCode::Char('G')),
            Foot::Text(" ends \u{b7} "),
        ];
        let closing = [
            Foot::Key("?", KeyCode::Char('?')),
            Foot::Text(", "),
            Foot::Key("Esc", KeyCode::Esc),
            Foot::Text(" or "),
            Foot::Key("q", KeyCode::Char('q')),
            Foot::Text(" to close"),
        ];
        let mut parts: Vec<Foot> = Vec::new();
        if furthest > 0 {
            parts.extend(scrolling);
        } else {
            parts.push(Foot::Text("  "));
        }
        parts.extend(closing);
        overlay_footer(
            f,
            app,
            Rect {
                y: inner.y + inner.height.saturating_sub(1),
                height: 1,
                ..inner
            },
            &parts,
        );
    }
}

/// The favorite state of a track, as one glyph.
///
/// Filled means priel has been told the track is in the user's favorites;
/// hollow covers both "it is not" and "priel has not been told", which is the
/// only pair of answers there is - see `App::favorite_ids` for why nothing on
/// the wire offers a third. Suit glyphs rather than the emoji hearts: an emoji
/// font paints those two cells wide while unicode-width calls them one, and
/// every hit box after one would sit a cell off what was painted.
fn heart(favorite: bool) -> &'static str {
    if favorite { "\u{2665}" } else { "\u{2661}" }
}

fn heart_style(favorite: bool, t: &Theme) -> Style {
    if favorite {
        Style::default().fg(t.favorite)
    } else {
        Style::default().fg(t.faint)
    }
}

/// The tab strip is a strip: every tab carries a backing, and the one you are
/// on is lifted out of the others rather than being the only one with a colour
/// behind it.
///
/// `nav-state-active` says where you are must be visually highlighted, and it
/// was - but only the active tab had a background, so the other three were four
/// words in a faint grey with the surface showing through, and the strip did
/// not read as a strip at all. Sitting them on the stripe is what makes the
/// difference between the two states a background rather than a text colour,
/// and it costs no new role: it is the same whisper the list alternates with.
///
/// `terminal` has no stripe, so under it the tabs look exactly as they always
/// did. That is the same deferral the rest of that palette makes.
fn tab_style(active: bool, t: &Theme) -> Style {
    if active {
        t.selection().add_modifier(Modifier::BOLD)
    } else {
        t.stripe(true).fg(t.faint)
    }
}

// A transport control is a glyph on a raised background (`Theme::control`)
// rather than bracketed text: brackets read as punctuation to scan past, a
// filled block reads as something to click.
//
// The glyphs are deliberately the *white* triangles (U+25C1/U+25B7) and not the
// media-player codepoints (U+23EE..U+23EF). The latter have emoji presentation,
// so a terminal with an emoji font paints them two cells wide while
// unicode-width calls them one - and every control to their right would then sit
// one cell away from its own hit box.
/// Tabs on the left, transport controls next to them, then status. Controls live
/// up here because this is the row the eye already tracks; the bottom row stays
/// the keyboard reference.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "display-only: volume percent is non-negative and rendered whole"
)]
fn header(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme();
    let in_playlists = matches!(app.view, View::Playlists | View::PlaylistTracks);
    let in_mixes = matches!(app.view, View::Mixes | View::MixTracks);
    let tabs = [
        ("1 Favorites", View::Favorites, app.view == View::Favorites),
        ("2 Playlists", View::Playlists, in_playlists),
        ("3 Search", View::Search, app.view == View::Search),
        ("4 Mixes", View::Mixes, in_mixes),
    ];
    // Read what the bar needs up front: it borrows `app` mutably to record hits.
    let playing = app.status.playing;
    let shuffle = app.shuffle;
    let volume = app.status.volume as u32;
    let repeat = app.repeat;
    // Not `continue_radio`: a control lit up for something a repeating queue
    // will never reach is a control telling the listener a lie.
    let carrying_on = app.radio_follows();
    let queue_column = app.queue_shown;
    let cover = app.cover_on();
    let spectrum = app.spectrum_on;
    // Only where the cover can appear, so the control is not offered where it
    // would do nothing. The same reason the queue toggle is width-gated - and
    // the height is the *frame's*, because this bar's own rect is one row tall.
    let cover_possible = f.area().height >= COVER_MIN_HEIGHT;
    let queue = app.queue_indicator();
    let from_radio = app.playing_from_radio();
    let filtering = app.mode == Mode::Filter;
    let filter = app.filter.clone();
    let notice = app.notice.clone();
    let dim = Style::default().fg(t.faint);

    let mut bar = ControlBar::new(area);
    for (label, view, active) in tabs {
        bar.button(format!(" {label} "), Hit::View(view), tab_style(active, &t));
    }

    bar.label(" ", Style::default());
    // Next to the tabs because it acts on the list, not on the playback: it
    // fetches whichever list is on screen again, from its first page.
    bar.button(" ↻ ", Hit::Reload, t.control());

    bar.label("  ", Style::default());
    bar.button(" |◁ ", Hit::Prev, t.control());
    // A control shows the action it performs, not the state it is in.
    bar.button(
        if playing { " ‖ " } else { " ▷ " },
        Hit::PlayPause,
        t.control(),
    );
    bar.button(" ▷| ", Hit::Next, t.control());
    bar.label(" ", Style::default());
    bar.button(" ⇄ ", Hit::Shuffle, t.toggle(shuffle));
    // The three are answers to "and then?" and sit in the order they are
    // consulted: the shuffle picks, the repeat says whether there is an end, and
    // the radio answers only where there is one. The backing says on or off and
    // the mark says which kind of on - three states have no colour-free
    // shorthand, so [`Repeat::glyph`] carries it.
    bar.button(repeat.glyph(), Hit::Repeat, t.toggle(repeat != Repeat::Off));
    // Beside the shuffle because both answer "and then?", and drawn the same
    // way so the pair reads as a pair. A lemniscate rather than any of the
    // broadcast or repeat codepoints: those are emoji, and an emoji font paints
    // them two cells wide while unicode-width calls them one.
    bar.button(" ∞ ", Hit::Continue, t.toggle(carrying_on));
    bar.label(" ", Style::default());
    bar.button(" - ", Hit::VolDown, t.control());
    // Unity gain is the desirable state, so say so rather than leaving the
    // listener to infer it from a number.
    // Graded, not decorated: unity is a level nothing was multiplied by and
    // anything else is a level that changed, which is the same finding the
    // verdict badge reports, so it wears the same two roles.
    let (vol_text, vol_style) = if volume == 100 {
        (" 100% ".to_string(), Style::default().fg(t.verdict_clean))
    } else {
        (
            format!(" {volume}% "),
            Style::default()
                .fg(t.verdict_near)
                .add_modifier(Modifier::BOLD),
        )
    };
    bar.button(vol_text, Hit::VolUnity, vol_style);
    bar.button(" + ", Hit::VolUp, t.control());
    bar.label(" ", Style::default());
    // Last in the output cluster, because that is what it belongs to: it opens
    // the picker that decides where these samples go. A bullseye rather than a
    // speaker: every speaker codepoint is emoji, and an emoji font would paint
    // it two cells wide while unicode-width calls it one, moving every hit box
    // after it one cell off what was painted.
    bar.button(" ◎ ", Hit::Devices, t.control());
    // Beside the output control because both are session settings rather than
    // playback. A half-filled circle rather than any of the palette or paint
    // codepoints: those all have emoji presentation, and an emoji font paints
    // them two cells wide while unicode-width calls them one.
    bar.button(" ◐ ", Hit::Themes, t.control());
    // Last of that cluster, because it is the third thing about the screen
    // rather than about the playback. Drawn only where there is a column to
    // act on: below the breakpoint it would be a control that did nothing
    // where it was clicked, which is the rule `x` follows in the picker.
    //
    // A ruled square rather than any of the list or panel codepoints, which
    // are emoji: an emoji font paints those two cells wide while unicode-width
    // calls them one, and every hit box after it would move.
    if area.width >= WIDE_COLS {
        bar.button(" ▤ ", Hit::QueueColumn, t.toggle(queue_column));
    }
    // The cover toggle, on a tall enough terminal. A framed-picture glyph, and
    // one that is not emoji: an emoji font would paint it two cells wide while
    // unicode-width calls it one, moving every hit box after it.
    if cover_possible {
        bar.button(" ▣ ", Hit::CoverArt, t.toggle(cover));
        // The spectrum shares the box and so the breakpoint.
        bar.button(" ▥ ", Hit::Spectrum, t.toggle(spectrum));
    }
    bar.label("  ", Style::default());

    if let Some(q) = queue {
        // The same slot and the same numbers, and the word changes to name what
        // is playing. A listener who has stopped watching the clock cannot
        // otherwise tell music they chose from music the service suggested, and
        // saying so once as a notice is saying so only to whoever was looking.
        let (word, colour) = if from_radio {
            ("radio", t.notice)
        } else {
            ("queue", t.queue)
        };
        bar.label(format!("{word} {q}  "), Style::default().fg(colour));
    }
    if filtering {
        bar.label(format!("/{filter}"), Style::default().fg(t.notice));
    } else if let Some(n) = notice {
        bar.label(n, dim);
    }
    app.hits.extend(bar.hits);
    f.render_widget(Paragraph::new(Line::from(bar.spans)), area);
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "row index is bounded by the rect height, itself a u16"
)]
fn list(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme();
    let vis = app.visible();
    let button = edit_button_cells(app, vis.len(), area.width);
    let title = list_title(app, vis.len(), usize::from(area.width - button));
    let title_cells = u16::try_from(cells(&title)).unwrap_or(u16::MAX);
    // Below the breakpoint there is one region, so there is nothing to be
    // focused *away* from and the box wears exactly what it always has.
    let focused = !two_regions(app) || app.focus() == Focus::List;
    let (ring, edge) = focus_ring(app, focused, &t);
    let block = Block::default()
        .borders(Borders::ALL)
        .style(t.surface())
        .border_style(ring)
        .border_type(edge)
        .title(title);
    let inner = block.inner(area);
    f.render_widget(block, area);
    if button > 0 {
        // Straight after the query it edits, on the border the title is on.
        let mut bar = ControlBar::new(Rect {
            x: area.x.saturating_add(1).saturating_add(title_cells),
            y: area.y,
            width: button,
            height: 1,
        });
        bar.button(EDIT_SEARCH, Hit::EditSearch, t.control());
        let place = Rect {
            x: bar.hits.first().map_or(area.x, |(r, _)| r.x),
            y: area.y,
            width: button,
            height: 1,
        };
        app.hits.extend(bar.hits);
        f.render_widget(Paragraph::new(Line::from(bar.spans)), place);
    }
    // The full-pane half of the cover cycle stands in for the rows, gated with
    // the ▣ control on COVER_MIN_HEIGHT so the mouse always has a way back out of
    // a pane it can no longer click a row in. The list keeps its selection
    // underneath; `list_inner` is cleared so a click there lands on nothing.
    if app.cover_full_pane() && f.area().height >= COVER_MIN_HEIGHT {
        app.list_inner = Rect::default();
        full_pane_cover(f, app, inner);
        return;
    }
    let inner = track_header(f, app, inner);
    app.list_inner = inner;

    let h = inner.height as usize;
    if h == 0 {
        return;
    }

    if app.selected < app.list_offset {
        app.list_offset = app.selected;
    } else if app.selected >= app.list_offset + h {
        app.list_offset = app.selected + 1 - h;
    }
    if app.list_offset >= vis.len() {
        app.list_offset = 0;
    }

    for (i, vi) in (app.list_offset..(app.list_offset + h).min(vis.len())).enumerate() {
        let y = inner.y + i as u16;
        let selected = vi == app.selected;
        let (text, is_now) = row_text(app, &vis, vi, inner.width as usize);
        // Striped by where the track sits in the list, never by where the row
        // landed on screen: keyed to the screen row, a one-line scroll repaints
        // every backing at once and the list reads as flickering rather than as
        // moving.
        //
        // The three states are a precedence, not a blend. The cursor wins
        // outright, because a selection tinted by the stripe under it is a
        // fourth backing nobody chose. The row in the speakers says so with a
        // foreground and a `♪` rather than with a backing of its own, so it
        // keeps whichever stripe its place in the list gives it.
        let base = t.stripe(vi % 2 == 1);
        let style = if selected {
            t.cursor(focused)
        } else if is_now {
            base.fg(t.active)
        } else {
            base
        };
        f.render_widget(
            Paragraph::new(text).style(style),
            Rect {
                x: inner.x,
                y,
                width: inner.width,
                height: 1,
            },
        );
        // The heart on the row is a control, not just text: a click on it keeps
        // or drops that track, the way the heart on a queue row does, while a
        // click anywhere else on the row still selects it. Registered over the
        // glyph `row_text` drew - so only where one was drawn, since the playlist
        // and mix lists carry none - and checked before the row's own click box,
        // which is what lets the two clicks a cell apart mean different things.
        if !matches!(app.view, View::Playlists | View::Mixes) && LIST_HEART_COL < inner.width {
            app.hits.push((
                Rect {
                    x: inner.x + LIST_HEART_COL,
                    y,
                    width: 1,
                    height: 1,
                },
                Hit::FavoriteListRow(vi),
            ));
        }
    }
}

/// Fill the list pane with the now-playing cover instead of the rows, or a
/// muted placeholder when there is nothing to show.
///
/// The full-pane half of [`crate::app::CoverMode`]. The cover is the largest
/// centred square the pane holds: a cell is one pixel wide and two tall, so a
/// square wants `cols == 2*rows` (see [`crate::art`]), which caps the rows at
/// half the width. The now-playing box keeps its own thumbnail; this is the same
/// art at pane size, not a move of it.
///
/// Art still on its way holds the square with a muted block rather than a message
/// a decode would replace a frame later, mirroring [`cover_column`]. Nothing
/// playing, or a track with no art at all, gets a centred word so the pane reads
/// as chosen rather than as broken.
fn full_pane_cover(f: &mut Frame, app: &mut App, inner: Rect) {
    let t = app.theme();
    let rows = inner.height.min(inner.width / 2);
    if rows > 0 {
        let cols = rows.saturating_mul(2);
        let square = Rect {
            x: inner.x + inner.width.saturating_sub(cols) / 2,
            y: inner.y + inner.height.saturating_sub(rows) / 2,
            width: cols,
            height: rows,
        };
        if app.cover_is_a_picture() {
            app.cover_rect = square;
            return;
        }
        match app.cover_for_now_playing() {
            Some(image) => {
                f.render_widget(Paragraph::new(crate::art::draw(image, rows, cols)), square);
                return;
            }
            // Held while the art decodes, like the box thumbnail, so the pane
            // does not flash a message a frame before the picture lands.
            None if app.now_playing_has_cover() => {
                f.render_widget(Block::default().style(Style::default().bg(t.muted)), square);
                return;
            }
            None => {}
        }
    }
    let msg = if app.now_playing.is_none() {
        "Nothing playing"
    } else {
        "No cover art"
    };
    let line = Rect {
        y: inner.y + inner.height / 2,
        height: 1,
        ..inner
    };
    f.render_widget(
        Paragraph::new(msg)
            .alignment(Alignment::Center)
            .style(Style::default().fg(t.faint)),
        line,
    );
}

/// The line the list box wears: which list this is, and how much of it is here.
///
/// It used to carry per-view key hints as well, and they were about eighty-five
/// cells in a seventy-eight cell box, so an eighty-column terminal - the
/// commonest width there is - deleted a binding mid-word. That is the same
/// silent clip `push_hints` was hardened against. They were also five different
/// grammars for what the bottom row and the `?` reference already say, and since
/// the reference became a complete clickable menu, nothing became unreachable
/// when they went.
///
/// What is left is the one thing only this line can say: where you are, the
/// trail if you are a level down, and the figure the row below cannot repeat.
/// `width` is the whole box, so the name is cut to fit rather than the count
/// being clipped off the end of it.
fn list_title(app: &App, count: usize, width: usize) -> String {
    let (place, typing) = title_place(app);
    let tail = title_count(app, count);
    // The two corners the border draws, then one space either side of the text.
    let inside = width.saturating_sub(2);
    let room = inside.saturating_sub(2 + cells(&tail));
    if room == 0 {
        // No room for both. The count is the half that would be clipped, so on
        // a box this narrow the name goes and the line stays inside its border.
        return trunc(&place, inside);
    }
    // A query is cut from the front: the caret and the letters just typed are
    // what a cut from the back would take, and they are the whole point of it.
    let place = if typing {
        trunc_start(&place, room)
    } else {
        trunc(&place, room)
    };
    format!(" {place}{tail} ")
}

/// The control that puts the cursor back in the search box.
///
/// A word beside the glyph, because the glyph alone is what a listener hunting
/// for the way back in would have to already know. The pencil that is *not*
/// emoji: its neighbour U+270F has emoji presentation, and an emoji font paints
/// that two cells wide while unicode-width calls it one.
const EDIT_SEARCH: &str = " ✎ edit ";

/// The fewest cells of the query worth keeping on screen beside the button.
const QUERY_MIN: usize = 16;

/// How many cells of the list's title line the edit button takes, or none.
///
/// Only on the search view, and not while the box is already being typed in. It
/// gives way before the query and the count do: they are what the line is for,
/// and `i` and the reference reach the same action at any width.
fn edit_button_cells(app: &App, count: usize, width: u16) -> u16 {
    if app.view != View::Search || app.mode == Mode::Search {
        return 0;
    }
    let button = cells(EDIT_SEARCH);
    // The two corners, and the space either side of the title's words.
    let needed = 4 + QUERY_MIN + cells(&title_count(app, count)) + button;
    if usize::from(width) < needed {
        return 0;
    }
    u16::try_from(button).unwrap_or(0)
}

/// Explain the control the pointer is resting on, on the row beneath it.
///
/// Drawn over whatever is there and gone as soon as the pointer moves off, so
/// it registers no hit box: there is nothing in it to click.
fn tooltip(f: &mut Frame, app: &App) {
    let Some((over, words)) = app.tooltip() else {
        return;
    };
    let screen = f.area();
    let text = format!(" {words} ");
    let width = u16::try_from(cells(&text)).unwrap_or(u16::MAX);
    let y = over.y.saturating_add(1);
    if width > screen.width || y >= screen.height {
        return;
    }
    let mut place = Rect {
        x: over.x.min(screen.width - width),
        y,
        width,
        height: 1,
    };
    // A picture is drawn over the text in its cells, so a tip that would land
    // under one goes above its control instead.
    if place.intersects(app.cover_rect) {
        place.y = over.y.saturating_sub(1);
    }
    f.render_widget(Clear, place);
    f.render_widget(Paragraph::new(text).style(app.theme().control()), place);
}

/// Where you are, and whether the user is typing into it.
fn title_place(app: &App) -> (String, bool) {
    match app.view {
        View::Favorites => ("Favorites".to_string(), false),
        View::Playlists => ("Playlists".to_string(), false),
        View::PlaylistTracks => {
            let name = app.open_playlist.as_ref().map_or("", |(_, t)| t.as_str());
            (format!("Playlists › {name}"), false)
        }
        View::Mixes => ("Mixes".to_string(), false),
        View::MixTracks => {
            let name = app.open_mix.as_ref().map_or("", |(_, t)| t.as_str());
            (format!("Mixes › {name}"), false)
        }
        View::Search if app.mode == Mode::Search => {
            (format!("Search › {}▏", app.search_query), true)
        }
        View::Search if app.search_query.is_empty() => ("Search".to_string(), false),
        View::Search => (format!("Search › {}", app.search_query), false),
    }
}

/// How much of the list is here, how much of it there is, and which is which.
///
/// This line has been wrong in both directions. It first printed the total only
/// while rows were still missing, so completeness was carried by the *absence*
/// of the second number - which says something only to a reader who already
/// knows the convention. Keeping the total fixed that and not the rest: `42 of
/// 417` still leaves the reader to work out that the first figure is what has
/// arrived and the second is how long the listing is. Naming the relationship
/// costs a few cells and removes the inference, and it costs the nouns that
/// used to close the line - `42 loaded of 417 tracks` spends width saying what
/// the tab and every row below already say.
///
/// Completeness is the two figures being *equal*, never the total being absent:
/// `rows_available` answers `None` only when the service has never said how
/// long the listing is, and a listing of unknown length can claim neither form.
fn title_count(app: &App, count: usize) -> String {
    if app.view == View::Search && (app.mode == Mode::Search || app.search_query.is_empty()) {
        return String::new();
    }
    match app.rows_available() {
        Some(total) if usize::try_from(total).is_ok_and(|rows| rows == count) => {
            format!(" — all {total} loaded")
        }
        Some(total) => format!(" — {count} loaded of {total}"),
        None => format!(" — {count} loaded"),
    }
}

/// Which columns a track row can afford at `width` cells, and how wide each is.
///
/// Zero means the column is not drawn at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TrackColumns {
    title: usize,
    artist: usize,
    album: usize,
    quality: usize,
}

/// The two cells that separate one column from the next.
const GAP: usize = 2;
/// The now-playing mark plus the favourite heart plus a space.
const LEAD: usize = 4;
/// `LOSSLESS`, the longest tier `short_quality` produces.
const QUALITY_CELLS: usize = 8;
/// `999:59`, longer than any track the service carries.
const DURATION_CELLS: usize = 6;
/// Under this a title says nothing an eye can catch, so a column goes instead.
const TITLE_MIN: usize = 16;
/// The audit's figure: below about twelve cells an artist name is an ellipsis.
const ARTIST_MIN: usize = 12;
/// Wider than the artist's floor deliberately. The album is the column that is
/// there because there is room, so it has to earn more than a bare minimum.
const ALBUM_MIN: usize = 18;

/// What a track row shows, and the order it gives things up as the box narrows.
///
/// The row used to be a fixed 72-cell block whatever the terminal was: at 200
/// columns 116 cells of it were blank, and below 74 columns the quality and the
/// duration were clipped away with nothing to say they had ever been there. So
/// it is a budget now, and the order it spends it in is written down rather
/// than being whatever the format string happened to do.
///
/// **Kept at every width**: the title, and the duration pinned to the right
/// edge. `number-tabular`: a column of times is only scannable when the digits
/// line up, and it is the figure a listener actually compares between rows.
///
/// **Dropped in this order as the width falls**: the album first, then the
/// artist, then the quality tier.
///
/// - The **album** is the one that is only there because the width is otherwise
///   wasted, so it is the first thing the width stops paying for.
/// - The **tier** outlives the artist because grading the fidelity is what this
///   client is for (ADR-0002), and it costs eight fixed cells where an artist
///   column worth reading costs a dozen that grow with the box.
///
/// A column is dropped rather than shaved: below its floor it would be an
/// ellipsis with a letter in front of it, and four such columns say less than
/// two full ones.
///
/// **What is deliberately not a column.** `explicit` and `version` are false or
/// empty on the great majority of rows, so either would be a column of blanks
/// paid for by every row that has nothing to put in it - and `version` belongs
/// against the title rather than beside it. `isrc` and `copyright` are an
/// identifier and a rights line: neither is read while scanning for something to
/// play. `streamable` is true on nearly every row, so it belongs where a play
/// fails, not on every row that will not. Sample rate and bit depth are exact
/// and per-track and would be the best columns here, but they are only known
/// after `resolve_stream`, which happens for the track being played and no other
/// - a column that could be filled in for one row in a listing is not a column.
fn track_columns(width: usize) -> TrackColumns {
    // Title, artist, album, tier, duration.
    let flex = width.saturating_sub(LEAD + 4 * GAP + QUALITY_CELLS + DURATION_CELLS);
    let side = flex * 3 / 11;
    if flex.saturating_sub(2 * side) >= TITLE_MIN && side >= ARTIST_MIN && side >= ALBUM_MIN {
        return TrackColumns {
            title: flex - 2 * side,
            artist: side,
            album: side,
            quality: QUALITY_CELLS,
        };
    }
    // Title, artist, tier, duration.
    let flex = width.saturating_sub(LEAD + 3 * GAP + QUALITY_CELLS + DURATION_CELLS);
    let artist = flex * 2 / 5;
    if flex.saturating_sub(artist) >= TITLE_MIN && artist >= ARTIST_MIN {
        return TrackColumns {
            title: flex - artist,
            artist,
            album: 0,
            quality: QUALITY_CELLS,
        };
    }
    // Title, tier, duration.
    let flex = width.saturating_sub(LEAD + 2 * GAP + QUALITY_CELLS + DURATION_CELLS);
    if flex >= TITLE_MIN {
        return TrackColumns {
            title: flex,
            artist: 0,
            album: 0,
            quality: QUALITY_CELLS,
        };
    }
    // Title and duration. The floor: neither is ever given up.
    TrackColumns {
        title: width.saturating_sub(LEAD + GAP + DURATION_CELLS),
        artist: 0,
        album: 0,
        quality: 0,
    }
}

/// One column of a track row, in the order the row lays them out.
///
/// The row and the header above it are the *same* walk over this list, handed
/// different things to put in each column: a track's fields for one, the
/// column's own name for the other. That is what makes a header naming a column
/// the row has dropped inexpressible rather than merely tested against - there
/// is one decision about which columns exist ([`track_columns`]) and one walk
/// over the result ([`lay_out`]), and the header cannot reach past either.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Column {
    Title,
    Artist,
    Album,
    Quality,
    Duration,
}

impl Column {
    /// The one place a column is named.
    ///
    /// The row never spells a column name, so there is no second list here to
    /// drift from. `Length` rather than `Duration` because the name has to fit
    /// the column, and [`DURATION_CELLS`] is what `999:59` needs and no more.
    const fn label(self) -> &'static str {
        match self {
            Self::Title => "Title",
            Self::Artist => "Artist",
            Self::Album => "Album",
            Self::Quality => "Quality",
            Self::Duration => "Length",
        }
    }
}

/// Lay one line of the track list across `width` cells.
///
/// `lead` fills the [`LEAD`] cells before the title, and `cell` supplies the
/// text for each column the width affords. Which columns those are, the order
/// they come in, the two-cell gaps between them and the duration pinned to the
/// right edge are all decided here and nowhere else, so the row and the header
/// cannot come to disagree about where a column starts.
fn lay_out(width: usize, lead: &str, mut cell: impl FnMut(Column) -> String) -> String {
    let c = track_columns(width);
    let mut line = String::with_capacity(width * 4);
    line.push_str(lead);
    line.push_str(&field(&cell(Column::Title), c.title));
    for (col, wide) in [
        (Column::Artist, c.artist),
        (Column::Album, c.album),
        (Column::Quality, c.quality),
    ] {
        if wide > 0 {
            push_gap(&mut line);
            line.push_str(&field(&cell(col), wide));
        }
    }
    push_gap(&mut line);
    // Padded from the left rather than to the right: the last column is pinned
    // to the box's edge, because a column of times only reads as a column when
    // the digits line up. Its header is pinned the same way, on the same edge,
    // which is why it does not begin where the other headers do.
    let tail = trunc(&cell(Column::Duration), DURATION_CELLS);
    line.push_str(&" ".repeat(DURATION_CELLS.saturating_sub(cells(&tail))));
    line.push_str(&tail);
    line
}

/// The column names, over the columns they name.
fn header_text(width: usize) -> String {
    lay_out(width, &" ".repeat(LEAD), |col| col.label().to_string())
}

/// Whether a header is worth the line of list it costs at this size.
///
/// **Not at every width, and the rule is read off [`track_columns`] rather than
/// being a fourth breakpoint with a life of its own.** A header costs a row,
/// and a row of the list is the scarcest thing on the screen, so it has to be
/// worth more than the track it replaces.
///
/// What it is worth is settling *which column is which without reading the
/// content*, and that is only ever a question where two columns of free text
/// sit side by side. The artist is the column that puts a second one there:
/// with it the row is a title beside a name, and below it the row is a title
/// and a time, neither of which anybody has to be told what it is.
fn header_earns_its_line(view: View, inner: Rect) -> bool {
    // A playlist or a mix row is a different row entirely - a name, a count and
    // a running time - built by `row_text`'s own branches and never by
    // `track_columns`. These names over those rows would be the exact failure
    // this whole arrangement exists to make impossible.
    if matches!(view, View::Playlists | View::Mixes) {
        return false;
    }
    // A header over a single row labels more than it lists, so it waits until
    // two rows are left underneath it.
    if inner.height < 3 {
        return false;
    }
    track_columns(inner.width as usize).artist > 0
}

/// Draw the column header, and hand back the lines that leaves for the rows.
///
/// The header sits *outside* the rect this returns, and that rect is what
/// `App::list_inner` is set to: it is the one a click is measured against, and
/// a header counted among the rows would put every row one cell above where it
/// was clicked.
fn track_header(f: &mut Frame, app: &App, inner: Rect) -> Rect {
    if !header_earns_its_line(app.view, inner) {
        return inner;
    }
    let t = app.theme();
    // The border's colour, because that is what this is: structure, not a row.
    // Deliberately not the raised control styling - nothing here sorts, and a
    // header that looked like a button would be a worse lie than a plain label.
    f.render_widget(
        Paragraph::new(header_text(inner.width as usize)).style(t.on(t.accent)),
        Rect { height: 1, ..inner },
    );
    Rect {
        y: inner.y + 1,
        height: inner.height - 1,
        ..inner
    }
}

/// Returns (rendered row text, `is_now_playing`).
///
/// `visible` is passed in rather than recomputed: this runs once per rendered
/// row, and rebuilding the index list here made rendering O(rows x tracks).
fn row_text(app: &App, visible: &[usize], vi: usize, width: usize) -> (String, bool) {
    let idx = visible[vi];
    if app.view == View::Playlists {
        if let Some(p) = app.playlists.get(idx) {
            return (
                format!(
                    "  {} {:>4} tracks   {}",
                    field(&p.title, 44),
                    p.num_tracks,
                    fmt_hms(p.duration_secs)
                ),
                false,
            );
        }
        return (String::new(), false);
    }
    if app.view == View::Mixes {
        // No track count and no running time to put in those columns: the wire
        // carries neither for a mix. What it does carry is the subtitle, which
        // says what the mix was built from - so the row spends the width on
        // that instead of on two figures that would have to be invented.
        if let Some(m) = app.mixes.get(idx) {
            return (
                format!("  {} {}", field(&m.title, 44), trunc(&m.subtitle, 30)),
                false,
            );
        }
        return (String::new(), false);
    }
    let tracks = app.current_tracks();
    if let Some(t) = tracks.get(idx) {
        let is_now = app.now_playing.as_ref().is_some_and(|n| n.id == t.id);
        let mark = if is_now { "♪ " } else { "  " };
        // Two cells of mark, then the heart at [`LIST_HEART_COL`]. The heart is a
        // control as well as a mark: a click on it keeps or drops the track,
        // while a click on the rest of the row still selects it - the caller
        // registers its hit box over this glyph, so the offset here and there
        // must agree. A second clickable target a cell from the first was the
        // thing this row set out to avoid; keeping or filing a just-seen track
        // without first selecting it turned out to be worth the one it costs.
        let kept = heart(app.is_favorite(t.id));
        let row = lay_out(width, &format!("{mark}{kept} "), |col| match col {
            Column::Title => t.title.clone(),
            Column::Artist => t.artist.clone(),
            Column::Album => t.album.clone(),
            // The same spelling the badge beside the playing track uses. The raw
            // wire token does not fit this column, so a row that printed it
            // named the track's quality one way while the row above the progress
            // bar named it another.
            Column::Quality => short_quality(&t.quality),
            Column::Duration => fmt_dur(t.duration_secs),
        });
        (row, is_now)
    } else {
        (String::new(), false)
    }
}

fn push_gap(row: &mut String) {
    for _ in 0..GAP {
        row.push(' ');
    }
}

/// The now-playing block: three rows in a box of their own along the bottom, at
/// every width.
///
/// What is playing, where it has got to, what it is going into and the verdict
/// on what arrives there - in one place a listener does not have to find again
/// after a resize. It was a side panel above [`WIDE_COLS`] for one release; the
/// two chrome rows that bought the list are spent here again deliberately, and
/// the box's own two are spent on top of them.
///
/// The border is what says where the section starts and stops. Without it the
/// three rows were whatever happened to be left at the bottom of the screen,
/// running into the list above them with nothing between. The keyboard
/// reference sits *below* the box rather than inside it - see [`key_row`].
fn now_playing(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme();
    // A box of its own, so the three rows read as one section rather than as
    // whatever happened to be left at the bottom of the screen. Plain borders
    // and never the heavy set: the focus ring means "this is the region the
    // keyboard is driving", and nothing here is focusable, so wearing it would
    // say something untrue.
    let block = Block::default()
        .borders(Borders::ALL)
        .style(t.surface())
        .border_style(t.surface())
        .border_type(BorderType::Plain)
        .title(" Now playing ")
        // The running version, in the one piece of chrome nothing competes for.
        //
        // Not on the keyboard row below, which was the obvious place and the
        // wrong one: that row fills itself with optional hints until the width
        // runs out, so on a 140-column terminal there were three cells left and
        // the version would have been invisible exactly where there was most
        // room for it. Reserving space for it there instead would have raised
        // the width every later hint needs, which is how `[q]` once vanished.
        //
        // A border rather than a control: it is a fact about the binary, not an
        // action, so it registers no hit box and the rule that every clickable
        // thing has a key does not reach it.
        .title_bottom(Line::from(format!(" {VERSION_TAG} ")).right_aligned());
    let inner = block.inner(area);
    f.render_widget(block, area);

    // The cover takes a column on the left when the box is tall enough to hold
    // it; the three facts sit in what is left, bottom-aligned, so they keep the
    // rows off the bottom they have at every other size. `cover_column` draws
    // the art and hands back the rect the text gets - the whole inner box when
    // there is no cover.
    let text_area = cover_column(f, app, inner);

    // Split rather than offset from `text_area.y`: on a terminal too short for
    // three rows, hand-computed offsets address cells outside the buffer and
    // ratatui panics. A layout clamps to what exists, yielding empty rects
    // instead. `Min(0)` eats the slack above, which is what bottom-aligns the
    // three fixed rows within a box that may be taller than they are.
    let rows = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .split(text_area);
    let (l0, l1, l2) = (rows[1], rows[2], rows[3]);
    if spectrum_wanted(f.area(), app) {
        spectrum(f, app, rows[0]);
    }

    let title = match &app.now_playing {
        // Title first, the same way round as a track row. One pair of facts in
        // one interface gets one order, and the list is where the order matters
        // more: a title column is scanned repeatedly, an announcement is read
        // once. See finding 7 of the interface audit.
        Some(t) => format!("{} — {}", t.title, t.artist),
        // In the slot the track will take, so a wait of a second or two reads
        // as a start on its way rather than as a key that did nothing.
        None => match app.shuffle_waiting() {
            Some((loaded, total)) => format!("Shuffling: {loaded} of {total} tracks loaded"),
            None => "Nothing playing".into(),
        },
    };
    // Built through a `ControlBar` rather than as raw spans so the heart's hit
    // box comes out of the same left-to-right walk that paints it. The state and
    // the button are one glyph on purpose: a separate control elsewhere would be
    // a second thing to keep in step with what this row already says.
    let mut top = ControlBar::new(l0);
    top.label(
        format!(" {} ", play_state(app)),
        Style::default().fg(t.accent),
    );
    push_heart(&mut top, app, &t);
    top.label(title, Style::default());
    top.label(source_badge(app), Style::default().fg(t.faint));
    app.hits.extend(top.hits);
    f.render_widget(Paragraph::new(Line::from(top.spans)), l0);

    app.progress_rect = progress_row(f, app, &t, l1);

    // DAC badge and the shared activity slot (resolving / buffering /
    // buffered). The keyboard reference is no longer on the end of this row: it
    // is not a fact about what is playing, so it sits below the box rather than
    // inside it. The clickable controls live in the header.
    let (act_text, act_color) = activity(app);
    let (verdict_text, verdict_color) = verdict_badge(app);
    let mut bar = ControlBar::new(l2);
    bar.label(dac_badge(&app.status), Style::default().fg(t.active));
    // The verdict says *whether*; clicking it says *why*, through the same
    // method `[D]` runs. Registered in the walk that lays it out, like every
    // other control, and only when there is a word to click on.
    if !verdict_text.is_empty() {
        bar.label("  ", Style::default());
        bar.button(
            verdict_text,
            Hit::Graph,
            Style::default()
                .fg(verdict_color)
                .add_modifier(Modifier::BOLD),
        );
    }
    bar.label(act_text, Style::default().fg(act_color));
    app.hits.extend(bar.hits);
    f.render_widget(Paragraph::new(Line::from(bar.spans)), l2);
}

/// The keyboard reference, on its own row below the now-playing box.
///
/// Outside the box on purpose: everything inside it is a fact about what is
/// playing, and a list of keys is not. It also gets the whole terminal width
/// now that it no longer shares a row with the readout, so the optional hints
/// survive to a narrower terminal than they used to.
///
/// Every key printed here is itself the button - `push_hints` registers a hit
/// box for each in the same walk that lays it out - which is why there is no
/// separate quit control anywhere: `[q] quit` is it.
fn key_row(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme();
    let mut bar = ControlBar::new(area);
    bar.label(" ", Style::default());
    // Whether there is a second region to name is a question about the queue's
    // rect rather than about the layout - and that rect is published before
    // this runs.
    push_hints(&mut bar, &t, two_regions(app));
    app.key_row = area;
    app.hits.extend(bar.hits);
    f.render_widget(Paragraph::new(Line::from(bar.spans)), area);
}

/// Draw the spectrum in the rows left over above the three facts, all but the
/// last of them, and say where it went.
fn spectrum(f: &mut Frame, app: &mut App, above: Rect) {
    let Some((count, pitch)) = bars_across(above.width) else {
        return;
    };
    let place = Rect {
        width: count * pitch,
        height: above.height.saturating_sub(1),
        ..above
    };
    app.spectrum_rect = place;
    app.spectrum_bars = count;
    let bars = app.bars.eighths(place.height, count);
    let lines: Vec<Line> = (0..place.height)
        .rev()
        .map(|row| {
            let mut line = String::new();
            for eighths in &bars {
                line.push(' ');
                let glyph = bar_glyph(eighths.saturating_sub(row * 8));
                line.extend(std::iter::repeat_n(glyph, usize::from(pitch - 1)));
            }
            Line::from(line)
        })
        .collect();
    let style = Style::default().fg(app.theme().accent);
    f.render_widget(Paragraph::new(lines).style(style), place);
}

/// One cell of a bar with this many eighths of it left to draw.
fn bar_glyph(eighths: u16) -> char {
    const GLYPHS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    GLYPHS[usize::from(eighths.min(8))]
}

/// Draw the album cover down the left of the box, and return the rect the text
/// gets - the whole box when there is no cover to draw.
///
/// The cover is a square block `inner.height` rows tall and twice that wide, so
/// it reaches from the top border to the bottom one. The text keeps the rest,
/// with one blank column between so the artwork does not touch the words.
///
/// Whether to draw at all is [`cover_wanted`], the same question [`render`]
/// asked to size the box - so the two cannot disagree about whether there is a
/// cover this frame, and a box sized for one that then drew none would strand
/// the text in empty rows. When the column is wanted but the art has not decoded
/// yet, the column is held with a muted placeholder rather than left empty, so
/// the box keeps the height it was sized for.
fn cover_column(f: &mut Frame, app: &mut App, inner: Rect) -> Rect {
    if !cover_wanted(f.area(), app) {
        return inner;
    }
    let rows = inner.height;
    let taken = cover_cols(inner.width, rows);
    let cols = taken - 1;
    let art_rect = Rect {
        width: cols,
        ..inner
    };
    // The picture protocols draw outside ratatui's buffer, so the renderer
    // publishes where the box is and paints nothing into it - `run` puts the
    // picture there once the frame has flushed. Leaving the cells blank is what
    // makes the placement survive: ratatui repaints only what changed, and
    // nothing here changes from one frame to the next.
    if app.cover_is_a_picture() {
        app.cover_rect = art_rect;
        return Rect {
            x: inner.x.saturating_add(taken),
            width: inner.width.saturating_sub(taken),
            ..inner
        };
    }
    match app.cover_for_now_playing() {
        Some(image) => f.render_widget(
            Paragraph::new(crate::art::draw(image, rows, cols)),
            art_rect,
        ),
        // The art is still on its way: hold the column with a muted block rather
        // than collapse and jump when it lands. See [`cover_wanted`].
        None => f.render_widget(
            Block::default().style(Style::default().bg(app.theme().muted)),
            art_rect,
        ),
    }
    Rect {
        x: inner.x.saturating_add(taken),
        width: inner.width.saturating_sub(taken),
        ..inner
    }
}

/// Playing, paused, or neither, as one glyph. Shared by both layouts so they
/// cannot come to different conclusions about one moment.
fn play_state(app: &App) -> &'static str {
    if app.status.paused {
        "⏸"
    } else if app.status.playing {
        "▶"
    } else {
        "·"
    }
}

/// The playing track's own controls - keep it, and file it into a playlist -
/// pushed onto whichever bar is being laid out. Nothing playing means nothing to
/// act on, so no buttons.
///
/// Separate from the list's `[f]`/`[a]` for the reason [`Hit::FavoriteNowPlaying`]
/// gives: the row under the cursor and the track in the speakers are routinely
/// different, and each has to be reachable on its own.
fn push_heart(bar: &mut ControlBar, app: &App, t: &Theme) {
    if app.now_playing.is_none() {
        return;
    }
    let kept = app
        .now_playing
        .as_ref()
        .is_some_and(|track| app.is_favorite(track.id));
    bar.button(
        format!("{} ", heart(kept)),
        Hit::FavoriteNowPlaying,
        heart_style(kept, t),
    );
    // Foreground only, like the heart it sits beside. `t.control()` is the
    // header's raised surface, and it belongs to controls that stand alone on a
    // backing of their own; used here it painted a grey block into the middle of
    // a line of text, between the heart and the title, on the one row where the
    // three facts are meant to read as a sentence. Faint rather than the accent
    // because it is the quieter of the pair: the heart carries a state in its
    // colour, and this carries none.
    bar.button("+ ", Hit::AddNowPlaying, Style::default().fg(t.faint));
}

/// The bar and the two times: elapsed pinned left, length pinned right, bar
/// between. **Returns the rect the bar itself went into**, which the caller must
/// record as `App::progress_rect` - that is what a click and a drag are measured
/// within, so a bar drawn in one place and hit-tested in another seeks to the
/// wrong second silently.
///
/// The times are laid out beside the bar rather than left to `Gauge`, which
/// centres its label: the elapsed figure is the one number a listener glances at
/// repeatedly, and centred it sat near column 34 in an 80-cell terminal and near
/// column 94 in a 200-cell one, sliding across the screen during a resize.
///
/// Both time columns are sized by the **length**, never by the elapsed figure,
/// so the bar's rect cannot narrow under the pointer as `9:59` turns into
/// `10:00` mid-track. That would be the same drift again, in time instead of in
/// width, and it would move what a click means while the listener is aiming.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "display-only: elapsed and total seconds are non-negative and rendered whole"
)]
fn progress_row(f: &mut Frame, app: &App, t: &Theme, area: Rect) -> Rect {
    let s = &app.status;
    // The listing's length, never mpv's estimate; see `App::duration`.
    let total = app.duration();
    let ratio = if total > 0.0 {
        (s.position / total).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let length = fmt_dur(total as u32);
    let elapsed = fmt_dur(s.position as u32);
    let figure = u16::try_from(length.width()).unwrap_or(u16::MAX);
    // One cell of air each side of each figure, so neither touches the edge of
    // the terminal or the end of the bar.
    let gutter = figure.saturating_add(2);
    let cols = Layout::horizontal([
        Constraint::Length(gutter),
        Constraint::Min(0),
        Constraint::Length(gutter),
    ])
    .split(area);

    let width = usize::from(figure);
    f.render_widget(Paragraph::new(format!(" {elapsed:>width$} ")), cols[0]);
    f.render_widget(
        Gauge::default()
            .gauge_style(t.on(t.accent))
            .ratio(ratio)
            .label(""),
        cols[1],
    );
    f.render_widget(
        Paragraph::new(Span::styled(
            format!(" {length} "),
            Style::default().fg(t.faint),
        )),
        cols[2],
    );
    cols[1]
}

/// Is there a second region on screen to hand the keyboard to?
///
/// The queue's rect and nothing else, because that rect *is* the column: it is
/// written every frame by the renderer and cleared wherever there is no column
/// to click on - too narrow, collapsed, or nothing queued - so the three
/// reasons are asked about once, here, rather than being three conditions the
/// key handler has to carry as well.
fn two_regions(app: &App) -> bool {
    app.queue_inner.height > 0
}

/// The box's border, lifted while it is the one being driven.
///
/// A second carrier for the same fact the cursor carries, and a **glyph** one:
/// the two cursors differ by a backing, and a backing is the one thing a
/// monochrome terminal cannot show, so the focused box is drawn in the heavy
/// box-drawing set as well as in the accent. That is the house rule about hue
/// never standing alone, applied to the question two focusable regions raise -
/// which of them am I driving? - and it is why this is readable in a plain text
/// dump of a frame.
///
/// Deliberately only ever an *addition*: below the breakpoint there is one
/// region and the box wears exactly the border it always has, and the box that
/// is not focused keeps it too, because the list nobody is driving is not
/// disabled.
fn focus_ring(app: &App, focused: bool, t: &Theme) -> (Style, BorderType) {
    if two_regions(app) && focused {
        (
            t.on(t.accent).add_modifier(Modifier::BOLD),
            BorderType::Thick,
        )
    } else {
        (t.surface(), BorderType::Plain)
    }
}

/// The lead of a queue row: where the music is, and where the entry came from.
///
/// Two cells rather than one, and that is the point. Position and provenance
/// are independent - the radio's suggestions get played and become history like
/// anything else - so they are two columns and never one blended glyph.
///
/// Asked of a *row of the play order*, like everything else in the panel. The
/// mark for where the entry came from is still a fact about the entry, which is
/// what `queue_at` is for.
fn queue_marks(app: &App, row: usize) -> String {
    let playing = if row == app.playing_row() { '♪' } else { ' ' };
    let suggested = app.queue_at(row).is_some_and(|index| app.suggested(index));
    let source = if suggested { '~' } else { ' ' };
    format!("{playing}{source} ")
}

/// The column's own title: where in the queue the music is, and - only where
/// there is one to explain - what the mark on a row means.
///
/// In the border rather than on a line of its own, which is where the list
/// beside it says the same two things, and which is a row given back to the
/// entries.
fn queue_heading(app: &App) -> Vec<Span<'static>> {
    let t = app.theme();
    // A counter needs something to count. `1/0` is what a position taken from
    // an empty queue reads as, and it says the music is on an entry that is not
    // there. The figure is the *row of the play order*, not the queue index -
    // with a shuffle dealt they are different numbers, and the row is the one
    // the panel below is drawing.
    let counted = if app.queue.is_empty() || app.shuffle_waiting().is_some() {
        " Queue ".to_string()
    } else {
        format!(" Queue {}/{} ", app.playing_row() + 1, app.queue.len())
    };
    let mut spans = vec![Span::styled(counted, Style::default().fg(t.queue))];
    if app.queue_has_suggestions() {
        // The colour the counter in the header already wears for music the
        // service chose, so the column and the header say it the same way.
        spans.push(Span::styled("~ radio ", Style::default().fg(t.notice)));
    }
    spans
}

/// The queue, in a column of its own down the right-hand side.
///
/// **History is above the current track and dimmed**, which is what makes
/// "backward" real navigation: the tracks already played are on screen and
/// Enter on one plays it, rather than the previous-track key being restated as
/// a list. What is still to come is below it in ordinary text.
///
/// **The rows are read straight off `queue` and `queue_pos` every frame.** The
/// queue is a snapshot taken when Enter was pressed and does not grow when a
/// later page of the listing lands - showing it makes that visible, which is
/// the point - so there is no second copy here that could come to disagree with
/// the one the player is working through.
///
/// **`queue_inner` is published here and nowhere else**, and is left empty when
/// there is nothing to drive: it is what `App::focus` and `App::click_at` are
/// derived from, so an empty queue is a box with an empty state in it rather
/// than a region the keyboard can be handed to.
#[allow(
    clippy::cast_possible_truncation,
    reason = "row index is bounded by the rect height, itself a u16"
)]
fn queue_column(f: &mut Frame, app: &mut App, area: Rect) {
    let t = app.theme();
    // Asked *before* the rect is cleared. `focus()` is derived from that rect,
    // so clearing it first would answer `List` every frame and the ring would
    // never be drawn - which is exactly what happened once the queue became the
    // box that publishes its own geometry.
    let focused = app.focus() == Focus::Queue && !app.queue.is_empty();
    let (ring, edge) = focus_ring(app, focused, &t);
    app.queue_inner = Rect::default();
    let block = Block::default()
        .borders(Borders::ALL)
        .style(t.surface())
        .border_style(ring)
        .border_type(edge)
        .title(Line::from(queue_heading(app)));
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.height == 0 {
        return;
    }
    // A shuffle still waiting for its listing has rows and no order. Drawing
    // them would mark the first one as playing and promise the listing order.
    let nothing_to_show = if app.shuffle_waiting().is_some() {
        Some(" Shuffling once it all loads…")
    } else if app.queue.is_empty() {
        Some(" Nothing queued yet.")
    } else {
        None
    };
    if let Some(words) = nothing_to_show {
        // An empty state rather than an empty box: a column that says nothing
        // reads as a column that failed to load.
        f.render_widget(
            Paragraph::new(trunc(words, usize::from(inner.width)))
                .style(Style::default().fg(t.faint)),
            Rect { height: 1, ..inner },
        );
        return;
    }
    app.queue_inner = inner;
    let rows = inner.height as usize;
    // An entry is two rows now - a title and the artist beneath it - so the
    // window is counted in entries, not screen rows, or the cursor would jump
    // half a column per keystroke. A column an odd number of rows tall shows the
    // last entry's title with no room for its artist; that partial row is drawn
    // but does not count towards a full page.
    let per_screen = (rows / QUEUE_ROWS_PER_ENTRY).max(1);
    // The same scroll idiom the browse list uses, for the same reason: a window
    // that recentred on every keystroke would move the whole column under a
    // cursor that moved one row.
    if app.queue_selected < app.queue_offset {
        app.queue_offset = app.queue_selected;
    } else if app.queue_selected >= app.queue_offset + per_screen {
        app.queue_offset = app.queue_selected + 1 - per_screen;
    }
    // Never past a full last page, which would be an empty column under the end
    // of the queue with rows above it that could have filled it.
    app.queue_offset = app
        .queue_offset
        .min(app.queue.len().saturating_sub(per_screen));

    let width = inner.width as usize;
    let controls = inner.width >= QUEUE_ROW_CONTROLS + 4;
    // Each entry carries two controls at the right of its title - a heart that
    // keeps or drops the track and a `+` that files it into a playlist - so a
    // queue track (one that just played, say) can be acted on without leaving the
    // queue. See `draw_queue_entry`.
    let layout = QueueLayout {
        inner,
        rows,
        width,
        title_width: if controls {
            width.saturating_sub(QUEUE_ROW_CONTROLS as usize)
        } else {
            width
        },
        controls,
        playing_row: app.playing_row(),
        focused,
        t,
    };
    for (i, row) in (app.queue_offset..app.queue.len()).enumerate() {
        let title_y = i * QUEUE_ROWS_PER_ENTRY;
        if title_y >= rows {
            break;
        }
        if !draw_queue_entry(f, app, row, title_y, &layout) {
            break;
        }
    }
}

/// The layout facts a queue entry is drawn against, gathered once so
/// [`draw_queue_entry`] takes one context rather than a fistful of arguments.
struct QueueLayout {
    inner: Rect,
    rows: usize,
    width: usize,
    title_width: usize,
    controls: bool,
    playing_row: usize,
    focused: bool,
    t: Theme,
}

/// Draw one queue entry at display `row`: the title row with its per-row heart
/// and add controls, and the artist row beneath. Returns `false` when the row has
/// no entry, so the caller stops.
///
/// **A click on the heart or the `+` acts on this row; a click anywhere else on
/// it still selects or plays it** - the one place in priel a second clickable
/// target shares a row, chosen for the queue because keeping or filing a track
/// that just played is worth the extra glyphs.
#[allow(
    clippy::cast_possible_truncation,
    reason = "row index is bounded by the rect height, itself a u16"
)]
fn draw_queue_entry(
    f: &mut Frame,
    app: &mut App,
    row: usize,
    title_y: usize,
    l: &QueueLayout,
) -> bool {
    // Owned copies up front, so the queue borrow ends before the per-row hit boxes
    // are pushed - which needs `app` mutably.
    let Some(entry) = app.queue_at(row).and_then(|index| app.queue.get(index)) else {
        return false;
    };
    let entry_id = entry.id;
    let title = entry.title.clone();
    let names = if entry.artists.is_empty() {
        entry.artist.clone()
    } else {
        entry.artists.join(", ")
    };
    let lead = queue_marks(app, row);
    let t = l.t;
    // The cursor owns the row it is on, exactly as it does in the browse list: a
    // row that was both the cursor and the one in the speakers would otherwise be
    // asked to wear two foregrounds.
    let style = if row == app.queue_selected {
        t.cursor(l.focused)
    } else if row == l.playing_row {
        t.on(t.active)
    } else if row < l.playing_row {
        t.on(t.faint)
    } else {
        t.on(t.text)
    };
    let y = l.inner.y + title_y as u16;
    f.render_widget(
        Paragraph::new(trunc(&format!("{lead}{title}"), l.title_width)).style(style),
        Rect {
            x: l.inner.x,
            y,
            width: l.inner.width,
            height: 1,
        },
    );
    if l.controls {
        // The heart shows the kept state by its shape, filled or hollow, like the
        // browse-list one; both controls carry the row's own backing so the cursor
        // and playing tints reach across them.
        let heart_rect = Rect {
            x: l.inner.x + l.inner.width - 3,
            y,
            width: 1,
            height: 1,
        };
        let add_rect = Rect {
            x: l.inner.x + l.inner.width - 1,
            y,
            width: 1,
            height: 1,
        };
        f.render_widget(
            Paragraph::new(heart(app.is_favorite(entry_id))).style(style),
            heart_rect,
        );
        f.render_widget(Paragraph::new("+").style(style), add_rect);
        app.hits.push((heart_rect, Hit::FavoriteQueueRow(row)));
        app.hits.push((add_rect, Hit::AddQueueRow(row)));
    }
    // The artist, one row down and one cell in past the title, so the pair reads
    // as one entry by its shape and not its colour alone. Dropped where the column
    // has run out of rows for it.
    let artist_y = title_y + 1;
    if artist_y >= l.rows {
        return true;
    }
    let artist_style = if row == app.queue_selected {
        t.cursor(l.focused).add_modifier(Modifier::DIM)
    } else {
        t.on(t.faint)
    };
    let indent = " ".repeat(lead.chars().count() + 1);
    let artist_line = trunc(&format!("{indent}{names}"), l.width);
    f.render_widget(
        Paragraph::new(artist_line).style(artist_style),
        Rect {
            x: l.inner.x,
            y: l.inner.y + artist_y as u16,
            width: l.inner.width,
            height: 1,
        },
    );
    true
}

/// One entry in the bottom keyboard reference.
///
/// Each key is individually clickable and maps to the same action its key press
/// runs, so the reference doubles as the mouse control strip - there is no
/// separate button to keep in sync with it.
struct Hint {
    keys: &'static [(&'static str, Hit)],
    label: &'static str,
}

/// Shown whenever there is room, in descending order of everyday use.
const HINTS: &[Hint] = &[
    Hint {
        keys: &[("space", Hit::PlayPause)],
        // "pause", not "play": Enter is what starts a track, and a second key
        // also labelled "play" reads as a rival way to do the same thing. Space
        // acts on what is already playing, which is a pause.
        label: "pause",
    },
    Hint {
        keys: &[("h", Hit::SeekBack), ("l", Hit::SeekFwd)],
        label: "seek",
    },
    Hint {
        keys: &[("H", Hit::Prev), ("L", Hit::Next)],
        label: "skip",
    },
    Hint {
        keys: &[("s", Hit::Shuffle)],
        label: "shuffle",
    },
    Hint {
        keys: &[("e", Hit::Repeat)],
        label: "repeat",
    },
    Hint {
        keys: &[("c", Hit::Continue)],
        label: "radio",
    },
    Hint {
        keys: &[("-", Hit::VolDown), ("+", Hit::VolUp)],
        label: "vol",
    },
    Hint {
        keys: &[("/", Hit::Filter)],
        label: "filter",
    },
    // The control for the *selected* row. The playing track has its own heart,
    // up beside the title where its state already is.
    Hint {
        keys: &[("f", Hit::FavoriteSelected)],
        label: "fav",
    },
    Hint {
        keys: &[("j", Hit::MoveDown), ("k", Hit::MoveUp)],
        label: "move",
    },
    Hint {
        keys: &[("Tab", Hit::CycleView)],
        label: "view",
    },
    Hint {
        keys: &[("g", Hit::Top), ("G", Hit::Bottom)],
        label: "ends",
    },
    // Last because it is the least everyday of these, which is also what makes
    // it the first to be dropped when the row runs out of width. The full
    // reference under `?` is where it is always findable.
    Hint {
        keys: &[("D", Hit::Graph)],
        label: "graph",
    },
];

/// Shown only where there is a second region to move the keyboard to.
///
/// Off the end of [`HINTS`] rather than in it, so it is the first hint the row
/// gives up: the two things that make this binding findable at every width are
/// the `?` reference, where it is listed and clickable, and the heavy border
/// that says which box has the keys. Below the breakpoint it is not a control
/// at all, because there is nothing there for it to do.
const FOCUS_HINT: Hint = Hint {
    keys: &[("Ctrl-W", Hit::CycleFocus)],
    label: "focus",
};

/// Never dropped, however narrow the row: `?` is how everything else is found,
/// and `q` is the one binding a user cannot guess their way out of without.
const HINTS_ESSENTIAL: &[Hint] = &[
    Hint {
        keys: &[("?", Hit::Help)],
        label: "keys",
    },
    Hint {
        keys: &[("q", Hit::Quit)],
        label: "quit",
    },
];

/// Rendered width of a hint: `[a/b] label` plus its trailing gap.
fn hint_width(h: &Hint) -> u16 {
    let keys: usize = h.keys.iter().map(|(k, _)| k.chars().count()).sum();
    let separators = h.keys.len().saturating_sub(1);
    let width = 1 + keys + separators + 2 + h.label.chars().count() + 2;
    u16::try_from(width).unwrap_or(u16::MAX)
}

fn push_hint(bar: &mut ControlBar, h: &Hint, t: &Theme) {
    let dim = Style::default().fg(t.faint);
    bar.label("[", dim);
    for (i, (key, hit)) in h.keys.iter().enumerate() {
        if i > 0 {
            bar.label("/", dim);
        }
        bar.button(*key, *hit, Style::default().fg(t.accent));
    }
    bar.label(format!("] {}  ", h.label), dim);
}

/// Fill the row with hints, reserving room for the essential ones so they are
/// never the ones clipped off the right edge.
fn push_hints(bar: &mut ControlBar, t: &Theme, second_region: bool) {
    let reserved: u16 = HINTS_ESSENTIAL.iter().map(hint_width).sum();
    for h in HINTS.iter().chain(second_region.then_some(&FOCUS_HINT)) {
        if bar.remaining() < hint_width(h).saturating_add(reserved) {
            break;
        }
        push_hint(bar, h, t);
    }
    for h in HINTS_ESSENTIAL {
        if bar.remaining() >= hint_width(h) {
            push_hint(bar, h, t);
        }
    }
}

/// Lays spans out left to right on one row, registering a hit box for anything
/// clickable. Keeping the layout and the hit boxes in the same walk is what
/// stops them drifting apart.
///
/// Widths come from `Span::width`, the same unicode-width measurement ratatui
/// uses to draw, so a multi-cell glyph gets a hit box that matches what was
/// actually painted. Counting `char`s here would misplace every control to the
/// right of the first wide glyph.
struct ControlBar {
    spans: Vec<Span<'static>>,
    hits: Vec<(Rect, Hit)>,
    x: u16,
    y: u16,
    end: u16,
}

impl ControlBar {
    fn new(area: Rect) -> Self {
        Self {
            spans: Vec::new(),
            hits: Vec::new(),
            x: area.x,
            y: area.y,
            end: area.x.saturating_add(area.width),
        }
    }

    fn push(&mut self, span: Span<'static>) -> Rect {
        let width = u16::try_from(span.width()).unwrap_or(u16::MAX);
        let r = Rect {
            x: self.x,
            y: self.y,
            width,
            height: 1,
        };
        self.x = self.x.saturating_add(width);
        self.spans.push(span);
        r
    }

    /// Cells left on the row. Used to choose how much detail still fits.
    fn remaining(&self) -> u16 {
        self.end.saturating_sub(self.x)
    }

    fn label(&mut self, text: impl Into<String>, style: Style) {
        self.push(Span::styled(text.into(), style));
    }

    fn button(&mut self, text: impl Into<String>, hit: Hit, style: Style) {
        let r = self.push(Span::styled(text.into(), style));
        // Do not register a control the row was too narrow to draw.
        if r.x < self.end {
            self.hits.push((r, hit));
        }
    }
}

/// The mutually-exclusive activity slot: resolving → buffering → buffered-ahead.
/// Padded to a fixed width so nothing else on the row shifts as it changes.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "display-only: buffered seconds are non-negative and rendered whole"
)]
fn activity(app: &App) -> (String, Color) {
    const W: usize = 16; // widest content ("⤓ 214s buffered" ≈ 15)
    let (text, color) = activity_words(app);
    (format!("  {text:<W$}"), color)
}

/// The activity slot's words, with no padding and no leading gap.
///
/// Split out from [`activity`] so the words and the fixed-width slot they are
/// padded into are two questions: anywhere the slot is a line of its own rather
/// than a stretch of the bottom row, that padding would be trailing blanks.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "display-only: buffered seconds are non-negative and rendered whole"
)]
fn activity_words(app: &App) -> (String, Color) {
    let t = app.theme();
    if app.is_resolving() {
        (format!("{} resolving…", app.spinner()), t.notice)
    } else if app.is_buffering() {
        (format!("{} buffering…", app.spinner()), t.notice)
    } else if app.status.loaded && app.status.cache_secs >= 1.0 {
        let c = if app.status.cache_secs >= 10.0 {
            t.active
        } else {
            t.notice
        };
        (format!("⤓ {}s buffered", app.status.cache_secs as u32), c)
    } else {
        (String::new(), t.faint)
    }
}

fn source_badge(app: &App) -> String {
    let words = source_words(app);
    if words.is_empty() {
        String::new()
    } else {
        // Two cells either side of the separator that joins the title to the
        // badge, against one either side of the separators inside it: enough of
        // a gap to read as a group, and even, which three-then-two was not.
        format!("  ·  {words}")
    }
}

/// What the stream itself is: depth, rate, codec, tier, bitrate.
///
/// The words alone, with nothing joining them to a title: [`source_badge`] is
/// what adds the separator, so the two are one decision each rather than one
/// string that has to be unpicked to be reused.
fn source_words(app: &App) -> String {
    if app.now_playing.is_none() {
        return String::new();
    }
    let m = &app.now_meta;
    let mut parts: Vec<String> = Vec::new();
    if m.bit_depth > 0 {
        parts.push(format!("{}-bit", m.bit_depth));
    }
    if m.sample_rate > 0 {
        parts.push(fmt_khz(m.sample_rate));
    }
    if !m.codec.is_empty() {
        parts.push(m.codec.to_uppercase());
    }
    let q = short_quality(&m.quality);
    if !q.is_empty() {
        parts.push(q);
    }
    if app.status.bitrate > 0 {
        parts.push(format!("~{} kbps", app.status.bitrate / 1000));
    }
    parts.join(" · ")
}

/// The verdict: one word for what is reaching the device, and nothing else.
///
/// **Four words, no numbers, no stage named and no remedy.** The numbers are
/// already on screen twice - the source badge carries the track and the device
/// readout carries the output - so repeating them buys width and says nothing.
/// What cannot be worked out at a glance is *which kind* of alteration, and that
/// is what the word gives. Everything behind it is in the report under `[D]`,
/// which this badge is also the button for.
///
/// The inline "0 for unity" that used to sit here is gone for a stronger reason
/// than width: that remedy only clears priel's own volume, and now that the sink
/// is a possible cause it would be actively wrong in exactly the cases this
/// badge exists to catch.
///
/// `✓?` marks a tick reached without reading every stage. A glyph rather than a
/// dimmed colour, so it survives a light theme, a dark theme, a monochrome
/// terminal and the red/green deficiency the grades already lean on.
fn verdict_badge(app: &App) -> (String, Color) {
    let verdict = app.verdict();
    let improvable = app.bt_improvable();
    (
        verdict_words(verdict, app.status.bt_codec.as_deref(), improvable),
        verdict_colour(verdict, improvable, &app.theme()),
    )
}

/// The verdict in words, shared by the row and the report so the two cannot
/// come to different conclusions about one moment.
///
/// `bt_codec` names the codec for a [`Link::Bluetooth`] verdict - it is carried
/// in the status rather than the verdict so [`Verdict`] stays `Copy`, and folded
/// into the words here. `bt_improvable` is whether a better codec is available -
/// `Some(false)` on the best the device offers, `Some(true)` when a better one
/// exists, `None` when it cannot be told - and picks the glyph over an otherwise
/// intact stream: the near mark on the best (nothing left to do), the altered
/// mark otherwise.
///
/// Where the stream was *also* rebuilt, both findings are named, in the order
/// the samples meet them. That is the whole point of the link being a field of
/// its own: a verdict that could say only one of the two said the smaller one.
pub(crate) fn verdict_words(
    verdict: Verdict,
    bt_codec: Option<&str>,
    bt_improvable: Option<bool>,
) -> String {
    let tick = if verdict.needs_qualifying() {
        "✓?"
    } else {
        "✓"
    };
    // The mark and the word are kept apart because the link below can override
    // the mark while leaving the word exactly as it was.
    let (mark, word) = match verdict.fidelity {
        Fidelity::Unknown => return String::new(),
        Fidelity::BitPerfect => (tick, "bit-perfect"),
        // Every level change reads the same, whichever stage made it. Naming
        // the stage here would need the width the row does not have, and the
        // report's volume section is where the three of them are laid out side
        // by side.
        Fidelity::NearBitPerfect(_)
        | Fidelity::Altered(
            Alteration::VolumeScaled
            | Alteration::ServerVolumeScaled
            | Alteration::SinkVolumeScaled,
        ) => ("≈", "near bit-perfect"),
        Fidelity::Altered(Alteration::Resampled) => ("⚠", "resampled"),
        Fidelity::Altered(Alteration::Truncated) => ("⚠", "truncated"),
    };
    let Some(Link::Bluetooth) = verdict.link else {
        return format!("{mark} {word}");
    };
    // A Bluetooth link re-encodes every sample, so it is never bit-perfect. On
    // the best codec the device offers there is nothing left to do, so it takes
    // the near mark (and, via `verdict_colour`, yellow); on a lesser codec, or
    // when priel cannot tell, it takes the altered mark and red, because a
    // better codec can be chosen. A stream that was *also* rebuilt above the
    // link takes the altered mark whatever the codec standing - that is the
    // worse of the two findings, and the one something can be done about.
    let rebuilt = verdict.fidelity.alteration().is_some();
    let glyph = if !rebuilt && bt_improvable == Some(false) {
        "≈"
    } else {
        "⚠"
    };
    let link = match bt_codec {
        Some(codec) => format!("bluetooth ({})", codec_label(codec)),
        None => "bluetooth".to_string(),
    };
    if rebuilt {
        // Both findings, in the order the samples meet them: what rebuilt the
        // stream, then what carries what is left of it. A link named on its own
        // here read as "the codec is the only loss", which is the overstatement
        // that put a resample behind a yellow badge.
        format!("{glyph} {word} \u{2192} {link}")
    } else {
        // A clean stream adds nothing: the link is the whole finding, and this
        // is the wording that was on screen before the two were separated.
        format!("{glyph} {link}")
    }
}

/// A bluez codec id as a listener would recognise it: `aptx_hd` -> `aptX HD`.
///
/// The known ids are spelled the way their makers write them; anything else -
/// a codec added to the sound server after this was written - falls back to the
/// raw id tidied up, so a new codec is named rather than hidden.
pub(crate) fn codec_label(raw: &str) -> String {
    match raw {
        "sbc" => "SBC".to_string(),
        "sbc_xq" => "SBC XQ".to_string(),
        "aac" => "AAC".to_string(),
        "aptx" => "aptX".to_string(),
        "aptx_hd" => "aptX HD".to_string(),
        "aptx_ll" => "aptX LL".to_string(),
        "aptx_adaptive" => "aptX Adaptive".to_string(),
        "ldac" => "LDAC".to_string(),
        "lc3" => "LC3".to_string(),
        "faststream" => "FastStream".to_string(),
        other => other.replace('_', " ").to_uppercase(),
    }
}

/// A rough quality ranking of the A2DP codecs, higher being better, used to
/// decide whether the active Bluetooth codec is the best the device offers.
///
/// Ordered by the fidelity each carries at its usual bitrate. Some pairs are a
/// judgement call - AAC's quality depends on the encoder, and SBC-XQ is a
/// high-bitpool SBC that beats baseline SBC even though the sound server ranks
/// it below - so this is priel's own order, not the server's profile priority.
/// An unknown codec ranks 0, so a codec added after this was written never
/// displaces a known one as "best".
pub(crate) fn codec_rank(id: &str) -> u32 {
    match priel_player::graph::canonical_codec(id).as_str() {
        "ldac" => 90,
        "aptx_adaptive" => 85,
        "aptx_hd" => 80,
        "lc3" => 70,
        "aptx" => 60,
        "aac" => 50,
        "sbc_xq" => 40,
        "sbc" => 30,
        _ => 0,
    }
}

/// The colour that goes with a grade. Never the only carrier of a meaning: the
/// glyph in front of each word says the same thing on a monochrome terminal.
///
/// `bt_improvable` colours a link by whether anything can be done about it:
/// yellow on the best codec the device offers (an accepted, inherent limit, like
/// a level change), red when a better one is available or cannot be told
/// (actionable). Green stays reserved for bit-perfect.
///
/// **A rebuilt sample stream is red whatever carries it.** The link is graded
/// only where the stream above it is intact: a resample under a Bluetooth link
/// is still a resample, and colouring it by the codec's standing reported the
/// smaller of two findings - the one nothing can be done about - as though it
/// were the whole of the answer.
fn verdict_colour(verdict: Verdict, bt_improvable: Option<bool>, t: &Theme) -> Color {
    match verdict.fidelity {
        Fidelity::Unknown => t.verdict_unknown,
        // Checked before the link, and this is the whole of the ordering rule.
        Fidelity::Altered(Alteration::Resampled | Alteration::Truncated) => t.verdict_altered,
        // On the best codec the device has, a link is as good as it gets -
        // yellow. On a lesser one, or when priel cannot tell, red.
        _ if verdict.link.is_some() => {
            if bt_improvable == Some(false) {
                t.verdict_near
            } else {
                t.verdict_altered
            }
        }
        Fidelity::BitPerfect => t.verdict_clean,
        // Every level change, whichever stage made it and whichever grade it
        // arrived under.
        Fidelity::NearBitPerfect(_) | Fidelity::Altered(_) => t.verdict_near,
    }
}

/// One level as the report writes it: the unit it was set in, and - only where
/// something was actually multiplied in software - what it cost.
///
/// The decibel figure is the one that compares between stages, and the bits are
/// the answer to "how much did I lose", by the one-bit-per-6-dB rule the README
/// records. Below one bit the count is dropped rather than printed as zero,
/// which reads as a finding when it is the absence of one.
fn level_words(gain: f64) -> String {
    level_words_with(gain, &fmt_pct(gain))
}

/// [`level_words`] for a sink, whose figures come straight from a `PipeWire`
/// node in the linear scale: the percentage is the one a mixer shows (the cube
/// root of the gain), while the decibel loss and bit cost stay measured from
/// the linear gain the samples were actually multiplied by.
fn sink_level_words(gain: f64) -> String {
    level_words_with(gain, &mixer_pct(gain))
}

/// The shared body of the two above: a percentage - already formatted, because
/// the sink shows a different one from the rest - then the decibel loss and bit
/// cost the linear gain carries. Below one bit the count is dropped rather than
/// printed as zero, which reads as a finding when it is the absence of one.
fn level_words_with(gain: f64, pct: &str) -> String {
    if (gain - 1.0).abs() <= f64::EPSILON {
        return "100%".to_string();
    }
    let mut out = format!("{pct}  {:.0} dB", SinkStage::db(gain));
    let bits = SinkStage::bits_lost(gain);
    if bits > 0 {
        let _ = write!(out, "  ~{bits} bits");
    }
    out
}

/// A 0-to-1 fraction as a percentage, with a decimal only where it carries
/// something. This is the plain linear figure; [`mixer_pct`] is the one a mixer
/// shows.
fn fmt_pct(gain: f64) -> String {
    let pct = gain * 100.0;
    if (pct - pct.round()).abs() < 0.05 {
        format!("{pct:.0}%")
    } else {
        format!("{pct:.1}%")
    }
}

/// A sink's linear gain as the percentage a mixer shows.
///
/// `PipeWire` stores a sink's volume as a linear amplitude, but every desktop
/// mixer - KDE, wpctl, `PulseAudio` - shows the cube root of it, the perceptual
/// curve a slider moves along. So a slider left at 50% sits at 0.125 in the
/// node, and reading that back out to print "12.5%" is a figure no mixer shows
/// and does not match the desktop. The cube root, "50%", is the number the
/// listener actually set. Keep the cube root here: the raw value still drives
/// the decibel loss, so this only changes what the reader is shown, not the
/// grade.
fn mixer_pct(gain: f64) -> String {
    fmt_pct(gain.cbrt())
}

/// priel's own volume, which is a percentage already.
pub(crate) fn own_volume_words(volume_pct: f64) -> String {
    level_words(volume_pct / 100.0)
}

/// The sound server's level for priel's own stream.
pub(crate) fn stream_volume_words(s: &priel_player::PlaybackStatus) -> String {
    match s.stream_volume() {
        StreamVolume::Absent => "none in this chain".to_string(),
        StreamVolume::Unread => "unknown".to_string(),
        StreamVolume::Read(pct) => level_words(pct / 100.0),
    }
}

/// The sound server's level on the sink everything is mixed into.
///
/// The figure shown is the one a mixer shows - the number the listener set, on
/// the cube-root curve every desktop mixer uses (see [`mixer_pct`]) - and a loss
/// is only ever quoted where something on *this* machine is applying it. A level
/// the headphones took costs nothing here, and quoting decibels against it would
/// invent a fault; showing nothing at all would hide a level that was plainly
/// set.
///
/// Takes the stage rather than the reading, because judging it needs a fact the
/// reading does not carry - see [`PlaybackStatus::sink_stage`].
///
/// [`PlaybackStatus::sink_stage`]: priel_player::PlaybackStatus::sink_stage
pub(crate) fn sink_volume_words(stage: SinkStage) -> String {
    match stage {
        SinkStage::Absent => "none in this chain".to_string(),
        SinkStage::Unread => "unknown".to_string(),
        SinkStage::Unity => "100%".to_string(),
        SinkStage::Silenced => "muted".to_string(),
        SinkStage::InSoftware { gain } => sink_level_words(gain),
        SinkStage::AtTheDevice { set } => mixer_pct(set),
    }
}

/// What the sink's level is doing to the audio, in plain terms, where that is
/// worth saying.
///
/// The whole finding in a sentence, and the words are chosen so anyone can read
/// them: what matters to a listener is whether the audio samples are being
/// changed and what they can do about it, not the names of the fields it was
/// read from.
///
/// The software arm carries the remedy, because there is one and it is not
/// obvious: a sink at less than 100% costs bits that a level set further down
/// the chain - on the amplifier, or on a DAC's own dial - does not. That is the
/// difference between a control that rebuilds every sample and one that does
/// not, and it is the single most useful thing this report can tell someone
/// chasing a bit-perfect chain.
///
/// **Lines, not a line**, and broken to fit rather than left to the box. This
/// was one long string in the report's right-hand column, where the readings
/// live, and the report clips rather than wrapping - so on a real machine it ran
/// off the edge and stopped at "or". Prose gets rows of its own here, the same
/// way [`DeviceHolder::lines`](priel_player::graph::DeviceHolder::lines) and
/// [`RateAdvice::lines`](priel_player::graph::RateAdvice::lines) already do.
pub(crate) fn sink_volume_note(stage: SinkStage) -> Vec<String> {
    match stage {
        SinkStage::InSoftware { .. } => vec![
            "The sound server is applying this level to the samples".to_string(),
            "themselves. Setting the sink to 100% and using a level".to_string(),
            "further down the chain - the amplifier, or the DAC's own".to_string(),
            "dial - costs nothing.".to_string(),
        ],
        SinkStage::AtTheDevice { .. } => vec![
            "The samples leaving this machine are untouched: the level".to_string(),
            "was sent to the device, which applies it itself.".to_string(),
        ],
        SinkStage::Silenced => vec!["The sound server is silencing the audio.".to_string()],
        SinkStage::Absent | SinkStage::Unread | SinkStage::Unity => Vec::new(),
    }
}

/// What priel is handing to the audio server.
///
/// Labelled `OUT`, not `DAC`, on purpose: mpv's `audio-out-params` describe the
/// format written to the audio API, which is what the server accepted from us -
/// not the rate the hardware is clocked at. `PipeWire` can accept 44.1 kHz and
/// resample it into a 48 kHz graph without mpv ever seeing it. Showing the real
/// device rate means reading the graph, which is a separate piece of work.
/// Is any output actually open?
///
/// Asked by both the device readout and the access line, so the report cannot
/// say `OUT —` and name an access mode in the same breath. The player owns the
/// question, so both of them read the same answer as the volume stages do.
fn has_output(s: &priel_player::PlaybackStatus) -> bool {
    s.output_is_open()
}

fn dac_badge(s: &priel_player::PlaybackStatus) -> String {
    format!(" {}", device_readout(s))
}

/// What is being played into, in the same words on the row and in the report.
pub(crate) fn device_readout(s: &priel_player::PlaybackStatus) -> String {
    if !has_output(s) {
        return "OUT —".into();
    }
    let (rate_hz, format) = s.effective_output();
    // `DAC` only when the numbers came from the ALSA device itself. Otherwise
    // this is what the audio server accepted from us, which it may yet resample.
    let label = if s.verdict_is_from_hardware() {
        "DAC"
    } else {
        "OUT"
    };
    let fmt = if format.is_empty() {
        "?".to_string()
    } else {
        format.to_uppercase()
    };
    let rate = if rate_hz > 0 {
        fmt_khz(rate_hz)
    } else {
        "?".to_string()
    };
    // No leading space, exactly as the `OUT —` case above returns none: the
    // callers add their own. One branch that padded itself and one that did not
    // moved the whole bottom row - and every hit box on it - one cell right the
    // moment an output opened.
    format!("{label} {fmt} · {rate}")
}

/// How the output device is being held.
///
/// A separate function rather than a condition inside [`device_readout`],
/// because the judgement is the player's and this only names it.
///
/// **Every state is named, including the ordinary shared one.** Leaving the
/// default silent made it a thing you had to know the absence of: a listener
/// who saw no word for it could not tell a shared device from a version that
/// did not report access at all.
///
/// It reads in the report rather than on the bottom row, because it is a
/// session-long setting rather than something that changes per track - and the
/// row it used to sit on had no width left to spare.
pub(crate) fn access_words(s: &priel_player::PlaybackStatus) -> String {
    // `OUT —` already says there is no output; naming an access mode beside it
    // would claim priel holds a device it does not hold. Both lines ask
    // `has_output`, so they cannot contradict each other.
    if !has_output(s) {
        return "nothing open".to_string();
    }
    match s.access {
        OutputAccess::Shared => "shared".to_string(),
        OutputAccess::Exclusive => "exclusive".to_string(),
        OutputAccess::Refused => "shared - exclusive was refused".to_string(),
    }
}

fn short_quality(q: &str) -> String {
    let u = q.to_uppercase();
    if u.contains("HI_RES") || u.contains("HIRES") {
        "HI-RES".into()
    } else if u.contains("LOSSLESS") {
        "LOSSLESS".into()
    } else if u.is_empty() {
        String::new()
    } else {
        u
    }
}

/// A column of exactly `n` cells: cut to fit, then padded out to the full width.
///
/// `format!("{:<n$}")` cannot do this. It pads to a *character* count, so a CJK
/// title of sixteen characters was thirty-two cells wide and then had sixteen
/// spaces added after it - forty-eight cells in a thirty-two cell column, with
/// every column to its right pushed off the grid.
fn field(s: &str, n: usize) -> String {
    let mut out = trunc(s, n);
    for _ in cells(&out)..n {
        out.push(' ');
    }
    out
}

/// Cut `s` down to at most `n` display cells, marking the cut with an ellipsis.
///
/// Cells, not characters: a wide glyph paints two of them and a combining mark
/// paints none, so a character count is not a width. Measured with
/// `unicode-width`, which is the crate ratatui measures `Span::width` with, so
/// what this reserves and what the renderer paints cannot disagree.
///
/// A wide glyph straddling the last cell is dropped rather than half-drawn, so
/// the result is occasionally one cell short of `n`. Never longer.
fn trunc(s: &str, n: usize) -> String {
    // A field with no room holds nothing. Returning the ellipsis alone made the
    // result one cell wider than the field it was asked to fit, which on a
    // narrow picker pushed the column beside it along.
    if n == 0 {
        return String::new();
    }
    if cells(s) <= n {
        return s.to_string();
    }
    // One cell is spoken for by the ellipsis that says the rest was cut.
    let budget = n - 1;
    let mut used = 0;
    let mut out = String::with_capacity(s.len().min(n * 4));
    for c in s.chars() {
        let w = UnicodeWidthChar::width(c).unwrap_or(0);
        if used + w > budget {
            break;
        }
        used += w;
        out.push(c);
    }
    out.push('…');
    out
}

/// Cut `s` down to its last `n` display cells, marking the cut at the front.
///
/// The mirror of `trunc`, for a field whose end is the part that matters: a
/// query being typed, where a cut from the back takes the caret and the letters
/// that were just entered.
fn trunc_start(s: &str, n: usize) -> String {
    if n == 0 {
        return String::new();
    }
    if cells(s) <= n {
        return s.to_string();
    }
    // One cell is spoken for by the ellipsis that says the rest was cut.
    let budget = n - 1;
    let mut used = 0;
    let mut start = s.len();
    for (i, c) in s.char_indices().rev() {
        let w = UnicodeWidthChar::width(c).unwrap_or(0);
        if used + w > budget {
            break;
        }
        used += w;
        start = i;
    }
    format!("…{}", &s[start..])
}

/// How many cells a string paints, the way ratatui measures it to draw it.
fn cells(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// Sample rates the way the people who care about them write them.
///
/// 44100 is "44.1 kHz", not "44 kHz": the 44.1 and 48 kHz families are the whole
/// distinction a bit-perfect chain turns on, and truncating the decimal away
/// makes 44.1 and 48 look like neighbours rather than different worlds.
pub(crate) fn fmt_khz(hz: u32) -> String {
    if hz == 0 {
        return "?".to_string();
    }
    format!("{} kHz", khz(hz))
}

/// Several rates the same way, with the unit said once at the end.
///
/// A permitted-rate list runs to ten entries, and repeating " kHz" after each
/// of them pushes the row past the box it is drawn in without adding a thing.
/// The decimal is what matters and it is kept.
pub(crate) fn fmt_khz_list(rates_hz: &[u32]) -> String {
    if rates_hz.is_empty() {
        return String::new();
    }
    let joined: Vec<String> = rates_hz.iter().copied().map(khz).collect();
    format!("{} kHz", joined.join(" / "))
}

/// The number by itself, so the single and the list cannot disagree about it.
fn khz(hz: u32) -> String {
    if hz.is_multiple_of(1000) {
        (hz / 1000).to_string()
    } else {
        format!("{:.1}", f64::from(hz) / 1000.0)
    }
}

fn fmt_dur(secs: u32) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

fn fmt_hms(secs: u32) -> String {
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ControlBar, FOCUS_HINT, HELP_LEFT, HELP_RIGHT, HINTS, HINTS_ESSENTIAL, OVERLAY_MARGIN,
        OVERLAY_MEDIUM, OVERLAY_NARROW, OVERLAY_WIDE, QUEUE_COLS, QUEUE_ROWS_PER_ENTRY,
        VERSION_TAG, WIDE_COLS, codec_label, hint_width, overlay_width, push_hints, render,
        verdict_colour, verdict_words,
    };
    use crate::app::{App, Click, CoverMode, Focus, GraphRowKind, Hit, Mode, View};
    use crate::cli::ThemeName;
    use crate::theme::Theme;
    use crate::worker::{FromWorker, ToWorker};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use priel_core::{Playlist, Track};
    use priel_player::OutputAccess;
    use priel_player::graph::{
        AudioGraph, ClockRates, DeviceHolder, GraphError, GraphNode, HeldDevice, NodeRole,
        SinkLevels, SinkVolume,
    };
    use priel_player::{Alteration, Evidence, Fidelity, Link, Verdict};
    use ratatui::layout::Rect;
    use ratatui::style::Color;
    use ratatui::style::Style;
    use ratatui::text::Span;
    use ratatui::{Terminal, backend::TestBackend};
    use std::sync::mpsc::{Receiver, Sender};

    /// Holds the worker channel ends alongside the app: dropping them would
    /// disconnect the channels mid-test.
    struct Screen {
        app: App,
        to_app: Sender<FromWorker>,
        #[allow(dead_code, reason = "held to keep the worker channels alive")]
        from_app: Receiver<ToWorker>,
    }

    /// A renderable app backed by a silent player and a rigged worker. The
    /// channel ends are held so they do not disconnect mid-test.
    fn screen() -> Screen {
        let (app, to_app, from_app) = App::rigged();
        Screen {
            app,
            to_app,
            from_app,
        }
    }

    fn track(id: u64, title: &str) -> Track {
        Track {
            id,
            title: title.into(),
            artist: "Artist".into(),
            album: "Album".into(),
            duration_secs: 245,
            quality: "HI-RES".into(),
            ..Track::default()
        }
    }

    /// Which row of a frame `h` rows tall each part of the bottom block is on.
    ///
    /// Counted from the bottom, because that is what the block is anchored to.
    /// Named here rather than spelled `h - 2` at each call site: the block has
    /// moved twice now, and both times every hard-coded offset in these tests
    /// had to be hunted down and re-derived. One place to change.
    ///
    /// ```text
    ///   h-6  ┌ Now playing ──────────┐
    ///   h-5  │ ▶ ♡ Title — Artist    │
    ///   h-4  │ 1:01 ███░░░░░░░  4:05 │
    ///   h-3  │ OUT — ✓ bit-perfect   │
    ///   h-2  └───────────────────────┘
    ///   h-1   [space] pause  …  [q] quit
    /// ```
    mod block {
        pub const fn title(h: u16) -> usize {
            (h as usize).saturating_sub(5)
        }
        pub const fn bar(h: u16) -> usize {
            (h as usize).saturating_sub(4)
        }
        pub const fn readout(h: u16) -> usize {
            (h as usize).saturating_sub(3)
        }
        pub const fn keys(h: u16) -> usize {
            (h as usize).saturating_sub(1)
        }
        /// The box's own top border, and so the row after the list's bottom one.
        pub const fn top(h: u16) -> usize {
            (h as usize).saturating_sub(6)
        }
    }

    /// Which screen column a substring was painted at, counting cells.
    ///
    /// `str::find` answers in bytes, and every box border on the way to the
    /// thing being measured is three of them - so a byte offset is not a column
    /// and comparing two of them across widths silently compares nothing.
    fn col_of(line: &str, needle: &str) -> usize {
        line.find(needle).map_or_else(
            || panic!("{needle:?} is not on the line: {line:?}"),
            |b| line[..b].chars().count(),
        )
    }

    /// Render one frame and return it as plain text lines.
    fn draw(app: &mut App, w: u16, h: u16) -> Vec<String> {
        let mut term = Terminal::new(TestBackend::new(w, h)).expect("backend");
        term.draw(|f| render(f, app)).expect("render");
        let buf = term.backend().buffer().clone();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    fn text(app: &mut App, w: u16, h: u16) -> String {
        draw(app, w, h).join("\n")
    }

    fn row(width: u16) -> Rect {
        Rect {
            x: 0,
            y: 0,
            width,
            height: 1,
        }
    }

    /// Render a frame and return the cells the control's hit box covers.
    ///
    /// The one assertion every clickable control owes: what was painted and what
    /// is clickable are the same cells. Comparing the two by eye in a frame dump
    /// is exactly the check that has been missed before.
    fn painted(app: &mut App, w: u16, h: u16, wanted: Hit) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).expect("backend");
        term.draw(|f| render(f, app)).expect("render");
        let rect = app
            .hits
            .iter()
            .find(|(_, h)| *h == wanted)
            .map_or_else(|| panic!("{wanted:?} has no hit box"), |(r, _)| *r);
        let buf = term.backend().buffer().clone();
        (rect.x..rect.x.saturating_add(rect.width))
            .map(|x| buf[(x, rect.y)].symbol().to_string())
            .collect()
    }

    /// The same, for a `Hit` that legitimately appears more than once - the
    /// report is opened both by the verdict badge and by its own key hint.
    fn painted_all(app: &mut App, w: u16, h: u16, wanted: Hit) -> Vec<String> {
        let mut term = Terminal::new(TestBackend::new(w, h)).expect("backend");
        term.draw(|f| render(f, app)).expect("render");
        let buf = term.backend().buffer().clone();
        app.hits
            .iter()
            .filter(|(_, h)| *h == wanted)
            .map(|(r, _)| {
                (r.x..r.x.saturating_add(r.width))
                    .map(|x| buf[(x, r.y)].symbol().to_string())
                    .collect()
            })
            .collect()
    }

    /// Render a frame and return the cells `progress_rect` covers.
    ///
    /// The bar is the one rect a click is measured *within* rather than merely
    /// dispatched from, so the rect drifting off what was painted is a seek to
    /// the wrong second - and nothing on screen says so.
    fn painted_bar(app: &mut App, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).expect("backend");
        term.draw(|f| render(f, app)).expect("render");
        let r = app.progress_rect;
        let buf = term.backend().buffer().clone();
        (r.x..r.x.saturating_add(r.width))
            .map(|x| buf[(x, r.y)].symbol().to_string())
            .collect()
    }

    /// Press a control the way a user would: on its own hit box.
    fn click_hit(app: &mut App, wanted: Hit) {
        let rect = app
            .hits
            .iter()
            .find(|(_, h)| *h == wanted)
            .map_or_else(|| panic!("{wanted:?} has no hit box"), |(r, _)| *r);
        app.on_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: rect.x,
            row: rect.y,
            modifiers: crossterm::event::KeyModifiers::NONE,
        });
    }

    #[test]
    fn hit_boxes_tile_the_row_without_gaps_or_overlap() {
        // Goal: the hit box of every control must start exactly where the
        // previous span ended. A gap or overlap here is a click landing on the
        // wrong control, which is invisible in a screenshot.
        let mut bar = ControlBar::new(row(80));
        bar.button(" a ", Hit::Prev, Theme::default().control());
        bar.label("--", Style::default());
        bar.button(" bb ", Hit::Next, Theme::default().control());

        assert_eq!(bar.hits.len(), 2);
        assert_eq!(bar.hits[0].0.x, 0);
        assert_eq!(bar.hits[0].0.width, 3);
        // 3 for the first button + 2 for the label.
        assert_eq!(bar.hits[1].0.x, 5);
        assert_eq!(bar.hits[1].0.width, 4);
    }

    #[test]
    fn wide_glyphs_are_measured_by_render_width_not_char_count() {
        // Goal: the transport glyphs are multi-cell. Counting chars would place
        // every later control one cell left per glyph, so clicks would drift.
        // `Span::width` is what ratatui itself draws with, so they cannot drift.
        let mut bar = ControlBar::new(row(80));
        bar.button(" |◁ ", Hit::Prev, Theme::default().control());
        bar.button(" ▷| ", Hit::Next, Theme::default().control());

        let first = bar.hits[0].0;
        let second = bar.hits[1].0;
        assert!(
            first.width >= 3,
            "a padded glyph occupies at least its two spaces plus one cell"
        );
        assert_eq!(
            second.x,
            first.x + first.width,
            "the second control must start where the first ended"
        );
    }

    #[test]
    fn hint_width_matches_what_is_rendered() {
        // Goal: the fitting logic reserves space using hint_width, so if that
        // disagrees with the spans push_hint emits, the row silently overflows
        // and the essential hints fall off the edge again.
        for h in HINTS.iter().chain(HINTS_ESSENTIAL) {
            let mut bar = ControlBar::new(row(200));
            super::push_hint(&mut bar, h, &Theme::default());
            let rendered: usize = bar.spans.iter().map(ratatui::text::Span::width).sum();
            assert_eq!(
                u16::try_from(rendered).unwrap(),
                hint_width(h),
                "hint {:?} measures differently than it renders",
                h.label
            );
        }
    }

    #[test]
    fn the_escape_hatches_survive_a_narrow_row() {
        // Goal: quit and help must be reachable at any width. They are reserved
        // for, so optional hints get dropped before they do.
        for width in [24u16, 40, 60, 80, 120, 200] {
            let mut bar = ControlBar::new(row(width));
            push_hints(&mut bar, &Theme::default(), true);
            let text: String = bar.spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(
                text.contains("quit") && text.contains("keys"),
                "width {width} dropped an escape hatch: {text:?}"
            );
            let drawn: usize = bar.spans.iter().map(ratatui::text::Span::width).sum();
            assert!(
                drawn <= width as usize,
                "width {width} overflowed: {text:?}"
            );
        }
    }

    #[test]
    fn every_hint_key_is_clickable() {
        // Goal: the reference doubles as the mouse strip, so each key glyph must
        // register a hit box - that is why there is no separate quit button.
        let mut bar = ControlBar::new(row(200));
        push_hints(&mut bar, &Theme::default(), true);
        let keys: usize = HINTS
            .iter()
            .chain(std::iter::once(&FOCUS_HINT))
            .chain(HINTS_ESSENTIAL)
            .map(|h| h.keys.len())
            .sum();
        assert_eq!(bar.hits.len(), keys);
    }

    #[test]
    fn controls_past_the_right_edge_are_not_clickable() {
        // Goal: on a narrow terminal a control that was never painted must not
        // still swallow clicks at a position it does not occupy.
        let mut bar = ControlBar::new(row(4));
        bar.button(" aaaa ", Hit::Prev, Theme::default().control());
        bar.button(" bbbb ", Hit::Next, Theme::default().control());
        assert_eq!(bar.hits.len(), 1, "only the control inside the row counts");
        assert_eq!(bar.hits[0].1, Hit::Prev);
    }

    // ---- whole-frame rendering ----

    #[test]
    fn the_favorites_view_shows_rows_with_metadata() {
        // Goal: one real frame through the renderer. Track text, quality badge
        // and duration all have to reach the screen.
        let mut sc = screen();
        sc.app.favorites = vec![track(1, "Blue in Green")];
        let out = text(&mut sc.app, 120, 12);
        assert!(out.contains("Blue in Green"), "{out}");
        assert!(out.contains("Artist"), "{out}");
        assert!(out.contains("HI-RES"), "{out}");
        assert!(out.contains("4:05"), "245s should render as 4:05: {out}");
        assert!(out.contains("Favorites"), "{out}");
    }

    /// The backing of every cell of one list row, read out of a real frame.
    ///
    /// A stripe is a background and nothing else, so it is invisible in a text
    /// dump: the only way to see it is to read the cells' `bg` back, and the
    /// only way to see that it lines up with the row is to read every one of
    /// them rather than a sample.
    fn row_backing(app: &mut App, w: u16, h: u16, visible_row: usize) -> Vec<Color> {
        let mut term = Terminal::new(TestBackend::new(w, h)).expect("backend");
        term.draw(|f| render(f, app)).expect("render");
        let inner = app.list_inner;
        let y = inner.y + u16::try_from(visible_row).expect("a row inside a u16 frame");
        let buf = term.backend().buffer().clone();
        (inner.x..inner.x.saturating_add(inner.width))
            .map(|x| buf[(x, y)].bg)
            .collect()
    }

    /// The one backing every cell of a row carries, or a panic naming the row
    /// that came out ragged. A stripe painting a different number of cells from
    /// the row it backs is exactly the defect this catches.
    fn one_backing(app: &mut App, w: u16, h: u16, visible_row: usize) -> Color {
        let cells = row_backing(app, w, h, visible_row);
        let first = *cells.first().expect("a row of at least one cell");
        assert!(
            cells.iter().all(|c| *c == first),
            "row {visible_row} at {w}x{h} is backed by {cells:?}, not one colour"
        );
        first
    }

    /// A list of `n` tracks in favourites, ready to render.
    fn listing(n: u64) -> Screen {
        let mut sc = screen();
        sc.app.favorites = (1..=n).map(|i| track(i, &format!("Track {i}"))).collect();
        sc
    }

    #[test]
    fn every_other_row_of_a_list_is_backed_by_the_stripe() {
        // Goal: a track row can be two hundred cells wide, and an eye that
        // starts at the title and ends at the duration has nothing to hold on
        // to in between. The stripe is that hold: rows alternate between the
        // surface and a backing a whisper away from it.
        //
        // Method: read the backings out of a real frame rather than the source.
        // The selection sits on the first row, so the check starts below it.
        let mut sc = listing(6);
        let t = sc.app.theme();
        for r in 1..6 {
            let want = if r % 2 == 1 {
                t.stripe_bg
            } else {
                t.background
            };
            assert_eq!(
                one_backing(&mut sc.app, 120, 17, r),
                want,
                "row {r} is not the backing its place in the list calls for"
            );
        }
    }

    #[test]
    fn the_stripe_fills_the_row_and_stops_at_the_border() {
        // Goal: stage 1 made a row fill its width in cells exactly. A stripe
        // that paints a different number of cells than the row occupies shows
        // as a ragged edge down the list, and it would only ever show at one
        // width - so this measures every cell of a striped row at five, from
        // the narrowest layout to the widest.
        let mut sc = listing(6);
        let t = sc.app.theme();
        for (w, h) in [(60, 20), (80, 24), (119, 30), (120, 30), (200, 40)] {
            let cells = row_backing(&mut sc.app, w, h, 1);
            assert_eq!(
                cells.len(),
                sc.app.list_inner.width as usize,
                "the stripe covers {} cells of a {}-cell row at {w}x{h}",
                cells.len(),
                sc.app.list_inner.width
            );
            assert!(
                cells.iter().all(|c| *c == t.stripe_bg),
                "the stripe is ragged at {w}x{h}: {cells:?}"
            );
        }
    }

    #[test]
    fn the_border_beside_a_striped_row_stays_the_surface() {
        // Goal: the other half of the same guard. A stripe that ran one cell
        // wide would paint over the box's own border, and reading only the
        // inner cells would never show it.
        let mut sc = listing(6);
        let t = sc.app.theme();
        let mut term = Terminal::new(TestBackend::new(80, 24)).expect("backend");
        term.draw(|f| render(f, &mut sc.app)).expect("render");
        let inner = sc.app.list_inner;
        let buf = term.backend().buffer().clone();
        let y = inner.y + 1;
        assert_eq!(buf[(inner.x - 1, y)].bg, t.background, "left border");
        assert_eq!(buf[(inner.x + inner.width, y)].bg, t.background, "right");
    }

    #[test]
    fn a_selected_row_reads_as_selected_even_where_a_stripe_falls() {
        // Goal: the row the cursor is on and the row a stripe falls on are
        // independent, and when they coincide the cursor has to win outright.
        // A selection tinted by the stripe underneath it would be a fourth
        // backing nobody chose. Method: put the cursor on a striped row.
        let mut sc = listing(6);
        sc.app.selected = 3;
        let t = sc.app.theme();
        assert_eq!(one_backing(&mut sc.app, 120, 15, 3), t.selection_bg);
    }

    #[test]
    fn the_playing_row_keeps_the_stripe_it_falls_on() {
        // Goal: the other half of the precedence. The row in the speakers says
        // so with a foreground and a `♪`, not with a backing of its own, so it
        // takes whichever backing its place in the list gives it - and stays
        // identifiable either way. Method: play a striped row that the cursor
        // is not on.
        let mut sc = listing(6);
        sc.app.now_playing = Some(track(4, "Track 4"));
        sc.app.selected = 0;
        let t = sc.app.theme();
        assert_eq!(one_backing(&mut sc.app, 120, 15, 3), t.stripe_bg);
        assert_eq!(one_backing(&mut sc.app, 120, 15, 2), t.background);
        let out = text(&mut sc.app, 120, 15);
        assert!(out.contains("♪ ♡ Track 4"), "{out}");
    }

    #[test]
    fn the_row_that_is_both_playing_and_selected_reads_as_selected() {
        // Goal: the two states meet on one row whenever you press play and
        // leave the cursor where it was, which is the ordinary way to start a
        // track. The cursor has to win there too, or the row you are pointing
        // at stops looking pointed at for as long as it plays. Method: put
        // both on the same striped row and read the backing back.
        let mut sc = listing(6);
        sc.app.now_playing = Some(track(4, "Track 4"));
        sc.app.selected = 3;
        let t = sc.app.theme();
        assert_eq!(one_backing(&mut sc.app, 120, 15, 3), t.selection_bg);
    }

    #[test]
    fn the_stripe_belongs_to_the_track_and_not_to_the_screen_row() {
        // Goal: striping by screen row would repaint every row of the list on
        // a one-row scroll, which reads as the whole list flickering rather
        // than as movement. The stripe is a property of where a track sits in
        // the list, so a track keeps its own backing as the window moves over
        // it. Method: scroll one row and follow the same track.
        let mut sc = listing(40);
        let t = sc.app.theme();
        assert_eq!(one_backing(&mut sc.app, 120, 15, 1), t.stripe_bg);
        // One row past the last one on screen, which moves the window by one.
        sc.app.selected = sc.app.list_inner.height as usize;
        let mut term = Terminal::new(TestBackend::new(120, 15)).expect("backend");
        term.draw(|f| render(f, &mut sc.app)).expect("render");
        assert_eq!(
            sc.app.list_offset, 1,
            "the window should have moved one row"
        );
        // The second track was the striped row above; it is the topmost one
        // now, and it keeps the stripe it had.
        assert_eq!(one_backing(&mut sc.app, 120, 15, 0), t.stripe_bg);
    }

    #[test]
    fn the_palette_that_declines_a_stripe_draws_none() {
        // Goal: `terminal` cannot see the surface it is painting on, so it
        // takes no stripe - and that has to be true of the frame, not only of
        // the palette. Method: choose it the way a user does - a click on its
        // row of the picker - then read the backings back: every row alike, and
        // none of them pinned to a value of priel's own.
        let mut sc = listing(6);
        sc.app.mode = Mode::Themes;
        draw(&mut sc.app, 100, 20);
        let (rect, _) = sc
            .app
            .theme_rows
            .iter()
            .copied()
            .find(|(_, n)| *n == ThemeName::Terminal)
            .expect("the picker offers the terminal palette");
        sc.app.on_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: rect.x,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(sc.app.theme_name(), ThemeName::Terminal);
        for r in 0..4 {
            assert_eq!(
                one_backing(&mut sc.app, 120, 15, r + 1),
                Color::Reset,
                "row {r} under the terminal palette carries a backing of its own"
            );
        }
    }

    #[test]
    fn the_playlists_view_shows_counts_and_a_running_time() {
        // Goal: playlists render differently from tracks - count plus a h:mm:ss
        // total rather than artist and quality.
        let mut sc = screen();
        sc.app.playlists = vec![Playlist {
            uuid: "u".into(),
            title: "Evening".into(),
            num_tracks: 12,
            duration_secs: 3725,
        }];
        sc.app.view = View::Playlists;
        let out = text(&mut sc.app, 120, 12);
        assert!(out.contains("Evening"), "{out}");
        assert!(out.contains("12"), "{out}");
        assert!(out.contains("1:02:05"), "hours format: {out}");
    }

    #[test]
    fn the_mixes_view_shows_what_each_mix_was_built_from() {
        // Goal: a mix row cannot show what a playlist row shows - the wire
        // carries no track count and no duration for one - so it has to spend
        // that width on the subtitle instead. A row that printed a count here
        // would be printing a number nobody sent.
        let mut sc = screen();
        sc.app.mixes = vec![priel_core::Mix {
            id: "0007a".into(),
            title: "My Mix 1".into(),
            subtitle: "Miles Davis, Bill Evans".into(),
        }];
        sc.app.view = View::Mixes;
        let out = text(&mut sc.app, 120, 12);
        assert!(out.contains("My Mix 1"), "{out}");
        assert!(out.contains("Miles Davis, Bill Evans"), "{out}");
        assert!(out.contains("Mixes"), "the heading names the view: {out}");
        assert!(
            !out.contains("tracks"),
            "there is no count to show, so none is claimed: {out}"
        );
    }

    /// The one backing every cell of a control's hit box carries, or a panic
    /// naming the control that came out in two colours.
    fn painted_backing(app: &mut App, w: u16, h: u16, wanted: Hit) -> Color {
        let mut term = Terminal::new(TestBackend::new(w, h)).expect("backend");
        term.draw(|f| render(f, app)).expect("render");
        let rect = app
            .hits
            .iter()
            .find(|(_, h)| *h == wanted)
            .map_or_else(|| panic!("{wanted:?} has no hit box"), |(r, _)| *r);
        let buf = term.backend().buffer().clone();
        let cells: Vec<Color> = (rect.x..rect.x.saturating_add(rect.width))
            .map(|x| buf[(x, rect.y)].bg)
            .collect();
        let first = *cells.first().expect("a control of at least one cell");
        assert!(
            cells.iter().all(|c| *c == first),
            "{wanted:?} is backed by {cells:?}, not one colour"
        );
        first
    }

    #[test]
    fn each_tab_carries_a_backing_and_the_one_you_are_on_is_lifted_out_of_it() {
        // Goal: the tab strip is where "you are here" is read, and it said so
        // with a colour on the active tab and nothing at all behind the other
        // three - so the state was carried by the text of the idle tabs rather
        // than by the strip. Now every tab has a backing: the three you are
        // not on sit on the stripe, and the one you are on is lifted off it.
        //
        // Method: read the backings of the tabs' own hit boxes out of a frame,
        // which is the only place the two can be compared as painted.
        let mut sc = screen();
        let t = sc.app.theme();
        assert_eq!(
            painted_backing(&mut sc.app, 120, 12, Hit::View(View::Favorites)),
            t.selection_bg,
            "the tab you are on is not lifted"
        );
        for idle in [View::Playlists, View::Search, View::Mixes] {
            assert_eq!(
                painted_backing(&mut sc.app, 120, 12, Hit::View(idle)),
                t.stripe_bg,
                "{idle:?} is a tab with nothing behind it"
            );
        }
    }

    #[test]
    fn the_lifted_tab_follows_the_view_rather_than_the_first_slot() {
        // Goal: the same guard from the other end. A backing hard-wired to the
        // leftmost tab would pass the test above and be wrong the moment
        // anything moved. Method: change view by clicking a tab, and check the
        // two backings have swapped.
        let mut sc = screen();
        let t = sc.app.theme();
        // A click lands on the hit boxes the last frame registered, so there
        // has to have been one.
        draw(&mut sc.app, 120, 12);
        click_hit(&mut sc.app, Hit::View(View::Playlists));
        assert_eq!(sc.app.view, View::Playlists);
        assert_eq!(
            painted_backing(&mut sc.app, 120, 12, Hit::View(View::Playlists)),
            t.selection_bg
        );
        assert_eq!(
            painted_backing(&mut sc.app, 120, 12, Hit::View(View::Favorites)),
            t.stripe_bg
        );
    }

    #[test]
    fn the_mixes_tab_is_painted_where_a_click_on_it_lands() {
        // Goal: the fourth tab is a control like the other three, and the rule
        // is that what was painted and what is clickable are the same cells.
        let mut sc = screen();
        assert_eq!(
            painted(&mut sc.app, 120, 12, Hit::View(View::Mixes)),
            " 4 Mixes ",
        );
        click_hit(&mut sc.app, Hit::View(View::Mixes));
        assert_eq!(sc.app.view, View::Mixes);
    }

    #[test]
    fn the_reference_offers_a_way_back_that_knows_which_list_it_came_from() {
        // Goal: `Esc` is now the way out of two different drill-downs, so the
        // control in the reference cannot name a destination. Clicking it from
        // inside a mix has to land on the mixes, which is exactly what a hit box
        // hard-wired to the playlists could not do.
        let mut sc = screen();
        sc.app.view = View::MixTracks;
        sc.app.mode = Mode::Help;
        assert_eq!(painted(&mut sc.app, 120, 40, Hit::Back), "Esc");
        click_hit(&mut sc.app, Hit::Back);
        assert_eq!(sc.app.view, View::Mixes);
    }

    #[test]
    fn the_favorites_heading_separates_rows_loaded_from_rows_there_are() {
        // Goal: a list that has paged in its first hundred must not read as the
        // whole library, or the user has no reason to keep scrolling. Both
        // figures are named rather than juxtaposed: `2 of 417` left the reader
        // to work out that the first number is what has arrived and the second
        // is how long the listing is, and `2 of 2` made completeness something
        // to notice rather than something said.
        let mut sc = screen();
        sc.app.favorites = vec![track(1, "One"), track(2, "Two")];
        sc.app.favorites_paging.total = 417;
        let out = text(&mut sc.app, 120, 12);
        assert!(out.contains("2 loaded of 417"), "{out}");

        sc.app.favorites_paging.total = 2;
        let out = text(&mut sc.app, 120, 12);
        assert!(
            out.contains("all 2 loaded"),
            "a complete list says so in words: {out}"
        );
        assert!(
            !out.contains("2 of 2"),
            "and does not also print the pair it replaces: {out}"
        );
    }

    #[test]
    fn every_heading_separates_rows_loaded_from_rows_there_are() {
        // Goal: the same reason as above, on the three views that used to stop
        // at their first page, and in the same words. One grammar for all of
        // them: a reader who has learnt the heading in one view has learnt it
        // everywhere, which five wordings would not give them.
        let mut sc = screen();
        sc.app.view = View::Playlists;
        sc.app.playlists = vec![Playlist {
            uuid: "u".into(),
            title: "Mix".into(),
            num_tracks: 3,
            duration_secs: 60,
        }];
        sc.app.playlists_paging.total = 40;
        assert!(text(&mut sc.app, 120, 12).contains("1 loaded of 40"));

        let mut sc = screen();
        sc.app.view = View::PlaylistTracks;
        sc.app.open_playlist = Some(("u".into(), "Late Night".into()));
        sc.app.playlist_tracks = vec![track(2, "Track")];
        sc.app.playlist_tracks_paging.total = 312;
        assert!(text(&mut sc.app, 120, 12).contains("1 loaded of 312"));

        let mut sc = screen();
        sc.app.view = View::Search;
        sc.app.search_query = "blue".into();
        sc.app.search_tracks = vec![track(3, "Kind of Blue")];
        sc.app.search_paging.total = 900;
        assert!(text(&mut sc.app, 120, 12).contains("1 loaded of 900"));

        let mut sc = screen();
        sc.app.view = View::Mixes;
        sc.app.mixes = vec![priel_core::Mix {
            id: "0007a".into(),
            title: "My Mix 1".into(),
            subtitle: "Miles Davis".into(),
        }];
        sc.app.mixes_paging.total = 6;
        assert!(text(&mut sc.app, 120, 12).contains("1 loaded of 6"));

        let mut sc = screen();
        sc.app.view = View::MixTracks;
        sc.app.open_mix = Some(("m".into(), "My Mix 1".into()));
        sc.app.mix_tracks = vec![track(4, "One"), track(5, "Two")];
        sc.app.mix_tracks_paging.total = 2;
        assert!(text(&mut sc.app, 120, 12).contains("all 2 loaded"));
    }

    #[test]
    fn a_heading_claims_no_total_the_service_never_gave() {
        // Goal: the two forms both rest on a length the service reported, and a
        // listing that has never been told one has neither a total to print nor
        // any way to know it is complete. Printing the rows in hand as the
        // total would be inventing the very figure the heading exists to show,
        // and `all 2 loaded` off the back of it would be a claim nobody made.
        let mut sc = screen();
        sc.app.view = View::MixTracks;
        sc.app.open_mix = Some(("m".into(), "My Mix 1".into()));
        sc.app.mix_tracks = vec![track(1, "One"), track(2, "Two")];
        let line = title_line(&mut sc.app, 120);
        assert!(line.contains("— 2 loaded"), "{line}");
        assert!(!line.contains(" of "), "a total was invented: {line}");
        assert!(!line.contains("all "), "completeness was claimed: {line}");
    }

    #[test]
    fn an_open_playlist_is_titled_by_its_name() {
        // Goal: the drill-down has to say which playlist you are inside.
        let mut sc = screen();
        sc.app.view = View::PlaylistTracks;
        sc.app.open_playlist = Some(("u".into(), "Late Night".into()));
        sc.app.playlist_tracks = vec![track(2, "Track")];
        assert!(text(&mut sc.app, 120, 12).contains("Late Night"));
    }

    #[test]
    fn the_search_view_prompts_before_and_reports_after() {
        // Goal: the three states of the search title - empty, typing, and
        // reporting what came back. The last one keeps the query, loses the
        // caret and gains the count, worded as every other view words it: the
        // noun `results` said what the rows below and the tab above already do.
        let mut sc = screen();
        sc.app.view = View::Search;
        assert!(text(&mut sc.app, 120, 12).contains("Search"));

        sc.app.mode = Mode::Search;
        sc.app.search_query = "miles".into();
        assert!(text(&mut sc.app, 120, 12).contains("miles"));

        sc.app.mode = Mode::Normal;
        sc.app.search_tracks = vec![track(3, "Milestones")];
        sc.app.search_paging.total = 312;
        let out = text(&mut sc.app, 120, 12);
        assert!(out.contains("Milestones"), "{out}");
        assert!(out.contains("Search › miles — 1 loaded of 312"), "{out}");
    }

    #[test]
    fn a_shuffle_waiting_for_its_listing_says_so_and_claims_nothing_plays() {
        // Goal: the wait is a second or two of silence after a key press, so the
        // screen has to say what it is for - and must not draw the unshuffled
        // rows, whose first would wear the mark of the track that is playing.
        let mut sc = screen();
        sc.app.favorites = vec![track(1, "Newest Like")];
        sc.app.favorites_paging.total = 40;
        sc.app.on_key(crossterm::event::KeyEvent::from(
            crossterm::event::KeyCode::Char('s'),
        ));
        let out = text(&mut sc.app, 160, 30);
        assert!(out.contains("Shuffling: 1 of 40 tracks loaded"), "{out}");
        assert!(out.contains("Shuffling once it all loads"), "{out}");
        assert!(!out.contains('♪'), "nothing is playing: {out}");
        assert!(
            !out.contains("Queue 1/"),
            "nor is there a place in it: {out}"
        );
        assert_eq!(sc.app.queue_inner, Rect::default(), "or a row to click");
    }

    /// The search view with results on screen and nobody typing.
    fn searched() -> Screen {
        let mut sc = screen();
        sc.app.view = View::Search;
        sc.app.search_query = "miles".into();
        sc.app.search_tracks = vec![track(3, "Milestones")];
        sc.app.search_paging.total = 312;
        sc
    }

    /// Rest the pointer on a cell.
    fn point_at(app: &mut App, column: u16, row: u16) {
        app.on_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Moved,
            column,
            row,
            modifiers: crossterm::event::KeyModifiers::NONE,
        });
    }

    #[test]
    fn the_search_view_offers_a_button_back_into_the_box() {
        // Goal: once a search has run, the only ways back into the query were a
        // key and a row of the reference, and neither is on this screen. Method:
        // find the button on the title line, click it, and check the query is
        // there to be edited rather than started over.
        let mut sc = searched();
        assert_eq!(painted(&mut sc.app, 120, 12, Hit::EditSearch), " ✎ edit ");
        let line = title_line(&mut sc.app, 120);
        assert!(
            line.contains("Search › miles — 1 loaded of 312  ✎ edit "),
            "{line}"
        );
        click_hit(&mut sc.app, Hit::EditSearch);
        assert_eq!(sc.app.mode, Mode::Search);
        assert_eq!(sc.app.search_query, "miles");

        // Already typing is already there, and no other view has a query.
        let offered = |app: &mut App| {
            let _ = draw(app, 120, 12);
            app.hits.iter().any(|(_, h)| *h == Hit::EditSearch)
        };
        assert!(!offered(&mut sc.app));
        sc.app.mode = Mode::Normal;
        sc.app.view = View::Favorites;
        assert!(!offered(&mut sc.app));
    }

    #[test]
    fn the_edit_button_gives_way_before_the_query_and_the_count() {
        // Goal: the line exists to say what was asked and how much came back, so
        // a narrow box drops the button whole rather than clipping either - and
        // what is drawn never outgrows the box.
        let mut sc = searched();
        for w in [20u16, 30, 40, 44, 50, 60, 80, 120] {
            let line = title_line(&mut sc.app, w);
            assert_eq!(drawn(&line), usize::from(w), "{w}: {line}");
            assert!(line.starts_with('┌') && line.ends_with('┐'), "{w}: {line}");
            assert_eq!(
                line.contains(" ✎ edit "),
                sc.app.hits.iter().any(|(_, h)| *h == Hit::EditSearch),
                "{w}: drawn whole and clickable, or neither: {line}"
            );
            if w >= 40 {
                assert!(line.contains("1 loaded of 312"), "{w}: {line}");
            }
        }
        assert!(title_line(&mut sc.app, 80).contains("✎ edit"));
    }

    #[test]
    fn resting_on_the_edit_button_explains_it_and_names_its_key() {
        // Goal: the tip is where the shortcut is learnt. It comes up under the
        // pointer, leaves with it, and costs a redraw only at those two moments.
        let mut sc = searched();
        let _ = draw(&mut sc.app, 120, 12);
        let button = sc
            .app
            .hits
            .iter()
            .find(|(_, h)| *h == Hit::EditSearch)
            .map(|(r, _)| *r)
            .expect("the button");
        let tip = "Edit the search · press i";
        let _ = sc.app.take_dirty();

        point_at(&mut sc.app, button.x, button.y);
        assert!(sc.app.take_dirty(), "the tip has to be drawn");
        let rows = draw(&mut sc.app, 120, 12);
        assert!(rows[usize::from(button.y) + 1].contains(tip), "{rows:?}");
        point_at(&mut sc.app, button.x + 1, button.y);
        assert!(
            !sc.app.take_dirty(),
            "moving along the button is nothing new"
        );

        point_at(&mut sc.app, button.x, button.y + 3);
        assert!(sc.app.take_dirty(), "and it has to be taken away");
        assert!(!text(&mut sc.app, 120, 12).contains(tip));

        // A key press puts it away too, and an overlay never shows it.
        point_at(&mut sc.app, button.x, button.y);
        sc.app.on_key(crossterm::event::KeyEvent::from(
            crossterm::event::KeyCode::Char('j'),
        ));
        assert!(!text(&mut sc.app, 120, 12).contains(tip));
    }

    /// Every control on the header row, in the order it was painted.
    fn header_controls(app: &App) -> Vec<(Rect, Hit)> {
        app.hits.iter().filter(|(r, _)| r.y == 0).copied().collect()
    }

    #[test]
    fn every_header_control_explains_itself_and_names_a_key_that_does_the_same() {
        // Goal: most of the bar is a glyph, and a glyph says nothing to whoever
        // has not learnt it. Method: rest on each control in turn, and look the
        // key its tip names up in the reference - so a tip that teaches the
        // wrong key fails here rather than on a listener.
        let mut sc = screen();
        let _ = draw(&mut sc.app, 160, 40);
        let controls = header_controls(&sc.app);
        assert_eq!(controls.len(), 19, "the whole bar: {controls:?}");
        for (rect, wanted) in controls {
            point_at(&mut sc.app, rect.x, rect.y);
            let (_, tip) = sc
                .app
                .tooltip()
                .unwrap_or_else(|| panic!("{wanted:?} explains nothing"));
            let under = draw(&mut sc.app, 160, 40).remove(1);
            assert!(under.contains(tip), "{wanted:?}: {under}");

            let key = tip.rsplit_once(" · press ").map(|(_, k)| k);
            let runs = HELP_LEFT
                .iter()
                .chain(HELP_RIGHT)
                .flat_map(|(_, rows)| rows.iter())
                .flat_map(|r| r.keys.iter())
                .find(|(k, _)| Some(*k) == key)
                .and_then(|(_, h)| *h);
            assert_eq!(runs, Some(wanted), "{tip}");
        }
    }

    #[test]
    fn a_header_tip_is_never_cut_off_by_the_edge() {
        // Goal: the controls furthest right are the most cryptic ones, and are
        // also the ones with the least room beside them.
        let mut sc = screen();
        for w in [60u16, 80, 100, 120] {
            let _ = draw(&mut sc.app, w, 40);
            for (rect, wanted) in header_controls(&sc.app) {
                point_at(&mut sc.app, rect.x, rect.y);
                let (_, tip) = sc.app.tooltip().expect("a tip");
                let under = draw(&mut sc.app, w, 40).remove(1);
                assert!(under.contains(tip), "{w}, {wanted:?}: {under}");
            }
        }
    }

    #[test]
    fn the_bottom_row_shows_no_tips_and_costs_no_redraws() {
        // Goal: it prints its keys and their words already, and it shares its
        // actions with the header - so sweeping along it must not count as a tip
        // coming and going.
        let mut sc = screen();
        let _ = draw(&mut sc.app, 160, 40);
        let hints: Vec<Rect> = sc
            .app
            .hits
            .iter()
            .filter(|(r, _)| r.y == 39)
            .map(|(r, _)| *r)
            .collect();
        assert_ne!(hints, [], "the row has to be there to sweep");
        let _ = sc.app.take_dirty();
        for r in hints {
            point_at(&mut sc.app, r.x, r.y);
            assert_eq!(sc.app.tooltip(), None);
            assert!(!sc.app.take_dirty(), "nothing on screen changed");
        }
    }

    #[test]
    fn a_tip_does_not_come_back_once_the_pointer_has_left_for_an_overlay() {
        // Goal: the pointer moves while an overlay is up. Clicking the overlay
        // away must not bring up the tip of the control that opened it, which
        // the pointer left long ago.
        let mut sc = screen();
        let _ = draw(&mut sc.app, 160, 40);
        let (rect, _) = header_controls(&sc.app)
            .into_iter()
            .find(|(_, h)| *h == Hit::Themes)
            .expect("the theme control");
        point_at(&mut sc.app, rect.x, rect.y);
        assert!(sc.app.tooltip().is_some());
        click_hit(&mut sc.app, Hit::Themes);
        assert_eq!(sc.app.mode, Mode::Themes);
        let _ = draw(&mut sc.app, 160, 40);
        for kind in [
            crossterm::event::MouseEventKind::Moved,
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        ] {
            sc.app.on_mouse(crossterm::event::MouseEvent {
                kind,
                column: 2,
                row: 30,
                modifiers: crossterm::event::KeyModifiers::NONE,
            });
        }
        assert_eq!(sc.app.mode, Mode::Normal, "the click closed it");
        let _ = draw(&mut sc.app, 160, 40);
        assert_eq!(sc.app.tooltip(), None);
    }

    #[test]
    fn a_filter_is_shown_in_the_header_while_it_is_being_typed() {
        // Goal: the filter is modal and easy to forget you are in; it must be
        // visible on screen.
        let mut sc = screen();
        sc.app.favorites = vec![track(1, "Blue")];
        sc.app.mode = Mode::Filter;
        sc.app.filter = "blu".into();
        assert!(text(&mut sc.app, 120, 12).contains("/blu"));
    }

    #[test]
    fn the_now_playing_row_shows_the_track_and_source() {
        // Goal: the badge is the point of a hi-res client - it must show what is
        // actually being fed to the DAC.
        let mut sc = screen();
        sc.app.now_playing = Some(track(1, "So What"));
        sc.app.now_meta = crate::app::StreamMeta {
            bit_depth: 24,
            sample_rate: 192_000,
            codec: "flac".into(),
            quality: "HI_RES_LOSSLESS".into(),
        };
        sc.app.status.duration = 245.0;
        sc.app.status.position = 61.0;
        sc.app.status.playing = true;
        sc.app.status.sample_rate = 192_000;
        sc.app.status.out_format = "s32".into();

        let out = text(&mut sc.app, 130, 12);
        assert!(out.contains("So What"), "{out}");
        assert!(out.contains("24"), "bit depth: {out}");
        assert!(out.contains("192"), "sample rate: {out}");
        assert!(out.contains("1:01"), "position: {out}");
        assert!(out.contains("OUT"), "the output badge: {out}");
    }

    #[test]
    fn nothing_playing_still_renders_a_complete_frame() {
        // Goal: the first frame, before any track exists, must not be blank or
        // panic on the missing metadata.
        let mut sc = screen();
        let out = text(&mut sc.app, 120, 12);
        assert!(out.contains("Nothing playing"), "{out}");
        assert!(out.contains("quit"), "the reference is always up: {out}");
    }

    #[test]
    fn activity_shows_one_state_at_a_time() {
        // Goal: resolving, buffering and buffered are mutually exclusive; two at
        // once would mean the slot is lying about one of them.
        let mut sc = screen();
        sc.app.now_playing = Some(track(1, "T"));
        let buffering = text(&mut sc.app, 130, 12);
        assert!(buffering.contains("buffering"), "{buffering}");

        sc.app.status.loaded = true;
        sc.app.status.playing = true;
        sc.app.status.cache_secs = 42.0;
        let buffered = text(&mut sc.app, 130, 12);
        assert!(buffered.contains("42s buffered"), "{buffered}");
        assert!(!buffered.contains("buffering"), "{buffered}");
    }

    #[test]
    fn long_titles_are_truncated_with_an_ellipsis() {
        // Goal: an over-long title must not push the columns out of alignment.
        let mut sc = screen();
        sc.app.favorites = vec![track(1, &"x".repeat(120))];
        let out = text(&mut sc.app, 120, 12);
        assert!(out.contains('…'), "expected an ellipsis in {out}");
    }

    #[test]
    fn the_shuffle_and_queue_indicators_appear_when_active() {
        // Goal: both are state the user has to be able to see at a glance.
        let mut sc = screen();
        sc.app.shuffle = true;
        sc.app.queue = vec![track(1, "A"), track(2, "B")];
        sc.app.queue_pos = 1;
        let out = text(&mut sc.app, 130, 12);
        assert!(out.contains("queue 2/2"), "{out}");
    }

    #[test]
    fn the_queue_says_when_what_is_playing_was_the_services_idea() {
        // Goal: the listener has to be able to tell suggested music from chosen
        // music without remembering how long ago they pressed Enter. The word
        // in the counter's own slot is what says it, for as long as it is true.
        let mut sc = screen();
        sc.app.queue = vec![track(1, "Chosen"), track(2, "Suggested")];
        sc.app.queue_pos = 0;
        sc.app.set_radio_from_for_test(Some(1));
        assert!(text(&mut sc.app, 130, 12).contains("queue 1/2"));

        sc.app.queue_pos = 1;
        let out = text(&mut sc.app, 130, 12);
        assert!(out.contains("radio 2/2"), "{out}");
        assert!(!out.contains("queue 2/2"), "one word, not two: {out}");
    }

    #[test]
    fn carrying_on_has_a_control_and_a_key_that_say_which_way_it_is_set() {
        // Goal: a toggle nobody can see the state of is a toggle nobody trusts,
        // and this one decides whether the machine plays music unasked. The
        // control is clickable, the key is in the reference, and both are the
        // same action.
        let mut sc = screen();
        assert_eq!(painted(&mut sc.app, 130, 12, Hit::Continue), " ∞ ");
        assert!(text(&mut sc.app, 200, 12).contains("] radio"), "on the row");

        sc.app.mode = Mode::Help;
        let out = text(&mut sc.app, 130, 30);
        assert!(out.contains("keep playing at the end"), "{out}");
        assert!(out.contains("suggested, not chosen"), "the word too: {out}");
    }

    #[test]
    fn the_repeat_control_says_which_of_three_states_it_is_in_without_colour() {
        // Goal: a toggle has a backing to say on or off, and three states have
        // no such shorthand - the difference between repeating the queue and
        // repeating one track has to be legible in the glyphs themselves, the
        // rule the verdict badges follow. Method: paint all three and check the
        // cells the hit box covers are three different things.
        let mut sc = screen();
        let mut seen = Vec::new();
        for _ in 0..3 {
            seen.push(painted(&mut sc.app, 140, 12, Hit::Repeat));
            click_hit(&mut sc.app, Hit::Repeat);
        }
        assert_eq!(seen.len(), 3);
        for (i, one) in seen.iter().enumerate() {
            for other in &seen[i + 1..] {
                assert_ne!(one, other, "two states painted the same: {seen:?}");
            }
        }
        assert_eq!(seen[0], " ⟳- ", "off is where it starts: {seen:?}");

        assert!(
            text(&mut sc.app, 200, 12).contains("] repeat"),
            "on the row"
        );
        sc.app.mode = Mode::Help;
        let out = text(&mut sc.app, 140, 30);
        assert!(out.contains("repeat: off / all / one"), "{out}");
        assert!(out.contains("outranks the radio"), "the interaction: {out}");
    }

    #[test]
    fn the_radio_control_stops_claiming_while_the_repeat_is_on() {
        // Goal: a repeating queue has no end, so there is nothing for the radio
        // to continue from. The two toggles stay independent - neither writes to
        // the other - but a control lit up for something that will not happen is
        // a control telling the listener a lie. Method: read the backing with
        // the radio able to follow, then again under a repeat; the flag itself
        // is untouched throughout.
        let mut sc = screen();
        sc.app.continue_radio = true; // the default, set here so the test does not ride on it
        let claiming = painted_backing(&mut sc.app, 140, 12, Hit::Continue);

        click_hit(&mut sc.app, Hit::Repeat);
        assert_ne!(
            painted_backing(&mut sc.app, 140, 12, Hit::Continue),
            claiming,
            "a repeating queue never reaches it"
        );
        assert!(sc.app.continue_radio, "and the flag was not reached into");
    }

    // ---- favorites ----

    /// Put a page of favorites on screen the way the worker would. Every row of
    /// that listing is a favorite, which is the only thing that ever says so.
    fn favorites_arrive(sc: &mut Screen, tracks: Vec<Track>) {
        // Asked for first: a page nobody is waiting on is dropped, which is the
        // guard that stops one listing's reply landing in another's rows.
        sc.app.start();
        let total = u32::try_from(tracks.len()).unwrap_or(u32::MAX);
        sc.to_app
            .send(FromWorker::Favorites {
                offset: 0,
                page: priel_core::Page {
                    items: tracks,
                    total,
                },
                from_cache: false,
            })
            .expect("the rigged worker channel is open");
        sc.app.drain_worker();
    }

    fn press(app: &mut App, c: char) {
        app.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }

    #[test]
    fn a_row_says_whether_the_track_is_kept() {
        // Goal: the state has to be readable without acting on it, on the row
        // itself. Both glyphs are asserted from one frame: a renderer that drew
        // the same heart either way would satisfy half of this. Shown in the
        // search view, which - unlike the favorites listing, now that un-keeping a
        // track drops its row - holds both kept and unkept tracks at once.
        let mut sc = screen();
        favorites_arrive(&mut sc, vec![track(1, "Kept One")]); // priel knows 1 is kept
        sc.app.view = View::Search;
        sc.app.search_query = "one".into();
        sc.app.search_tracks = vec![track(1, "Kept One"), track(2, "Not Kept")];

        let out = draw(&mut sc.app, 100, 20);
        let kept = out
            .iter()
            .find(|l| l.contains("Kept One"))
            .expect("the kept row");
        let unkept = out
            .iter()
            .find(|l| l.contains("Not Kept"))
            .expect("the unkept row");
        assert!(kept.contains('\u{2665}'), "a kept track is filled: {kept}");
        assert!(
            unkept.contains('\u{2661}'),
            "and one not kept is hollow: {unkept}"
        );
    }

    #[test]
    fn the_playing_track_wears_its_state_beside_its_title() {
        // Goal: the track in the speakers is routinely not the row under the
        // cursor, so its own state has to be on its own row.
        let mut sc = screen();
        favorites_arrive(&mut sc, vec![track(1, "Playing")]);
        sc.app.now_playing = Some(track(1, "Playing"));
        let out = text(&mut sc.app, 100, 20);
        assert!(out.contains("\u{2665} Playing"), "{out}");
    }

    #[test]
    fn the_heart_beside_the_playing_track_is_the_button_for_it() {
        // Goal: the state and the control are one glyph, so what is painted and
        // what answers a click cannot come apart - and clicking it has to run
        // the same thing the key does.
        let mut sc = screen();
        favorites_arrive(&mut sc, vec![track(1, "Playing")]);
        sc.app.now_playing = Some(track(1, "Playing"));
        assert_eq!(
            painted(&mut sc.app, 100, 20, Hit::FavoriteNowPlaying),
            "\u{2665} ",
            "the hit box covers the heart that was drawn"
        );

        click_hit(&mut sc.app, Hit::FavoriteNowPlaying);
        assert!(!sc.app.is_favorite(1), "the click ran the action");
        assert!(
            // The add-to-playlist control sits between the heart and the title.
            text(&mut sc.app, 100, 20).contains("\u{2661} + Playing"),
            "and the glyph followed it"
        );
    }

    #[test]
    fn the_playing_tracks_two_controls_sit_on_the_row_rather_than_on_a_block() {
        // Goal: the heart and the plus are one pair of per-track controls in the
        // middle of a line of text, not header controls. The plus carried the
        // header's raised backing, so a grey block sat between the heart and the
        // title on a row where nothing else has one. Method: read both backings
        // out of one frame - the only place the two can be compared as painted.
        let mut sc = screen();
        favorites_arrive(&mut sc, vec![track(1, "Playing")]);
        sc.app.now_playing = Some(track(1, "Playing"));
        let heart = painted_backing(&mut sc.app, 100, 20, Hit::FavoriteNowPlaying);
        assert_eq!(
            painted_backing(&mut sc.app, 100, 20, Hit::AddNowPlaying),
            heart,
            "the two controls of one row are backed alike"
        );
        assert_eq!(
            heart,
            sc.app.theme().background,
            "and by the row they are on, not by a raised surface"
        );
    }

    #[test]
    fn a_list_rows_heart_is_the_button_for_that_row() {
        // Goal: the heart on a browse-list row is a control as well as a mark, the
        // way the queue's is. Clicking it keeps or drops that row's track and
        // leaves the selection where it was, while a click on the rest of the row
        // still selects it. What is painted and what answers the click are one
        // glyph, checked from one frame.
        let mut sc = screen();
        favorites_arrive(&mut sc, vec![track(1, "Kept One"), track(2, "Kept Two")]);
        assert_eq!(
            painted(&mut sc.app, 100, 20, Hit::FavoriteListRow(1)),
            "\u{2665}",
            "the hit box covers the filled heart drawn on the second row"
        );

        click_hit(&mut sc.app, Hit::FavoriteListRow(1));
        assert!(!sc.app.is_favorite(2), "the click dropped that row's track");
        assert!(
            sc.app.is_favorite(1),
            "and left the other row's track alone"
        );
        assert_eq!(sc.app.selected, 0, "the click did not move the selection");
    }

    #[test]
    fn the_playlist_and_mix_lists_offer_no_row_heart() {
        // Goal: those rows carry no heart to click - a mix or a playlist is not a
        // track and cannot be kept - so no hit box may be registered over cells
        // that hold something else.
        let mut sc = screen();
        sc.app.view = View::Playlists;
        sc.app.playlists = vec![Playlist {
            uuid: "u".into(),
            title: "Evening".into(),
            num_tracks: 12,
            duration_secs: 3725,
        }];
        let _ = draw(&mut sc.app, 100, 20);
        assert!(
            !sc.app
                .hits
                .iter()
                .any(|(_, h)| matches!(h, Hit::FavoriteListRow(_))),
            "a heart was made clickable on a list that draws none"
        );
    }

    #[test]
    fn nothing_playing_offers_no_heart_to_click() {
        // Goal: a control that could not act on anything must not be on screen.
        // Registering its hit box anyway is how a click lands on a no-op that
        // looks like a bug. Both layouts draw the heart, so both are checked.
        for (w, h) in [(100u16, 20u16), (WIDE_COLS, 30)] {
            let mut sc = screen();
            let _ = draw(&mut sc.app, w, h);
            assert!(
                !sc.app
                    .hits
                    .iter()
                    .any(|(_, h)| *h == Hit::FavoriteNowPlaying),
                "a heart with nothing to keep was clickable at {w}x{h}"
            );
        }
    }

    // ---- the overlay ----

    #[test]
    fn the_help_overlay_covers_the_list_and_says_how_to_close() {
        // Goal: it is modal, so it must actually obscure what is behind it, and
        // it must always show the way out.
        let mut sc = screen();
        sc.app.favorites = vec![track(1, "Hidden Title")];
        let before = text(&mut sc.app, 100, 26);
        assert!(before.contains("Hidden Title"));

        sc.app.mode = Mode::Help;
        let out = text(&mut sc.app, 100, 26);
        assert!(out.contains("Keyboard and mouse"), "{out}");
        assert!(out.contains("to close"), "{out}");
        assert!(
            out.contains("choose the device"),
            "a binding that is not in here cannot be discovered: {out}"
        );
        assert!(
            !out.contains("Hidden Title"),
            "the list should be covered: {out}"
        );
    }

    #[test]
    fn every_section_of_the_reference_is_reachable_on_a_short_terminal() {
        // Goal: the reference holds more rows than a short terminal can show,
        // and it is the only place several bindings are named. Clipping it would
        // delete those bindings silently - the same failure that once lost `[q]`
        // off the end of the bottom row - so it scrolls, and the last section
        // has to be reachable by scrolling rather than merely below the fold.
        let mut sc = screen();
        sc.app.mode = Mode::Help;
        let first = text(&mut sc.app, 100, 26);
        assert!(first.contains("Views"), "the top is shown first: {first}");
        assert!(
            first.contains("j k scroll"),
            "a reference with more below has to say so: {first}"
        );

        press(&mut sc.app, 'G');
        let last = text(&mut sc.app, 100, 26);
        assert!(
            last.contains("Mouse"),
            "the last section has to be reachable: {last}"
        );
        assert!(
            last.contains("to close"),
            "and the way out never scrolls away: {last}"
        );

        press(&mut sc.app, 'g');
        let back = text(&mut sc.app, 100, 26);
        assert_eq!(back, first, "g returns to exactly the top");
    }

    #[test]
    fn a_terminal_tall_enough_for_the_whole_reference_is_not_told_to_scroll() {
        // Goal: the negative space. The scroll hint costs width on the one line
        // that must always carry the way out, so it appears only when there is
        // something below to scroll to.
        let mut sc = screen();
        sc.app.mode = Mode::Help;
        let out = text(&mut sc.app, 100, 60);
        assert!(out.contains("Mouse"), "it all fits at this height: {out}");
        assert!(!out.contains("j k scroll"), "{out}");
    }

    #[test]
    fn every_action_the_reference_names_is_clickable_where_it_was_printed() {
        // Goal: this overlay is where the mouse reaches what the bottom row has
        // no width for, so every key that names an action owes a hit box on the
        // cells it was painted on. Counted rather than sampled: a row added
        // without a `Hit` would otherwise be a keyboard-only action again.
        let mut sc = screen();
        sc.app.mode = Mode::Help;
        let wanted: usize = HELP_LEFT
            .iter()
            .chain(HELP_RIGHT)
            .flat_map(|(_, rows)| rows.iter())
            .flat_map(|r| r.keys.iter())
            .filter(|(_, h)| h.is_some())
            .count();
        let _ = draw(&mut sc.app, 120, 40);
        // The footer's own keys are counted separately below: they are
        // `Hit::Key`, they press a key rather than name an action, and they are
        // not rows of the reference.
        let rows = sc
            .app
            .hits
            .iter()
            .filter(|(_, h)| !matches!(h, Hit::Key(_)))
            .count();
        assert_eq!(
            rows, wanted,
            "every action in the reference has to publish a hit box"
        );
        assert!(
            sc.app.hits.iter().any(|(_, h)| matches!(h, Hit::Key(_))),
            "and the footer's own keys are buttons too"
        );

        for (hit, glyph) in [
            (Hit::Log, "M"),
            (Hit::Devices, "d"),
            (Hit::SignIn, "S"),
            (Hit::EditSearch, "i"),
            (Hit::PageDown, "J"),
            (Hit::HalfPageUp, "Ctrl-U"),
        ] {
            assert_eq!(
                painted(&mut sc.app, 120, 40, hit),
                glyph,
                "{hit:?} must be clickable on the key it printed"
            );
        }
    }

    #[test]
    fn a_header_too_narrow_for_a_control_still_leaves_the_reference() {
        // Goal: the header runs out of width like any row, and the rule does not
        // stop being true at 60 columns. What survives every width is the `[?]`
        // hint, which `push_hints` reserves space for, and the overlay it opens -
        // where the same action is clickable whatever the header had room for.
        // That is the whole reason the reference carries hit boxes.
        let mut sc = screen();
        let _ = draw(&mut sc.app, 60, 30);
        assert!(
            !sc.app.hits.iter().any(|(_, h)| *h == Hit::Devices),
            "a control the header could not paint must not answer to a click"
        );
        assert!(
            sc.app.hits.iter().any(|(_, h)| *h == Hit::Help),
            "but the way to the reference is reserved and cannot be dropped"
        );

        sc.app.mode = Mode::Help;
        assert_eq!(
            painted(&mut sc.app, 60, 30, Hit::Devices),
            "d",
            "and the reference still offers the picker at that width"
        );
    }

    #[test]
    fn the_reference_says_where_a_remembered_setting_is_kept() {
        // Goal: the pickers say a choice is kept; this is the one place in the
        // interface that says *where*. Without it the answer lives only in the
        // man page, which is not where someone looks while priel is running.
        let mut sc = screen();
        sc.app.mode = Mode::Help;
        let out = text(&mut sc.app, 120, 40);
        assert!(out.contains("settings.conf"), "{out}");
        assert!(out.contains("~/.config/priel"), "{out}");
    }

    #[test]
    fn a_word_the_reference_only_explains_offers_nothing_to_click() {
        // Goal: half of the Output section is the vocabulary of the badges, not
        // actions. Making those clickable would promise a control that could not
        // do anything, so they stay plain - which is also the record of the
        // judgement that they are not actions.
        let glossary = HELP_LEFT
            .iter()
            .chain(HELP_RIGHT)
            .flat_map(|(_, rows)| rows.iter())
            .filter(|r| r.keys.iter().all(|(_, h)| h.is_none()))
            .count();
        assert!(
            glossary >= 12,
            "the badge vocabulary and the mouse gestures are not actions"
        );
    }

    #[test]
    fn the_reference_takes_the_hit_boxes_over_from_the_row_behind_it() {
        // Goal: modal means a click cannot reach a control underneath. The header
        // registers its controls before the overlay draws, so the overlay has to
        // replace them - otherwise clicking to dismiss would also reload the list
        // or skip a track.
        let mut sc = screen();
        let _ = draw(&mut sc.app, 120, 40);
        let under = sc
            .app
            .hits
            .iter()
            .find(|(_, h)| *h == Hit::Reload)
            .map_or_else(|| panic!("the header should publish reload"), |(r, _)| *r);

        sc.app.mode = Mode::Help;
        let _ = draw(&mut sc.app, 120, 40);
        assert!(
            !sc.app.hits.iter().any(|(r, _)| r.y == under.y),
            "nothing on the header's row may still be clickable"
        );

        sc.app.on_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: under.x,
            row: under.y,
            modifiers: crossterm::event::KeyModifiers::NONE,
        });
        assert_eq!(sc.app.mode, Mode::Normal, "the click dismissed instead");
        assert!(
            sc.from_app.try_recv().is_err(),
            "and asked the worker for nothing"
        );
    }

    #[test]
    fn clicking_a_key_in_the_reference_runs_it() {
        // Goal: the round trip that makes this the mouse's route to everything -
        // the renderer publishes the key's geometry and the click runs the same
        // shared method the key press does.
        let mut sc = screen();
        sc.app.mode = Mode::Help;
        let _ = draw(&mut sc.app, 120, 40);
        click_hit(&mut sc.app, Hit::Log);
        assert_eq!(sc.app.mode, Mode::Log, "`M` opens the recent log");

        sc.app.mode = Mode::Help;
        let _ = draw(&mut sc.app, 120, 40);
        click_hit(&mut sc.app, Hit::EditSearch);
        assert_eq!(sc.app.view, View::Search);
        assert_eq!(sc.app.mode, Mode::Search, "`i` opens the query box");
    }

    #[test]
    fn the_log_overlay_shows_the_newest_lines_and_the_way_out() {
        // Goal: the answer to "logging in a TUI is odd" is that nobody has to
        // leave priel to read it. The newest line is the one that matters, so it
        // must be on screen without scrolling.
        let mut sc = screen();
        sc.app.favorites = vec![track(1, "Hidden Title")];
        for i in 0..40 {
            // Both levels that get a colour of their own, so a change to that
            // mapping shows up here rather than only on someone's screen.
            let level = if i % 2 == 0 { "ERROR" } else { "WARN " };
            sc.app
                .recent
                .push(format!("00:00:00.000Z {level} [worker] p: line {i}\n"));
        }
        sc.app.mode = Mode::Log;
        let out = text(&mut sc.app, 100, 26);
        assert!(out.contains("line 39"), "the newest line: {out}");
        assert!(out.contains("to close"), "{out}");
        assert!(!out.contains("Hidden Title"), "the list is covered: {out}");
    }

    /// Put a chain on screen the way the worker would, since that is the only
    /// way in: the app's copy is private, and a test that reached around the
    /// channel would not be testing the path the app actually uses.
    fn with_chain(sc: &mut Screen, graph: AudioGraph) {
        sc.to_app
            .send(FromWorker::AudioGraph(Ok(graph)))
            .expect("send");
        sc.app.drain_worker();
    }

    fn node(description: &str, role: NodeRole, rate_hz: u32, format: &str) -> GraphNode {
        GraphNode {
            id: 1,
            name: description.into(),
            description: description.into(),
            media_class: "Audio/Sink".into(),
            role,
            rate_hz: Some(rate_hz),
            format: Some(format.into()),
            channels: Some(2),
        }
    }

    /// A sink whose control is away from unity and whose software stage is not
    /// the thing applying it - the reading that earns the volume explanation.
    /// A sink whose level the sound server is applying to the samples: the
    /// reading that earns the longest of the volume explanations.
    fn volume_in_software() -> AudioGraph {
        AudioGraph {
            path: vec![node("Studio DAC", NodeRole::Device, 44_100, "S32LE")],
            // 0.216 is 0.6 cubed, so the mixer curve puts this on screen as a
            // round 60% and the assertion below reads as the number a listener
            // would see rather than as an artefact of the curve.
            volume: SinkVolume::Read(SinkLevels {
                set: vec![0.216, 0.216],
                software: vec![0.216, 0.216],
                silenced: false,
            }),
            ..AudioGraph::default()
        }
    }

    #[test]
    fn a_screenshot_carries_the_version_it_was_taken_of() {
        // Goal: "which build?" is the first question asked of every report, and
        // the answer only existed in the log file - so a screenshot, which is
        // what people actually send, could not answer it.
        let mut sc = screen();
        let out = text(&mut sc.app, 140, 20);
        assert!(out.contains(VERSION_TAG), "{out}");
    }

    #[test]
    fn the_version_costs_the_keyboard_row_nothing() {
        // Goal: the keyboard row was the obvious home for this and the wrong
        // one. It fills itself with optional hints until the width runs out and
        // drops them from the right, so a version printed there would be
        // invisible on a wide terminal and would push a hint off a narrow one -
        // which is how `[q]` once vanished. The border carries it instead, so
        // the row is exactly what it was.
        let mut sc = screen();
        for w in [80, 96, 140] {
            let out = text(&mut sc.app, w, 20);
            assert!(out.contains("[q] quit"), "at {w}: {out}");
            assert!(out.contains("[?] keys"), "at {w}: {out}");
            assert!(out.contains(VERSION_TAG), "at {w}: {out}");
        }
    }

    #[test]
    fn the_reference_carries_the_version_where_the_box_is_covered() {
        // Goal: the border is the version's home, and an overlay tall enough
        // covers the box it is drawn on - so on a small terminal the reference
        // is the whole of what is left to answer "which build?". Both spellings
        // come from `VERSION_TAG`, so the two cannot come to disagree.
        let mut sc = screen();
        sc.app.mode = Mode::Help;
        let out = text(&mut sc.app, 60, 30);
        assert!(
            !out.contains("Now playing"),
            "the overlay has covered the box that normally carries it: {out}"
        );
        assert!(out.contains(VERSION_TAG), "so the reference says it: {out}");
    }

    #[test]
    fn the_volume_explanation_reaches_the_screen_whole() {
        // Goal: on a real machine this ran off the right-hand edge and stopped
        // at "or". It was being drawn in the right-hand column as though it
        // were a reading, and the readings there are short by construction -
        // a sentence is not, so the box cut it mid-clause and the listener was
        // left with a finding that had no end.
        let mut sc = screen();
        with_chain(&mut sc, volume_in_software());
        sc.app.mode = Mode::Graph;
        let out = text(&mut sc.app, 100, 44);
        assert!(
            out.contains("60%"),
            "the level itself is still a reading: {out}"
        );
        assert!(out.contains("applying this level to the samples"), "{out}");
        assert!(
            out.contains("costs nothing."),
            "and the sentence has to finish: {out}"
        );
    }

    #[test]
    fn no_report_row_is_wider_than_the_box_it_is_drawn_in() {
        // Goal: the guard the volume explanation needed. `graph_line` clips
        // whatever overflows, so a row that does not fit loses its tail with
        // nothing on screen to say it did - the worst failure a diagnostic
        // screen has, because a half-sentence still reads as a whole one.
        //
        // Prose belongs on rows of its own, already broken to fit; the
        // right-hand column is for readings. Action rows are exempt because
        // `action_line` drops the detail rather than clipping it.
        let mut sc = screen();
        with_chain(&mut sc, volume_in_software());
        sc.app.mode = Mode::Graph;
        let area = Rect {
            x: 0,
            y: 0,
            width: 100,
            height: 44,
        };
        // What `graph_overlay` hands `graph_line`: the box less its two borders.
        let cols = usize::from(overlay_width(area, OVERLAY_MEDIUM).saturating_sub(2));
        for row in sc.app.graph_rows() {
            if matches!(row.kind, GraphRowKind::Action(_)) {
                continue;
            }
            let gap = usize::from(!row.detail.is_empty());
            let used =
                Span::raw(row.label.clone()).width() + gap + Span::raw(row.detail.clone()).width();
            assert!(
                used <= cols,
                "{used} columns of {cols}: {:?} / {:?}",
                row.label,
                row.detail
            );
        }
    }

    #[test]
    fn the_clock_section_reports_and_leaves_the_setting_to_the_key() {
        // Goal: the overlay clips rather than wrapping, and a setting whose
        // tail is clipped is worse than no advice at all - it still looks like
        // something that can be copied. Ten permitted rates is a real machine's
        // list, and the line that adds one to it is the longest thing this
        // overlay ever draws.
        let mut sc = screen();
        sc.app.status.loaded = true;
        sc.app.status.playing = true;
        sc.app.status.in_sample_rate = 352_800;
        sc.app.status.in_format = "s32".into();
        sc.app.now_meta.bit_depth = 24;
        with_chain(
            &mut sc,
            AudioGraph {
                // The sink is where the server's refusal leaves it - on the
                // graph's own rate, not on the track's. A sink sitting at a rate
                // the list does not permit is not a machine that exists, and the
                // report believes the node over the list.
                path: vec![node("Studio DAC", NodeRole::Device, 48_000, "S32LE")],
                clock: ClockRates {
                    allowed_hz: Some(vec![
                        44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 384_000, 705_600, 768_000,
                    ]),
                    current_hz: Some(48_000),
                    forced_hz: None,
                },
                ..AudioGraph::default()
            },
        );
        sc.app.mode = Mode::Graph;
        let out = text(&mut sc.app, 100, 40);
        assert!(out.contains("Server clock"), "{out}");
        assert!(out.contains("352.8 kHz  not permitted"), "{out}");
        assert!(
            out.contains("768 kHz"),
            "the readout carries onto a second row rather than losing its tail: {out}"
        );
        assert!(
            !out.contains("default.clock.allowed-rates"),
            "the setting itself moved to [A] and the preview behind it, so the \
             report reads as a reading rather than as a config file: {out}"
        );
        assert!(
            !out.contains("pipewire.conf.d"),
            "and so did the path: {out}"
        );
        assert!(
            !out.contains("Restart the sound server"),
            "and the restart, which the action's own flow promises: {out}"
        );
        assert!(
            out.contains("[A] set up audio"),
            "what is here is the key: {out}"
        );
    }

    #[test]
    fn the_holder_section_reports_and_leaves_the_rule_to_the_key() {
        // Goal: the same hazard the rate advice has. The ownership section is
        // the last thing in a box sized to its content, so it is the first
        // thing lost when anything above it grows - and a rule with its tail
        // clipped still looks like something that can be copied.
        let mut sc = screen();
        with_chain(
            &mut sc,
            AudioGraph {
                path: vec![node("Studio DAC", NodeRole::Device, 44_100, "S32LE")],
                holder: DeviceHolder::Server(HeldDevice {
                    sink: "Studio DAC".into(),
                    opened_by: Some("wireplumber".into()),
                    pcm: Some("hw:2,0".into()),
                    card_name: Some("alsa_card.usb-Studio_DAC-00".into()),
                }),
                ..AudioGraph::default()
            },
        );
        sc.app.mode = Mode::Graph;
        let out = text(&mut sc.app, 100, 40);
        assert!(out.contains("Output device"), "{out}");
        assert!(
            out.contains("the sound server (wireplumber)"),
            "what has it open: {out}"
        );
        assert!(out.contains("hw:2,0"), "which device: {out}");
        assert!(
            !out.contains("wireplumber.conf.d"),
            "the rule and where it goes moved to [R] and the preview behind it: {out}"
        );
        assert!(
            !out.contains("device.disabled = true"),
            "including the change itself: {out}"
        );
        assert!(
            !out.contains("Nothing else on this machine"),
            "and what it costs, which belongs beside the key that does it \
             rather than in a section describing what already is: {out}"
        );
        assert!(
            out.contains("[R] reserve the device"),
            "what is here is the key: {out}"
        );
    }

    #[test]
    fn the_graph_overlay_lists_every_node_with_what_it_negotiated() {
        // Goal: the question the DAC badge cannot answer - which nodes sit in
        // front of the device, and what each of them is doing to the audio. All
        // of it has to survive onto the screen, not just into the model.
        let mut sc = screen();
        sc.app.favorites = vec![track(1, "Hidden Title")];
        with_chain(
            &mut sc,
            AudioGraph {
                path: vec![
                    node("mpv", NodeRole::Stream, 44_100, "S16LE"),
                    node("Loopback", NodeRole::Intermediate, 48_000, "F32LE"),
                    node("Studio DAC", NodeRole::Device, 48_000, "S32LE"),
                ],
                ..AudioGraph::default()
            },
        );
        sc.app.mode = Mode::Graph;
        let out = text(&mut sc.app, 100, 36);
        assert!(out.contains("Output"), "{out}");
        assert!(out.contains("Loopback"), "the middle hop is shown: {out}");
        assert!(out.contains("Studio DAC"), "{out}");
        assert!(out.contains("44.1 kHz"), "the stream's rate: {out}");
        assert!(out.contains("S32LE"), "the device's format: {out}");
        assert!(out.contains("to close"), "{out}");
        // Unlike the help and log overlays this one is sized to its content, so
        // it is not expected to cover the whole list. Being modal is about the
        // input it swallows, which `app` covers.
    }

    /// Permitted 44.1/48; the device also does 88.2 and 176.4, which are blocked.
    fn blocked_chain() -> AudioGraph {
        AudioGraph {
            path: vec![
                node("mpv", NodeRole::Stream, 44_100, "S32LE"),
                node("Studio DAC", NodeRole::Device, 48_000, "S32LE"),
            ],
            clock: ClockRates {
                allowed_hz: Some(vec![44_100, 48_000]),
                current_hz: Some(48_000),
                forced_hz: None,
            },
            supported_hz: vec![44_100, 48_000, 88_200, 176_400],
            ..AudioGraph::default()
        }
    }

    #[test]
    fn the_report_offers_set_up_audio_as_a_clickable_key_when_rates_are_blocked() {
        // Goal: the offer is a real button in the body, so a click on it runs
        // the same action the key does - the parity every control in priel
        // keeps. It is shown only when there is something to add.
        let mut sc = screen();
        with_chain(&mut sc, blocked_chain());
        sc.app.mode = Mode::Graph;
        let out = text(&mut sc.app, 100, 40);
        assert!(out.contains("Your DAC can also do"), "the reason: {out}");
        assert!(out.contains("[A] set up audio"), "the offer: {out}");
        click_hit(&mut sc.app, Hit::Key(KeyCode::Char('A')));
        assert_eq!(sc.app.mode, Mode::SetupAudio, "the click opens the confirm");
    }

    #[test]
    fn the_actions_are_in_the_body_and_never_also_in_the_footer() {
        // Goal: one place, for the reason the bottom row already teaches. That
        // row drops what does not fit as the terminal narrows, so an offer
        // printed there goes missing exactly when the box is tight - off the one
        // screen that exists to say what can be done about the finding above it.
        // The footer keeps navigation and the way out, which are the two things
        // an overlay must never lose.
        let mut sc = screen();
        with_chain(&mut sc, blocked_chain());
        sc.app.mode = Mode::Graph;
        let out = text(&mut sc.app, 100, 40);
        let footer = out
            .lines()
            .find(|l| l.contains("to close"))
            .expect("the footer is drawn")
            .to_string();
        assert!(
            !footer.contains("set up audio"),
            "the action is not repeated in the footer: {footer}"
        );
        assert!(footer.contains("scroll"), "navigation stays: {footer}");
        assert_eq!(
            out.matches("set up audio").count(),
            1,
            "and the offer is on screen exactly once: {out}"
        );
    }

    #[test]
    fn a_resampling_bluetooth_link_reads_as_one_report_start_to_finish() {
        // Goal: the whole of what was wrong, on one screen. The verdict said
        // "≈ bluetooth (aptX HD)" in yellow - an accepted limit, nothing to do -
        // directly above a clock section saying the rate was not permitted, a
        // device readout at a rate the chain below it contradicted, and a
        // configuration change with no way to make it. Each half is tested on
        // its own; this is the one that would have caught the combination.
        let mut sc = screen();
        sc.app.status.loaded = true;
        sc.app.status.playing = true;
        sc.app.status.volume = 100.0;
        sc.app.status.in_sample_rate = 44_100;
        sc.app.status.in_format = "s16".into();
        sc.app.status.sample_rate = 44_100;
        sc.app.status.out_format = "s16".into();
        sc.app.now_meta.bit_depth = 16;
        sc.app.status.bt_codec = Some("aptx_hd".into());
        // The link really is clocked away from the track here, and the sink node
        // says so - which is what makes this a resample rather than the false
        // alarm the global clock alone used to raise.
        sc.app.status.sink_rate_hz = Some(48_000);
        with_chain(
            &mut sc,
            AudioGraph {
                path: vec![
                    node("mpv", NodeRole::Stream, 44_100, "S16LE"),
                    node("Px7 S3", NodeRole::Device, 48_000, "S24LE"),
                ],
                clock: ClockRates {
                    allowed_hz: Some(vec![48_000]),
                    current_hz: Some(48_000),
                    forced_hz: None,
                },
                bt_codec: Some("aptx_hd".into()),
                ..AudioGraph::default()
            },
        );
        sc.app.mode = Mode::Graph;
        let out = text(&mut sc.app, 100, 44);

        assert!(
            out.contains("⚠ resampled → bluetooth (aptX HD)"),
            "the verdict names both losses, worst first: {out}"
        );
        assert!(
            out.contains("48 kHz") && !out.contains("OUT S16 · 44.1 kHz"),
            "the device readout agrees with the sink node: {out}"
        );
        assert!(
            out.contains("not permitted"),
            "the clock explains it, since the sink confirms the rate moved: {out}"
        );
        assert!(
            out.contains("[A] set up audio"),
            "and the change is offered, not merely printed: {out}"
        );
    }

    #[test]
    fn the_report_says_there_is_nothing_to_do_rather_than_going_quiet() {
        // Goal: the section is always on screen, so its emptiness is a finding
        // rather than an absence - and a listener who has seen it once knows
        // where to look next time.
        let mut sc = screen();
        with_chain(
            &mut sc,
            AudioGraph {
                path: vec![node("Studio DAC", NodeRole::Device, 44_100, "S32LE")],
                ..AudioGraph::default()
            },
        );
        sc.app.mode = Mode::Graph;
        let out = text(&mut sc.app, 100, 40);
        assert!(out.contains("Actions"), "{out}");
        assert!(out.contains("nothing to change here"), "{out}");
    }

    fn bt_improvable_chain() -> AudioGraph {
        AudioGraph {
            path: vec![
                node("mpv", NodeRole::Stream, 48_000, "S16LE"),
                node("Px7 S3", NodeRole::Device, 48_000, "S24LE"),
            ],
            bt_available: vec![
                priel_player::graph::BtProfile {
                    codec: "sbc".into(),
                    profile_index: 131_073,
                },
                priel_player::graph::BtProfile {
                    codec: "aptx_hd".into(),
                    profile_index: 131_079,
                },
            ],
            bt_device_id: Some(56),
            ..AudioGraph::default()
        }
    }

    #[test]
    fn the_report_offers_switch_codec_as_a_clickable_key_when_a_better_one_exists() {
        // Goal: the switch offer is a real footer key too - shown only when a
        // better codec is available, and a click on it opens the same confirm the
        // key does.
        let mut sc = screen();
        with_chain(&mut sc, bt_improvable_chain());
        sc.app.status.bt_codec = Some("sbc".into());
        sc.app.mode = Mode::Graph;
        let out = text(&mut sc.app, 100, 40);
        assert!(out.contains("switch codec"), "the offer: {out}");
        click_hit(&mut sc.app, Hit::Key(KeyCode::Char('C')));
        assert_eq!(
            sc.app.mode,
            Mode::CodecSwitch,
            "the click opens the confirm"
        );
    }

    #[test]
    fn the_switch_codec_key_is_hidden_on_the_best_codec() {
        // Goal: nothing to offer when already on the best the device has.
        let mut sc = screen();
        with_chain(&mut sc, bt_improvable_chain());
        sc.app.status.bt_codec = Some("aptx_hd".into());
        sc.app.mode = Mode::Graph;
        let out = text(&mut sc.app, 100, 40);
        assert!(
            !out.contains("switch codec"),
            "no offer on the best codec: {out}"
        );
    }

    #[test]
    fn the_confirm_shows_the_file_and_its_whole_content_before_writing() {
        // Goal: nothing is written unseen. The preview names the file priel will
        // write, says it is priel's own, and shows the exact setting going in it.
        let mut sc = screen();
        with_chain(&mut sc, blocked_chain());
        sc.app.mode = Mode::Graph;
        let _ = text(&mut sc.app, 100, 40);
        click_hit(&mut sc.app, Hit::Key(KeyCode::Char('A')));
        let out = text(&mut sc.app, 100, 40);
        assert!(out.contains("Set up audio"), "the title: {out}");
        assert!(out.contains("99-priel-rates.conf"), "the file: {out}");
        assert!(
            out.contains("nothing else is touched"),
            "whose file it is: {out}"
        );
        assert!(
            out.contains("default.clock.allowed-rates = [ 44100 48000 88200 176400 ]"),
            "the whole content, on screen before it is written: {out}"
        );
        assert!(out.contains("write it"), "and how to say yes: {out}");
    }

    #[test]
    fn the_confirm_shows_both_files_and_says_why_the_second_one_is_there() {
        // Goal: a rates pass writes two files where it can, and the rule is that
        // nothing is written unseen - so the preview has to carry both, and say
        // why. The second is not obvious: the permitted list is one list for the
        // whole machine, and holding this output to its own rates is what keeps
        // that list off a DAC that cannot do all of it.
        let mut sc = screen();
        with_chain(&mut sc, blocked_chain());
        sc.app.mode = Mode::Graph;
        let _ = text(&mut sc.app, 100, 40);
        click_hit(&mut sc.app, Hit::Key(KeyCode::Char('A')));
        let out = text(&mut sc.app, 100, 44);
        assert!(out.contains("these 2 files"), "both, counted: {out}");
        assert!(out.contains("99-priel-rates.conf"), "the list: {out}");
        assert!(
            out.contains("99-priel-rates-Studio_DAC.conf"),
            "and the rule, named after the node it matches: {out}"
        );
        assert!(
            out.contains("audio.allowed-rates = [ 44100 48000 88200 176400 ]"),
            "the rule's whole content, before it is written: {out}"
        );
        assert!(
            out.contains("every rate it supports"),
            "the rates go in at once, not one track at a time: {out}"
        );
        assert!(
            out.contains("shared by every device"),
            "and why a second file is needed at all: {out}"
        );
    }

    #[test]
    fn an_output_with_no_readable_rates_is_previewed_as_one_file() {
        // Goal: the rule asserts what a device takes, so it is only written from
        // rates priel read. A Bluetooth sink has none, and the preview must then
        // show the one file it will actually write rather than a second the pass
        // is not going to produce.
        let mut sc = screen();
        // A track the server will not clock at, which is the only reason a sink
        // with no readable rates is offered the setup at all.
        chain(&mut sc, 24, 44_100, 44_100, "s32");
        with_chain(
            &mut sc,
            AudioGraph {
                path: vec![
                    node("mpv", NodeRole::Stream, 44_100, "S32LE"),
                    node("Px7 S3", NodeRole::Device, 48_000, "S24LE"),
                ],
                clock: ClockRates {
                    allowed_hz: Some(vec![48_000]),
                    current_hz: Some(48_000),
                    forced_hz: None,
                },
                ..AudioGraph::default()
            },
        );
        sc.app.mode = Mode::Graph;
        let _ = text(&mut sc.app, 100, 40);
        click_hit(&mut sc.app, Hit::Key(KeyCode::Char('A')));
        let out = text(&mut sc.app, 100, 40);
        assert!(out.contains("this file"), "one file, singular: {out}");
        assert!(
            !out.contains("audio.allowed-rates"),
            "and no rule built from rates nobody read: {out}"
        );
    }

    #[test]
    fn clicking_write_it_sends_the_write_the_same_as_the_key() {
        // Goal: [y] is a real button; a click on it writes exactly as pressing y
        // does, and carries the list the preview showed.
        let mut sc = screen();
        with_chain(&mut sc, blocked_chain());
        sc.app.mode = Mode::Graph;
        let _ = text(&mut sc.app, 100, 40);
        click_hit(&mut sc.app, Hit::Key(KeyCode::Char('A')));
        let _ = text(&mut sc.app, 100, 40);
        let _ = sc.from_app.try_iter().count(); // drop the ReadAudioGraph
        click_hit(&mut sc.app, Hit::Key(KeyCode::Char('y')));
        let sent: Vec<ToWorker> = sc.from_app.try_iter().collect();
        assert!(
            matches!(
                sent.as_slice(),
                [ToWorker::SetUpAudio { allowed_hz, .. }]
                    if *allowed_hz == vec![44_100, 48_000, 88_200, 176_400]
            ),
            "the click wrote the whole list"
        );
    }

    #[test]
    fn the_node_that_altered_the_samples_is_marked_on_screen() {
        // Goal: the accusation is only useful if it survives onto the screen
        // next to the row it is about. The overlay is sized to its content and
        // clips whatever overflows, so a sentence added below the chain is
        // exactly the thing that can be lost without any test noticing.
        let mut sc = screen();
        sc.app.status.loaded = true;
        sc.app.status.playing = true;
        sc.app.status.volume = 100.0;
        sc.app.status.in_sample_rate = 44_100;
        sc.app.status.in_format = "s32".into();
        sc.app.status.sample_rate = 48_000;
        sc.app.status.out_format = "s32".into();
        sc.app.now_meta.bit_depth = 24;
        with_chain(
            &mut sc,
            AudioGraph {
                path: vec![
                    node("mpv", NodeRole::Stream, 44_100, "S32LE"),
                    node("Loopback", NodeRole::Intermediate, 48_000, "F32LE"),
                    node("Studio DAC", NodeRole::Device, 48_000, "S32LE"),
                ],
                ..AudioGraph::default()
            },
        );
        sc.app.mode = Mode::Graph;
        let out = text(&mut sc.app, 100, 26);
        assert!(out.contains("⚠ Loopback"), "the row is marked: {out}");
        assert!(
            out.contains("Loopback is resampling."),
            "and named in words: {out}"
        );
        assert!(
            !out.contains("⚠ Studio DAC"),
            "the device behind it is at 48 kHz too and is not the cause: {out}"
        );
    }

    #[test]
    fn a_graph_that_could_not_be_read_explains_itself_on_screen() {
        // Goal: a machine with no PipeWire tools must get a sentence, not an
        // empty box - an empty overlay reads as priel being broken.
        let mut sc = screen();
        sc.to_app
            .send(FromWorker::AudioGraph(Err(GraphError::NotInstalled)))
            .expect("send");
        sc.app.drain_worker();
        sc.app.mode = Mode::Graph;
        let out = text(&mut sc.app, 100, 26);
        assert!(out.contains("pw-dump"), "{out}");
        assert!(out.contains("PipeWire"), "and what to install: {out}");
    }

    #[test]
    fn the_reference_lists_the_key_that_opens_the_graph() {
        // Goal: the bottom row drops optional hints on a narrow terminal, so
        // `?` is the only place a binding is guaranteed to be findable. A key
        // that is nowhere in there is a key nobody discovers.
        let mut sc = screen();
        sc.app.mode = Mode::Help;
        let out = text(&mut sc.app, 100, 30);
        assert!(out.contains("the output report"), "{out}");
    }

    #[test]
    fn clicking_the_graph_hint_opens_the_same_overlay_the_key_does() {
        // Goal: a key press and a click must run the same code. Going through
        // the published hit box is what proves the two paths have not drifted.
        let mut sc = screen();
        let _ = draw(&mut sc.app, 200, 20);
        let (rect, _) = *sc
            .app
            .hits
            .iter()
            .find(|(_, h)| *h == Hit::Graph)
            .expect("the graph hint is clickable");
        sc.app.on_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: rect.x,
            row: rect.y,
            modifiers: crossterm::event::KeyModifiers::NONE,
        });
        assert_eq!(sc.app.mode, Mode::Graph);
        assert!(
            matches!(sc.from_app.try_recv(), Ok(ToWorker::ReadAudioGraph)),
            "and asks the worker, exactly as the key press does"
        );
    }

    #[test]
    fn the_graph_overlay_says_it_is_reading_while_the_worker_is() {
        // Goal: the read is a subprocess on another thread, so there is always a
        // moment with no answer yet. That moment must say so rather than look
        // like an empty result.
        let mut sc = screen();
        sc.app.mode = Mode::Graph;
        let out = text(&mut sc.app, 100, 26);
        assert!(out.contains("Reading"), "{out}");
    }

    /// Three devices, the middle one a plausible DAC.
    fn devices() -> Vec<priel_player::AudioDevice> {
        [
            ("auto", "Autoselect device"),
            ("pipewire/some.dac", "A Nice DAC Pro"),
            ("alsa/hdmi:CARD=HDMI", "HDMI Audio Output"),
        ]
        .iter()
        .map(|(n, d)| priel_player::AudioDevice {
            name: (*n).to_string(),
            description: (*d).to_string(),
        })
        .collect()
    }

    #[test]
    fn the_device_picker_names_every_device_and_marks_the_one_in_use() {
        // Goal: the whole issue in one frame. The identifier is what --device
        // takes and the description is what makes it recognisable, so both have
        // to be on screen, and the row already in use has to stand out.
        let mut sc = screen();
        sc.app.favorites = vec![track(1, "Hidden Title")];
        sc.app.set_devices_for_test(devices());
        sc.app.status.audio_device = "pipewire/some.dac".into();
        sc.app.mode = Mode::Devices;

        let out = text(&mut sc.app, 100, 20);
        assert!(out.contains("Output device"), "{out}");
        assert!(out.contains("pipewire/some.dac"), "{out}");
        assert!(out.contains("A Nice DAC Pro"), "{out}");
        assert!(out.contains("HDMI Audio Output"), "{out}");
        assert!(
            out.contains("* pipewire/some.dac"),
            "the device in use should be marked: {out}"
        );
        assert!(
            !out.contains("* auto"),
            "and only that one should be: {out}"
        );
        assert!(!out.contains("Hidden Title"), "the list is covered: {out}");
    }

    #[test]
    fn the_device_picker_says_the_choice_is_kept_and_what_overrides_it() {
        // Goal: this footer used to apologise - the choice was for the session
        // and a flag was the only way to keep one. It is kept now, and the
        // footer owes the reader both halves of the new rule: that it outlives
        // the session, and that a flag still wins for one run.
        let mut sc = screen();
        sc.app.set_devices_for_test(devices());
        sc.app.mode = Mode::Devices;
        let out = text(&mut sc.app, 100, 20);
        assert!(!out.contains("this session only"), "{out}");
        assert!(out.contains("kept"), "{out}");
        assert!(
            out.contains("--device") && out.contains("--shared"),
            "both directions are answerable from the command line: {out}"
        );
        assert!(out.contains("to close"), "{out}");
    }

    #[test]
    fn every_device_row_on_screen_is_clickable_where_it_was_drawn() {
        // Goal: the rows are the only clickable thing in this overlay, and a hit
        // box that drifted from what was painted would switch the output to a
        // device other than the one under the pointer.
        let mut sc = screen();
        sc.app.set_devices_for_test(devices());
        sc.app.mode = Mode::Devices;
        let lines = draw(&mut sc.app, 100, 20);

        assert_eq!(sc.app.device_rows.len(), 3, "one hit box per drawn row");
        for (rect, index) in sc.app.device_rows.clone() {
            let painted = &lines[rect.y as usize];
            assert!(
                painted.contains(&sc.app.devices()[index].name),
                "row {index} claims a line that does not show it: {painted}"
            );
        }
    }

    #[test]
    fn an_empty_device_list_says_so_rather_than_showing_a_blank_box() {
        // Goal: a build without libmpv has nothing to list, and an empty box
        // reads as a bug rather than as an answer.
        let mut sc = screen();
        sc.app.mode = Mode::Devices;
        let out = text(&mut sc.app, 100, 20);
        assert!(
            out.contains("No output devices were reported"),
            "the empty case is itself the answer: {out}"
        );
        assert!(sc.app.device_rows.is_empty(), "nothing to click");
    }

    #[test]
    fn an_empty_log_says_so_rather_than_showing_a_blank_box() {
        // Goal: an empty overlay reads as broken. Nothing recorded is itself
        // the answer to "what went wrong", and worth saying in words.
        let mut sc = screen();
        sc.app.mode = Mode::Log;
        let out = text(&mut sc.app, 100, 26);
        assert!(out.contains("Nothing recorded yet"), "{out}");
    }

    #[test]
    fn the_overlay_stacks_into_one_column_on_a_narrow_terminal() {
        // Goal: two columns on a narrow screen clip every description in half.
        // Stacking keeps the text readable instead.
        let mut sc = screen();
        sc.app.mode = Mode::Help;
        let narrow = text(&mut sc.app, 60, 40);
        assert!(narrow.contains("Views"), "{narrow}");
        assert!(narrow.contains("Mouse"), "{narrow}");
        assert!(narrow.contains("to close"), "{narrow}");
    }

    #[test]
    fn a_tiny_terminal_renders_without_panicking() {
        // Goal: every rect here is computed by hand from the frame size. A
        // terminal smaller than the layout expects must clamp, not overflow.
        for (w, h) in [(1u16, 1u16), (5, 3), (20, 5), (40, 6)] {
            let mut sc = screen();
            sc.app.favorites = vec![track(1, "T")];
            sc.app.now_playing = Some(track(1, "T"));
            let _ = draw(&mut sc.app, w, h);
            sc.app.mode = Mode::Help;
            let _ = draw(&mut sc.app, w, h);
            sc.app.recent.push("a line that will not fit\n".to_string());
            sc.app.mode = Mode::Log;
            let _ = draw(&mut sc.app, w, h);
            with_chain(
                &mut sc,
                AudioGraph {
                    path: vec![node(
                        "a very long device description",
                        NodeRole::Device,
                        96_000,
                        "S24_3LE",
                    )],
                    ..AudioGraph::default()
                },
            );
            sc.app.mode = Mode::Graph;
            let _ = draw(&mut sc.app, w, h);
        }
    }

    // ---- render feeds the mouse ----

    #[test]
    fn rendering_publishes_hit_boxes_that_clicking_a_tab_then_uses() {
        // Goal: the round trip that makes the mouse work - the renderer records
        // geometry, the app acts on it. Testing them apart would miss a drift
        // between the two.
        let mut sc = screen();
        let _ = draw(&mut sc.app, 120, 12);
        let (rect, _) = *sc
            .app
            .hits
            .iter()
            .find(|(_, h)| *h == Hit::View(View::Search))
            .expect("the search tab should be clickable");

        sc.app.on_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: rect.x + 1,
            row: rect.y,
            modifiers: crossterm::event::KeyModifiers::NONE,
        });
        assert_eq!(sc.app.view, View::Search);
    }

    #[test]
    fn the_reload_control_is_painted_where_a_click_on_it_lands() {
        // Goal: every action has to be reachable with the mouse as well as from
        // the keyboard, and a control whose hit box has drifted from what was
        // drawn is reachable from neither.
        let mut sc = screen();
        let out = text(&mut sc.app, 120, 12);
        assert!(out.contains('↻'), "the control has to be visible: {out}");
        let (rect, _) = *sc
            .app
            .hits
            .iter()
            .find(|(_, h)| *h == Hit::Reload)
            .expect("reload should be clickable");
        assert!(rect.width > 0, "and have somewhere to click");
    }

    #[test]
    fn the_list_rect_recorded_by_the_renderer_maps_clicks_to_rows() {
        // Goal: `list_inner` is written during render and read by the click
        // handler; if the layout moves and this does not, clicks hit the wrong
        // row.
        let mut sc = screen();
        sc.app.favorites = (0..8).map(|i| track(i, "T")).collect();
        let _ = draw(&mut sc.app, 120, 14);
        let inner = sc.app.list_inner;
        assert!(inner.height > 0, "the list must have been given a rect");

        sc.app.on_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: inner.x + 1,
            row: inner.y + 2,
            modifiers: crossterm::event::KeyModifiers::NONE,
        });
        assert_eq!(sc.app.selected, 2, "the third visible row");
    }

    #[test]
    fn a_click_on_the_painted_bar_seeks_to_the_fraction_it_landed_on() {
        // Goal: `progress_rect` is written by the renderer and read by the click
        // handler, and a click that lands on the wrong seconds is invisible in a
        // screenshot. The bar has moved between layouts twice now, so every
        // layout there is gets asked: no column, a column, and a column the
        // listener collapsed. Method: render a real frame, read the cells the
        // rect covers, then ask what a click on a known cell means.
        for (w, h, collapsed) in [
            (80u16, 24u16, false),
            (WIDE_COLS, 30, false),
            (WIDE_COLS, 30, true),
            (200, 40, false),
        ] {
            let mut sc = queued(6, 2);
            if collapsed {
                sc.app.on_key(collapse());
            }
            sc.app.now_playing = Some(track(1, "Blue in Green"));
            // The listing's length is what a seek is a fraction of, so the
            // track says 200s and mpv is left believing something else - which
            // is the ordinary state of a stream whose size is not advertised.
            sc.app.now_playing.as_mut().expect("just set").duration_secs = 200;
            sc.app.status.duration = 70.0;
            // A quarter of the way in, so the rect has both a filled end and an
            // empty one and covering the wrong cells shows up as either.
            sc.app.status.position = 50.0;

            let bar = painted_bar(&mut sc.app, w, h);
            assert!(
                bar.starts_with('█') && bar.ends_with(' '),
                "the rect must cover the bar that was painted, from its filled \
                 end to its empty one: {bar:?} at {w}x{h}, collapsed={collapsed}"
            );
            // No figure of any kind: the times are laid out beside the bar now,
            // and `Gauge` prints its own percentage unless the label is cleared.
            assert!(
                !bar.chars().any(|c| c.is_ascii_digit()),
                "the rect a seek is measured within must cover the bar alone: \
                 {bar:?} at {w}x{h}"
            );

            let pr = sc.app.progress_rect;
            assert!(pr.width > 0, "the bar must have a rect at {w}x{h}");
            assert_eq!(sc.app.click_at(pr.x, pr.y), Click::Seek(0.0), "at {w}x{h}");
            assert_eq!(
                sc.app.click_at(pr.x + pr.width / 2, pr.y),
                Click::Seek(100.0),
                "halfway along the bar is halfway through the track at {w}x{h}"
            );
            assert_ne!(
                sc.app.click_at(pr.x + pr.width, pr.y),
                Click::Seek(200.0),
                "the cell past the end of the bar is not the end of the track \
                 at {w}x{h}"
            );
        }
    }

    #[test]
    fn the_two_times_sit_at_the_edges_however_wide_the_terminal_is() {
        // Goal: audit item 8. `Gauge` centres its label, so the elapsed time -
        // the one number a listener glances at over and over - sat near column
        // 34 in an 80-cell terminal and near column 94 in a 200-cell one, and
        // slid across the screen while the window was being resized. Method:
        // render the same second of the same track at two widths and measure
        // each figure from its own edge.
        let mut elapsed_at = Vec::new();
        for w in [80u16, 200] {
            let mut sc = screen();
            sc.app.now_playing = Some(track(1, "Blue in Green"));
            sc.app.now_playing.as_mut().expect("just set").duration_secs = 245;
            sc.app.status.position = 61.0;

            let out = draw(&mut sc.app, w, 24);
            let bar_row = out.get(block::bar(24)).map_or(String::new(), Clone::clone);
            elapsed_at.push(col_of(&bar_row, "1:01"));
            assert!(
                bar_row.ends_with("4:05 \u{2502}"),
                "the length is not against the right edge at {w}: {bar_row:?}"
            );
        }
        assert_eq!(
            elapsed_at[0], elapsed_at[1],
            "the elapsed time moved when the terminal got wider"
        );
        assert!(
            elapsed_at[0] <= 3,
            "and it belongs against the left edge, not at column {}",
            elapsed_at[0]
        );
    }

    #[test]
    fn the_bar_does_not_move_when_the_elapsed_time_grows_a_digit() {
        // Goal: the same drift again, in time rather than in width. Sizing the
        // time columns by the elapsed figure looks equivalent and is not: on a
        // track past ten minutes the left column widens as `9:59` becomes
        // `10:00`, the bar shifts a cell under a pointer that is already aiming,
        // and every seek after that is measured within a different rect. Method:
        // render one long track at two moments either side of that carry.
        let mut rects = Vec::new();
        for pos in [61.0, 605.0] {
            let mut sc = screen();
            sc.app.now_playing = Some(track(1, "Shine On You Crazy Diamond"));
            sc.app.now_playing.as_mut().expect("just set").duration_secs = 1103;
            sc.app.status.position = pos;
            let _ = draw(&mut sc.app, 80, 24);
            rects.push(sc.app.progress_rect);
        }
        assert_eq!(
            rects[0], rects[1],
            "the bar moved between 1:01 and 10:05 of the same track"
        );
    }

    // ---- one breakpoint: the queue takes the column beside the list ----

    /// The cells of one rectangle of a rendered frame, row by row and untrimmed.
    ///
    /// Untrimmed on purpose: a column is read by slicing rows at a cell offset,
    /// and trimming the right-hand edge first makes those offsets meaningless.
    fn rect_text(app: &mut App, w: u16, h: u16, r: Rect) -> Vec<String> {
        let mut term = Terminal::new(TestBackend::new(w, h)).expect("backend");
        term.draw(|f| render(f, app)).expect("render");
        let buf = term.backend().buffer().clone();
        (r.y..r.y.saturating_add(r.height))
            .map(|y| {
                (r.x..r.x.saturating_add(r.width))
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect()
            })
            .collect()
    }

    /// The cells of the right-hand column, at a width that has one.
    fn column_text(app: &mut App, w: u16, h: u16) -> Vec<String> {
        rect_text(
            app,
            w,
            h,
            Rect {
                x: w - QUEUE_COLS,
                y: 0,
                width: QUEUE_COLS,
                height: h,
            },
        )
    }

    /// A flat-red cover for the track that is playing.
    fn with_cover(sc: &mut Screen, id: u64) {
        let side = 16;
        let mut rgb = Vec::new();
        for _ in 0..side * side {
            rgb.extend_from_slice(&[200, 30, 30]);
        }
        sc.app.cover = Some((
            id,
            crate::art::Image {
                width: side,
                height: side,
                rgb,
            },
        ));
    }

    #[test]
    fn the_cover_draws_beside_the_text_and_the_text_stays_put() {
        // Goal: issue #29. The cover takes a column on the left of the box and
        // the three facts stay bottom-aligned beside it, so what a listener
        // glances at without looking for it does not move when the art arrives -
        // which is settled decision 10, applied to a taller box. Method: render
        // the same track with and without the cover on a terminal tall enough
        // for it, and check the three rows landed on the same rows off the
        // bottom either way, with half blocks to their left only when the cover
        // is there.
        let mut with = screen();
        with.app.now_playing = Some(track(1, "Reckoner"));
        with.app.status.position = 61.0;
        with_cover(&mut with, 1);
        let framed = draw(&mut with.app, 100, 40);

        let mut without = screen();
        without.app.now_playing = Some(track(1, "Reckoner"));
        without.app.status.position = 61.0;
        without.app.cover_mode = CoverMode::Hidden;
        let bare = draw(&mut without.app, 100, 40);

        // Each fact is the same number of rows off the bottom either way. Found
        // by its own words rather than by the whole row, because with the cover
        // those rows also carry half blocks to the left.
        let row_off = |frame: &[String], needle: &str| {
            let i = frame
                .iter()
                .rposition(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("{needle:?} is nowhere: {frame:?}"));
            frame.len() - i
        };
        for needle in ["Reckoner", "1:01", "OUT \u{2014}"] {
            assert_eq!(
                row_off(&framed, needle),
                row_off(&bare, needle),
                "{needle:?} moved off the bottom when the cover arrived"
            );
        }
        assert!(
            framed.iter().any(|l| l.contains('\u{2580}')),
            "no cover was drawn: {framed:?}"
        );
        assert!(
            !bare.iter().any(|l| l.contains('\u{2580}')),
            "a cover was drawn with the column folded: {bare:?}"
        );
    }

    #[test]
    fn the_full_pane_cover_replaces_the_list() {
        // Goal: the full-pane mode gives the list pane over to the art. The proof
        // is that the list's own click region is cleared - a click lands on no
        // row, because none are drawn - while half blocks fill the pane. The
        // now-playing box keeps its own thumbnail, so the cover glyph alone is not
        // proof the list went; `list_inner` being empty is.
        let mut sc = screen();
        sc.app.now_playing = Some(track(1, "Reckoner"));
        with_cover(&mut sc, 1);
        sc.app.cover_mode = CoverMode::FullPane;
        let framed = draw(&mut sc.app, 100, 40);
        assert_eq!(
            sc.app.list_inner,
            Rect::default(),
            "a row was left clickable behind the full-pane art"
        );
        assert!(
            framed.iter().any(|l| l.contains('\u{2580}')),
            "no full-pane cover was drawn: {framed:?}"
        );
    }

    /// A track playing on a terminal that takes real pictures, its art in hand
    /// both ways.
    fn with_picture(mode: CoverMode) -> Screen {
        let mut sc = screen();
        sc.app.now_playing = Some(track(1, "Reckoner"));
        with_cover(&mut sc, 1);
        sc.app.cover_payload = Some((
            1,
            crate::graphics::Payload::Kitty {
                id: 1,
                transmit: b"PIC".to_vec(),
            },
        ));
        sc.app.cover_mode = mode;
        sc
    }

    #[test]
    fn no_picture_stands_in_front_of_an_overlay() {
        // Goal: a real picture is drawn by the terminal over whatever text is in
        // its cells, so an overlay under one is an overlay that cannot be read.
        // The art stays, as half blocks: those are text, and the overlay covers
        // them like any other. Method: each overlay in turn, over the full pane
        // and over the box, and then closed again.
        for cover in [CoverMode::FullPane, CoverMode::Thumbnail] {
            let mut sc = with_picture(cover);
            let blocks = |rows: &[String]| rows.iter().any(|l| l.contains('\u{2580}'));
            let bare = draw(&mut sc.app, 160, 48);
            let place = sc.app.cover_rect;
            assert!(place.width > 0, "{cover:?}: a picture to begin with");
            assert!(!blocks(&bare), "{cover:?}: and nothing drawn under it");

            for mode in [
                Mode::Help,
                Mode::Log,
                Mode::Graph,
                Mode::SetupAudio,
                Mode::CodecSwitch,
                Mode::Devices,
                Mode::Themes,
                Mode::Credentials,
                Mode::Login,
                Mode::Prompt,
                Mode::Confirm,
                Mode::AddTo,
            ] {
                let themes = mode == Mode::Themes;
                let named = format!("{cover:?}, {mode:?}");
                sc.app.mode = mode;
                let rows = draw(&mut sc.app, 160, 48);
                assert_eq!(sc.app.cover_rect, Rect::default(), "{named}");
                if themes {
                    assert!(blocks(&rows), "{cover:?}: the art is still there");
                }
            }
            sc.app.mode = Mode::Normal;
            let _ = draw(&mut sc.app, 160, 48);
            assert_eq!(sc.app.cover_rect, place, "{cover:?}: and it comes back");
        }
    }

    #[test]
    fn a_tip_is_not_drawn_behind_the_picture() {
        // Goal: the row under the search view's edit button is the first row of
        // the pane, which a full-pane picture has. The tip goes above instead.
        let mut sc = with_picture(CoverMode::FullPane);
        sc.app.view = View::Search;
        sc.app.search_query = "a query long enough to reach the art".into();
        sc.app.search_tracks = vec![track(3, "Milestones")];
        let _ = draw(&mut sc.app, 160, 48);
        let button = sc
            .app
            .hits
            .iter()
            .find(|(_, h)| *h == Hit::EditSearch)
            .map(|(r, _)| *r)
            .expect("the button");
        assert!(
            sc.app.cover_rect.x < button.right(),
            "the art has to be under it for this to mean anything"
        );
        point_at(&mut sc.app, button.x, button.y);
        let rows = draw(&mut sc.app, 160, 48);
        assert!(rows[0].contains("Edit the search · press i"), "{rows:?}");
    }

    #[test]
    fn going_to_a_list_brings_the_list_out_from_behind_the_cover() {
        // Goal: a tab that was pressed and changed nothing on screen reads as a
        // tab that did not work. Method: every way of asking for a list, from
        // behind the full-pane cover, and then whether there are rows to click.
        let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        for press in [
            key('1'),
            key('2'),
            key('3'),
            key('4'),
            key('/'),
            key('i'),
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
        ] {
            let mut sc = with_picture(CoverMode::FullPane);
            let _ = draw(&mut sc.app, 160, 48);
            assert_eq!(sc.app.list_inner, Rect::default(), "covered to begin with");
            sc.app.on_key(press);
            let _ = draw(&mut sc.app, 160, 48);
            assert!(sc.app.list_inner.height > 0, "{press:?} showed no list");
            assert_eq!(sc.app.cover_mode, CoverMode::Thumbnail, "{press:?}");
        }

        // The tabs themselves, and opening what is in a list.
        let mut sc = with_picture(CoverMode::FullPane);
        let _ = draw(&mut sc.app, 160, 48);
        click_hit(&mut sc.app, Hit::View(View::Playlists));
        assert_eq!(sc.app.cover_mode, CoverMode::Thumbnail);
        sc.app.playlists = vec![Playlist {
            uuid: "u".into(),
            title: "Deep Cuts".into(),
            num_tracks: 18,
            duration_secs: 60,
        }];
        sc.app.cover_mode = CoverMode::FullPane;
        sc.app
            .on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(sc.app.view, View::PlaylistTracks);
        assert_eq!(sc.app.cover_mode, CoverMode::Thumbnail);

        // A cover that was hidden was hidden on purpose.
        sc.app.cover_mode = CoverMode::Hidden;
        sc.app.on_key(key('1'));
        assert_eq!(sc.app.cover_mode, CoverMode::Hidden);
    }

    #[test]
    fn the_full_pane_cover_shows_a_placeholder_when_nothing_plays() {
        // Goal: the chosen behaviour with no cover to show is a centred word, not
        // a blank pane and not a fall back to the list. The list still gives way
        // (its region is cleared), and the word is on screen.
        let mut sc = screen();
        sc.app.cover_mode = CoverMode::FullPane;
        let framed = draw(&mut sc.app, 100, 40);
        assert_eq!(
            sc.app.list_inner,
            Rect::default(),
            "the list did not give way to the empty full pane"
        );
        assert!(
            framed.iter().any(|l| l.contains("Nothing playing")),
            "no placeholder shown in the empty full pane: {framed:?}"
        );
    }

    #[test]
    fn the_cover_box_holds_its_height_while_the_art_loads() {
        // Goal: issue #49. The art arrives a moment after the track, and the box
        // must not collapse and then jump back when it lands - it does that on
        // nearly every track change. A track with a cover id but no decoded image
        // yet reserves the cover column just as a held cover does; only a track
        // with no art at all folds it.
        let tall = Rect {
            x: 0,
            y: 0,
            width: 100,
            height: 40,
        };

        let mut sc = screen();
        // A cover id, but the image has not arrived (a fetch in flight).
        sc.app.now_playing = Some(Track {
            cover: "art-id".into(),
            ..track(1, "Reckoner")
        });
        assert!(
            sc.app.now_playing_has_cover(),
            "a track with a cover id has art coming"
        );
        let loading = super::now_playing_rows(tall, &sc.app);
        assert!(
            loading > 5,
            "the box holds the tall cover height while loading"
        );

        // The same track once the image is in: the height does not change.
        with_cover(&mut sc, 1);
        assert_eq!(
            super::now_playing_rows(tall, &sc.app),
            loading,
            "the box is the same height loaded as loading, so it does not jump"
        );

        // Rendering the loading state draws a placeholder, not the half-block art.
        let mut sc2 = screen();
        sc2.app.now_playing = Some(Track {
            cover: "art-id".into(),
            ..track(1, "Reckoner")
        });
        let framed = draw(&mut sc2.app, 100, 40);
        assert!(
            !framed.iter().any(|l| l.contains('\u{2580}')),
            "no half-block art is painted while it is still loading: {framed:?}"
        );

        // A track with no cover id at all folds the column.
        let mut bare = screen();
        bare.app.now_playing = Some(track(2, "Weird Fishes"));
        assert!(!bare.app.now_playing_has_cover(), "no cover id, no art");
        assert_eq!(
            super::now_playing_rows(tall, &bare.app),
            5,
            "a track with no art folds the cover column"
        );
    }

    #[test]
    fn a_short_terminal_gets_no_cover_and_keeps_its_list() {
        // Goal: the height breakpoint, the same shape the queue column has one
        // axis over. A listener on a short terminal never pays rows for the art.
        // Method: the same cover on a short terminal and a tall one, comparing
        // the rows the list was given.
        let mut sc = screen();
        sc.app.now_playing = Some(track(1, "Reckoner"));
        with_cover(&mut sc, 1);

        let _ = draw(&mut sc.app, 100, 24);
        let short = sc.app.list_inner.height;
        let short_frame = draw(&mut sc.app, 100, 24);
        assert!(
            !short_frame.iter().any(|l| l.contains('\u{2580}')),
            "a short terminal drew the cover anyway: {short_frame:?}"
        );

        let _ = draw(&mut sc.app, 100, 40);
        let tall = sc.app.list_inner.height;
        assert!(
            draw(&mut sc.app, 100, 40)
                .iter()
                .any(|l| l.contains('\u{2580}')),
            "a tall terminal did not draw the cover"
        );
        assert!(
            tall < short + 40 - 24,
            "the tall terminal spent none of its extra height on the cover"
        );
    }

    #[test]
    fn the_cover_folds_away_by_key_and_by_control() {
        // Goal: the cover cycle still reaches a fold, the same way the queue
        // column does - a listener who wants the rows for the list has to be able
        // to say so, at any size. Method: on a terminal tall enough for the art,
        // walk the three-way cycle by key and by control and read whether the half
        // blocks are there. The box thumbnail and the full pane both draw them, so
        // `has_art` reads shown-versus-hidden, which is the fold.
        let mut sc = screen();
        sc.app.now_playing = Some(track(1, "Reckoner"));
        with_cover(&mut sc, 1);

        let has_art = |sc: &mut Screen| {
            draw(&mut sc.app, 120, 40)
                .iter()
                .any(|l| l.contains('\u{2580}'))
        };

        // Default is the box thumbnail: shown.
        assert!(has_art(&mut sc), "the cover is shown by default");
        // Thumbnail -> full pane: still shown, now filling the list.
        press(&mut sc.app, 'C');
        assert!(has_art(&mut sc), "the full pane stopped showing the art");
        // Full pane -> hidden: folded away.
        press(&mut sc.app, 'C');
        assert!(!has_art(&mut sc), "the key did not fold it away");
        // Hidden -> thumbnail: back to the start.
        press(&mut sc.app, 'C');
        assert!(has_art(&mut sc), "the key did not bring it back");

        // The header control runs the same cycle: from the thumbnail, one click
        // to the full pane (still shown), a second to hidden (folded).
        let _ = draw(&mut sc.app, 120, 40);
        click_hit(&mut sc.app, Hit::CoverArt);
        assert!(
            has_art(&mut sc),
            "the control's full pane stopped showing the art"
        );
        let _ = draw(&mut sc.app, 120, 40);
        click_hit(&mut sc.app, Hit::CoverArt);
        assert!(!has_art(&mut sc), "the control did not fold it away");
    }

    #[test]
    fn the_cover_control_is_only_offered_where_the_cover_can_appear() {
        // Goal: a control that did nothing where it was clicked is the defect
        // `x` and the queue toggle both avoid. Below the height breakpoint the
        // cover cannot be drawn, so its control is not there to click. Method:
        // read the header's hit boxes at a short and a tall terminal.
        let mut sc = screen();
        sc.app.now_playing = Some(track(1, "Reckoner"));
        with_cover(&mut sc, 1);

        let _ = draw(&mut sc.app, 120, 24);
        assert!(
            !sc.app.hits.iter().any(|(_, h)| *h == Hit::CoverArt),
            "a short terminal offered a control that would do nothing"
        );

        let _ = draw(&mut sc.app, 120, 40);
        assert!(
            sc.app.hits.iter().any(|(_, h)| *h == Hit::CoverArt),
            "a tall terminal did not offer the control"
        );
    }

    #[test]
    fn no_cover_no_taller_box() {
        // Goal: the queue column's precedent - shown only when there is
        // something to show. A track with no cover, or a cover still arriving,
        // must not reserve empty rows the list could use. Method: a tall
        // terminal with a playing track and no cover.
        let mut sc = screen();
        sc.app.now_playing = Some(track(1, "Reckoner"));
        let _ = draw(&mut sc.app, 100, 40);
        let bare = sc.app.list_inner.height;

        with_cover(&mut sc, 1);
        let _ = draw(&mut sc.app, 100, 40);
        let covered = sc.app.list_inner.height;
        assert!(
            covered < bare,
            "the box did not grow for a cover that arrived: {covered} vs {bare}"
        );
    }

    /// A playing track with a spectrum at full height.
    fn with_spectrum() -> Screen {
        let mut sc = screen();
        sc.app.now_playing = Some(track(1, "Reckoner"));
        sc.app.status.position = 61.0;
        sc.app.spectrum_on = true;
        let loud = priel_player::Bands {
            pts_secs: 0.0,
            levels_db: [-10.0; priel_player::BAND_COUNT],
        };
        for _ in 0..30 {
            sc.app
                .bars
                .step(Some(&loud), std::time::Duration::from_millis(33));
        }
        sc
    }

    #[test]
    fn the_spectrum_fills_the_rows_above_the_facts_and_moves_none_of_them() {
        // Goal: settled decision 10 again, for the second thing that makes the
        // box tall. Method: the same track with and without the bars, and the
        // rows between the border and the title read one by one.
        let mut sc = with_spectrum();
        let framed = draw(&mut sc.app, 100, 40);
        for (at, needle) in [
            (block::title(40), "Reckoner"),
            (block::bar(40), "1:01"),
            (block::readout(40), "OUT \u{2014}"),
        ] {
            assert!(framed[at].contains(needle), "{:?}", framed[at]);
        }
        let place = sc.app.spectrum_rect;
        assert_eq!(usize::from(place.bottom()) + 1, block::title(40));
        assert_eq!(place.height, 4);
        let gap = &framed[usize::from(place.bottom())];
        assert_eq!(gap.replace('\u{2502}', "").trim(), "", "one blank row");
        assert_eq!(
            framed[usize::from(place.bottom() - 1)]
                .matches(" \u{2588}\u{2588}")
                .count(),
            32,
            "two cells wide with one between, from one border to the other"
        );
        assert!(
            framed[usize::from(place.y)].contains('\u{2588}'),
            "the loudest band reaches the top row"
        );

        // With a cover beside it, and neither in the other's way.
        with_cover(&mut sc, 1);
        let _ = draw(&mut sc.app, 100, 40);
        assert_eq!(sc.app.spectrum_rect.x, place.x + 17);
        assert_eq!(sc.app.spectrum_bars, 27, "fewer bars, and still full width");
        assert_eq!(sc.app.spectrum_rect.y, place.y);
    }

    #[test]
    fn no_spectrum_where_it_is_not_wanted_or_there_is_no_room() {
        // Goal: rows are taken from the list only for bars that will be drawn,
        // and a zero rect is what stops the player measuring. Method: take away
        // one condition at a time.
        for (what, w, h, change) in [
            ("off", 100, 40, (|a| a.spectrum_on = false) as fn(&mut App)),
            ("nothing playing", 100, 40, |a| a.now_playing = None),
            ("too short", 100, 29, |_| {}),
            ("too narrow", 37, 40, |_| {}),
        ] {
            let mut sc = with_spectrum();
            let _ = draw(&mut sc.app, w, 40);
            change(&mut sc.app);
            let area = Rect::new(0, 0, w, h);
            assert_eq!(super::now_playing_rows(area, &sc.app), 5, "{what}");
            let _ = draw(&mut sc.app, w, h);
            assert_eq!(sc.app.spectrum_rect, Rect::default(), "{what}");
        }
    }

    #[test]
    fn the_spectrum_has_as_many_bars_as_fill_the_box() {
        // Goal: the bars reach across the box at any width, and even the
        // narrowest layout has a spectrum worth the name. Method: from the narrowest
        // width the interface is held to and well past any real one, by a step that
        // leaves every remainder, with a cover beside the bars.
        let mut last = 0;
        for w in (60..=400).step_by(5) {
            let mut sc = with_spectrum();
            with_cover(&mut sc, 1);
            let _ = draw(&mut sc.app, w, 40);
            let (place, count) = (sc.app.spectrum_rect, sc.app.spectrum_bars);
            let spare = w - 1 - place.right();
            let pitch = place.width / count;
            assert!(spare < pitch, "{w}: {spare} columns left over");
            assert!((super::BARS_MIN..=super::BARS_MAX).contains(&count), "{w}");
            assert!(pitch > super::BAR_PITCH || count >= last, "{w}: lost a bar");
            last = count;
        }
    }

    #[test]
    fn the_spectrum_control_sits_by_the_covers_and_only_where_it_can_act() {
        // Goal: the hit box is the painted glyph, and a control that would do
        // nothing where it was clicked is not drawn.
        let mut sc = with_spectrum();
        assert_eq!(painted(&mut sc.app, 120, 40, Hit::Spectrum), " \u{25a5} ");
        click_hit(&mut sc.app, Hit::Spectrum);
        assert!(!sc.app.spectrum_on);
        let _ = draw(&mut sc.app, 120, 24);
        assert!(!sc.app.hits.iter().any(|(_, h)| *h == Hit::Spectrum));
    }

    #[test]
    fn the_now_playing_block_is_a_box_along_the_bottom_at_every_width() {
        // Goal: the block is the bottom of the screen whatever the terminal is,
        // so a listener who resizes finds the same four facts in the same place
        // rather than a second layout to learn - and the box around them is
        // what says where the section starts and stops. Method: a real frame at
        // three widths, read row by row off the bottom.
        for (w, h) in [(80u16, 24u16), (WIDE_COLS, 30), (200, 40)] {
            let mut sc = screen();
            sc.app.now_playing = Some(track(1, "Blue in Green"));
            sc.app.status.duration = 245.0;
            let out = draw(&mut sc.app, w, h);

            assert!(
                out[block::top(h)].starts_with("\u{250c} Now playing "),
                "the box is not named at {w}x{h}: {:?}",
                out[block::top(h)]
            );
            assert!(
                out[block::title(h)].contains("Blue in Green"),
                "what is playing at {w}x{h}: {:?}",
                out[block::title(h)]
            );
            assert!(
                out[block::bar(h)].starts_with("\u{2502} 0:00")
                    && out[block::bar(h)].ends_with("4:05 \u{2502}"),
                "the bar at {w}x{h}: {:?}",
                out[block::bar(h)]
            );
            assert!(
                out[block::readout(h)].contains("OUT \u{2014}"),
                "the readout at {w}x{h}: {:?}",
                out[block::readout(h)]
            );
            // Below the box, not inside it: the keys are not a fact about what
            // is playing.
            assert!(
                out[block::keys(h)].contains("[q] quit"),
                "the reference at {w}x{h}: {:?}",
                out[block::keys(h)]
            );
            assert!(
                !out[block::keys(h)].contains('\u{2502}'),
                "the reference is inside the box at {w}x{h}: {:?}",
                out[block::keys(h)]
            );
            assert_eq!(
                usize::from(sc.app.progress_rect.y),
                block::bar(h),
                "the bar is the middle row of the box at {w}x{h}"
            );
        }
    }

    #[test]
    fn the_now_playing_line_and_a_track_row_name_the_pair_in_the_same_order() {
        // Goal: audit finding 7. The list led with the title and the now-playing
        // line led with the artist, so one pair of facts had two orders eight
        // rows apart. Method: render a track that is both playing and visible in
        // the list, and ask each line which name it reached first. Measured in
        // one frame rather than asserted as two literals, so the two lines
        // cannot be changed apart.
        let mut sc = screen();
        sc.app.favorites = vec![track(1, "Everything In Its Right Place")];
        sc.app.now_playing = Some(track(1, "Everything In Its Right Place"));
        let out = draw(&mut sc.app, 120, 24);

        let order = |line: &str| {
            let title = line.find("Everything In Its Right Place");
            let artist = line.find("Artist");
            match (title, artist) {
                (Some(t), Some(a)) => t < a,
                _ => panic!("both names must be on the line: {line:?}"),
            }
        };
        let row = out
            .iter()
            .find(|l| l.contains("Everything In Its Right Place") && l.contains('│'))
            .map_or_else(|| panic!("no track row: {out:?}"), Clone::clone);
        let now = out[block::title(24)].clone();
        assert_eq!(
            order(&row),
            order(&now),
            "the row {row:?} and the now-playing line {now:?} disagree"
        );
        assert!(order(&now), "and both lead with the title");
    }

    /// A box that goes over the screen: what to call it, how wide it should come
    /// out, and how a listener opens it.
    type Overlay = (&'static str, u16, fn(&mut Screen));

    /// Every box that goes over the screen, opened the way a listener opens it,
    /// paired with the bucket it belongs to.
    ///
    /// Opened through the real path rather than by assigning `app.mode`, because
    /// four of them draw nothing without the state that path sets up - and a
    /// test that silently measured an empty frame would pass for ever.
    ///
    /// `Mode::Login` is not here: it wants a credentials file on disk and a
    /// browser, and nothing a test builds may touch a real home directory. Its
    /// width comes from the same helper, and that helper is measured on the
    /// nine below.
    fn each_overlay() -> Vec<Overlay> {
        vec![
            (
                "Log",
                OVERLAY_WIDE,
                (|sc| sc.app.mode = Mode::Log) as fn(&mut Screen),
            ),
            ("Devices", OVERLAY_WIDE, |sc| sc.app.mode = Mode::Devices),
            ("AddTo", OVERLAY_WIDE, |sc| {
                with_two_playlists(sc);
                sc.app.mode = Mode::AddTo;
            }),
            ("Graph", OVERLAY_MEDIUM, |sc| sc.app.mode = Mode::Graph),
            ("Help", OVERLAY_MEDIUM, |sc| sc.app.mode = Mode::Help),
            ("Credentials", OVERLAY_MEDIUM, |sc| {
                sc.app.mode = Mode::Credentials;
            }),
            ("Themes", OVERLAY_MEDIUM, |sc| sc.app.mode = Mode::Themes),
            ("Prompt", OVERLAY_NARROW, |sc| {
                with_two_playlists(sc);
                press(&mut sc.app, 'N');
            }),
            ("Confirm", OVERLAY_NARROW, |sc| {
                with_two_playlists(sc);
                sc.app.view = View::Playlists;
                press(&mut sc.app, 'X');
            }),
        ]
    }

    /// The columns the overlay's top border runs between, as painted.
    ///
    /// An overlay is drawn over the list, and one of them is exactly as tall as
    /// the list's box - so both top borders land on the same row and the row
    /// carries two corners. The overlay is the *rightmost* `\u{250c}`, because it
    /// is drawn over a list box that always starts at column zero. Callers fold
    /// the queue away so there is no third box to be rightmost.
    fn overlay_edges(app: &mut App, w: u16, h: u16, name: &str) -> (usize, usize, String) {
        for line in draw(app, w, h) {
            let cells: Vec<char> = line.chars().collect();
            let Some(left) = cells.iter().rposition(|c| *c == '\u{250c}') else {
                continue;
            };
            if left == 0 {
                continue; // the list's own box, with nothing over it
            }
            let right = cells
                .iter()
                .skip(left)
                .position(|c| *c == '\u{2510}')
                .map_or_else(|| panic!("{name}: an unclosed box: {line:?}"), |i| left + i);
            return (left, right, line);
        }
        panic!("{name} drew no overlay at {w}x{h}")
    }

    #[test]
    fn a_key_printed_in_an_overlay_footer_is_the_button_for_it() {
        // Goal: audit finding 12. The bottom row's rule is that every key
        // printed is itself the button, and the overlay footers printed theirs
        // as flat text. In the log and the report that was worse than dead:
        // *any* click closed them, so clicking `j k scroll` did the opposite of
        // what the words said. Method: open the report with enough rows to
        // scroll, click the `j` that was painted, and check what moved.
        let mut sc = screen();
        sc.app.mode = Mode::Graph;
        let _ = draw(&mut sc.app, 100, 12);
        let before = sc.app.graph_offset();

        click_hit(&mut sc.app, Hit::Key(KeyCode::Char('j')));
        assert_eq!(sc.app.mode, Mode::Graph, "the click closed the report");
        assert_eq!(
            sc.app.graph_offset(),
            before + 1,
            "the click on `j` did not scroll the way `j` does"
        );

        // And the way out still works, from the word that names it.
        let _ = draw(&mut sc.app, 100, 12);
        click_hit(&mut sc.app, Hit::Key(KeyCode::Esc));
        assert_eq!(sc.app.mode, Mode::Normal, "Esc is not the button for Esc");
    }

    #[test]
    fn a_click_off_the_footer_still_closes_the_overlay() {
        // Goal: the footer going live must not cost the overlays the way out
        // they already had - a click anywhere closes them, and that is how a
        // listener dismisses one without aiming. Method: click a cell inside
        // the box that is not a key.
        let mut sc = screen();
        sc.app.mode = Mode::Graph;
        let _ = draw(&mut sc.app, 100, 12);
        sc.app.on_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 50,
            row: 4,
            modifiers: crossterm::event::KeyModifiers::NONE,
        });
        assert_eq!(sc.app.mode, Mode::Normal, "a click off a key must close it");
    }

    #[test]
    fn an_overlay_swallows_a_click_meant_for_what_is_behind_it() {
        // Goal: an overlay is modal, so the header's controls underneath must
        // not answer a click that lands on the box drawn over them. The four
        // that went live now clear the frame's hit boxes to make room for their
        // own, and clearing is what makes this true. Method: open one and read
        // back what is clickable.
        for mode in [Mode::Graph, Mode::Log, Mode::Devices, Mode::Themes] {
            let mut sc = screen();
            let name = format!("{mode:?}");
            sc.app.mode = mode;
            let _ = draw(&mut sc.app, 120, 30);
            assert!(
                sc.app.hits.iter().all(|(_, h)| matches!(h, Hit::Key(_))),
                "{name} left the frame behind it clickable: {:?}",
                sc.app.hits
            );
        }
    }

    #[test]
    fn every_overlay_is_one_of_three_widths() {
        // Goal: audit finding 10. Ten overlays had eight different width caps
        // between them, tuned one at a time, with no evidence that any
        // particular number was better than any other. Method: open each in
        // turn on a terminal wider than the widest bucket, and measure the box
        // that was painted rather than reading the constants back.
        for (name, want, open) in each_overlay() {
            let mut sc = screen();
            open(&mut sc);
            // Folded, so the only two boxes on screen are the list's and the
            // overlay's and the corner test below cannot pick the wrong one.
            sc.app.queue_shown = false;
            let (left, right, top) = overlay_edges(&mut sc.app, 200, 40, name);
            assert_eq!(
                right - left + 1,
                usize::from(want),
                "{name} is not one of the three widths: {top:?}"
            );
        }
    }

    #[test]
    fn no_overlay_touches_the_edge_of_a_narrow_terminal() {
        // Goal: the other half of finding 10, and the half a listener can
        // actually see. Three overlays ran flush to the screen edges while the
        // other seven kept two cells clear - two of them shared a width cap of
        // 76 and still came out different widths, because one subtracted a
        // margin and the other did not. Method: a terminal narrower than every
        // bucket, so the cap cannot be what decides the width.
        for (name, _, open) in each_overlay() {
            let mut sc = screen();
            open(&mut sc);
            let (left, right, top) = overlay_edges(&mut sc.app, 60, 24, name);
            assert_eq!(
                left,
                usize::from(OVERLAY_MARGIN),
                "{name} does not keep the margin: {top:?}"
            );
            assert_eq!(
                60 - right - 1,
                usize::from(OVERLAY_MARGIN),
                "{name} keeps it on one side only: {top:?}"
            );
        }
    }

    #[test]
    fn the_report_is_titled_what_the_keyboard_reference_calls_it() {
        // Goal: audit finding 11. Two adjacent keys opened two overlays that
        // shared a word - `d` gave " Output device " and `D` gave " Output " -
        // while the keyboard reference had been calling the second one "the
        // output report" all along. The surface that teaches a binding and the
        // overlay it opens must not disagree about the name of the thing.
        // Method: render both overlays and the reference, and read the words
        // back out of the frames.
        let mut sc = screen();
        sc.app.mode = Mode::Graph;
        let report = text(&mut sc.app, 100, 30);
        assert!(
            report.contains("Output report"),
            "the report is not named after itself: {report}"
        );

        sc.app.mode = Mode::Help;
        let reference = text(&mut sc.app, 100, 30);
        assert!(
            reference.contains("the output report"),
            "the reference stopped saying it: {reference}"
        );

        sc.app.mode = Mode::Devices;
        let picker = text(&mut sc.app, 100, 30);
        assert!(
            picker.contains("Output device"),
            "the picker lost its name: {picker}"
        );
        assert!(
            !picker.contains("Output report"),
            "the two overlays are the same word again: {picker}"
        );
    }

    #[test]
    fn the_report_says_what_it_means_when_nothing_is_playing() {
        // Goal: the other half of finding 11. `verdict_words` answers with an
        // empty string when there is nothing to grade, which is right on the
        // bottom row - it is what suppresses the badge. Under a *heading* it
        // reads as a section that failed to load (`empty-states`). Method: open
        // the report with nothing playing and read the Verdict row.
        let mut sc = screen();
        sc.app.mode = Mode::Graph;
        let out = draw(&mut sc.app, 100, 30);
        let verdict = out
            .iter()
            .find(|l| l.contains("Verdict"))
            .map_or_else(|| panic!("no verdict row: {out:?}"), Clone::clone);
        assert!(
            verdict.contains("nothing playing"),
            "a heading with nothing under it reads as a failure to load: \
             {verdict:?}"
        );
    }

    #[test]
    fn the_right_hand_column_is_the_queue_and_nothing_else() {
        // Goal: the column beside the list holds the queue alone - the readouts
        // it used to sit under are back on the bottom row, and a second copy of
        // them up here would be two places to read one fact. Method: render a
        // queue at the breakpoint and read only the cells of the column.
        let mut sc = queued(6, 3);
        sc.app.status.duration = 245.0;
        let col = column_text(&mut sc.app, WIDE_COLS, 30).join("\n");

        assert!(col.contains("Track 4"), "the queue is not here: {col}");
        assert!(col.contains("Queue"), "the column is not named: {col}");
        assert!(
            !col.contains("OUT"),
            "the device readout is still in the column: {col}"
        );
        assert!(
            !col.contains('█'),
            "a second progress bar is in the column: {col}"
        );
        assert!(
            !col.contains("Now playing"),
            "the column is still the now-playing panel: {col}"
        );
    }

    #[test]
    fn the_queue_column_stands_the_full_height_beside_the_list() {
        // Goal: the column is the list's neighbour rather than a box under some
        // readouts, so it starts and ends on the same rows the list's box does.
        // Method: read the corners of both boxes out of a real frame.
        let mut sc = queued(40, 0);
        let out = draw(&mut sc.app, WIDE_COLS, 30);
        let seam = usize::from(WIDE_COLS - QUEUE_COLS);
        // Either weight of corner: which box holds the keyboard is a separate
        // question, asked by its own test.
        let corner = |line: &String, at: usize, of: [char; 2]| {
            let c = line.chars().nth(at);
            assert!(
                c.is_some_and(|c| of.contains(&c)),
                "no {of:?} corner at cell {at}: {line:?}"
            );
        };

        corner(&out[1], 0, ['┌', '┏']);
        corner(&out[1], seam, ['┌', '┏']);
        // The middle area ends where the now-playing box begins.
        let bottom = block::top(30) - 1;
        corner(&out[bottom], 0, ['└', '┗']);
        corner(&out[bottom], seam, ['└', '┗']);
        assert!(
            sc.app.queue_inner.height >= 20,
            "the column is not the full height: {:?}",
            sc.app.queue_inner
        );
    }

    #[test]
    fn the_breakpoint_and_the_column_are_the_widths_that_were_written_down() {
        // Goal: every other test here is written in terms of these two, so they
        // would all move together if one were edited. The numbers are a
        // decision - 120 is where the list still reads after giving the queue
        // its column - so changing one is a decision to take again, not a
        // refactor. Spelled out once, here.
        assert_eq!(WIDE_COLS, 120);
        assert_eq!(QUEUE_COLS, 36);
        // Which leaves the list wider than an eighty-column terminal gives it,
        // so the column never costs the list more than it already lived with.
        let mut sc = screen();
        let _ = draw(&mut sc.app, WIDE_COLS, 24);
        let beside = sc.app.list_inner.width;
        let _ = draw(&mut sc.app, 80, 24);
        assert!(
            beside > sc.app.list_inner.width,
            "the column took the list under the width it already ran at: \
             {beside} against {}",
            sc.app.list_inner.width
        );
    }

    #[test]
    fn below_the_breakpoint_the_list_has_the_whole_width() {
        // Goal: under WIDE_COLS there is no column beside the list, so the list
        // gets everything but its own border - and nothing of the queue is left
        // on screen from a wider frame. Method: a real frame one column under
        // the breakpoint.
        let mut sc = queued(6, 2);
        let out = draw(&mut sc.app, WIDE_COLS - 1, 30).join("\n");

        assert_eq!(
            sc.app.list_inner.width,
            WIDE_COLS - 3,
            "the list has the whole width, less its own border"
        );
        assert!(!out.contains("Queue "), "the queue is still drawn: {out}");
    }

    #[test]
    fn at_the_breakpoint_the_list_gives_the_queue_a_fixed_column() {
        // Goal: at WIDE_COLS the queue takes a column of its own and the list
        // keeps the rest - and the now-playing block stays where it is, on the
        // bottom row, so nothing of it is up in the column. Method: a real frame
        // at exactly the breakpoint, checking the widths and where the heart
        // that belongs to the block was painted.
        let mut sc = queued(6, 2);
        sc.app.status.duration = 245.0;
        let out = draw(&mut sc.app, WIDE_COLS, 30);

        assert!(
            out[block::keys(30)].contains("[q] quit"),
            "{:?}",
            out[block::keys(30)]
        );
        assert!(
            out[block::readout(30)].contains("OUT —"),
            "the readout stayed in the box along the bottom: {:?}",
            out[block::readout(30)]
        );

        let seam = WIDE_COLS - QUEUE_COLS;
        assert_eq!(
            sc.app.list_inner.width,
            seam - 2,
            "the list gives the queue a fixed column and keeps the rest"
        );
        assert!(
            sc.app.progress_rect.x < seam,
            "the bar is not in the column: {:?}",
            sc.app.progress_rect
        );
        let heart = sc
            .app
            .hits
            .iter()
            .find(|(_, h)| *h == Hit::FavoriteNowPlaying)
            .map_or_else(|| panic!("the heart has no hit box"), |(r, _)| *r);
        assert!(heart.x < seam, "and neither is the heart: {heart:?}");
    }

    #[test]
    fn the_bottom_block_costs_the_list_the_same_rows_at_every_width() {
        // Goal: the block is the same height on both sides of the breakpoint,
        // so a terminal that crosses it gains a queue and loses nothing.
        // Method: the same terminal height either side, comparing the rect the
        // list was given.
        let mut sc = screen();
        sc.app.favorites = (0..40).map(|i| track(i, "T")).collect();
        let _ = draw(&mut sc.app, WIDE_COLS - 1, 24);
        let narrow = sc.app.list_inner.height;
        let _ = draw(&mut sc.app, WIDE_COLS, 24);
        let wide = sc.app.list_inner.height;

        assert_eq!(wide, narrow, "the block changed height with the terminal");
    }

    // ---- collapsing the column ----

    /// The key that hides the column and brings it back.
    fn collapse() -> KeyEvent {
        KeyEvent::new(KeyCode::Char('W'), KeyModifiers::NONE)
    }

    #[test]
    fn the_column_is_shown_by_default_and_the_key_gives_the_width_back() {
        // Goal: a wide terminal shows the queue without being asked, and one
        // key takes the column away and returns it - a listener who wants the
        // whole width for the list has to be able to say so. Method: render at
        // the breakpoint, press it, render again and read both rects.
        let mut sc = queued(6, 2);
        let _ = draw(&mut sc.app, WIDE_COLS, 30);
        assert!(
            sc.app.queue_inner.height > 0,
            "the column is not shown by default"
        );

        sc.app.on_key(collapse());
        let out = draw(&mut sc.app, WIDE_COLS, 30).join("\n");
        assert_eq!(
            sc.app.queue_inner,
            Rect::default(),
            "a collapsed column left a clickable rect behind"
        );
        assert_eq!(
            sc.app.list_inner.width,
            WIDE_COLS - 2,
            "the list did not take the width back"
        );
        assert!(!out.contains("Queue "), "the column is still drawn: {out}");

        sc.app.on_key(collapse());
        let _ = draw(&mut sc.app, WIDE_COLS, 30);
        assert!(
            sc.app.queue_inner.height > 0,
            "the same key did not bring it back"
        );
    }

    #[test]
    fn an_empty_queue_is_a_box_with_nothing_to_drive() {
        // Goal: the column is there before anything is queued, because that is
        // where a queue will appear - but there is nothing in it to move a
        // cursor through, so it must publish no region. Method: render with an
        // empty queue and read both the words and the rect.
        let mut sc = screen();
        let out = draw(&mut sc.app, WIDE_COLS, 30).join("\n");
        assert!(
            out.contains("Nothing queued yet"),
            "an empty column says nothing at all: {out}"
        );
        assert!(
            !out.contains("1/0"),
            "an empty queue claimed to be on its first entry: {out}"
        );
        assert_eq!(
            sc.app.queue_inner,
            Rect::default(),
            "an empty queue published a region the keyboard could be handed to"
        );
    }

    #[test]
    fn the_header_control_collapses_the_column_where_it_was_painted() {
        // Goal: the key and the pointer run one method, and the control's hit
        // box is the cells it was painted on. Method: read the glyph out of the
        // rect the renderer registered, then click that rect.
        let mut sc = queued(6, 2);
        assert_eq!(painted(&mut sc.app, WIDE_COLS, 30, Hit::QueueColumn), " ▤ ");
        click_hit(&mut sc.app, Hit::QueueColumn);
        let _ = draw(&mut sc.app, WIDE_COLS, 30);
        assert_eq!(
            sc.app.queue_inner,
            Rect::default(),
            "the control did not hide the column"
        );
    }

    #[test]
    fn there_is_no_column_control_where_there_is_no_column() {
        // Goal: a control that would do nothing where it was clicked is not a
        // control, and below the breakpoint there is no column to hide. Method:
        // render narrow and look for the hit box.
        let mut sc = queued(6, 2);
        let _ = draw(&mut sc.app, WIDE_COLS - 1, 30);
        assert!(
            !sc.app.hits.iter().any(|(_, h)| *h == Hit::QueueColumn),
            "the header offered a control for a column that is not there"
        );
    }

    #[test]
    fn a_collapsed_column_is_not_focusable_and_not_clickable() {
        // Goal: hiding the column must take the keyboard and the pointer with
        // it - a queue that still answers `j` or a click while nothing of it is
        // on screen is worse than no queue at all. Method: focus the queue,
        // collapse it, and ask both questions of the cells it was drawn in.
        let mut sc = queued(6, 0);
        let _ = draw(&mut sc.app, WIDE_COLS, 30);
        sc.app
            .on_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(sc.app.focus(), Focus::Queue, "the queue took the keyboard");
        let was = sc.app.queue_inner;

        sc.app.on_key(collapse());
        let _ = draw(&mut sc.app, WIDE_COLS, 30);
        assert_eq!(
            sc.app.focus(),
            Focus::List,
            "the keyboard stayed on a column that is not there"
        );
        assert!(
            !matches!(sc.app.click_at(was.x + 2, was.y + 1), Click::QueueRow(_)),
            "a click landed on a queue entry that was not drawn"
        );
    }

    #[test]
    fn the_verdict_is_the_button_for_the_report_in_both_layouts() {
        // Goal: the verdict says whether, and clicking it says why - in the
        // bottom block, on both sides of the breakpoint. Method: render both
        // and check a hit box was painted over the words themselves.
        for (w, h) in [(80u16, 24u16), (WIDE_COLS, 30)] {
            let mut sc = screen();
            chain(&mut sc, 24, 96_000, 96_000, "s32");
            let boxes = painted_all(&mut sc.app, w, h, Hit::Graph);
            assert!(
                boxes.iter().any(|s| s == "✓ bit-perfect"),
                "the verdict must be clickable at {w}x{h}: {boxes:?}"
            );
        }
    }

    #[test]
    fn a_verdict_with_no_word_in_it_offers_nothing_to_click() {
        // Goal: nothing playing means nothing graded, and a hit box over an
        // empty span is a control that was never painted. The block only
        // registers one only when there is a word, at every width.
        for (w, h) in [(80u16, 24u16), (WIDE_COLS, 30)] {
            let mut sc = screen();
            let boxes = painted_all(&mut sc.app, w, h, Hit::Graph);
            assert!(
                !boxes.iter().any(String::is_empty),
                "an empty verdict registered a hit box at {w}x{h}: {boxes:?}"
            );
        }
    }

    #[test]
    fn a_modal_overlay_owns_the_pointer_in_the_wide_layout_too() {
        // Goal: an overlay draws over everything and answers the pointer
        // itself. The wide layout registers hit boxes of its own, so that has
        // to hold on both sides of the breakpoint. Method: note where the heart
        // and the list rows were painted, put an overlay up, and click both.
        for (w, h) in [(80u16, 24u16), (WIDE_COLS, 30)] {
            let mut sc = screen();
            favorites_arrive(&mut sc, (0..8).map(|i| track(i, "T")).collect());
            sc.app.now_playing = Some(track(1, "T"));
            let _ = draw(&mut sc.app, w, h);
            let heart = sc
                .app
                .hits
                .iter()
                .find(|(_, h)| *h == Hit::FavoriteNowPlaying)
                .map_or_else(|| panic!("the heart has no hit box"), |(r, _)| *r);
            let listed = sc.app.list_inner;
            assert!(sc.app.is_favorite(1), "the page said it was kept");

            sc.app.mode = Mode::Log;
            let _ = draw(&mut sc.app, w, h);
            sc.app.on_mouse(crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: heart.x,
                row: heart.y,
                modifiers: crossterm::event::KeyModifiers::NONE,
            });
            assert!(
                sc.app.is_favorite(1),
                "the heart behind the overlay was pressed at {w}x{h}"
            );

            sc.app.mode = Mode::Log;
            let _ = draw(&mut sc.app, w, h);
            sc.app.on_mouse(crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: listed.x + 1,
                row: listed.y + 3,
                modifiers: crossterm::event::KeyModifiers::NONE,
            });
            assert_eq!(
                sc.app.selected, 0,
                "the list behind the overlay moved at {w}x{h}"
            );
        }
    }

    #[test]
    fn scrolling_keeps_the_selection_on_screen() {
        // Goal: the list window follows the cursor. Without this the selection
        // walks off the bottom and the user is moving something invisible.
        let mut sc = screen();
        sc.app.favorites = (0..50).map(|i| track(i, "T")).collect();
        let _ = draw(&mut sc.app, 120, 12);
        sc.app.selected = 40;
        let _ = draw(&mut sc.app, 120, 12);
        assert!(sc.app.list_offset > 0, "the window should have scrolled");
        assert!(
            sc.app.selected >= sc.app.list_offset
                && sc.app.selected < sc.app.list_offset + sc.app.list_inner.height as usize,
            "the selection must stay inside the window"
        );
    }

    // ---- the bit-perfect indicator ----

    /// Put the app into a playing state with a given decode/output chain.
    fn chain(sc: &mut Screen, source_bits: u32, in_rate: u32, out_rate: u32, out_fmt: &str) {
        sc.app.now_playing = Some(track(1, "T"));
        sc.app.now_meta = crate::app::StreamMeta {
            bit_depth: source_bits,
            sample_rate: in_rate,
            codec: "flac".into(),
            quality: "HI_RES_LOSSLESS".into(),
        };
        sc.app.status.loaded = true;
        sc.app.status.playing = true;
        sc.app.status.volume = 100.0;
        sc.app.status.in_sample_rate = in_rate;
        sc.app.status.in_format = "s32".into();
        sc.app.status.sample_rate = out_rate;
        sc.app.status.out_format = out_fmt.into();
        // Both stages mpv can see, read and at unity, so a test only has to
        // move the one it is about - and so a clean chain reads as a clean
        // tick rather than an unlooked-at one.
        sc.app.status.ao_volume = Some(100.0);
        // The third stage lives in the graph dump and arrives the same way the
        // overlay's does. Without a reading the sink is a stage that exists and
        // went unlooked-at, which is a mark on every one of these frames.
        sc.to_app
            .send(FromWorker::AudioGraph(Ok(AudioGraph {
                volume: SinkVolume::Read(SinkLevels {
                    set: vec![1.0, 1.0],
                    software: vec![1.0, 1.0],
                    silenced: false,
                }),
                ..AudioGraph::default()
            })))
            .expect("send");
        sc.app.drain_worker();
    }

    #[test]
    fn a_clean_chain_is_announced_on_screen() {
        // Goal: this is the payoff for the whole bit-perfect design, so it has
        // to be visible without hunting for it.
        let mut sc = screen();
        chain(&mut sc, 24, 192_000, 192_000, "s32");
        let out = text(&mut sc.app, 140, 12);
        assert!(out.contains("bit-perfect"), "{out}");
    }

    #[test]
    fn a_wider_output_container_does_not_raise_a_warning() {
        // Goal: 24-bit content leaving as s32 is the ordinary case on a USB DAC.
        // Warning about it would train the listener to ignore the indicator.
        let mut sc = screen();
        chain(&mut sc, 24, 96_000, 96_000, "s32");
        let out = text(&mut sc.app, 140, 12);
        assert!(out.contains("bit-perfect"), "{out}");
        assert!(!out.contains('⚠'), "{out}");
    }

    #[test]
    fn a_truncating_output_names_the_format_it_dropped_to() {
        // Goal: 24-bit content leaving as s16 is a real loss, and the listener
        // needs to know which link to fix.
        let mut sc = screen();
        chain(&mut sc, 24, 44_100, 44_100, "s16");
        let out = text(&mut sc.app, 140, 12);
        assert!(out.contains("truncated"), "{out}");
        assert!(out.contains("S16"), "should name the output format: {out}");
        assert!(!out.contains("bit-perfect"), "{out}");
    }

    #[test]
    fn resampling_shows_both_rates() {
        // Goal: the rate pair is the diagnosis - it points straight at a sink
        // locked to one rate.
        let mut sc = screen();
        chain(&mut sc, 24, 44_100, 48_000, "s32");
        let out = text(&mut sc.app, 140, 12);
        assert!(out.contains("resampled"), "{out}");
        assert!(out.contains("44") && out.contains("48"), "{out}");
    }

    #[test]
    fn a_level_change_is_graded_apart_from_a_rebuilt_stream() {
        // Goal: turning the volume down and resampling are different kinds of
        // thing, and flattening them into one warning makes the indicator
        // useless for the people who care most. The row says which kind; which
        // stage did it is the report's job.
        let mut sc = screen();
        chain(&mut sc, 24, 96_000, 96_000, "s32");
        sc.app.status.volume = 70.0;
        let out = text(&mut sc.app, 140, 12);
        assert!(out.contains("near bit-perfect"), "{out}");
        assert!(!out.contains("resampled"), "{out}");
    }

    #[test]
    fn the_row_carries_no_remedy_of_its_own() {
        // Goal: `0 for unity` used to sit in this warning, and it only ever
        // cleared priel's own volume. Now that the sink is a possible cause, an
        // inline remedy would be actively wrong in exactly the cases this badge
        // exists to catch - so the row says what, and the report says what to
        // do.
        let mut sc = screen();
        chain(&mut sc, 24, 96_000, 96_000, "s32");
        sc.app.status.ao_volume = Some(40.0);
        let out = text(&mut sc.app, 140, 12);
        assert!(out.contains("near bit-perfect"), "{out}");
        assert!(!out.contains("for unity"), "no remedy on the row: {out}");
    }

    #[test]
    fn the_verdict_is_one_of_four_words_and_carries_no_numbers() {
        // Goal: the row was over budget - at worst a hundred columns of badges
        // before a single key hint, so on an eighty-column terminal every hint
        // was already dropped. The numbers are on screen twice already, in the
        // source badge and the device readout, so the verdict adds a word and
        // nothing else.
        let mut sc = screen();
        chain(&mut sc, 24, 44_100, 44_100, "s16");
        let out = text(&mut sc.app, 140, 12);
        assert!(out.contains("⚠ truncated"), "{out}");
        assert!(
            !out.contains("truncated to"),
            "the format it dropped to is in the device readout already: {out}"
        );
    }

    #[test]
    fn a_codec_id_is_shown_the_way_its_maker_writes_it() {
        // Goal: the report and badge name a codec a listener recognises; an id
        // added after this was written is tidied rather than hidden.
        assert_eq!(codec_label("aptx_hd"), "aptX HD");
        assert_eq!(codec_label("ldac"), "LDAC");
        assert_eq!(codec_label("aac"), "AAC");
        assert_eq!(codec_label("some_new_codec"), "SOME NEW CODEC");
    }

    /// A verdict over a link, with the sample stream in whatever state.
    fn linked(fidelity: Fidelity) -> Verdict {
        Verdict {
            fidelity,
            link: Some(Link::Bluetooth),
            evidence: Evidence::Complete,
        }
    }

    #[test]
    fn a_bluetooth_verdict_names_the_link_and_the_codec() {
        // Goal: the distinct grade the listener sees - unmistakably a Bluetooth
        // link, with the codec its sound quality rests on.
        let words = verdict_words(linked(Fidelity::BitPerfect), Some("aptx_hd"), Some(false));
        assert!(words.contains("bluetooth"), "names the link: {words}");
        assert!(words.contains("aptX HD"), "names the codec: {words}");
        assert!(
            !words.contains("bit-perfect"),
            "and never calls a re-encoded link bit-perfect: {words}"
        );
    }

    #[test]
    fn the_bluetooth_glyph_and_colour_follow_whether_a_better_codec_exists() {
        // Goal: the actionability rule. On the best codec the device offers there
        // is nothing to do, so the near mark and yellow; a better codec available
        // (or unknown) is actionable, so the altered mark and red. Green stays
        // for bit-perfect.
        let verdict = linked(Fidelity::BitPerfect);
        let t = crate::theme::Theme::default();

        // Best available: near glyph, yellow.
        let best = verdict_words(verdict, Some("aptx_hd"), Some(false));
        assert!(
            best.starts_with('≈'),
            "best codec takes the near mark: {best}"
        );
        assert_eq!(verdict_colour(verdict, Some(false), &t), t.verdict_near);

        // A better one available: altered glyph, red.
        let worse = verdict_words(verdict, Some("sbc"), Some(true));
        assert!(
            worse.starts_with('⚠'),
            "a lesser codec takes the altered mark: {worse}"
        );
        assert_eq!(verdict_colour(verdict, Some(true), &t), t.verdict_altered);

        // Unknown availability is treated as improvable - priel cannot call it best.
        assert_eq!(verdict_colour(verdict, None, &t), t.verdict_altered);
    }

    #[test]
    fn a_resample_under_a_link_is_red_and_named_whatever_the_codec_standing() {
        // Goal: the finding the link used to swallow. A stream rebuilt above the
        // link is the worse of the two losses and the one something can be done
        // about, so it decides both the word and the colour - even on the best
        // codec the device offers, which is the case that read as an accepted
        // yellow limit while the graph was quietly resampling.
        let t = crate::theme::Theme::default();
        let verdict = linked(Fidelity::Altered(Alteration::Resampled));

        let words = verdict_words(verdict, Some("aptx_hd"), Some(false));
        assert!(words.starts_with('⚠'), "the altered mark: {words}");
        assert!(
            words.contains("resampled"),
            "names what was rebuilt: {words}"
        );
        assert!(
            words.contains("bluetooth (aptX HD)"),
            "and still names what carries it: {words}"
        );
        assert_eq!(
            verdict_colour(verdict, Some(false), &t),
            t.verdict_altered,
            "red, though the codec is the best on offer"
        );

        // A truncation reads the same way, and a level change does not: only a
        // rebuilt sample stream outranks the link.
        assert!(
            verdict_words(linked(Fidelity::Altered(Alteration::Truncated)), None, None)
                .contains("truncated")
        );
        let scaled = linked(Fidelity::NearBitPerfect(Alteration::VolumeScaled));
        assert_eq!(
            verdict_words(scaled, Some("aptx_hd"), Some(false)),
            "≈ bluetooth (aptX HD)",
            "the link is the whole finding where nothing was rebuilt"
        );
        assert_eq!(verdict_colour(scaled, Some(false), &t), t.verdict_near);
    }

    #[test]
    fn a_tick_reached_without_reading_every_stage_says_so() {
        // Goal: the overstatement this work removes. Today's tick already means
        // "as far as I looked" and nobody can tell. A stage that exists and
        // could not be read does not silently keep the tick - and does not void
        // it either.
        let mut sc = screen();
        chain(&mut sc, 24, 96_000, 96_000, "s32");
        assert!(
            text(&mut sc.app, 140, 12).contains("✓ bit-perfect"),
            "everything readable was read"
        );

        // The sound server is in the chain and its level for our stream could
        // not be read, which is a stage that exists and went unlooked-at.
        sc.app.status.ao_volume = None;
        let out = text(&mut sc.app, 140, 12);
        assert!(out.contains("✓? bit-perfect"), "{out}");
    }

    #[test]
    fn the_mark_carries_its_meaning_with_no_colour_at_all() {
        // Goal: a dimmed tick would say nothing on a monochrome terminal, in a
        // light theme, or to the red/green deficiency these grades already lean
        // on. The glyph costs one column and survives all of them.
        let mut sc = screen();
        chain(&mut sc, 24, 96_000, 96_000, "s32");
        sc.app.status.ao_volume = None;
        let out = text(&mut sc.app, 140, 12);
        assert!(out.contains('?'), "the mark is in the text itself: {out}");
    }

    #[test]
    fn clicking_the_verdict_opens_the_report_behind_it() {
        // Goal: the row says whether; clicking it says why. It runs the same
        // method `[D]` does, so the two cannot drift, and the hit box is
        // registered in the walk that painted the span.
        let mut sc = screen();
        chain(&mut sc, 24, 96_000, 96_000, "s32");
        // Wide enough for the bottom row to still be carrying `[D] graph`,
        // which is the point: the badge is a second way in, never a
        // replacement for the labelled key that makes it discoverable.
        //
        // 230, measured, not guessed. The figure rises whenever a hint is added
        // ahead of this one - the repeat and radio keys pushed it up from 220 -
        // because `push_hints` stops at the first hint that will not fit and
        // `[D]` is deliberately last.
        let _ = text(&mut sc.app, 230, 12);
        let boxes: Vec<Rect> = sc
            .app
            .hits
            .iter()
            .filter(|(_, h)| *h == Hit::Graph)
            .map(|(r, _)| *r)
            .collect();
        assert_eq!(
            boxes.len(),
            2,
            "the verdict and the [D] hint both open it: {boxes:?}"
        );
        click_hit(&mut sc.app, Hit::Graph);
        assert_eq!(sc.app.mode, Mode::Graph);
    }

    #[test]
    fn nothing_is_claimed_before_playback_starts() {
        // Goal: a green light on an idle player would be a lie, and this badge
        // is the one thing in the interface that must never overstate.
        let mut sc = screen();
        let out = text(&mut sc.app, 140, 12);
        assert!(!out.contains("bit-perfect"), "{out}");
        assert!(!out.contains('⚠'), "{out}");
    }

    #[test]
    fn the_output_badge_does_not_claim_to_be_the_dac() {
        // Goal: mpv reports the format it wrote to the audio API, not the rate
        // the hardware is clocked at. Labelling that "DAC" would tell an
        // audiophile something priel cannot actually know.
        let mut sc = screen();
        chain(&mut sc, 24, 96_000, 96_000, "s32");
        let out = text(&mut sc.app, 140, 12);
        assert!(out.contains("OUT S32"), "{out}");
        assert!(!out.contains("DAC"), "the badge must not overstate: {out}");
    }

    #[test]
    fn the_report_always_says_how_the_device_is_held() {
        // Goal: the whole reason for taking a device is that the chain is then
        // priel's alone, and an interface that could not say so would leave the
        // listener no way to tell they got what they asked for. The shared case
        // is named too, so the state is read off the line rather than inferred
        // from a word being absent.
        //
        // It reads here rather than on the bottom row: access is a session-long
        // setting rather than something that changes per track, and the row had
        // no width left to spare.
        let mut sc = screen();
        chain(&mut sc, 24, 96_000, 96_000, "s32");
        sc.app.set_mode_for_test(Mode::Graph);

        let shared = text(&mut sc.app, 140, 24);
        assert!(
            shared.contains("shared"),
            "how the device is held is always on screen, not only when it is \
             exclusive: {shared}"
        );
        assert!(
            !shared.contains("exclusive"),
            "and the shared path must not read as the exclusive one: {shared}"
        );

        sc.app.status.access = OutputAccess::Exclusive;
        let out = text(&mut sc.app, 140, 24);
        assert!(out.contains("exclusive"), "{out}");
    }

    #[test]
    fn nothing_playing_names_no_access_at_all() {
        // Goal: `OUT —` already says there is no output open. Naming an access
        // mode beside it would claim priel is holding a device shared when it
        // is holding none, which is the same overstatement the `DAC`/`OUT`
        // distinction exists to avoid.
        let mut sc = screen();
        sc.app.set_mode_for_test(Mode::Graph);

        let out = text(&mut sc.app, 140, 24);
        assert!(
            !out.contains("shared"),
            "an idle player holds nothing, so it names no access: {out}"
        );
        assert!(
            out.contains("nothing open"),
            "and says so, rather than leaving the line blank: {out}"
        );
    }

    #[test]
    fn a_refused_exclusive_open_is_reported_as_shared_output() {
        // Goal: the indicator never claims exclusivity it did not get. A player
        // that fell back to the mixer while the report still implied a direct
        // connection would be worse than not offering the path at all.
        let mut sc = screen();
        chain(&mut sc, 24, 96_000, 96_000, "s32");
        sc.app.status.access = OutputAccess::Refused;
        sc.app.set_mode_for_test(Mode::Graph);

        let out = text(&mut sc.app, 140, 24);
        assert!(out.contains("shared"), "it has to say what it got: {out}");
        assert!(
            out.contains("refused"),
            "and that the request was not met: {out}"
        );
    }

    #[test]
    fn the_picker_carries_the_exclusivity_toggle_where_it_can_be_clicked() {
        // Goal: parity runs both ways - the `x` key and this control run the
        // same method, and a hit box that drifted from what was painted would
        // take a device on a click meant for something else.
        let mut sc = screen();
        sc.app.set_devices_for_test(devices());
        sc.app.mode = Mode::Devices;

        let lines = draw(&mut sc.app, 100, 20);
        let rect = sc.app.device_exclusive_rect;
        assert!(rect.width > 0, "the control has to be drawn to be clicked");
        let painted = &lines[rect.y as usize];
        assert!(
            painted.contains("exclusive"),
            "the hit box claims a line that does not show it: {painted}"
        );
        assert!(
            painted.contains("off"),
            "and it says which way it is set: {painted}"
        );

        sc.app
            .on_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        let after = draw(&mut sc.app, 100, 20);
        assert!(
            after[sc.app.device_exclusive_rect.y as usize].contains("on"),
            "the toggle has to show the new state: {:?}",
            after[sc.app.device_exclusive_rect.y as usize]
        );
    }

    #[test]
    fn a_picker_too_short_to_draw_the_toggle_offers_nothing_to_click() {
        // Goal: hit boxes outlive the frame that drew them unless they are
        // cleared, and a control that was not painted must not still take the
        // device when something else is clicked where it used to be.
        let mut sc = screen();
        sc.app.set_devices_for_test(devices());
        sc.app.mode = Mode::Devices;
        draw(&mut sc.app, 100, 20);
        assert!(sc.app.device_exclusive_rect.width > 0);

        draw(&mut sc.app, 100, 4);
        assert_eq!(
            sc.app.device_exclusive_rect,
            Rect::default(),
            "nothing was painted, so there is nothing to click"
        );
    }

    #[test]
    fn the_output_picker_is_opened_by_a_control_painted_in_the_header() {
        // Goal: the picker answered to `d` and to nothing at all on screen, which
        // is the asymmetry the parity rule exists to catch. The control has to be
        // painted, and its hit box has to be the cells it was painted on.
        let mut sc = screen();
        assert_eq!(
            painted(&mut sc.app, 120, 12, Hit::Devices),
            " ◎ ",
            "the hit box must cover the glyph that was drawn"
        );
        click_hit(&mut sc.app, Hit::Devices);
        assert_eq!(
            sc.app.mode,
            Mode::Devices,
            "and clicking it must open the same picker `d` opens"
        );
    }

    #[test]
    fn the_theme_picker_is_opened_by_a_control_painted_in_the_header() {
        // Goal: parity runs both ways - the picker answers to `t`, and it must
        // also be reachable by pointing at something. The hit box has to be the
        // cells the glyph was painted on, or the click lands elsewhere.
        let mut sc = screen();
        assert_eq!(
            painted(&mut sc.app, 120, 12, Hit::Themes),
            " ◐ ",
            "the hit box must cover the glyph that was drawn"
        );
        click_hit(&mut sc.app, Hit::Themes);
        assert_eq!(
            sc.app.mode,
            Mode::Themes,
            "and clicking it must open the same picker `t` opens"
        );
    }

    #[test]
    fn the_theme_picker_names_every_palette_and_says_a_choice_is_kept() {
        // Goal: the overlay owes the reader the same promise the output picker
        // makes - the palette is remembered, and `--theme` overrides it for a
        // run.
        let mut sc = screen();
        sc.app.mode = Mode::Themes;
        let out = text(&mut sc.app, 100, 20);
        for name in crate::theme::OFFERED {
            let label = crate::theme::label(*name);
            assert!(out.contains(&label), "{label} is not offered: {out}");
        }
        assert!(!out.contains("this session only"), "{out}");
        assert!(out.contains("kept"), "{out}");
        assert!(out.contains("--theme"), "{out}");
        assert!(out.contains("to close"), "an overlay must say the way out");
    }

    #[test]
    fn every_theme_row_on_screen_is_clickable_where_it_was_drawn() {
        // Goal: the rows are the control, so a hit box that drifted from what
        // was painted would repaint priel in a palette the user did not point
        // at.
        let mut sc = screen();
        sc.app.mode = Mode::Themes;
        let lines = draw(&mut sc.app, 100, 20);
        assert_eq!(
            sc.app.theme_rows.len(),
            crate::theme::OFFERED.len(),
            "every palette on screen needs a hit box"
        );
        for (rect, name) in sc.app.theme_rows.clone() {
            let painted = &lines[rect.y as usize];
            assert!(
                painted.contains(&crate::theme::label(name)),
                "the hit box for {name:?} claims a line that does not show it: {painted}"
            );
        }
    }

    #[test]
    fn each_theme_row_shows_its_own_three_grades_rather_than_the_current_ones() {
        // Goal: the grades are the reason a palette is a decision at all, so
        // the picker previews them in the palette being offered - each mark in
        // that theme's own colour, on that theme's own background. Reading the
        // current theme's colours here would show five identical rows.
        let mut sc = screen();
        sc.app.mode = Mode::Themes;
        let mut term = Terminal::new(TestBackend::new(100, 20)).expect("backend");
        term.draw(|f| render(f, &mut sc.app)).expect("render");
        let buf = term.backend().buffer().clone();
        assert!(
            !sc.app.theme_rows.is_empty(),
            "no rows means nothing proved"
        );

        for (rect, name) in sc.app.theme_rows.clone() {
            let t = Theme::of(name);
            let mut seen = Vec::new();
            for x in rect.x..rect.x.saturating_add(rect.width) {
                let cell = &buf[(x, rect.y)];
                if matches!(cell.symbol(), "✓" | "≈" | "⚠") {
                    seen.push((cell.symbol().to_string(), cell.fg, cell.bg));
                }
            }
            assert_eq!(seen.len(), 3, "{name:?} should preview all three grades");
            let colours = [t.verdict_clean, t.verdict_near, t.verdict_altered];
            for ((glyph, fg, bg), want) in seen.iter().zip(colours) {
                assert_eq!(*fg, want, "{name:?}: {glyph} is not its own grade colour");
                assert_eq!(*bg, t.background, "{name:?}: {glyph} is on the wrong base");
            }
        }
    }

    #[test]
    fn the_reference_lists_the_key_that_changes_the_palette() {
        // Goal: `t` is not on the bottom row - it is not an everyday action -
        // so the `?` overlay is the only place it can be discovered, and the
        // only place it can be clicked at a narrow width.
        let mut sc = screen();
        sc.app.mode = Mode::Help;
        let out = text(&mut sc.app, 100, 40);
        assert!(out.contains("colour theme"), "{out}");
        let has_control = sc.app.hits.iter().any(|(_, h)| *h == Hit::Themes);
        assert!(has_control, "and the reference is where it is clicked");
    }

    #[test]
    fn the_reference_lists_the_key_that_takes_the_device() {
        // Goal: the bottom row stays short by keeping everything not used
        // constantly in the `?` overlay, which makes the overlay the only place
        // this key is discoverable.
        let mut sc = screen();
        sc.app.mode = Mode::Help;
        let out = text(&mut sc.app, 100, 30);
        assert!(out.contains("exclusive"), "{out}");
    }

    #[test]
    fn the_volume_readout_marks_unity_as_the_good_state() {
        // Goal: enthusiasts need to see at a glance that 100% is the wanted
        // value, not just read a number with no reference.
        let mut sc = screen();
        chain(&mut sc, 24, 96_000, 96_000, "s32");
        assert!(text(&mut sc.app, 140, 12).contains("100%"));

        sc.app.status.volume = 65.0;
        let out = text(&mut sc.app, 140, 12);
        assert!(out.contains("65%"), "{out}");
    }

    #[test]
    fn a_level_set_outside_priel_still_breaks_the_chain() {
        // Goal: the audio server attenuates in software just as priel does, so
        // priel sitting at unity does not make the chain clean. Which stage it
        // was is the report's answer; that it happened is the row's.
        let mut sc = screen();
        chain(&mut sc, 24, 96_000, 96_000, "s32");
        sc.app.status.ao_volume = Some(40.0);
        let out = text(&mut sc.app, 160, 12);
        assert!(out.contains("near bit-perfect"), "{out}");
        assert!(!out.contains("✓ bit-perfect"), "{out}");
    }

    #[test]
    fn the_badge_says_dac_only_when_it_read_the_device() {
        // Goal: `DAC` is a claim about hardware. It may appear only when the
        // numbers came from /proc/asound, and the hardware rate must win over
        // whatever the audio server reported.
        let mut sc = screen();
        chain(&mut sc, 24, 44_100, 44_100, "s32");
        assert!(text(&mut sc.app, 160, 12).contains("OUT S32"));

        sc.app.status.hw = Some(priel_player::hw::HwParams {
            card: "AUDIO".into(),
            rate: 48_000,
            format: "S32_LE".into(),
            channels: 2,
        });
        let out = text(&mut sc.app, 160, 12);
        assert!(out.contains("DAC S32_LE · 48 kHz"), "{out}");
        assert!(
            out.contains("resampled"),
            "the device rate contradicts the stream, which is the whole point: {out}"
        );
    }

    #[test]
    fn rates_keep_the_decimal_that_distinguishes_the_families() {
        // Goal: 44.1 and 48 kHz are the two worlds a bit-perfect chain lives
        // between. Rendering 44100 as "44 kHz" makes them look adjacent, and
        // hides that a 44.1 source on a 48 kHz device is being rebuilt.
        assert_eq!(super::fmt_khz(44_100), "44.1 kHz");
        assert_eq!(super::fmt_khz(88_200), "88.2 kHz");
        assert_eq!(super::fmt_khz(176_400), "176.4 kHz");
        assert_eq!(super::fmt_khz(48_000), "48 kHz", "whole rates stay whole");
        assert_eq!(super::fmt_khz(192_000), "192 kHz");
        assert_eq!(super::fmt_khz(0), "?");
    }

    #[test]
    fn a_list_of_rates_says_the_unit_once_and_keeps_every_decimal() {
        // Goal: a permitted-rate list runs to ten entries, and a " kHz" after
        // each of them pushes the row past the box for no information at all -
        // but the decimal is the whole distinction and stays on every one.
        assert_eq!(
            super::fmt_khz_list(&[44_100, 48_000, 705_600]),
            "44.1 / 48 / 705.6 kHz"
        );
        assert_eq!(super::fmt_khz_list(&[48_000]), "48 kHz");
        assert!(
            super::fmt_khz_list(&[]).is_empty(),
            "no rates is no reading, not a bare unit"
        );
    }

    #[test]
    fn a_resample_names_the_rate_the_hardware_is_actually_running_at() {
        // Goal: the destination must come from the device, not from the audio
        // server. In a resample the server reports back the rate it accepted -
        // the source rate - so reading it there produced "resampled 44.1→44.1".
        let mut sc = screen();
        chain(&mut sc, 24, 44_100, 44_100, "s32");
        sc.app.status.hw = Some(priel_player::hw::HwParams {
            card: "AUDIO".into(),
            rate: 48_000,
            format: "S32_LE".into(),
            channels: 2,
        });
        let out = text(&mut sc.app, 160, 12);
        assert!(out.contains("⚠ resampled"), "{out}");
        assert!(
            out.contains("DAC S32_LE · 48 kHz"),
            "the destination is the device's own rate, not the one the server \
             accepted from us - reading it there produced 44.1 to 44.1: {out}"
        );
    }

    #[test]
    fn the_client_key_screen_explains_a_failed_fetch() {
        // Goal: when the automatic fetch fails, the screen must say why in terms a
        // user can act on - that the upstream key may have changed, that a retry
        // may help, and how to supply one by hand instead.
        let mut sc = screen();
        sc.app.set_mode_for_test(Mode::Credentials);
        let out = text(&mut sc.app, 96, 34);

        assert!(out.contains("may have changed"), "the likely cause: {out}");
        assert!(
            out.contains("~/.local/state/priel/credentials.json"),
            "the manual fallback, at the path priel reads: {out}"
        );
        assert!(
            !out.contains(".config/priel/credentials"),
            "not the config directory the key moved out of: {out}"
        );
        assert!(
            out.contains("[r]") && out.contains("[q]"),
            "retry and quit: {out}"
        );
    }

    #[test]
    fn the_client_key_screens_choices_are_painted_where_a_click_lands() {
        // Goal: the failed-fetch screen's controls are clickable on the very cells
        // they print, and each runs the same shared method its key does.
        let mut sc = screen();
        sc.app.set_mode_for_test(Mode::Credentials);
        for (hit, key) in [(Hit::FetchCredentials, "r"), (Hit::Quit, "q")] {
            assert_eq!(painted(&mut sc.app, 100, 30, hit), key);
        }
    }

    #[test]
    fn the_client_key_screen_takes_the_hit_boxes_over_from_the_row_behind_it() {
        // Goal: modal means a click cannot reach a control underneath. The header
        // is drawn first, so its controls have to be replaced by this screen's.
        let mut sc = screen();
        let _ = draw(&mut sc.app, 100, 30);
        let header_row = sc
            .app
            .hits
            .iter()
            .map(|(r, _)| r.y)
            .min()
            .expect("the header should publish controls");
        sc.app.set_mode_for_test(Mode::Credentials);
        let _ = draw(&mut sc.app, 100, 30);
        assert!(
            !sc.app.hits.iter().any(|(r, _)| r.y == header_row),
            "nothing behind the client-key screen may still be clickable"
        );
    }

    #[test]
    fn the_client_key_screen_fits_a_modest_terminal() {
        // Goal: a wall of text that overflows is a wall of text nobody reads.
        for (w, h) in [(80u16, 30u16), (96, 34), (120, 40)] {
            let mut sc = screen();
            sc.app.set_mode_for_test(Mode::Credentials);
            let out = text(&mut sc.app, w, h);
            assert!(out.contains("client key"), "{w}x{h}: {out}");
        }
    }

    /// An app mid sign-in, using the real credentials path so the flow builds.
    fn signing_in(sc: &mut Screen) {
        sc.app.set_paths_for_test(
            "/nonexistent/priel/token.json".into(),
            credentials_fixture(),
        );
        sc.app.start_login();
    }

    /// A throwaway credentials file, so the login screen can be built without
    /// depending on whatever is configured on the machine.
    fn credentials_fixture() -> String {
        let dir = std::env::temp_dir().join(format!(
            "priel-login-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).expect("tmp");
        let path = dir.join("credentials.json");
        std::fs::write(&path, r#"{"client_id":"cid","client_secret":"sec"}"#).expect("write");
        path.to_str().expect("path").to_string()
    }

    #[test]
    fn the_sign_in_screens_actions_are_painted_where_a_click_lands() {
        // Goal: four actions, none of which could be pointed at. Each is a
        // control on the cells its key printed, and cancelling runs the same
        // shared method `Esc` does.
        let mut sc = screen();
        signing_in(&mut sc);
        for (hit, key) in [
            (Hit::SubmitLogin, "Enter"),
            (Hit::ReopenBrowser, "Ctrl-O"),
            (Hit::ClearPaste, "Ctrl-U"),
            (Hit::CancelLogin, "Esc"),
        ] {
            assert_eq!(painted(&mut sc.app, 88, 24, hit), key);
        }
        click_hit(&mut sc.app, Hit::CancelLogin);
        assert_eq!(sc.app.mode, Mode::Normal);
        assert!(sc.app.login().is_none(), "and drops the flow with it");
    }

    #[test]
    fn the_sign_in_screen_takes_the_hit_boxes_over_from_the_row_behind_it() {
        // Goal: modal means a click cannot reach a control underneath, and this
        // screen covers a header whose controls were registered before it drew.
        let mut sc = screen();
        let _ = draw(&mut sc.app, 88, 24);
        let header_row = sc
            .app
            .hits
            .iter()
            .map(|(r, _)| r.y)
            .min()
            .expect("the header should publish controls");
        signing_in(&mut sc);
        let _ = draw(&mut sc.app, 88, 24);
        assert!(
            !sc.app.hits.iter().any(|(r, _)| r.y == header_row),
            "nothing behind the sign-in screen may still be clickable"
        );
    }

    #[test]
    fn the_sign_in_screen_explains_the_page_that_looks_broken() {
        // Goal: the redirect lands on a page that reads as an error, and a user
        // who is not warned will assume the sign-in failed and give up. Saying
        // so up front is the single most valuable line on this screen.
        let mut sc = screen();
        signing_in(&mut sc);
        let out = text(&mut sc.app, 88, 24);
        assert!(out.contains("looks like an error"), "{out}");
        assert!(out.contains("That is"), "and that it is expected: {out}");
        assert!(out.contains("paste"), "{out}");
        assert!(out.contains("[Enter]") && out.contains("[Esc]"), "{out}");
    }

    #[test]
    fn a_pasted_url_shows_its_tail_rather_than_its_head() {
        // Goal: the URL is far wider than the box, and the useful part - the
        // code - is at the end. Showing the head would look identical for a
        // successful paste and a wrong one.
        let mut sc = screen();
        signing_in(&mut sc);
        sc.app.on_paste(&format!(
            "https://tidal.com/android/login/auth?{}code=ENDCODE",
            "x".repeat(200)
        ));
        let out = text(&mut sc.app, 88, 24);
        assert!(out.contains("ENDCODE"), "the tail must be visible: {out}");
    }

    #[test]
    fn a_bad_paste_is_explained_without_losing_the_screen() {
        // Goal: the likeliest mistake is pasting the login page instead of the
        // page it redirected to. That has to be recoverable in place.
        let mut sc = screen();
        signing_in(&mut sc);
        sc.app.on_paste("https://login.tidal.com/authorize");
        sc.app.on_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        ));
        let out = text(&mut sc.app, 88, 24);
        assert!(out.contains("query string"), "the reason: {out}");
        assert!(
            out.contains("[Enter]"),
            "still on the sign-in screen: {out}"
        );
    }

    // ---- measurement harness ----
    //
    // Outside the normal suite: it times thousands of frames. Run deliberately:
    //   cargo test -p priel-tui -- --ignored --nocapture measure_
    //
    // What it settled is written up in
    // `docs/adr/0002-a-display-of-the-audio-costs-the-gapless-transition.md`.

    #[test]
    #[ignore = "times thousands of frames"]
    fn measure_what_redrawing_on_every_tick_would_cost() {
        // Goal: `run` draws only when the app says something changed, because
        // priel runs for hours in front of a screen that mostly does not move.
        // Anything driven by the audio marks the screen changed on every tick
        // for as long as a track plays, so this is the saving that would be
        // handed back. Each frame is built from nothing, which is what a screen
        // that changed everywhere amounts to; the terminal write is not
        // included, so the number is a floor rather than the whole bill.
        const FRAMES: u32 = 500;
        let mut sc = screen();
        sc.app.favorites = (1..=500)
            .map(|id| track(id, "A track with a plausible sort of title"))
            .collect();
        let started = std::time::Instant::now();
        for _ in 0..FRAMES {
            let mut term = Terminal::new(TestBackend::new(120, 40)).expect("backend");
            term.draw(|f| render(f, &mut sc.app)).expect("render");
        }
        let per_frame = started.elapsed().as_secs_f64() / f64::from(FRAMES);
        println!(
            "MEASURE a full 120x40 frame costs {:.0} us; at the 10 fps the event loop allows that \
             is {:.1}% of one core, at 30 fps {:.1}%",
            per_frame * 1e6,
            per_frame * 10.0 * 100.0,
            per_frame * 30.0 * 100.0
        );
    }

    // ---- editing playlists ----

    fn with_two_playlists(sc: &mut Screen) {
        sc.app.playlists = vec![
            priel_core::Playlist {
                uuid: "a1".into(),
                title: "Morning".into(),
                num_tracks: 12,
                duration_secs: 900,
            },
            priel_core::Playlist {
                uuid: "b2".into(),
                title: "Evening".into(),
                num_tracks: 3,
                duration_secs: 400,
            },
        ];
        sc.app.view = View::Playlists;
    }

    #[test]
    fn the_confirmation_names_what_it_will_destroy_and_says_it_is_final() {
        // Goal: this is the one screen where saying yes cannot be walked back,
        // so the question has to be checkable by the person answering it. A
        // uuid, an index, or a bare "are you sure" would all be answered out of
        // habit.
        let mut sc = screen();
        with_two_playlists(&mut sc);
        press(&mut sc.app, 'X');
        let out = text(&mut sc.app, 90, 26);
        assert!(out.contains("Morning"), "it names the playlist: {out}");
        assert!(
            out.contains("no way to bring it back"),
            "and says it is final: {out}"
        );
        assert!(
            out.contains("delete it"),
            "the control says what it does, not OK: {out}"
        );
        assert!(out.contains("keep it"), "and so does the other one: {out}");
    }

    #[test]
    fn the_confirmations_controls_are_clickable_exactly_where_they_were_painted() {
        // Goal: the hit box and the painted cells are built in one walk, so a
        // click cannot land on "delete it" while the pointer is over "keep it".
        // On this screen that difference is a playlist.
        let mut sc = screen();
        with_two_playlists(&mut sc);
        press(&mut sc.app, 'X');
        assert_eq!(painted(&mut sc.app, 90, 26, Hit::ConfirmYes), "y");
        assert_eq!(painted(&mut sc.app, 90, 26, Hit::ConfirmNo), "n");
    }

    #[test]
    fn a_confirmation_too_short_to_draw_its_controls_registers_none() {
        // Goal: a control clipped off the box must not still answer to a click
        // at the place it would have been - which on this screen would be a
        // delete nobody could see they were agreeing to.
        let mut sc = screen();
        with_two_playlists(&mut sc);
        press(&mut sc.app, 'X');
        let _ = text(&mut sc.app, 90, 5);
        assert!(
            !sc.app.hits.iter().any(|(_, h)| *h == Hit::ConfirmYes),
            "nothing was painted, so nothing may be clicked"
        );
    }

    #[test]
    fn the_name_prompt_shows_what_has_been_typed() {
        // Goal: it is a text box, and a text box that does not echo is one
        // nobody can check before pressing Enter.
        let mut sc = screen();
        with_two_playlists(&mut sc);
        press(&mut sc.app, 'N');
        for c in "Late night".chars() {
            press(&mut sc.app, c);
        }
        let out = text(&mut sc.app, 90, 26);
        assert!(out.contains("Name the new playlist"), "{out}");
        assert!(out.contains("Late night"), "{out}");
        assert_eq!(painted(&mut sc.app, 90, 26, Hit::SubmitPrompt), "Enter");
    }

    #[test]
    fn the_picker_lists_the_playlists_a_track_can_go_into() {
        // Goal: the choice has to be readable before it is made, and a row's hit
        // box has to be the row that was drawn - adding a track to the wrong
        // playlist is a mess somebody has to clean up by hand.
        let mut sc = screen();
        with_two_playlists(&mut sc);
        sc.app.view = View::Favorites;
        sc.app.favorites = vec![track(1, "One")];
        press(&mut sc.app, 'a');
        let out = text(&mut sc.app, 90, 26);
        assert!(out.contains("Add to playlist"), "{out}");
        assert!(out.contains("Morning"), "{out}");
        assert!(out.contains("Evening"), "{out}");
        assert!(
            out.contains("Enter add"),
            "it says what choosing does: {out}"
        );

        let rows = sc.app.add_rows.clone();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[1].1, 1,
            "the second box stands for the second playlist"
        );
    }

    #[test]
    fn the_picker_says_it_is_still_fetching_rather_than_showing_an_empty_list() {
        // Goal: somebody who has never opened the playlists tab has none loaded,
        // and an empty picker would read as "you have no playlists".
        let mut sc = screen();
        sc.app.favorites = vec![track(1, "One")];
        press(&mut sc.app, 'a');
        let out = text(&mut sc.app, 90, 26);
        assert!(out.contains("Fetching your playlists"), "{out}");
        assert!(sc.app.add_rows.is_empty(), "and nothing to click yet");
    }

    #[test]
    fn a_modal_of_this_feature_covers_the_list_behind_it() {
        // Goal: all three are modal. What is behind must not show through, and
        // - more to the point - the header's controls registered earlier in the
        // frame must not still be reachable.
        let mut sc = screen();
        with_two_playlists(&mut sc);
        sc.app.favorites = vec![track(1, "Hidden Title")];
        for (open, name) in [('N', "prompt"), ('X', "confirmation")] {
            sc.app.view = View::Playlists;
            sc.app.mode = Mode::Normal;
            press(&mut sc.app, open);
            let out = text(&mut sc.app, 90, 26);
            assert!(!out.contains("Hidden Title"), "the {name} covers it: {out}");
            assert!(
                !sc.app.hits.iter().any(|(_, h)| *h == Hit::Quit),
                "and nothing behind the {name} is clickable"
            );
        }
    }

    // ---- readability: alignment, truncation and one spelling per fact ----

    /// The leading blanks on a line, which is where its content starts.
    fn indent(line: &str) -> usize {
        line.len() - line.trim_start().len()
    }

    #[test]
    fn the_output_badge_starts_in_the_same_column_whether_or_not_one_is_open() {
        // Goal: the bottom row must not move when an output opens.
        // `device_readout` returned a leading space in one case and not in the
        // other, so the verdict, the activity slot and every key hint - and
        // every one of their hit boxes - stepped one cell right the moment
        // playback started.
        // Method: render both states and compare where the row's content
        // begins.
        let mut sc = screen();
        let idle = draw(&mut sc.app, 130, 12);
        let idle_row = idle.last().cloned().unwrap_or_default();
        chain(&mut sc, 24, 96_000, 96_000, "s32");
        let open = draw(&mut sc.app, 130, 12);
        let open_row = open.last().cloned().unwrap_or_default();
        assert_eq!(
            indent(&idle_row),
            indent(&open_row),
            "idle: {idle_row}\nopen: {open_row}"
        );
    }

    #[test]
    fn a_row_names_the_quality_the_way_the_badge_does() {
        // Goal: one fact, one spelling. The wire says `HI_RES_LOSSLESS`; the
        // badge beside the playing track says `HI-RES`; the list said
        // `HI_RES_…` because the raw token did not fit its own column, so the
        // same track was named two ways two lines apart.
        let mut sc = screen();
        let mut t = track(1, "T");
        t.quality = "HI_RES_LOSSLESS".into();
        favorites_arrive(&mut sc, vec![t]);
        let out = text(&mut sc.app, 120, 10);
        assert!(out.contains("HI-RES"), "{out}");
        assert!(
            !out.contains("HI_RES"),
            "the wire token must not reach a row: {out}"
        );
    }

    #[test]
    fn the_source_badge_is_joined_on_with_an_even_separator() {
        // Goal: the separator between the title and the badge carried three
        // spaces on its left and two on its right, where every separator inside
        // the badge carries one of each. An uneven gap around one glyph reads
        // as a misalignment rather than as a grouping.
        let mut sc = screen();
        sc.app.now_playing = Some(track(1, "So What"));
        sc.app.now_meta = crate::app::StreamMeta {
            bit_depth: 24,
            sample_rate: 192_000,
            codec: "flac".into(),
            quality: "HI_RES_LOSSLESS".into(),
        };
        let out = text(&mut sc.app, WIDE_COLS - 1, 12);
        assert!(out.contains("  ·  24-bit · 192 kHz"), "{out}");
        assert!(
            !out.contains("   ·  24-bit"),
            "and no third space on the left: {out}"
        );
    }

    #[test]
    fn a_field_with_no_room_truncates_to_nothing_rather_than_overflowing() {
        // Goal: `trunc(s, 0)` returned a lone ellipsis, one cell wider than the
        // field it was asked to fit. Reachable from the device picker
        // (`body.width / 2`) and the add-to picker (`body.width - 14`) on a
        // narrow overlay, where one cell of overflow shifts the column beside
        // it.
        assert_eq!(super::trunc("anything", 0), "");
        assert_eq!(super::trunc("anything", 1), "…");
        assert_eq!(super::trunc("ab", 2), "ab");
    }

    /// Where a line's content starts, counted from the overlay's own left
    /// border rather than from the edge of the frame - the list behind an
    /// overlay paints the columns to its left, so a raw indent measures that
    /// instead.
    fn inside(line: &str, border: usize) -> usize {
        let after: String = line.chars().skip(border + 1).collect();
        after.len() - after.trim_start().len()
    }

    #[test]
    fn an_overlay_body_starts_where_its_own_footer_does() {
        // Goal: one left edge per box. The recent log and the device picker's
        // empty state sat against the border while their own footers were
        // indented two cells, so each of those boxes had a ragged left edge
        // that no other overlay has.
        // Method: find the box's own left border from its title row, then
        // measure the body and the footer from there.
        for (mode, title) in [(Mode::Log, "Recent log"), (Mode::Devices, "Output device")] {
            let name = format!("{mode:?}");
            let mut sc = screen();
            sc.app.set_mode_for_test(mode);
            let frame = draw(&mut sc.app, 100, 30);
            let border = frame
                .iter()
                .find(|l| l.contains(title))
                // The last corner on the row, not the first: the list behind
                // the overlay draws its own border further left.
                .and_then(|l| {
                    l.char_indices()
                        .rfind(|(_, c)| *c == '\u{250c}')
                        .map(|(b, _)| l[..b].chars().count())
                })
                .unwrap_or_default();
            let body = frame
                .iter()
                .find(|l| l.contains("Nothing recorded yet") || l.contains("No output devices"))
                .cloned()
                .unwrap_or_default();
            let footer = frame
                .iter()
                .find(|l| l.contains("Esc or q to close"))
                .cloned()
                .unwrap_or_default();
            assert_eq!(
                inside(&body, border),
                inside(&footer, border),
                "{name}\nbody:   {body}\nfooter: {footer}"
            );
        }
    }

    #[test]
    fn every_overlay_says_the_way_out_the_same_way() {
        // Goal: five overlays print one closing instruction and one of them
        // used to say `press ?, Esc or q to close` where the rest said
        // `M, Esc or q to close`. A single stray verb is the kind of drift the
        // reader reads as a difference in meaning.
        for mode in [
            Mode::Help,
            Mode::Log,
            Mode::Graph,
            Mode::Devices,
            Mode::Themes,
        ] {
            let name = format!("{mode:?}");
            let mut sc = screen();
            sc.app.set_mode_for_test(mode);
            let out = text(&mut sc.app, 100, 40);
            assert!(out.contains(", Esc or q to close"), "{name}: {out}");
            assert!(!out.contains("press "), "{name} says it its own way: {out}");
        }
    }

    /// Display width, measured through ratatui rather than through the crate
    /// `ui` measures with: an independent oracle for the same number.
    fn drawn(s: &str) -> usize {
        ratatui::text::Span::raw(s).width()
    }

    #[test]
    fn truncation_cuts_at_a_cell_count_not_a_character_count() {
        // Goal: a CJK title paints two cells per character, so a field asked
        // for twelve cells was painting up to twenty-four and shifting every
        // column to its right off the grid. Measured with `Span::width`, which
        // is what ratatui itself draws with.
        let wide = "夜に駆ける夜に駆ける夜に駆ける夜に駆ける";
        let cut = super::trunc(wide, 12);
        assert!(
            drawn(&cut) <= 12,
            "{cut:?} paints {} cells in a 12-cell field",
            drawn(&cut)
        );
        assert!(cut.ends_with('…'), "a cut field says it was cut: {cut:?}");
    }

    #[test]
    fn a_string_that_fits_in_cells_is_left_alone() {
        // Goal: the other half of the same bug. Six wide characters are twelve
        // cells, so a twelve-cell field holds them whole - and a character
        // count would have kept sixteen of them.
        let six = "夜に駆ける夜";
        assert_eq!(drawn(six), 12);
        assert_eq!(super::trunc(six, 12), six);
        assert!(super::trunc(six, 11).ends_with('…'));
    }

    #[test]
    fn combining_marks_cost_no_cells_of_their_own() {
        // Goal: an accent is a separate character that paints on the letter
        // before it. Counting characters would cut a name in half for accents
        // that take no room at all.
        let accented = "Bjo\u{308}rk Guðmundsdóttir";
        assert!(accented.chars().count() > drawn(accented));
        assert_eq!(super::trunc(accented, drawn(accented)), accented);
    }

    #[test]
    fn a_two_cell_emoji_is_measured_as_two() {
        // Goal: a title with an emoji in it is ordinary in a catalogue, and it
        // paints two cells per glyph like any other wide character.
        let s = "🎵🎵🎵🎵";
        assert_eq!(drawn(&super::trunc(s, 5)), 5);
        assert!(drawn(&super::trunc(s, 4)) <= 4);
    }

    #[test]
    fn a_field_is_exactly_as_many_cells_as_it_was_asked_for() {
        // Goal: `format!("{:<32}")` pads by character count, so a padded CJK
        // title ran to sixty-four cells with thirty-two spaces after it. A
        // column that pads by cells cannot push the column beside it along.
        for s in ["Nude", "夜に駆ける夜に駆ける", "Bjo\u{308}rk", "🎵 mix", ""] {
            assert_eq!(drawn(&super::field(s, 20)), 20, "{s:?}");
            assert_eq!(drawn(&super::field(s, 6)), 6, "{s:?}");
        }
    }

    /// The box's own line: the top border, with the list title on it.
    fn title_line(app: &mut App, w: u16) -> String {
        draw(app, w, 12).remove(1)
    }

    #[test]
    fn the_list_title_carries_no_key_hints() {
        // Goal: the hints were about eighty-five cells in a seventy-eight cell
        // box, so an eighty-column terminal deleted a binding mid-word - the
        // failure class `push_hints` was hardened against, on the commonest
        // terminal width there is. They were also five different grammars for
        // what the bottom row and the `?` reference already say, and since the
        // reference became a complete clickable menu nothing is lost with them.
        let mut sc = screen();
        sc.app.playlists = vec![Playlist {
            uuid: "u".into(),
            title: "Deep Cuts".into(),
            num_tracks: 18,
            duration_secs: 60,
        }];
        sc.app.open_playlist = Some(("u".into(), "Deep Cuts".into()));
        sc.app.open_mix = Some(("m".into(), "My Mix 1".into()));
        sc.app.search_query = "blue".into();
        sc.app.search_tracks = vec![track(9, "Blue in Green")];
        for view in [
            View::Favorites,
            View::Playlists,
            View::PlaylistTracks,
            View::Mixes,
            View::MixTracks,
            View::Search,
        ] {
            sc.app.view = view;
            for mode in ["Normal", "Search"] {
                sc.app.mode = if mode == "Search" {
                    Mode::Search
                } else {
                    Mode::Normal
                };
                for w in [60u16, 80, 120] {
                    let line = title_line(&mut sc.app, w);
                    for hint in ["j/k", "Enter", "Esc", "(", "refresh", "shuffle"] {
                        assert!(
                            !line.contains(hint),
                            "{view:?} {mode} at {w}: the title still names {hint}: {line}"
                        );
                    }
                }
            }
        }
        sc.app.mode = Mode::Normal;
    }

    #[test]
    fn an_opened_playlist_names_the_list_it_was_opened_from() {
        // Goal: opening a playlist used to change one character at the far left
        // of the title and nothing else, so the tab strip highlighted the same
        // tab one level up and one level down. The title carries the trail.
        let mut sc = screen();
        sc.app.view = View::PlaylistTracks;
        sc.app.open_playlist = Some(("u".into(), "Deep Cuts".into()));
        sc.app.playlist_tracks = vec![track(1, "One"), track(2, "Two")];
        sc.app.playlist_tracks_paging.total = 18;
        let line = title_line(&mut sc.app, 120);
        assert!(
            line.contains("Playlists › Deep Cuts — 2 loaded of 18"),
            "{line}"
        );
    }

    #[test]
    fn an_opened_mix_names_the_list_it_was_opened_from() {
        // Goal: the same trail from the other drill-down, so `Esc` has a
        // visible destination rather than one the user has to remember.
        let mut sc = screen();
        sc.app.view = View::MixTracks;
        sc.app.open_mix = Some(("m".into(), "My Mix 1".into()));
        sc.app.mix_tracks = vec![track(1, "One")];
        let line = title_line(&mut sc.app, 120);
        assert!(line.contains("Mixes › My Mix 1 — 1 loaded"), "{line}");
    }

    #[test]
    fn a_long_name_in_the_title_is_cut_so_the_count_survives() {
        // Goal: the title is the thing that was being clipped, and what a clip
        // takes is whatever is on the right - which is the count. Cut the name,
        // which the row below repeats, rather than the figure only this line
        // carries. Naming the two numbers made the count longer, so the widths
        // go down to one where the name is nearly all gone and the count is
        // still whole.
        let mut sc = screen();
        sc.app.view = View::PlaylistTracks;
        sc.app.open_playlist = Some((
            "u".into(),
            "A Playlist Whose Name Nobody Could Reasonably Have Expected To Fit".into(),
        ));
        sc.app.playlist_tracks = vec![track(1, "One")];
        sc.app.playlist_tracks_paging.total = 312;
        for w in [30u16, 40, 60, 80, 120] {
            let line = title_line(&mut sc.app, w);
            assert_eq!(drawn(&line), usize::from(w), "{w}: the box lost a cell");
            assert!(line.starts_with('┌') && line.ends_with('┐'), "{w}: {line}");
            assert!(
                line.contains("1 loaded of 312"),
                "{w}: the count was clipped away: {line}"
            );
        }
    }

    #[test]
    fn a_query_being_typed_keeps_its_caret_however_long_it_is() {
        // Goal: the title doubles as the search box, so what a clip takes is
        // the caret and the characters just typed. A text field cut from the
        // front keeps the end, which is where the typing is.
        let mut sc = screen();
        sc.app.view = View::Search;
        sc.app.mode = Mode::Search;
        sc.app.search_query = "a very long query that nobody would type but which must not \
             lose the cursor off the right hand end of the box"
            .into();
        let line = title_line(&mut sc.app, 60);
        assert_eq!(drawn(&line), 60, "the box lost a cell");
        assert!(
            line.contains("box ▏") || line.contains("box▏"),
            "the caret and the last words typed are gone: {line}"
        );
        assert!(line.contains('…'), "the cut is not marked: {line}");
    }

    #[test]
    fn the_track_columns_drop_in_a_documented_order() {
        // Goal: the row is a budget, not a constant, and what it gives up as it
        // narrows is written down. Duration is not in this table because it is
        // never dropped: it is pinned to the right edge at every width.
        let cols = super::track_columns;

        // Widest: title, artist, album, quality.
        for w in [92, 118, 198] {
            let c = cols(w);
            assert!(c.album > 0, "{w}: the album is what the width is for");
            assert!(c.artist > 0, "{w}");
            assert_eq!(c.quality, 8, "{w}");
        }
        // The album goes first.
        for w in [54, 78, 91] {
            let c = cols(w);
            assert_eq!(c.album, 0, "{w}: the album is the first column to go");
            assert!(c.artist > 0, "{w}: the artist outlives the album");
            assert_eq!(c.quality, 8, "{w}");
        }
        // Then the artist.
        for w in [38, 53] {
            let c = cols(w);
            assert_eq!(c.artist, 0, "{w}");
            assert_eq!(c.quality, 8, "{w}: the tier outlives the artist");
        }
        // Then the quality tier. The title and the duration are all that is left.
        for w in [20, 37] {
            let c = cols(w);
            assert_eq!(c.quality, 0, "{w}");
            assert!(c.title > 0, "{w}: the title is never dropped");
        }
    }

    #[test]
    fn a_column_that_is_drawn_is_wide_enough_to_read() {
        // Goal: the alternative to dropping a column is shaving every column
        // into uselessness, which is the failure this replaces. A column either
        // has room to say something or it is not there.
        for w in 12..=240usize {
            let c = super::track_columns(w);
            assert!(c.title >= 8 || w < 24, "{w}: {c:?}");
            assert!(c.artist == 0 || c.artist >= 12, "{w}: {c:?}");
            assert!(c.album == 0 || c.album >= 18, "{w}: {c:?}");
            assert!(
                c.album == 0 || c.artist > 0,
                "{w}: an album without an artist is out of order: {c:?}"
            );
            assert!(
                c.artist == 0 || c.quality > 0,
                "{w}: an artist without a tier is out of order: {c:?}"
            );
        }
    }

    #[test]
    fn a_row_fills_the_width_it_was_given_and_never_overruns_it() {
        // Goal: the duration is pinned right, which is only true if the row is
        // exactly as wide as the box. One cell over and the box eats it; one
        // cell under and the column of times stops lining up.
        let mut sc = screen();
        sc.app.favorites = vec![
            track(1, "Nude"),
            Track {
                id: 2,
                title: "夜に駆ける夜に駆ける夜に駆ける夜に駆ける".into(),
                artist: "Some Extremely Long Artist Name Indeed".into(),
                album: "An Album With A Rather Long Name Too".into(),
                duration_secs: 3671,
                quality: "LOSSLESS".into(),
                ..Track::default()
            },
        ];
        for w in 12..=240usize {
            for vi in 0..2 {
                let (text, _) = super::row_text(&sc.app, &[0, 1], vi, w);
                assert_eq!(drawn(&text), w, "row {vi} at {w}: {text:?}");
            }
        }
    }

    #[test]
    fn a_narrow_list_keeps_the_quality_and_the_duration() {
        // Goal: at sixty columns the fixed block ran past the right-hand edge
        // and the two right-most columns were silently clipped away. Nothing
        // told the user they existed.
        let mut sc = screen();
        sc.app.favorites = vec![track(1, "Everything In Its Right Place")];
        let out = text(&mut sc.app, 60, 20);
        assert!(out.contains("HI-RES"), "the tier was clipped away: {out}");
        assert!(out.contains("4:05"), "the duration was clipped away: {out}");
    }

    #[test]
    fn a_wide_list_spends_the_width_on_the_album_rather_than_on_blanks() {
        // Goal: at two hundred columns a hundred and sixteen cells of every row
        // were blank while `Track::album` was fetched, stored and never drawn.
        let mut sc = screen();
        sc.app.favorites = vec![track(1, "Nude")];
        let wide = text(&mut sc.app, 200, 20);
        assert!(wide.contains("Album"), "the album is not drawn: {wide}");
        let narrow = text(&mut sc.app, 80, 20);
        assert!(
            !narrow.contains("Album"),
            "the album should have been dropped first: {narrow}"
        );
    }

    #[test]
    fn the_duration_is_pinned_to_the_right_edge_at_every_width() {
        // Goal: `number-tabular` - a column of times is only scannable when the
        // digits line up, and a duration floating at column 66 in a 198-cell
        // box is not a column at all.
        let mut sc = screen();
        sc.app.favorites = vec![track(1, "Nude"), track(2, "Weird Fishes")];
        for w in [60u16, 80, 120, 200] {
            // The rows start at `list_inner`, which is below the column header
            // wherever one was drawn.
            let _ = draw(&mut sc.app, w, 20);
            let inner = sc.app.list_inner;
            let first = column_of(&mut sc.app, w, 20, inner.y, "4:05");
            let second = column_of(&mut sc.app, w, 20, inner.y + 1, "4:05");
            assert_eq!(first, second, "{w}: the two durations are not a column");
            // The list's own right-hand edge, which is the terminal's below the
            // breakpoint and the queue column's left border above it. The last cell a
            // row may paint is the one before it, and a four-digit time starts
            // three cells before that.
            assert_eq!(
                first,
                Some(inner.x + inner.width - 4),
                "{w}: the duration is not against the right-hand edge"
            );
        }
    }

    /// The column an ASCII needle starts at on row `y`, scanned cell by cell.
    ///
    /// A character index into a joined line is not a column: a wide glyph fills
    /// one cell and leaves the next one blank, so the two disagree by one per
    /// wide glyph - which is the whole bug under test.
    fn column_of(app: &mut App, w: u16, h: u16, y: u16, needle: &str) -> Option<u16> {
        let mut term = Terminal::new(TestBackend::new(w, h)).expect("backend");
        term.draw(|f| render(f, app)).expect("render");
        let buf = term.backend().buffer().clone();
        (0..w).find(|x| {
            (*x..w)
                .map(|i| buf[(i, y)].symbol())
                .collect::<String>()
                .starts_with(needle)
        })
    }

    #[test]
    fn the_header_sits_over_the_columns_it_names_at_every_breakpoint() {
        // Goal: a header one cell out of step names the column beside the one
        // it sits over, which is worse than no header at all. Read off real
        // frames at the four sizes the audit uses, because alignment is a
        // property of what was painted and not of what the code meant to paint.
        let mut sc = screen();
        sc.app.favorites = vec![track(1, "Nude"), track(2, "Weird Fishes")];
        for (w, h) in [(60u16, 20u16), (80, 24), (120, 30), (200, 40)] {
            let _ = draw(&mut sc.app, w, h);
            let inner = sc.app.list_inner;
            let head = inner.y - 1;
            let c = super::track_columns(inner.width as usize);
            let mut named = vec![("Title", "Nude")];
            if c.artist > 0 {
                named.push(("Artist", "Artist"));
            }
            if c.album > 0 {
                named.push(("Album", "Album"));
            }
            if c.quality > 0 {
                named.push(("Quality", "HI-RES"));
            }
            for (label, value) in named {
                let over = column_of(&mut sc.app, w, h, head, label);
                let under = column_of(&mut sc.app, w, h, inner.y, value);
                assert!(over.is_some(), "{w}: no {label} header was drawn");
                assert_eq!(over, under, "{w}: {label} is not over its own column");
            }
            // The times are pinned to the right-hand edge, so their header
            // lines up on that edge rather than on its first letter.
            let length = column_of(&mut sc.app, w, h, head, "Length");
            assert_eq!(
                length.map(|x| x + 6),
                Some(inner.x + inner.width),
                "{w}: the Length header is not against the right-hand edge"
            );
        }
    }

    #[test]
    fn the_header_names_a_column_exactly_when_the_row_draws_one() {
        // Goal: the failure this must not have is a header naming a column the
        // row gave up. Swept across every width rather than checked at the four
        // breakpoints, because the drop order is a budget and its edges are
        // where a second list of names would first disagree with the first.
        for w in 12..=240usize {
            let c = super::track_columns(w);
            let head = super::header_text(w);
            assert_eq!(head.contains("Artist"), c.artist > 0, "{w}: {head:?}");
            assert_eq!(head.contains("Album"), c.album > 0, "{w}: {head:?}");
            assert_eq!(head.contains("Quality"), c.quality > 0, "{w}: {head:?}");
            assert_eq!(drawn(&head), w, "{w}: the header overruns its box");
        }
    }

    #[test]
    fn a_row_of_a_name_and_a_time_is_not_given_a_header_to_explain_it() {
        // Goal: the header costs a line of list, and a line of list is the
        // scarcest thing on the screen. Where the row is a title and a duration
        // there are no two columns an eye could confuse, so the line stays a
        // track.
        let mut sc = screen();
        sc.app.favorites = (1..=8).map(|i| track(i, "Nude")).collect();
        let out = text(&mut sc.app, 44, 20);
        assert!(!out.contains("Title"), "a header was charged for: {out}");
        assert!(!out.contains("Length"), "a header was charged for: {out}");
    }

    #[test]
    fn a_click_lands_on_the_row_it_was_painted_over() {
        // Goal: `list_inner` is what a click is measured against, so a header
        // counted among the rows would put every row one cell above where it
        // was clicked. Anchored on the line the track was actually painted on
        // rather than on `list_inner`, which is the value under test.
        let mut sc = screen();
        sc.app.favorites = (1..=6).map(|i| track(i, &format!("Track {i}"))).collect();
        let lines = draw(&mut sc.app, 80, 24);
        let third = lines
            .iter()
            .position(|l| l.contains("Track 3"))
            .expect("the third track was not painted");
        let y = u16::try_from(third).expect("a frame is twenty-four rows tall");
        assert_eq!(sc.app.click_at(4, y), Click::Row(2), "the wrong row");
        // Three rows up is the header, the first track being directly below it.
        assert_eq!(
            sc.app.click_at(4, y - 3),
            Click::Nothing,
            "the header answered a click as though it were a track"
        );
    }

    #[test]
    fn a_list_with_no_room_beneath_a_header_spends_the_line_on_a_track() {
        // Goal: a header over a single row labels more than it lists. The line
        // is only worth taking while there are rows left to explain.
        let mut sc = screen();
        sc.app.favorites = (1..=6).map(|i| track(i, "Nude")).collect();
        // One row of tabs, five for the now-playing box, one for the keys
        // below it, and the list box's own two borders: two lines are left
        // inside it.
        let out = text(&mut sc.app, 80, 11);
        assert!(
            !out.contains("Title"),
            "the last lines went to a header: {out}"
        );
        assert!(out.contains("Nude"), "no track is left: {out}");
    }

    #[test]
    fn a_list_of_playlists_is_not_given_the_track_columns_header() {
        // Goal: the playlist and mix rows are a different row entirely - a
        // name, a count and a running time, built by `row_text`'s own branches
        // and not by `track_columns` at all. A header over them would name
        // three columns none of which is there.
        let mut sc = screen();
        sc.app.view = View::Playlists;
        sc.app.playlists = vec![Playlist {
            uuid: "u".into(),
            title: "Mine".into(),
            num_tracks: 4,
            duration_secs: 600,
        }];
        let out = text(&mut sc.app, 120, 30);
        assert!(!out.contains("Quality"), "the wrong header: {out}");
        assert!(!out.contains("Length"), "the wrong header: {out}");
    }

    #[test]
    fn a_wide_title_leaves_the_columns_beside_it_where_they_were() {
        // Goal: read off a rendered frame, not asserted in the abstract. A CJK
        // title is ordinary in a catalogue and paints two cells per character,
        // and the row carrying one used to push the artist, the quality and the
        // duration rightwards - off the edge of the box on a narrow terminal.
        let mut sc = screen();
        sc.app.favorites = vec![
            track(1, "Nude"),
            Track {
                id: 2,
                title: "夜に駆ける夜に駆ける夜に駆ける夜に駆ける".into(),
                artist: "Artist".into(),
                quality: "HI-RES".into(),
                duration_secs: 245,
                ..Track::default()
            },
        ];
        let _ = draw(&mut sc.app, 80, 24);
        let top = sc.app.list_inner.y;
        let plain = column_of(&mut sc.app, 80, 24, top, "HI-RES");
        let wide = column_of(&mut sc.app, 80, 24, top + 1, "HI-RES");
        assert!(plain.is_some(), "the plain row lost its quality column");
        assert_eq!(wide, plain, "the wide row's quality column moved");
    }

    #[test]
    fn a_field_with_no_room_holds_nothing() {
        // Goal: a zero-width field once returned the ellipsis on its own, one
        // cell wider than the field it was asked to fit.
        assert_eq!(super::trunc("Nude", 0), "");
        assert_eq!(super::field("Nude", 0), "");
    }

    // ---- the queue in its column, and the second cursor ----

    /// A rendered app with a queue in the column and something playing from it.
    fn queued(n: u64, pos: usize) -> Screen {
        let mut sc = screen();
        sc.app.favorites = (1..=n).map(|i| track(i, &format!("Track {i}"))).collect();
        sc.app.queue = (1..=n).map(|i| track(i, &format!("Track {i}"))).collect();
        sc.app.queue_pos = pos;
        sc.app.queue_selected = pos;
        sc.app.now_playing = Some(track(
            u64::try_from(pos).unwrap_or(0) + 1,
            &format!("Track {}", pos + 1),
        ));
        sc
    }

    /// The rows the queue painted, read out of the rect the renderer published.
    fn queue_rows(app: &mut App, w: u16, h: u16) -> Vec<String> {
        let mut term = Terminal::new(TestBackend::new(w, h)).expect("backend");
        term.draw(|f| render(f, app)).expect("render");
        let inner = app.queue_inner;
        let buf = term.backend().buffer().clone();
        (inner.y..inner.y.saturating_add(inner.height))
            .map(|y| {
                (inner.x..inner.x.saturating_add(inner.width))
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    /// The backing of one queue entry's title row. An entry is two rows tall, so
    /// the title sits `QUEUE_ROWS_PER_ENTRY` rows down per entry above the offset.
    fn queue_backing(app: &mut App, w: u16, h: u16, entry: usize) -> Color {
        let mut term = Terminal::new(TestBackend::new(w, h)).expect("backend");
        term.draw(|f| render(f, app)).expect("render");
        let inner = app.queue_inner;
        let offset = u16::try_from(entry.saturating_sub(app.queue_offset) * QUEUE_ROWS_PER_ENTRY)
            .unwrap_or(0);
        let buf = term.backend().buffer().clone();
        buf[(inner.x, inner.y + offset)].bg
    }

    #[test]
    fn the_column_carries_the_queue_with_what_has_played_above_it() {
        // Goal: the queue is navigable in both directions, and what makes
        // "backward" real is that the tracks already played are on screen above
        // the current one rather than only reachable by a key. Method: render a
        // queue mid-way through and read the rows out of the column in order.
        let mut sc = queued(6, 3);
        let titles = queue_titles(&mut sc.app, WIDE_COLS, 30);
        assert!(
            titles.iter().take(3).any(|r| r.contains("Track 1")),
            "what has played is not above the current track: {titles:?}"
        );
        let current = titles
            .iter()
            .position(|r| r.contains("Track 4"))
            .expect("the current track is in the queue");
        assert_eq!(
            current, 3,
            "the current track is under its history: {titles:?}"
        );
        assert!(
            titles.iter().any(|r| r.contains("Track 5")),
            "what is still to come is below it: {titles:?}"
        );
        // The ♪ is on the playing entry's title row, two rows down per entry.
        let rows = queue_rows(&mut sc.app, WIDE_COLS, 30);
        assert!(
            rows[current * QUEUE_ROWS_PER_ENTRY].contains('♪'),
            "the mark is not on the current track's title row: {rows:?}"
        );
    }

    /// A queue built the way a listener builds one, with the shuffle on: Enter
    /// on the browse list, then `s`. The order only exists when the queue was
    /// made through the code that lays one.
    fn shuffled(n: u64) -> Screen {
        let mut sc = screen();
        sc.app.favorites = (1..=n).map(|i| track(i, &format!("Track {i}"))).collect();
        sc.app
            .on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        sc.app
            .on_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
        sc
    }

    /// The titles the panel painted, one per entry, with the lead cells taken
    /// off. Every entry is a title row followed by an artist row, so the titles
    /// are the rows the entry stride starts on.
    fn queue_titles(app: &mut App, w: u16, h: u16) -> Vec<String> {
        queue_rows(app, w, h)
            .into_iter()
            .step_by(QUEUE_ROWS_PER_ENTRY)
            .map(|r| {
                // Off the front: the played/radio marks. Off the back: the per-row
                // heart and add controls.
                r.trim_start_matches(['♪', '~', ' '])
                    .trim_end_matches([' ', '♥', '♡', '+'])
                    .to_string()
            })
            .filter(|r| !r.is_empty())
            .collect()
    }

    /// The artist rows the panel painted, one per entry: the rows between the
    /// titles, trimmed of the indent that nests them under the title above.
    fn queue_artists(app: &mut App, w: u16, h: u16) -> Vec<String> {
        queue_rows(app, w, h)
            .into_iter()
            .skip(1)
            .step_by(QUEUE_ROWS_PER_ENTRY)
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty())
            .collect()
    }

    #[test]
    fn the_panel_draws_the_play_order_rather_than_the_listing_behind_it() {
        // Goal: the panel is a readout of what will play. With the shuffle on
        // that is the order, not the queue it is laid over - drawing the queue
        // would put a track under the current row that is not the one coming
        // next, which is the whole complaint. Method: build a shuffled queue
        // through the keys and read the rows back out of a real frame.
        let mut sc = shuffled(9);
        let expected: Vec<String> = (0..9)
            .filter_map(|row| sc.app.queue_at(row))
            .filter_map(|index| sc.app.queue.get(index).map(|t| t.title.clone()))
            .collect();
        let drawn = queue_titles(&mut sc.app, WIDE_COLS, 30);
        assert!(drawn.len() >= 5, "too few rows to tell: {drawn:?}");
        assert_eq!(drawn, expected[..drawn.len()], "the panel walks the order");
        let listing: Vec<String> = sc.app.queue.iter().map(|t| t.title.clone()).collect();
        assert_ne!(drawn, listing[..drawn.len()], "and it was dealt: {drawn:?}");
    }

    #[test]
    fn turning_the_shuffle_either_way_keeps_the_track_playing_in_sight() {
        // Goal: both ways move the track playing to another row, and in a long
        // queue that is off the screen. Scrolling the column hands it the
        // keyboard, which stops it following the music - so the listener who had
        // been looking at the queue was the one who lost their place. Method:
        // scroll far away with the keyboard in the queue, turn the shuffle each
        // way, and read the frame.
        let press = |app: &mut App, c| {
            app.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        };
        for playing in [0, 100, 199] {
            let mut sc = shuffled(200);
            press(&mut sc.app, 's'); // off: the listing order
            sc.app.queue_selected = playing;
            let _ = queue_titles(&mut sc.app, WIDE_COLS, 30);
            sc.app
                .on_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
            sc.app
                .on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            let title = format!("Track {}", playing + 1);
            assert_eq!(
                sc.app.now_playing.as_ref().map(|t| t.title.clone()),
                Some(title.clone())
            );

            for away in ['g', 'G'] {
                press(&mut sc.app, away);
                let _ = queue_titles(&mut sc.app, WIDE_COLS, 30);
                press(&mut sc.app, 's'); // on: first in the order
                let drawn = queue_titles(&mut sc.app, WIDE_COLS, 30);
                assert_eq!(drawn.first(), Some(&title), "{away}: {drawn:?}");

                press(&mut sc.app, away);
                let _ = queue_titles(&mut sc.app, WIDE_COLS, 30);
                press(&mut sc.app, 's'); // off: its place in the listing
                let drawn = queue_titles(&mut sc.app, WIDE_COLS, 30);
                let at = drawn.iter().position(|t| *t == title);
                assert!(at.is_some(), "{away}: {title} is not in {drawn:?}");
                if playing < 199 {
                    assert_eq!(at, Some(0), "with what follows it in sight");
                } else {
                    assert!(drawn.len() > 3, "no empty column below it: {drawn:?}");
                }
            }
        }
    }

    #[test]
    fn history_in_the_panel_means_played_in_this_order() {
        // Goal: with an order, everything the panel says about position has to
        // be said about the row - "above the current track" means "already
        // played in this order" and not "earlier in the listing", the ♪ is on
        // the row the music is on, and the counter counts rows. Method: advance
        // twice through the order and read the whole column, five queues over:
        // one listing index that happened to equal its row would prove nothing.
        for deal in 0..5 {
            let mut sc = shuffled(9);
            for _ in 0..2 {
                sc.app
                    .on_key(KeyEvent::new(KeyCode::Char('L'), KeyModifiers::NONE));
            }
            let t = sc.app.theme();
            let mut term = Terminal::new(TestBackend::new(WIDE_COLS, 30)).expect("backend");
            term.draw(|f| render(f, &mut sc.app)).expect("render");
            let playing_row = sc.app.playing_row();
            assert_eq!(playing_row, 2, "two rows into the order");

            let inner = sc.app.queue_inner;
            let buf = term.backend().buffer().clone();
            // Each entry is two rows, so an entry's title is that stride down.
            let drawn = (usize::from(inner.height) / QUEUE_ROWS_PER_ENTRY).min(9);
            for entry in (0..drawn).filter(|entry| *entry != playing_row) {
                let y = inner.y + u16::try_from(entry * QUEUE_ROWS_PER_ENTRY).unwrap_or(0);
                let want = if entry < playing_row { t.faint } else { t.text };
                assert_eq!(
                    buf[(inner.x + 3, y)].fg,
                    want,
                    "entry {entry} of deal {deal} is on the wrong side of the music"
                );
                assert_ne!(buf[(inner.x, y)].symbol(), "♪", "one mark, on one row");
            }
            let playing_y =
                inner.y + u16::try_from(playing_row * QUEUE_ROWS_PER_ENTRY).unwrap_or(0);
            assert_eq!(
                buf[(inner.x, playing_y)].symbol(),
                "♪",
                "and it is on the row the music is on"
            );
            assert!(
                text(&mut sc.app, WIDE_COLS, 30).contains("Queue 3/9"),
                "the counter counts rows of the order"
            );
        }
    }

    #[test]
    fn what_has_played_is_dimmed_and_what_is_playing_is_not() {
        // Goal: history is shown *as* history - it has to be legible without
        // competing with the two rows that say where the music actually is.
        // Method: read the foregrounds of a played row and of the current one.
        let mut sc = queued(6, 3);
        let t = sc.app.theme();
        let mut term = Terminal::new(TestBackend::new(WIDE_COLS, 30)).expect("backend");
        term.draw(|f| render(f, &mut sc.app)).expect("render");
        let inner = sc.app.queue_inner;
        let buf = term.backend().buffer().clone();
        assert_eq!(
            buf[(inner.x + 3, inner.y)].fg,
            t.faint,
            "history is not dim"
        );
        // Entry 4 is still to come - four entries down, two rows each.
        let upcoming = inner.y + u16::try_from(4 * QUEUE_ROWS_PER_ENTRY).unwrap_or(0);
        assert_eq!(
            buf[(inner.x + 3, upcoming)].fg,
            t.text,
            "what is still to come is not ordinary text"
        );
        // The artist beneath that upcoming title is drawn dimmer than it, so the
        // two lines of one entry read as title-then-subtitle and not two tracks.
        assert_eq!(
            buf[(inner.x + 3, upcoming + 1)].fg,
            t.faint,
            "the artist row is not dimmed beneath its title"
        );
    }

    #[test]
    fn the_queue_shows_the_artist_beneath_each_title() {
        // Goal: an upcoming track is told apart by more than its title, which a
        // narrow column truncates hard - so the artist is drawn on its own row
        // under it. Method: render a queue and read the artist rows out beside
        // the titles.
        let mut sc = queued(6, 0);
        let titles = queue_titles(&mut sc.app, WIDE_COLS, 30);
        let artists = queue_artists(&mut sc.app, WIDE_COLS, 30);
        assert_eq!(
            artists.len(),
            titles.len(),
            "every title has an artist beneath it: {titles:?} / {artists:?}"
        );
        assert!(
            artists.iter().all(|a| a == "Artist"),
            "the artist row is not the track's artist: {artists:?}"
        );
    }

    #[test]
    fn the_queue_names_every_credited_artist_on_the_row() {
        // Goal: a collaboration is named in full and in the order the service
        // credits it, not by its first artist alone. Method: queue a track
        // crediting two and read its artist row back off a real frame.
        let mut sc = queued(1, 0);
        sc.app.queue = vec![Track {
            id: 1,
            title: "Under Pressure".into(),
            artist: "Queen".into(),
            artists: vec!["Queen".into(), "David Bowie".into()],
            ..Track::default()
        }];
        let artists = queue_artists(&mut sc.app, WIDE_COLS, 30);
        assert_eq!(
            artists.first().map(String::as_str),
            Some("Queen, David Bowie"),
            "the row does not name every credited artist: {artists:?}"
        );
    }

    #[test]
    fn the_focused_list_wears_the_loud_cursor_and_the_other_the_quiet_one() {
        // Goal: two focusable lists put two cursors on screen at once, so each
        // has to say whether it is the one being driven - and the one that is
        // not must still show where its cursor is rather than looking switched
        // off. Method: read both backings out of a real frame, before and after
        // the focus key.
        let mut sc = queued(6, 2);
        let t = sc.app.theme();
        assert_eq!(one_backing(&mut sc.app, WIDE_COLS, 30, 0), t.selection_bg);
        assert_eq!(
            queue_backing(&mut sc.app, WIDE_COLS, 30, 2),
            t.selection_idle_bg,
            "the queue shows no cursor while the list is being driven"
        );
        sc.app
            .on_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(
            queue_backing(&mut sc.app, WIDE_COLS, 30, 2),
            t.selection_bg,
            "the queue took the keyboard and not the cursor"
        );
        assert_eq!(
            one_backing(&mut sc.app, WIDE_COLS, 30, 0),
            t.selection_idle_bg,
            "the browse list lost its cursor rather than quietening it"
        );
    }

    #[test]
    fn the_queue_marks_the_radios_entries_and_says_what_the_mark_means() {
        // Goal: what the radio added is a suggestion and what the listener
        // queued is not, and the column must not blur them. The mark is a glyph
        // in a column of its own, so provenance and position are two answers
        // rather than one blended one - and the legend appears where the mark
        // does. Method: hand the queue a join and read the rows.
        let mut sc = queued(6, 1);
        sc.app.set_radio_from_for_test(Some(4));
        let mut term = Terminal::new(TestBackend::new(WIDE_COLS, 30)).expect("backend");
        term.draw(|f| render(f, &mut sc.app)).expect("render");
        let rows = queue_rows(&mut sc.app, WIDE_COLS, 30);
        let chosen = rows.iter().find(|r| r.contains("Track 3")).expect("chosen");
        let added = rows.iter().find(|r| r.contains("Track 5")).expect("added");
        assert!(
            !chosen.contains('~'),
            "a chosen entry is marked: {chosen:?}"
        );
        assert!(
            added.contains('~'),
            "an added entry is not marked: {added:?}"
        );
        let out = text(&mut sc.app, WIDE_COLS, 30);
        assert!(
            out.contains("~ radio"),
            "the mark appears with nothing saying what it means: {out}"
        );
    }

    #[test]
    fn a_queue_with_nothing_the_radio_added_explains_no_mark() {
        // Goal: a legend for a mark that is not on screen is noise in a
        // thirty-four cell column. Method: render a queue nobody extended.
        let mut sc = queued(4, 0);
        let out = text(&mut sc.app, WIDE_COLS, 30);
        assert!(out.contains("Queue"), "{out}");
        assert!(!out.contains("~ radio"), "{out}");
    }

    #[test]
    fn a_queue_entry_is_clickable_where_it_was_drawn() {
        // Goal: the rect the click handler measures against is the rect the
        // entries were painted in - the defect that puts every click one row
        // off. Method: render, then ask what a click on the cell holding a
        // named title means.
        let mut sc = queued(6, 0);
        let rows = queue_rows(&mut sc.app, WIDE_COLS, 30);
        let which = rows
            .iter()
            .position(|r| r.contains("Track 3"))
            .expect("the entry is on screen");
        // `which` is a screen row; the entry is that many two-row strides down.
        let entry = which / QUEUE_ROWS_PER_ENTRY;
        let inner = sc.app.queue_inner;
        let y = inner.y + u16::try_from(which).expect("a row inside a u16 frame");
        assert_eq!(
            sc.app.click_at(inner.x + 2, y),
            Click::QueueRow(sc.app.queue_offset + entry),
            "the title row clicks through to its entry"
        );
        assert_eq!(
            sc.app.click_at(inner.x + 2, y + 1),
            Click::QueueRow(sc.app.queue_offset + entry),
            "and the artist row beneath it is the same entry"
        );
    }

    #[test]
    fn below_the_breakpoint_there_is_no_queue_region_at_all() {
        // Goal: the queue lives in a column and the column arrives at 120
        // columns, so under that there is nothing to focus and nothing to
        // click. Method: render a queue at both widths and read the rect the
        // renderer publishes.
        let mut sc = queued(6, 2);
        let _ = draw(&mut sc.app, WIDE_COLS, 30);
        assert!(
            sc.app.queue_inner.height > 0,
            "the column carries the queue"
        );
        let out = draw(&mut sc.app, WIDE_COLS - 1, 30).join("\n");
        assert_eq!(
            sc.app.queue_inner,
            Rect::default(),
            "a narrow frame left last frame's queue clickable"
        );
        assert!(
            !out.contains("Queue "),
            "there is no column, so there is no queue heading: {out}"
        );
    }

    #[test]
    fn an_overlay_takes_the_pointer_from_the_queue_too() {
        // Goal: an overlay owns the pointer while it is up, and the queue is a
        // second region behind one. Method: put the reference up and click
        // where a queue entry was.
        let mut sc = queued(6, 0);
        let _ = draw(&mut sc.app, WIDE_COLS, 30);
        let inner = sc.app.queue_inner;
        sc.app.set_mode_for_test(Mode::Help);
        let _ = draw(&mut sc.app, WIDE_COLS, 30);
        sc.app.on_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: inner.x + 2,
            row: inner.y + 2,
            modifiers: KeyModifiers::NONE,
        });
        sc.app.on_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: inner.x + 2,
            row: inner.y + 2,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(
            sc.app.queue_pos, 0,
            "a click through the overlay played a track"
        );
    }

    #[test]
    fn the_focus_key_is_in_the_reference_and_clicks_where_it_is_printed() {
        // Goal: every key on the bottom row is itself the control, and the
        // focus key is no exception - the mouse's path to the other region is
        // the same walk that paints it. Method: render wide enough for the hint
        // and click it where it was drawn.
        //
        // Wide enough is wider than it was: the readouts are back on this row,
        // and this hint is deliberately the first one the row gives up. `?` and
        // the heavy border are what make it findable at ordinary widths.
        //
        // 250, measured. This one sits past the end of `HINTS`, so every hint
        // added ahead of it raises the figure - the repeat and radio keys took
        // it from 210 to here.
        let mut sc = queued(6, 0);
        assert_eq!(painted(&mut sc.app, 250, 30, Hit::CycleFocus), "Ctrl-W");
        click_hit(&mut sc.app, Hit::CycleFocus);
        assert_eq!(sc.app.focus(), Focus::Queue);
    }

    #[test]
    fn which_box_has_the_keyboard_is_readable_with_no_colour_at_all() {
        // Goal: the two cursors differ by a backing, and a backing is the one
        // thing a monochrome terminal cannot show - so the focused box says so
        // in glyphs as well, by wearing the heavy box-drawing set. Method: read
        // the corners out of a plain text dump, before and after the key.
        let mut sc = queued(6, 2);
        let out = draw(&mut sc.app, WIDE_COLS, 30);
        let top = out.first().map_or(String::new(), Clone::clone);
        let boxes = out.get(1).map_or(String::new(), Clone::clone);
        assert!(top.is_empty() || !top.is_empty());
        assert!(
            boxes.starts_with('┏'),
            "the browse list has the keys and does not say so: {boxes:?}"
        );
        assert!(
            boxes.contains("┌ Queue"),
            "the queue has no keys and is drawn as though it had: {boxes:?}"
        );
        sc.app
            .on_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        let boxes = draw(&mut sc.app, WIDE_COLS, 30)
            .get(1)
            .map_or(String::new(), Clone::clone);
        assert!(
            boxes.starts_with('┌'),
            "the browse list kept the heavy border it had given up: {boxes:?}"
        );
        assert!(
            boxes.contains("┏ Queue"),
            "the queue took the keyboard and did not say so: {boxes:?}"
        );
    }

    #[test]
    fn one_region_is_drawn_exactly_as_it_always_was() {
        // Goal: below the breakpoint there is nothing to be focused away from,
        // so the list must not grow a focus ring that means nothing. Method:
        // render narrow and check the box is the plain one.
        let mut sc = queued(6, 2);
        let out = draw(&mut sc.app, WIDE_COLS - 1, 30);
        let boxes = out.get(1).map_or(String::new(), Clone::clone);
        assert!(boxes.starts_with('┌'), "{boxes:?}");
        assert!(!boxes.contains('┏'), "{boxes:?}");
    }

    #[test]
    fn the_total_time_is_the_track_length_not_what_mpv_has_demuxed_so_far() {
        // Goal: the segment protocol advertises no size until the whole track
        // has downloaded - `size` answers -1 while `total` is None - so mpv has
        // an unknown-length stream and estimates the duration from what it has
        // demuxed. That estimate grows as bytes arrive, so the total time was
        // counting up beside the position. The listing already carries the real
        // length, and the bus has been reporting it correctly all along.
        let mut sc = screen();
        sc.app.now_playing = Some(track(1, "Something"));
        sc.app.now_playing.as_mut().expect("just set").duration_secs = 245;
        sc.app.status.playing = true;
        sc.app.status.position = 61.0;
        // What mpv believes so far, a fraction of the truth.
        sc.app.status.duration = 70.0;

        let out = draw(&mut sc.app, 130, 12);
        let bar_row = out.get(block::bar(12)).map_or(String::new(), Clone::clone);
        assert!(
            bar_row.starts_with("\u{2502} 1:01") && bar_row.ends_with("4:05 \u{2502}"),
            "the track is 4:05 however little of it has arrived: {bar_row:?}"
        );
    }

    #[test]
    fn a_queue_longer_than_the_column_scrolls_and_stays_clickable() {
        // Goal: a queue may hold five hundred entries and the column shows about
        // fifteen, so the window has to move with the cursor - and the offset
        // that moves it is the same one a click is measured against. Method:
        // walk to the end of a long queue and click the row the cursor is on.
        let mut sc = queued(40, 0);
        // A frame first, because the region a key can be handed to is one the
        // renderer has published.
        let _ = draw(&mut sc.app, WIDE_COLS, 30);
        sc.app
            .on_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        sc.app
            .on_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE));
        let rows = queue_rows(&mut sc.app, WIDE_COLS, 30);
        assert!(
            rows.iter().any(|r| r.contains("Track 40")),
            "the last entry never came into view: {rows:?}"
        );
        assert!(
            !rows
                .iter()
                .any(|r| r.contains("Track 1 ") || r == "   Track 1"),
            "the window did not move: {rows:?}"
        );
        let which = rows
            .iter()
            .position(|r| r.contains("Track 40"))
            .expect("on screen");
        let inner = sc.app.queue_inner;
        let y = inner.y + u16::try_from(which).expect("a row inside a u16 frame");
        assert_eq!(sc.app.click_at(inner.x + 2, y), Click::QueueRow(39));
    }
}
