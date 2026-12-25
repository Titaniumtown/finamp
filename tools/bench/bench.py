#!/usr/bin/env python3
"""Times the engine's main jobs and compares with the run before.

Everything is measured in processor time (user and system, of the tool and
whatever it starts), the best of a few goes, so other work on the machine
disturbs it little. Speeds are in times real time on one core: seconds of
audio dealt with per second of processor.

Each run is saved as BENCH_OUT/<date>-<time>.json. See run.sh.
"""
import glob
import json
import os
import resource
import subprocess
import sys
import time

engine, tracks, tmp, out_dir, goes, play_secs = sys.argv[1:7]
goes, play_secs = int(goes), int(play_secs)
here = os.path.dirname(os.path.abspath(__file__))


def tool(name):
    return os.path.join(engine, name)


def cpu(cmd, env=None):
    """Processor seconds the command took, and what it printed."""
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    done = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=env)
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    if done.returncode != 0:
        raise SystemExit(f"failed: {' '.join(cmd)}")
    return (after.ru_utime - before.ru_utime) + (after.ru_stime - before.ru_stime), done.stdout.decode()


def best(cmd, env=None):
    runs = [cpu(cmd, env) for _ in range(goes)]
    return min(r[0] for r in runs), runs[0][1]


def made(name, source, *ffmpeg_args):
    """A test file, made with ffmpeg the first time."""
    path = os.path.join(tmp, name)
    if not os.path.exists(path) or os.path.getsize(path) == 0:
        subprocess.run(["ffmpeg", "-v", "error", "-y", "-i", source, *ffmpeg_args, path], check=True)
    return path


os.makedirs(tmp, exist_ok=True)
os.makedirs(out_dir, exist_ok=True)
flac = os.path.join(tracks, "0001.flac")
analysed = [os.path.join(tracks, f"{n:04d}.flac") for n in (1, 2, 22, 23, 41)]
results = {}


def note(name, value, unit, better):
    results[name] = {"value": round(value, 3), "unit": unit, "better": better}


# Decoding, each format at its own rate.
files = {
    "flac": flac,
    "opus": made("bench.opus", flac, "-c:a", "libopus", "-b:a", "128k"),
    "mp3": made("bench.mp3", flac, "-c:a", "libmp3lame", "-b:a", "256k"),
    "aac": made("bench.m4a", flac, "-c:a", "aac", "-b:a", "192k"),
    "vorbis": made("bench.ogg", flac, "-c:a", "libvorbis", "-q:a", "6"),
}
# A machine coming out of idle takes several seconds to run at full speed:
# keep it busy first, or the first timings come out a third slow.
until = time.time() + 8
while time.time() < until:
    cpu([tool("rustyamp-decode"), flac, "--out", "/dev/null"])

seconds_of = {}
for codec, path in files.items():
    took, printed = best([tool("rustyamp-decode"), path, "--out", "/dev/null"])
    facts = json.loads(printed)
    seconds_of[codec] = facts["frames"] / facts["rate"]
    note(f"decode {codec}", seconds_of[codec] / took, "x real time", "higher")

# The same with a change of sample rate, and with loudness measured.
took, _ = best([tool("rustyamp-decode"), flac, "--out", "/dev/null", "--rate", "48000"])
note("decode flac to 48 kHz", seconds_of["flac"] / took, "x real time", "higher")
took, _ = best([tool("rustyamp-decode"), flac, "--out", "/dev/null", "--loudness"])
note("decode flac, loudness measured", seconds_of["flac"] / took, "x real time", "higher")

# Analysis of whole tracks, as before a track is first played.
took, printed = best([tool("rustyamp-edges"), *analysed])
audio = sum(float(line.split("s")[0]) for line in printed.splitlines() if line.startswith("  ") and "analysed in" in line)
note("analysis", audio / took, "x real time", "higher")

# Rendering transitions: 15 s either side of each join, analyses cached.
cache = os.path.join(tmp, "bench-cache")
for label, pair in (("without tempo change", (1, 2)), ("with tempo change", (22, 23))):
    cmd = [tool("rustyamp-render"), "--fade", "sweeter", "--lead", "15", "--rate", "44100", "--cache", cache,
           "-o", os.path.join(tmp, "bench.wav"), *[os.path.join(tracks, f"{n:04d}.flac") for n in pair]]
    cpu(cmd)  # fills the cache
    took, _ = best(cmd)
    note(f"render transition {label}", 30.0 / took, "x real time", "higher")

# Playing in real time: what it costs to keep going.
if play_secs > 0:
    eff = os.path.join(tmp, "bench-efficiency.json")
    env = dict(os.environ, EFF_ENGINE=engine, EFF_TRACKS=tracks, EFF_TMP=tmp, EFF_OUT=eff, PYTHON=sys.executable)
    subprocess.run([os.path.join(here, "..", "efficiency", "run.sh"), str(play_secs)], check=True, env=env,
                   stdout=subprocess.DEVNULL)
    for case, c in json.load(open(eff))["cases"].items():
        note(f"play {case}: processor", c["cpu_s_per_hour"], "s per hour", "lower")
        note(f"play {case}: wakeups", c["wakeups_per_s"], "per s", "lower")
        note(f"play {case}: heap at most", c["heap_peak_mb"], "MB", "lower")
        note(f"play {case}: underrun", c["underrun_frames"], "frames", "lower")

# How big the tools are.
for name in ("rustyamp-play", "rustyamp-decode"):
    note(f"size of {name}", os.path.getsize(tool(name)) / 1e6, "MB", "lower")


def said(cmd, cwd=None):
    try:
        return subprocess.run(cmd, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL).stdout.decode().strip()
    except OSError:
        return ""


source = os.path.join(here, "..", "..")
processor = next((line.split(":", 1)[1].strip() for line in open("/proc/cpuinfo") if line.startswith("model name")), "")
run = {
    "taken": time.strftime("%Y-%m-%dT%H:%M:%S"),
    "commit": said(["git", "rev-parse", "--short", "HEAD"], source),
    "uncommitted_changes": bool(said(["git", "status", "--porcelain"], source)),
    "processor": processor,
    "load_at_end": os.getloadavg()[0],
    "goes": goes,
    "results": results,
}
earlier = sorted(glob.glob(os.path.join(out_dir, "*.json")))
path = os.path.join(out_dir, time.strftime("%Y%m%d-%H%M%S") + ".json")
json.dump(run, open(path, "w"), indent=1)

before = json.load(open(earlier[-1])) if earlier else None
print(f"{'':<44}{'now':>10}  {'unit':<12}", end="")
print(f"{'before':>10}{'change':>9}" if before else "")
worse = []
for name, r in results.items():
    line = f"{name:<44}{r['value']:>10.2f}  {r['unit']:<12}"
    old = before and before["results"].get(name)
    if old:
        line += f"{old['value']:>10.2f}"
        if old["value"]:
            change = (r["value"] / old["value"] - 1) * 100
            line += f"{change:>+8.1f}%"
            # A tenth worse is worth a look; timings wander by a few per cent.
            if (change < -10 and r["better"] == "higher") or (change > 10 and r["better"] == "lower"):
                line += "  worse"
                worse.append(name)
        elif r["value"]:
            line += "  was 0"
            worse.append(name)
    print(line)
print(f"\nsaved {path}")
if before:
    print(f"compared with {earlier[-1]} (commit {before['commit'] or '?'})")
    print(f"{len(worse)} worse by more than a tenth" + (": " + ", ".join(worse) if worse else ""))
if run["load_at_end"] > 1.5:
    print(f"the machine was busy (load {run['load_at_end']:.1f}): playback figures may be off")
