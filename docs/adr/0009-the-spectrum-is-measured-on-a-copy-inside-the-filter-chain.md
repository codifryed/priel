# The spectrum is measured on a copy, inside the filter chain

Status: accepted. Supersedes the decision in ADR 0002.

ADR 0002 decided against a spectrum. mpv's `--lavfi-complex` graph keeps every
sample intact, but it reopens the audio output at each track boundary, and priel
does not trade gapless playback for a decoration. That finding still holds on
mpv 0.42.

ADR 0002 also said of an ordinary `--af` chain that it "cannot hand samples over
either, so it is not a route to anything". The first half is true. The second is
not: a filter in that chain cannot return samples, but it can measure them and
write the measurements to a pipe. Bars need nothing more.

## The decision

priel adds one labelled filter, `@spectrum`, to mpv's `--af` chain while the
spectrum is on. The filter splits the audio in two. One half continues to the
output unchanged. The other is mixed down to mono, split into 48 bands and
measured 30 times a second, and `ametadata` prints each level to `pipe:N`. A
priel thread reads the other end.

It needs no new crate and no `unsafe`. `std::io::pipe` makes the pipe, and the
filters are the ones already inside libmpv.

## What was measured

The signals were synthesised, and the outputs were mpv's null and PCM drivers
and a private PipeWire instance with a virtual sink.

| Question | Result |
|---|---|
| Do the output samples change? | No. The PCM is byte-identical with and without the filter. |
| Does it reopen the output between two tracks at one rate? | No. One open, against two for `--lavfi-complex`. |
| Does a change of rate still reopen it? | Yes, as it must. |
| Does switching it on and off during a track disturb the audio? | Not at 250 ms or more between changes. The sink received identical data across 855 of them. |
| What does the filter cost? | At 24/192, mpv went from 1.1% to 5.9% of one core. Each band costs about 0.1%. |
| What does priel cost with it, drawing included? | On a 16/44.1 track, 0.5% of one core with it off and about 7.5% with it on. |

## Four rules the code keeps

**The pipe is always drained.** `ametadata` writes on mpv's own thread. When
nothing reads the pipe and it fills, playback stops, and mpv then ignores
`SIGTERM`. One thread therefore does nothing except read, parse and store into a
bounded buffer. The interface can stall, and the thread still reads.

**The filter is attached only while audio is playing.** A filter that fails
while a file loads costs the track: mpv reports "no audio" and ends the file. The
same failure from an `af add` during playback is an error that changes nothing.
A libavfilter without one of these filters therefore costs the bars and not the
music.

**The filter is changed at most once every 250 ms.** mpv rebuilds its filter
chain for each change. Toggled every 30 ms, which is how fast a held key repeats,
mpv seeks back to where it was, and the listener hears that. At 110 ms it did not.
`FILTER_SETTLE` holds the interval, so the player records what is wanted and acts
on it when the interval has passed.

**Off means absent.** With the spectrum off, or with no room to draw it, the
filter is not in the chain. The pipe and its reader do not exist until the
spectrum is first shown. After that the reader stays, asleep, until priel quits.

## The window decides the bars, not the bands

The renderer draws as many bars as fill the now-playing box. Each is two cells
wide with one between. The number of measured bands stays at 48, because changing
it would rebuild mpv's filter chain each time a window is resized.

Where there are fewer bars than bands, each bar shows the loudest band of its
share. Where there are more, the extra bars lie on the line between two bands.
The limit is 96 bars, and a wider window gets wider bars. Where fewer than 12 fit,
there is no spectrum. The narrowest layout the interface is tested at is 60
columns, which leaves room for 13 beside the cover.

## The alternatives

**Capturing the sink's monitor**, which is the usual way to feed a visualiser,
can break bit-perfect playback. An ordinary capture stream kept the virtual sink
running at 96 kHz, so the 44.1 kHz track that followed was resampled. A stream
marked `node.passive` did not. Either one also shows every other application's
sound.

**Capturing priel's own PipeWire stream** leaves the samples and the rate alone,
and a stalled reader cannot hurt playback. But PipeWire refuses the link when
priel holds the device exclusively, the capture ends at each change of rate, and
ALSA and macOS have no such stream.

**A level meter from `af-metadata`** needs no pipe. It gives two bars.

## Consequences

`PlaybackStatus::fidelity` reads the same values with the spectrum on, so the
grade does not move.

While the bars are moving, the event loop wakes about 30 times a second rather
than 10. It returns to 10 when they stop.

The filter runs with `threads=1`. libavfilter otherwise starts a thread per core
for work that is all on one channel.

At `--log-level debug`, ffmpeg writes about 48 lines of `astats` summary each time
the filter is removed. The default level shows none of them.

The bars are a filter bank and not an FFT. Neighbouring bands overlap, so a pure
tone raises a small hill rather than one bar.

ADR 0002 stays as the record of why `--lavfi-complex` is not used, and its
measurements stay in the tree.
