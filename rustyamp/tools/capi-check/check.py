#!/usr/bin/env python3
"""Drives the engine through its C interface, as an application would.

    check.py LIBRUSTYAMP.SO FILE1 FILE2 FILE3 [SESSION.json]

Plays to nowhere (the "null" output) at the pace of time. With a
session file from tools/jellyfin-check, also streams from that server.
"""
import ctypes, json, sys, tempfile, threading, time

lib = ctypes.CDLL(sys.argv[1])
files = sys.argv[2:5]
session = json.load(open(sys.argv[5])) if len(sys.argv) > 5 else None


class Position(ctypes.Structure):
    _fields_ = [("id", ctypes.c_uint64), ("position_us", ctypes.c_int64), ("paused", ctypes.c_int32)]


LISTENER = ctypes.CFUNCTYPE(None, ctypes.c_void_p)
lib.rustyamp_new.restype = ctypes.c_void_p
lib.rustyamp_new.argtypes = [ctypes.c_char_p]
lib.rustyamp_free.argtypes = [ctypes.c_void_p]
lib.rustyamp_set_listener.argtypes = [ctypes.c_void_p, LISTENER]
lib.rustyamp_command.argtypes = [ctypes.c_void_p, ctypes.c_char_p]
lib.rustyamp_position.argtypes = [ctypes.c_void_p, ctypes.POINTER(Position)]
lib.rustyamp_set_volume.argtypes = [ctypes.c_void_p, ctypes.c_float]
lib.rustyamp_last_error.restype = ctypes.c_char_p
lib.rustyamp_version.restype = ctypes.c_char_p
lib.rustyamp_free_string.argtypes = [ctypes.c_void_p]
lib.rustyamp_query.restype = ctypes.c_void_p
lib.rustyamp_query.argtypes = [ctypes.c_void_p, ctypes.c_char_p]


def query(handle, **fields):
    answer = lib.rustyamp_query(handle, json.dumps(fields).encode())
    if not answer:
        return None
    text = ctypes.string_at(answer)
    lib.rustyamp_free_string(answer)
    return json.loads(text)

events, arrived = [], threading.Condition()


@LISTENER
def listener(text):
    event = json.loads(ctypes.string_at(text))
    lib.rustyamp_free_string(text)
    with arrived:
        events.append(event)
        arrived.notify_all()


passed = failed = 0


def say(ok, what):
    global passed, failed
    passed, failed = passed + bool(ok), failed + (not ok)
    print(("PASS  " if ok else "FAIL  ") + what, flush=True)


def command(handle, **fields):
    return lib.rustyamp_command(handle, json.dumps(fields).encode())


def wait(test, seconds=10.0):
    """The first event `test` accepts among those not yet looked at."""
    deadline = time.time() + seconds
    with arrived:
        while True:
            for event in events[wait.seen:]:
                wait.seen += 1
                if test(event):
                    return event
            left = deadline - time.time()
            if left <= 0:
                return None
            arrived.wait(left)


wait.seen = 0


def position(handle):
    at = Position()
    return (at.id, at.position_us / 1e6) if lib.rustyamp_position(handle, ctypes.byref(at)) else None


say(lib.rustyamp_new(b"{not json") is None and lib.rustyamp_last_error(), "a bad configuration is refused, with a reason")

if session:
    # Without it every fetch below would be waited out in full.
    import urllib.request
    try:
        urllib.request.urlopen(session["server"] + "/System/Info/Public", timeout=5).close()
    except OSError as e:
        sys.exit(f"the Jellyfin server of the session does not answer: {e}")

cache = tempfile.mkdtemp(prefix="rustyamp-capi-")
# The temporary directory is often memory: what is left there adds up.
import atexit, shutil
atexit.register(shutil.rmtree, cache, True)
config = {"output": "null", "cache_dir": cache}
if session:
    config["jellyfin"] = {"server": session["server"], "token": session["token"]}
handle = lib.rustyamp_new(json.dumps(config).encode())
say(handle, f"the engine starts: version {lib.rustyamp_version().decode()}")
lib.rustyamp_set_listener(handle, listener)

say(command(handle, op="no such thing") == -1 and b"no such thing" in lib.rustyamp_last_error(), "an unknown command is refused")
say(command(handle, op="set_queue", items=[{"id": 1}]) == -1, "an item with nothing to play is refused")

# A queue of one, then what comes next.
say(command(handle, op="set_queue", items=[{"id": 1, "path": files[0]}], index=0, position_ms=0) == 0, "a queue is taken")
say(wait(lambda e: e["event"] == "now_playing" and e["id"] == 1), "the first track is said to play")
time.sleep(1.0)
at = position(handle)
say(at and at[0] == 1 and 0.5 < at[1] < 1.6, f"its position runs: {at}")

command(handle, op="pause")
time.sleep(0.3)
a = position(handle)
time.sleep(0.5)
b = position(handle)
say(a and b and abs(a[1] - b[1]) < 0.05, f"paused, the position stays: {a} {b}")
command(handle, op="resume")

command(handle, op="seek", position_ms=60_000)
time.sleep(1.0)
at = position(handle)
say(at and at[0] == 1 and 60.0 < at[1] < 61.6, f"a seek is followed: {at}")

# Leveling, the equalizer and the limiter, changed while a track plays.
ok = (command(handle, op="leveling", mode="track", preamp_db=-2) == 0
      and command(handle, op="leveling", mode="nonsense") == -1
      and command(handle, op="equalizer", enabled=True, preamp_db=-3, gains=[3, 2, 1, 0, 0, 0, 0, 1, 2, 3]) == 0
      and command(handle, op="equalizer", bands=[{"hz": 105, "gain_db": 4.5, "q": 0.7, "kind": "low_shelf"}, {"hz": 3000, "gain_db": -2}]) == 0
      and command(handle, op="equalizer", gains=[1, 2, 3]) == -1
      and command(handle, op="equalizer", bands=[{"hz": 0, "gain_db": 1}]) == -1
      and command(handle, op="level", id=1, level={"track_gain_db": -4}) == 0
      and command(handle, op="level", id=1) == -1
      and command(handle, op="headroom", db=-3) == 0
      and command(handle, op="headroom") == -1
      and command(handle, op="power", in_sight=False, offload=True) == 0
      and command(handle, op="power", in_sight=True) == 0
      and command(handle, op="power") == -1
      and command(handle, op="leveling", mode="album", preamp_db=4, never_boost=True) == 0
      and command(handle, op="limiter", on=False) == 0
      and command(handle, op="limiter") == -1)
time.sleep(0.5)
a_ = position(handle)
time.sleep(1.0)
b_ = position(handle)
say(ok and a_ and b_ and 0.8 < b_[1] - a_[1] < 1.2, f"leveling, an equalizer and the limiter are taken while playing, and bad ones refused: {a_} {b_}")
command(handle, op="equalizer", enabled=False)
command(handle, op="limiter", on=True)
command(handle, op="leveling", mode="off")
command(handle, op="headroom", db=0)

# The output: what is in use, what there is, and how often it wakes.
now = query(handle, q="output")
there = query(handle, q="outputs")
stats = query(handle, q="stats")
ok = (now is not None and now["engine_rate"] == 48000 and "outputs" not in now
      and there is not None and isinstance(there["outputs"], list)
      and all(isinstance(o["id"], str) and o["rate"] > 0 and o["lowest_rate"] <= o["highest_rate"] for o in there["outputs"])
      and stats is not None and stats["engine_wakes"] > 0 and stats["output_pulls"] > 0
      and command(handle, op="rate_matching", mode="track") == 0
      and command(handle, op="rate_matching", mode="sometimes") == -1
      and command(handle, op="rate_matching", mode="off") == 0
      # Playing to nowhere there is no device to choose.
      and command(handle, op="output", period_ms=100) == -1)
say(ok, f"the output in use, the outputs there are and the counts of wake-ups are told, and rate matching is taken: {len(there['outputs']) if there else None} outputs, {stats}")

# Faster and slower: the position stays that of the track.
command(handle, op="seek", position_ms=20_000)
time.sleep(0.5)
before = position(handle)
say(command(handle, op="speed", speed=2.0) == 0, "a speed is taken")
time.sleep(0.5)
a = position(handle)
time.sleep(2.0)
b = position(handle)
say(before and a and abs(a[1] - before[1]) < 2.0, f"the place in the track is kept across the change: {before} {a}")
say(a and b and 3.6 < b[1] - a[1] < 4.4, f"at twice the speed, two seconds are four of the track: {b[1] - a[1]:.2f}")
command(handle, op="seek", position_ms=90_000)
time.sleep(1.0)
at = position(handle)
say(at and 91.0 < at[1] < 93.5, f"a seek at that speed goes to the place in the track: {at}")
command(handle, op="speed", speed=0.5)
time.sleep(0.5)
a = position(handle)
time.sleep(2.0)
b = position(handle)
say(a and b and 0.8 < b[1] - a[1] < 1.2, f"at half the speed, two seconds are one: {b[1] - a[1]:.2f}")
say(command(handle, op="speed", speed=0) == -1, "a speed of nothing is refused")
command(handle, op="speed", speed=1.0)
time.sleep(0.3)
a = position(handle)
time.sleep(1.0)
b = position(handle)
say(a and b and 0.8 < b[1] - a[1] < 1.2, f"and back at its own: {b[1] - a[1]:.2f}")

# The queue after the playing track is replaced, twice; only the last counts.
command(handle, op="set_upcoming", items=[{"id": 2, "path": files[1]}])
command(handle, op="set_upcoming", items=[{"id": 3, "path": files[2]}, {"id": 4, "path": files[1]}])
command(handle, op="next")
event = wait(lambda e: e["event"] == "now_playing")
say(event and event["id"] == 3, f"after replacing what is upcoming, the next track is the new one: {event}")
time.sleep(0.6)
at = position(handle)
say(at and at[0] == 3 and at[1] < 1.5, f"and it plays from its start: {at}")

# The same file again, as repeating one track does.
command(handle, op="set_upcoming", items=[{"id": 5, "path": files[2]}])
command(handle, op="next")
event = wait(lambda e: e["event"] == "now_playing")
say(event and event["id"] == 5, f"a track can follow itself: {event}")

# Running out.
command(handle, op="set_upcoming", items=[])
command(handle, op="next")
say(wait(lambda e: e["event"] == "queue_ended"), "with nothing upcoming, the queue ends")
command(handle, op="set_queue", items=[{"id": 6, "path": files[0]}], index=0, position_ms=30_000)
event = wait(lambda e: e["event"] == "now_playing")
time.sleep(0.6)
at = position(handle)
say(event and event["id"] == 6 and at and 30.0 < at[1] < 31.5, f"and a new queue starts where it is told: {at}")

command(handle, op="set_queue", items=[{"id": 7, "path": "/nowhere/at-all.flac"}, {"id": 8, "path": files[0]}], index=0)
error = wait(lambda e: e["event"] == "error")
after = wait(lambda e: e["event"] == "now_playing" and e["id"] == 8)
say(error and error["id"] == 7 and error["kind"] == "notfound" and after, f"a missing file is reported and passed over: {error}")

# Fades: tracks are analysed by themselves, and the join planned from that.
wait.seen = len(events)
say(command(handle, op="fades", mode="crossfade", crossfade_secs=4) == 0 and command(handle, op="fades", mode="nonsense") == -1, "fades are set, and a mode that does not exist is refused")
command(handle, op="set_queue", items=[{"id": 9, "path": files[0]}, {"id": 10, "path": files[1]}], index=0, position_ms=0)
seen = wait.seen
done = {wait(lambda e: e["event"] == "analysed", 60.0)["id"], wait(lambda e: e["event"] == "analysed", 60.0)["id"]}
say(done == {9, 10}, f"both tracks are analysed without being asked: {done}")
wait.seen = seen
join = None
while True:
    event = wait(lambda e: e["event"] == "join_planned", 5.0)
    if event is None:
        break
    join = event
say(join and 3.0 < join["overlap"] < 5.0, f"and their join becomes the crossfade asked for: {join}")
command(handle, op="fades", mode="sweet")
join = wait(lambda e: e["event"] == "join_planned", 5.0)
# Whatever length suits the two: only not the four seconds asked for before.
say(join and abs(join["overlap"] - 4.0) > 0.05, f"or a fade fitted to the two tracks: {join}")
command(handle, op="fades", mode="off")

for volume in (0.5, 0.0, 1.0):
    lib.rustyamp_set_volume(handle, volume)
say(True, "the volume is set")

if session:
    tracks = session["tracks"]
    item = lambda n, t: {"id": n, "jellyfin": {"id": t["id"], "seconds": t.get("seconds"), "bits_per_second": t.get("bits_per_second"), "container": t.get("container")}}
    command(handle, op="set_queue", items=[item(20, tracks[0])], index=0, position_ms=0)
    quality = wait(lambda e: e["event"] == "quality" and e["id"] == 20)
    say(quality and quality["name"] == "original", f"a track of the server's plays as the file itself: {quality}")
    time.sleep(1.5)
    at = position(handle)
    say(at and at[0] == 20 and 0.8 < at[1] < 2.5, f"and its position runs: {at}")
    wait.seen = 0
    kept = wait(lambda e: e["event"] == "kept" and e["id"] == 20, 20.0)
    analysed = wait(lambda e: e["event"] == "analysed" and e["id"] == 20, 60.0)
    say(kept and analysed, "once it is all in the cache it is analysed from there")
    command(handle, op="ceiling", bits=100_000)
    command(handle, op="set_queue", items=[item(21, tracks[1])], index=0, position_ms=0)
    quality = wait(lambda e: e["event"] == "quality" and e["id"] == 21)
    say(quality and quality["name"].startswith("opus"), f"under a limit, a lesser quality is asked for: {quality}")
    command(handle, op="ceiling", bits=None)

    # A track heard in less than the file itself is fetched as the file later.
    wait.seen = len(events)
    command(handle, op="ceiling", bits=96000)
    command(handle, op="set_queue", items=[item(40, tracks[4])], index=0, position_ms=0)
    quality = wait(lambda e: e["event"] == "quality" and e["id"] == 40)
    say(quality and quality["name"].startswith("opus"), f"under a limit a track plays in a lesser quality: {quality and quality['name']}")
    time.sleep(2.0)
    command(handle, op="stop")
    say(wait(lambda e: e["event"] == "kept" and e["id"] == 40 and e["name"] == "original", 4.0) is None,
        "and the file itself is not fetched while the limit stands")
    command(handle, op="ceiling")
    kept = wait(lambda e: e["event"] == "kept" and e["id"] == 40 and e["name"] == "original", 40.0)
    say(kept, "once the limit is lifted the file itself is fetched, for the next time")

    # A budget for a network.
    command(handle, op="budget", id="cellular", bytes=5_000_000_000, period="2026-12")
    cell = [n for n in query(handle, q="usage")["networks"] if n["id"] == "cellular"]
    say(cell and cell[0]["budget_bytes"] == 5_000_000_000 and cell[0]["period"] == "2026-12" and cell[0]["period_bytes"] == 0,
        f"a network is given a budget, counted from then: {cell}")
    command(handle, op="budget", id="cellular")
    cell = [n for n in query(handle, q="usage")["networks"] if n["id"] == "cellular"]
    say(cell and cell[0]["budget_bytes"] is None, "and it is lifted")

    # Fetching for later.
    wait.seen = len(events)
    command(handle, op="network", id="cellular", online=True, metered=True)
    command(handle, op="precache", items=[item(30, tracks[3])])
    say(wait(lambda e: e["event"] == "kept" and e["id"] == 30, 3.0) is None, "on a network paid for by the byte nothing is fetched for later")
    command(handle, op="network", online=True)
    say(command(handle, op="precache", items=[item(31, tracks[3])]) == 0, "tracks are taken for fetching ahead")
    kept = wait(lambda e: e["event"] == "kept" and e["id"] == 31, 30.0)
    analysed = wait(lambda e: e["event"] == "analysed" and e["id"] == 31, 60.0)
    say(kept and analysed, "a track fetched for later is kept, and analysed for its joins")
    command(handle, op="set_queue", items=[item(32, tracks[3])], index=0, position_ms=0)
    quality = wait(lambda e: e["event"] == "quality" and e["id"] == 32)
    say(quality and quality["cached"] and quality["name"] == "original", f"and plays from the cache when its turn comes: {quality}")

    # The network: named, counted, and gone.
    say(query(handle, q="nonsense") is None, "a question that does not exist is refused")
    command(handle, op="network", id="wifi:check", online=True)
    usage = query(handle, q="usage")
    first = {n["id"]: n["bytes"] for n in usage["networks"]}
    say(first.get("unnamed", 0) > 1_000_000 and usage["cache_bytes"] > 1_000_000, f"what was fetched is counted: {first}, {usage['cache_bytes']} bytes kept")
    command(handle, op="network", id="wifi:check", online=False)
    wait.seen = len(events)
    command(handle, op="set_queue", items=[item(22, tracks[2])], index=0, position_ms=0)
    time.sleep(3.0)
    at = position(handle)
    say(not any(e["event"] == "error" for e in events[wait.seen:]) and (at is None or at[1] < 0.2), f"without a connection a track waits and nothing fails: {at}")
    command(handle, op="network", id="wifi:check", online=True)
    quality = wait(lambda e: e["event"] == "quality" and e["id"] == 22, 10.0)
    time.sleep(1.5)
    at = position(handle)
    say(quality and at and at[0] == 22 and at[1] > 0.5, f"and plays when there is one again: {at}")
    named = {n["id"]: n["bytes"] for n in query(handle, q="usage")["networks"]}
    say(named.get("wifi:check", 0) > 100_000, f"counted to the network's name: {named}")

if session:
    # Settings said again change nothing, and tracks handed over before the
    # server was another one still hear of the network.
    same = {"jellyfin": {"server": session["server"], "token": session["token"]}}
    anew = item(24, tracks[4])
    anew["jellyfin"]["revision"] = "another"  # not the one that is kept
    command(handle, op="configure", **same)
    command(handle, op="ceiling", bits=64000)
    command(handle, op="configure", **same)
    command(handle, op="network", id="wifi:check", online=False)
    wait.seen = len(events)
    command(handle, op="set_queue", items=[anew], index=0, position_ms=0)
    command(handle, op="configure", jellyfin={**same["jellyfin"], "device": "another"})
    command(handle, op="network", id="wifi:check", online=True)
    quality = wait(lambda e: e["event"] == "quality" and e["id"] == 24, 10.0)
    say(quality and quality["name"] != "original", f"the same settings said again leave all as it was, and a track of the last server goes on: {quality}")

if session:
    # The track that plays next is analysed from its two ends while it
    # is still coming in, over a link that takes a quarter of a minute
    # for the whole of it.
    import os, socket, subprocess
    probe = socket.socket()
    probe.bind(("127.0.0.1", 0))
    port = probe.getsockname()[1]
    probe.close()
    link = subprocess.Popen(
        [sys.executable, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "jellyfin-check", "link.py"),
         str(port), session["server"].split("//", 1)[1], "0:1500000"], stdout=subprocess.PIPE, text=True)
    link.stdout.readline()
    try:
        command(handle, op="configure", jellyfin={"server": f"http://127.0.0.1:{port}", "token": session["token"]})
        command(handle, op="fades", mode="sweet")
        wait.seen = len(events)
        seen = wait.seen
        command(handle, op="set_queue", items=[{"id": 50, "path": files[0]}, item(51, tracks[5])], index=0, position_ms=0)
        analysed = wait(lambda e: e["event"] == "analysed" and e["id"] == 51, 60.0)
        at = events.index(analysed) if analysed else len(events)
        kept_first = any(e["event"] == "kept" and e["id"] == 51 for e in events[seen:at])
        say(analysed and not kept_first, "the track that plays next is analysed before it has all come in")
        wait.seen = seen
        join = wait(lambda e: e["event"] == "join_planned", 30.0)
        say(join is not None, f"and the join into it is planned: {join}")
        kept = wait(lambda e: e["event"] == "kept" and e["id"] == 51, 60.0)
        again = wait(lambda e: e["event"] == "analysed" and e["id"] == 51, 60.0)
        say(kept and again, "when it has all come in, the whole of it is analysed in its place")
    finally:
        link.terminate()

# A long queue is taken whole, and only what comes soon is looked at.
command(handle, op="network", online=True)
command(handle, op="fades", mode="off")
wait.seen = len(events)
seen = wait.seen
begun = time.time()
long_queue = [{"id": 100 + n, "path": files[n % 3]} for n in range(51)]
ok = command(handle, op="set_queue", items=long_queue, index=0, position_ms=0) == 0
took = time.time() - begun
wait(lambda e: e["event"] == "analysed" and e["id"] == 103, 60.0)
time.sleep(0.5)
looked_at = {e["id"] for e in events[seen:] if e["event"] == "analysed"}
say(ok and took < 0.2 and looked_at <= {100, 101, 102, 103} and 103 in looked_at, f"fifty tracks are taken in {1000 * took:.0f} ms, and the next three analysed: {looked_at}")
for n in range(1, 6):
    command(handle, op="next")
    wait(lambda e: e["event"] == "now_playing" and e["id"] == 100 + n)
further = wait(lambda e: e["event"] == "analysed" and e["id"] == 108, 60.0)
say(further and position(handle)[0] == 105, "and those after them as playback goes on, without a word from the application")

# The application's own line to its server.
import http.server
asked = []


class Answers(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def answer(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        asked.append((self.command, self.path, self.headers.get("X-Token"), body, self.client_address))
        self.send_response(404 if self.path == "/none" else 200)
        self.send_header("Content-Length", str(len(body) + 2))
        self.end_headers()
        self.wfile.write(b"<" + body + b">")

    do_GET = do_POST = answer

    def log_message(self, *_):
        pass


server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Answers)
threading.Thread(target=server.serve_forever, daemon=True).start()
base = f"http://127.0.0.1:{server.server_port}"
ANSWERED = ctypes.CFUNCTYPE(None, ctypes.c_uint64, ctypes.c_int32, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_size_t)
lib.rustyamp_link_new.restype = ctypes.c_void_p
lib.rustyamp_link_new.argtypes = [ctypes.c_char_p, ANSWERED]
lib.rustyamp_link_command.argtypes = [ctypes.c_void_p, ctypes.c_char_p]
lib.rustyamp_link_send.restype = ctypes.c_uint64
lib.rustyamp_link_send.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_char_p, ctypes.c_size_t]
lib.rustyamp_link_cancel.argtypes = [ctypes.c_void_p, ctypes.c_uint64]
lib.rustyamp_link_free.argtypes = [ctypes.c_void_p]
lib.rustyamp_free_bytes.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
answers = {}


@ANSWERED
def answered(number, status, text, body, length):
    head = ctypes.string_at(text).decode()
    data = ctypes.string_at(body, length) if body else b""
    lib.rustyamp_free_string(text)
    lib.rustyamp_free_bytes(body, length)
    answers[number] = (status, head, data)


def until(test, seconds=10.0):
    deadline = time.time() + seconds
    while time.time() < deadline and not test():
        time.sleep(0.01)
    return test()


link = lib.rustyamp_link_new(json.dumps({"cache_dir": cache, "reports": True}).encode(), answered)
send = lambda body=b"", **fields: lib.rustyamp_link_send(link, json.dumps(fields).encode(), body, len(body))
tell = lambda **fields: lib.rustyamp_link_command(link, json.dumps(fields).encode())
one, two, three = send(b"abc", method="POST", url=base + "/a", headers={"X-Token": "t"}), send(url=base + "/none"), send(url="http://127.0.0.1:1/")
until(lambda: len(answers) == 3)
say(answers.get(one, [])[0::2] == (200, b"<abc>") and [a[2] for a in asked if a[1] == "/a"] == ["t"] and answers[two][0] == 404 and answers[three][0] == 0,
    f"requests are answered, and a server that is not there is said to be: {answers.get(three)}")
say(send() == 0 and tell(op="nonsense") == -1 and tell(op="remote", path="/socket") == -1, "what makes no sense is refused")
asked.clear()
tell(op="configure", server=base, headers={"X-Token": "u"}, account="me")
tell(op="report", path="/start", body={"ItemId": "x"}, counts=True, repeat={"path": "/progress", "body": {"ItemId": "x"}, "seconds": 5})
until(lambda: len(asked) >= 2, 8.0)
place = position(handle)
told = json.loads(asked[1][3]) if len(asked) > 1 else {}
say(asked[0][1:3] == ("/start", "u") and told.get("IsPaused") is False and abs(told["PositionTicks"] / 1e7 - place[1]) < 1.5,
    f"a report goes out, and later the place playback has got to: {told}, {place}")
command(handle, op="pause")
until(lambda: len(asked) >= 3, 8.0)
say(len(asked) > 2 and json.loads(asked[2][3])["IsPaused"] is True, "and that it is paused")
lib.rustyamp_link_free(link)
say(True, "the line is closed")

started = time.time()
# Told of nothing but what was asked for.
heard = []
@LISTENER
def few(text):
    heard.append(json.loads(ctypes.string_at(text))["event"])
    lib.rustyamp_free_string(text)
other = lib.rustyamp_new(json.dumps({"output": "null", "cache_dir": cache, "events": ["now_playing"]}).encode())
lib.rustyamp_set_listener(other, few)
command(other, op="set_queue", items=[{"id": 1, "path": files[0]}, {"id": 2, "path": files[1]}], index=0, position_ms=0)
time.sleep(1.5)
lib.rustyamp_free(other)
say(set(heard) == {"now_playing"}, f"told only of the events it asked for: {heard}")

lib.rustyamp_free(handle)
say(time.time() - started < 2.0, f"the engine stops in {1000 * (time.time() - started):.0f} ms")
before = len(events)
time.sleep(0.5)
say(len(events) == before, "and says nothing afterwards")

if session:
    # With nothing kept and a limit that leaves only what the server
    # makes on request, the next track is still analysed ahead: it is
    # asked for early, and played from what was asked for.
    fresh = tempfile.mkdtemp(prefix="rustyamp-capi-made-")
    atexit.register(shutil.rmtree, fresh, True)
    second = lib.rustyamp_new(json.dumps({"output": "null", "cache_dir": fresh,
                                          "jellyfin": {"server": session["server"], "token": session["token"]}}).encode())
    lib.rustyamp_set_listener(second, listener)
    command(second, op="ceiling", bits=96000)
    command(second, op="fades", mode="sweet")
    wait.seen = len(events)
    seen = wait.seen
    command(second, op="set_queue", items=[{"id": 60, "path": files[0]}, item(61, tracks[3])], index=0, position_ms=0)
    analysed = wait(lambda e: e["event"] == "analysed" and e["id"] == 61, 60.0)
    join = wait(lambda e: e["event"] == "join_planned", 30.0)
    say(analysed and join, f"under a limit, the next track is analysed ahead from what the server makes, and the join planned: {join}")
    command(second, op="next")
    quality = wait(lambda e: e["event"] == "quality" and e["id"] == 61, 20.0)
    time.sleep(1.0)
    at = position(second)
    say(quality and "opus" in quality["name"] and at and at[0] == 61 and at[1] > 0.3, f"and plays in that: {quality} {at}")
    lib.rustyamp_free(second)

print(f"{passed} of {passed + failed} checks passed")
sys.exit(1 if failed else 0)
