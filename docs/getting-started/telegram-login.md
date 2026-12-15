# Log in to Telegram

The backup talks to Telegram as your own account, so it needs a logged-in session before it can capture anything.

## Credentials

Supply these three values to the backup process. Use `backup.env` for the [Rust Compose example](docker.md#rust-services) or `.env` for Python Compose.

| Variable | What it is |
|----------|------------|
| `TELEGRAM_API_ID` | The numeric API id of an application you create at [my.telegram.org](https://my.telegram.org/apps). |
| `TELEGRAM_API_HASH` | The API hash of that same application. |
| `TELEGRAM_PHONE` | The account's phone number with its country code, for example `+15550100000`. |

```ini
TELEGRAM_API_ID=12345678
TELEGRAM_API_HASH=0123456789abcdef0123456789abcdef
TELEGRAM_PHONE=+15550100000
```

`TELEGRAM_API_ID` must be a number. If it still holds a placeholder or a typo, startup stops with a message that points you back to my.telegram.org.

To back up several accounts, declare them with the `TG_ACCOUNT_<N>_*` variables instead. See [Multiple accounts](../configuration/multiple-accounts.md).

## Rust login

Each owner must approve a new Telegram authorization before capture. If an owner cannot authorize, keep that installation on Python. Keep the existing Telethon files in place for rollback. Never copy, convert or mount them for Rust. Rehearse proxy settings on the isolated copy before switching.

1. Stop the archive scheduler, listener and any other archive clients using these accounts. Give the backup a fresh, private `SESSION_DIR` such as `/data/session-native`. Keep it separate from the viewer and the archive mount. Omit `--data-dir` when setting a custom `SESSION_DIR`.
2. Choose an unused `SESSION_NAME` without path separators, or distinct `TG_ACCOUNT_<N>_SESSION_NAME` values for [multiple accounts](../configuration/multiple-accounts.md). Let the command create each account directory.
3. In a private terminal, run `docker compose run --rm telegram-backup auth` with the [Rust services](docker.md#rust-services) or `telegram-archive auth` with the [Rust executable](../reference/cli.md#rust-binaries). Append `--qr` to scan a QR code instead. Each owner completes their own prompts. Keep codes, passwords and QR images out of logs.
4. Use the same settings for `backup` and `schedule`. Each private `SESSION_DIR/SESSION_NAME/` directory holds `session.sqlite` and a store marker. Keep directories at mode `0700` and files at `0600`. Only one running client may use a store.

Rust `auth` tries every configured account in order and requires a fresh directory for each. If a login stops halfway, preserve the successful stores. Configure only the affected owner with an unused name for the retry, then restore the complete mapping before capture.

## Run the login

The remaining steps describe the Python client and its Telethon session files, including the Python helper scripts and proxy options.

=== "Docker"

    ```bash
    docker compose run --rm telegram-backup python -m telegram_archive auth
    ```

=== "PyPI"

    ```bash
    telegram-archive --data-dir ./data auth
    ```

    [Install from PyPI](pip.md) explains how the command finds your `.env` file.

`python -m telegram_archive.setup_auth` runs the same login. On Unraid, run the image once by hand instead; [Run on Unraid](unraid.md) has the command.

Telegram sends a code to your Telegram app. The command asks for it:

```text
Enter verification code (or qr):
```

If two-step verification is on for the account, it then asks:

```text
Enter your 2FA password:
```

The password is not shown on screen as you type it.

After the login, the command compares the account's phone number with the one you configured. It compares digits only and drops a leading `00`, so `+34...` and `0034...` match. If the numbers differ, the login fails. Delete the session file and run the login again, or fix how the number is written in `.env`.

What else the command does:

- It walks every configured account in turn. An account whose session is already authorized gets no prompt, but its phone number is still compared.
- A failing account stops the walk. Run the command again after fixing it. Finished accounts are skipped.
- It exits with code 0 on success and 1 on failure.
- It creates the data directories but never opens the database.

Before each command, the Docker image updates the database schema. It skips this step for `python -m telegram_archive auth` and `python -m src auth`, so the login starts at once.

When it succeeds, the command tells you to run a `scheduler.py` file. That file does not exist. The real next step is `docker compose up -d`, or `telegram-archive --data-dir ./data schedule` for a PyPI install.

## Log in with a QR code

A QR login needs no code. You scan a QR code from a Telegram app that is already logged in to the account.

=== "Docker"

    ```bash
    docker compose run --rm telegram-backup python -m telegram_archive auth --qr
    ```

=== "PyPI"

    ```bash
    telegram-archive --data-dir ./data auth --qr
    ```

If you already started the normal login and no code came, type `qr` at the `Enter verification code (or qr):` prompt. It switches to the same QR login, so you do not have to start again.

The command prints a QR code in the terminal and a `tg://login` link under it. On the phone or desktop app that is logged in, open Settings > Devices > Link Desktop Device and scan the code. If the terminal draws the code badly, open the link on that phone instead.

- Each code is valid for about 30 seconds. The command prints a new one by itself when it expires, and gives up after ten. A scan of the last code just before it expires still logs you in.
- With two-step verification on, it then asks for the password, which is not shown as you type.
- The phone number check still runs. Any logged-in account can scan the code, so scan it from the account you configured. If another account scans it, the login fails and that account's login is discarded, so the next run shows a fresh QR code.
- With several accounts, it shows one QR code for each account that still needs a login. Scan each one from the app that holds that account.
- The command waits for the scan while it runs, so it cannot be split into two steps like the [script below](#log-in-without-a-terminal).

## The code never arrives

`SentCodeTypeApp` in the log means Telegram chose to send the code to your other logged-in Telegram apps, and it offers no SMS. Telegram stopped sending SMS login codes to third-party apps in February 2023.

Since January 2026, Telegram sometimes delivers nothing at all to third-party clients. There is no error, and it can last hours or days. It happens with every Telegram library, not only this one. Tracking thread: https://github.com/LonamiWebs/Telethon/issues/4730

Do not run the login again and again: Telegram limits how often you can ask for a code. Use the [QR login](#log-in-with-a-qr-code) instead.

## Helper scripts

The repository ships two wrappers around the Docker login.

`./init_auth.sh` checks that `.env` exists in the current directory, creates `data/backups` and runs the Docker login command above.

The script creates `data/backups` as your own user, and the container runs as uid 1000. If your uid is not 1000, see [Permission errors](#permission-errors).

`init_auth.bat` does the same on Windows but runs `python -m telegram_archive.setup_auth`. The image does not treat that as the login command, so it updates the database schema first.

## Log in without a terminal

If you cannot type answers to prompts, for example in a script or over SSH without a terminal, use the two-step login script.

```bash
docker compose run --rm telegram-backup python scripts/auth_noninteractive.py send
```

`send` asks Telegram for a code. It saves a token that links that code to this login in `<SESSION_DIR>/<SESSION_NAME>.phone_code_hash`. The default path is `/data/session/telegram_backup.phone_code_hash`. The file has mode 0600, so only your user can read it.

```bash
docker compose run --rm telegram-backup python scripts/auth_noninteractive.py verify CODE
```

With two-step verification on, add the password:

```bash
docker compose run --rm telegram-backup python scripts/auth_noninteractive.py verify CODE 2FA_PASSWORD
```

`verify` reads the hash from that file, or from `TELEGRAM_PHONE_CODE_HASH` when the variable is set. It deletes the file after a successful login. The password goes on the command line, so it can end up in your shell history.

Limits of this script:

- It reads `TELEGRAM_API_ID`, `TELEGRAM_API_HASH`, `TELEGRAM_PHONE`, `SESSION_NAME`, `SESSION_DIR`, `BACKUP_PATH`, `TELEGRAM_PHONE_CODE_HASH`, `TELEGRAM_DEVICE_MODEL` and the `TELEGRAM_PROXY_*` variables. It logs in a single account and ignores `TG_ACCOUNT_<N>_*`.
- Its own usage text names a compose service called `backup`. The service is `telegram-backup`.
- It does not check that the phone number matches, unlike the `auth` command.
- When the session file is already authorized, both `send` and `verify` print `Already authorized` and stop.
- It has no QR mode. Use `python -m telegram_archive auth --qr` for that.
- If two-step verification is on and you run `verify CODE` without the password, it exits with code 1 and asks you to re-run with the password.

## Session files

For Rust account directories, see [Rust login](#rust-login). In Python, a session file holds the login. The backup reads it on every connection.

| Setting | Default |
|---------|---------|
| `SESSION_DIR` | `session` next to `BACKUP_PATH`, usually `/data/session` in Docker or `PATH/session` for a PyPI run with `--data-dir PATH`. |
| `SESSION_NAME` | `telegram_backup`. Used for the single account, and for account 1 unless `TG_ACCOUNT_1_SESSION_NAME` is set. |
| Accounts 2 and up | `telegram_backup_account<N>`. Override with `TG_ACCOUNT_<N>_SESSION_NAME`. |

The Telegram library adds `.session` to the name, so the default file is `/data/session/telegram_backup.session`.

The `schedule` service keeps two copies next to each session:

- Before each connection attempt, it copies a session that holds a login to `<name>.session.bak`.
- Each time a connection succeeds with an authorized session, it copies the session to `<name>.session.authenticated`.

One-off commands, the standalone listener and the helper scripts open the session with their own client. They neither write nor restore these copies.

When authorization fails, the service restores the session from the `.authenticated` copy first, then from the `.bak` copy. The next connection attempt uses the restored copy. What the service does in the meantime depends on the case:

- A service with one account that starts with an unauthorized session exits with `Session not authorized. Please run authentication setup.` The container restarts into the same error.
- A service with several accounts keeps running the other accounts. It retries the failing account on each sweep and listener start.
- A session that stops working while the service runs is logged and retried on the next cycle. The process does not exit, so watch the log rather than the container state.

!!! danger "A session file is your account"
    Anyone who has a session file can read and send messages as you. Keep the session directory private. Include it in your backups, together with the database and media. See [Backing up the archive](../operations/backup-and-restore.md).

### What Telegram sees

The login counts as a new device on the account and appears in Telegram under Settings, Devices. The entry is named `Telegram Archive`, with the operating system and its version, and the Telegram Archive version as the app version. Set [`TELEGRAM_DEVICE_MODEL`](../reference/environment-variables.md#telegram_device_model) to give an install its own name, so several installs are easy to tell apart. The name is sent each time the backup connects. An existing login keeps working after a change, and you do not need to log in again. Telegram may keep showing the old name for an existing entry. A new login always shows the current one. Ending that entry in Telegram invalidates the session file. The backup then logs `Session not authorized` until you [log in again](#log-in-again). A service with one account that starts in this state exits, and the container restarts into the same error. A running service, or a service with several accounts, keeps retrying, so watch the log. The `.authenticated` and `.bak` copies hold the same key, so they do not help here. They only cover a session file that is damaged on disk.

## Log in again

When the logs show `Session not authorized`, Telegram no longer accepts the session. Stop the backup, log in, and start it again:

=== "Docker"

    ```bash
    docker compose stop telegram-backup
    docker compose run --rm telegram-backup python -m telegram_archive auth
    docker compose up -d
    ```

=== "PyPI"

    Stop the running `schedule` process first, then:

    ```bash
    telegram-archive --data-dir ./data auth
    telegram-archive --data-dir ./data schedule
    ```

## One client per session

If two clients connect with one session, Telegram can invalidate the login. So only one of the commands below runs on a session directory at a time:

- `backup`, `fill-gaps`, `backfill-topics`, `reclassify-round-videos` or `backfill-details`
- `auth`
- `python -m telegram_archive.listener`
- `scripts/auth_noninteractive.py`
- `scripts/restore_chat.py`

`schedule` and each of these commands take an OS lock on `.telegram-archive.lock` and keep it until they exit. The lock file sits in the folder that holds the `.session` file: `SESSION_DIR`, or its subfolder when `SESSION_NAME` names one. That is the real folder the system opens, after symlinks, so two paths to one folder share one lock. When another process holds the lock, the command stops at once with an error that says to stop the other process. The lock goes away when its process ends, even after a crash, so a leftover `.telegram-archive.lock` file means nothing. If the filesystem cannot lock files, as with some network shares, the command logs one warning and runs without the lock. Then nothing stops a second process. Any other problem with the lock file, such as a file this user cannot open, stops the command with an error that names the folder.

Limits of the lock:

- Do not delete `.telegram-archive.lock` while a command runs. The running command keeps its lock on the deleted file, and the next command creates a new file and does not see that lock.
- On Windows, FAT drives and some network shares give no stable file ID. Two different paths to one folder may then not share one lock.
- Volume GUID paths (`\\?\Volume{...}\`) and other `\\?\` paths are not supported as the session folder.

Stop the backup service first, run the command, then start the service again. The command saves the current update state into the session, so the listener does not replay what happened while the service was stopped; those edits and deletions are recorded only if `SYNC_DELETIONS_EDITS` is on (off by default). `export`, `export-chat`, `stats`, `status` and `list-chats` never change archived data and never connect to Telegram, so they are safe while the service runs.

Never point two installs at the same session file.

## Permission errors

If the login cannot write the session file, the data directory usually does not belong to uid 1000. Change its owner as shown in [Create the data directory](docker.md#3-create-the-data-directory). You can also run the container as your own user with `--user <uid>:<gid>`.

## SOCKS5 or MTProxy transport

Both implementations support SOCKS5 and MTProxy. Rust requires SOCKS5 credentials that work without URL escaping. Proxy failures stop the connection. Setting any of `TELEGRAM_PROXY_TYPE`, `TELEGRAM_PROXY_ADDR`, `TELEGRAM_PROXY_PORT`, `TELEGRAM_PROXY_USERNAME`, `TELEGRAM_PROXY_PASSWORD` or `TELEGRAM_PROXY_SECRET` turns the proxy on. From then on these rules apply, and startup stops if one is broken:

- `TELEGRAM_PROXY_TYPE`, `TELEGRAM_PROXY_ADDR` and `TELEGRAM_PROXY_PORT` are required.
- `TELEGRAM_PROXY_TYPE` must be `socks5` or `mtproxy`, in any letter case.
- `TELEGRAM_PROXY_PORT` must be a number from 1 to 65535.
- For SOCKS5, `TELEGRAM_PROXY_USERNAME` and `TELEGRAM_PROXY_PASSWORD` must be set together, or not at all. `TELEGRAM_PROXY_SECRET` is invalid.
- For MTProxy, `TELEGRAM_PROXY_SECRET` is required and must be 32 hexadecimal characters, optionally prefixed with `dd`, in any letter case. A FakeTLS `ee` secret stops startup. Username and password are invalid, and `TELEGRAM_PROXY_RDNS` must be unset or false.

In Python, `TELEGRAM_PROXY_RDNS=true` makes the SOCKS5 proxy look up host names. Rust accepts the setting but has no separate remote DNS control. It has no effect unless the proxy is already on. When the proxy is on, it accepts 1/true/yes/on and 0/false/no/off, and any other value stops startup.

```ini
TELEGRAM_PROXY_TYPE=socks5
TELEGRAM_PROXY_ADDR=proxy.example.com
TELEGRAM_PROXY_PORT=1080
TELEGRAM_PROXY_USERNAME=proxyuser
TELEGRAM_PROXY_PASSWORD=proxypassword
```

For MTProxy, use:

```ini
TELEGRAM_PROXY_TYPE=mtproxy
TELEGRAM_PROXY_ADDR=proxy.example.com
TELEGRAM_PROXY_PORT=1443
TELEGRAM_PROXY_SECRET=dd0123456789abcdef0123456789abcdef
```

In Python, MTProxy uses Telethon's `ConnectionTcpMTProxyRandomizedIntermediate`, the transport for `dd` secrets, whether or not your secret carries the `dd` prefix. It does not speak FakeTLS, so proxies that accept only `ee` secrets cannot be used.

The selected transport applies to every Telegram connection: the login, the scheduled backup, the real-time listener and the helper scripts. The `python-socks` library needed by SOCKS5 ships in the image and in the PyPI package. Keep proxy secrets in a protected `.env`; do not put them in command arguments or logs.
