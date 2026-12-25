"""Checks the engine's decoding against ffmpeg.

Takes lossless tracks, makes Opus, MP3, AAC and Vorbis copies of them, and
compares what `rustyamp-decode` gives with what ffmpeg gives: the audio
itself, its exact length, where a seek lands, the tags, and the processor
time used.

It also checks gapless joins: a stretch of music is cut in two at an odd
sample, each half is encoded on its own in every format, and the two
decoded halves put end to end are compared with the uncut original.

  check.py [quick|full]

Environment: DECODE_TRACKS (folder of .flac files), DECODE_TMP (work
folder), DECODE_ENGINE (the rustyamp-decode binary).
"""
import json, os, random, subprocess, sys, zlib
import numpy as np

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.normpath(os.path.join(HERE, "..", ".."))
TRACKS = os.environ.get("DECODE_TRACKS", os.path.join(ROOT, "..", "music-work", "tracks"))
TMP = os.environ.get("DECODE_TMP", os.path.join(ROOT, "..", "music-work", "decode-tmp"))
ENGINE = os.environ.get("DECODE_ENGINE", os.path.join(ROOT, "target", "release", "rustyamp-decode"))

MODE = sys.argv[1] if len(sys.argv) > 1 else "quick"
COUNT = {"quick": 8, "full": 60}[MODE]
SEEKS = {"quick": 6, "full": 10}[MODE]
JOINS = {"quick": 3, "full": 10}[MODE]

# What counts as a pass.
LIMITS = {
    "opus_db": -90.0,       # against ffmpeg running the same Opus library
    "opus_seek_db": -90.0,  # a seek against decoding straight through
    "lossy_db": -90.0,      # MP3, AAC and Vorbis against ffmpeg's own decoders
    # AAC through the FDK library, which gives 16 bits: seven or eight
    # channels of that folded down, against ffmpeg's floating point.
    "fdk_db": -65.0,
    # HE-AAC against ffmpeg's decoder. The coded band has to match; the
    # rebuilt upper band is partly noise that each decoder makes its own
    # way, so there only the level is compared.
    "he_low_db": -50.0,
    "he_top_db": 3.0,
    # Gapless joins. The error in the 50 ms around the join, against the
    # error over the whole stretch (which is the codec's own): how much
    # worse the join may be than the codec is anyway.
    "join_over_body_db": 12.0,
}

os.makedirs(TMP, exist_ok=True)


def run(cmd, **kw):
    return subprocess.run(cmd, check=True, capture_output=True, **kw)


def ours(path, out=None, *extra):
    cmd = [ENGINE, path] + (["--out", out] if out else []) + [str(x) for x in extra]
    return json.loads(run(cmd).stdout)


def reference(path, out, opus=False):
    """ffmpeg's decode as stereo float at the file's own rate."""
    if os.path.exists(out):
        return
    # Asked for float: by default ffmpeg takes 16-bit from the library, clipped.
    pre = ["-c:a", "libopus", "-request_sample_fmt", "flt"] if opus else []
    run(["ffmpeg", "-v", "error", "-y"] + pre + ["-i", path, "-map", "0:a:0", "-f", "f32le", out + ".part"])
    os.replace(out + ".part", out)


def load(path):
    return np.memmap(path, dtype="<f4", mode="r") if os.path.getsize(path) else np.zeros(0, "<f4")


def db(a, b):
    """The difference between two signals relative to the second, in dB."""
    n = min(len(a), len(b))
    if n == 0:
        return -200.0
    d = np.asarray(a[:n], np.float64) - np.asarray(b[:n], np.float64)
    ref = float(np.sqrt(np.mean(np.asarray(b[:n], np.float64) ** 2)))
    err = float(np.sqrt(np.mean(d ** 2)))
    if err == 0:
        return -200.0
    return 20 * np.log10(err / max(ref, 1e-9))


def probe(path):
    out = run(["ffprobe", "-v", "error", "-show_format", "-show_streams", "-of", "json", path]).stdout
    return json.loads(out)


def encode(src, dst, args):
    if not os.path.exists(dst):
        part = dst + ".part." + dst.rsplit(".", 1)[1]
        run(["ffmpeg", "-v", "error", "-y", "-i", src, "-map", "0:a:0", "-map_metadata", "0"] + args + [part])
        os.replace(part, dst)


def cpu_seconds(cmd, repeats=3):
    """The least processor time (user + system) the command took."""
    best = None
    for _ in range(repeats):
        pid = os.spawnvp(os.P_NOWAIT, cmd[0], cmd)
        _, status, usage = os.wait4(pid, 0)
        if status != 0:
            raise RuntimeError("failed: " + " ".join(cmd))
        t = usage.ru_utime + usage.ru_stime
        best = t if best is None else min(best, t)
    return best


def seek_points(total, rng):
    fixed = [0, 1, 4095, max(total - 24000, 0), max(total - 1, 0), total]
    return fixed + [rng.randrange(0, max(total, 1)) for _ in range(SEEKS)]


def check_seeks(path, straight, total, exact, extra=()):
    """Compares short decodes after a seek with the same span decoded straight through."""
    rng = random.Random(zlib.crc32(os.path.basename(path).encode()))
    worst, bad = -200.0, 0
    out = os.path.join(TMP, "seek.f32")
    for at in seek_points(total, rng):
        info = ours(path, out, "--seek", at, "--frames", 24000, *extra)
        want = straight[at * 2:(at + 24000) * 2]
        got = load(out)
        if len(got) != len(want):
            bad += 1
            continue
        if exact:
            if not np.array_equal(got, want):
                bad += 1
                worst = max(worst, db(got, want))
        else:
            level = db(got, want)
            if level > worst:
                worst = level
                check_seeks.worst_case = (level, os.path.basename(path), at)
    return worst, bad


check_seeks.worst_case = None


results = []


JOIN_FORMATS = (
    ("FLAC", "flac", ["-c:a", "flac"]),
    ("Opus", "opus", ["-c:a", "libopus", "-b:a", "128k"]),
    ("MP3", "mp3", ["-c:a", "libmp3lame", "-b:a", "192k"]),
    ("AAC", "m4a", ["-c:a", "aac", "-b:a", "192k"]),
    ("Vorbis", "ogg", ["-c:a", "libvorbis", "-q:a", "5"]),
)
joins = {}


def join_check(src, stem):
    """Cuts 20 s of `src` in two at an odd sample, encodes the halves
    separately, and compares their decodes put end to end with the uncut
    stretch."""
    whole = stem + ".join.wav"
    if not os.path.exists(whole):
        run(["ffmpeg", "-v", "error", "-y", "-ss", "30", "-t", "20", "-i", src,
             "-ar", "48000", "-ac", "2", "-c:a", "pcm_s16le", whole])
    info = ours(whole, whole + ".f32")
    original = np.array(load(whole + ".f32")).reshape(-1, 2)
    total = info["frames"]
    if total < 48000 * 5:
        return
    cut = total // 2 + 1771  # no codec's frame boundary
    parts = []
    for name, trim in (("a", f"atrim=end_sample={cut}"), ("b", f"atrim=start_sample={cut},asetpts=N/SR/TB")):
        part = f"{stem}.join.{name}.wav"
        if not os.path.exists(part):
            run(["ffmpeg", "-v", "error", "-y", "-i", whole, "-af", trim, "-c:a", "pcm_s16le", part])
        parts.append(part)
    signal = float((original.astype(np.float64) ** 2).mean()) + 1e-30
    for label, ext, args in JOIN_FORMATS:
        row = joins.setdefault(label, dict(n=0, length_bad=0, body=-200.0, join=-200.0))
        row["n"] += 1
        decoded = []
        for part in parts:
            enc = part[:-4] + "." + ext
            encode(part, enc, args)
            ours(enc, enc + ".f32")
            decoded.append(np.array(load(enc + ".f32")).reshape(-1, 2))
            os.remove(enc + ".f32")
        if len(decoded[0]) != cut or len(decoded[1]) != total - cut:
            row["length_bad"] += 1
            continue
        err = (np.concatenate(decoded).astype(np.float64) - original) ** 2
        near = err[cut - 2400:cut + 2400]
        row["body"] = max(row["body"], 10 * np.log10(err.mean() / signal + 1e-20))
        row["join"] = max(row["join"], 10 * np.log10(near.mean() / signal + 1e-20))
    os.remove(whole + ".f32")


LAYOUTS = {
    "3.0": "pan=3.0|FL=c0|FR=c1|FC=0.6*c0-0.4*c1",
    "quad": "pan=quad|FL=c0|FR=c1|BL=0.8*c1|BR=-0.7*c0",
    "5.1": "pan=5.1|FL=c0|FR=c1|FC=0.6*c0+0.4*c1|LFE=0.5*c0|BL=0.8*c1|BR=-0.7*c0",
    "6.1": "pan=6.1|FL=c0|FR=c1|FC=0.6*c0+0.4*c1|LFE=0.5*c0|BC=0.5*c1|SL=0.3*c0-0.5*c1|SR=0.9*c1",
    "7.1": "pan=7.1|FL=c0|FR=c1|FC=0.6*c0+0.4*c1|LFE=0.5*c0|BL=0.8*c1|BR=-0.7*c0|SL=0.3*c0-0.5*c1|SR=0.9*c1",
    "mono": "pan=mono|c0=0.5*c0+0.5*c1",
}
WIDE_FORMATS = (
    ("flac", ["-c:a", "flac"], False),
    ("opus", ["-c:a", "libopus", "-b:a", "256k"], True),
    ("ogg", ["-c:a", "libvorbis", "-q:a", "6"], True),
    # Without noise substitution: each decoder makes up its own noise for
    # that, so no two give the same samples.
    ("m4a", ["-c:a", "aac", "-b:a", "320k", "-aac_pns", "0"], True),
)
# What an AAC stream can be without describing its own layout, which is
# all the decoder takes.
AAC_LAYOUTS = ("3.0", "5.1", "mono", "6.1", "7.1")
# These two go through the FDK library.
AAC_FDK_LAYOUTS = ("6.1", "7.1")
wide = dict(n=0, lossless=-200.0, lossy=-200.0, fdk=-200.0, failed=[])


def downmix_check(src, stem):
    """Surround and mono versions of a stretch of `src`, folded down to
    stereo by the engine and by ffmpeg."""
    for layout, pan in LAYOUTS.items():
        wav = f"{stem}.wide.{layout}.wav"
        if not os.path.exists(wav):
            run(["ffmpeg", "-v", "error", "-y", "-ss", "30", "-t", "10", "-i", src, "-af", pan,
                 "-c:a", "pcm_s16le", wav])
        for ext, args, lossy in WIDE_FORMATS:
            if ext == "m4a" and layout not in AAC_LAYOUTS:
                continue
            path = f"{stem}.wide.{layout}.{ext}"
            try:
                encode(wav, path, args)
                pre = ["-c:a", "libopus", "-request_sample_fmt", "flt"] if ext == "opus" else []
                # ffmpeg turns mono down by 3 dB when making it stereo; a
                # player puts it on both sides as it is, and so do we.
                fold = ["-af", "pan=stereo|c0=c0|c1=c0"] if layout == "mono" else ["-ac", "2"]
                run(["ffmpeg", "-v", "error", "-y"] + pre + ["-i", path] + fold + ["-f", "f32le", path + ".ref"])
                ours(path, path + ".f32")
                ref, got = load(path + ".ref"), load(path + ".f32")
                level = db(got, ref) if len(got) == len(ref) and len(ref) else 0.0
                key = "lossy" if lossy else "lossless"
                if ext == "m4a" and layout in AAC_FDK_LAYOUTS:
                    key = "fdk"
                wide[key] = max(wide[key], level)
                wide["n"] += 1
                os.remove(path + ".f32")
                os.remove(path + ".ref")
            except subprocess.CalledProcessError as e:
                wide["failed"].append(f"{layout} {ext}: " + e.stderr.decode(errors="replace").strip()[-120:])


he = dict(n=0, skipped=None, bad=[], low=-200.0, top=0.0)


def band_db(x, lo, hi, rate):
    """The level of one channel of `x` (interleaved stereo) between two frequencies, in dB."""
    spectrum = np.fft.rfft(x[0::2].astype(np.float64))
    i, j = int(lo * len(x[0::2]) / rate), int(hi * len(x[0::2]) / rate)
    return 10 * np.log10(max(np.sum(np.abs(spectrum[i:j]) ** 2), 1e-30))


def he_check(src, stem):
    """HE-AAC, both versions, in MP4 and in its own framing: the full
    rate and length, the coded band as ffmpeg decodes it, and an upper
    band at the level of ffmpeg's."""
    tool = os.path.join(TMP, "fdkenc")
    here = os.path.dirname(os.path.abspath(__file__))
    if not os.path.exists(tool):
        made = subprocess.run(["gcc", "-O2", "-o", tool, os.path.join(here, "fdkenc.c"), "-lfdk-aac"], capture_output=True)
        if made.returncode != 0:
            he["skipped"] = "no libfdk-aac here to make the files with"
            return
    rate = 44100
    for name, kind, bits in (("HE-AAC", 5, 64000), ("HE-AAC v2", 29, 32000)):
        adts = f"{stem}.he{kind}.aac"
        mp4 = f"{stem}.he{kind}.m4a"
        try:
            pcm = run(["ffmpeg", "-v", "error", "-ss", "20", "-t", "30", "-i", src, "-f", "s16le", "-ac", "2",
                       "-ar", str(rate), "-"]).stdout
            coded = subprocess.run([tool, str(kind), str(bits), str(rate), "2", "2", "0"], input=pcm,
                                   capture_output=True, check=True).stdout
            open(adts, "wb").write(coded)
            run(["ffmpeg", "-v", "error", "-y", "-i", adts, "-c", "copy", mp4])
            for path in (mp4, adts):
                what = f"{name} in {'MP4' if path == mp4 else 'ADTS'}"
                run(["ffmpeg", "-v", "error", "-y", "-i", path, "-ac", "2", "-f", "f32le", path + ".ref"])
                info = ours(path, path + ".f32")
                ref, got = load(path + ".ref"), load(path + ".f32")
                he["n"] += 1
                problems = []
                if info["rate"] != rate:
                    problems.append(f"plays at {info['rate']} Hz")
                if len(got) != len(ref):
                    problems.append(f"length off by {len(got) // 2 - len(ref) // 2} frames")
                else:
                    n = min(len(got) // 2, 1 << 19) * 2
                    a, b = got[rate * 2:rate * 2 + n], ref[rate * 2:rate * 2 + n]
                    low = band_db(a - b, 20, 8000, rate) - band_db(b, 20, 8000, rate)
                    top = abs(band_db(a, 12000, 20000, rate) - band_db(b, 12000, 20000, rate))
                    he["low"], he["top"] = max(he["low"], low), max(he["top"], top)
                    if low > LIMITS["he_low_db"]:
                        problems.append(f"coded band {low:.1f} dB from ffmpeg")
                    if top > LIMITS["he_top_db"]:
                        problems.append(f"upper band {top:.1f} dB off ffmpeg's level")
                    # A seek here cannot give the samples of playing
                    # through (the noise differs), so only its length
                    # counts, and it is kept out of the least-exact note.
                    noted = check_seeks.worst_case
                    _, bad = check_seeks(path, got, len(got) // 2, exact=False)
                    check_seeks.worst_case = noted
                    if bad:
                        problems.append(f"{bad} seeks of the wrong length")
                if problems:
                    he["bad"].append(f"{what}: " + "; ".join(problems))
                os.remove(path + ".f32")
                os.remove(path + ".ref")
        except subprocess.CalledProcessError as e:
            he["bad"].append(f"{name}: " + (e.stderr or b"").decode(errors="replace").strip()[-160:])


def loudness_check(src):
    """The engine's loudness measurement against ffmpeg's EBU R128 meter."""
    said = subprocess.run(["ffmpeg", "-v", "info", "-nostats", "-i", src, "-map", "0:a:0", "-af", "ebur128=peak=sample",
                           "-f", "null", "-"], capture_output=True).stderr.decode(errors="replace")
    summary = said[said.rfind("Summary:"):]
    theirs = float(summary.split("I:")[1].split("LUFS")[0])
    their_peak = float(summary.split("Peak:")[1].split("dBFS")[0])
    mine = ours(src, None, "--loudness")
    loud["n"] += 1
    loud["lufs"] = max(loud["lufs"], abs(mine["loudness_lufs"] - theirs))
    loud["peak"] = max(loud["peak"], abs(20 * np.log10(mine["peak"]) - their_peak))


loud = dict(n=0, lufs=0.0, peak=0.0)


def ogg_crc(page):
    crc = 0
    for byte in page:
        crc ^= byte << 24
        for _ in range(8):
            crc = ((crc << 1) ^ 0x04C11DB7) & 0xFFFFFFFF if crc & 0x80000000 else (crc << 1) & 0xFFFFFFFF
    return crc


def unmark_ogg_pages(src, dst):
    """Rewrites an Ogg file so that every other page says it finishes no
    packet (position -1) although it does: a muxing fault found in real
    files, which other players take in their stride."""
    data = bytearray(open(src, "rb").read())
    at, index = 0, 0
    while at + 27 <= len(data) and data[at:at + 4] == b"OggS":
        segments = data[at + 26]
        size = 27 + segments + sum(data[at + 27:at + 27 + segments])
        last = data[at + 5] & 4
        if index >= 4 and index % 2 == 0 and not last:
            data[at + 6:at + 14] = (-1).to_bytes(8, "little", signed=True)
            data[at + 22:at + 26] = bytes(4)
            data[at + 22:at + 26] = ogg_crc(bytes(data[at:at + size])).to_bytes(4, "little")
        at += size
        index += 1
    open(dst, "wb").write(data)


ODD_FILES = (
    # (what, file ending, how ffmpeg makes it, lossless)
    ("FLAC in MP4 fragments", "frag.m4a",
     ["-c:a", "flac", "-f", "mp4", "-movflags", "+frag_keyframe+empty_moov+default_base_moof",
      "-frag_duration", "4000000"], True),
    ("MP3 without a length tag", "notag.mp3", ["-c:a", "libmp3lame", "-b:a", "160k", "-write_xing", "0"], False),
    ("Ogg pages without positions", "loose.ogg", ["-c:a", "libvorbis", "-q:a", "5"], False),
)
odd = dict(n=0, bad=[])


def odd_files_check(src, stem):
    """Files with faults or habits found in a real collection, which ffmpeg
    plays in full. Ours must give the same length and audio, and seek."""
    for what, ending, args, lossless in ODD_FILES:
        path = f"{stem}.odd.{ending}"
        try:
            if ending == "loose.ogg":
                plain = f"{stem}.odd.plain.ogg"
                encode(src, plain, args)
                if not os.path.exists(path):
                    unmark_ogg_pages(plain, path)
            else:
                encode(src, path, args)
            reference(path, path + ".ref")
            info = ours(path, path + ".f32")
            ref, got = load(path + ".ref"), load(path + ".f32")
            level = db(got, ref) if len(ref) else 0.0
            worst, bad = check_seeks(path, got, len(got) // 2, exact=lossless)
            limit = -200.0 if lossless else LIMITS["lossy_db"]
            problems = []
            if len(got) != len(ref):
                problems.append(f"length off by {len(got) // 2 - len(ref) // 2} frames")
            if level > limit:
                problems.append(f"{level:.1f} dB from ffmpeg")
            if bad or (not lossless and worst > LIMITS["lossy_db"]) or (lossless and worst > -200.0):
                problems.append(f"seeks: {bad} wrong, worst {worst:.1f} dB")
            # A file in fragments need not state its length (ffmpeg's do
            # not), but one that is stated has to be right.
            if lossless and info.get("declared_frames") not in (None, len(ref) // 2):
                problems.append(f"states {info.get('declared_frames')} frames, has {len(ref) // 2}")
            odd["n"] += 1
            if problems:
                odd["bad"].append(f"{what}: " + "; ".join(problems))
            os.remove(path + ".f32")
            os.remove(path + ".ref")
        except subprocess.CalledProcessError as e:
            odd["bad"].append(f"{what}: " + e.stderr.decode(errors="replace").strip()[-160:])


def report(ok, text):
    results.append(ok)
    print(("PASS  " if ok else "FAIL  ") + text, flush=True)


names = sorted(f for f in os.listdir(TRACKS) if f.endswith(".flac"))
step = max(len(names) // COUNT, 1)
picked = names[::step][:COUNT]

flac = dict(n=0, differ=0, length=0, seek_bad=0, rate_seek_bad=0, rate_n=0)
opus = dict(n=0, worst=-200.0, length=0, seek_worst=-200.0, seek_bad=0, declared=0)
tags = dict(n=0, bad=[])
others = {}
speed = {}

for i, name in enumerate(picked):
    src = os.path.join(TRACKS, name)
    stem = os.path.join(TMP, name[:-5])
    meta = probe(src)
    stream = next(s for s in meta["streams"] if s["codec_type"] == "audio")
    if int(stream["channels"]) != 2:
        continue
    rate = int(stream["sample_rate"])

    # Lossless: the same samples as ffmpeg, and seeks that land exactly.
    reference(src, stem + ".flac.ref")
    info = ours(src, stem + ".flac.f32")
    flac_info = info
    ref, got = load(stem + ".flac.ref"), load(stem + ".flac.f32")
    flac["n"] += 1
    total = len(ref) // 2
    if len(got) != len(ref) or info["declared_frames"] != total:
        flac["length"] += 1
    elif not np.array_equal(got, ref):
        flac["differ"] += 1
    _, bad = check_seeks(src, got, total, exact=True)
    flac["seek_bad"] += bad

    # Through the rate converter: a seek must give what playing through gives.
    if i % 2 == 0:
        other = 44100 if rate != 44100 else 48000
        info = ours(src, stem + ".rate.f32", "--rate", other)
        conv = load(stem + ".rate.f32")
        flac["rate_n"] += 1
        if info["declared_frames"] != len(conv) // 2:
            flac["rate_seek_bad"] += 1
        _, bad = check_seeks(src, conv, len(conv) // 2, exact=True, extra=("--rate", other))
        flac["rate_seek_bad"] += bad
        os.remove(stem + ".rate.f32")

    # Tags.
    want = {k.lower(): v for k, v in meta["format"].get("tags", {}).items()}
    have = flac_info["tags"]
    tags["n"] += 1
    for ours_key, theirs in (("album", "album"), ("title", "title"), ("artist", "artist"), ("album_artist", "album_artist")):
        # ffprobe joins several values with ";"; the engine keeps the first.
        if theirs in want and have[ours_key] not in (want[theirs], want[theirs].split(";")[0]):
            tags["bad"].append((name, ours_key, have[ours_key], want[theirs]))
    for ours_key, theirs in (("track", "track"), ("disc", "disc")):
        if theirs in want:
            number = int(str(want[theirs]).split("/")[0])
            if have[ours_key] != number:
                tags["bad"].append((name, ours_key, have[ours_key], want[theirs]))

    # Opus at two bitrates, decoded by ffmpeg with the same library.
    for kbps in (128, 64) if i % 2 == 0 else (128,):
        path = f"{stem}.{kbps}.opus"
        encode(src, path, ["-c:a", "libopus", "-b:a", f"{kbps}k"])
        reference(path, path + ".ref", opus=True)
        info = ours(path, path + ".f32")
        ref, got = load(path + ".ref"), load(path + ".f32")
        opus["n"] += 1
        total = len(ref) // 2
        if len(got) != len(ref):
            opus["length"] += 1
        if info["declared_frames"] != total:
            opus["declared"] += 1
        opus["worst"] = max(opus["worst"], db(got, ref))
        worst, bad = check_seeks(path, got, len(got) // 2, exact=False)
        opus["seek_worst"] = max(opus["seek_worst"], worst)
        opus["seek_bad"] += bad
        if kbps == 128 and i < 3:
            seconds = total / 48000
            speed.setdefault("Opus", []).append((
                seconds / cpu_seconds([ENGINE, path]),
                seconds / cpu_seconds(["ffmpeg", "-v", "error", "-threads", "1", "-c:a", "libopus", "-i", path,
                                       "-c:a", "pcm_f32le", "-f", "null", "-"]),
                seconds / cpu_seconds(["ffmpeg", "-v", "error", "-threads", "1", "-i", path,
                                       "-c:a", "pcm_f32le", "-f", "null", "-"]),
            ))
        os.remove(path + ".f32")

    if i < 3:
        seconds = len(load(stem + ".flac.ref")) / 2 / rate
        speed.setdefault("FLAC", []).append((
            seconds / cpu_seconds([ENGINE, src]),
            seconds / cpu_seconds(["ffmpeg", "-v", "error", "-threads", "1", "-i", src,
                                   "-c:a", "pcm_f32le", "-f", "null", "-"]),
            None,
        ))

    if i < JOINS:
        join_check(src, stem)
    if i == 0:
        downmix_check(src, stem)
        odd_files_check(src, stem)
        he_check(src, stem)
    loudness_check(src)

    # The other lossy formats, on a few tracks.
    if i < 4:
        for label, ext, args in (
            ("MP3", "mp3", ["-c:a", "libmp3lame", "-b:a", "192k"]),
            ("AAC", "m4a", ["-c:a", "aac", "-b:a", "192k"]),
            ("Vorbis", "ogg", ["-c:a", "libvorbis", "-q:a", "5"]),
        ):
            path = f"{stem}.{ext}"
            try:
                encode(src, path, args)
                reference(path, path + ".ref")
                info = ours(path, path + ".f32")
                ref, got = load(path + ".ref"), load(path + ".f32")
                row = others.setdefault(label, dict(n=0, length=[], worst=-200.0, seek_bad=0, seek_worst=-200.0))
                row["n"] += 1
                row["length"].append(len(got) // 2 - len(ref) // 2)
                row["worst"] = max(row["worst"], db(got, ref))
                worst, bad = check_seeks(path, got, len(got) // 2, exact=False)
                row["seek_bad"] += bad
                row["seek_worst"] = max(row["seek_worst"], worst)
                os.remove(path + ".f32")
            except subprocess.CalledProcessError as e:
                others.setdefault(label, dict(n=0, length=[], worst=-200.0, seek_bad=0, seek_worst=-200.0))["error"] = \
                    e.stderr.decode(errors="replace").strip()[-200:]
    os.remove(stem + ".flac.f32")

print()
report(flac["differ"] == 0 and flac["length"] == 0,
       f"FLAC: {flac['n'] - flac['differ'] - flac['length']} of {flac['n']} identical to ffmpeg, sample for sample")
report(flac["seek_bad"] == 0, f"FLAC seeks: {flac['seek_bad']} landed off the exact frame")
report(flac["rate_seek_bad"] == 0,
       f"seeks through the rate converter: {flac['rate_seek_bad']} differed from playing through, over {flac['rate_n']} tracks")
report(opus["length"] == 0 and opus["declared"] == 0,
       f"Opus length: {opus['length']} of {opus['n']} off ffmpeg's, {opus['declared']} with a wrong length up front")
report(opus["worst"] <= LIMITS["opus_db"], f"Opus audio: worst {opus['worst']:.1f} dB from ffmpeg over {opus['n']} files")
report(opus["seek_bad"] == 0 and opus["seek_worst"] <= LIMITS["opus_seek_db"],
       f"Opus seeks: worst {opus['seek_worst']:.1f} dB from playing through, {opus['seek_bad']} of the wrong length")
report(not tags["bad"], f"tags: {len(tags['bad'])} differ from ffprobe over {tags['n']} files")
if check_seeks.worst_case and check_seeks.worst_case[0] > -200:
    print("       least exact seek on a lossy file: %.1f dB, %s at frame %d" % check_seeks.worst_case)
for row in tags["bad"][:5]:
    print("      ", row)

for label in ("MP3", "AAC", "Vorbis"):
    row = others.get(label)
    if not row:
        continue
    ok = ("error" not in row and set(row["length"]) == {0} and row["seek_bad"] == 0
          and max(row["worst"], row["seek_worst"]) <= LIMITS["lossy_db"])
    report(ok, f"{label}: " + (row.get("error") or
           f"length off by {sorted(set(row['length']))} frames, worst {row['worst']:.1f} dB from ffmpeg, "
           f"seeks worst {row['seek_worst']:.1f} dB, {row['seek_bad']} of the wrong length, over {row['n']} files"))

print()
for label, row in joins.items():
    lengths_ok = row["length_bad"] == 0
    if label == "FLAC":
        ok = lengths_ok and row["body"] <= -200.0 and row["join"] <= -200.0
        report(ok, f"gapless join, FLAC: {row['length_bad']} of {row['n']} with a wrong length, "
                   f"{'identical to the uncut original' if ok else 'differs from the uncut original'}")
    else:
        over = row["join"] - row["body"]
        report(lengths_ok and over <= LIMITS["join_over_body_db"],
               f"gapless join, {label}: {row['length_bad']} of {row['n']} with a wrong length, error at the join "
               f"{row['join']:.1f} dB against {row['body']:.1f} dB overall ({over:+.1f} dB)")

report(not wide["failed"] and wide["lossless"] <= -120.0 and wide["lossy"] <= LIMITS["lossy_db"]
       and wide["fdk"] <= LIMITS["fdk_db"],
       f"fold-down to stereo (3.0, quad, 5.1, 6.1, 7.1, mono; FLAC, Opus, Vorbis, AAC): worst {wide['lossless']:.1f} dB "
       f"lossless, {wide['lossy']:.1f} dB lossy and {wide['fdk']:.1f} dB for AAC in 6.1 and 7.1 (16-bit decoder) "
       f"from ffmpeg's, over {wide['n']} files, {len(wide['failed'])} failed")
for row in wide["failed"][:5]:
    print("      ", row)
report(odd["n"] > 0 and not odd["bad"],
       f"odd files ({', '.join(o[0] for o in ODD_FILES)}): {len(odd['bad'])} of {odd['n']} differ from ffmpeg")
for row in odd["bad"][:6]:
    print("      ", row)
report(loud["lufs"] <= 0.1 and loud["peak"] <= 0.1,
       f"loudness: within {loud['lufs']:.2f} LU of ffmpeg's meter, peak within {loud['peak']:.2f} dB, over {loud['n']} tracks")
if he["skipped"]:
    print(f"SKIP  HE-AAC: {he['skipped']}")
else:
    report(he["n"] > 0 and not he["bad"],
           f"HE-AAC (v1 and v2, in MP4 and ADTS): full rate and length, coded band {he['low']:.1f} dB from ffmpeg, "
           f"upper band within {he['top']:.1f} dB of ffmpeg's level, over {he['n']} files, {len(he['bad'])} failed")
    for row in he["bad"][:6]:
        print("      ", row)

print("\nSpeed (times real time on one core, processor time):")
for label, rows in speed.items():
    mine = np.median([r[0] for r in rows])
    theirs = np.median([r[1] for r in rows])
    line = f"  {label}: engine {mine:.0f}x, ffmpeg {theirs:.0f}x"
    if rows[0][2] is not None:
        line += f" (libopus), {np.median([r[2] for r in rows]):.0f}x (ffmpeg's own decoder)"
    print(line)

print(f"\n{sum(results)} of {len(results)} checks passed")
sys.exit(0 if all(results) else 1)
