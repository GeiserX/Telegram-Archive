#!/bin/bash
# First-time Telegram authentication for the Rust image.
set -e

echo "=========================================="
echo "Telegram Backup - Authentication Setup"
echo "=========================================="
echo

if [ ! -f .env ]; then
    echo "[ERROR] .env file not found!"
    echo "Please copy .env.example to .env and fill in your credentials."
    exit 1
fi

mkdir -p data/backups

echo "Starting the interactive authentication container..."
echo "You will be asked for your Telegram verification code."
echo

docker compose run --rm telegram-backup auth
