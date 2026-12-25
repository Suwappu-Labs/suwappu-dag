#!/usr/bin/env python3
"""Fixed-delay TCP relay for emulating WAN latency between local validators.

    delay_proxy.py DELAY_MS LISTEN:TARGET [LISTEN:TARGET ...]

Each LISTEN port on 127.0.0.1 relays to TARGET on 127.0.0.1, holding every
chunk for DELAY_MS in each direction (order preserved per direction), so a
link's round-trip time is 2 x DELAY_MS plus processing. Used by
local-sat.sh (WAN_DELAY_MS) where `tc netem` is unavailable.
"""
import asyncio
import sys
import time


async def pump(reader, writer, delay):
    queue = asyncio.Queue()

    async def drain():
        while True:
            due, data = await queue.get()
            if data is None:
                break
            wait = due - time.monotonic()
            if wait > 0:
                await asyncio.sleep(wait)
            writer.write(data)
            await writer.drain()
        writer.close()

    task = asyncio.create_task(drain())
    try:
        while True:
            data = await reader.read(1 << 16)
            if not data:
                break
            await queue.put((time.monotonic() + delay, data))
    except (ConnectionError, OSError):
        pass
    await queue.put((0, None))
    try:
        await task
    except (ConnectionError, OSError):
        pass


async def serve(listen, target, delay):
    async def handle(c_reader, c_writer):
        try:
            t_reader, t_writer = await asyncio.open_connection("127.0.0.1", target)
        except OSError:
            c_writer.close()
            return
        await asyncio.gather(pump(c_reader, t_writer, delay), pump(t_reader, c_writer, delay))

    server = await asyncio.start_server(handle, "127.0.0.1", listen)
    async with server:
        await server.serve_forever()


async def main():
    delay = float(sys.argv[1]) / 1000.0
    pairs = [tuple(int(x) for x in a.split(":")) for a in sys.argv[2:]]
    await asyncio.gather(*(serve(l, t, delay) for l, t in pairs))


if __name__ == "__main__":
    asyncio.run(main())
