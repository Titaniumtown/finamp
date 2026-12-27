"""Streams a track from a real Jellyfin and downloads it, as the
application does both, and counts what comes from the server for it.

    downloads.py <librustyamp.so> <session.json>
"""
import ctypes
import json
import os
import shutil
import socket
import sys
import tempfile
import threading
import time

lib = ctypes.CDLL(os.path.abspath(sys.argv[1]))
session = json.load(open(sys.argv[2]))
HOST, PORT = session["server"].split("//", 1)[1].split(":")
came = [0]


def relay():
    """Passes everything on, and counts what the server sends."""
    listener = socket.create_server(("127.0.0.1", 0))

    def carry(a, b, count):
        try:
            while data := a.recv(65536):
                if count:
                    came[0] += len(data)
                b.sendall(data)
        except OSError:
            pass
        for s in (a, b):
            try:
                s.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass

    def serve():
        while True:
            a = listener.accept()[0]
            b = socket.create_connection((HOST, int(PORT)))
            threading.Thread(target=carry, args=(a, b, False), daemon=True).start()
            threading.Thread(target=carry, args=(b, a, True), daemon=True).start()

    threading.Thread(target=serve, daemon=True).start()
    return f"http://127.0.0.1:{listener.getsockname()[1]}"


ANSWERED = ctypes.CFUNCTYPE(None, ctypes.c_uint64, ctypes.c_int32, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_size_t)
lib.rustyamp_new.restype = lib.rustyamp_link_new.restype = ctypes.c_void_p
lib.rustyamp_new.argtypes = [ctypes.c_char_p]
lib.rustyamp_link_new.argtypes = [ctypes.c_char_p, ANSWERED]
lib.rustyamp_command.argtypes = lib.rustyamp_link_command.argtypes = [ctypes.c_void_p, ctypes.c_char_p]
lib.rustyamp_free.argtypes = lib.rustyamp_link_free.argtypes = lib.rustyamp_free_string.argtypes = [ctypes.c_void_p]
lib.rustyamp_free_bytes.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
lib.rustyamp_last_error.restype = ctypes.c_char_p

events, arrived = [], threading.Condition()


@ANSWERED
def answered(number, status, text, body, length):
    event = json.loads(ctypes.string_at(text))
    lib.rustyamp_free_string(text)
    lib.rustyamp_free_bytes(body, length)
    with arrived:
        events.append(event)
        arrived.notify_all()


failed = 0


def say(ok, what):
    global failed
    failed += not ok
    print(("PASS  " if ok else "FAIL  ") + what, flush=True)


server = relay()
work = tempfile.mkdtemp(prefix="rustyamp-jf-")
headers = {"Authorization": f'MediaBrowser Token="{session["token"]}"'}
shared = {"cache_dir": work, "user_agent": "check"}
engine = lib.rustyamp_new(json.dumps({**shared, "output": "null", "jellyfin": {"server": server, "token": session["token"]}}).encode())
link = lib.rustyamp_link_new(json.dumps(shared).encode(), answered)


def tell(command, handle, /, **fields):
    if command(handle, json.dumps(fields).encode()) != 0:
        raise RuntimeError(lib.rustyamp_last_error())


tell(lib.rustyamp_link_command, link, op="configure", server=server, headers=headers, account="me")


def play(track, revision):
    tell(lib.rustyamp_command, engine, op="set_queue", index=0, items=[{"id": 1, "jellyfin": {
        "id": track["id"], "seconds": track["seconds"], "bits_per_second": track["bits_per_second"],
        "container": track["container"], "revision": revision}}])


def download(track, name, path="File", ranged=True, revision=None):
    to = os.path.join(work, "mine", name)
    root = "Items" if path == "File" else "Audio"
    tell(lib.rustyamp_link_command, link, op="download", id=name, url=f"{server}/{root}/{track['id']}/{path}",
         headers=headers, to=to, ranged=ranged, **({"jellyfin": {"id": track["id"], "revision": revision}} if revision else {}))
    with arrived:
        arrived.wait_for(lambda: any(e.get("id") == name for e in events), 40)
        event = next((e for e in events if e.get("id") == name), {"event": "nothing"})
    return event, os.path.getsize(to) if os.path.exists(to) else None


def settled(most=30):
    """Waits until nothing has come for a second."""
    deadline, last, since = time.time() + most, came[0], time.time()
    while time.time() < deadline and time.time() - since < 1.0:
        time.sleep(0.05)
        if came[0] != last:
            last, since = came[0], time.time()
    return came[0]


try:
    first, second, third = session["tracks"][:3]
    play(first, "r1")
    before = settled()
    event, size = download(first, "streamed", revision="r1")
    say(event.get("from_cache") and size == first["bytes"] and came[0] - before < 5_000,
        f"streamed before: {size} bytes on the disk, {came[0] - before} from the server")

    before = came[0]
    play(second, "r1")
    time.sleep(0.05)
    event, size = download(second, "streaming", revision="r1")
    total = settled() - before
    say(size == second["bytes"] and total < 1.15 * size, f"while it is streamed: {size} on the disk, {total} from the server for both")

    before = came[0]
    event, size = download(third, "new", revision="r1")
    say(event["event"] == "downloaded" and size == third["bytes"], f"not heard yet: {size} on the disk, {came[0] - before} from the server")
    whole = open(os.path.join(work, "mine", "new"), "rb").read(4) == b"fLaC"
    say(whole and event.get("mime"), f"it is the file itself ({event.get('mime')})")

    event, size = download(third, "made", path="Universal?transcodingContainer=ogg&audioCodec=opus&audioBitRate=128000&container=ogg", ranged=False)
    say(event["event"] == "downloaded" and size and size < third["bytes"] / 2, f"made by the server: {size} bytes, {event}")
finally:
    lib.rustyamp_link_free(link)
    lib.rustyamp_free(engine)
    shutil.rmtree(work, True)
sys.exit(failed > 0)
