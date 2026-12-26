#!/usr/bin/env python3
"""Checks that the engine moves to HTTP/3 with a server that offers it,
and does without it where it is offered and does not get through.

    check.py LIBRUSTYAMP.SO FILE1 FILE2 FILE3

Needs caddy. It serves the files on this machine over HTTPS, with a
certificate authority of its own in a scratch folder, on three ports:
one with HTTP/3, one that says it has HTTP/3 and has not, and later the
first again with HTTP/3 taken away. A fourth is reached through a
relay that can change the address the server sees the engine at, as a
change of network does, to check that the connection goes on."""
import ctypes, json, os, shutil, socket, subprocess, sys, tempfile, threading, time

lib = ctypes.CDLL(sys.argv[1])
files = sys.argv[2:5]
lib.rustyamp_new.restype = ctypes.c_void_p
lib.rustyamp_new.argtypes = [ctypes.c_char_p]
lib.rustyamp_free.argtypes = [ctypes.c_void_p]
lib.rustyamp_command.argtypes = [ctypes.c_void_p, ctypes.c_char_p]
lib.rustyamp_query.restype = ctypes.c_void_p
lib.rustyamp_query.argtypes = [ctypes.c_void_p, ctypes.c_char_p]
lib.rustyamp_free_string.argtypes = [ctypes.c_void_p]
lib.rustyamp_last_error.restype = ctypes.c_char_p
LISTENER = ctypes.CFUNCTYPE(None, ctypes.c_char_p)
lib.rustyamp_set_listener.argtypes = [ctypes.c_void_p, LISTENER]

events, failed = [], 0


@LISTENER
def listener(text):
    events.append(json.loads(text))


def say(ok, what):
    global failed
    failed += 0 if ok else 1
    print(("PASS  " if ok else "FAIL  ") + what, flush=True)


def command(handle, **fields):
    if lib.rustyamp_command(handle, json.dumps(fields).encode()) != 0:
        raise SystemExit("command refused: " + lib.rustyamp_last_error().decode())


def usage(handle):
    answer = lib.rustyamp_query(handle, b'{"q": "usage"}')
    text = ctypes.string_at(answer).decode()
    lib.rustyamp_free_string(answer)
    return json.loads(text)


def kept(id, seconds):
    until = time.time() + seconds
    while time.time() < until:
        if any(e["event"] == "kept" and e["id"] == id for e in events):
            return True
        time.sleep(0.05)
    return False


def caddy(work, quic):
    config = f"""{{
    admin off
    auto_https disable_redirects
    skip_install_trust
    storage file_system {work}/data
    servers :18443 {{
        protocols {"h1 h2 h3" if quic else "h1 h2"}
    }}
    servers :18444 {{
        protocols h1 h2
    }}
    default_sni 127.0.0.1
}}
https://127.0.0.1:18446 {{
    bind 127.0.0.2
    tls internal
    root * {work}/files
    file_server
    log {{
        output file {work}/access.log
        format json
    }}
}}
https://localhost:18443 {{
    tls internal
    root * {work}/files
    file_server
    log {{
        output file {work}/access.log
        format json
    }}
}}
https://localhost:18444 {{
    tls internal
    header Alt-Svc "h3=\\":18444\\"; ma=3600"
    root * {work}/files
    file_server
}}
"""
    open(f"{work}/Caddyfile", "w").write(config)
    server = subprocess.Popen(["caddy", "run", "--config", f"{work}/Caddyfile", "--adapter", "caddyfile"],
                              stdout=subprocess.DEVNULL, stderr=open(f"{work}/caddy.log", "a"))
    authority = f"{work}/data/pki/authorities/local/root.crt"
    for _ in range(100):
        if os.path.exists(authority) and subprocess.run(
                ["curl", "-s", "-o", "/dev/null", "--cacert", authority, "https://localhost:18443/0.flac"]).returncode == 0:
            return server, authority
        time.sleep(0.1)
    server.terminate()
    raise SystemExit("caddy did not start:\n" + open(f"{work}/caddy.log").read()[-1500:])


def protocols(work):
    """How each file was asked for, by the server's own account."""
    seen = {}
    for line in open(f"{work}/access.log"):
        entry = json.loads(line)["request"]
        if entry["method"] == "GET":
            seen.setdefault(entry["host"] + entry["uri"], set()).add(entry["proto"])
    return seen


class Relay:
    """127.0.0.1:18446 to the server's 127.0.0.2:18446, TCP and UDP: the
    same port, as that is where the server says its HTTP/3 is. `move` makes the
    UDP reach the server from another address from then on; `slow` holds
    what the server sends back, so that a fetch lasts."""

    def __init__(self):
        self.listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.down = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        for s in (self.listener, self.down):
            s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            s.bind(("127.0.0.1", 18446))
        self.listener.listen()
        self.client = None
        self.out = self.back = 0
        self.slow = 0.0
        self.moved = False
        self.handshakes_since_move = 0
        self.packets_since_move = 0
        self.up = self.upstream()
        threading.Thread(target=self.accept, daemon=True).start()
        threading.Thread(target=self.outward, daemon=True).start()

    def upstream(self):
        up = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        up.connect(("127.0.0.2", 18446))
        threading.Thread(target=self.inward, args=(up,), daemon=True).start()
        return up

    def move(self):
        self.moved = True
        self.up = self.upstream()

    def outward(self):
        while True:
            packet, self.client = self.down.recvfrom(65536)
            self.out += 1
            if self.moved:
                self.packets_since_move += 1
                # A long header: the start of a new connection.
                self.handshakes_since_move += 1 if packet[0] & 0x80 else 0
            self.up.send(packet)

    def inward(self, up):
        while True:
            packet = up.recv(65536)
            self.back += 1
            if self.slow:
                time.sleep(self.slow)
            if self.client:
                self.down.sendto(packet, self.client)

    def accept(self):
        while True:
            near, _ = self.listener.accept()
            far = socket.create_connection(("127.0.0.2", 18446))
            for a, b in ((near, far), (far, near)):
                threading.Thread(target=self.pump, args=(a, b), daemon=True).start()

    @staticmethod
    def pump(a, b):
        try:
            while data := a.recv(65536):
                b.sendall(data)
        except OSError:
            pass
        for s in (a, b):
            try:
                s.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass


work = tempfile.mkdtemp(prefix="rustyamp-http3-")
import atexit, shutil
atexit.register(shutil.rmtree, work, True)
os.mkdir(f"{work}/files")
for i, file in enumerate(files):
    shutil.copy(file, f"{work}/files/{i}.flac")
server, authority = caddy(work, True)
try:
    handle = lib.rustyamp_new(json.dumps({
        "cache_dir": f"{work}/cache", "output": "null", "headers": {},
        "trusted_certificates": [open(authority).read()],
    }).encode())
    if not handle:
        raise SystemExit(lib.rustyamp_last_error().decode())
    lib.rustyamp_set_listener(handle, listener)

    def item(id, port, file):
        host = "127.0.0.1" if port == 18446 else "localhost"
        return {"id": id, "url": f"https://{host}:{port}/{file}.flac", "seconds": 200.0, "extension": "flac",
                "cache_key": f"{port}-{file}"}

    command(handle, op="precache", items=[item(1, 18443, 0)])
    say(kept(1, 30), "a file is fetched over HTTPS from a server with a certificate of its own")
    time.sleep(1.0)
    say(usage(handle)["http3_servers"] == ["localhost:18443"], f"the server offered HTTP/3 and was shown to answer over it: {usage(handle)['http3_servers']}")
    command(handle, op="precache", items=[item(2, 18443, 1)])
    say(kept(2, 30), "the next file is fetched")
    seen = protocols(work)
    say(seen.get("localhost:18443/1.flac") == {"HTTP/3.0"}, f"over HTTP/3, by the server's account: {seen}")

    command(handle, op="precache", items=[item(3, 18444, 0)])
    say(kept(3, 30), "a file from a server that says it has HTTP/3 and has not is fetched all the same")
    time.sleep(6.0)
    say(usage(handle)["http3_servers"] == ["localhost:18443"], "and that server is not counted on for it")
    command(handle, op="precache", items=[item(4, 18444, 1)])
    say(kept(4, 30), "nor is the next file from it held up")

    # The network changes under a connection.
    relay = Relay()
    command(handle, op="precache", items=[item(6, 18446, 0)])
    say(kept(6, 30), "a file is fetched through the relay")
    time.sleep(1.0)
    say("127.0.0.1:18446" in usage(handle)["http3_servers"], f"and the server behind it answers over HTTP/3 ({relay.out} packets out, {relay.back} back)")
    relay.slow = 0.0004
    started = time.time()
    command(handle, op="precache", items=[item(7, 18446, 1)])
    time.sleep(1.5)
    relay.move()
    command(handle, op="network", id="another", online=True)
    ok = kept(7, 90)
    took = time.time() - started
    relay.slow = 0.0
    seen = protocols(work)
    say(ok and took > 2.5, f"a fetch under way when the network changes is finished, in {took:.1f} s")
    say(seen.get("127.0.0.1:18446/1.flac") == {"HTTP/3.0"}, f"all of it over HTTP/3: {seen.get('127.0.0.1:18446/1.flac')}")
    requests = sum(1 for line in open(f"{work}/access.log") if '"/1.flac"' in line and "127.0.0.1:18446" in line)
    say(relay.packets_since_move > 100 and relay.handshakes_since_move == 0,
        f"on the connection it had: {relay.packets_since_move} packets from the new address, {relay.handshakes_since_move} of them starting a connection, {requests} request(s)")
    command(handle, op="precache", items=[item(8, 18446, 2)])
    say(kept(8, 30) and "127.0.0.1:18446" in usage(handle)["http3_servers"] and relay.handshakes_since_move == 0,
        "and the next file comes over it too")

    # HTTP/3 stops getting through to the server that had it.
    server.terminate()
    server.wait()
    server, _ = caddy(work, False)
    started = time.time()
    command(handle, op="precache", items=[item(5, 18443, 2)])
    ok = kept(5, 40)
    say(ok, f"when HTTP/3 stops getting through the file comes the other way, after {time.time() - started:.1f} s")
    say("localhost:18443" not in usage(handle)["http3_servers"], "and the server is no longer counted on for it")
    lib.rustyamp_free(handle)
finally:
    server.terminate()
    server.wait()
    shutil.rmtree(work, ignore_errors=True)
print(f"{15 - failed} of 15 checks passed")
sys.exit(1 if failed else 0)
