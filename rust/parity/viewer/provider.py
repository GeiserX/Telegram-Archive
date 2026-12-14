# SPDX-License-Identifier: GPL-3.0-or-later
"""Loopback-only discovery and one-use OIDC code exchange for the full suite."""

import base64
import hashlib
import hmac
import ipaddress
import json
import re
import secrets
import threading
from contextlib import contextmanager
from datetime import UTC, datetime, timedelta
from http.server import BaseHTTPRequestHandler, ThreadingHTTPSServer
from urllib.parse import parse_qs, urlencode

from .scenarios import EPOCH

REDIRECT = "https://viewer.invalid/api/oidc/callback"
HOST = "127.0.0.1"


def encode(data):
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


def certificate(home):
    from cryptography import x509
    from cryptography.hazmat.primitives import hashes, serialization
    from cryptography.hazmat.primitives.asymmetric import ec

    key = ec.generate_private_key(ec.SECP256R1())
    name = x509.Name([x509.NameAttribute(x509.NameOID.COMMON_NAME, HOST)])
    now = datetime.now(UTC)
    cert = (
        x509.CertificateBuilder()
        .subject_name(name)
        .issuer_name(name)
        .public_key(key.public_key())
        .serial_number(x509.random_serial_number())
        .not_valid_before(now - timedelta(days=1))
        .not_valid_after(now + timedelta(days=1))
        .add_extension(x509.SubjectAlternativeName([x509.IPAddress(ipaddress.ip_address(HOST))]), critical=False)
        .sign(key, hashes.SHA256())
    )
    pem = home / "provider.pem"
    pem.write_bytes(cert.public_bytes(serialization.Encoding.PEM))
    private = home / "provider.key"
    private.write_bytes(
        key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption())
    )
    return pem, private


class Provider:
    def __init__(self, issuer, secret):
        self.issuer = issuer
        self.secret = secret
        self.pending = {}

    def sign(self, value):
        return encode(hmac.digest(self.secret.encode(), value.encode(), "sha256"))

    def login(self, location, cookie):
        # Require the cookie and redirect to bind the same random values.
        body, _, signature = cookie.partition(".")
        if not hmac.compare_digest(signature, self.sign(body)):
            raise AssertionError("invalid OIDC state signature")
        raw = base64.urlsafe_b64decode(body + "=" * (-len(body) % 4))
        if encode(raw) != body:
            raise AssertionError("noncanonical OIDC state encoding")
        data = json.loads(raw)
        state, nonce, verifier = data["s"], data["n"], data["v"]
        if not all(re.fullmatch(r"[A-Za-z0-9_-]{32}", value) for value in (state, nonce)):
            raise AssertionError("invalid OIDC state or nonce")
        if not re.fullmatch(r"[A-Za-z0-9_-]{64}", verifier) or data["e"] != EPOCH + 600:
            raise AssertionError("invalid OIDC verifier or expiry")
        challenge = encode(hashlib.sha256(verifier.encode()).digest())
        query = urlencode(
            {
                "response_type": "code",
                "client_id": "sample",
                "redirect_uri": REDIRECT,
                "scope": "openid email profile",
                "state": state,
                "nonce": nonce,
                "code_challenge": challenge,
                "code_challenge_method": "S256",
            }
        )
        if location != f"{self.issuer}/authorize?{query}" or state == nonce:
            raise AssertionError("unexpected OIDC authorization redirect")
        code = secrets.token_urlsafe(24)
        self.pending[code] = (nonce, verifier)
        # Keep all other fields, spelling and whitespace in the comparison.
        for field, value in (("state", state), ("nonce", nonce), ("verifier", verifier)):
            raw = raw.replace(value.encode(), f"<{field}>".encode())
        return state, code, encode(raw) + ".<signature>"

    def exchange(self, fields, authorization):
        expected = "Basic " + base64.b64encode(f"sample:{self.secret}".encode()).decode()
        code = fields.get("code", [""])[0]
        if code not in self.pending or authorization != expected:
            return None
        nonce, verifier = self.pending[code]
        if fields != {
            "code": [code],
            "grant_type": ["authorization_code"],
            "redirect_uri": [REDIRECT],
            "code_verifier": [verifier],
        }:
            return None
        del self.pending[code]
        claims = {
            "iss": self.issuer,
            "aud": "sample",
            "exp": EPOCH + 300,
            "iat": EPOCH,
            "sub": "sample",
            "nonce": nonce,
            "email": "sample@example.invalid",
            "email_verified": True,
        }
        token = encode(b'{"alg":"HS256","typ":"JWT"}') + "." + encode(json.dumps(claims).encode())
        return {"id_token": token + "." + self.sign(token)}


@contextmanager
def provider(home, secret):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def reply(self, data):
            body = json.dumps(data).encode()
            self.send_response(200 if data else 400)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self):
            if self.path != "/.well-known/openid-configuration":
                return self.send_error(404)
            self.reply(
                {
                    "issuer": issuer,
                    "authorization_endpoint": issuer + "/authorize",
                    "token_endpoint": issuer + "/token",
                    "end_session_endpoint": issuer + "/logout",
                }
            )

        def do_POST(self):
            if self.path != "/token":
                return self.send_error(404)
            fields = parse_qs(self.rfile.read(int(self.headers["Content-Length"])).decode(), keep_blank_values=True)
            self.reply(mock.exchange(fields, self.headers.get("Authorization")))

    pem, private = certificate(home)
    with ThreadingHTTPSServer((HOST, 0), Handler, certfile=pem, keyfile=private) as server:
        issuer = f"https://{HOST}:{server.server_port}"
        mock = Provider(issuer, secret)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield (
                mock,
                {
                    "SSL_CERT_FILE": str(pem),
                    "OIDC_ISSUER": issuer,
                    "OIDC_CLIENT_ID": "sample",
                    "OIDC_CLIENT_SECRET": secret,
                    "OIDC_REDIRECT_URI": REDIRECT,
                    "OIDC_ADMIN_USERS": "sample@example.invalid",
                },
            )
        finally:
            server.shutdown()
            thread.join()
