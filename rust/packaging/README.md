# Binary wheels

From 10.0, `pip install tg-archive` installs the native `telegram-archive`
program as the `tg-archive` command. The viewer is part of it, as
`tg-archive viewer`. These files build that wheel and the final
`telegram-archive` 10.0.0 bridge. The Python project at the repository root is
used for comparison and rollback tests.

## Two distributions, no shared file

| Distribution | Versions | Installs |
| --- | --- | --- |
| `tg-archive` | 10.0.0 and later, one wheel per platform | `tg_archive/`, the `tg-archive` command |
| `telegram-archive` | 10.0.0 only, `py3-none-any` | `telegram_archive/`, the `telegram-archive` command; requires `tg-archive>=10.0.0,<11` |

The `telegram-archive` command and `import telegram_archive` live in the
bridge, not in `tg-archive`. Every 9.x wheel installs `bin/telegram-archive`
and `telegram_archive/`. When pip removes a package, it deletes every file in
that package's RECORD and does not check whether another package wrote the
file since. If `tg-archive` installed either name, these cases would delete
part of it:

- `pip install --upgrade telegram-archive` from 9.x. pip installs `tg-archive`
  first, then removes 9.x.
- `pip install tg-archive` beside 9.x, then `pip uninstall telegram-archive`.
- `pip uninstall telegram-archive` after the upgrade.

With no shared file, each case leaves `tg-archive` whole. Removing the bridge
removes only the old command and the old import name.

## What the wheels hold

| Path | Purpose |
| --- | --- |
| `tg_archive/_bin/telegram-archive[.exe]` | The program, built for one platform. Static on Linux. |
| `tg_archive/web/templates/`, `web/static/` | The viewer page and assets, copied from `telegram_archive/web/`. |
| `tg_archive/__init__.py` | `__version__`, `run_backup()`, `LOGIN_DOCS_URL`, `UPGRADE_URL`. |
| `tg_archive/_binary.py` | The `tg-archive` console script and `python -m tg_archive`. |
| bridge `telegram_archive/__init__.py`, `__main__.py` | Re-export `tg_archive`; `python -m telegram_archive` and the `telegram-archive` command run the same program. |
| bridge `config.py`, `telegram_backup.py`, `web/main.py` | Raise `ImportError` with the upgrade link, as do `Config` and `TelegramBackup`. |

The console script replaces itself with the program on POSIX, so signals and
exit codes are the program's own. The native executable resolves the packaged
assets relative to its location unless `VIEWER_WEB_DIR` selects another
directory. `tg-archive` has no Python dependencies. Both wheels need Python
3.10 or newer.

`run_backup(config=None, *, env_file=None)` is a coroutine. It runs
`telegram-archive [--env-file F] backup` once. `config` is an optional mapping
of environment variables. A non-zero exit raises `RuntimeError`. Passing a
Telegram client or `account_id` raises `TypeError`.

## Versions

There is one source for the `tg-archive` version: `[project].version` in the
root `pyproject.toml`, whose `[project].name` must be `tg-archive`.
`ta-export/build.rs` compiles it into `telegram-archive --version`, and
`wheel.py` reads it for the file name, the metadata and `__version__`. The
checks below make sure all of these agree:

- `build` refuses a program that does not contain the version. This catches stale builds.
- `smoke` installs the wheel and compares `tg-archive --version` and
  `python -m tg_archive --version` with `telegram-archive <version>`.
- `gate` accepts only a `vX.Y.Z` tag that equals `pyproject.toml`, is stable
  and is 10.0.0 or later. `gate --bridge` also requires 10.0.0, the only
  version the bridge is published for.

The bridge's version, requirement and description are constants in `wheel.py`.
It takes the license, authors and links from `pyproject.toml`.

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
python rust/packaging/wheel.py check dist/*.whl
python rust/packaging/wheel.py smoke dist/*.whl --real
python rust/packaging/wheel.py bridge --out bridge
python rust/packaging/wheel.py check-bridge bridge/*.whl
python rust/packaging/wheel.py legacy --out legacy
python rust/packaging/wheel.py disjoint dist/*.whl bridge/*.whl legacy/*.whl
python rust/packaging/wheel.py upgrade dist/*.whl bridge/*.whl [--legacy telegram_archive-9.x.whl]
python -m unittest discover -s rust/packaging/tests -v
```

`smoke --real` also migrates a temporary SQLite archive and starts the
installed viewer on a free loopback port. `disjoint` reads the wheels and
refuses two distributions that would install the same import name, data path
or command, ignoring case. `upgrade` uses real pip, offline, in four fresh
venvs: upgrade from 9.x, removal of the bridge, 9.x beside `tg-archive` and
then removed, and a fresh install by the old name. After each step it checks
every installed file against its package's RECORD hash. `legacy` builds a
synthetic 9.x wheel with the 9.x layout. All commands work offline. Two builds
from the same inputs give byte-identical wheels.

`.github/workflows/wheels.yml` runs these steps on a native runner for each
target. The Linux x86_64 runner also repeats `disjoint` and `upgrade` with the
newest published 9.x wheel. The release workflow publishes `tg-archive`
through trusted publishing, then the bridge once, for 10.0.0.
