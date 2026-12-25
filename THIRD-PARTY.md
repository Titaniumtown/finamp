# Third-party code

What RustyAmp is built from, besides itself (MPL-2.0). Written by `tools/licences.py`; do not edit.

With one exception, every licence here is either permissive (keep the notice) or the MPL-2.0, which
RustyAmp is under too.

The exception is the decoder for HE-AAC and for AAC in 6.1 and 7.1: Fraunhofer's FDK AAC library, built
from the unchanged source in `vendor/fdk-aac-decoder/fdk` only when the `fdk-aac` feature is turned on;
it is off by default, and a build without it contains none of it. Its licence (`vendor/fdk-aac-decoder/fdk/NOTICE`) allows use and redistribution, in source
or built, without fees, on these conditions:

* the full licence text goes with the source, and with anything built from it, in its documentation;
* whoever is given something built from it can have the library's source, free of charge;
* a changed copy says that it is changed, when, and calls itself a third-party modified version;
* Fraunhofer's name is not used to promote what is built with it.

It grants **no patent licence**: it says the software may only be used where the patents on AAC are
licensed, which is for whoever ships it to see to. For that reason some distributors (Debian, Fedora)
do not class it as free software. Without it HE-AAC plays without the upper half of its spectrum or is
refused, and AAC in 6.1 or 7.1 does not play.

The Opus decoder is the reference C library (BSD-3-Clause), built from the source that `opusic-sys` carries.
On Linux the audio device is reached through the system's ALSA library (LGPL-2.1), linked at run time, not built in.

## On Linux

59 crates.

| Licence | Crates |
| --- | --- |
| MIT OR Apache-2.0 | audioadapter 5.0.0, audioadapter-buffers 5.2.0, audioadapter-sample 5.2.0, bitflags 2.13.2, cfg-if 1.0.5, dasp_frame 0.11.0, dasp_sample 0.11.0, itoa 1.0.19, lazy_static 1.5.1, libc 0.2.192, log 0.4.35, num-complex 0.4.6, num-integer 0.1.47, num-traits 0.2.19, primal-check 0.3.4, proc-macro2 1.0.107, quote 1.0.47, regex-lite 0.1.9, rtrb 0.4.1, rubato 5.1.1, rustfft 6.4.1, serde_core 1.0.230, serde_json 1.0.157, smallvec 1.16.7, strength_reduce 0.2.4, syn 2.0.119, transpose 0.2.3 |
| MPL-2.0 | symphonia 0.6.1, symphonia-bundle-flac 0.6.1, symphonia-bundle-mp3 0.6.1, symphonia-codec-aac 0.6.1, symphonia-codec-adpcm 0.6.1, symphonia-codec-alac 0.6.1, symphonia-codec-pcm 0.6.1, symphonia-codec-vorbis 0.6.1, symphonia-common 0.6.1, symphonia-core 0.6.1, symphonia-format-caf 0.6.1, symphonia-format-isomp4 0.6.1, symphonia-format-mkv 0.6.1, symphonia-format-ogg 0.6.1, symphonia-format-riff 0.6.1, symphonia-metadata 0.6.1 |
| MIT | alsa-sys 0.4.0, ebur128 0.1.11, extended 0.1.0, realfft 3.5.1, windowfunctions 0.1.1, zmij 1.0.23 |
| (MIT OR Apache-2.0) AND Unicode-3.0 | unicode-ident 1.0.27 |
| 0BSD OR Apache-2.0 | audio-codec-algorithms 0.8.1 |
| Apache-2.0 | cpal 0.18.2 |
| Apache-2.0/MIT | alsa 0.11.0 |
| BSD-3-Clause | opusic-sys 0.7.9 |
| Fraunhofer FDK AAC licence (`vendor/fdk-aac-decoder/fdk/NOTICE`); only with the `fdk-aac` feature | rustyamp-fdk-aac 0.1.0 |
| MIT/Apache-2.0 | bitflags 1.3.2 |
| Unlicense OR MIT | memchr 2.8.4 |
| Zlib OR Apache-2.0 OR MIT | bytemuck 1.25.2 |
| Zlib OR MIT OR Apache-2.0 | visibility 0.1.1 |

## In addition on other systems (Android, Apple, Windows)

66 crates.

| Licence | Crates |
| --- | --- |
| MIT OR Apache-2.0 | android_system_properties 0.1.7, bumpalo 3.20.4, futures-core 0.3.34, futures-task 0.3.34, futures-util 0.3.34, hashbrown 0.17.2, jni 0.22.5, jni-macros 0.22.5, jni-sys 0.3.1, jni-sys 0.4.1, jni-sys-macros 0.4.1, js-sys 0.3.107, ndk 0.9.0, ndk-context 0.1.1, ndk-sys 0.6.0+11769913, num-derive 0.4.2, proc-macro-crate 3.5.0, rustversion 1.0.23, serde 1.0.230, serde_derive 1.0.230, simdutf8 0.1.5, syn 3.0.10, thiserror 1.0.69, thiserror 2.0.24, thiserror-impl 1.0.69, thiserror-impl 2.0.24, toml_datetime 1.1.3+spec-1.1.0, toml_edit 0.25.22+spec-1.1.0, toml_parser 1.1.7+spec-1.1.0, wasm-bindgen 0.2.130, wasm-bindgen-macro 0.2.130, wasm-bindgen-macro-support 0.2.130, wasm-bindgen-shared 0.2.130, web-sys 0.3.107, windows 0.62.2, windows-collections 0.3.2, windows-core 0.62.2, windows-future 0.3.2, windows-implement 0.60.2, windows-interface 0.59.3, windows-link 0.100.0, windows-link 0.2.1, windows-numerics 0.3.1, windows-result 0.4.1, windows-strings 0.5.1, windows-threading 0.2.1 |
| MIT | block2 0.6.2, objc2 0.6.5, objc2-encode 4.1.0, objc2-foundation 0.3.2, slab 0.4.12, winnow 1.0.5 |
| Zlib OR Apache-2.0 OR MIT | dispatch2 0.3.1, objc2-audio-toolbox 0.3.2, objc2-avf-audio 0.3.2, objc2-core-audio 0.3.2, objc2-core-audio-types 0.3.2, objc2-core-foundation 0.3.2 |
| Apache-2.0 OR MIT | equivalent 1.0.3, indexmap 2.15.0, pin-project-lite 0.2.19, simd_cesu8 1.2.1 |
| BSD-3-Clause OR MIT OR Apache-2.0 | num_enum 0.7.6, num_enum_derive 0.7.6 |
| BSD-2-Clause OR MIT OR Apache-2.0 | mach2 0.6.0 |
| MIT/Apache-2.0 | coreaudio-rs 0.14.2 |
