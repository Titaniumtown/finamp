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

195 crates.

| Licence | Crates |
| --- | --- |
| MIT OR Apache-2.0 | async-compression 0.4.55, audioadapter 5.0.0, audioadapter-buffers 5.2.0, audioadapter-sample 5.2.0, base64 0.23.1, bitflags 2.13.2, block-buffer 0.12.3, cfg-if 1.0.5, chacha20 0.10.2, compression-codecs 0.4.50, compression-core 0.4.34, cpufeatures 0.3.2, crc32fast 1.5.6, crypto-common 0.2.2, dasp_frame 0.11.0, dasp_sample 0.11.0, digest 0.11.3, displaydoc 0.2.7, errno 0.3.15, flate2 1.1.11, form_urlencoded 1.2.3, futures 0.3.34, futures-channel 0.3.34, futures-core 0.3.34, futures-executor 0.3.34, futures-io 0.3.34, futures-macro 0.3.34, futures-sink 0.3.34, futures-task 0.3.34, futures-util 0.3.34, getrandom 0.2.17, getrandom 0.4.4, hashbrown 0.17.2, http 1.6.0, httparse 1.10.1, hybrid-array 0.4.16, idna 1.1.0, ipnet 2.12.3, itoa 1.0.19, lazy_static 1.5.1, libc 0.2.192, log 0.4.35, num-complex 0.4.6, num-integer 0.1.47, num-traits 0.2.19, once_cell 1.21.4, openssl-probe 0.2.2, percent-encoding 2.3.2, primal-check 0.3.4, proc-macro2 1.0.107, quinn 0.11.12, quinn-proto 0.11.19, quinn-udp 0.5.16, quote 1.0.47, rand 0.10.5, rand_core 0.10.1, rand_pcg 0.10.3, regex-lite 0.1.9, reqwest 0.13.5, rtrb 0.4.1, rubato 5.1.1, rustfft 6.4.1, rustls-pki-types 1.16.0, rustls-platform-verifier 0.7.1, serde 1.0.230, serde_core 1.0.230, serde_json 1.0.157, sha1 0.11.0, smallvec 1.16.7, socket2 0.6.7, stable_deref_trait 1.2.1, strength_reduce 0.2.4, syn 2.0.119, syn 3.0.10, thiserror 2.0.24, thiserror-impl 2.0.24, tokio-rustls 0.26.6, transpose 0.2.3, tungstenite 0.30.0, typenum 1.20.1, url 2.5.9 |
| MIT | alsa-sys 0.4.0, bytes 1.12.2, cookie-factory 0.3.3, data-encoding 2.11.1, ebur128 0.1.11, extended 0.1.0, h2 0.4.21, h3 0.0.8, h3-quinn 0.0.10, http-body 1.1.0, http-body-util 0.1.5, hyper 1.13.1, hyper-util 0.1.22, libspa 0.10.1, libspa-sys 0.10.1, mio 1.2.6, nom 8.0.0, pipewire 0.10.1, pipewire-sys 0.10.1, realfft 3.5.1, simd-adler32 0.3.10, slab 0.4.12, synstructure 0.14.0, tokio 1.55.0, tokio-macros 2.7.2, tokio-tungstenite 0.30.0, tokio-util 0.7.20, tower 0.5.3, tower-http 0.6.11, tower-layer 0.3.3, tower-service 0.3.3, tracing 0.1.45, tracing-core 0.1.37, try-lock 0.2.5, want 0.3.2, windowfunctions 0.1.1, zmij 1.0.23 |
| Unicode-3.0 | icu_collections 2.4.0, icu_locale_core 2.4.0, icu_normalizer 2.4.0, icu_normalizer_data 2.4.0, icu_properties 2.4.0, icu_properties_data 2.4.0, icu_provider 2.4.0, litemap 0.8.3, potential_utf 0.1.6, tinystr 0.8.5, writeable 0.6.4, yoke 0.8.4, yoke-derive 0.8.4, zerofrom 0.1.8, zerofrom-derive 0.1.8, zerotrie 0.2.5, zerovec 0.11.9, zerovec-derive 0.11.7 |
| MPL-2.0 | symphonia 0.6.1, symphonia-bundle-flac 0.6.1, symphonia-bundle-mp3 0.6.1, symphonia-codec-aac 0.6.1, symphonia-codec-adpcm 0.6.1, symphonia-codec-alac 0.6.1, symphonia-codec-pcm 0.6.1, symphonia-codec-vorbis 0.6.1, symphonia-common 0.6.1, symphonia-core 0.6.1, symphonia-format-caf 0.6.1, symphonia-format-isomp4 0.6.1, symphonia-format-mkv 0.6.1, symphonia-format-ogg 0.6.1, symphonia-format-riff 0.6.1, symphonia-metadata 0.6.1 |
| Apache-2.0 OR MIT | atomic-waker 1.1.2, const-oid 0.10.3, equivalent 1.0.3, fastrand 2.5.0, idna_adapter 1.2.2, indexmap 2.15.0, pin-project-lite 0.2.19, rustc-hash 2.1.5, utf8_iter 1.1.0, utf_types 1.0.0, zeroize 1.9.2 |
| BSD-3-Clause | alloc-no-stdlib 3.0.0, alloc-stdlib 0.3.0, opusic-sys 0.7.9, subtle 2.6.1 |
| Apache-2.0 OR ISC OR MIT | hyper-rustls 0.27.11, rustls 0.23.49, rustls-native-certs 0.8.5 |
| Apache-2.0 | cpal 0.18.2, sync_wrapper 1.0.3 |
| Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | linux-raw-sys 0.12.1, rustix 1.1.7 |
| ISC | rustls-webpki 0.103.17, untrusted 0.9.0 |
| Zlib OR Apache-2.0 OR MIT | bytemuck 1.25.2, tinyvec 1.13.3 |
| (MIT OR Apache-2.0) AND Unicode-3.0 | unicode-ident 1.0.27 |
| 0BSD OR Apache-2.0 | audio-codec-algorithms 0.8.1 |
| 0BSD OR MIT OR Apache-2.0 | adler2 2.0.1 |
| Apache-2.0 / MIT | fnv 1.0.7 |
| Apache-2.0 AND ISC | ring 0.17.14 |
| Apache-2.0/MIT | alsa 0.11.0 |
| BSD-3-Clause AND MIT | brotli 9.1.6 |
| BSD-3-Clause/MIT | brotli-decompressor 6.4.2 |
| Fraunhofer FDK AAC licence (`vendor/fdk-aac-decoder/fdk/NOTICE`); only with the `fdk-aac` feature | rustyamp-fdk-aac 0.1.0 |
| ISC AND (Apache-2.0 OR ISC) | aws-lc-rs 1.20.0 |
| ISC AND (Apache-2.0 OR ISC) AND Apache-2.0 AND MIT AND BSD-3-Clause AND (Apache-2.0 OR ISC OR MIT) AND (Apache-2.0 OR ISC OR MIT-0) | aws-lc-sys 0.48.0 |
| MIT OR Apache-2.0 OR Zlib | lru-slab 0.1.3 |
| MIT OR Zlib OR Apache-2.0 | miniz_oxide 0.9.1 |
| MIT/Apache-2.0 | bitflags 1.3.2 |
| Unlicense OR MIT | memchr 2.8.4 |
| Zlib | zlib-rs 0.6.10 |
| Zlib OR MIT OR Apache-2.0 | visibility 0.1.1 |

## In addition on other systems (Android, Apple, Windows)

82 crates.

| Licence | Crates |
| --- | --- |
| MIT OR Apache-2.0 | android_system_properties 0.1.7, bumpalo 3.20.4, core-foundation 0.10.1, core-foundation-sys 0.8.7, jni 0.22.5, jni-macros 0.22.5, jni-sys 0.3.1, jni-sys 0.4.1, jni-sys-macros 0.4.1, js-sys 0.3.107, ndk 0.9.0, ndk-context 0.1.1, ndk-sys 0.6.0+11769913, num-derive 0.4.2, proc-macro-crate 3.5.0, rustls-platform-verifier-android 0.2.0, rustversion 1.0.23, security-framework 3.7.0, security-framework-sys 2.17.0, serde_derive 1.0.230, simdutf8 0.1.5, system-configuration 0.8.0, system-configuration-sys 0.6.0, thiserror 1.0.69, thiserror-impl 1.0.69, toml_datetime 1.1.3+spec-1.1.0, toml_edit 0.25.22+spec-1.1.0, toml_parser 1.1.7+spec-1.1.0, wasm-bindgen 0.2.130, wasm-bindgen-futures 0.4.80, wasm-bindgen-macro 0.2.130, wasm-bindgen-macro-support 0.2.130, wasm-bindgen-shared 0.2.130, web-sys 0.3.107, web-time 1.1.0, windows 0.62.2, windows-collections 0.3.2, windows-core 0.62.2, windows-future 0.3.2, windows-implement 0.60.2, windows-interface 0.59.3, windows-link 0.100.0, windows-link 0.101.0, windows-link 0.2.1, windows-numerics 0.3.1, windows-registry 0.101.0, windows-result 0.101.0, windows-result 0.4.1, windows-strings 0.101.0, windows-strings 0.5.1, windows-sys 0.52.0, windows-sys 0.61.2, windows-targets 0.52.6, windows-threading 0.2.1, windows_aarch64_gnullvm 0.52.6, windows_aarch64_msvc 0.52.6, windows_i686_gnu 0.52.6, windows_i686_gnullvm 0.52.6, windows_i686_msvc 0.52.6, windows_x86_64_gnu 0.52.6, windows_x86_64_gnullvm 0.52.6, windows_x86_64_msvc 0.52.6 |
| MIT | block2 0.6.2, objc2 0.6.5, objc2-encode 4.1.0, objc2-foundation 0.3.2, schannel 0.1.31, winnow 1.0.5 |
| Zlib OR Apache-2.0 OR MIT | dispatch2 0.3.1, objc2-audio-toolbox 0.3.2, objc2-avf-audio 0.3.2, objc2-core-audio 0.3.2, objc2-core-audio-types 0.3.2, objc2-core-foundation 0.3.2 |
| BSD-3-Clause OR MIT OR Apache-2.0 | num_enum 0.7.6, num_enum_derive 0.7.6 |
| Apache-2.0 OR MIT | simd_cesu8 1.2.1 |
| Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | wasi 0.11.1+wasi-snapshot-preview1 |
| BSD-2-Clause OR MIT OR Apache-2.0 | mach2 0.6.0 |
| CDLA-Permissive-2.0 | webpki-root-certs 1.0.12 |
| MIT OR Apache-2.0 OR LGPL-2.1-or-later | r-efi 7.2.0 |
| MIT/Apache-2.0 | coreaudio-rs 0.14.2 |
