# SPDX-License-Identifier: GPL-3.0-or-later
"""The one message every retired 9.x Python name raises."""

UPGRADE_URL = "https://geiserx.github.io/Telegram-Archive/operations/upgrading/"


def retired(name):
    return ImportError(
        f"{name} was removed in Telegram Archive 10.0, which runs as the native "
        f"telegram-archive program. Use the command line or run_backup(), or pin "
        f"telegram-archive<10 to keep the Python API. See {UPGRADE_URL}",
        name=name,
    )
