# Contributing to Telegram-Archive

Thank you for considering contributing to Telegram-Archive!

## Quick Start

1. Fork the repository
2. Clone your fork:

   ```bash
   git clone https://github.com/YOUR_USERNAME/Telegram-Archive.git
   cd Telegram-Archive
   ```

3. Install the Rust toolchain (1.97 or newer):

   ```bash
   rustup toolchain install 1.97.1
   rustup component add rustfmt clippy
   ```

4. Copy the environment file:

   ```bash
   cp .env.example .env
   # Edit .env with your Telegram API credentials (for backup testing only)
   ```

5. Build and test:

   ```bash
   cargo build
   cargo test --lib
   ```

## Development Workflow

### Branch Naming

- `feat/` — New features
- `fix/` — Bug fixes
- `docs/` — Documentation updates
- `refactor/` — Code refactoring
- `test/` — Test additions/updates

### Commit Messages

We follow [Conventional Commits](https://www.conventionalcommits.org/):

```
type(scope): description
```

Types: `feat`, `fix`, `docs`, `style`, `refactor`, `test`, `chore`, `ci`

Examples:

- `feat(viewer): add message search`
- `fix(backup): handle timezone-aware datetimes in updates`
- `docs(readme): update Docker configuration section`

### Pull Requests

1. Create a feature branch from `main` (the default branch)
2. Make your changes
3. Run tests: `cargo test --lib`
4. Run linting: `cargo clippy --all-targets -- -D warnings`
5. Check formatting: `cargo fmt --check`
6. Submit a PR with a clear description using the PR template

## Code Style

- Follow standard Rust style (enforced by `rustfmt`)
- Prefer clear ownership and error propagation with `anyhow`/`thiserror`
- Keep functions focused and testable
- Add comments only for complex logic or ported behaviour that is not obvious

### Formatting and Linting

```bash
# Check formatting
cargo fmt --check

# Auto-format
cargo fmt

# Check for lint issues
cargo clippy --all-targets -- -D warnings
```

## Data Consistency Rules

When modifying database code, verify:

- Datetime values are naive UTC and serialize without a `Z` suffix
- All SQL uses portable `?` placeholders bound through `crate::db::Bind`
  (PostgreSQL rewrites them to `$n`)
- Media filenames keep the gated `sanitize_media_filename` /
  `build_media_filename` behavior recorded in
  `docs/rust/historical/message-utils-rs`
- The schema is frozen at Alembic revision `044`; do not change
  `src/db/sql/schema.*.sql` without a migration plan

See [docs/rust/RULES.md](docs/rust/RULES.md) for the port rules.

## Testing

```bash
# Run all library tests
cargo test --lib

# Run the integration tests
cargo test

# Build the release binary used by the browser smoke test
cargo build --release --bin telegram-archive
node tests/browser/smoke.mjs
```

Recorded CLI/HTTP replay evidence lives under `tests/app-cases/` and
`tests/http-cases/`; the scripts that need the historical Python viewer are
non-executable archives under `docs/rust/historical/`.

### When to Add Tests

- Fixing a bug — write a test that would have caught it
- Adding DB operations — test data type handling
- Modifying config parsing — test edge cases
- Adding new features — test happy path and error cases

## Project Structure

```
Cargo.toml / Cargo.lock   Rust crate (package telegram-archive)
src/                     Rust implementation
├── main.rs / cli.rs      Entry point and command parsing
├── config.rs             Environment variable handling
├── db/                   Adapter, schema and SQL snapshots
├── telegram/             grammers client, backup and listener
├── web/                  Axum viewer routes
└── html_export.rs        One-chat HTML export (embeds web/static/export)
tests/                   Rust integration tests and replay evidence
web/                     templates/ and static/ viewer assets
tests/browser/           Playwright smoke tests
scripts/                 Operational shell/SQL helpers
docs/rust/               Rust notes, operations and history
docs/                    Original product documentation (Markdown)
```

## Reporting Bugs

Please use the [GitHub issue tracker](https://github.com/GeiserX/Telegram-Archive/issues) with the bug report template. Include:

- Clear description
- Steps to reproduce
- Expected vs actual behavior
- Docker logs if applicable

## Feature Requests

Open an issue with the feature request template. Include:

- Clear use case
- Proposed solution
- Alternatives considered

## License

By contributing, you agree that your contributions will be licensed under the GPL-3.0 License.
