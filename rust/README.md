# Rust workspace

Python still ships both applications. The [port plan](../docs/rust-rewrite/PLAN.md) lists the compatibility checks required before a switch.

From the repository root, install stable Rust with Clippy and rustfmt, Python 3.14 and uv. Run the workspace checks and the search comparison with these commands.

```sh
cd rust
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cd ..
uv sync --locked --no-install-project
uv run --no-sync python rust/parity/search.py
```

The comparison checks word detection and SQLite FTS5 query text against [the Python builder](../telegram_archive/db/fts.py). It covers each Unicode scalar individually and in a block and includes separate punctuation and mixed-language inputs. It does not measure database results or HTTP behavior. The PostgreSQL query uses the server's parser and needs separate database tests.
