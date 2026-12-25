"""Checks the engine's decoding of arbitrary files against ffmpeg.

Where check.py makes its own test files, this takes whatever files it is
given (a music library, a folder of odd files) and for each compares the
engine's decode with ffmpeg's: whether it opens at all, the exact length,
the audio, and three seeks against decoding straight through. The engine
runs under a time limit, so a hang shows up as one.

  sweep.py --one FILE            check one file, print a line of JSON
  sweep.py FILE_OR_FOLDER...     check them all, print a summary
  sweep.py --summary RESULTS     summarise a file of JSON lines

Environment: DECODE_ENGINE (the rustyamp-decode binary), DECODE_TMP (work
folder). Needs ffmpeg, ffprobe and numpy.
"""
import json, os, subprocess, sys, zlib
import numpy as np

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.normpath(os.path.join(HERE, "..", ".."))
ENGINE = os.environ.get("DECODE_ENGINE", os.path.join(ROOT, "target", "release", "rustyamp-decode"))
TMP = os.environ.get("DECODE_TMP", os.path.join(ROOT, "..", "music-work", "sweep-tmp"))
AUDIO = {"flac", "wav", "m4a", "mp4", "mp3", "ogg", "oga", "opus", "aac", "webm", "mka", "aiff", "aif", "caf", "wv"}
LOSSLESS = {"flac", "alac", "wavpack"}
# Longer files are compared over this much from the start, and by length.
COMPARE_SECONDS = 1200
TIME_LIMIT = 600
CHUNK = 1 << 22


def probe(path):
    out = subprocess.run(["ffprobe", "-v", "error", "-select_streams", "a:0", "-show_entries",
                          "stream=codec_name,sample_rate,channels,bits_per_raw_sample:format=duration",
                          "-of", "json", path], capture_output=True, timeout=120)
    data = json.loads(out.stdout or b"{}")
    stream = (data.get("streams") or [{}])[0]
    return dict(codec=stream.get("codec_name"), rate=int(stream.get("sample_rate") or 0),
                channels=int(stream.get("channels") or 0), bits=stream.get("bits_per_raw_sample"),
                seconds=float((data.get("format") or {}).get("duration") or 0))


def difference_db(a_path, b_path, frames):
    """The difference between two raw stereo float files over `frames`,
    relative to the first, in dB; and whether they are identical."""
    a = np.memmap(a_path, dtype="<f4", mode="r")
    b = np.memmap(b_path, dtype="<f4", mode="r")
    n = min(len(a), len(b), frames * 2)
    err = sig = 0.0
    same = True
    for at in range(0, n, CHUNK):
        x = np.asarray(a[at:at + CHUNK][:n - at], dtype=np.float64)
        y = np.asarray(b[at:at + CHUNK][:n - at], dtype=np.float64)
        d = x - y
        same = same and not d.any()
        err += float((d * d).sum())
        sig += float((x * x).sum())
    if same:
        return -200.0
    return max(-200.0, 10 * np.log10(err / (sig + 1e-30) + 1e-20))


def engine(path, *extra, out=None):
    cmd = [ENGINE, path] + (["--out", out] if out else []) + [str(x) for x in extra]
    try:
        done = subprocess.run(cmd, capture_output=True, timeout=TIME_LIMIT)
    except subprocess.TimeoutExpired:
        return None, "timeout"
    if done.returncode < 0:
        return None, f"killed by signal {-done.returncode}"
    if done.returncode != 0:
        return None, done.stderr.decode(errors="replace").strip()[-200:] or f"exit {done.returncode}"
    try:
        return json.loads(done.stdout), None
    except ValueError:
        return None, "bad output"


def check(path):
    os.makedirs(TMP, exist_ok=True)
    tag = "%08x" % zlib.crc32(path.encode(errors="replace"))
    ref, got, part = (os.path.join(TMP, f"{tag}.{n}.f32") for n in ("ref", "got", "seek"))
    row = dict(file=path, ext=path.rsplit(".", 1)[-1].lower())
    try:
        meta = probe(path)
        row.update(meta)
        limit = ["-t", str(COMPARE_SECONDS)] if meta["seconds"] > COMPARE_SECONDS else []
        pre = ["-c:a", "libopus", "-request_sample_fmt", "flt"] if meta["codec"] == "opus" else []
        # Mono on both sides at full level, as a player does it.
        fold = ["-af", "pan=stereo|c0=c0|c1=c0"] if meta["channels"] == 1 else ["-ac", "2"]
        theirs = subprocess.run(["ffmpeg", "-v", "error", "-y"] + pre + ["-i", path, "-map", "0:a:0"] + limit + fold
                                + ["-f", "f32le", ref], capture_output=True, timeout=TIME_LIMIT)
        row["ffmpeg_ok"] = theirs.returncode == 0 and os.path.exists(ref) and os.path.getsize(ref) > 0
        row["ffmpeg_said"] = theirs.stderr.decode(errors="replace").strip()[-200:]
        info, error = engine(path, out=got)
        row["engine_ok"] = info is not None
        if error:
            row["engine_error"] = error
        if info is None or not row["ffmpeg_ok"]:
            return row
        row["frames"] = info["frames"]
        row["declared_frames"] = info["declared_frames"]
        row["engine_codec"] = info["codec"]
        ref_frames = os.path.getsize(ref) // 8
        if limit:
            row["compared_frames"] = min(ref_frames, info["frames"])
        else:
            row["length_off"] = info["frames"] - ref_frames
            row["compared_frames"] = min(ref_frames, info["frames"])
        row["db"] = round(difference_db(ref, got, row["compared_frames"]), 1)
        # Seeks, against the engine's own straight decode.
        total, worst, bad = info["frames"], -200.0, 0
        rate = info["rate"]
        if total > rate * 3:
            for k, where in enumerate((0.31, 0.62, 0.93)):
                frame = int(total * where) + 137 * k
                want = min(rate, total - frame)
                seeked, error = engine(path, "--seek", frame, "--frames", want, out=part)
                if seeked is None or seeked["frames"] != want:
                    bad += 1
                    continue
                straight = np.memmap(got, dtype="<f4", mode="r")[frame * 2:(frame + want) * 2]
                after = np.fromfile(part, dtype="<f4")
                d = np.asarray(straight, dtype=np.float64) - after
                level = -200.0 if not d.any() else 10 * np.log10((d * d).sum() / ((straight.astype(np.float64) ** 2).sum() + 1e-30) + 1e-20)
                worst = max(worst, level)
        row["seek_db"], row["seek_bad"] = round(float(worst), 1), bad
        return row
    except subprocess.TimeoutExpired:
        row["error"] = "ffmpeg or ffprobe timed out"
        return row
    finally:
        for f in (ref, got, part):
            if os.path.exists(f):
                os.remove(f)


def verdict(row):
    """One word on how a file went."""
    if not row.get("ffmpeg_ok") and not row.get("engine_ok"):
        return "neither opens it"
    if not row.get("engine_ok"):
        return "engine fails"
    if not row.get("ffmpeg_ok"):
        return "only the engine opens it"
    lossless = row.get("engine_codec") in LOSSLESS or str(row.get("engine_codec", "")).startswith("pcm")
    if row.get("length_off", 0) != 0:
        return "length differs"
    if row.get("db", 0) > (-120.0 if lossless else -90.0):
        return "audio differs"
    if row.get("seek_bad", 0) or row.get("seek_db", -200) > (-200.0 if lossless else -90.0):
        return "seek differs"
    return "same"


def summarise(rows):
    groups = {}
    for row in rows:
        key = (row.get("ext"), row.get("codec"))
        groups.setdefault(key, {}).setdefault(verdict(row), []).append(row)
    print(f"{len(rows)} files")
    for (ext, codec), by in sorted(groups.items(), key=lambda g: str(g[0])):
        total = sum(len(v) for v in by.values())
        print(f"\n.{ext} ({codec}): {total} files, " + ", ".join(f"{len(v)} {k}" for k, v in sorted(by.items())))
        for kind, group in sorted(by.items()):
            if kind == "same":
                continue
            for row in group[:6]:
                detail = row.get("engine_error") or (
                    f"length off {row.get('length_off')}, {row.get('db')} dB, seeks {row.get('seek_db')} dB"
                    f" ({row.get('seek_bad')} bad)")
                print(f"    {kind}: {os.path.basename(row.get('file') or row.get('remote', '?').replace(chr(92), '/'))[:60]} | {row.get('rate')} Hz, "
                      f"{row.get('channels')} ch | {detail}")
    worst = [r for r in rows if "db" in r]
    if worst:
        print("\nworst audio difference among files called the same: %.1f dB" %
              max([r["db"] for r in worst if verdict(r) == "same"] or [-200.0]))


def main():
    args = sys.argv[1:]
    if args[:1] == ["--one"]:
        print(json.dumps(check(args[1])), flush=True)
        return
    if args[:1] == ["--summary"]:
        summarise([json.loads(line) for line in open(args[1]) if line.strip()])
        return
    files = []
    for arg in args:
        if os.path.isdir(arg):
            for base, _, names in os.walk(arg):
                files += [os.path.join(base, n) for n in sorted(names) if n.rsplit(".", 1)[-1].lower() in AUDIO]
        else:
            files.append(arg)
    rows = []
    for f in files:
        rows.append(check(f))
        print(verdict(rows[-1]), "|", f, flush=True)
    summarise(rows)


if __name__ == "__main__":
    main()
