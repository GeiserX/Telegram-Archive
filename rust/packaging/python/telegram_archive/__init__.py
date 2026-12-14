# SPDX-License-Identifier: GPL-3.0-or-later
"""The old import name, kept through 10.x by the final telegram-archive 10.0.0 package.

TG Archive is now the ``tg-archive`` package and ``import tg_archive``. This
module re-exports its Python surface so code that imports ``telegram_archive``
keeps working::

    import asyncio

    from telegram_archive import run_backup

    asyncio.run(run_backup())

``Config`` and ``TelegramBackup`` were retired in 10.0. Pin
``telegram-archive<10`` to keep them.
"""

from tg_archive import LOGIN_DOCS_URL, UPGRADE_URL, __version__, run_backup
from tg_archive._retired import retired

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
