# Contributing to Archive-TG

Thank you for considering contributing to Archive-TG!

## Quick Start

1. Fork the repository
2. Clone your fork. Use your fork's own URL and folder name: a fork made before the rename may still be called `Telegram-Archive`.

   ```bash
   git clone https://github.com/YOUR_USERNAME/Archive-TG.git
   cd Archive-TG
   ```

The 10.x program is written in Rust, in `rust/`. The Python code in
`telegram_archive/` is the 9.x program. On `main` it stays as the reference for
the comparison tests, and `telegram_archive/web/` holds the web interface that
both versions serve. The [development page](docs/development.md) has the full
instructions, and says how to run a demo archive from a checkout.

### Rust: the 10.x program

Install the newest stable Rust with `clippy` and `rustfmt`, CMake, a C compiler
and FFmpeg. CI also uses the newest stable Rust.

```bash
cd rust
cargo build --locked --bin telegram-archive
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace --no-fail-fast
cd ..
```

### Python: 9.x and the comparison tests

The Python tests are a required check on every pull request.

```bash
# uv creates .venv and installs the locked dependency set (Python 3.14)
uv sync --locked --extra dev
source .venv/bin/activate
pre-commit install
python -m pytest tests/ -v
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
3. For Rust changes, run the Rust commands above
4. Run the Python tests: `python -m pytest tests/ -v`
5. For Python changes, run `ruff check .` and `ruff format --check .`
6. Submit a PR with a clear description using the PR template

Four checks are required on `main`: `test`, `ruff`, `Analyze` and
`build (strict)`. The Rust, comparison and upgrade checks also run on every pull
request. See [the list of checks](docs/development.md#branches-commits-and-pull-requests).

### Release notes for parallel changes

For each change that affects users or documentation, add a file under `changelog.d/`.
Use the branch name and the `.md` extension. Encode `%` as `%25` first, then
`/` as `%2F`. For example, `fix/archive-viewer` gives `fix%2Farchive-viewer.md`
and `fix/archive/viewer` gives `fix%2Farchive%2Fviewer.md`.
Write one or more bullets without headings.

In the release PR, move every pending bullet into the appropriate section of
[the changelog](docs/CHANGELOG.md) under `## [Unreleased]`. Add the PR numbers
and remove the incorporated fragments in the same commit. Give the section its
version and date, then restore an empty `## [Unreleased]` above it.

Before tagging, check that `git ls-files 'changelog.d/*.md'` returns no files.
The release script checks for the version heading. The release workflow reads
only the versioned section in the changelog.

## Code Style

For Rust, `cargo fmt` and `cargo clippy` with `-D warnings` decide. For Python:

- Follow PEP 8 guidelines (enforced by Ruff)
- Use type hints for function signatures
- Prefer f-strings for string formatting
- Write self-documenting code; add comments only for complex logic
- Keep functions focused and testable

### Linting and Formatting Python

We use [Ruff](https://docs.astral.sh/ruff/) for both linting and formatting:

```bash
# Check for lint issues
ruff check .

# Auto-fix lint issues
ruff check --fix .

# Check formatting
ruff format --check .

# Auto-format
ruff format .
```

## Data Consistency Rules

When modifying the Python database code, verify:

- All `chat_id` values use marked format (via `_get_marked_id()`)
- All datetime values pass through `_strip_tz()` before DB operations
- INSERT and UPDATE operations handle the same fields identically
- Tests exist in `tests/test_db_adapter.py` for data type handling

See the [AGENTS.md](AGENTS.md) for detailed consistency rules.

## Testing the Python Code

```bash
# Run all tests
python -m pytest tests/ -v

# Run with coverage
python -m pytest tests/ --cov=telegram_archive --cov-report=term-missing

# Run a specific test file
python -m pytest tests/test_db_adapter.py -v
```

### When to Add Tests

- Fixing a bug — write a test that would have caught it
- Adding DB operations — test data type handling
- Modifying config parsing — test edge cases
- Adding new features — test happy path and error cases

## Project Structure

```
rust/                   # The 10.x program: a Cargo workspace
├── crates/             # ta-cli builds the program, ta-viewer* the viewer, ta-backup and ta-listener the capture
├── ci/                 # Scripts for the PostgreSQL and upgrade tests
├── docker/             # Notes for the 10.x images
└── parity/             # Comparisons with the Python program
telegram_archive/       # The 9.x package, and the web interface of both versions
├── __init__.py         # Version and the lazy Python API
├── __main__.py         # Entry point
├── alembic.ini         # Migrations config: alembic -c telegram_archive/alembic.ini ...
├── alembic/            # env.py and versions/, shipped in the wheel
├── config.py           # Environment variable handling
├── telegram_backup.py  # Core backup logic
├── realtime.py         # WebSocket real-time updates
├── db/
│   ├── adapter.py      # Database operations (SQLAlchemy async)
│   ├── models.py       # SQLAlchemy models
│   └── session.py      # Database session management
└── web/
    ├── main.py         # FastAPI application
    ├── static/         # CSS, JS, images (10.x serves these too)
    └── templates/      # The web interface (10.x serves it too)
src/                    # Old package name, kept for Docker compose files; not in the wheel
```

## Reporting Bugs

Please use the [GitHub issue tracker](https://github.com/GeiserX/Archive-TG/issues) with the bug report template. Include:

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
