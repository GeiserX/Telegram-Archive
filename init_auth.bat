@echo off
REM First-time Telegram authentication for the Rust image.

echo ==========================================
echo Telegram Backup - Authentication Setup
echo ==========================================
echo.

if not exist .env (
    echo [ERROR] .env file not found!
    echo Please copy .env.example to .env and fill in your credentials.
    exit /b 1
)

if not exist data\backups mkdir data\backups

echo Starting the interactive authentication container...
echo You will be asked for your Telegram verification code.
echo.

docker compose run --rm telegram-backup auth
