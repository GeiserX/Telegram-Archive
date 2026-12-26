# Rust workspace

The native program runs the backup and viewer. The search and migration checks use a separate checkout of 9.14.2. The 9.x branch is `release/9.x`. See the [port plan](../docs/rust-rewrite/PLAN.md) and [upgrade procedure](../docs/operations/upgrading.md#upgrading-to-100).

From the repository root, install stable Rust with Clippy and rustfmt, Python 3.14 and uv. Run the workspace checks and the search comparison with these commands.

```sh
cd rust
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cd ..
git worktree add --detach /tmp/python-9.14.2 v9.14.2
TA_PYTHON_REFERENCE=/tmp/python-9.14.2 uv run --no-project --python 3.14 python rust/parity/search.py
```

The comparison checks word detection and SQLite FTS5 query text against [the Python builder of 9.14.2](https://github.com/GeiserX/Archive-TG/blob/v9.14.2/telegram_archive/db/fts.py). It covers each Unicode scalar individually and in a block and includes separate punctuation and mixed-language inputs. It does not measure database results or HTTP behavior. The PostgreSQL query uses the server's parser and needs separate database tests.
