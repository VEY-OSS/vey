#!/usr/bin/env python3

import socket
import ssl
import sys

cafile, host, port = sys.argv[1], sys.argv[2], int(sys.argv[3])


def client_context():
    ctx = ssl.create_default_context(cafile=cafile)
    ctx.check_hostname = True
    return ctx


def pump(outer, incoming, outgoing):
    data = outgoing.read()
    if data:
        outer.sendall(data)
    try:
        chunk = outer.recv(16384)
    except socket.timeout:
        return b""
    if chunk:
        incoming.write(chunk)
    return chunk


raw = socket.create_connection(("127.0.0.1", port), timeout=10)
outer = client_context().wrap_socket(raw, server_hostname=host)
outer.settimeout(10)

incoming = ssl.MemoryBIO()
outgoing = ssl.MemoryBIO()
inner = client_context().wrap_bio(incoming, outgoing, server_hostname=host)

while True:
    try:
        inner.do_handshake()
        break
    except ssl.SSLWantReadError:
        if pump(outer, incoming, outgoing) == b"" and outgoing.pending == 0:
            raise SystemExit("inner TLS handshake closed")
    except ssl.SSLWantWriteError:
        pump(outer, incoming, outgoing)

inner.write(
    f"GET /get HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n".encode()
)
while True:
    data = outgoing.read()
    if not data:
        break
    outer.sendall(data)

response = b""
while True:
    try:
        part = inner.read(4096)
    except ssl.SSLWantReadError:
        if pump(outer, incoming, outgoing) == b"" and incoming.pending == 0:
            break
        continue
    if not part:
        break
    response += part

status = response.split(b"\r\n", 1)[0]
if b" 200 " not in status:
    sys.stderr.buffer.write(response[:300] + b"\n")
    raise SystemExit(1)
