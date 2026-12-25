#!/usr/bin/env python3
"""How good is the sample rate converter?

Plays test tones through the engine's converter and, for comparison,
through ffmpeg's two (SoX's at its highest setting, and ffmpeg's own
default), and measures for each change of rate:

  response   the level of tones up to the edge of hearing, which should
             all come out as they went in (0 dB);
  rejection  the level of tones that cannot exist at the new rate, which
             should vanish rather than fold back as other tones;
  purity     everything in the output that is not the tone put in:
             images, folded tones and noise together.

  resample.py ENGINE_FOLDER SCRATCH_FOLDER
"""
import os
import subprocess
import sys
import wave

import numpy as np

engine, tmp = sys.argv[1:3]
os.makedirs(tmp, exist_ok=True)
TONE, GAP, FADE = 1.5, 0.25, 0.02
WINDOW = 32768


def tones_file(path, rate, freqs, level_db=-6.0):
    """A 24-bit stereo WAV with each tone in turn."""
    amp = 10 ** (level_db / 20)
    parts = []
    for f in freqs:
        n = int(TONE * rate)
        t = np.arange(n) / rate
        x = amp * np.sin(2 * np.pi * f * t)
        k = int(FADE * rate)
        ramp = 0.5 - 0.5 * np.cos(np.pi * np.arange(k) / k)
        x[:k] *= ramp
        x[-k:] *= ramp[::-1]
        parts += [x, np.zeros(int(GAP * rate))]
    mono = np.concatenate(parts)
    # Dither is left out: the converters' own errors are what is measured.
    ints = np.round(mono * (2 ** 23 - 1)).astype(np.int32)
    stereo = np.repeat(ints[:, None], 2, axis=1)
    raw = (stereo.astype("<i4").view(np.uint8).reshape(-1, 4)[:, :3]).tobytes()
    with wave.open(path, "wb") as w:
        w.setnchannels(2)
        w.setsampwidth(3)
        w.setframerate(rate)
        w.writeframes(raw)


def ours(src, rate):
    out = src + f".ours.{rate}.f32"
    subprocess.run([os.path.join(engine, "rustyamp-decode"), src, "--out", out, "--rate", str(rate)],
                   check=True, stdout=subprocess.DEVNULL)
    return np.fromfile(out, dtype="<f4").reshape(-1, 2)[:, 0].astype(np.float64)


def ffmpeg(src, rate, how):
    out = src + f".{how.split('=')[-1].split(':')[0]}.{rate}.f32"
    subprocess.run(["ffmpeg", "-v", "error", "-y", "-i", src, "-af", f"aresample={rate}:{how}",
                    "-f", "f32le", "-c:a", "pcm_f32le", out], check=True)
    return np.fromfile(out, dtype="<f4").reshape(-1, 2)[:, 0].astype(np.float64)


def segment(x, rate, index):
    """The middle of tone number `index`."""
    centre = int((index * (TONE + GAP) + TONE / 2) * rate)
    return x[centre - WINDOW // 2:centre + WINDOW // 2]


def spectrum(piece):
    window = np.kaiser(len(piece), 38)
    return np.abs(np.fft.rfft(piece * window)) ** 2, np.sum(window ** 2)


def level_db(piece):
    return 10 * np.log10(np.mean(piece ** 2) * 2 + 1e-30)


def purity_db(piece, rate, f):
    """Everything but the tone, against the tone."""
    power, _ = spectrum(piece)
    k = int(round(f * len(piece) / rate))
    near = slice(max(k - 80, 0), k + 81)
    tone = power[near].sum()
    rest = power[80:].sum() - (power[near].sum() if k - 80 >= 80 else power[max(k - 80, 80):k + 81].sum())
    return 10 * np.log10(max(rest, 1e-300) / tone)


CONVERTERS = [
    ("engine", ours),
    ("SoX, highest", lambda s, r: ffmpeg(s, r, "resampler=soxr:precision=28")),
    ("ffmpeg default", lambda s, r: ffmpeg(s, r, "resampler=swr")),
]
CASES = [(44100, 48000), (48000, 44100), (96000, 48000), (96000, 44100), (44100, 96000), (88200, 44100)]
IN_DB = -6.0

for src_rate, dst_rate in CASES:
    edge = min(src_rate, dst_rate) / 2
    kept = [1000, 10000, 16000, 18000, 19000, 20000, 20500, 21000, 21500]
    kept = [f for f in kept if f < edge - 400]
    gone = [f for f in (edge + 400, edge + 1000, edge + 2000, edge + 6000, edge + 12000) if f < src_rate / 2 - 300]
    src = os.path.join(tmp, f"tones.{src_rate}.{dst_rate}.wav")
    tones_file(src, src_rate, kept + gone)
    print(f"\n{src_rate} Hz to {dst_rate} Hz")
    head = "".join(f"{f / 1000:>7.1f}k" for f in kept) + "  |" + "".join(f"{f / 1000:>7.1f}k" for f in gone)
    print(f"{'':<16}{'response, dB':<{8 * len(kept)}}  | {'rejection, dB' if gone else ''}")
    print(f"{'':<16}{head}   purity at 1k, 10k, {kept[-1] / 1000:.1f}k")
    for name, convert in CONVERTERS:
        try:
            x = convert(src, dst_rate)
        except (subprocess.CalledProcessError, OSError):
            print(f"{name:<16}not available")
            continue
        row = ""
        for i, f in enumerate(kept):
            row += f"{level_db(segment(x, dst_rate, i)) - IN_DB:>8.2f}"
        row += "  |"
        for i, f in enumerate(gone):
            row += f"{level_db(segment(x, dst_rate, len(kept) + i)) - IN_DB:>8.0f}"
        pure = [purity_db(segment(x, dst_rate, kept.index(f)), dst_rate, f) for f in (1000, 10000, kept[-1])]
        print(f"{name:<16}{row}   " + " ".join(f"{p:>7.0f}" for p in pure))
