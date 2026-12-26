"""Plays tracks from a real Jellyfin through a link whose speed changes,
and checks what came out against the same track played over a fast one.

    check.py <session.json> <work folder> [quick|full]

Needs the engine built (target/release/rustyamp-stream) and numpy.
"""
import json
import os
import subprocess
import sys
import time

import numpy as np

SESSION, WORK, MODE = sys.argv[1], sys.argv[2], (sys.argv[3] if len(sys.argv) > 3 else "quick")
HERE = os.path.dirname(os.path.abspath(__file__))
ENGINE = os.path.join(HERE, "..", "..", "target", "release", "rustyamp-stream")
RATE = 48000
session = json.load(open(SESSION))
SERVER = session["server"].split("//", 1)[1]
os.makedirs(WORK, exist_ok=True)
results = []
port = [18200]


def say(ok, text):
    results.append(ok)
    print(("PASS  " if ok else "FAIL  ") + text, flush=True)


def play(name, timetable=None, track=1, seconds=None, extra=(), server=None):
    """Runs the engine; returns its report and its audio."""
    link = None
    if timetable:
        port[0] += 1
        link = subprocess.Popen(
            [sys.executable, os.path.join(HERE, "link.py"), str(port[0]), SERVER, timetable],
            stdout=subprocess.PIPE, text=True)
        link.stdout.readline()
        server = f"http://127.0.0.1:{port[0]}"
    out = os.path.join(WORK, name + ".f32")
    command = [ENGINE, SESSION, "--tracks", str(track), "--out", out, *extra]
    if seconds:
        command += ["--for", str(seconds)]
    if server:
        command += ["--server", server]
    began = time.time()
    try:
        done = subprocess.run(command, capture_output=True, text=True, timeout=900)
    finally:
        if link:
            link.terminate()
    if done.returncode != 0:
        return {"failed": done.stderr[-400:], "events": [], "errors": ["did not run"]}, np.zeros((0, 2), np.float32)
    report = json.loads(done.stdout)
    report["took"] = time.time() - began
    return report, np.fromfile(out, dtype="<f4").reshape(-1, 2)


def moves(report):
    return [(e["playing"], e["why"], round(e["from"], 1)) for e in report["events"] if "playing" in e]


def lag_of(reference, audio, at, reach=4800, span=RATE):
    """How many frames later than in `reference` the audio at `at` is."""
    a = audio[at:at + span, 0].astype(np.float64)
    r = reference[max(at - reach, 0):at + span + reach, 0].astype(np.float64)
    if len(a) < span or len(r) < span + 2 * reach or np.abs(a).max() < 1e-4:
        return None
    corr = np.correlate(r, a, mode="valid")
    return int(np.argmax(corr)) - (at - max(at - reach, 0))


def lead_of(reference, audio):
    """How many frames later than `reference` the audio starts: a run
    starts with a little silence, more on a slow link. Looks ten
    seconds either way."""
    step, reach = 8, 10 * RATE
    a = audio[3 * RATE:9 * RATE:step, 0].astype(np.float64)
    r = reference[:20 * RATE:step, 0].astype(np.float64)
    if len(a) < 5 * RATE // step or np.abs(a).max() < 1e-4:
        return None
    padded = np.concatenate([np.zeros(reach // step), r, np.zeros(reach // step)])
    rough = (int(np.argmax(np.correlate(padded, a, mode="valid"))) - reach // step) * step - 3 * RATE
    # `rough` is where audio frame 3 s sits in the reference, less 3 s:
    # the audio is that many frames early. Exactly, around it:
    best, exact = -1.0, -rough
    a = audio[3 * RATE:5 * RATE, 0].astype(np.float64)
    for shift in range(-rough - 2 * step, -rough + 2 * step + 1):
        start = 3 * RATE - shift
        if start < 0:
            continue
        r = reference[start:start + len(a), 0].astype(np.float64)
        if len(r) == len(a):
            score = float(np.dot(a, r))
            if score > best:
                best, exact = score, shift
    return exact


def aligned(reference, lead):
    """`reference`, moved to start where a run with that lead does."""
    if lead >= 0:
        return np.concatenate([np.zeros((lead, 2), np.float32), reference])
    return reference[-lead:]


def db(x):
    return 20 * np.log10(max(float(x), 1e-10))


def error_db(reference, audio, start, end):
    """The difference between the two over a stretch, against the level
    of the reference there."""
    r, a = reference[start:end], audio[start:end]
    n = min(len(r), len(a))
    if n == 0:
        return 0.0
    level = np.sqrt(np.mean(r[:n].astype(np.float64) ** 2)) + 1e-9
    return db(np.sqrt(np.mean((r[:n].astype(np.float64) - a[:n]) ** 2)) / level)


def sharpest(audio, start, end):
    """The largest step from one frame to the next, against the largest
    in the stretch before: a click shows as a step out of all proportion."""
    steps = np.abs(np.diff(audio[start:end, 0].astype(np.float64)))
    return float(steps.max()) if len(steps) else 0.0


LENGTH = 70 if MODE == "quick" else 140
track = session["tracks"][1]
file_rate = track["bits_per_second"]

# The same track over a link with no limit: what it should sound like.
reference_report, reference = play("reference", seconds=LENGTH)
ok = moves(reference_report) == [("original", "Start", 0.0)] and not reference_report["errors"]
say(ok and reference_report["silent_seconds"] < 0.3,
    f"a fast link plays the file itself: {moves(reference_report)}, started in "
    f"{reference_report['events'][0]['at'] * 1000:.0f} ms, {reference_report['silent_seconds']:.2f} s of silence")

# Against ffmpeg's reading of the same file, to know the reference is the track.
flac = track["path"]
decoded = subprocess.run(
    ["ffmpeg", "-v", "error", "-i", flac, "-t", str(LENGTH), "-ar", str(RATE), "-ac", "2", "-f", "f32le", "-"],
    capture_output=True).stdout
theirs = np.frombuffer(decoded, dtype="<f4").reshape(-1, 2)
lag = lead_of(theirs, reference) or 0
say(error_db(aligned(theirs, lag), reference, 5 * RATE, 30 * RATE) < -30,
    f"and that is the track: {error_db(aligned(theirs, lag), reference, 5 * RATE, 30 * RATE):.1f} dB from ffmpeg's "
    f"decoding (another rate converter), after {lag} frames of silence")
# Without its silence: what every other run is held against.
reference = reference[lag:]


def compare(name, report, audio, expect_first, expect_last, lossless_tail=False, max_silence=0.5, stops=False):
    """What a scenario has to show: the moves, no failure, and audio
    that is the reference's, in place, with nothing sharp at the joins."""
    got = moves(report)
    lead = lead_of(reference, audio)
    ref = aligned(reference, lead) if lead is not None else reference
    problems = []
    if report.get("failed"):
        problems.append("the engine failed: " + report["failed"])
    if report["errors"]:
        problems.append(f"errors {report['errors']}")
    if not got or got[0][:2] != expect_first or got[-1][0] != expect_last:
        problems.append(f"moves {got}")
    if report["silent_seconds"] > max_silence:
        problems.append(f"{report['silent_seconds']:.2f} s of silence")
    # In place all the way through: every five seconds, the audio is
    # where the reference has it.
    lags = [lag_of(ref, audio, at) for at in range(4 * RATE, len(audio) - 2 * RATE, 5 * RATE)]
    lags = [l for l in lags if l is not None]
    # A run that is meant to stand still for a while is out of place
    # after that by as long as it stood.
    if lead is None or (not stops and any(abs(l) > 2 for l in lags)):
        problems.append(f"audio out of place by {lags} frames (lead {lead})")
    worst_join = 0.0
    if lead is not None and not stops:
        # Each join is no rougher than its surroundings.
        for name_, why, at in got[1:]:
            frame = int(at * RATE) + lead
            near = error_db(ref, audio, frame - 480, frame + 2400)
            # Against the roughest stretch of the same length in the
            # three seconds either side: a lossy quality is further
            # from the file in some moments than in others.
            spans = list(range(frame - 3 * RATE, frame - RATE, 2880)) + list(range(frame + RATE, frame + 3 * RATE, 2880))
            around = max(error_db(ref, audio, at, at + 2880) for at in spans)
            worst_join = max(worst_join, near - around)
            step = sharpest(audio, frame - 480, frame + 2400) / max(sharpest(audio, frame - RATE, frame - 480), 1e-6)
            if near - around > 3 or step > 2.0:
                problems.append(f"the join at {at} s is rough: {near - around:+.1f} dB over its surroundings, step x{step:.1f}")
        if lossless_tail:
            tail = error_db(ref, audio, len(audio) - 6 * RATE, len(audio) - RATE)
            if tail > -80:
                problems.append(f"the end is not the file itself: {tail:.1f} dB")
    say(not problems, f"{name}: {got}, {report['silent_seconds']:.2f} s of silence, buffering {report['buffering']} times"
        + ("; " + "; ".join(problems) if problems else ""))


# A link that carries a fifth of the file's rate, and nothing known of it.
slow = max(file_rate // 8 // 5, 20000)
report, audio = play("slow", f"0:{slow}", seconds=40)
compare(f"a link of {slow * 8 // 1000} kbit/s is found out and a lesser quality played", report, audio,
        ("original", "Start"), [m[0] for m in moves(report)][-1] if moves(report) else "", max_silence=3.0, stops=True)
if moves(report):
    say(moves(report)[-1][0].startswith("opus") and report["events"][-1]["at"] < 4.0,
        f"  it took {report['events'][-1]['at']:.2f} s to be playing {moves(report)[-1][0]}")

# The same, known beforehand: it starts in what the link carries.
report, audio = play("told", f"0:{slow}", seconds=20, extra=["--told", str(slow * 8)])
first = moves(report)[0] if moves(report) else ("", "", 0)
say(first[0].startswith("opus") and len(moves(report)) == 1 and report["silent_seconds"] < 1.5,
    f"told the link's speed, it starts in {first[0]}: {moves(report)}, {report['silent_seconds']:.2f} s of silence, "
    f"first sound after {report['events'][0]['at'] * 1000:.0f} ms" if report["events"] else "told the link's speed: nothing played")

# A link that is good, falls to a tenth, and comes back.
good = file_rate // 8 * 2
bad = 16000
report, audio = play("falls", f"0:{good},12:{bad},40:0", seconds=LENGTH)
compare("a link that falls and comes back is followed down and up", report, audio,
        ("original", "Start"), "original", lossless_tail=True, max_silence=0.3)

# A limit set by the application.
report, audio = play("limit", None, seconds=20, extra=["--ceiling", "100000"])
say(moves(report) == [("opus 96", "Start", 0.0)], f"a limit of 100 kbit/s is kept to: {moves(report)}")

# Seeking, in a quality made on request and in the file.
report, audio = play("seek", f"0:{slow}", seconds=30, extra=["--told", str(slow * 8), "--seek", "8:100,18:30"])
decoded = subprocess.run(
    ["ffmpeg", "-v", "error", "-i", flac, "-ar", str(RATE), "-ac", "2", "-f", "f32le", "-"], capture_output=True).stdout
whole = np.frombuffer(decoded, dtype="<f4").reshape(-1, 2)


def where(audio, at_second):
    """Which second of the track is playing `at_second` into the output."""
    a = audio[int(at_second * RATE):int((at_second + 1) * RATE), 0].astype(np.float64)
    if len(a) < RATE or np.abs(a).max() < 1e-4:
        return None
    corr = np.correlate(whole[:, 0].astype(np.float64)[::4], a[::4], mode="valid")
    return float(np.argmax(corr)) * 4 / RATE


first, second = where(audio, 12), where(audio, 24)
# Less however long each move took to be heard: on this link, a
# server starting a transcode and its first second arriving.
ok = first is not None and second is not None and -3.5 < first - (100 + 4) < 0.5 and -3.5 < second - (30 + 6) < 0.5
say(ok and not report["errors"],
    f"seeking in a quality made on request lands where it is told: at 12 s it plays {first and round(first, 1)} s "
    f"of the track, at 24 s {second and round(second, 1)} s; {report['silent_seconds']:.2f} s of silence")

# The link goes away altogether for a while, and nothing is lost.
report, audio = play("outage", f"0:{file_rate // 8 * 3 // 2},8:-1,20:0", seconds=45)
compare("a link that goes away for twelve seconds", report, audio, ("original", "Start"),
        [m[0] for m in moves(report)][-1] if moves(report) else "", max_silence=14.0, stops=True)

# What was fetched is kept: the next time, the server is not needed.
cache = os.path.join(WORK, "cache")
subprocess.run(["rm", "-rf", cache])
first_report, _ = play("keep", None, seconds=12, extra=["--cache", cache])
time.sleep(1)
again, audio = play("kept", None, seconds=12, extra=["--cache", cache], server="http://127.0.0.1:9")
lead = lead_of(reference, audio) or 0
same = error_db(aligned(reference, lead), audio, 2 * RATE, 10 * RATE)
say(bool(again["events"]) and again["events"][0].get("cached") is True and not again["errors"] and same < -80,
    f"a track fetched once plays from the cache with the server gone: {moves(again)}, {same:.1f} dB from the reference")

print(f"{sum(results)} of {len(results)} checks passed")
sys.exit(0 if all(results) else 1)
