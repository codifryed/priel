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

//! priel — hi-res TUI client for TIDAL. Mouse-first + VIM-first
//! (herdr/ncspot-inspired). Unofficial; not affiliated with or endorsed by TIDAL.
//!
//!   --device <mpv-device>   e.g. pipewire/alsa_output.usb-SMSL...pro-output-0
//!   --exclusive             take that device for priel alone (never automatic)
//!   --shared                give it back, whatever the settings file remembers
//!   --spectrum              draw a spectrum in the now-playing box
//!   --no-spectrum           leave it off, whatever the settings file remembers
//!   --list-devices          print the output devices and exit
//!   --theme <theme>         colour palette (default: nord; `terminal` defers)
//!   -v, --verbose           log everything (same as `--log-level debug`)
//!   --log-level <level>     diagnostics detail (default: warn; `$PRIEL_LOG` too)
//!   --log-file <path>       default: `~/.local/state/priel/priel.log`
//!
//! The palette, the device, exclusivity, the spectrum and the log level are
//! remembered in `~/.config/priel/settings.conf`. A flag wins over the file for
//! that run, and the file wins over the default.

mod app;
mod art;
mod bus;
mod cache;
mod cli;
mod graphics;
mod logging;
#[cfg(target_os = "macos")]
mod nowplaying;
mod settings;
mod spectrum;
mod theme;
mod ui;
mod worker;

use std::io::{self, Read as _, Stdout, Write as _};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Parser;
use crossterm::{
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{Terminal, backend::CrosstermBackend};

use app::App;

type Tui = Terminal<CrosstermBackend<Stdout>>;

fn main() -> Result<()> {
    // clap handles --help and --version itself, exiting before we touch the
    // terminal - important, since setup() puts it in raw mode.
    let args = cli::Cli::parse();
    // Read before the logger is started, because it is where the log level can
    // come from. It therefore cannot log its own troubles, and hands them back
    // as notes to be emitted below instead. The path is resolved here and
    // nowhere else: `main` is the only place allowed to touch the user's home
    // directory, which is what keeps every test out of it.
    let settings_path = settings::default_path();
    let settings = settings::load(&settings_path);
    let level = args.log_level(settings.settings.log_level);
    // Started before the terminal is taken, so a problem opening the log lands
    // on a stderr the user can still see. It is never fatal: priel plays music
    // with or without a log.
    //
    // Done here rather than in `App::new` for the same reason as the migration
    // below - it writes to the user's home directory, and tests build an `App`.
    // The in-memory ring is created here whether or not a file can be opened,
    // so the `M` overlay works even when the log is off or unwritable.
    let recent = logging::Recent::default();
    if let Err(e) = logging::init(level, &args.log_path(), &recent) {
        eprintln!("priel: no diagnostic log: {e:#}");
    }
    log::info!("priel {} starting", env!("CARGO_PKG_VERSION"));
    for note in &settings.notes {
        log::log!(note.level, "{}", note.text);
    }
    // Installed here, before the terminal exists, so it sits underneath the
    // restoring hook that `setup` adds and covers the run that never gets that
    // far. The hook is global, so it also catches the worker, player and
    // downloader threads, whose panics otherwise leave no trace at all - and
    // release builds are `panic = "abort"`, so there is no second chance.
    let orig = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        logging::record_panic(&info.to_string());
        orig(info);
    }));
    // Answered before the terminal is taken. This exists for launchers, scripts
    // and bug reports, and the alternate screen would swallow every line of it.
    let outcome = if args.list_devices {
        print_devices();
        Ok(())
    } else if args.update {
        run_installer()
    } else {
        session(&args, recent, &settings.settings, &settings_path)
    };
    match &outcome {
        Ok(()) => log::info!("priel stopping"),
        Err(e) => log::error!("exiting: {e:?}"),
    }
    // The writer thread is detached and its sink is buffered, so the tail of the
    // log has to be asked for.
    log::logger().flush();
    outcome
}

/// The install script that `--update` re-runs.
///
/// The single source of truth for how priel is installed and updated: `--update`
/// does not reimplement the download and placement, it runs the same script a
/// first install runs, which fetches the newest release and replaces this
/// binary. Kept as a raw-file URL on the default branch so an old binary always
/// fetches the current installer.
const INSTALL_URL: &str = "https://raw.githubusercontent.com/codifryed/priel/main/install.sh";

/// Update priel by running the installer, and report how it went.
///
/// Runs `sh -c 'curl … | sh'` with the child's output inherited, so the install
/// is as visible as running it by hand - and the command is printed first, so
/// nothing about what is being executed is hidden. `curl` is required; if it is
/// absent the message says so rather than failing obscurely.
fn run_installer() -> Result<()> {
    let command = format!("curl -fsSL {INSTALL_URL} | sh");
    println!("Updating priel by running the installer:\n    {command}\n");
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(&command)
        .status()
        .context("could not run the installer (is `sh` on PATH?)")?;
    if !status.success() {
        anyhow::bail!(
            "the installer did not finish cleanly; nothing was changed if it failed early"
        );
    }
    Ok(())
}

/// The widest identifier column `--list-devices` will pad to.
///
/// One absurd device name should not push every description off the right of
/// the terminal.
const DEVICE_NAME_COLUMN_MAX: usize = 60;

/// The listing `--list-devices` prints, one line per device.
///
/// Pure, so the shape can be asserted without an audio device: the caller does
/// the printing. The identifier leads and is unadorned, because it is what gets
/// pasted after `--device`.
fn device_lines(devices: &[priel_player::AudioDevice]) -> Vec<String> {
    let width = devices
        .iter()
        .map(|d| d.name.chars().count())
        .max()
        .unwrap_or(0)
        .min(DEVICE_NAME_COLUMN_MAX);
    devices
        .iter()
        .map(|d| format!("{:width$}  {}", d.name, d.description))
        .collect()
}

/// Print the output devices and stop.
fn print_devices() {
    let devices = priel_player::audio_devices();
    if devices.is_empty() {
        // Not on stdout: a caller parsing the listing wants an empty listing,
        // not a sentence to filter out.
        eprintln!("priel: no output devices were reported");
        return;
    }
    for line in device_lines(&devices) {
        println!("{line}");
    }
}

/// Everything between the log being up and the log being flushed.
///
/// Split out so that no exit path can skip the record of why priel stopped: a
/// terminal that cannot be prepared used to return straight out of `main`,
/// leaving the one file that would have explained it empty.
fn session(
    args: &cli::Cli,
    recent: logging::Recent,
    remembered: &settings::Settings,
    settings_path: &str,
) -> Result<()> {
    // Both files used to live in the config directory. Move them once rather
    // than silently logging the user out to make a spec point.
    //
    // Done here rather than in `App::new` on purpose: this writes to the user's
    // home directory, and `App::new` is constructed by tests.
    priel_core::auth::migrate_from_config("token.json");
    priel_core::auth::migrate_from_config("credentials.json");
    // Put priel on the desktop's media controls, if there is a desktop. `None`
    // is the ordinary answer on a media-server box and costs no thread at all,
    // and the reason is in the diagnostic log either way. Opened here rather
    // than in `App::new` for the same reason as the migration above: it talks
    // to the machine, and tests build an `App`.
    let bus = bus::conn::start(bus::mpris::WELL_KNOWN_NAME);
    let mut terminal = setup().context("preparing the terminal")?;
    let level = args.log_level(remembered.log_level);
    let theme = args.theme(remembered.theme);
    let player = priel_player::PlayerConfig {
        mpv_log_level: cli::Cli::mpv_log_level(level),
        audio_device: args.device(remembered.device.clone()),
        exclusive: args.exclusive(remembered.exclusive),
    };
    // Written once, here, after the loop has ended: a `write(2)` has no business
    // on the render thread, and `App` deliberately owns no path at all so that
    // nothing a test constructs can reach a home directory. Only what a picker
    // chose this session is in there - a flag is for one run, and quietly making
    // one permanent is the surprise this whole design avoids.
    let mut not_saved = None;
    let res = App::new(
        player,
        priel_core::Client::default_token_path(),
        recent,
        theme,
        bus,
        args.cache_size(remembered.cache_size),
    )
    .and_then(|mut app| {
        // One unauthenticated read of the forge's latest version, before the
        // loop. Off by a flag, the environment or the file; the reply, if any,
        // lands on the notice line a few frames in.
        if args.update_check(remembered.update_check) {
            app.check_for_updates();
        }
        // Which picture protocol this terminal speaks, settled once. `None` is
        // every terminal that takes none, and is the half-block path that has
        // always been there - so being wrong here costs a photograph and
        // nothing else.
        // Asked only where pictures are wanted at all: the probe writes an
        // escape and waits on a reply, and doing that on the way to a mosaic
        // nobody asked to replace would be a quarter of a second of nothing.
        app.cover_protocol = args
            .cover_graphics(remembered.cover_graphics)
            .then(|| graphics::detect_with(&graphics::Env::from_process(), &ask_terminal()))
            .flatten();
        app.spectrum_on = args.spectrum(remembered.spectrum);
        if let Some(protocol) = app.cover_protocol {
            log::info!("cover pictures: {protocol:?}");
        }
        // Here and not in `App::new` for the bus's reason: it registers with
        // the system, and tests build an `App`.
        #[cfg(target_os = "macos")]
        {
            app.media_center = Some(nowplaying::NowPlaying::start());
        }
        let mut pictures = io::stdout();
        let outcome = run(&mut terminal, &mut app, &mut TerminalEvents, &mut pictures);
        // Whatever is on screen goes with us. A protocol that holds pictures
        // outside the cell grid keeps drawing one after priel has gone, and
        // leaving a cover over the shell that comes back is rude.
        if let Some(payload) = app.cover_payload() {
            let _ = pictures.write_all(&graphics::clear(payload));
            let _ = pictures.flush();
        }
        if let Err(e) = settings::save(settings_path, app.chosen()) {
            not_saved = Some(e);
        }
        outcome
    });
    restore(&mut terminal)?;
    // Reported rather than returned: the terminal is back, and printing the
    // error beats anyhow's own rendering of it after an interactive session.
    if let Err(e) = res {
        log::error!("the session ended in an error: {e:?}");
        eprintln!("priel error: {e:?}");
    }
    // Said in both places for the reason the style guide gives: the log line is
    // for whoever reads the file afterwards, and the printed one is for the user
    // who would otherwise find their choice gone on the next start.
    if let Some(e) = not_saved {
        log::warn!("the settings were not saved: {e:#}");
        eprintln!("priel: your choices were not saved to {settings_path}: {e:#}");
    }
    Ok(())
}

fn setup() -> Result<Tui> {
    enable_raw_mode()?;
    let mut out = io::stdout();
    // Bracketed paste turns a pasted URL into one event rather than a couple of
    // hundred key presses, which is the difference between the sign-in screen
    // feeling instant and feeling broken.
    execute!(
        out,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;

    // Restore the terminal even if we panic mid-render.
    let orig = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            LeaveAlternateScreen,
            DisableMouseCapture,
            DisableBracketedPaste
        );
        orig(info);
    }));

    Ok(Terminal::new(CrosstermBackend::new(out))?)
}

fn restore(terminal: &mut Tui) -> Result<()> {
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture,
        DisableBracketedPaste
    )?;
    terminal.show_cursor()?;
    Ok(())
}

/// Where input comes from.
///
/// Abstracted so the loop can be driven without a terminal: `event::poll` reads
/// the process's real stdin, which a test has no way to feed.
trait EventSource {
    /// Wait up to `timeout` for the next event, or `None` if none arrived.
    fn next(&mut self, timeout: Duration) -> Result<Option<Event>>;
}

/// The real one: crossterm on stdin.
struct TerminalEvents;

impl EventSource for TerminalEvents {
    fn next(&mut self, timeout: Duration) -> Result<Option<Event>> {
        if event::poll(timeout)? {
            Ok(Some(event::read()?))
        } else {
            Ok(None)
        }
    }
}

/// How long the loop waits for input before looking at everything else.
const TICK: Duration = Duration::from_millis(100);

/// The same while a spectrum is moving, which a tick is too slow to draw.
const FRAME: Duration = Duration::from_millis(33);

fn run<B: ratatui::backend::Backend, E: EventSource>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    events: &mut E,
    pictures: &mut dyn io::Write,
) -> Result<()> {
    app.start();
    // Draw only when something actually changed. priel runs for hours, and an
    // unconditional redraw every tick spends CPU re-rendering an identical
    // screen while paused or idle. `App` owns the decision; see `take_dirty`.
    let mut needs_draw = true;
    let mut ticked = Instant::now();
    loop {
        if needs_draw {
            terminal.draw(|f| ui::render(f, app))?;
            // After the draw and its flush, never inside it: the picture
            // protocols write escape sequences straight to the terminal, and
            // ratatui owns the frame until then. `place_cover` writes nothing on
            // the frames - almost all of them - where the cover has not moved.
            place_cover(app, pictures)?;
        }

        let animating = app.spectrum_moving();
        let event = events.next(if animating { FRAME } else { TICK })?;
        // A frame of the spectrum is not a tick. `refresh` counts its calls - the
        // spinner turns once for each - so the extra ones may not reach it.
        let frame_only = animating && event.is_none() && ticked.elapsed() < TICK;
        match event {
            Some(Event::Key(k)) => app.on_key(k),
            Some(Event::Mouse(m)) => app.on_mouse(m),
            Some(Event::Paste(text)) => app.on_paste(&text),
            Some(Event::Resize(_, _)) => app.mark_dirty(),
            Some(_) | None => {}
        }
        app.drain_worker();
        if !frame_only {
            app.refresh();
            ticked = Instant::now();
        }
        app.animate_spectrum();
        needs_draw = app.take_dirty();
        if app.should_quit {
            break;
        }
    }
    Ok(())
}

/// Ask the terminal what pictures it can take, and read the answer.
///
/// Runs after raw mode is on and before the interface starts, which is the only
/// window where stdin carries the terminal's replies rather than the listener's
/// keys. The reply is read on a thread so a terminal that answers nothing cannot
/// hold the start: every real one answers the device-attributes half at once,
/// and that arriving is what ends the read - see [`graphics::query`].
///
/// Empty on any failure, which [`graphics::detect_with`] reads as "no pictures",
/// and that is the half-block path priel has always had.
fn ask_terminal() -> Vec<u8> {
    /// Long enough for a terminal on the other end of an ssh link, short enough
    /// that a terminal which will never answer does not make the start feel
    /// broken. Only ever waited out in full by something that answers nothing.
    const PATIENCE: Duration = Duration::from_millis(250);

    let mut out = io::stdout();
    if out.write_all(&graphics::query::request()).is_err() || out.flush().is_err() {
        return Vec::new();
    }
    let (tx, rx) = std::sync::mpsc::channel();
    // Detached on purpose: a terminal that never answers leaves this parked on a
    // read, and joining it would be the very hang this timeout exists to avoid.
    // It reads one byte at a time and stops the moment the answer is complete,
    // so on every terminal that answers at all it is gone before the first frame.
    std::thread::spawn(move || {
        let mut stdin = io::stdin();
        let mut reply = Vec::new();
        let mut byte = [0u8; 1];
        while let Ok(1) = stdin.read(&mut byte) {
            reply.push(byte[0]);
            if graphics::query::is_complete(&reply) {
                break;
            }
        }
        let _ = tx.send(reply);
    });
    rx.recv_timeout(PATIENCE).unwrap_or_default()
}

/// Put the cover picture where the frame just said it goes, or take it off.
///
/// Writes nothing at all unless the placement actually changed - see
/// [`App::cover_paint`], whose common answer by a very long way is `Nothing`.
/// That is what keeps a photograph on screen for the length of a track without
/// costing a byte a frame.
fn place_cover(app: &mut App, out: &mut dyn io::Write) -> Result<()> {
    use crate::app::CoverPaint;
    let paint = app.cover_paint();
    if paint == CoverPaint::Nothing {
        return Ok(());
    }
    let mut bytes = Vec::new();
    // What would take the picture already on screen off. Held from when it was
    // placed rather than looked up now: a track with art followed by one with
    // none leaves nothing to look it up *from*, and the old cover stayed on
    // screen over the track that had none.
    if matches!(paint, CoverPaint::Clear | CoverPaint::Replace { .. }) {
        bytes.extend_from_slice(app.cover_undo());
    }
    let placed = match paint {
        CoverPaint::Nothing | CoverPaint::Clear => None,
        CoverPaint::Replace { rect } | CoverPaint::Show { rect, .. } => {
            let Some(payload) = app.cover_payload().cloned() else {
                // Nothing to put up. Whatever was there has been taken off
                // above, so the screen is right and the record has to say so.
                out.write_all(&bytes)?;
                out.flush()?;
                app.cover_placed(None);
                return Ok(());
            };
            let transmitted = matches!(
                paint,
                CoverPaint::Show {
                    transmitted: true,
                    ..
                }
            );
            bytes.extend_from_slice(&graphics::place(
                &payload,
                rect.x,
                rect.y,
                rect.width,
                rect.height,
                transmitted,
            ));
            Some((rect, graphics::clear(&payload)))
        }
    };
    out.write_all(&bytes)?;
    out.flush()?;
    app.cover_placed(placed);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{EventSource, run};
    use crate::app::App;
    use crate::cli::{Cli, DISCLAIMER};
    use clap::{CommandFactory, Parser};
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::time::Duration;

    /// Replays a fixed script. A `None` entry is a tick where the poll simply
    /// timed out, which is the common case in a real session.
    struct Scripted(std::vec::IntoIter<Option<Event>>);

    impl EventSource for Scripted {
        fn next(&mut self, _timeout: Duration) -> anyhow::Result<Option<Event>> {
            Ok(self.0.next().flatten())
        }
    }

    fn press(c: char) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
    }

    /// Records how long the loop was willing to wait each time it asked.
    struct Timed(Scripted, Vec<Duration>);

    impl EventSource for Timed {
        fn next(&mut self, timeout: Duration) -> anyhow::Result<Option<Event>> {
            self.1.push(timeout);
            self.0.next(timeout)
        }
    }

    /// Two dozen quiet turns of the loop, and how long each was willing to wait.
    fn quiet_turns(app: &mut App) -> Vec<Duration> {
        let mut script = vec![None; 24];
        script.push(Some(press('q')));
        let mut events = Timed(Scripted(script.into_iter()), Vec::new());
        let mut term = Terminal::new(TestBackend::new(100, 40)).expect("backend");
        run(&mut term, app, &mut events, &mut std::io::sink()).expect("loop");
        events.1
    }

    fn playing_something() -> priel_core::Track {
        priel_core::Track {
            id: 7,
            title: "T".into(),
            ..priel_core::Track::default()
        }
    }

    #[test]
    fn the_loop_quickens_only_while_there_are_bars_in_motion() {
        // Goal: priel runs for hours, and thirty wakeups a second is a cost only
        // a moving display may ask for. Method: the same quiet script with the
        // spectrum off, with it on and nothing in it, and with bars standing.
        let (mut off, _to, _from) = App::rigged();
        off.now_playing = Some(playing_something());
        assert!(quiet_turns(&mut off).iter().all(|&t| t == super::TICK));

        let (mut still, _to, _from) = App::rigged();
        still.now_playing = Some(playing_something());
        still.spectrum_on = true;
        assert!(quiet_turns(&mut still).iter().all(|&t| t == super::TICK));

        let (mut moving, _to, _from) = App::rigged();
        moving.now_playing = Some(playing_something());
        moving.spectrum_on = true;
        moving.bars = standing_bars();
        let waits = quiet_turns(&mut moving);
        assert_eq!(waits[1], super::FRAME, "the first frame publishes the rect");
    }

    fn standing_bars() -> crate::spectrum::Bars {
        let mut bars = crate::spectrum::Bars::default();
        let loud = priel_player::Bands {
            pts_secs: 0.0,
            levels_db: [-10.0; priel_player::BAND_COUNT],
        };
        bars.step(Some(&loud), Duration::from_secs(1));
        bars
    }

    #[test]
    fn a_frame_of_the_spectrum_does_not_turn_the_spinner() {
        // Goal: what counts ticks would run at three times its speed. Method:
        // two dozen turns as fast as the script gives them, while the bars fall,
        // which is well inside one tick of the clock.
        let (mut app, _to, _from) = App::rigged();
        app.now_playing = Some(playing_something());
        app.spectrum_on = true;
        app.bars = standing_bars();
        let before = app.frame;
        let started = std::time::Instant::now();
        quiet_turns(&mut app);
        let ticks = started.elapsed().as_millis() / super::TICK.as_millis();
        // The first turn, the one the key press made, and any the clock earned.
        assert!(app.frame - before <= 2 + usize::try_from(ticks).expect("few"));
    }

    /// Drive the real loop over a script that ends in `q`, and hand back the app
    /// so the test can assert on what the events did to it.
    /// Drive the loop over a script, handing back what was written to the
    /// terminal for the cover picture. Tall enough for the cover box, which is
    /// gated on the terminal's height.
    fn drive_pictures(app: &mut App, script: Vec<Option<Event>>) -> Vec<u8> {
        let mut term = Terminal::new(TestBackend::new(100, 40)).expect("backend");
        let mut events = Scripted(script.into_iter());
        let mut pictures = Vec::new();
        run(&mut term, app, &mut events, &mut pictures).expect("loop");
        pictures
    }

    #[test]
    fn a_cover_that_is_ready_is_actually_written_to_the_terminal() {
        // Goal: the end of the plumbing. Every piece of this is tested on its
        // own - the escape, the decision, the rect the renderer publishes - and
        // none of that says the bytes reach the terminal. This drives the real
        // loop and reads what came out of it.
        let (mut app, _to, _from) = App::rigged();
        app.cover_protocol = Some(crate::graphics::Protocol::Kitty);
        app.now_playing = Some(priel_core::Track {
            id: 7,
            title: "T".into(),
            cover: "abc".into(),
            ..priel_core::Track::default()
        });
        app.cover_payload = Some((
            7,
            crate::graphics::Payload::Kitty {
                id: 1,
                transmit: b"\x1b_Ga=t;PIC\x1b\\".to_vec(),
            },
        ));
        let out = drive_pictures(&mut app, vec![None, Some(press('q'))]);
        assert!(
            !out.is_empty(),
            "the cover never reached the terminal; rect was {:?}",
            app.cover_rect
        );
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("a=p,i=1"), "and it was placed: {text:?}");
    }

    #[test]
    fn the_picture_switch_only_ever_turns_pictures_off() {
        // Goal: neither the flag nor the file can force a picture onto a
        // terminal that cannot take one - what the terminal answers decides
        // that, and this only ever says "not even if it can". Worth having
        // because a terminal can be wrong about itself, and because a picture
        // that half-arrives is worse than a mosaic that arrives whole.
        assert!(Cli::resolve_cover_graphics(false, None), "on by default");
        assert!(
            !Cli::resolve_cover_graphics(true, None),
            "the flag turns it off for the run"
        );
        assert!(
            !Cli::resolve_cover_graphics(false, Some(false)),
            "and the file turns it off for good"
        );
        assert!(
            !Cli::resolve_cover_graphics(true, Some(true)),
            "a file that says yes cannot overrule the flag that says not now"
        );
    }

    #[test]
    fn a_track_with_no_art_takes_the_last_ones_picture_off() {
        // Goal: the bug this shape fixes. The erasure used to be looked up from
        // the track playing *now*, and a track with art followed by one with
        // none leaves nothing to look it up from - so the request to take the
        // picture off was made, found nothing to make it with, and gave up. The
        // previous cover then sat over a track that had none, for as long as
        // that track played.
        let (mut app, _to, _from) = App::rigged();
        app.cover_protocol = Some(crate::graphics::Protocol::Kitty);
        app.now_playing = Some(priel_core::Track {
            id: 7,
            title: "With art".into(),
            cover: "abc".into(),
            ..priel_core::Track::default()
        });
        app.cover_payload = Some((
            7,
            crate::graphics::Payload::Kitty {
                id: 1,
                transmit: b"PIC".to_vec(),
            },
        ));
        let up = drive_pictures(&mut app, vec![None, Some(press('q'))]);
        assert!(!up.is_empty(), "the picture went up");

        // The next track has none at all, so nothing can be derived from it.
        app.now_playing = Some(priel_core::Track {
            id: 8,
            title: "No art".into(),
            ..priel_core::Track::default()
        });
        let down = drive_pictures(&mut app, vec![None, Some(press('q'))]);
        let text = String::from_utf8_lossy(&down);
        assert!(
            text.contains("a=d"),
            "and the erasure was still written: {text:?}"
        );
    }

    #[test]
    fn an_overlay_takes_the_picture_down_and_closing_it_puts_it_back() {
        // Goal: the same rule at the end of the plumbing. The terminal draws the
        // picture, so the terminal has to be told to take it off.
        let (mut app, _to, _from) = App::rigged();
        app.cover_protocol = Some(crate::graphics::Protocol::Kitty);
        app.now_playing = Some(priel_core::Track {
            id: 7,
            title: "With art".into(),
            cover: "abc".into(),
            ..priel_core::Track::default()
        });
        app.cover_payload = Some((
            7,
            crate::graphics::Payload::Kitty {
                id: 1,
                transmit: b"PIC".to_vec(),
            },
        ));
        let out = drive_pictures(
            &mut app,
            vec![
                None,
                Some(press('?')),
                None,
                Some(press('?')),
                None,
                Some(press('q')),
            ],
        );
        let text = String::from_utf8_lossy(&out);
        let steps: Vec<&str> = text
            .match_indices("a=")
            .filter_map(|(i, _)| text.get(i..i + 3))
            .filter(|step| ["a=p", "a=d"].contains(step))
            .collect();
        assert_eq!(steps, ["a=p", "a=d", "a=p"], "{text:?}");
    }

    #[test]
    fn a_settled_screen_writes_no_picture_bytes_at_all() {
        // Goal: the whole reason the decision exists. A run where nothing about
        // the cover changed must cost nothing - not a smaller escape, none.
        let (mut app, _to, _from) = App::rigged();
        app.cover_protocol = Some(crate::graphics::Protocol::Kitty);
        let out = drive_pictures(&mut app, vec![None, None, None, Some(press('q'))]);
        assert!(out.is_empty(), "wrote {} bytes for nothing", out.len());
    }

    fn drive(script: Vec<Option<Event>>) -> App {
        let (mut app, _to, _from) = App::rigged();
        let mut term = Terminal::new(TestBackend::new(80, 12)).expect("backend");
        let mut events = Scripted(script.into_iter());
        run(&mut term, &mut app, &mut events, &mut Vec::new()).expect("loop");
        app
    }

    fn parse(args: &[&str]) -> Cli {
        let mut with_name = vec!["priel"];
        with_name.extend_from_slice(args);
        Cli::try_parse_from(with_name).expect("should parse")
    }

    #[test]
    fn no_arguments_means_default_sink_and_a_quiet_log() {
        // Goal: priel must be runnable with no flags at all, and the log it
        // keeps by default must be small enough that nobody has to think about
        // it - warnings and errors only.
        let cli = parse(&[]);
        assert!(
            cli.device.is_none(),
            "no --device means the system default sink"
        );
        assert_eq!(cli.log_level(None), log::LevelFilter::Warn);
        assert!(cli.log_path().ends_with("/priel/priel.log"));
    }

    #[test]
    fn verbose_turns_the_log_up_to_debug() {
        // Goal: -v / --verbose is the quick way to a diagnostic log, the same as
        // --log-level debug. `-V` is --version, so verbose is the lowercase -v.
        // An explicit --log-level is more specific and wins, so the two can be
        // given together without surprise.
        assert_eq!(parse(&["-v"]).log_level(None), log::LevelFilter::Debug);
        assert_eq!(
            parse(&["--verbose"]).log_level(None),
            log::LevelFilter::Debug
        );
        assert_eq!(
            parse(&["--verbose", "--log-level", "trace"]).log_level(None),
            log::LevelFilter::Trace,
            "an explicit level wins over --verbose",
        );
    }

    #[test]
    fn the_device_flag_is_read() {
        // Goal: --device is how a user reaches their DAC.
        let cli = parse(&["--device", "pipewire/dac"]);
        assert_eq!(cli.device.as_deref(), Some("pipewire/dac"));
    }

    #[test]
    fn exclusive_access_is_asked_for_separately_from_the_device() {
        // Goal: the two are deliberately orthogonal - choosing a hardware
        // device does not imply taking it from everything else on the machine,
        // and a device can be opened either way. Spelling exclusivity as a
        // variant of --device would weld them together.
        assert!(
            !parse(&[]).exclusive,
            "priel never takes a device on its own"
        );
        assert!(
            !parse(&["--device", "alsa/hw:CARD=AUDIO,DEV=0"]).exclusive,
            "a hardware device on its own is still shared"
        );
        let cli = parse(&["--device", "alsa/hw:CARD=AUDIO,DEV=0", "--exclusive"]);
        assert!(cli.exclusive);
        assert_eq!(cli.device.as_deref(), Some("alsa/hw:CARD=AUDIO,DEV=0"));
        assert!(
            parse(&["--exclusive"]).exclusive,
            "and it is answerable on its own, for whatever device is default"
        );
    }

    #[test]
    fn the_device_listing_flag_is_read_and_is_off_by_default() {
        // Goal: --list-devices is the answer to "what strings does --device
        // accept", and it must not fire on a normal start.
        assert!(!parse(&[]).list_devices);
        assert!(parse(&["--list-devices"]).list_devices);
    }

    #[test]
    fn a_listed_device_shows_its_identifier_first_and_lines_the_rest_up() {
        // Goal: the identifier is what gets pasted after --device, so it leads
        // and is printed unadorned. The descriptions line up behind it because
        // this listing is read in bug reports.
        let devices = vec![
            priel_player::AudioDevice {
                name: "auto".into(),
                description: "Autoselect device".into(),
            },
            priel_player::AudioDevice {
                name: "pipewire/some.dac".into(),
                description: "A DAC".into(),
            },
        ];
        let lines = super::device_lines(&devices);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("auto "), "{:?}", lines[0]);
        assert!(lines[0].ends_with("Autoselect device"), "{:?}", lines[0]);
        assert!(
            lines[1].starts_with("pipewire/some.dac  A DAC"),
            "the widest identifier sets the column: {:?}",
            lines[1]
        );
        let column = |l: &str| l.find("A ").or_else(|| l.find("Autoselect"));
        assert_eq!(
            column(&lines[0]),
            column(&lines[1]),
            "the descriptions should share a column"
        );
    }

    #[test]
    fn listing_devices_with_none_to_list_prints_nothing() {
        // Goal: a script reading this gets an empty listing rather than a line
        // of prose it would have to filter out. The note about it goes to
        // stderr, where the caller printing it decides.
        assert_eq!(super::device_lines(&[]), Vec::<String>::new());
    }

    #[test]
    fn the_log_flags_are_read() {
        // Goal: raising the level and redirecting the file are the two things
        // asked of a user who is reporting a bug.
        let cli = parse(&["--log-level", "debug", "--log-file", "/tmp/p.log"]);
        assert_eq!(cli.log_level(None), log::LevelFilter::Debug);
        assert_eq!(cli.log_path(), "/tmp/p.log");
    }

    #[test]
    fn the_environment_sets_the_level_only_when_the_flag_does_not() {
        // Goal: $PRIEL_LOG is how a user raises the level when priel is started
        // from a launcher rather than a shell. A typo there falls back to the
        // default instead of refusing to start: it gets set once and forgotten,
        // and it must not be able to cost someone their music player.
        use crate::cli::LogLevel;
        use log::LevelFilter;
        assert_eq!(
            Cli::resolve_level(None, Some("debug"), None),
            LevelFilter::Debug
        );
        assert_eq!(
            Cli::resolve_level(None, Some("DEBUG"), None),
            LevelFilter::Debug
        );
        assert_eq!(
            Cli::resolve_level(Some(LogLevel::Error), Some("trace"), None),
            LevelFilter::Error,
            "the flag wins"
        );
        assert_eq!(
            Cli::resolve_level(None, Some("verbose"), None),
            LevelFilter::Warn
        );
        assert_eq!(Cli::resolve_level(None, None, None), LevelFilter::Warn);
    }

    #[test]
    fn the_update_check_is_on_by_default_and_only_ever_turned_off() {
        // Goal: the check runs unless something says not to, and the only things
        // that say so - the flag, the environment, the file - can each turn it
        // off but none can be required to turn it back on. A per-run switch is
        // for saying "not this time", not for overriding a machine that opted
        // out for good.
        assert!(
            Cli::resolve_update_check(false, false, None),
            "on by default"
        );
        assert!(
            !Cli::resolve_update_check(true, false, None),
            "--no-update-check turns it off"
        );
        assert!(
            !Cli::resolve_update_check(false, true, None),
            "$PRIEL_NO_UPDATE_CHECK turns it off"
        );
        assert!(
            !Cli::resolve_update_check(false, false, Some(false)),
            "the file can turn it off"
        );
        assert!(
            Cli::resolve_update_check(false, false, Some(true)),
            "and on"
        );
        assert!(
            !Cli::resolve_update_check(true, false, Some(true)),
            "a per-run switch off beats a file that had it on"
        );
    }

    #[test]
    fn the_update_flags_parse() {
        assert!(!parse(&[]).update, "no --update by default");
        assert!(parse(&["--update"]).update);
        assert!(!parse(&[]).no_update_check);
        assert!(parse(&["--no-update-check"]).no_update_check);
    }

    #[test]
    fn a_flag_wins_over_the_file_and_the_file_wins_over_the_default() {
        // Goal: the whole precedence rule, in one table. A flag is for one run,
        // the file is what this machine is normally set to, and the default is
        // what priel does when neither has an opinion. Getting the middle rung
        // wrong in either direction is how a settings file either does nothing
        // or takes a machine over.
        use crate::cli::{LogLevel, ThemeName};
        let file = crate::settings::Settings {
            theme: Some(ThemeName::Dracula),
            device: Some("pipewire/from-the-file".into()),
            exclusive: Some(true),
            spectrum: Some(true),
            log_level: Some(LogLevel::Info),
            update_check: None,
            cover_graphics: None,
            cache_size: None,
        };
        let bare = parse(&[]);
        assert_eq!(bare.theme(file.theme), ThemeName::Dracula);
        assert_eq!(
            bare.device(file.device.clone()).as_deref(),
            Some("pipewire/from-the-file")
        );
        assert!(bare.exclusive(file.exclusive));
        assert!(bare.spectrum(file.spectrum));
        assert_eq!(bare.log_level(file.log_level), log::LevelFilter::Info);

        let flagged = parse(&[
            "--theme",
            "nord",
            "--device",
            "pipewire/flag",
            "--log-level",
            "off",
        ]);
        assert_eq!(flagged.theme(file.theme), ThemeName::Nord);
        assert_eq!(
            flagged.device(file.device.clone()).as_deref(),
            Some("pipewire/flag")
        );
        assert_eq!(flagged.log_level(file.log_level), log::LevelFilter::Off);

        assert_eq!(bare.theme(None), ThemeName::Nord, "then the default");
        assert_eq!(bare.device(None), None, "which is the default sink");
        assert!(!bare.exclusive(None), "and shared output");
        assert!(!bare.spectrum(None), "and no spectrum");
        assert_eq!(bare.log_level(None), log::LevelFilter::Warn);
    }

    #[test]
    fn a_remembered_setting_can_always_be_answered_from_the_command_line() {
        // Goal: a file you cannot get out from under is a file that can break a
        // start. --theme, --device and --log-level all take a value either way,
        // but a bare --exclusive cannot say *false* - so --shared exists, and
        // the two override each other in the order they are given.
        assert!(
            !parse(&["--shared"]).exclusive(Some(true)),
            "the flag has to beat a remembered exclusive = true"
        );
        assert!(
            parse(&["--exclusive"]).exclusive(Some(false)),
            "and the other way round"
        );
        assert!(
            !parse(&["--exclusive", "--shared"]).exclusive(None),
            "the last one on the line wins"
        );
        assert!(
            parse(&["--shared", "--exclusive"]).exclusive(None),
            "in both orders"
        );
        // The spectrum is remembered too, so it is answerable the same way.
        assert!(!parse(&["--no-spectrum"]).spectrum(Some(true)));
        assert!(parse(&["--spectrum"]).spectrum(Some(false)));
        assert!(!parse(&["--spectrum", "--no-spectrum"]).spectrum(None));
        assert!(parse(&["--no-spectrum", "--spectrum"]).spectrum(None));
    }

    #[test]
    fn the_environment_still_outranks_the_file_but_not_the_flag() {
        // Goal: $PRIEL_LOG is per-invocation, like a flag - it is how a level is
        // raised for one run started from a desktop entry. The file is what the
        // machine is normally set to, so it sits underneath.
        use crate::cli::LogLevel;
        use log::LevelFilter;
        assert_eq!(
            Cli::resolve_level(None, Some("trace"), Some(LogLevel::Error)),
            LevelFilter::Trace
        );
        assert_eq!(
            Cli::resolve_level(None, None, Some(LogLevel::Error)),
            LevelFilter::Error
        );
        assert_eq!(
            Cli::resolve_level(Some(LogLevel::Off), Some("trace"), Some(LogLevel::Error)),
            LevelFilter::Off,
            "the flag still wins over both"
        );
        assert_eq!(
            Cli::resolve_level(None, Some("verbose"), Some(LogLevel::Error)),
            LevelFilter::Error,
            "an unusable environment value falls through to the file"
        );
    }

    #[test]
    fn mpv_is_asked_for_the_detail_priel_was_asked_for() {
        // Goal: one --log-level controls both halves of the log. Asking mpv for
        // more than priel will record is wasted work; asking for less loses the
        // half that explains a playback failure.
        let mpv = |args: &[&str]| Cli::mpv_log_level(parse(args).log_level(None));
        assert_eq!(mpv(&[]).as_deref(), Some("warn"));
        assert_eq!(mpv(&["--log-level", "info"]).as_deref(), Some("info"));
        assert_eq!(
            mpv(&["--log-level", "debug"]).as_deref(),
            Some("v"),
            "mpv's own `debug` is far noisier than priel's"
        );
        assert!(
            mpv(&["--log-level", "off"]).is_none(),
            "off means mpv is not asked at all"
        );
    }

    #[test]
    fn the_token_file_flag_is_gone() {
        // Goal: the session lives at one XDG path and nowhere else. Pointing
        // priel at another application's file would rewrite it on every token
        // refresh, so there is deliberately no way to ask for that.
        let err = Cli::try_parse_from(["priel", "--token-file", "/t.json"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
    }

    #[test]
    fn help_and_version_stop_before_the_terminal_is_touched() {
        // Goal: clap exits on these itself. If it returned normally instead, the
        // help text would be printed and then hidden by the alternate screen.
        for flag in ["-h", "--help", "-V", "--version"] {
            let err = Cli::try_parse_from(["priel", flag]).unwrap_err();
            assert!(
                matches!(
                    err.kind(),
                    clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
                ),
                "{flag} should be a display-and-exit, got {:?}",
                err.kind()
            );
        }
    }

    #[test]
    fn an_unknown_flag_is_an_error_rather_than_being_ignored() {
        // Goal: the hand-rolled parser silently swallowed typos, so `--devise`
        // started with the default sink and no explanation.
        let err = Cli::try_parse_from(["priel", "--devise", "x"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
    }

    #[test]
    fn a_flag_without_its_value_is_an_error() {
        // Goal: `--device` with nothing after it is a mistake worth reporting.
        let err = Cli::try_parse_from(["priel", "--device"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::InvalidValue);
    }

    #[test]
    fn the_command_definition_stays_valid() {
        // Goal: clap's own consistency check. It also guards the man page and
        // completions, which are generated from this same definition.
        Cli::command().debug_assert();
    }

    #[test]
    fn the_help_text_carries_the_unofficial_disclaimer() {
        // Goal: the disclaimer is a distribution requirement, not decoration, so
        // it must survive edits and reach both --help and the man page.
        let help = Cli::command().render_help().to_string();
        assert!(help.contains("not affiliated"), "{help}");
        assert!(help.contains("--device"), "{help}");
        assert!(help.contains("--log-level"), "{help}");
        assert!(DISCLAIMER.contains("not affiliated"));
    }

    #[test]
    fn the_long_help_says_where_the_settings_are_kept() {
        // Goal: the man page is generated from this definition and nothing
        // else, so "where does priel keep this" has to be answerable from the
        // command definition itself. It also has to keep the two directories
        // apart: settings are a preference, the session is runtime state.
        let long = Cli::command().render_long_help().to_string();
        assert!(long.contains("settings.conf"), "{long}");
        assert!(long.contains("XDG_CONFIG_HOME"), "{long}");
        assert!(
            long.contains("XDG_STATE_HOME"),
            "and says what does not live there: {long}"
        );
    }

    #[test]
    fn the_loop_runs_until_quit_and_applies_the_events_it_sees() {
        // Goal: the whole loop end to end - events reach the app, the app is
        // refreshed, and `should_quit` is what ends it. A loop that ignored
        // should_quit would hang the process on `q`.
        let app = drive(vec![Some(press('2')), Some(press('q'))]);
        assert!(app.should_quit);
        assert_eq!(app.view, crate::app::View::Playlists, "the key was applied");
    }

    #[test]
    fn a_quiet_loop_still_ends_on_quit() {
        // Goal: `None` from the event source is the common case (the poll timed
        // out), and an ignored event kind must be equally harmless. Neither may
        // be mistaken for input.
        let app = drive(vec![None, Some(Event::FocusGained), None, Some(press('q'))]);
        assert!(app.should_quit);
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn a_resize_is_handled_without_ending_the_loop() {
        // Goal: a resize only forces a redraw; treating it as input would move
        // the selection or worse.
        let app = drive(vec![Some(Event::Resize(40, 10)), Some(press('q'))]);
        assert!(app.should_quit);
        assert_eq!(app.selected, 0, "a resize is not a movement key");
    }

    #[test]
    fn a_mouse_event_reaches_the_app_through_the_loop() {
        // Goal: mouse events take a different branch from keys, and dropping
        // them here would disable the entire mouse interface.
        let app = drive(vec![
            Some(Event::Mouse(crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::ScrollDown,
                column: 1,
                row: 1,
                modifiers: KeyModifiers::NONE,
            })),
            Some(press('q')),
        ]);
        assert!(app.should_quit);
    }
}
