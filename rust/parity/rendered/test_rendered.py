# SPDX-License-Identifier: GPL-3.0-or-later
"""Unit tests for the rendered parity driver's wire compatibility."""

import unittest

import httpx

from rust.parity.rendered import __main__ as driver
from rust.parity.viewer.wire import Peer


class _FakeClient:
    def __init__(self, response):
        self._response = response

    def get(self, url, headers=None):
        return self._response

    def close(self):
        pass


class _TwoArgPeer:
    def __init__(self, response):
        self.client = _FakeClient(response)
        self.seen_case = None

    def headers(self, response, case):
        self.seen_case = case
        return {"content-type": [response.headers["content-type"]]}


class RequestHeadersTests(unittest.TestCase):
    def _response(self):
        return httpx.Response(
            200,
            content=b"ok",
            headers={"content-type": "application/octet-stream", "content-length": "2"},
        )

    def test_request_matches_one_arg_peer_headers(self):
        peer = Peer("http://127.0.0.1:1", b"k" * 32)
        try:
            peer.client.close()
            peer.client = _FakeClient(self._response())
            fields, body, _, _ = driver.request(peer, "/media/chat/1_photo")
            self.assertEqual(body, b"ok")
            self.assertEqual(fields["content-length"], ["2"])
        finally:
            peer.close()

    def test_request_passes_case_to_two_arg_peer_headers(self):
        peer = _TwoArgPeer(self._response())
        fields, body, _, _ = driver.request(peer, "/media/chat/1_photo")
        self.assertEqual(body, b"ok")
        self.assertEqual(fields["content-type"], ["application/octet-stream"])
        self.assertIsNotNone(peer.seen_case)
        self.assertEqual(peer.seen_case.url, "/media/chat/1_photo")
        self.assertEqual(peer.seen_case.status, 200)


if __name__ == "__main__":
    unittest.main()
