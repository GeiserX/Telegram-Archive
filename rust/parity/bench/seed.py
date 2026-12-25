# SPDX-License-Identifier: GPL-3.0-or-later
"""Run the 9.14.2 demo generator in its own process with fixed message dates."""

from datetime import datetime

from scripts import generate_dummy_db


class DemoClock(datetime):
    @classmethod
    def now(cls, tz=None):
        return datetime(2026, 1, 15, 12, tzinfo=tz)


if __name__ == "__main__":
    generate_dummy_db.datetime = DemoClock
    generate_dummy_db.main()
