# macOS speaks to the MediaPlayer framework

Status: accepted

macOS has no session bus, so MPRIS (ADR 0003) never starts there and the media
keys, Control Center and the lock screen see nothing. Their macOS counterpart is
`MediaPlayer.framework`: `MPRemoteCommandCenter` delivers play, pause, next,
previous and seek, and `MPNowPlayingInfoCenter` carries what MPRIS calls
`Metadata`, plus the cover.

## What was tested first

Whether macOS delivers media keys to an unbundled terminal binary at all was the
open question; if not, priel would have needed an app bundle. A throwaway test
playing through libmpv in-process, publishing now-playing info and pumping the
main run loop received every play/pause key press and showed in Control
Center. No bundle is needed.

## The decision

**priel calls the framework through the `objc2` crates, for macOS only.**
`objc2`, `objc2-foundation`, `objc2-app-kit`, `objc2-core-foundation`,
`objc2-media-player` and `block2`, each with default features off. They are
target-specific dependencies, so the Linux tree is unchanged.

This is compatible with ADR 0003 rather than an exception to it. The objections
there were an async executor and a shared object that can be missing at exec.
These crates are synchronous bindings, and the frameworks they link ship with
every Mac. Writing the Objective-C message sends and block layouts by hand,
which is what 0003 did for D-Bus, would trade six crates for a large amount of
`unsafe` against an ABI priel does not own.

**It is a second consumer of the same vocabulary, not a second policy.** The
handlers send the `BusCommand`s MPRIS sends, through `App::apply`, and the
module publishes from the same `Snapshot`. A seek from Control Center is checked
by the same rule as MPRIS `SetPosition`.

**No thread.** Commands arrive on the main run loop, and the render loop already
runs on the main thread, so each tick runs that loop for a millisecond before
draining commands. A key press waits at most one tick.

**The cover is re-encoded, not re-fetched.** The app keeps decoded pixels rather
than the JPEG, so the module writes them out as an uncompressed BMP, which
`NSImage` reads with no encoder in the tree. The cover is only as sharp as the
size it was fetched at for the terminal.
