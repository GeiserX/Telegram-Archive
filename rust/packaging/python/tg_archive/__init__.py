# SPDX-License-Identifier: GPL-3.0-or-later
"""TG Archive (formerly Telegram Archive): incremental Telegram backups you can browse.

The backup and the viewer are one native program, ``telegram-archive``. This
package installs it as the ``tg-archive`` command and keeps a small Python
surface::

    import asyncio

    from tg_archive import run_backup

    asyncio.run(run_backup())

``run_backup`` runs ``telegram-archive backup`` once, with the same environment
variables as the command line. The final ``telegram-archive`` 10.0.0 package
depends on this one and keeps ``import telegram_archive`` and the
``telegram-archive`` command working through 10.x.
"""

from tg_archive._binary import run_backup
from tg_archive._retired import UPGRADE_URL
from tg_archive._version import __version__

# Where an operator is sent when the session is not authorized.
LOGIN_DOCS_URL = "https://geiserx.github.io/TG-Archive/getting-started/telegram-login/"

__all__ = ["LOGIN_DOCS_URL", "UPGRADE_URL", "__version__", "run_backup"]
