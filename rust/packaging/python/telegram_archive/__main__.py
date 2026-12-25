# SPDX-License-Identifier: GPL-3.0-or-later
"""``python -m telegram_archive ARGS`` runs ``telegram-archive ARGS``."""

from telegram_archive._binary import main

raise SystemExit(main())
