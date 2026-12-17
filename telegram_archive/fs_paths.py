"""Paths as the operating system resolves them."""

import os


def os_real_path(path: str) -> str:
    """The absolute path the operating system opens for ``path``.

    ``os.path.abspath`` drops ``..`` before it follows symlinks. POSIX follows
    each symlink first: with ``link -> other/child``, ``link/../x`` opens
    ``other/x``, not ``./x``, and SQLite does the same. ``os.path.realpath``
    resolves in the operating system's order. On Windows that order is lexical,
    and ``realpath`` follows it there too.
    """
    return os.path.realpath(path)
