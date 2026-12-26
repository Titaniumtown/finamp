# Copies of dependencies kept here

Crates the engine builds from a copy kept here, in place of one from
crates.io. They are ordinary path dependencies in the engine's
`Cargo.toml`, so they are also what is built when another project (Finamp)
builds the engine as its own dependency. Each keeps its own licence.

| Folder | What it is | Why it is here |
| --- | --- | --- |
| `cpal` | The audio device library, 0.18.2 (Apache-2.0), with one addition | Lets the sound system wake less often while nobody looks |
| `symphonia-codec-aac` | Symphonia's AAC decoder, 0.6.1 (MPL-2.0), with one change | Decodes up to eight channels, where the original refuses more than two |
| `fdk-aac-decoder` | The decoder half of Fraunhofer's FDK AAC library, 3.0.0 (its own licence, `fdk/NOTICE`), with a build script and declarations of ours | For HE-AAC and for AAC in 6.1 and 7.1. The crate that builds it carries an older copy, builds the encoder too, and does not build for Android |

## cpal

Every change is marked with a comment that starts `RustyAmp:`. There is
one: a PipeWire stream can be asked to take more or less audio at a time
while it plays (`Stream::set_latency`). The examples and what only they
need are left out.

To move to a newer release: copy the new release's `src`, `build.rs` and
`Cargo.toml` over it and make the marked changes again.

## symphonia-codec-aac

Every change is marked with a comment that starts `RustyAmp:`. Because
the crate is not taken through Symphonia's own `aac` feature, the engine
adds its decoder and its reader for `.aac` files to Symphonia's lists
itself, in `src/decode/registry.rs`.

To move to a newer release: copy the new release over it and make the
marked changes again (`grep -rn "RustyAmp:" vendor/symphonia-codec-aac`).

## fdk-aac-decoder

`fdk/` is the library's source **unchanged**: the nine parts the decoder
is made of, from release 3.0.0 of the stand-alone distribution
(github.com/mstorsjo/fdk-aac, tag `v3.0.0`, commit `a68a51aa`; decoder
library 3.2.0), without the encoders, the documentation and the tools.
Keep it unchanged: the library's licence asks a changed copy to say so
and to go by another name. Use the newest release: this is C++ that reads
files from anywhere, and releases carry fixes for files made to break it.

Around it, ours:

* `build.rs` compiles it with no C++ runtime (it uses none) and leaves
  the time of the build out of it, so that the same source gives the same
  bytes.
* `src/lib.rs` declares the dozen functions and types the engine uses.

The licence allows use and redistribution on conditions, and grants no
patent licence: see the top of `THIRD-PARTY.md`. The engine builds
without it unless the `fdk-aac` feature is turned on; it is off by default.

To move to a newer release: replace the nine folders in `fdk/` (they are
under `cpp/` in the distribution) and its `NOTICE`, and check
`src/lib.rs` against `fdk/libAACdec/include/aacdecoder_lib.h` and
`fdk/libSYS/include/FDK_audio.h`: the fields of `CStreamInfo` and the
value of `FDK_MODULE_LAST` above all, which the library writes by.
