# SPDX-License-Identifier: GPL-3.0-or-later
"""``python -m tg_archive ARGS`` runs ``telegram-archive ARGS``."""

from tg_archive._binary import main

raise SystemExit(main())
