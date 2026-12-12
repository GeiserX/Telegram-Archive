# SPDX-License-Identifier: GPL-3.0-or-later
"""Isolated, test-only Python reference process. Run from the repository root."""

import json
import os
import time
from datetime import datetime
from pathlib import Path

import uvicorn
from fastapi.routing import APIRoute
from starlette.routing import Mount, Route, WebSocketRoute
from starlette.staticfiles import StaticFiles


def discover(app):
    routes = []
    for route in app.routes:
        if isinstance(route, Mount) and isinstance(route.app, StaticFiles):
            # A mount has no method table. StaticFiles serves these two verbs.
            for method in ("GET", "HEAD"):
                routes.append(("mount", method, route.path + "/{path}"))
        elif isinstance(route, WebSocketRoute):
            routes.append(("socket", "WS", route.path))
        elif isinstance(route, Route) and route.methods:
            kind = "application" if isinstance(route, APIRoute) else "framework"
            routes.extend((kind, method, route.path) for method in sorted(route.methods))
        else:
            raise ValueError(f"unclassified route {route!r}")
    return routes


def main():
    from telegram_archive import message_utils
    from telegram_archive.web import main as viewer

    # Leave the event loop's monotonic clock alone. All ORM defaults call
    # message_utils.utcnow_naive, including ones bound before this patch.
    epoch = int(os.environ["PARITY_EPOCH"])

    class Clock(datetime):
        @classmethod
        def now(cls, tz=None):
            return datetime.fromtimestamp(epoch, tz)

    message_utils.datetime = Clock
    time.time = lambda: float(epoch)
    Path(os.environ["HOME"], "routes.json").write_text(json.dumps(discover(viewer.app)))
    uvicorn.run(
        viewer.app, host="127.0.0.1", port=int(os.environ["VIEWER_PORT"]), log_level="error", proxy_headers=False
    )


if __name__ == "__main__":
    main()
