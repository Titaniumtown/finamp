# How RustyAmp is put together

RustyAmp is an audio playback engine: it is given a queue of tracks and an
output, and plays the queue with the joins between tracks done well. It
decodes, analyses, mixes, levels and outputs; it does not fetch anything
over a network, keep a library, or draw anything. A program that uses it
(Finamp is the first intended one) hands it tracks and listens for events.

This document says what the parts are, which thread does what, and why the
parts are cut the way they are. For how the engine is checked, see
[checkers.md](checkers.md).

## The path of the audio

```
bytes            file, memory, cache entry, or a download still arriving
  │                (decode/input.rs: ByteSource; growing.rs)
  ▼
TrackDecoder     one track at its own rate, exact positions, stereo
  │                (decode/track.rs; symphonia, libopus, FDK for HE-AAC)
  ▼
FileSource       the same at the output's rate (decode/resample.rs)
  │
  ▼
DecodeAhead      a thread per track, filling a buffer seconds ahead (ahead.rs)
  │
  ▼
QueueMixer       the current track, the next one, and the plan for
  │              getting from one to the other (sweeter/queue.rs)
  │                per track: stretcher → shaper → gain   (sweeter/render)
  ▼
Limiter          only does anything when the mix would clip (dsp.rs)
  │
  ▼
Feed ─ ring ─ Drain   one second of audio between engine and device (output.rs)
  │
  ▼
the device       cpal's real-time callback takes from the Drain (device.rs)
```

Everything from the decoder down works in interleaved stereo `f32` at the
output's sample rate. Whatever the file has (mono, 5.1, 96 kHz) is turned
into that as early as possible, in the decoder and the rate converter, so
that nothing further down has cases for it.

When a track plays alone, with no fade, leveling or limiting in force, the
samples that reach the device are the decoder's own, bit for bit; each
stage has a quick path for that case and there is a test that proves it
(`tests/player.rs`).

## Threads

| Thread | Name | What it does | When it runs |
| --- | --- | --- | --- |
| Engine | `rustyamp-engine` | Takes commands, lines tracks up, mixes 1024 frames at a time into the output's buffer | In bursts: fills the buffer, then sleeps until it is half empty or a command comes |
| Decode, one per track in play | `rustyamp-decode` | Opens the track and decodes ahead into its own buffer | In bursts, like the engine |
| Device | `rustyamp-device` | Owns the system's audio stream | Asleep unless asked to start, stop or look at the device |
| The system's audio callback | (the system's) | Copies from the buffer to the device, applying pause and seek fades | Every few milliseconds |
| Analysis | `rustyamp-analysis` | Analyses tracks that are coming up | Lowest priority, one track at a time, can be paused |
| Network | `rustyamp-net` | Every transfer, and the HTTP client | Asleep unless bytes arrive or a retry is due |
| Stream | `rustyamp-stream` | Opens another quality of a playing track for a change | Only for the second or so a change takes to prepare |

The rule the cut follows: **the audio callback never waits**. It does not
allocate, lock anything another thread can hold for long, read a file or
decode. `tests/realtime.rs` counts allocations per thread to hold it to
that. The engine thread never opens a file or decodes either, so a slow
disk or a slow download can stall a decode thread without the mix
stopping: the engine sees a buffer that is not filling, holds playback
(the output fades to silence rather than clicking), says so
(`Buffering`), and carries on when there is audio again.

Bursts are what make playback cheap: a FLAC track playing costs about
nine seconds of one processor core per hour, and the engine wakes a few
times a second, not hundreds.

Pause, seek and skip take effect on the *drain* side of the output buffer,
within milliseconds, by fading out what is buffered and dropping it; the
engine then renders from the new place. That is why a seek is immediate
although a second of audio is always already rendered.

## Joining tracks

`fades.rs` is the one place that decides how two tracks meet. Given the
settings and what is known about both tracks it returns a `Plan`:

| Mode | The join |
| --- | --- |
| `Off` | End to start. Gapless: the first sample of one follows the last of the other, and for tracks cut from one recording the join cannot be found in the output |
| `Crossfade` | A timed, equal-power overlap |
| `Sweet` | An overlap whose length comes from how each track's loudness falls and rises at its edges, which drowns neither of them for more than a second where it could be heard, and leaves no silence between them |
| `Sweeter` | A planned transition: beat-matched where the tracks allow it, with tempo ramps and bass or mid hand-overs chosen from the analysis |

Whatever the mode, `sweeter/policy.rs` leaves alone what should not be
faded: consecutive tracks of one album, and long-form items.

The three stages of a Sweeter fade are separate so that each can be
checked by itself:

* **Analysis** (`sweeter/analyze`): the first and last minute of a track
  at 11025 Hz mono: level curves, onsets, tempo and beats, key, where the
  bars and phrases fall, and where there are vocals.
* **Planner** (`sweeter/planner`): from two analyses, a `Plan`: how long
  the overlap is, what each side does, the tempo of each side over time.
  No audio is involved; plans are compared as numbers.
* **Renderer** (`sweeter/render`): per track, a time stretcher (a two-band
  phase vocoder, running only while the plan changes that track's tempo)
  and a shaper (filters and gains), then the sum.

The planner's rules, the shaper's curves and the stretcher follow
Plexamp's, and are compared with its library output number for number
during development (see the checkers guide). The vocal detector used in
development builds runs parameters taken from Plexamp; those are not in
this repository and must not be shipped. The shipped default is a
signal-processing heuristic until the project has a network of its own.

### Analysis and its cache

A join can only be planned when both tracks have been analysed. An
`Analyzer` does that in the background at the lowest priority: tracks
about to play go first, the rest of the queue behind them. Results are
kept in the cache (about 50 kB a track) and handed to the player with
`set_analysis`, which re-plans the coming join if it is not too late. A
track whose analysis is not there in time is joined plainly.

Analysis runs at about 270 times real time on one Steam Deck core.

## Leveling

`leveling.rs` picks a gain per track from the best source there is: one
the caller gives (a server's), ReplayGain or R128 tags, or the loudness
the analysis measured. Tracks of an album played in order share the
album's gain. Gains that would clip are held down by the limiter, which
looks 5 ms ahead and is otherwise out of the path.

A track's gain is applied where it is read by the mixer, on the engine's
side of what is decoded ahead, so a change of leveling is heard at once;
it glides over a quarter of a second. `never_boost` holds every gain at
0 dB or under: with a preamp of a few dB that is how the reference
player levels (gain = min(0, gain + preamp)).

## After the mix

What the mixer gives goes through, in this order: headroom (everything
down by so many dB, for when nothing levels the tracks), the equalizer,
the limiter. Each leaves the audio bit for bit as it was while it has
nothing to do, and each can be changed while playing without a click or
a shift in time: the equalizer glides between off and on, and the
limiter keeps its look-ahead delay when it is told not to limit.

The equalizer (`dsp.rs`) is any number of peaking and shelving bands and
a preamp. The graphic form is the reference player's: ten peaking bands
at 31, 63, 125, 250, 500, 1000, 2000, 4000, 8000 and 16000 Hz with a Q
of 1.41, and with every band at nothing the equalizer and its preamp
are out of the path. The limiter is not the reference player's (a 10:1
compressor at -1 dB without look-ahead, there only while leveling is
on): ours looks ahead and lets nothing past its ceiling.

`speed.rs` plays a track faster or slower at its own pitch, with the
stretcher the joins use, between the decoder and the player; at a speed
of 1 it hands the audio through. The shared library keeps positions and
seeks in the track's own time, and plans no fades while the speed is
not 1.

## Decoding

`decode/track.rs` wraps symphonia for containers and most codecs, the
reference C library for Opus, and Fraunhofer's FDK library for the kinds
of AAC the Rust decoder does not do. What it adds is exactness:

* positions are frames of the track, and a seek lands on the exact frame,
  with the same samples that playing through would have given;
* the encoder's lead-in and padding are removed (MP4 edit lists and
  iTunes tags, Opus pre-skip, the padding Matroska marks on its last
  block, MP3 `Xing`/`LAME` tags), so tracks are the length they should be
  and gapless albums are gapless in every format;
* files that other players put up with are put up with: several kinds of
  odd Ogg and MP4 files found in a real collection have their own handling
  (`decode/ogg.rs`, `decode/mp4.rs`, `decode/mp3.rs`);
* a damaged file never takes the program down: decoders are run where a
  panic can be caught, damaged stretches become silence of the right
  length, and what happened is reported.

FLAC and Opus are the formats cared about most. FLAC decodes at about 890
times real time and Opus at about 400 on one Steam Deck core; both are
faster than ffmpeg's decoders on the same machine.

Which library decodes what was settled by timing them on that core, on
the same audio. A C library is used where it is at least as fast as the
Rust one and does something needed that the Rust one does not:

| Codec | Decoder | Why |
| --- | --- | --- |
| Opus | libopus (C) | Faster than the Rust decoders, and the reference |
| AAC, plain | symphonia (Rust) | 4.4 times as fast as FDK, and gives floating point where FDK gives 16 bits |
| HE-AAC v1 and v2, AAC in 6.1 and 7.1 | FDK AAC (C), if the `fdk-aac` feature is on | The Rust decoder does not do them. About 190 times real time. Off by default: a second AAC library, under a licence of its own |
| FLAC | symphonia (Rust) | As fast as libFLAC (within 4% over twelve tracks), which has nothing more that is needed |
| MP3 | symphonia (Rust) | As fast as mpg123, which has nothing more that is needed |
| Vorbis | symphonia (Rust) | 2.5 times as fast as libvorbis |

An AAC track goes to FDK when its header says it is HE-AAC, when the Rust
decoder refuses it, or when its rate is 24 kHz or less, where HE-AAC is
usually not announced: FDK then decodes the first packet, and if nothing
is rebuilt (it is plain AAC at a low rate) the track goes to the Rust
decoder after all. FDK's own limiter is off, which keeps its output in
step with other decoders'; the price is that a peak over full scale is
clipped at 16 bits, not limited. Its output after a seek is not the same
to the sample as playing through, because the rebuilt band is partly
noise; it is on the exact frame, and the coded band matches.

The rate converter (`decode/resample.rs`, on `rubato`) is flat to 21 kHz
at every change of rate with stop-band rejection around -138 dB.

## Streaming

A track can play while it is still arriving. Underneath is `growing.rs`,
which anything can write into; on top of it the engine has a fetcher of
its own (`net/`, the `net` feature), described further down.

* `grow()` starts a cache entry and returns two ends. The `Filler` is
  written to by the fetcher as bytes arrive, in any order and from any
  number of requests at once. `GrowingBytes` is a `ByteSource`: reading
  bytes that are there returns at once, reading bytes that are not waits.
* A waiting reader says where it waits. `Filler::next_gap` tells the
  fetcher what to fetch next, and sends it to the waiting reader when that
  is quicker than carrying on. A seek past what has arrived becomes a
  range request this way; so does anything else a decoder needs out of
  order.
* When everything has arrived the entry is sealed into the cache with its
  length and checksum, and the next play opens it from there.
* A fetcher that fails, goes away, or sends nothing for longer than the
  reader's patience (30 s by default) ends the read. The track then ends
  with a 12 ms fade and a `TrackError` of kind `Io`; what had arrived is
  played.

Opening a file that is still arriving is done differently from opening
one that is whole, so that the first note comes after as few bytes and
requests as possible: tags at the end of the file are not looked for, and
an Ogg file is started on without the look at its end that tells its
length (the length is learned when the end arrives, and a reader that has
seen the end takes over at the first seek). With that, FLAC, MP3, Ogg
Vorbis, Opus and MP4 with its index first all start from a single request.
An MP4 file with its index at the end takes three: the start, the index,
and back to the audio.

Tags at the very end of a file (ID3v1, APE) are among what is left alone;
`TrackDecoder::tags_of` reads them when a program wants them enough to
spend a request on it.

### The fetcher

One thread, `rustyamp-net`, runs every transfer: an async runtime with
one HTTP client (HTTP/1.1 and 2 over rustls, certificates checked by the
system, connections kept for the next track). It sleeps unless bytes
arrive. A program makes one `Net` and hands it to its tracks.

* `fetch.rs`: one track's bytes into a `growing` entry. A file on the
  server is asked for by range, wherever a reader waits; a request that
  fails or goes quiet is made again from where it stopped, with a
  growing pause, for 45 s before the track is given up. Something the
  server makes on request (a transcode) comes once, start to end.
* Fetches of files take turns: the track being played (the one being
  read from) has the link until it is whole, then the one lined up
  next, then what nobody plays any more, then what is fetched for
  later. Twenty seconds past each reader are fetched whoever's turn it
  is. Two tracks that are the same file share one fetch.
* Where each connection is slower than the link (a server or a path
  that limits them one by one), two more fetch the file being played
  from its far end backwards, so that it is all here, and the radio
  quiet, sooner. Whether that helps is tried once on each network, for
  a few seconds, on a link of 5 Mbit/s or more with 8 MB still to come:
  kept at a quarter faster, otherwise not used there again. Never on a
  network paid for by the byte.
* A fetch that is broken off (a skip, the program closing) is set aside
  in the cache with a note of which bytes it has and what the server
  called the file. The next fetch of that file takes it up, and reads
  nothing from it until the server has shown the file is the same.
* On a network paid for by the byte a track is not fetched whole at
  once: two minutes past the listener, as fast as they come, then
  nothing until thirty seconds are left. The radio sleeps in between,
  and a track that is skipped has cost two minutes at most. (A quality
  made on request comes as the server sends it, all at once.)
* `Net::set_budget` gives a network so many bytes for a period the
  application names. Spent, tracks are fetched there at no more than
  96 kbit/s and nothing is fetched for later; the application is told
  once. It is kept between runs with the rest of what is known of the
  network.
* `meter.rs`: the link's speed, from everything that arrives; time only
  counts while something is being received. The lower of a 2 s and an
  8 s average is believed.
* `Net::set_network` says what the device is connected through. Without
  a connection nothing is asked and nothing given up: fetches wait on a
  notification. Each named network's speed is remembered between runs,
  and bytes fetched are counted per network (`Net::usage`).

### The application's own line

What an application says to its server besides playing tracks goes over
the same connection and thread, so that it need not be awake for it
(`capi/src/link.rs` for programs not in Rust).

* `line.rs`: the HTTP client and its thread, one per process for all that
  ask with the same settings. On `Net::set_network` with a network not
  seen before, connections are made anew. Followed redirects lose the
  token when they lead to another host.
* `calls.rs`: requests. The same question asked twice at once goes out
  once; one nobody waits for is broken off. An answer may be remembered:
  the next time it is given at once, the server is asked behind the
  scenes, and word comes if it had changed. Anything that changes something
  on a server ends what is remembered of that server. The token is not
  written to disk; answers are, unencrypted, in the cache's directory.
* `reports.rs`: what is played, for the server. Reports that count are
  kept, on disk too, until the server has them, and sent in order. The
  place in the track goes with a transfer that is under way where there is
  one, so that the radio is not woken for it.
* `remote.rs`: the WebSocket that other devices control this one over,
  kept open and opened again with growing pauses.

### Changing quality while playing

`net/stream.rs`. A `StreamTrack` is given the same track in several
qualities, best first: files (cached whole, taken up again if broken
off) and qualities made on request from any position. `Net::set_ceiling`
caps what may be used on the network in hand.

* It starts in the best quality the link is known to carry; with the
  link unknown, in the best allowed.
* While it plays it works out when what is fetched would run out. If
  that is within 12 s it prepares the best quality the link does carry,
  from the position where the fetched audio ends, lines the two up to
  the sample by correlation, and crosses over in 30 ms.
* A change that is ready is made at the quietest moment of the next
  3 s (the 40 ms with the least in them), where it is heard least; a
  move down does not wait past what is fetched of the quality it
  leaves.
* It moves back up when the link has room (1.3 times the better bit
  rate) and 15 s of the better quality are fetched ahead of the
  listener, so a move up cannot stall.
* A seek or a failure in a made quality asks for a new one from there.
* What it does is reported as `StreamEvent`s: `Playing` with the reason,
  `Waiting`, and `Kept` when a file is whole in the cache.

`StreamTrack::stock` fetches a track into the cache for later, behind
everything else and not on a network paid for by the byte. It waits
while a quality made on request is arriving. The shared library uses it
for the tracks after the next ones, and for tracks that were played in
less than the file itself: those are fetched as the file when the limit,
the network and its budget allow, one at a time, so that the next time
they are the real thing.
`StreamTrack::analysis` gives the analyzer the track from the cache
only. `StreamTrack::ahead_analysis` is what the shared library asks for
the track that plays next, and picks the way: the two ends of a long
file (below); all of a short file, or of a quality the server makes on
request, through the one fetch that also plays it (`Shared::made_feed`
shares what the server makes from the start of a track between whoever
analyses and whoever plays, whichever comes first), so that it is
fetched once and a join into it can be planned under a limit too. `StreamTrack::ends_analysis` is for a track that is still coming
in: the analysis keeps only a track's first and last minute, so those
two are read (and fetched, if they are not here) and analysed in place
of the whole. What the joins are planned from comes out the same to the
last bit; the loudness of the whole is not measured, and a level that a
ramp reaches only further than a minute from its end of the track is put
at that minute. The shared library asks for it for the track that plays
next, once what plays no longer wants the link, and analyses the whole
in its place when that has come.

`net/jellyfin.rs` builds the qualities for a Jellyfin server: the file
itself (`/Items/{id}/File`) and Opus at 192, 128, 96 and 64 kbit/s
(`/Audio/{id}/stream.opus` with a start time). Every transcode request
carries a `playSessionId` of its own: Jellyfin otherwise hands back the
transcode it is already making for the session, whatever position or
bit rate was asked for.

On Android the system's certificate checking is reached through Java:
the application calls `rustls_platform_verifier::android::init_with_env`
once and has the `org.rustls:rustls-platform-verifier` component in its
Gradle build. Certificates the user installed then count wherever the
application's network security configuration trusts `user`. This has
not been run on a device.

HTTP/3 (the `http3` feature, on by default) is used with a server that
offers it (`Alt-Svc`) once one request off to the side has been answered
over it; until then, and with every other server, HTTP/2 or 1.1. A
request over it that goes unanswered for 4 s is made again the other
way, and the server is left alone for five minutes.

A connection over HTTP/3 goes on when the network changes: it belongs
to no address of the device's, so what was being fetched carries on
from the new one with no new handshake and no new request. On
`Net::set_network` each such server is asked at once, which shows it
the new address without waiting for the next fetch; one that does not
answer in 3 s is dropped to HTTP/2 (some networks let no UDP through).
The server has to allow it, as most do. The socket is the HTTP
library's and is bound to no interface; that the system then sends from
the new interface has been checked with a relay that changes the
address the server sees, and not with a real change of network.

Not done: qualities made on request are not kept in the cache.

## The cache

`store.rs` is one directory of named namespaces (`analysis`, `audio`, `covers`, …),
one file per entry, each with an optional size budget and
least-recently-used eviction. Entries are written to a temporary file and
renamed, and carry their length and a checksum, so an entry is whole or
absent whatever happens to the program or the disk. A cache that cannot
be written just stays cold. Only files the cache made are ever removed.

## Output

`output.rs` defines what an output is (something that takes from a
`Drain`) and has three: the system's device (`device.rs`, on cpal), a
null output that takes audio at the pace of a device (for measuring), and
a manual one that tests pull from.

The device is the system's choice unless another is chosen, and can be
changed while playing (`OutputChoice`, `DeviceControl`): what sounds is
faded out on the old one and comes in on the new one from the same
moment. `outputs()` lists what there is. Each platform is reached
through its own sound system: PipeWire on Linux where it runs (ALSA
where not), AAudio on Android, WASAPI on Windows, CoreAudio on Apple's.
On Linux the sound cards themselves are listed as well, marked
exclusive: played through directly, nothing mixes or converts the audio
on its way and nothing else can play meanwhile.

PipeWire's library is not linked in the ordinary way, which would keep
the engine from starting where it is not installed. The few functions
of it that are used are defined in `softpw.rs` as jumps through a table,
filled from the library when the program runs if it is there. A stream
that follows the system's choice asks PipeWire which output that is
(`pwroute.rs`), so that a program can keep settings for each output.

The output can be asked to run at the rate of what plays
(`RateMatching`), so that nothing converts it. It is asked only where a
track begins by itself: when playback starts somewhere, and, if wanted,
wherever one track follows another without overlapping it. There the
track before is heard out, the output is started again at the new rate,
and the next begins; tracks of one rate still join without a gap. A
track that comes in under the one before it plays at the rate that one
has. An output that cannot be had at the rate stays at its own, and
only outputs that really change rate are asked: not ALSA's converting
front ends, nor Android's own outputs.

How much the device takes at a time can be set in milliseconds; more
lets the processor sleep longer. PipeWire runs every program's audio at
the smallest size any of them asks for, so the setting tells only when
nothing else wants less.

The device is opened in whatever format it wants; conversion to 16- or
32-bit integers is done by hand-written AVX2 and NEON kernels
(`kernels.rs`). If the device goes away, playback stays where it is and
resumes by itself when there is a device again; if its sample rate
changes, the engine rebuilds for the new rate from where the listener
was. The position reported is what is being heard: what has left the
buffer, less the device's own latency.

## What a program sees

```rust
let player = Player::new(Box::new(DeviceOutput::open_default()?), PlayerOptions::default())?;
player.set_queue(vec![QueueItem::file(1, "a.flac"), QueueItem::file(2, "b.opus")], 0, 0);
for event in player.events() { /* Started, NowPlaying, Ended, TrackError, Buffering, ... */ }
```

* `Player` (`player.rs`): `set_queue`, `append`, `jump`, `next`, `seek`,
  `pause`, `resume`, `stop`, `set_fades`, `set_leveling`, `set_analysis`,
  `position`, `stats`, and a channel of `PlayerEvent`s.
* `QueueItem`: an id of the caller's, a way to open the track (`file`,
  `bytes`, or any closure that returns a `PcmSource`), and optionally its
  analysis, album tags and loudness facts.
* `Analyzer` (`analyzer.rs`): `submit`, `cancel`, `hold_background`, and a
  channel of results.
* Errors (`error.rs`) carry a kind (`NotFound`, `Io`, `Unsupported`,
  `Damaged`, `CannotSeek`, `Output`) for a program to act on and a message
  for a person to read.

All commands return at once; the engine thread carries them out and
reports through events. Events about a moment in the audio (a track
starting, ending, the queue running out) are sent when the listener gets
to that moment, which is up to a second after the engine rendered it;
tracks the engine had rendered ahead and a seek or skip then threw away
are not reported.

## Processor-specific code

The hot loops are written by hand for AVX2 (chosen when the program
starts) and NEON, with plain code as the reference: the stretcher's phase
arithmetic and windowing (`sweeter/render/simd.rs`), peak finding and
sample conversion (`kernels.rs`). Every wide form gives the same bits as
the plain one, and tests compare them, so which one runs never shows in
the audio. ARM builds are tested under emulation (`tools/test-arm.sh`);
they have not been timed on a real device.

## Building

| Feature | Default | What it adds |
| --- | --- | --- |
| `device` | on | Output to the system's audio device (cpal). Off for a build that only renders or is given its own output |
| `net` | on | The fetcher and adaptive streams (reqwest, tokio, rustls with aws-lc: needs a C compiler and cmake) |
| `http3` | on | HTTP/3 with servers that offer it (quinn). Needs `--cfg reqwest_unstable`, which `.cargo/config.toml` sets; a project that builds the engine as a dependency sets it too or turns the feature off |
| `opus` | on | Opus, with the reference C library built from source (needs a C compiler and cmake) |
| `mp3`, `aac`, `alac`, `vorbis`, `matroska`, `more-formats` | on | Those formats. FLAC, Ogg and WAV are always there |
| `fdk-aac` | off | HE-AAC (v1 and v2) and AAC in 6.1 and 7.1, with Fraunhofer's FDK library built from the source in `vendor/` (needs a C++ compiler). Its licence is its own and grants no patent rights: read the top of `THIRD-PARTY.md` before shipping a build with it |
| `fast-stretch` | off | The time stretcher in single precision: faster, a less close match to Plexamp's |
| `dev-reference-vocal` | off | Development only: the vocal network with parameters read from a file that is not part of the project |

`cargo build --release` is for everyday work. `cargo build --profile ship`
optimises across the whole program: the same output to the last bit, the
same speed, and about a fifth smaller (the player tool is 5.1 MB
stripped; 6.3 MB with FDK, 4.1 MB with only FLAC, Opus and WAV). A
third of that is the FFT library.

It is developed and tested on x86-64 Linux, tested for 64-bit ARM under
emulation, and builds for Windows, for Android 8.0 and later on three
processors, and (the engine's own code) for macOS and iOS; on those it
has not been run. The licences of everything it is built from are in
`THIRD-PARTY.md`. Two things are built from copies kept in `vendor/` (see
`vendor/README.md`): the Rust AAC decoder, with one change, and the
decoder half of FDK, unchanged. They are ordinary path dependencies, so
a project that builds the engine as its own dependency gets them too.

### The shared library

`capi/` builds the engine as `librustyamp.so` with a C interface, for
programs not written in Rust: commands and events as JSON, plain calls
for position and volume. Its documentation is at the top of
`capi/src/lib.rs`. It analyses the tracks it is handed by itself, so
fades work without the program doing anything. `tools/build-portable.sh`
builds it against glibc 2.31 so that it loads on systems older than the
build machine.

## Known gaps

* Without `fdk-aac`, which is how it builds by default: HE-AAC plays without its upper half
  (nothing above about 11 kHz) when the file does not announce it, and is
  refused when it does; AAC in 6.1 or 7.1 is refused.
* HE-AAC files from Apple's encoder state a lead-in that leaves out the
  decoder's own delay; those start 22 ms late and lose their last 22 ms.
  No such file has been tried: the test files come from FDK's encoder,
  whose figures match what is decoded.
* xHE-AAC (USAC) is passed to FDK, which says it decodes it; no file of
  that kind has been tried.
* AAC in its own framing (`.aac`) has no index: its length is an estimate
  until it has played through, and a seek reads from the start.
* Opus in WebM or Matroska has no known length up front (the file does
  not say it exactly); it plays and seeks exactly all the same.
* A fragmented MP4 file that does not state its length has none while it
  is still arriving; once it is all there its fragments are added up.
* Nothing has been judged by ear in a controlled way yet, and the device
  output has been exercised on one machine only.
* The time stretcher in single precision (`fast-stretch`) has not been
  timed on real ARM hardware.
* Thread priorities are set on Linux, macOS and Windows; the code for the
  last two compiles and has never run.
