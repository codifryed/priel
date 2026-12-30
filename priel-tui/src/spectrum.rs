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

//! The spectrum's bars: how measured levels become heights that move well.
//!
//! Pure, and stepped by elapsed time rather than by frames, so the bars fall at
//! one speed whatever the screen is redrawn at. Where the levels come from is
//! the player's business and where the bars go is the renderer's.

use std::time::Duration;

use priel_player::{BAND_COUNT, Bands};

/// The bottom of a bar to the top of it, in dB.
const RANGE_DB: f32 = 36.0;

/// The quietest thing the tallest bar may stand for. Without a floor the gain
/// would follow a fade all the way down and draw the noise under it full height.
const CEILING_MIN_DB: f32 = -50.0;

/// How fast the gain comes back up after something loud.
const CEILING_FALL_DB_PER_SEC: f32 = 3.0;

/// Music thins out towards the treble; this much per band levels it again.
const TILT_DB_PER_BAND: f32 = 0.25;

/// The time a bar takes to cover most of the way up.
const RISE_SECS: f32 = 0.02;

/// How a bar falls, in heights per second squared: full to nothing in 0.45 s.
const GRAVITY: f32 = 10.0;

#[derive(Clone, Copy, Default)]
struct Bar {
    /// 0 to 1.
    height: f32,
    /// Heights per second, downwards.
    speed: f32,
}

/// The bars as they stand.
pub struct Bars {
    bars: [Bar; BAND_COUNT],
    /// The level that fills a bar: the loudest band lately.
    ceiling_db: f32,
}

impl Default for Bars {
    fn default() -> Self {
        Self {
            bars: [Bar::default(); BAND_COUNT],
            ceiling_db: CEILING_MIN_DB,
        }
    }
}

impl Bars {
    /// Move on by `elapsed`, towards what is being heard or towards nothing.
    pub fn step(&mut self, heard: Option<&Bands>, elapsed: Duration) {
        let secs = elapsed.as_secs_f32();
        let mut targets = [0.0; BAND_COUNT];
        if let Some(bands) = heard {
            let mut levels_db = bands.levels_db;
            let mut tilt_db = 0.0;
            for level_db in &mut levels_db {
                *level_db += tilt_db;
                tilt_db += TILT_DB_PER_BAND;
            }
            let loudest_db = levels_db.iter().copied().fold(CEILING_MIN_DB, f32::max);
            self.ceiling_db = loudest_db.max(self.ceiling_db - CEILING_FALL_DB_PER_SEC * secs);
            let floor_db = self.ceiling_db - RANGE_DB;
            targets = levels_db.map(|l| ((l - floor_db) / RANGE_DB).clamp(0.0, 1.0));
        }
        for (bar, target) in self.bars.iter_mut().zip(targets) {
            bar.step(target, secs);
        }
    }

    /// Is any of them still off the floor?
    #[must_use]
    pub fn standing(&self) -> bool {
        self.bars.iter().any(|b| b.height > 0.0)
    }

    /// The heights of `count` bars in eighths of a cell, `rows` cells being full
    /// height.
    ///
    /// The bars keep the bands' own motion and only the drawing is fitted, so a
    /// window can be resized without anything starting over. Fewer bars than
    /// bands and each shows the loudest of its share; more, and the ones between
    /// two bands lie on the line that joins them.
    #[must_use]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a height is 0 to 1, so this is at most the eighths there are"
    )]
    pub fn eighths(&self, rows: u16, count: u16) -> Vec<u16> {
        let full = f32::from(rows) * 8.0;
        (0..usize::from(count))
            .map(|bar| (self.fitted(bar, usize::from(count)) * full).round() as u16)
            .collect()
    }

    /// The height of one bar of `count`.
    #[allow(
        clippy::cast_precision_loss,
        reason = "a remainder and a count, both far below what a float holds exactly"
    )]
    fn fitted(&self, bar: usize, count: usize) -> f32 {
        if count <= BAND_COUNT {
            let from = (bar * BAND_COUNT).div_ceil(count);
            let to = ((bar + 1) * BAND_COUNT).div_ceil(count);
            return self.bars[from..to]
                .iter()
                .fold(0.0, |tallest, b| b.height.max(tallest));
        }
        // The first bar on the first band and the last on the last.
        let along = bar * (BAND_COUNT - 1);
        let (band, past) = (along / (count - 1), along % (count - 1));
        let next = self.bars[(band + 1).min(BAND_COUNT - 1)].height;
        let here = self.bars[band].height;
        here + (next - here) * past as f32 / (count - 1) as f32
    }
}

impl Bar {
    fn step(&mut self, target: f32, secs: f32) {
        if target >= self.height {
            self.height += (target - self.height) * (1.0 - (-secs / RISE_SECS).exp());
            self.speed = 0.0;
            return;
        }
        self.speed += GRAVITY * secs;
        self.height -= self.speed * secs;
        if self.height <= target {
            self.height = target;
            self.speed = 0.0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: u16 = 48;
    const FRAME: Duration = Duration::from_millis(33);

    fn flat(db: f32) -> Bands {
        Bands {
            pts_secs: 0.0,
            levels_db: [db; BAND_COUNT],
        }
    }

    fn settled(bands: &Bands) -> Bars {
        let mut bars = Bars::default();
        for _ in 0..30 {
            bars.step(Some(bands), FRAME);
        }
        bars
    }

    #[test]
    fn a_bar_is_most_of_the_way_up_in_one_frame() {
        // Goal: a beat that arrives late reads as a display that lags.
        let mut bars = Bars::default();
        bars.step(Some(&flat(-20.0)), FRAME);
        assert!(bars.eighths(4, ALL)[47] > 24, "{:?}", bars.eighths(4, ALL));
    }

    #[test]
    fn a_bar_falls_faster_the_longer_it_falls_and_lands() {
        // Goal: gravity, and an end to it: a bar that only ever approached the
        // floor would keep the screen redrawing for ever.
        let mut bars = settled(&flat(-20.0));
        let mut heights = vec![bars.eighths(100, ALL)[47]];
        for _ in 0..30 {
            bars.step(None, FRAME);
            heights.push(bars.eighths(100, ALL)[47]);
        }
        assert!(heights[0] - heights[1] < heights[4] - heights[5]);
        assert!(heights.is_sorted_by(|a, b| a >= b));
        assert!(!bars.standing());
        assert_eq!(bars.eighths(100, ALL), [0; BAND_COUNT]);
    }

    #[test]
    fn the_speed_of_a_fall_is_the_clocks_and_not_the_frame_rates() {
        // Goal: the loop runs at three speeds and the bars at one.
        let fallen = |step_ms: u64| {
            let mut bars = settled(&flat(-20.0));
            for _ in 0..200 / step_ms {
                bars.step(None, Duration::from_millis(step_ms));
            }
            i32::from(bars.eighths(100, ALL)[47])
        };
        assert!((fallen(5) - fallen(20)).abs() < 40, "of eight hundred");
    }

    #[test]
    fn a_quiet_master_fills_the_height_as_a_loud_one_does() {
        // Goal: the display is of the music and not of how loud it was made.
        let shape = |peak_db: f32| {
            let mut bands = flat(peak_db - 20.0);
            bands.levels_db[8] = peak_db;
            settled(&bands).eighths(4, ALL)
        };
        assert_eq!(shape(-10.0), shape(-35.0));
        assert_eq!(shape(-10.0)[8], 32);
    }

    #[test]
    fn a_quiet_passage_grows_back_slowly_rather_than_at_once() {
        // Goal: a gain that chased every bar would flatten the music. Method:
        // drop thirty decibels and look straight after, then a while later.
        let mut bars = settled(&flat(-10.0));
        for _ in 0..30 {
            bars.step(Some(&flat(-40.0)), FRAME);
        }
        let soon = bars.eighths(4, ALL)[47];
        for _ in 0..300 {
            bars.step(Some(&flat(-40.0)), FRAME);
        }
        assert!(soon < 16, "{soon}");
        assert_eq!(bars.eighths(4, ALL)[47], 32);
    }

    #[test]
    fn near_silence_is_not_blown_up_into_a_display() {
        // Goal: the noise under a fade is not music.
        assert!(!settled(&flat(priel_player::SILENCE_DB)).standing());
        assert_eq!(settled(&flat(-100.0)).eighths(4, ALL), [0; BAND_COUNT]);
    }

    #[test]
    fn the_treble_is_given_a_little_and_only_a_little() {
        // Goal: a level spectrum leans up to the right, gently.
        let eighths = settled(&flat(-20.0)).eighths(4, ALL);
        assert!(eighths.is_sorted());
        assert!(eighths[0] > 16 && eighths[0] < 32, "{eighths:?}");
    }

    /// Bars standing at exactly these heights.
    fn standing_at(height: impl Fn(usize) -> f32) -> Bars {
        let mut bars = Bars::default();
        for (i, bar) in bars.bars.iter_mut().enumerate() {
            bar.height = height(i);
        }
        bars
    }

    #[test]
    fn any_number_of_bars_can_be_drawn_and_a_lone_peak_survives_it() {
        // Goal: the window decides how many bars there are, and a note may not
        // vanish because its band fell between two of them. Method: one band
        // standing among none, at every count up to twice the bands.
        for band in [0, 1, 23, 46, 47] {
            let bars = standing_at(|i| if i == band { 1.0 } else { 0.0 });
            for count in 1..=ALL * 2 {
                let drawn = bars.eighths(4, count);
                assert_eq!(drawn.len(), usize::from(count));
                let tallest = drawn.iter().copied().max().unwrap_or(0);
                let least = if count <= ALL { 32 } else { 15 };
                assert!(tallest >= least, "band {band} of {count}: {tallest}");
            }
        }
        assert_eq!(Bars::default().eighths(4, 0), [0; 0]);
    }

    #[test]
    fn a_slope_stays_a_slope_at_every_count() {
        // Goal: fitting must not reorder the spectrum or leave a step in it.
        let bars = standing_at(|i| f32::from(u8::try_from(i).expect("small")) / 47.0);
        for count in 2..=ALL * 2 {
            let drawn = bars.eighths(100, count);
            assert!(drawn.is_sorted(), "{count}: {drawn:?}");
            assert_eq!(drawn.last(), Some(&800));
        }
        assert_eq!(bars.eighths(100, ALL * 2)[0], 0);
    }
}
