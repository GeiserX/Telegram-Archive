# HTTP app cases

Recorded from the Python viewer on the small alignment archive, then replayed
against the Rust viewer with rust-anything:

```bash
rust-anything app replay <root> --build <repo>/rust/scripts/replay-viewer.sh
```

37/37 requests match: the HTML page, the service worker, account/chat/message
routes, search, media bytes, admin routes and the unknown-route case. Keys are
compared with `key-order` and dates with `timestamps`; the changes-feed cursor
is normalized because each process seals it with its own nonce.

The thumbnail request is deliberately not a case: Python and Rust generate
visually equivalent JPEGs with different encoders, so bytes cannot match. The
parity script checks its status, content type and decoded dimensions instead.
