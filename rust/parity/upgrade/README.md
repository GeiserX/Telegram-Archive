# Offline configuration comparison

This driver checks that the Rust loader reads every documented settings example the same way as the Python one. It finds each environment-variable combination that the docs, READMEs, example env files and compose file show. It replaces every value with a synthetic value of the same shape. Then it loads each combination twice, in a disposable directory: once with `telegram_archive.config.Config` and once with `ta_config::Config::from_env`. No server is contacted.

Run it from the checkout root with Python 3.14. The driver uses only the standard library. It never builds or downloads the Rust probe: you pass a trusted local build.

```sh
cargo build --manifest-path rust/Cargo.toml -p ta-config --example config_probe --offline
python3.14 -m rust.parity.upgrade.configs --inventory configs-inventory.json
python3.14 -m rust.parity.upgrade.configs --candidate rust/target/debug/examples/config_probe
python3.14 -m rust.parity.upgrade.configs --candidate rust/target/debug/examples/config_probe \
    --case 'env:.env.example#base' --case 'compose:telegram-backup:dotenv-example'
python3.14 -m unittest rust.parity.upgrade.test_configs
TA_CONFIG_PROBE=rust/target/debug/examples/config_probe python3.14 -m unittest rust.parity.upgrade.test_configs
```

`--list` prints the case names. `--inventory` writes the extracted combinations, the value shapes and the key sets each loader reads, and runs no loader. The exit status is 0 when every case matches, 1 when any case differs, and 2 when the run is invalid. A run is invalid when a probe crashes, times out or prints no projection, or when the candidate changes during the run.

## Sources

- **Example env files.** Each tracked `*.env.example`-style file gives one combination from its active lines. Each run of commented `# KEY=value` lines on consecutive lines gives one more: the active lines plus that run. A real `.env` and any untracked file are never read.
- **Compose files.** Each Telegram Archive service gives two combinations. In the first, compose finds no project `.env`. In the second, the project `.env` is a copy of `.env.example`. `${VAR:-default}` and the other interpolation forms follow compose rules, with an empty host environment. Services with `env_file` get the `.env` values underneath their `environment:` block. Commented entries and commented services give extra combinations. Services from other images, such as postgres and akou, are skipped and listed.
- **Markdown.** A fenced block in a dotenv, shell or YAML language gives one combination. Shell blocks contribute `KEY=value` prefixes, `export` lines and `-e`/`--env` options. A line with inline `` `KEY=value` `` spans gives one combination. A row of an environment-variable table gives one when its Default cell holds exactly one code span.
- **Issue key lists.** `--issue-keys FILE` adds key names collected from issues: one name per line, with `#` comments allowed. A line with a value is rejected. Each name is swept through 18 fixed synthetic value classes, such as empty, padded, underscore digits, fullwidth digits, `nan`, a 20-digit number and `none`.

Identical combinations are run once, and the inventory lists every source of each one. Env-file and dotenv-block combinations also run through a second transport. That transport writes a synthetic `.env`, keeping the example's quoting and inline comments, so each loader's own dotenv parser reads it.

## Synthetic values

A value from a closed public vocabulary is kept as written. These are booleans, enum words, chat and media types, MIME types, IANA zone names, language codes and `nan`/`inf`. Every other value is replaced by a deterministic substitute of the same shape:

- A chat id keeps its form (`-100` marked, negative or bare) and its length.
- A number stays on the same side of every clamp or range that either loader applies.
- A URL keeps its scheme, its user info, port, path and query, and its host kind: name, IPv4 or IPv6, including an unclosed bracket.
- A path keeps its depth and is moved under the scratch directory.
- A credential keeps its placeholder, hex or `whsec_` form.
- A cron expression keeps its operators.

Original values appear in the inventory only as a 12-character SHA-256 digest.

## What is compared

Both probes print the same JSON projection of every field the loaders resolve: accounts and their filters, proxy, paths, media, listener, webhook, transcription and viewer settings, plus derived byte sizes and the credential check. Each also prints the number of warnings it logged. The driver compares the projections and the directories each loader created. When one loader fails and the other does not, it reports only the outcome and the variable names in the error.

Paths are reported relative to the scratch directory. A value that can hold a credential or personal data is printed as the id of the synthetic value it matches, or as its length. Error messages are reduced to the known variable names they contain. A probe's stderr is never printed.

## Isolation

Each case runs twice at the same scratch path, with a minimal environment: `HOME` and `TMPDIR` point into the scratch directory, and no inherited settings are passed. When an example leaves `BACKUP_PATH` unset, the harness sets it inside the scratch directory, and the case records this. A case whose directories would resolve outside the scratch directory is skipped and reported.

The environment transport disables dotenv loading in both loaders. In the Python child, `dotenv` is stubbed, so the import-time `load_dotenv()` never reads a `.env` beside the checkout. On macOS each probe runs under `sandbox-exec`. Networking is denied, writes are allowed only inside the case directory, and reading a `.env` in the checkout or any parent directory is denied. The dotenv transport refuses a script candidate: a wrapper would start the real probe from the checkout, where `ta-config`'s `.env` discovery begins. On other systems, run the driver in a network-disabled environment.

## Resume after an interrupted download

`recover.py` checks that an archive left by a stopped Python 9.14.2 download finishes after the upgrade. A synthetic replay builds an Alembic-stamped archive with the Python transport of `rust.parity.backup`. A second Python sweep is stopped with SIGKILL while it holds the first 128 KiB of an MP4. Each side then gets a copy at the same path. The reference runs Python `migrate` and resumes with the Python transport. The candidate runs its own `migrate` and resumes with `rust-replay`. A last sweep must download nothing. Python reopens both archives with `migrate`, `check-media` and `status --json`.

```sh
cargo build --manifest-path rust/Cargo.toml -p ta-cli -p ta-backup --bins --offline
python3.14 -m rust.parity.upgrade.recover --candidate rust/target/debug/telegram-archive \
    --replay rust/target/debug/rust-replay
python3.14 -m pytest -q rust/parity/upgrade/test_recover.py
```

The `partial` case leaves the cut-short bytes in the killed process's private `.part` file. The `short-at-path` case moves them to the file's own chat path, the shape a direct download left. Each side must hold every message, a sync cursor at the last message and a downloaded media row whose path holds the full bytes. No file except that `.part` may still hold the cut-short bytes. The source tree must stay byte-identical.

In `short-at-path` the resume hard-links the complete download over the short file, so the chat path and its `_shared` copy are one file with two names. 9.x adds the size of each name to the storage total in `cached_stats`. v10 counts the file once. The driver accepts two candidate totals: the unchanged 9.x total, and the 9.x total minus the bytes of those extra names, computed from the candidate's tree. Any other total fails.

## First start and rollback

Record these checks separately from schema and viewer comparisons. Use synthetic fixtures only. A migration pass alone cannot establish account continuity.

| Case | Expected result |
| --- | --- |
| Stopped 9.x, expected account | The same account stays authorized on restart. Rollback to 9.14.2 remains possible. |
| 9.x still writing | Import stops and asks the operator to stop 9.x. |
| Empty `SESSION_NAME`, trailing slash, or last component `.` or `..` | Startup stops with a configuration error. Check each invalid form separately. |
| Configured phone differs | Resume fails. Only the newly created store is removed. Existing data stays unchanged and the next start retries import. |

## The published 9.14.2 image on a v10 archive

Someone who goes back from v10 to the published 9.14.2 image must not lose data. The 9.14.2 image must refuse the v10 archive or leave it unchanged. `images.py` checks this on the `v9.14.2` tag. It passes `--published-9 <image id>` to `compare.py`, which then:

1. makes a fresh copy of the old archive and upgrades it with the Rust `migrate`;
2. reads every row, schema object and backup file of that v10 archive;
3. starts the published 9.14.2 image on the copy with its own entrypoint and command, with no network, a read-only root and synthetic credentials, for at most `--published-9-seconds` (120 s by default);
4. reads the archive again and requires it to be identical (section `published-9-start`).

An unchanged archive counts only when the image really reached it: the entrypoint must print the line it prints when it opens the SQLite file or connects to PostgreSQL. A `docker run` that fails before then (exit 125, 126 or 127) is a finding, not a pass. Both verifiers, `images.py` and `rust/ci/upgrade_images.py`, require the section for `v9.14.2`.

`--published-9-command` replaces the image's command and keeps its entrypoint. It exists only for the red control: a command that changes a row or writes a file must turn the section red. `rust/ci/upgrade_images.py` refuses evidence from a run that used it.
