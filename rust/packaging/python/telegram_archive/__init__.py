# SPDX-License-Identifier: GPL-3.0-or-later
"""Telegram Archive: incremental Telegram backups you can browse.

From 10.0 the backup and the viewer are one native program, ``telegram-archive``.
This package installs that program and keeps a small Python surface::

    import asyncio

    from telegram_archive import run_backup

    asyncio.run(run_backup())

``run_backup`` runs ``telegram-archive backup`` once, with the same environment
variables as the command line. ``Config`` and ``TelegramBackup`` were retired in
10.0. Pin ``telegram-archive<10`` to keep them.
"""

from telegram_archive._binary import run_backup
from telegram_archive._retired import UPGRADE_URL, retired
from telegram_archive._version import __version__

# Where an operator is sent when the session is not authorized.
LOGIN_DOCS_URL = "https://geiserx.github.io/Telegram-Archive/getting-started/telegram-login/"

__all__ = ["LOGIN_DOCS_URL", "UPGRADE_URL", "__version__", "run_backup"]

_RETIRED = {
    "Config": "telegram_archive.Config",
    "TelegramBackup": "telegram_archive.TelegramBackup",
}


def __getattr__(name):
    # ImportError, not AttributeError: "from telegram_archive import Config"
    # would turn an AttributeError into a generic message without the link.
    if name in _RETIRED:
        raise retired(_RETIRED[name])
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")
