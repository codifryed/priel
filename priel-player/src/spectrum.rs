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

//! The levels a frontend can draw while a track plays.
//!
//! One labelled mpv filter splits off a copy of the decoded audio, measures it
//! in [`BAND_COUNT`] bands and prints the result into a pipe; the copy on its
//! way to the output passes through untouched. This module owns everything
//! around that filter: the graph's text, the thread that reads the pipe, and the
//! short history a level is looked up in. Attaching it is the backend's job.
//!
//! **The pipe must always be drained.** The filter writes with a blocking write
//! on mpv's own audio path, so a full pipe is silence, and a player that cannot
//! even be told to quit. The reader therefore waits for nothing but the pipe.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::{self, ErrorKind, PipeReader, PipeWriter, Read};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Instant;

/// How many bands a [`Bands`] carries, lowest first.
///
/// Fixed, whatever a frontend has room to draw: changing it would mean rebuilding
/// the filter as a window is resized. Six to an octave, which is a whole tone
/// each. Every band costs about a tenth of a percent of a core.
pub const BAND_COUNT: usize = 48;

/// What a band with nothing in it reads, in dB. Digital silence is `-inf`,
/// which no caller can do arithmetic with.
pub const SILENCE_DB: f32 = -120.0;

const LOWEST_HZ: f64 = 50.0;
const HIGHEST_HZ: f64 = 16_000.0;

/// How wide a band listens, in octaves: its share of the range and a quarter
/// more, so nothing falls between two of them.
const WIDTH_OCTAVES: f64 = 0.22;

/// The rate the measured copy is brought to, so one graph fits every track.
const RATE_HZ: u32 = 44_100;

/// Samples measured per frame: thirty frames a second at [`RATE_HZ`].
const FRAME_SAMPLES: u32 = RATE_HZ / 30;

/// How many frames are kept, just over four seconds. The filter runs ahead of
/// what is being heard by however much the output buffers.
const HISTORY_FRAMES: usize = 128;

/// How old a frame may be and still stand for what is being heard.
const STALE_SECS: f64 = 0.15;

/// The longest line worth keeping. The filter prints every tag a frame carries,
/// and a file's own tags are not bounded by anything.
const LINE_MAX: usize = 256;

/// How many frames may be half assembled at once.
const PARTIAL_MAX: usize = 4;

/// The label the filter is attached and removed by.
pub(crate) const LABEL: &str = "@spectrum";

const LEVEL_TAG: &str = "lavfi.astats.1.RMS_level";
const BAND_TAG: &str = "band";

/// The levels of one instant of a track.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bands {
    /// Where in the track this was measured.
    pub pts_secs: f64,
    /// RMS level per band in dB, lowest band first and never below
    /// [`SILENCE_DB`].
    pub levels_db: [f32; BAND_COUNT],
}

/// Whether the player is measuring a spectrum.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SpectrumState {
    /// Not asked for: there is no filter in the audio chain.
    #[default]
    Off,
    /// Asked for, and waiting for audio to be playing.
    Waiting,
    /// The filter is attached.
    Running,
    /// The filter would not attach. Playback is unaffected, and nothing is
    /// retried until it is asked for again.
    Refused,
}

/// The centre of a band, log spaced over the range shown.
fn centre_hz(band: u32) -> f64 {
    let last = f64::from(u32::try_from(BAND_COUNT - 1).unwrap_or(u32::MAX));
    LOWEST_HZ * (HIGHEST_HZ / LOWEST_HZ).powf(f64::from(band) / last)
}

/// The filter, printing to the file descriptor `fd`.
///
/// `keep` is the audio on its way to the output and `anull` hands it on as it
/// came. Every band is a branch of its own rather than one merged stream, which
/// measured nearly twice the cost, and tags its frames with its number: nothing
/// promises the branches run in order. One thread, because libavfilter would
/// otherwise start one per core to share out work that is all on one channel.
pub(crate) fn graph(fd: i32) -> String {
    let mut g = format!(
        "{LABEL}:lavfi=graph=[asplit=2[keep][copy];[copy]\
         aformat=sample_fmts=fltp:sample_rates={RATE_HZ}:channel_layouts=mono,\
         asetnsamples={FRAME_SAMPLES},asettb=1/{RATE_HZ},asplit={BAND_COUNT}"
    );
    let bands = || (0u32..).take(BAND_COUNT);
    for band in bands() {
        let _ = write!(g, "[b{band}]");
    }
    for band in bands() {
        let _ = write!(
            g,
            ";[b{band}]bandpass=f={:.1}:width_type=o:w={WIDTH_OCTAVES},\
             astats=metadata=1:reset=1:measure_perchannel=RMS_level:measure_overall=none,\
             ametadata=mode=add:key={BAND_TAG}:value={band},\
             ametadata=mode=print:file=pipe\\\\:{fd}:direct=1,anullsink",
            centre_hz(band)
        );
    }
    g.push_str(";[keep]anull]:o=[threads=1]");
    g
}

/// A frame some of whose bands have arrived.
struct Partial {
    pts: i32,
    levels_db: [f32; BAND_COUNT],
    /// One bit per band that has arrived.
    filled: u64,
}

/// Turns the filter's text back into [`Bands`], a chunk at a time.
#[derive(Default)]
struct Parser {
    line: Vec<u8>,
    overlong: bool,
    /// The block being read: which frame, which band, what level.
    pts: Option<i32>,
    band: Option<usize>,
    level_db: Option<f32>,
    partial: VecDeque<Partial>,
}

impl Parser {
    fn feed(&mut self, bytes: &[u8], mut whole: impl FnMut(Bands)) {
        for &byte in bytes {
            if byte == b'\n' {
                if !self.overlong
                    && let Some(bands) = self.end_line()
                {
                    whole(bands);
                }
                self.line.clear();
                self.overlong = false;
            } else if self.line.len() < LINE_MAX {
                self.line.push(byte);
            } else {
                self.overlong = true;
            }
        }
    }

    /// Take in the finished line, and hand back the frame it completes.
    fn end_line(&mut self) -> Option<Bands> {
        let line = std::str::from_utf8(&self.line).ok()?.trim();
        if line.starts_with("frame:") {
            self.pts = line
                .split_whitespace()
                .find_map(|field| field.strip_prefix("pts:"))
                .and_then(|pts| pts.parse().ok());
            self.band = None;
            self.level_db = None;
            return None;
        }
        match line.split_once('=')? {
            (BAND_TAG, band) => self.band = band.parse().ok().filter(|&b| b < BAND_COUNT),
            (LEVEL_TAG, level) => self.level_db = level.parse().ok().map(audible),
            _ => return None,
        }
        let (pts, band, level_db) = (self.pts?, self.band?, self.level_db?);
        self.settle(pts, band, level_db)
    }

    fn settle(&mut self, pts: i32, band: usize, level_db: f32) -> Option<Bands> {
        let at = if let Some(at) = self.partial.iter().position(|p| p.pts == pts) {
            at
        } else {
            if self.partial.len() == PARTIAL_MAX {
                self.partial.pop_front();
            }
            self.partial.push_back(Partial {
                pts,
                levels_db: [SILENCE_DB; BAND_COUNT],
                filled: 0,
            });
            self.partial.len() - 1
        };
        let partial = self.partial.get_mut(at)?;
        partial.levels_db[band] = level_db;
        partial.filled |= 1 << band;
        if partial.filled != (1 << BAND_COUNT) - 1 {
            return None;
        }
        let done = self.partial.remove(at)?;
        Some(Bands {
            pts_secs: f64::from(done.pts) / f64::from(RATE_HZ),
            levels_db: done.levels_db,
        })
    }
}

/// A level a caller can use: silence is `-inf` and an empty window is `nan`.
fn audible(level_db: f32) -> f32 {
    if level_db.is_finite() {
        level_db.max(SILENCE_DB)
    } else {
        SILENCE_DB
    }
}

/// What the reader has measured and where playback has got to.
#[derive(Default)]
struct Heard {
    frames: VecDeque<Bands>,
    /// The position being heard and when it was read, while audio is moving.
    at: Option<(f64, Instant)>,
}

/// The history shared by the reader, the player thread and the frontend.
#[derive(Default)]
pub(crate) struct Feed(Mutex<Heard>);

impl Feed {
    fn lock(&self) -> MutexGuard<'_, Heard> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn push(&self, bands: Bands) {
        let mut heard = self.lock();
        if heard.frames.len() == HISTORY_FRAMES {
            heard.frames.pop_front();
        }
        heard.frames.push_back(bands);
    }

    #[cfg(all(test, feature = "libmpv"))]
    pub(crate) fn newest_pts_secs(&self) -> Option<f64> {
        self.lock().frames.back().map(|b| b.pts_secs)
    }

    /// Say where playback is, or `None` while nothing is being heard.
    pub(crate) fn follow(&self, position_secs: Option<f64>) {
        self.lock().at = position_secs.map(|p| (p, Instant::now()));
    }

    /// The levels of what is being heard at `now`.
    ///
    /// Newest first, and only within reach of the position. That is the whole
    /// answer to seeks and track changes: both leave old frames behind, and
    /// neither has to be noticed.
    pub(crate) fn at(&self, now: Instant) -> Option<Bands> {
        let heard = self.lock();
        let (position, read_at) = heard.at?;
        let position = position + now.saturating_duration_since(read_at).as_secs_f64();
        heard
            .frames
            .iter()
            .rev()
            .find(|b| b.pts_secs <= position && b.pts_secs > position - STALE_SECS)
            .copied()
    }
}

/// Open the pipe the filter prints into, with a thread draining it into `feed`.
///
/// The thread lives until the returned end is dropped, which must not happen
/// while mpv can still write to it.
///
/// # Errors
///
/// If the OS will not give us a pipe or a thread.
pub(crate) fn open_pipe(feed: Arc<Feed>) -> io::Result<PipeWriter> {
    let (from, to) = io::pipe()?;
    thread::Builder::new()
        .name("spectrum".into())
        .spawn(move || drain(from, &feed))?;
    Ok(to)
}

/// Returning closes the pipe, after which a write to it fails rather than waits.
fn drain(mut from: PipeReader, feed: &Feed) {
    let mut parser = Parser::default();
    let mut chunk = [0u8; 8192];
    loop {
        match from.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => parser.feed(&chunk[..n], |bands| feed.push(bands)),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => {
                log::warn!("the spectrum can no longer be read: {e}");
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::time::Duration;

    /// One band's block, as the filter prints it.
    fn block(pts: i32, band: usize, level: &str) -> String {
        format!("frame:7    pts:{pts}   pts_time:0.1\n{LEVEL_TAG}={level}\n{BAND_TAG}={band}\n")
    }

    fn whole_frame(pts: i32) -> String {
        (0..BAND_COUNT).map(|b| block(pts, b, "-20.5")).collect()
    }

    fn parsed(text: &str) -> Vec<Bands> {
        let mut out = Vec::new();
        Parser::default().feed(text.as_bytes(), |b| out.push(b));
        out
    }

    fn at(pts_secs: f64) -> Bands {
        Bands {
            pts_secs,
            levels_db: [0.0; BAND_COUNT],
        }
    }

    #[test]
    fn the_bands_run_from_the_lowest_to_the_highest_evenly_by_ear() {
        // Goal: equal steps on a log scale between the two ends asked for.
        assert!((centre_hz(0) - LOWEST_HZ).abs() < 0.01);
        assert!((centre_hz(47) - HIGHEST_HZ).abs() < 0.01);
        let step = centre_hz(1) / centre_hz(0);
        assert!(WIDTH_OCTAVES > step.log2(), "no gap between two bands");
        assert!((centre_hz(12) / centre_hz(11) - step).abs() < 1e-9);
    }

    #[test]
    fn a_level_is_placed_by_its_tag_and_not_by_when_it_arrived() {
        // Goal: nothing promises the branches run in order. Method: print the
        // bands backwards, and one block with its two tags the other way round.
        let mut text: String = (1..BAND_COUNT)
            .rev()
            .map(|b| block(44_100, b, &format!("-{b}.0")))
            .collect();
        let _ = write!(
            text,
            "frame:0 pts:44100 pts_time:1\n{BAND_TAG}=0\n{LEVEL_TAG}=-50.0\n"
        );
        let got = parsed(&text);
        assert_eq!(got.len(), 1);
        assert!((got[0].pts_secs - 1.0).abs() < f64::EPSILON);
        assert!((got[0].levels_db[0] + 50.0).abs() < f32::EPSILON);
        assert!((got[0].levels_db[23] + 23.0).abs() < f32::EPSILON);
    }

    #[test]
    fn text_split_anywhere_reads_the_same() {
        // Goal: a pipe read ends wherever it likes. Method: one byte at a time.
        let text = whole_frame(0) + &whole_frame(1470);
        let mut parser = Parser::default();
        let mut got = Vec::new();
        for byte in text.as_bytes() {
            parser.feed(&[*byte], |b| got.push(b));
        }
        assert_eq!(got, parsed(&text));
        assert_eq!(got.len(), 2);
    }

    #[test]
    fn frames_whose_bands_are_interleaved_are_both_assembled() {
        // Goal: a branch may run two frames ahead of the next one.
        let text: String = (0..BAND_COUNT)
            .map(|b| block(0, b, "-1") + &block(1470, b, "-2"))
            .collect();
        assert_eq!(parsed(&text).len(), 2);
    }

    #[test]
    fn silence_and_nonsense_levels_are_numbers_a_caller_can_use() {
        // Goal: digital silence prints as -inf and an empty window as nan.
        for level in ["-inf", "nan", "-nan", "inf", "-400"] {
            let text: String = (0..BAND_COUNT).map(|b| block(0, b, level)).collect();
            let got = parsed(&text);
            assert_eq!(got.len(), 1, "{level}");
            assert!(got[0].levels_db.iter().all(|&l| l <= SILENCE_DB), "{level}");
            assert!(got[0].levels_db.iter().all(|l| l.is_finite()), "{level}");
        }
    }

    #[test]
    fn junk_and_partial_frames_yield_nothing_and_spoil_nothing() {
        // Goal: whatever the pipe carries, a whole frame after it still reads.
        let long = "x".repeat(LINE_MAX * 40);
        for junk in [
            "garbage\n\n===\n=\n".to_string(),
            format!("{long}\n"),
            // An over-long line that ends in something meaningful.
            format!("{long}\n{BAND_TAG}=3\n{LEVEL_TAG}=-3\n"),
            "frame:0 pts:NOPTS pts_time:NOPTS\n".to_string() + "band=0\n",
            block(0, BAND_COUNT, "-1") + &block(0, 99_999, "-1"),
            block(0, 1, "loud"),
            block(0, 1, "-1") + &block(0, 2, "-1"),
            (0..100).map(|i| block(-i, 1, "-1")).collect(),
        ] {
            assert_eq!(parsed(&junk), [], "{junk:.60}");
            assert_eq!(parsed(&(junk.clone() + &whole_frame(1470))).len(), 1);
        }
        let mut parser = Parser::default();
        parser.feed(&[0xff, 0xfe, b'\n'], |_| {});
        parser.feed(long.as_bytes(), |_| {});
        assert!(parser.line.len() <= LINE_MAX, "a line is bounded");
    }

    #[test]
    fn a_level_is_looked_up_by_what_is_being_heard() {
        // Goal: the filter runs ahead of the output, so the newest frame is not
        // the one to draw; and a frame too far behind is not either.
        let feed = Feed::default();
        for i in 0..10 {
            feed.push(at(f64::from(i) * 0.1));
        }
        let now = Instant::now();
        assert_eq!(feed.at(now), None, "nothing is being heard");
        feed.0.lock().expect("lock").at = Some((0.35, now));
        let shown = |after_ms| {
            feed.at(now + Duration::from_millis(after_ms))
                .map(|b| b.pts_secs)
        };
        assert!((shown(0).expect("a frame") - 0.3).abs() < 1e-9);
        assert!(
            (shown(200).expect("a frame") - 0.5).abs() < 1e-9,
            "it moves on between readings"
        );
        assert_eq!(shown(900), None, "past everything measured");
        feed.follow(None);
        assert_eq!(shown(0), None);
    }

    #[test]
    fn a_seek_or_a_new_track_needs_no_telling() {
        // Goal: old frames stay behind. Method: a track nearing its end, then
        // one starting over, looked up on either side of the change.
        let feed = Feed::default();
        for pts in [200.0, 200.03, 0.0, 0.03] {
            feed.push(at(pts));
        }
        let now = Instant::now();
        for (heard, shown) in [(200.04, 200.03), (0.02, 0.0), (0.04, 0.03)] {
            feed.0.lock().expect("lock").at = Some((heard, now));
            assert_eq!(feed.at(now).map(|b| b.pts_secs), Some(shown));
        }
        // Played again after a seek back: the newer measurement wins.
        let mut again = at(200.03);
        again.levels_db[0] = -9.0;
        feed.push(again);
        feed.0.lock().expect("lock").at = Some((200.04, now));
        assert_eq!(feed.at(now), Some(again));
    }

    #[test]
    fn the_history_is_bounded() {
        // Goal: a track is hours of frames and only seconds are kept.
        let feed = Feed::default();
        for i in 0..1000 {
            feed.push(at(f64::from(i)));
        }
        assert_eq!(feed.lock().frames.len(), HISTORY_FRAMES);
    }

    #[test]
    fn the_pipe_is_drained_whether_or_not_anyone_looks() {
        // Goal: a pipe nobody empties wedges mpv. Method: write many times what
        // one holds without ever asking for a level, then close it, and see that
        // the thread let go of its side.
        let feed = Arc::new(Feed::default());
        let mut to = open_pipe(feed.clone()).expect("a pipe");
        for i in 0..1000 {
            to.write_all(whole_frame(i * 1470).as_bytes())
                .expect("a write that does not block for ever");
        }
        drop(to);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Arc::strong_count(&feed) > 1 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(Arc::strong_count(&feed), 1, "the reader ended at the close");
        assert_eq!(feed.lock().frames.len(), HISTORY_FRAMES);
    }
}
