"""
Non-interactive Telegram authentication helper.

Use this script when you cannot run the interactive setup_auth
(e.g., from SSH without TTY, CI pipelines, or automation scripts).

Usage:
    # Step 1: Send verification code to Telegram app
    docker compose run --rm backup python scripts/auth_noninteractive.py send

    # Step 2: Enter the code (and 2FA password if enabled)
    docker compose run --rm backup python scripts/auth_noninteractive.py verify CODE
    docker compose run --rm backup python scripts/auth_noninteractive.py verify CODE 2FA_PASSWORD

Environment variables required (same as normal operation):
    TELEGRAM_API_ID, TELEGRAM_API_HASH, TELEGRAM_PHONE, SESSION_NAME, BACKUP_PATH
"""

import asyncio
import os
import sys

from telethon import TelegramClient

from telegram_archive.config import build_telegram_client_kwargs
from telegram_archive.session_lock import hold_session_lock_or_exit


def _get_session_path() -> str:
    """Derive session path from environment (same logic as Config)."""
    backup_path = os.getenv("BACKUP_PATH", "/data/backups")
    session_dir = os.getenv("SESSION_DIR", os.path.join(os.path.dirname(backup_path.rstrip("/\\")), "session"))
    session_name = os.getenv("SESSION_NAME", "telegram_backup")
    os.makedirs(session_dir, exist_ok=True)
    return os.path.join(session_dir, session_name)


def _get_phone_code_hash_path(session_path: str) -> str:
    return f"{session_path}.phone_code_hash"


async def main():
    if len(sys.argv) < 2 or sys.argv[1] in ("-h", "--help", "help"):
        print(__doc__)
        sys.exit(0)

    action = sys.argv[1]

    api_id = int(os.environ["TELEGRAM_API_ID"])
    api_hash = os.environ["TELEGRAM_API_HASH"]
    phone = os.environ["TELEGRAM_PHONE"]
    session_path = _get_session_path()
    # A login writes the session file: never beside a running backup.
    hold_session_lock_or_exit(os.path.dirname(session_path))

    client = TelegramClient(session_path, api_id, api_hash, **build_telegram_client_kwargs())
    await client.connect()

    if await client.is_user_authorized():
        print("Already authorized")
        await client.disconnect()
        return

    if action == "send":
        result = await client.send_code_request(phone)
        hash_path = _get_phone_code_hash_path(session_path)
        fd = os.open(hash_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "w") as f:
            f.write(result.phone_code_hash)
        print(f"Verification code sent to Telegram app ({result.type.__class__.__name__})")
        # The hash itself is a short-lived login credential and is deliberately
        # not printed: it is already written above to a 0600 file that the
        # verify step reads, so echoing it to stdout would only copy a secret
        # into the container log stream and undo that file mode.
        print(f"Phone code hash saved to: {hash_path}")
        await client.disconnect()

    elif action == "verify":
        if len(sys.argv) < 3:
            print("Usage: python scripts/auth_noninteractive.py verify CODE [2FA_PASSWORD]")
            sys.exit(1)

        code = sys.argv[2]
        password = sys.argv[3] if len(sys.argv) > 3 else None

        phone_code_hash = os.getenv("TELEGRAM_PHONE_CODE_HASH", "").strip()
        hash_path = _get_phone_code_hash_path(session_path)
        if not phone_code_hash and os.path.exists(hash_path):
            with open(hash_path) as f:
                phone_code_hash = f.read().strip()
        if not phone_code_hash:
            print("Missing phone_code_hash. Run `send` first or set TELEGRAM_PHONE_CODE_HASH.")
            await client.disconnect()
            sys.exit(1)

        try:
            await client.sign_in(phone=phone, code=code, phone_code_hash=phone_code_hash)
        except Exception as e:
            error_str = str(e)
            if (
                "Two-steps verification" in error_str
                or "password" in error_str.lower()
                or "SessionPasswordNeeded" in error_str
            ):
                if not password:
                    print("2FA is enabled. Re-run with: verify CODE 2FA_PASSWORD")
                    await client.disconnect()
                    sys.exit(1)
                await client.sign_in(password=password)
            else:
                print(f"Authentication failed: {e}")
                await client.disconnect()
                sys.exit(1)

        print("Authenticated")
        try:
            os.remove(hash_path)
        except FileNotFoundError:
            pass
        await client.disconnect()

    else:
        print(f"Unknown action: {action}")
        print("Usage: send | verify CODE [2FA_PASSWORD]")
        sys.exit(1)


if __name__ == "__main__":
    asyncio.run(main())
