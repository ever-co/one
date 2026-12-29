#!/usr/bin/env python3
"""Private test transport from an offline guest to a temporary One server.

Connects only to the fixture's loopback port. A dedicated virtio serial stream
carries the one-use server bootstrap and multiplexes agent TCP connections.
No API keys, URLs or terminal output are exchanged on the workload channel.
"""
import asyncio
import os
from pathlib import Path
import re
import struct


HEADER = struct.Struct("!HH")
OPEN = 65535
CHUNK = 16384


async def relay():
    match = re.fullmatch(r"http://127\.0\.0\.1:(\d{1,5})", os.environ["ONE_URL"])
    if (not match or not 1 <= int(match[1]) <= 65535
            or not str(Path.cwd()).startswith("/tmp/one-gitops-") or Path.cwd() != Path.home()):
        raise ValueError("Requires the isolated node test launcher")
    port = int(match[1])
    path = Path(os.environ["ONE_TEST_EXCHANGE"]) / "agent.sock"
    if not path.is_socket() or path.is_symlink() or path.parent.stat().st_mode & 0o077:
        raise ValueError("Expected the test guest's socket in a private directory")
    source, serial = await asyncio.open_unix_connection(str(path))
    token = os.environ.pop("ONE_AGENT_TOKEN").encode()
    if not 1 <= len(token) <= 4096:
        raise ValueError("Missing or invalid test server bootstrap")
    serial.write(HEADER.pack(0, len(token)) + token)
    del token
    await serial.drain()
    clients = {}

    async def replies(channel, reader, writer):
        try:
            while data := await reader.read(CHUNK):
                serial.write(HEADER.pack(channel, len(data)) + data)
                await serial.drain()
        except ConnectionError:
            pass
        finally:
            writer.close()
            # A canceled reader must not close a newer connection reusing its slot.
            if channel in clients and clients[channel][0] is writer:
                clients.pop(channel)
                serial.write(HEADER.pack(channel, 0))

    try:
        while True:
            channel, size = HEADER.unpack(await source.readexactly(HEADER.size))
            if not 1 <= channel <= 31:
                raise ValueError("Unexpected guest stream")
            if size == OPEN:
                if channel in clients:
                    raise ValueError("Repeated guest stream")
                reader, writer = await asyncio.open_connection("127.0.0.1", port)
                clients[channel] = (writer, asyncio.create_task(replies(channel, reader, writer)))
            elif not size:
                if conn := clients.pop(channel, None):
                    conn[1].cancel()
                    conn[0].close()
            elif size <= CHUNK:
                data = await source.readexactly(size)
                if channel in clients:
                    writer, _ = clients[channel]
                    writer.write(data)
                    await writer.drain()
            else:
                raise ValueError("Guest frame too large")
    finally:
        serial.close()
        for writer, task in clients.values():
            task.cancel()
            writer.close()
        clients.clear()


if __name__ == "__main__":
    asyncio.run(relay())
