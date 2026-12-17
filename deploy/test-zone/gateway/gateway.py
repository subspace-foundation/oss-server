"""HTTP/3 WebTransport bridge between a browser and one configured game zone.

Browsers cannot send UDP, so the browser client opens a WebTransport session
here and its datagrams are relayed, one UDP socket per session, to the zone.
Run it with --help for the options; each one can also come from an environment
variable (GATEWAY_ZONE, GATEWAY_ORIGIN, ...), as a systemd unit passes them.

Copied from subspace-browser-client 0.1.0 (gateway/gateway.py, GPL-2.0-or-later,
https://github.com/subspace-foundation/subspace-browser-client) for the test
zone kit. Changed 2026-12-04 by the Open SubSpace contributors: --zone is
required (it no longer falls back to port 5000, which may be another zone on
the same machine), and the default port is 4543. Changed 2026-12-05: datagrams
up to 1024 bytes (oss-net's relay::MAX_DATAGRAM) instead of 520, so OpenSec's
larger datagrams pass too. Changed 2026-12-17: datagrams up to 1152 bytes, and
QUIC packets pinned at 1200 bytes, so packs download in larger slices. Changed
2026-12-17: the endpoint record is 8 bytes, ending with MAX_PACKET, so a browser
client asks the zone for no larger datagrams than this gateway carries.
"""

import argparse
import asyncio
import datetime
import hashlib
import ipaddress
import os
import socket
import struct
import time
from contextlib import suppress

from aioquic.asyncio import QuicConnectionProtocol, serve
from aioquic.h3.connection import H3_ALPN, H3Connection
from aioquic.h3.events import DatagramReceived, HeadersReceived
from aioquic.quic.configuration import QuicConfiguration
from aioquic.quic.events import ConnectionTerminated, ProtocolNegotiated, StreamReset

# The largest SubSpace datagram carried, each way, and stated to the browser client in the
# endpoint record. The client offers the zone min(1152, this, the browser's own
# datagrams.maxDatagramSize) as max_datagram (oss-client web/transport.mjs). A QUIC
# packet of QUIC_PACKET bytes carries a WebTransport datagram of up to 1177 bytes; this
# leaves 25 bytes of that for the QUIC and HTTP/3 overhead growing (a longer connection ID
# or session stream ID), because aioquic stops at a datagram that doesn't fit a packet and
# every later one waits behind it for the rest of the session.
MAX_PACKET = 1152
# The QUIC packet size MAX_PACKET is measured against (aioquic's max_datagram_size).
QUIC_PACKET = 1200
MAX_SESSIONS = 64
IDLE_SECONDS = 45
PACKETS_PER_SECOND = 250
BURST = 64


def endpoint_record(server_ip, local_port):
    """The record on the first unidirectional stream: the zone's IPv4 address (0 if not
    IPv4), this gateway's port towards it, and the largest datagram it carries, all
    big-endian. A 6-byte record without the limit tells a client 1024; clients from
    oss-client #529 on accept both, earlier ones only 6 bytes
    (oss-core docs/protocol/webtransport-gateway.md)."""
    return struct.pack("!IHH", server_ip, local_port, MAX_PACKET)


class ZoneSocket(asyncio.DatagramProtocol):
    def __init__(self, forward):
        self.forward = forward

    def datagram_received(self, data, addr):
        if 0 < len(data) <= MAX_PACKET:
            self.forward(data)


class Gateway(QuicConnectionProtocol):
    active_sessions = 0

    def __init__(self, *args, origins, zone, path, **kwargs):
        super().__init__(*args, **kwargs)
        self.origins = origins
        self.zone = zone
        self.path = path
        self.http = None
        self.stream = None
        self.udp = None
        self.opening = None
        self.expiry = None
        self.tokens = BURST
        self.updated = time.monotonic()

    def quic_event_received(self, event):
        if isinstance(event, ProtocolNegotiated) and event.alpn_protocol in H3_ALPN:
            self.http = H3Connection(self._quic, enable_webtransport=True)
        if isinstance(event, ConnectionTerminated):
            self.close_session()
            return
        if isinstance(event, StreamReset) and event.stream_id == self.stream:
            self.close_session()
        if self.http is None:
            return
        for message in self.http.handle_event(event):
            if isinstance(message, HeadersReceived):
                self.on_headers(message)
            elif (
                isinstance(message, DatagramReceived)
                and message.stream_id == self.stream
                and self.udp is not None
            ):
                self.to_zone(message.data)

    def on_headers(self, message):
        stream = message.stream_id
        if stream == self.stream:
            if message.stream_ended:
                self.close_session()
            return
        headers = dict(message.headers)
        if (
            headers.get(b":method") != b"CONNECT"
            or headers.get(b":protocol") != b"webtransport"
            or headers.get(b":path") != self.path
        ):
            self.http.send_headers(stream, [(b":status", b"404")], end_stream=True)
        elif headers.get(b"origin") not in self.origins:
            self.http.send_headers(stream, [(b":status", b"403")], end_stream=True)
        elif message.stream_ended or self.stream is not None or Gateway.active_sessions >= MAX_SESSIONS:
            self.http.send_headers(stream, [(b":status", b"429")], end_stream=True)
        else:
            self.stream = stream
            Gateway.active_sessions += 1
            log(f"session opened ({Gateway.active_sessions} active)")
            self.opening = asyncio.create_task(self.open_zone(stream))

    async def open_zone(self, stream):
        loop = asyncio.get_running_loop()
        try:
            udp, _ = await loop.create_datagram_endpoint(
                lambda: ZoneSocket(self.to_browser), remote_addr=self.zone
            )
        except OSError:
            if self.stream == stream:
                self.http.send_headers(stream, [(b":status", b"502")], end_stream=True)
                self.opening = None
                self.close_session()
                self.transmit()
            return
        if self.stream != stream:
            udp.close()
            return
        self.udp = udp
        self.opening = None
        self.refresh_expiry()
        self.http.send_headers(
            stream, [(b":status", b"200"), (b"sec-webtransport-http3-draft", b"draft02")]
        )
        # Report the game endpoint before the WASM session constructs its login.
        # This is a reliable, server-initiated WebTransport stream.
        endpoint = self.http.create_webtransport_stream(stream, is_unidirectional=True)
        local_port = udp.get_extra_info("sockname")[1]
        address = ipaddress.ip_address(self.zone[0])
        server_ip = int(address) if address.version == 4 else 0
        self._quic.send_stream_data(endpoint, endpoint_record(server_ip, local_port), end_stream=True)
        self.transmit()

    def refresh_expiry(self):
        if self.expiry is not None:
            self.expiry.cancel()
        self.expiry = asyncio.get_running_loop().call_later(IDLE_SECONDS, self.expire)

    def expire(self):
        self.close_session()
        self.close()

    def close_session(self):
        if self.expiry is not None:
            self.expiry.cancel()
            self.expiry = None
        if self.opening is not None:
            self.opening.cancel()
            self.opening = None
        if self.udp is not None:
            self.udp.close()
            self.udp = None
        if self.stream is not None:
            self.stream = None
            Gateway.active_sessions -= 1
            log(f"session closed ({Gateway.active_sessions} active)")

    def to_zone(self, data):
        if not 0 < len(data) <= MAX_PACKET:
            return
        now = time.monotonic()
        self.tokens = min(BURST, self.tokens + (now - self.updated) * PACKETS_PER_SECOND)
        self.updated = now
        if self.tokens >= 1:
            self.tokens -= 1
            self.udp.sendto(data)
            self.refresh_expiry()

    def to_browser(self, data):
        if self.stream is not None and self.udp is not None:
            self.http.send_datagram(self.stream, data)
            self.transmit()


def log(message):
    print(f"gateway: {message}", flush=True)


def resolve_zone(text):
    """host:port -> (IPv4 address, port). The endpoint record carries IPv4."""
    host, sep, port = text.rpartition(":")
    if not sep or not host or not port.isdigit() or not 0 < int(port) < 65536:
        raise SystemExit(f"--zone must be host:port, not {text!r}")
    try:
        infos = socket.getaddrinfo(host.strip("[]"), int(port), socket.AF_INET, socket.SOCK_DGRAM)
    except socket.gaierror as error:
        raise SystemExit(f"--zone {text}: {error}")
    return infos[0][4][0], int(port)


def self_signed(directory):
    """A certificate a browser accepts by hash (serverCertificateHashes): ECDSA
    P-256, valid for under 14 days. For trying the gateway out and for local
    tests; a public page should use a CA-signed certificate instead."""
    from cryptography import x509
    from cryptography.hazmat.primitives import hashes, serialization
    from cryptography.hazmat.primitives.asymmetric import ec
    from cryptography.x509.oid import NameOID

    key = ec.generate_private_key(ec.SECP256R1())
    name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "browser gateway")])
    now = datetime.datetime.now(datetime.timezone.utc)
    cert = (
        x509.CertificateBuilder()
        .subject_name(name)
        .issuer_name(name)
        .public_key(key.public_key())
        .serial_number(x509.random_serial_number())
        .not_valid_before(now - datetime.timedelta(minutes=5))
        .not_valid_after(now + datetime.timedelta(days=13))
        .add_extension(
            x509.SubjectAlternativeName([x509.DNSName("localhost"), x509.IPAddress(ipaddress.ip_address("127.0.0.1"))]),
            critical=False,
        )
        .sign(key, hashes.SHA256())
    )
    os.makedirs(directory, exist_ok=True)
    cert_path = os.path.join(directory, "self-signed.pem")
    key_path = os.path.join(directory, "self-signed.key")
    with open(cert_path, "wb") as f:
        f.write(cert.public_bytes(serialization.Encoding.PEM))
    with open(os.open(key_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "wb") as f:
        f.write(key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()))
    digest = hashlib.sha256(cert.public_bytes(serialization.Encoding.DER)).hexdigest()
    return cert_path, key_path, digest


async def reload_certificate(config, cert, key):
    """Picks up a renewed certificate (from Caddy or certbot, say) for new sessions."""
    seen = os.stat(cert).st_mtime, os.stat(key).st_mtime
    while True:
        await asyncio.sleep(600)
        with suppress(OSError):
            now = os.stat(cert).st_mtime, os.stat(key).st_mtime
            if now != seen:
                try:
                    config.load_cert_chain(cert, key)
                    seen = now
                    log("reloaded the TLS certificate")
                except Exception as error:  # a half-written renewal: try again later
                    log(f"could not reload the TLS certificate yet: {error}")


async def main(args):
    if not args.zone:
        raise SystemExit("--zone is required: the zone's game port as host:port, e.g. 127.0.0.1:5400")
    zone = resolve_zone(args.zone)
    origins = [o.strip().rstrip("/") for value in args.origin for o in value.split(",") if o.strip()]
    if not origins:
        raise SystemExit("--origin is required: the https:// address of the page that hosts the client")
    cert, key = args.cert, args.key
    if args.self_signed:
        cert, key, digest = self_signed(args.self_signed)
        log("self-signed certificate, valid 13 days; put this in the page's config.json as certHash:")
        print(digest, flush=True)
    elif not (cert and key):
        raise SystemExit("--cert and --key are required (or --self-signed DIR for a local test)")
    config = QuicConfiguration(
        is_client=False, alpn_protocols=H3_ALPN, max_datagram_frame_size=65536,
        idle_timeout=IDLE_SECONDS, max_datagram_size=QUIC_PACKET,
    )
    config.load_cert_chain(cert, key)
    server = await serve(
        args.bind, args.port, configuration=config, retry=True,
        create_protocol=lambda *a, **kw: Gateway(
            *a, origins={o.encode() for o in origins}, zone=zone, path=args.path.encode(), **kw
        ),
    )
    log(f"listening on UDP {args.bind}:{args.port}{args.path}, relaying to zone {zone[0]}:{zone[1]}, "
        f"for pages at {', '.join(origins)}")
    reloading = asyncio.create_task(reload_certificate(config, cert, key))
    try:
        await asyncio.Future()
    finally:
        reloading.cancel()
        server.close()


def env(name, default=None):
    return os.environ.get(f"GATEWAY_{name}", default)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--zone", default=env("ZONE"),
                        help="the zone's game port as host:port, e.g. 127.0.0.1:5400 (GATEWAY_ZONE)")
    parser.add_argument("--origin", action="append", default=[env("ORIGIN")] if env("ORIGIN") else [],
                        help="the page's origin, e.g. https://zone.example.org; repeat or comma-separate "
                             "for more than one (GATEWAY_ORIGIN)")
    parser.add_argument("--bind", default=env("BIND", "127.0.0.1"),
                        help="address to listen on; 0.0.0.0 for every interface (GATEWAY_BIND)")
    parser.add_argument("--port", type=int, default=int(env("PORT", "4543")), help="UDP port (GATEWAY_PORT)")
    parser.add_argument("--path", default=env("PATH_PREFIX", "/play/transport"),
                        help="the WebTransport path the page asks for (GATEWAY_PATH_PREFIX)")
    parser.add_argument("--cert", default=env("CERT"), help="TLS certificate chain, PEM (GATEWAY_CERT)")
    parser.add_argument("--key", default=env("KEY"), help="TLS private key, PEM (GATEWAY_KEY)")
    parser.add_argument("--self-signed", metavar="DIR", default=env("SELF_SIGNED"),
                        help="make a short-lived certificate in DIR and print its hash instead of "
                             "--cert/--key; for local tests (GATEWAY_SELF_SIGNED)")
    with suppress(KeyboardInterrupt):
        asyncio.run(main(parser.parse_args()))
