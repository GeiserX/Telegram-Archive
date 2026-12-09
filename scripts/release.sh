#!/bin/bash
# Release script - ensures the changelog is updated before tagging.
#
# Usage: ./scripts/release.sh v9.13.0
#
# This script validates the version format, checks that docs/CHANGELOG.md has
# an entry, runs the Rust quality gates, then creates and pushes the git tag.
set -e

VERSION="$1"

if [ -z "$VERSION" ]; then
    echo "Usage: $0 <version>"
    echo "   Example: $0 v9.13.0"
    exit 1
fi

if [[ ! "$VERSION" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "Invalid version format: $VERSION"
    echo "Expected format: vX.Y.Z (e.g. v9.13.0)"
    exit 1
fi

VERSION_NUM="${VERSION#v}"

if ! grep -q "## \[$VERSION_NUM\]" docs/CHANGELOG.md; then
    echo "No changelog entry found for version $VERSION_NUM"
    echo ""
    echo "Please add an entry to docs/CHANGELOG.md:"
    echo ""
    echo "## [$VERSION_NUM] - $(date +%Y-%m-%d)"
    echo ""
    echo "### Added/Changed/Fixed"
    echo "- Your changes here"
    echo ""
    exit 1
fi

echo "Changelog entry found for $VERSION_NUM"

if ! git diff --quiet HEAD; then
    echo "You have uncommitted changes. Please commit first."
    exit 1
fi

BRANCH=$(git branch --show-current)
if [[ "$BRANCH" != "master" && "$BRANCH" != "main" ]]; then
    echo "Warning: you are on branch '$BRANCH', not master/main"
    read -p "Continue anyway? (y/N) " -n 1 -r
    echo
    if [[ ! $REPLY =~ ^[Yy]$ ]]; then
        exit 1
    fi
fi

echo "Running release checks..."
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --lib

echo "Creating tag $VERSION..."
git tag "$VERSION" -m "Release $VERSION"

echo "Pushing tag to origin..."
git push origin "$VERSION"

echo ""
echo "Release $VERSION initiated."
echo "Monitor at: https://github.com/GeiserX/Telegram-Archive/actions"
