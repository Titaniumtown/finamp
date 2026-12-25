"""A link of a chosen speed between the engine and a server: a TCP
relay that lets bytes from the server through at so many a second, all
connections together, and changes that on a timetable.

    link.py <listen port> <server host:port> <timetable>

The timetable is `SECONDS:BYTES_PER_SECOND,...` from when the first
connection is made; 0 for no limit, -1 to carry nothing at all.
"""
import asyncio
import sys
import time

PORT = int(sys.argv[1])
HOST, _, SERVER_PORT = sys.argv[2].rpartition(":")
TIMETABLE = sorted((float(a), int(b)) for a, b in (step.split(":") for step in sys.argv[3].split(",")))
started = None
free_at = 0.0
carried = 0


def rate_now():
    since = time.monotonic() - started
    rate = TIMETABLE[0][1]
    for at, r in TIMETABLE:
        if since >= at:
            rate = r
    return rate


async def down(reader, writer):
    """Server to engine, at the link's speed."""
    global free_at, carried
    try:
        while True:
            data = await reader.read(16384)
            if not data:
                break
            at = 0
            while at < len(data):
                rate = rate_now()
                if rate < 0:
                    await asyncio.sleep(0.05)
                    continue
                piece = len(data) - at if rate == 0 else min(len(data) - at, max(rate // 25, 1))
                if rate > 0:
                    now = time.monotonic()
                    start = max(free_at, now)
                    free_at = start + piece / rate
                    await asyncio.sleep(free_at - now)
                writer.write(data[at:at + piece])
                await writer.drain()
                carried += piece
                at += piece
    except (ConnectionError, asyncio.CancelledError):
        pass
    finally:
        writer.close()


async def up(reader, writer):
    try:
        while data := await reader.read(16384):
            writer.write(data)
            await writer.drain()
    except (ConnectionError, asyncio.CancelledError):
        pass
    finally:
        writer.close()


async def connected(reader, writer):
    global started
    if started is None:
        started = time.monotonic()
    try:
        server_reader, server_writer = await asyncio.open_connection(HOST, int(SERVER_PORT))
    except OSError:
        writer.close()
        return
    await asyncio.gather(up(reader, server_writer), down(server_reader, writer))


async def main():
    server = await asyncio.start_server(connected, "127.0.0.1", PORT)
    print("ready", flush=True)
    async with server:
        await server.serve_forever()


try:
    asyncio.run(main())
except KeyboardInterrupt:
    pass
