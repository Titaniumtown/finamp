# How RustyAmp is checked

The engine is held to its claims by programs, not by reading the code.
This is the list: what each checker proves, how to run it, how long it
takes, and what to do when it fails. For what the parts of the engine
are, see [architecture.md](architecture.md).

## Where things run

Development is on a Steam Deck. The compiler, Python with numpy, ffmpeg
and the ARM toolchain are in a container called `finamp-dev`; the host has
none of them. Two of the checkers are started from the host and enter the
container themselves; everything else is run inside it:

```
distrobox enter finamp-dev -- bash -lc 'cd ~/finamp-plexamp-parity/engine && <command>'
```

Paths below are relative to `engine/` unless they start with `research/`.
The checkers that need music read it from `../music-work/tracks`
(numbered `NNNN.flac` files); that folder is not part of the repository.

Build with `CARGO_TARGET_DIR=target-dev` for everyday work. The plain
`target/` folder belongs to the parity and decode checkers, which rebuild
it with their own features.

## What to run when

| You changed | Run |
| --- | --- |
| Anything | `cargo test` |
| Decoding, seeking, the rate converter, tags | decode check, fuzz |
| The planner, shaper, stretcher, analysis, mixer | parity check |
| Anything on the playback path (player, output, decode-ahead, limiter) | click tests (in `cargo test`), soak, efficiency |
| SIMD kernels | `cargo test`, `tools/test-arm.sh`, parity check |
| The cache or streaming | `cargo test` (`store`, `growing`, `tests/streaming.rs`) |
| Before calling something faster | `tools/bench/run.sh` |
| Dependencies | `python3 tools/licences.py`, `cargo audit`, `tools/build-others.sh` |
| Code that differs by system (`threads.rs`, `device.rs`, `kernels.rs`) | `tools/build-others.sh`, `tools/test-arm.sh` |

## The checkers

### 1. The test suite

```
CARGO_TARGET_DIR=target-dev cargo test
```

About two minutes. Unit tests sit beside the code; the tests in `tests/`
drive a whole `Player` through an output the test pulls audio from.

| File | Proves |
| --- | --- |
| `tests/player.rs` | A queue plays through bit for bit; positions, pause, seek, skip, leveling, errors |
| `tests/modes.rs` | Every fade mode; analysis that arrives late is still used |
| `tests/edges.rs` | Short tracks, empty tracks, skips during a fade and other corner cases |
| `tests/clicks.rs` | **No clicks.** Pure tones are played through every start, stop, seek, skip, pause, join, lost device, change of rate and starved buffer. In a tone a click is a step between two samples larger than the tone can make, and the test fails on any |
| `tests/realtime.rs` | The audio callback allocates nothing; the engine thread allocates nothing while a track plays (Linux only: it counts allocations per thread) |
| `tests/device.rs` | A device that goes away, comes back, or changes its sample rate (with a stand-in device) |
| `tests/errors.rs` | Missing, unsupported, damaged and cut-short tracks are reported with the right kind, and playback goes on |
| `tests/analyzer.rs` | Background analysis: order, cancelling, pausing, the cache |
| `tests/streaming.rs` | A track played while a stand-in download delivers it: faster than the music, slower, a seek past what has arrived, a dropped connection, a stall. These play in real time |

When a test in `tests/clicks.rs` fails it prints the frame and the samples
around the step. A step straight to or from `0.0` means something was cut
off without a fade; a step between two non-zero values means two pieces of
audio were butted together.

Tests that play in real time can fail on a machine that is busy with
something else. Run them again by themselves before believing them:
`cargo test --test streaming`.

The player tests take audio by hand, far faster than a device would, and
a command is carried out when the engine's thread next wakes. A test that
gives a command and goes straight on taking audio is racing that thread,
and which wins changes with how deeply the processor was asleep: such a
test can pass a hundred times on a busy machine and fail on an idle one.
After a command, pause (`play_out` in `tests/edges.rs` does) or take
audio until what is expected has been reported, with a bound.

### 2. Parity with Plexamp

```
research/parity/run.sh [quick|full]        (from the host)
```

Quick takes about ten minutes. Development only: it runs Plexamp's own
library next to RustyAmp and compares numbers. Neither that library nor
the vocal-network parameters it needs are in the repository, and neither
may be shipped or published.

| Check | Compares | Passes when |
| --- | --- | --- |
| plans | The planner's choice for 60 pairs of tracks (510 in `full`): kind of transition, overlap, tempo, cost | All match |
| gain, EQ and tempo curves | The curves each plan turns into, over time | None off |
| shaper | Filter and gain output on real audio | Worst difference under -70 dB |
| shaper, forced styles | The same for sweep styles and swaps the planner seldom picks | Under -70 dB |
| stretcher | The time stretcher alone on identical tempo ramps | Median under -60 dB, worst under -25 dB, frame timing identical |
| incoming start frame | Where the next track starts against the current one | Exact |
| transitions without tempo change | Whole transitions through the queue mixer | Under -90 dB |
| transitions with tempo change | The same with the stretcher in play | Under -35 dB |
| loudness through transitions | Level in every half second | Within 0.05 dB |
| no clicks in transitions | The sharpest corner in our render against Plexamp's nearby | No more than 3 dB sharper |

Typical results: shaper -76 dB, stretcher median -86 dB and worst -39 dB,
plain transitions -131 dB, loudness gap 0.00 dB.

When a check fails, `research/parity/README.md` lists the script behind
it and how to run that script alone on one pair. `DETAIL=1` on
`transitions.py` prints the error per half second, which says whether the
trouble is at the start of the overlap, during it or after.
`research/parity/listen.py` writes clips of the same transition from
both, and their difference, to listen to.

The worst stretcher case is not a fault to chase: both stretchers round a
phase to the nearest turn, and where the value sits exactly between two,
they can round differently for a few frames.

### 3. Decoding against ffmpeg

```
tools/decode-check/run.sh [quick|full]     (from the host)
```

Quick takes about five minutes. It makes Opus, MP3, AAC and Vorbis copies
of lossless tracks and compares `rustyamp-decode` with ffmpeg. It builds
the engine with the optional `fdk-aac` feature, to check that decoder too.

| Check | Passes when |
| --- | --- |
| FLAC | Identical to ffmpeg, sample for sample |
| FLAC seeks | Land on the exact frame |
| Seeks through the rate converter | Same samples as playing through |
| Opus length and audio | Same length as ffmpeg; audio within -90 dB of ffmpeg running the same library |
| Opus seeks | Within -90 dB of playing through |
| Tags | Same as ffprobe |
| MP3, AAC, Vorbis | Length exact, audio and seeks within -90 dB |
| Gapless joins, each format | A stretch of music cut in two at an odd sample, each half encoded by itself, decoded and put end to end: for FLAC identical to the uncut original; for lossy formats the error at the join no more than 12 dB above the codec's own error |
| Fold-down to stereo | 3.0, quad, 5.1, 6.1, 7.1 and mono match ffmpeg's fold-down, in FLAC, Opus, Vorbis and (3.0, 5.1, 6.1, 7.1, mono) AAC. AAC in 6.1 and 7.1 goes through the FDK library, whose 16 bits allow -65 dB |
| HE-AAC | v1 and v2, in MP4 and in its own framing: the full rate and length, the coded band within -50 dB of ffmpeg's decoder, the rebuilt upper band within 3 dB of its level (that band is partly noise, so its samples are not compared), seeks of the right length. The files are made with `tools/decode-check/fdkenc.c`, built against the system's libfdk-aac; without that library the check is skipped and says so |
| Odd files | Files with known quirks decode as ffmpeg decodes them |
| Loudness | Within 0.1 LU and 0.1 dB of ffmpeg's meter |

It ends with decoding speed against ffmpeg's, for information.

Two companions, run by hand inside the container:

* `tools/decode-check/sweep.py` does the same comparison on any folder
  of files, for finding files the engine handles differently from
  ffmpeg. It was run over a real collection, which is where the handling
  of odd Ogg and MP4 files came from.
* `tools/decode-check/resample.py ENGINE_FOLDER SCRATCH` measures the
  rate converter: response, rejection and purity against SoX and ffmpeg.

`rustyamp-decode FILE --as-arriving` decodes a file the way one that is
still being downloaded is opened. Its output must be identical to the
plain decode; compare the two with `cmp` after changing how files are
opened.

Setting `RUSTYAMP_DECODE_TRACE` makes the decoder print every packet,
for finding out what is odd about a file.

### 4. Damaged files

```
tools/fuzz/run.sh [RUNS_PER_ROUND] [ROUNDS]
```

Makes a short file in every format (the kinds of AAC that go to the FDK
library among them), then decodes many randomly damaged copies. It runs
the tools in `target/release`: build them with `--features fdk-aac` first
for the FDK decoder to be among what is tried, since it is off by default. Passes when none makes the decoder panic, hang or use memory
without bound. A failing input is saved, and `rustyamp-fuzz --replay`
runs it again.

### 5. Soak

```
target-dev/release/rustyamp-soak --minutes 30 --seed 7 --cache DIR ../music-work/tracks/*.flac
```

Plays as fast as the machine can, with random commands (seeks, skips,
pauses, new queues, changes of fade mode, lost devices, changes of rate),
and checks every block: finite, within full scale, silent when paused, no
stall. It prints a line a minute and fails if memory, threads or open
files grow. Thirty minutes is about 130 hours of audio and 50,000
commands. The seed makes a run repeatable; when it reports something, run
the same seed again and it will happen at the same place.

The heap figure includes the tool's own copy of every track's analysis,
which is why it rises with the number of tracks given and then stays.

### 6. Efficiency

```
tools/efficiency/run.sh [SECONDS_PER_CASE]
```

Plays in real time to an output that goes nowhere, and reports processor
seconds per hour of playback, wakeups per second and heap memory, for:
FLAC at the device's rate, FLAC resampled, Opus, a Sweeter transition,
and paused. Needs an otherwise idle machine. Reference figures on one
Steam Deck core: FLAC about 9 s per hour, Opus about 21, paused 0.03; 3.5
to 4 MB of heap while playing; no underruns in any case.

### 7. Benchmarks

```
tools/bench/run.sh [quick]
```

Times decoding per format, resampling, analysis and rendering, saves the
run under `../music-work/bench/`, and compares with the run before,
flagging anything more than 10% worse. Every figure is the best of three
after a warm-up: a machine coming out of idle is up to a third slow for
several seconds, and a single timing taken then is wrong.

### 8. ARM

```
tools/test-arm.sh [quick]
```

Cross-builds everything but the device output for 64-bit ARM, both C
decoders included, and runs the tests under emulation, the NEON kernels
and the stretcher in both precisions among them, then decodes the same
files with the ARM build and the native one and compares. It proves the ARM build is correct. It says nothing about
its speed: emulated timings mean nothing.

### 9. Playing through a slow download

```
target-dev/release/rustyamp-play --output null --no-analysis --for 10 --slow-download 48 FILE
```

Hands the file to the engine at 48 kB a second, in the order the engine
asks for it, and says when the first audio came and how many requests it
took. With `RUSTYAMP_DOWNLOAD_TRACE` set it prints every request. Use it
after changing how files are opened: every extra request at the start is
time before the first note.

### 9a. Streaming

`cargo test` covers the fetcher and the adaptive streams against a
stand-in HTTP server (`tests/common/server.rs`: ranges, tags, a shared
link rate, faults). The stream tests (`tests/net_stream.rs`) run in real
time, about 25 s.

```
tools/jellyfin-check/run.sh quick          # from the host
```

Plays through a real Jellyfin (installed in the build container, set up
with a throwaway user, no metadata providers, and its way out to the
internet shut) behind a relay that throttles the link to a timetable.
Ten scenarios: a fast link, a slow one, a link that falls and comes
back, a limit, a seek in a transcode, an outage, the cache with the
server gone. Run it on an idle machine: start times are part of what is
checked.

```
python3 tools/capi-check/check.py LIBRUSTYAMP.SO FILE1 FILE2 FILE3 [SESSION.json]
```

Drives the shared library as a program would, playing to nowhere: the
queue, seeking, fades, analysis, and with the session file of the
Jellyfin check, streaming, the network's state and fetching ahead.

```
python3 tools/http3-check/check.py LIBRUSTYAMP.SO FILE1 FILE2 FILE3    # in the container
```

Needs caddy. Serves the files over HTTPS on this machine and checks, by
the server's own log, that fetches move to HTTP/3; that a server which
offers it and has not got it costs nothing; that a fetch under way goes
on, on the connection it had, when the address the server sees it at
changes; and that fetches go back when it stops getting through.

### 10. Other systems

```
tools/build-others.sh
```

Builds everything for 64-bit Windows, the library and tools for Android
on three processors, and checks that the engine's own code compiles for
macOS and iOS. About three minutes. It proves that the code builds there
and nothing else: none of it is run. It needs `mingw-w64-gcc` and the
Android NDK (`ANDROID_NDK_HOME`, by default `~/toolchains/android-ndk-r27c`).

### 11. Dependencies

```
python3 tools/licences.py
cargo audit
```

The first rewrites `THIRD-PARTY.md` from what the engine is actually
built from, and stops if any crate has a licence that is not on its list
of known ones. The second (`cargo install cargo-audit`) checks every
crate in `Cargo.lock` against the RustSec list of known vulnerabilities
and abandoned crates. Run both after adding or updating a dependency.

### 12. The ship build

After changing the build profile or a dependency, check that
`cargo build --profile ship` still gives the same output as
`cargo build --release`: decode a file of each format with both
`rustyamp-decode`s and render a transition with both `rustyamp-render`s,
and compare the results with `cmp`. They have to be identical.

## What no checker covers

* How it sounds. The parity check shows the output is Plexamp's to within
  the figures above; nobody has yet sat down and compared by ear. Clips
  for that are written by `research/parity/listen.py`.
* Real devices. Device loss and rate changes are tested with a stand-in;
  only one machine's sound hardware has played the output.
* Real networks. Streaming is tested against a stand-in server and a
  Jellyfin on the same machine behind a throttling relay; never over
  Wi-Fi or a mobile network, and nobody has listened to a change of
  quality.
* ARM speed, and anything on Android, Apple systems or Windows beyond
  building.
