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

//! Media keys and Control Center on macOS, which has no session bus.
//!
//! The same [`BusCommand`]s in and the same [`Snapshot`] out as MPRIS, spoken
//! to `MediaPlayer.framework` instead. See
//! `docs/adr/0008-macos-speaks-to-the-media-player-framework.md`.

use std::ptr::NonNull;
use std::sync::mpsc::{self, Receiver, Sender};

use block2::RcBlock;
use objc2::AllocAnyThread as _;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_app_kit::NSImage;
use objc2_core_foundation::CGSize;
use objc2_foundation::{NSData, NSDate, NSDictionary, NSNumber, NSRunLoop, NSString};
use objc2_media_player::{
    MPChangePlaybackPositionCommandEvent, MPMediaItemArtwork, MPMediaItemPropertyAlbumTitle,
    MPMediaItemPropertyArtist, MPMediaItemPropertyArtwork, MPMediaItemPropertyPlaybackDuration,
    MPMediaItemPropertyTitle, MPNowPlayingInfoCenter, MPNowPlayingInfoPropertyElapsedPlaybackTime,
    MPNowPlayingInfoPropertyPlaybackRate, MPNowPlayingPlaybackState, MPRemoteCommand,
    MPRemoteCommandCenter, MPRemoteCommandEvent, MPRemoteCommandHandlerStatus,
};

use crate::art::Image;
use crate::bus::mpris::{self, BusCommand, Snapshot};

/// What a handler heard, before it is checked against what is playing.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Asked {
    Command(BusCommand),
    /// Control Center's seek bar, in microseconds into the current track.
    Position(i64),
}

pub(crate) struct NowPlaying {
    heard: Receiver<Asked>,
    run_loop: Retained<NSRunLoop>,
    /// A handler stays registered only while its target is alive.
    _targets: Vec<Retained<AnyObject>>,
    next: Retained<MPRemoteCommand>,
    previous: Retained<MPRemoteCommand>,
    seek: Retained<MPRemoteCommand>,
    published: Snapshot,
    /// The artwork and the track id of the cover it was made from.
    artwork: Option<(u64, Retained<MPMediaItemArtwork>)>,
}

impl NowPlaying {
    /// Register every handler. Must run on the main thread, whose run loop is
    /// where the commands are delivered - see [`Self::pump`].
    pub(crate) fn start() -> Self {
        let (tx, heard) = mpsc::channel();
        // SAFETY: plain getters on the shared command center.
        let center = unsafe { MPRemoteCommandCenter::sharedCommandCenter() };
        let (toggle, play, pause, next, previous, seek) = unsafe {
            (
                center.togglePlayPauseCommand(),
                center.playCommand(),
                center.pauseCommand(),
                center.nextTrackCommand(),
                center.previousTrackCommand(),
                Retained::into_super(center.changePlaybackPositionCommand()),
            )
        };
        let mut targets = vec![
            on(&toggle, &tx, |_| {
                Some(Asked::Command(BusCommand::PlayPause))
            }),
            on(&play, &tx, |_| Some(Asked::Command(BusCommand::Play))),
            on(&pause, &tx, |_| Some(Asked::Command(BusCommand::Pause))),
            on(&next, &tx, |_| Some(Asked::Command(BusCommand::Next))),
            on(&previous, &tx, |_| {
                Some(Asked::Command(BusCommand::Previous))
            }),
        ];
        targets.push(on(&seek, &tx, |event| {
            // SAFETY: this handler is only registered on the change-position
            // command, which only ever sends this subclass.
            let event = unsafe {
                event
                    .cast::<MPChangePlaybackPositionCommandEvent>()
                    .as_ref()
            };
            let seconds = unsafe { event.positionTime() };
            Some(Asked::Position(micros(seconds)))
        }));
        Self {
            heard,
            run_loop: NSRunLoop::mainRunLoop(),
            _targets: targets,
            next,
            previous,
            seek,
            published: Snapshot::default(),
            artwork: None,
        }
    }

    /// Let the main run loop deliver what was pressed since the last tick.
    pub(crate) fn pump(&self) {
        self.run_loop
            .runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.001));
    }

    /// The next command, already resolved against what is playing.
    pub(crate) fn next_command(&self) -> Option<BusCommand> {
        loop {
            let asked = self.heard.try_recv().ok()?;
            if let Some(command) = resolve(asked, &self.published) {
                return Some(command);
            }
        }
    }

    /// Tell Control Center what changed. `cover` must belong to the track that
    /// is playing.
    pub(crate) fn publish(&mut self, snapshot: &Snapshot, cover: Option<(u64, &Image)>) {
        let cover_id = cover.map(|(id, _)| id);
        let new_cover = cover_id != self.artwork.as_ref().map(|(id, _)| *id);
        if new_cover {
            self.artwork = cover.and_then(|(id, image)| Some((id, artwork(image)?)));
        }
        // macOS extrapolates the position from the elapsed time and the rate,
        // so like MPRIS this only speaks on a change or a jump.
        let moved = snapshot.now != self.published.now
            || mpris::seeked(&self.published, snapshot).is_some();
        if moved || new_cover {
            self.announce(snapshot);
        }
        self.published = snapshot.clone();
    }

    fn announce(&self, snapshot: &Snapshot) {
        let now = &snapshot.now;
        // SAFETY: setters on the shared objects, from the main thread.
        unsafe {
            self.next.setEnabled(now.can_go_next);
            self.previous.setEnabled(now.can_go_previous);
            self.seek.setEnabled(now.can_seek);
        }
        let center = unsafe { MPNowPlayingInfoCenter::defaultCenter() };
        let Some(track) = &now.track else {
            unsafe {
                center.setNowPlayingInfo(None);
                center.setPlaybackState(MPNowPlayingPlaybackState::Stopped);
            }
            return;
        };
        let mut keys: Vec<&NSString> = Vec::new();
        let mut values: Vec<Retained<AnyObject>> = Vec::new();
        let mut put = |key: &'static NSString, value: Retained<AnyObject>| {
            keys.push(key);
            values.push(value);
        };
        // SAFETY: the keys are framework constants, read-only for its lifetime.
        unsafe {
            put(MPMediaItemPropertyTitle, text(&track.title));
            if !track.artist.is_empty() {
                put(MPMediaItemPropertyArtist, text(&track.artist));
            }
            if !track.album.is_empty() {
                put(MPMediaItemPropertyAlbumTitle, text(&track.album));
            }
            if track.length_us > 0 {
                put(
                    MPMediaItemPropertyPlaybackDuration,
                    number(seconds(track.length_us)),
                );
            }
            put(
                MPNowPlayingInfoPropertyElapsedPlaybackTime,
                number(seconds(snapshot.position_us)),
            );
            put(
                MPNowPlayingInfoPropertyPlaybackRate,
                number(if now.paused { 0.0 } else { 1.0 }),
            );
            if let Some((_, artwork)) = &self.artwork {
                put(
                    MPMediaItemPropertyArtwork,
                    Retained::into_super(Retained::into_super(artwork.clone())),
                );
            }
        }
        let info = NSDictionary::from_retained_objects(&keys, &values);
        unsafe {
            center.setNowPlayingInfo(Some(&info));
            center.setPlaybackState(if now.paused {
                MPNowPlayingPlaybackState::Paused
            } else {
                MPNowPlayingPlaybackState::Playing
            });
        }
    }
}

/// Register one handler that forwards what `read` makes of the event.
fn on(
    command: &MPRemoteCommand,
    tx: &Sender<Asked>,
    read: impl Fn(NonNull<MPRemoteCommandEvent>) -> Option<Asked> + 'static,
) -> Retained<AnyObject> {
    let tx = tx.clone();
    let block = RcBlock::new(move |event: NonNull<MPRemoteCommandEvent>| {
        match read(event).map(|asked| tx.send(asked)) {
            Some(Ok(())) => MPRemoteCommandHandlerStatus::Success,
            _ => MPRemoteCommandHandlerStatus::CommandFailed,
        }
    });
    // SAFETY: the block matches the handler signature, and the returned target
    // is kept for as long as the handler should stay registered.
    unsafe {
        command.setEnabled(true);
        command.addTargetWithHandler(&block)
    }
}

/// A seek is checked against the track playing when it is drained, not when
/// it was pressed; out of range it does nothing, like MPRIS `SetPosition`.
fn resolve(asked: Asked, published: &Snapshot) -> Option<BusCommand> {
    match asked {
        Asked::Command(command) => Some(command),
        Asked::Position(position_us) => {
            let track = published.now.track.as_ref()?;
            mpris::set_position_command(Some(track), &track.path, position_us)
        }
    }
}

fn artwork(image: &Image) -> Option<Retained<MPMediaItemArtwork>> {
    let data = NSData::with_bytes(&bmp(image)?);
    let picture = NSImage::initWithData(NSImage::alloc(), &data)?;
    #[allow(
        clippy::cast_precision_loss,
        reason = "a cover is a few hundred pixels"
    )]
    let size = CGSize::new(image.width as f64, image.height as f64);
    let handed = picture.clone();
    // The handler returns the same picture whatever size is asked for; the
    // system scales it.
    let block = RcBlock::new(move |_: CGSize| NonNull::from(&*handed));
    // SAFETY: the block returns a pointer to an image it keeps alive itself.
    Some(unsafe {
        MPMediaItemArtwork::initWithBoundsSize_requestHandler(
            MPMediaItemArtwork::alloc(),
            size,
            &block,
        )
    })
}

/// The cover as an uncompressed 24-bit BMP, which `NSImage` reads directly.
/// The app keeps decoded pixels, not the JPEG, and this needs no encoder.
fn bmp(image: &Image) -> Option<Vec<u8>> {
    const HEADER: usize = 14 + 40;
    let row = (image.width * 3).next_multiple_of(4);
    let size = HEADER + row * image.height;
    let mut out = Vec::with_capacity(size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&u32::try_from(size).ok()?.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&u32::try_from(HEADER).ok()?.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&i32::try_from(image.width).ok()?.to_le_bytes());
    // Positive height: rows are stored bottom-up.
    out.extend_from_slice(&i32::try_from(image.height).ok()?.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    // Uncompressed, size and resolution left to the reader, no palette.
    out.extend_from_slice(&[0; 24]);
    for y in (0..image.height).rev() {
        for x in 0..image.width {
            let (red, green, blue) = image.pixel(x, y);
            out.extend_from_slice(&[blue, green, red]);
        }
        out.resize(out.len() + row - image.width * 3, 0);
    }
    Some(out)
}

fn text(value: &str) -> Retained<AnyObject> {
    Retained::into_super(Retained::into_super(NSString::from_str(value)))
}

fn number(value: f64) -> Retained<AnyObject> {
    Retained::into_super(Retained::into_super(Retained::into_super(
        NSNumber::new_f64(value),
    )))
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "a track position fits an i64 of microseconds"
)]
fn micros(seconds: f64) -> i64 {
    (seconds * 1_000_000.0).round() as i64
}

#[allow(
    clippy::cast_precision_loss,
    reason = "a track length is far below 2^52 microseconds"
)]
fn seconds(micros: i64) -> f64 {
    micros as f64 / 1_000_000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::mpris::{Entry, Now};

    fn playing(length_us: i64) -> Snapshot {
        Snapshot {
            now: Now {
                track: Some(Entry {
                    path: "/priel/track/1".into(),
                    title: "t".into(),
                    length_us,
                    ..Entry::default()
                }),
                ..Now::default()
            },
            position_us: 0,
        }
    }

    #[test]
    fn a_seek_lands_inside_the_track_and_nowhere_else() {
        // Goal: Control Center's bar is checked like MPRIS SetPosition - in
        // range it seeks, out of range or with nothing playing it does nothing.
        let now = playing(10_000_000);
        assert_eq!(
            resolve(Asked::Position(4_000_000), &now),
            Some(BusCommand::SeekTo(4_000_000))
        );
        assert_eq!(resolve(Asked::Position(11_000_000), &now), None);
        assert_eq!(resolve(Asked::Position(-1), &now), None);
        assert_eq!(resolve(Asked::Position(0), &Snapshot::default()), None);
        assert_eq!(
            resolve(Asked::Command(BusCommand::Next), &Snapshot::default()),
            Some(BusCommand::Next),
            "a plain command needs nothing playing to be passed on"
        );
    }

    #[test]
    fn the_cover_becomes_a_bottom_up_bgr_bitmap_with_padded_rows() {
        // Goal: NSImage reads exactly this layout; a wrong header or row order
        // is an upside-down or missing picture with no error anywhere.
        let image = Image {
            width: 1,
            height: 2,
            rgb: vec![1, 2, 3, 4, 5, 6],
        };
        let bmp = bmp(&image).expect("encodes");
        assert_eq!(&bmp[0..2], b"BM");
        assert_eq!(bmp.len(), 54 + 4 * 2, "a 3-byte row is padded to 4");
        assert_eq!(
            u32::from_le_bytes(bmp[2..6].try_into().unwrap()) as usize,
            bmp.len()
        );
        assert_eq!(i32::from_le_bytes(bmp[18..22].try_into().unwrap()), 1);
        assert_eq!(i32::from_le_bytes(bmp[22..26].try_into().unwrap()), 2);
        assert_eq!(
            &bmp[54..58],
            &[6, 5, 4, 0],
            "the bottom row comes first, as BGR"
        );
        assert_eq!(&bmp[58..62], &[3, 2, 1, 0]);
    }

    #[test]
    fn a_decoded_cover_is_one_macos_can_draw() {
        // Goal: the bitmap round-trips through the real NSImage decoder.
        let image = Image {
            width: 2,
            height: 2,
            rgb: vec![255; 12],
        };
        assert!(artwork(&image).is_some());
    }
}
