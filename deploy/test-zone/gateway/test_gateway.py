"""Offline tests of the test-zone gateway's datagram limits."""

import asyncio
import sys
import unittest
from unittest.mock import Mock, call, patch

# Only the protocol base class is needed to construct a Gateway.
with patch.dict(sys.modules, {
    "aioquic.asyncio": Mock(QuicConnectionProtocol=object),
    "aioquic.h3.connection": Mock(),
    "aioquic.h3.events": Mock(),
    "aioquic.quic.configuration": Mock(),
    "aioquic.quic.events": Mock(),
}):
    import gateway


class DatagramTests(unittest.TestCase):
    def test_packet_sizes(self):
        self.assertEqual(gateway.MAX_PACKET, 1152)
        self.assertEqual(gateway.QUIC_PACKET, 1200)

        # Stop startup before loading certificates or serving.
        args = Mock(zone="zone:5400", origin=["https://example.org"], self_signed=None)
        with patch.object(gateway, "resolve_zone"), patch.object(
            gateway, "QuicConfiguration", side_effect=SystemExit
        ) as configure:
            with self.assertRaises(SystemExit):
                asyncio.run(gateway.main(args))
        self.assertEqual(configure.call_args.kwargs["max_datagram_size"], 1200)

    def test_endpoint_record(self):
        # zone IPv4, the gateway's port towards it, then the gateway's own limit
        record = gateway.endpoint_record(0xC0000201, 40001)
        self.assertEqual(len(record), 8)
        self.assertEqual(record, bytes([192, 0, 2, 1, 0x9C, 0x41, 0x04, 0x80]))
        self.assertEqual(int.from_bytes(record[6:], "big"), gateway.MAX_PACKET)

    def test_zone_to_browser(self):
        forward = Mock()
        zone = gateway.ZoneSocket(forward)
        for size in (0, 1, 1152, 1153):
            zone.datagram_received(bytes(size), None)
        self.assertEqual(forward.call_args_list, [call(bytes(1)), call(bytes(1152))])

    def test_browser_to_zone(self):
        session = gateway.Gateway(origins=set(), zone=None, path=b"/")
        session.udp = Mock()
        session.refresh_expiry = Mock()
        for size in (0, 1, 1152, 1153):
            session.to_zone(bytes(size))
        self.assertEqual(session.udp.sendto.call_args_list, [call(bytes(1)), call(bytes(1152))])
