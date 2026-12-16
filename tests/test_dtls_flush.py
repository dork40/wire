import asyncio
import os
import sys
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

try:
    import wire_p2p  # noqa: F401  (installs the patches)
    from aiortc import rtcdtlstransport as dt
    from OpenSSL._util import ffi, lib
    HAVE = getattr(dt.RTCDtlsTransport, "_wire_fast_flush", False)
except Exception:
    HAVE = False


class _FakeSsl:
    def __init__(self):
        self._from_ssl = ffi.gc(lib.BIO_new(lib.BIO_s_mem()), lib.BIO_free)


class _FakeIce:
    def __init__(self):
        self.sent = []

    async def _send(self, data):
        self.sent.append(data)


def record(body: bytes) -> bytes:
    # DTLS 1.2 application_data record: type, version, epoch+seq, length.
    return bytes([23, 0xFE, 0xFD]) + bytes(8) + len(body).to_bytes(2, "big") + body


@unittest.skipUnless(HAVE, "aiortc/pyOpenSSL not available")
class FastDtlsFlushTest(unittest.TestCase):
    def make(self):
        t = dt.RTCDtlsTransport.__new__(dt.RTCDtlsTransport)
        t._ssl, t._transport = _FakeSsl(), _FakeIce()
        t._RTCDtlsTransport__tx_bytes = t._RTCDtlsTransport__tx_packets = 0
        return t

    def put(self, t, data):
        self.assertEqual(lib.BIO_write(t._ssl._from_ssl, data, len(data)), len(data))

    def test_empty_bio_sends_nothing_and_does_not_raise(self):
        t = self.make()
        asyncio.run(t._write_ssl())
        self.assertEqual(t._transport.sent, [])

    def test_records_are_packed_like_aiortc(self):
        t = self.make()
        recs = [record(bytes([i]) * 1100) for i in range(5)] + [record(b"x" * 30)]
        blob = b"".join(recs)
        self.put(t, blob)
        asyncio.run(t._write_ssl())
        self.assertEqual(t._transport.sent, list(dt.pack_dtls_records(blob)))
        self.assertEqual(b"".join(t._transport.sent), blob)
        self.assertEqual(t._RTCDtlsTransport__tx_packets, len(t._transport.sent))
        self.assertEqual(t._RTCDtlsTransport__tx_bytes, len(blob))
        asyncio.run(t._write_ssl())   # drained
        self.assertEqual(len(t._transport.sent), len(list(dt.pack_dtls_records(blob))))

    def test_more_than_one_buffer(self):
        t = self.make()
        blob = b"".join(record(b"y" * 1000) for _ in range(150))   # > 64 KiB
        self.put(t, blob)
        asyncio.run(t._write_ssl())
        self.assertEqual(b"".join(t._transport.sent), blob)


if __name__ == "__main__":
    unittest.main()
