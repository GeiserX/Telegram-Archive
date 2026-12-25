# Binary wheels

Install `telegram-archive` from PyPI. The native wheel provides
`archive-tg`, `telegram-archive` and `python -m telegram_archive`. Both
commands invoke `telegram_archive._binary:main`. The Python project at
the repository root is for comparison and rollback tests.

The PyPI package `archive-tg` is one `py3-none-any` wheel. It holds only its
metadata and the license, and depends on the same version of
`telegram-archive`. No file has two owners, so pip can install, upgrade and
remove either package.

## What the wheel holds

| Path | Purpose |
| --- | --- |
| `telegram_archive/_bin/telegram-archive[.exe]` | The program, built for one platform. Static on Linux. |
| `telegram_archive/web/templates/`, `web/static/` | The viewer page and assets, copied from `telegram_archive/web/`. |
| `telegram_archive/__init__.py` | `__version__`, `run_backup()`, `LOGIN_DOCS_URL`, `UPGRADE_URL`. |
| `telegram_archive/_binary.py` | Both console scripts and `python -m telegram_archive`. |
| `config.py`, `telegram_backup.py`, `web/main.py` | Raise `ImportError` with the upgrade link. |

The console script replaces itself with the program on POSIX, so signals and
exit codes are the program's own. The native executable resolves the packaged assets relative to its location unless `VIEWER_WEB_DIR` selects another directory. The wheel has no Python dependencies and needs Python 3.10 or newer.

`run_backup(config=None, *, env_file=None)` is a coroutine. It runs
`archive-tg [--env-file F] backup` once. `config` is an optional mapping
of environment variables. A non-zero exit raises `RuntimeError`. Passing a
Telegram client or `account_id` raises `TypeError`.

## Versions

There is one source for the version: `[project].version` in the root
`pyproject.toml`. `ta-export/build.rs` compiles it into
`archive-tg --version`, and `wheel.py` reads it for the file name, the
metadata and `__version__`. The checks below make sure all of these agree:

- `build` refuses a program that does not contain the version. This catches stale builds.
- `smoke` installs the wheel and compares both commands with `--version` and
  `python -m telegram_archive --version` with the version.
- `gate` accepts only a `vX.Y.Z` tag that equals `pyproject.toml`, is stable
  and is 10.0.0 or later.

## Platforms

| Rust target | Wheel tag |
| --- | --- |
| `x86_64-unknown-linux-musl` | `manylinux_2_17_x86_64.manylinux2014_x86_64.musllinux_1_2_x86_64` |
| `aarch64-unknown-linux-musl` | `manylinux_2_17_aarch64.manylinux2014_aarch64.musllinux_1_2_aarch64` |
| `x86_64-apple-darwin` | `macosx_10_12_x86_64` |
| `aarch64-apple-darwin` | `macosx_11_0_arm64` |
| `x86_64-pc-windows-msvc` | `win_amd64` |

`build` and `check` read the program's header. They refuse a program built for
another CPU, a dynamically linked Linux program, and a macOS program whose
minimum version is newer than its tag.

## Commands

```sh
python rust/packaging/wheel.py build --target aarch64-apple-darwin \
    --binary rust/target/aarch64-apple-darwin/release/telegram-archive --out dist
python rust/packaging/wheel.py smoke dist/*.whl --real
python rust/packaging/wheel.py wrapper --out dist
python rust/packaging/wheel.py check dist/*.whl
python -m unittest discover -s rust/packaging/tests -v
```

`smoke --real` also migrates a temporary SQLite archive and starts the
installed viewer on a free loopback port. All commands work offline.
Two builds from the same inputs give byte-identical wheels.

`.github/workflows/wheels.yml` runs these steps on a native runner for each
target. It uploads the wheels as run artifacts and publishes nothing.

The Linux upgrade job installs the published 9.14.2 package, then installs
each candidate package over it. It also installs each one in an empty
environment. The stable release workflow requires those jobs. It then uploads
`telegram-archive` first and `archive-tg` second through Trusted Publishing.

## Release downloads

`release_archives.py build vX.Y.Z --out DIR dist/*.whl` checks the full set of
wheels and packs each program for the GitHub Release page: `linux-amd64`,
`linux-arm64`, `macos-amd64` and `macos-arm64` as `.tar.gz`, `windows-amd64` as
`.zip`, and `checksums.txt`. It compiles nothing. Each archive keeps `_bin/`
beside `web/`, because the program finds the viewer page only in that layout.
`release_archives.py smoke ARCHIVE` unpacks one, migrates a temporary archive
and opens the viewer.
