# priel: hi-res terminal client for TIDAL

A mouse-first terminal client for TIDAL with a complete VIM keyboard and
bit-perfect playback straight to your audio hardware. Linux and macOS.

> **Unofficial software.** priel is not affiliated with, endorsed by, or
> sponsored by TIDAL or Aspiro AB. TIDAL is a trademark of its respective owner
> and is named here only to describe what this client connects to. An active
> subscription is required. priel does not circumvent access controls and has no
> download or offline-export feature.

![priel showing a favorites list, the queue beside it, and the now-playing box with its cover and quality readout](docs/screenshots/favorites.webp)

## Install

You need a TIDAL subscription and libmpv, the mpv playback library:

| System | Install libmpv |
|---|---|
| Debian, Ubuntu | `sudo apt install libmpv2` |
| Fedora | `sudo dnf install mpv-libs` |
| Arch | `sudo pacman -S mpv` |
| openSUSE | `sudo zypper install libmpv2` |
| macOS | `brew install mpv` |

Then run the installer:

```bash
curl -fsSL https://raw.githubusercontent.com/codifryed/priel/main/install.sh | sh
```

The installer puts priel in `~/.local/bin`. It downloads a release binary for
x86_64 and aarch64 Linux and for Apple silicon Macs, and builds from source on
anything else. If libmpv is missing, it stops and prints the command that
installs it. On a Mac it offers to run `brew install mpv` for you.

Then start it:

```bash
priel
```

To build it yourself, or for an Intel Mac, see
[Other ways to install](#other-ways-to-install).

## Sign in

The first time you start priel, you sign in to TIDAL in your browser:

1. priel fetches a client key, then opens your browser at the TIDAL sign-in
   page.
2. Sign in with your TIDAL account.
3. The browser lands on a page that looks like an error. This is expected.
4. Copy the whole address from the browser's address bar.
5. Paste it into priel and press `Enter`.

You sign in once. priel keeps the session in `~/.local/state/priel/token.json`
and renews it itself. If the browser did not open, press `Ctrl-O` to try again.

## Update

priel checks for a new release when it starts, and says so on the notice line
when there is one. Run `priel --update` to install it, or run the installer
again.

To turn the check off, set `update_check = false` in the settings file. For one
run, pass `--no-update-check` or set `$PRIEL_NO_UPDATE_CHECK`.

## Keys and mouse

Every action has a key and something to click. The bottom row and the `?`
overlay list every key binding, and you can click each key shown there.

| Action | Key | Mouse |
|---|---|---|
| Play or pause | `Space` | click `▷` or `‖` |
| Previous or next track | `H` or `L` | click `\|◁` or `▷\|` |
| Seek | `h` or `l` | click or drag the progress bar |
| Filter the list | `/` | click `[/]` |
| Full key reference | `?` | click `[?]` |
| Quit | `q` | click `[q]` |

## Why priel

On Linux, the sound server's shared mixer can resample audio to whatever rate
it is running at. You can pay for hi-res and hear a resampled copy, with
nothing to tell you. priel plays straight to the hardware and shows you what
the device is doing, track by track.

- **Fidelity read from the hardware.** priel grades each track against the
  device's live parameters, because the sound server can report one rate while
  it clocks the card at another. Hi-res works on shared PipeWire and on
  exclusive ALSA.
- **Four grades.** `✓ bit-perfect`, `≈ near bit-perfect` when only the volume
  changed, and `⚠ resampled` or `⚠ truncated`. `✓?` marks a grade priel
  reached without reading every stage. Press `D` for the device report, which
  lists every volume stage that can change a sample.
- **Help with your audio setup.** When a PipeWire or Bluetooth setting holds a
  track below its quality, priel says so. With your OK, it changes the setting.
- **Gapless playback.** priel loads the next track before the current one ends.
  A change of sample rate reopens the output, which costs a short gap, so the
  audio is never resampled to match.
- **Your whole library.** Favorites, playlists you can create, edit and delete,
  mixes and search, with shuffle, repeat and an optional radio when the queue
  runs out. Favorite or save any track from the queue.
- **Album art in any terminal.** Covers at several sizes, down to a plain text
  terminal.
- **An optional spectrum.** Press `v` for bars that follow the music. They are
  measured on a copy of the audio, so playback stays bit-perfect and gapless.
  The spectrum is off by default, and nothing runs for it while it is off.
- **Media keys.** Your desktop's media keys, panel applets and `playerctl`
  control priel over MPRIS.
- **Small.** About 100 crates and a 5 MiB binary, with libmpv the only
  dependency outside Rust. priel redraws only on change, and holds at most about
  40 MiB of each track in memory, however long the track is.

<p>
  <img src="docs/screenshots/now-playing.webp" width="49%" alt="A mix playing, with a small cover in the now-playing box">
  <img src="docs/screenshots/cover.webp" width="49%" alt="The cover enlarged to fill the main pane while a track plays">
</p>

## Configuration

priel follows the XDG layout:

- `~/.config/priel/settings.conf` holds the theme, device, exclusive mode, log
  level, spectrum and update check.
- `~/.local/state/priel/token.json` and `credentials.json` hold the session
  and the client key. These are runtime state rather than settings, and no flag
  moves them.
- `~/.local/state/priel/priel.log` holds diagnostics, fresh each run, including
  mpv's own messages.

```ini
theme = gruvbox-dark
device = pipewire/alsa_output.usb-SMSL_SMSL_USB_AUDIO-00.pro-output-0
exclusive = false
log_level = warn
spectrum = false
update_check = true
```

`priel --list-devices` prints every device with the name `--device` takes. The
list includes the direct hardware devices (`alsa/hw:CARD=...`), which ALSA
advertises nowhere else. `--exclusive` takes a device out of the sound server's
graph, so nothing else can play through it. priel never chooses exclusive mode
itself. If the device will not open exclusively, priel plays to the same card
shared.

Run `priel --help` for every flag.

## macOS

macOS support is experimental. Playback goes through CoreAudio, and the media
keys and Control Center show and control what is playing. The fidelity grades
and the hardware readout are Linux-only for now.

The release binary is signed ad hoc, not notarised by Apple. Installed by the
installer, it runs as is. If you download the tarball in a browser, Gatekeeper
quarantines it. Run `xattr -dr com.apple.quarantine` on the unpacked folder to
lift that.

`priel --list-devices` shows the CoreAudio outputs to pass to `--device`.
Settings and state use the same paths as on Linux.

## Other ways to install

### From a clone

```bash
make check-deps        # check that cargo and libmpv are present
make                   # release build
sudo make install      # binary, man page, completions and licence
```

`make help` lists every target. Install paths follow the GNU conventions
(`DESTDIR`, `PREFIX`, `BINDIR`, `MANDIR`). `make install PREFIX=~/.local`
installs where the quick installer does. `make build-nolibmpv` builds the
interface without playback, for UI work on a machine without mpv's headers.

### With cargo

This needs libmpv's development files: `mpv-devel` or `libmpv-dev` on Linux,
`brew install mpv` on a Mac. cargo installs the binary alone, to
`~/.cargo/bin`. The man page and shell completions come with `make install`.

```bash
cargo install --locked --git https://github.com/codifryed/priel priel-tui
```

### Intel Mac, or building on a Mac

```bash
xcode-select --install     # Apple's compiler and linker
brew install rust mpv      # or Rust from rustup.rs
cargo install --locked --git https://github.com/codifryed/priel priel-tui
```

The build finds libmpv in Homebrew's library directory: `$HOMEBREW_PREFIX/lib`,
else `/opt/homebrew/lib` on Apple silicon and `/usr/local/lib` on Intel. Add
`~/.cargo/bin` to your `PATH` if it is not there. For the man page and
completions, run `brew install pkgconf` and then `make install` from a clone.

## Development

```
priel-core     lib  API access and hi-res stream resolution, blocking, no UI
priel-player   lib  embedded libmpv player on its own thread
priel-tui      bin  ratatui frontend, builds the priel binary
```

`make check` runs formatting, clippy at pedantic over both feature
configurations, and the test suite. The tests need no network, credentials,
audio device or terminal. `make coverage` reports line coverage. The two
library crates hold no UI code, so a GUI frontend can be added later as a
second binary. Style and testing rules are in [`RUST_STYLE.md`](RUST_STYLE.md).

## The name

A *priel* is a tidal channel in the Wadden Sea, the creek that carries the
water in and out of the flats twice a day, on the pull of the moon.

## License

GPL-3.0-or-later. Copyright (C) 2026 Guy Boldon. This program comes with no
warranty. See [`COPYING`](COPYING) for the full text.
