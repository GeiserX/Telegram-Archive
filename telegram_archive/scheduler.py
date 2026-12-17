"""
Scheduler for automated Telegram backups.
Runs backup tasks on a configurable cron schedule.

Also runs the real-time listener, on by default since 9.2.0 (ENABLE_LISTENER),
which saves new messages, edits, chat changes and reactions as they happen. The
scheduled full pass then reconciles what the listener cannot see.

And the transcription drain on a timer of its own
(TRANSCRIPTION_DRAIN_INTERVAL_MINUTES), so a pressed Transcribe button, a
backlog and akou results never wait for the daily pass. The drain needs the
database and the transcription server, never Telegram.

SHARED CONNECTION ARCHITECTURE:
Each configured account has a single TelegramClient shared between its backup
and listener components. This avoids session file lock conflicts and allows
both to run simultaneously. Accounts are swept SEQUENTIALLY: account 1's full
backup completes before account 2's starts — Telegram tolerates N sessions,
not N concurrent full sweeps from one box.
"""

import asyncio
import contextlib
import logging
import os
import signal
import sys
import time
from dataclasses import dataclass
from datetime import UTC, datetime, timedelta
from typing import TYPE_CHECKING

from apscheduler.schedulers.asyncio import AsyncIOScheduler
from apscheduler.triggers.cron import CronTrigger

from .config import AccountConfig, Config
from .connection import TelegramConnection
from .telegram_backup import run_backup

if TYPE_CHECKING:
    from datetime import tzinfo

    from .listener import TelegramListener

logger = logging.getLogger(__name__)


@dataclass
class _AccountRuntime:
    """Per-account runtime state: one shared connection, one listener, one row id.

    ``row_id`` is the ``accounts.id`` resolved from the Telegram user id after
    login (see ``DatabaseAdapter.ensure_account``); None until the account has
    connected once. ``log_prefix`` is "" in a single-account deployment — log
    lines stay byte-identical to pre-8.0 — and ``"[account <index>] "``
    otherwise, so multi-account output is attributable by env index, never by
    label or phone (#272).
    """

    account: AccountConfig
    connection: TelegramConnection
    log_prefix: str = ""
    row_id: int | None = None
    listener: TelegramListener | None = None
    listener_task: asyncio.Task | None = None


class BackupScheduler:
    """
    Scheduler for automated backups with optional real-time listener.

    Uses a shared TelegramClient connection per account for both backup and
    listener, eliminating session file lock conflicts.
    """

    def __init__(self, config: Config):
        """
        Initialize backup scheduler.

        Args:
            config: Configuration object
        """
        self.config = config
        self.scheduler = AsyncIOScheduler()
        self.running = False
        self._backup_lock = asyncio.Lock()
        # Serializes account-row resolution: the sweep, a listener start and the
        # initial backup can all call it concurrently, and accounts has no
        # DB-level unique on telegram_user_id, so two interleaved misses would
        # both INSERT a row for the same account.
        self._resolve_rows_lock = asyncio.Lock()

        # Per-account runtime state (one shared connection + listener each),
        # populated by _connect() in config order. Sweeps iterate it in order.
        self._accounts: list[_AccountRuntime] = []

        # Set once (in run_forever) when the listeners are supposed to be running
        # for the life of the process. Unlike checking config directly, this lets
        # the watchdog keep retrying after a failed start -- _start_account_listener
        # resets listener_task to None on failure, but the listener is still "enabled".
        self._listener_enabled = False

        # The transcription drain timer (run_forever), when it runs.
        self._drain_task: asyncio.Task | None = None

        # Setup signal handlers for graceful shutdown
        signal.signal(signal.SIGINT, self._signal_handler)
        signal.signal(signal.SIGTERM, self._signal_handler)

    def _signal_handler(self, signum, frame):
        """Sync fallback for shutdown signals (non-asyncio contexts).

        Only flips ``running`` via stop(); while run_forever is active the
        asyncio-native handler below supersedes this and actually interrupts
        the in-flight await (9t6.8.9).
        """
        logger.info(f"Received signal {signum}, shutting down gracefully...")
        self.stop()

    def _request_shutdown(self, main_task: asyncio.Task, signum: int) -> None:
        """Asyncio-native shutdown: cancel run_forever so teardown runs.

        Idempotent — a second signal must not re-cancel the task while its
        finally-teardown is awaiting, or the teardown itself gets truncated
        and docker's grace period still ends in SIGKILL.
        """
        logger.info(f"Received signal {signum}, shutting down gracefully...")
        try:
            self.stop()
        except Exception as e:
            # A wedged scheduler must not prevent the cancel below — the
            # cancel IS the shutdown; stop() is retried in the teardown.
            logger.warning(f"Scheduler stop failed during shutdown request: {type(e).__name__}")
        if not main_task.done() and not self._shutdown_requested:
            self._shutdown_requested = True
            main_task.cancel()

    async def _resolve_account_rows(self) -> None:
        """Resolve each connected account's ``accounts`` row id, once.

        The row is keyed on the Telegram user id from the account's own login
        (``DatabaseAdapter.ensure_account`` — including the claim of the
        migrated pre-8.0 row by the account at env index 1). Entries whose
        connection has not come up yet are left unresolved and retried by the
        next sweep or listener start. Uses one short-lived adapter, the same
        engine lifecycle run_backup itself uses per run.
        """
        async with self._resolve_rows_lock:
            # Recomputed under the lock: a caller that queued behind a completed
            # resolution finds nothing pending and does no database work.
            pending = [e for e in self._accounts if e.row_id is None and e.connection.me is not None]
            if not pending:
                return
            from .db import create_adapter

            db = await create_adapter()
            try:
                for entry in pending:
                    entry.row_id = await db.ensure_account(
                        telegram_user_id=entry.connection.me.id,
                        env_index=entry.account.index,
                        label=entry.account.label,
                    )
            finally:
                await db.close()

    async def _sweep_account(self, entry: _AccountRuntime) -> bool:
        """One account's full scheduled sweep: backup, then optional gap-fill.

        Returns False when gap-fill reported errors. Raises on hard failure
        (connection, row resolution, backup) — the caller decides whether that
        kills the run (single account) or moves on to the next account.
        """
        # Ensure connection is still alive
        client = await entry.connection.ensure_connected()

        # Normally resolved at startup; retried here for an account whose
        # connection (or the database) was down back then.
        if entry.row_id is None:
            await self._resolve_account_rows()
        if entry.row_id is None:
            raise RuntimeError(f"account {entry.account.index} row not resolved")

        # Run backup using this account's shared client
        await run_backup(self.config.for_account(entry.account.index), client=client, account_id=entry.row_id)

        # Run gap-fill if enabled
        gap_fill_ok = True
        if self.config.fill_gaps:
            try:
                from .telegram_backup import run_fill_gaps

                logger.info(f"{entry.log_prefix}Running post-backup gap-fill...")
                result = await run_fill_gaps(
                    self.config.for_account(entry.account.index), client=client, account_id=entry.row_id
                )
                if result.get("errors", 0) > 0:
                    gap_fill_ok = False
                    logger.warning(
                        f"{entry.log_prefix}Gap-fill completed with {result['errors']} error(s) "
                        f"({result['total_recovered']} messages recovered)"
                    )
            except Exception as e:
                gap_fill_ok = False
                logger.error(f"{entry.log_prefix}Gap-fill failed: {e}", exc_info=True)

        # Reload tracked chats in this account's listener after its backup
        # (new chats may have been added)
        if entry.listener:
            await entry.listener._load_tracked_chats()

        return gap_fill_ok

    async def _run_backup_job(self):
        """
        Wrapper for backup job that handles errors.

        Uses the shared connections - no need to pause the listeners since each
        account's backup and listener use the same TelegramClient. Accounts are
        swept sequentially, in config order.
        """
        if self._backup_lock.locked():
            logger.warning("Skipping scheduled backup because another backup is already running")
            return

        async with self._backup_lock:
            try:
                logger.info("Scheduled backup starting...")

                gap_fill_ok = True
                failed = 0
                for entry in self._accounts:
                    try:
                        gap_fill_ok = await self._sweep_account(entry) and gap_fill_ok
                    except Exception as e:
                        # One broken account must not consume the other accounts'
                        # sweeps; a single-account deployment keeps the pre-8.0
                        # error path below instead.
                        if len(self._accounts) == 1:
                            raise
                        # Type name only: exception text can carry the phone (#272).
                        failed += 1
                        logger.error(f"account {entry.account.index} failed: {type(e).__name__}")

                if failed:
                    logger.warning(f"Scheduled backup completed, but {failed} account(s) failed")
                elif gap_fill_ok:
                    logger.info("Scheduled backup completed successfully")
                else:
                    logger.warning("Scheduled backup completed, but gap-fill had errors")

            except Exception as e:
                logger.error(f"Scheduled backup failed: {e}", exc_info=True)

    def start(self):
        """Start the scheduler."""
        # Parse cron schedule
        # Format: minute hour day month day_of_week
        # Example: "0 */6 * * *" = every 6 hours
        try:
            parts = self.config.schedule.split()
            if len(parts) != 5:
                raise ValueError(
                    f"Invalid cron schedule format: {self.config.schedule}. "
                    "Expected format: 'minute hour day month day_of_week'"
                )

            minute, hour, day, month, day_of_week = parts

            trigger = CronTrigger(minute=minute, hour=hour, day=day, month=month, day_of_week=day_of_week)

            # Add job to scheduler
            self.scheduler.add_job(
                self._run_backup_job,
                trigger=trigger,
                id="telegram_backup",
                name="Telegram Backup",
                replace_existing=True,
                # The shared event loop can be >1s late at the cron instant
                # (CPU-bound stretches, DB contention); APScheduler's default
                # 1-second misfire grace then SKIPS the run outright instead of
                # starting late. An hour of grace turns a late tick into a late
                # backup, and coalesce collapses several missed ticks into one
                # catch-up run.
                misfire_grace_time=3600,
                coalesce=True,
            )

            logger.info(f"Backup scheduled with cron: {self.config.schedule}")

            # Start scheduler
            self.scheduler.start()
            self.running = True

            logger.info("Scheduler started successfully")

        except Exception as e:
            logger.error(f"Failed to start scheduler: {e}", exc_info=True)
            raise

    def stop(self):
        """Stop the scheduler."""
        if self.running:
            logger.info("Stopping scheduler...")
            self.scheduler.shutdown(wait=True)
            self.running = False
            logger.info("Scheduler stopped")

    async def _connect(self) -> None:
        """Establish one shared Telegram connection per configured account."""
        multi = len(self.config.accounts) > 1
        for account in self.config.accounts:
            prefix = f"[account {account.index}] " if multi else ""
            logger.info(f"{prefix}Establishing shared Telegram connection...")
            entry = _AccountRuntime(
                account=account,
                connection=TelegramConnection(self.config, account=account),
                log_prefix=prefix,
            )
            try:
                await entry.connection.connect()
                logger.info(f"{prefix}Shared connection established")
            except Exception as e:
                # One unreachable account must not keep the others from coming
                # up; its connection heals through ensure_connected() on later
                # sweeps and listener starts. A single-account deployment keeps
                # the pre-8.0 fail-fast startup.
                if not multi:
                    raise
                # Type name only: exception text can carry the phone (#272).
                logger.error(f"account {account.index} failed: {type(e).__name__}")
            self._accounts.append(entry)

        try:
            await self._resolve_account_rows()
        except Exception as e:
            # The database being down at startup must not kill the process:
            # pre-8.0 the first DB touch happened inside the initial backup,
            # which is retried every cycle — keep that resilience. Resolution
            # is retried by every sweep and listener start. Type name only
            # (the text can carry a connection DSN).
            logger.warning(f"Could not resolve account rows yet: {type(e).__name__}")

    async def _disconnect(self) -> None:
        """Close all shared Telegram connections."""
        for entry in self._accounts:
            await entry.connection.disconnect()
        self._accounts = []

    async def _start_listener(self, delay: float = 0.0) -> None:
        """Start the real-time listener for every account, if enabled.

        Idempotent per account: an entry whose listener task is alive is left
        untouched, so the watchdog can call this to revive only what died —
        healthy accounts' handlers are never re-registered (the duplicate-
        handler trap _remove_handlers exists for). ``delay`` is the watchdog's
        pause before it reconnects; see _start_account_listener.
        """
        if not self.config.enable_listener:
            return

        if not self._accounts:
            logger.error("Cannot start listener: not connected to Telegram")
            return

        for entry in self._accounts:
            if entry.listener_task is not None and not entry.listener_task.done():
                continue
            await self._start_account_listener(entry, delay=delay)

    async def _heal_connection(self, entry: _AccountRuntime) -> None:
        """Bring the account's shared client back if it is down. Logs, never raises.

        ``TelegramConnection.is_connected`` is an app-level flag: it stays True
        after Telethon's sender exhausts its own reconnect budget (~55s) and
        marks itself disconnected, so it cannot tell us the socket is dead.
        Without re-establishing the connection here, the watchdog restarts the
        listener into "Shared client is not connected" every 5 seconds forever
        once an outage outlives Telethon's budget (#265). ensure_connected()
        checks the live client and calls connect() when it is down.

        This runs on the watchdog loop, which shares an event loop with the
        scheduled backup job, so it can fire while a backup is suspended at an
        await. That is safe because TelegramConnection heals the SAME client
        object in place and serialises healers on its own lock — the backup's
        client reference heals with it instead of being left behind. Skipping
        the heal while a backup holds the connection would be the wrong trade:
        a backup can run for hours, and the listener would stay dead for all
        of it, which is the outage #265 is about.
        """
        try:
            await entry.connection.ensure_connected()
        except Exception as e:
            logger.warning(
                # Exception text can embed the DSN or host; type name only, like
                # the sibling handlers in this file.
                f"{entry.log_prefix}Could not re-establish the shared connection before starting the listener: "
                f"{type(e).__name__}"
            )

    async def _attached_listener(self, entry: _AccountRuntime):
        """A new listener on the account's current client, its handlers already attached."""
        from .listener import TelegramListener

        listener = await TelegramListener.create(
            self.config.for_account(entry.account.index), client=entry.connection.client, account_id=entry.row_id
        )
        try:
            await listener.attach()
        except BaseException:
            await listener.close()
            raise
        return listener

    async def _start_account_listener(self, entry: _AccountRuntime, delay: float = 0.0) -> None:
        """Start one account's real-time listener on its shared connection.

        Catch-up on reconnect: the handlers are attached BEFORE the client is
        healed. Telethon starts its update loop inside connect() and, after an
        outage longer than its 15-minute no-updates deadline, fetches
        updates.getDifference within milliseconds; the replayed updates reach
        only the handlers attached at that moment and are then gone, because the
        update state has moved past them. listener.connect() then asks for the
        difference itself (client.catch_up()), which covers shorter outages.
        On a client's first listener start, that difference begins from the
        update state saved in the session file (#611), so a process restart
        replays too.

        ``delay`` (the watchdog's pause) is spent with the new handlers already
        attached, so a scheduled backup that heals the client during the pause
        does not replay the outage into a client nobody listens to.
        """
        listener = None
        try:
            if entry.connection.client is None or entry.row_id is None:
                # No client exists yet (one account of several failed at
                # startup) or the row is unresolved, which needs the login. A
                # client built now loads nothing at connect: its saved update
                # state is applied by listener.connect() after attach, so
                # healing first is still safe. The branch
                # reads the client object, not is_connected: a failed heal
                # clears that flag but keeps the client and its update state,
                # and reviving that client replays the outage at once.
                if delay:
                    await asyncio.sleep(delay)
                await self._heal_connection(entry)
                if not entry.connection.is_connected:
                    logger.error(f"{entry.log_prefix}Cannot start listener: not connected to Telegram")
                    return
                # Normally resolved at startup; retried here for an account whose
                # connection (or the database) was down back then.
                if entry.row_id is None:
                    await self._resolve_account_rows()
                if entry.row_id is None:
                    raise RuntimeError(f"account {entry.account.index} row not resolved")
                logger.info(f"{entry.log_prefix}Starting real-time listener...")
                listener = await self._attached_listener(entry)
            else:
                logger.info(f"{entry.log_prefix}Starting real-time listener...")
                client_before = entry.connection.client
                listener = await self._attached_listener(entry)
                if delay:
                    await asyncio.sleep(delay)
                await self._heal_connection(entry)
                if not entry.connection.is_connected:
                    logger.error(f"{entry.log_prefix}Cannot start listener: not connected to Telegram")
                    await listener.close()
                    listener = None
                    return
                if entry.connection.client is not client_before:
                    # The heal built a new client (a restored session file only
                    # reaches Telethon through a new client); move to it.
                    await listener.close()
                    listener = None
                    listener = await self._attached_listener(entry)

            # Checks the client and asks Telegram for what it missed.
            await listener.connect()

            # Run listener in background task
            entry.listener = listener
            task_name = (
                "telegram_listener" if len(self._accounts) == 1 else f"telegram_listener_account{entry.account.index}"
            )
            entry.listener_task = asyncio.create_task(listener.run(), name=task_name)
            logger.info(f"{entry.log_prefix}Real-time listener started successfully")

        except asyncio.CancelledError:
            # Shutdown during the watchdog's pause: the listener was never
            # handed to the entry, so teardown would not find it.
            if listener is not None:
                with contextlib.suppress(Exception):
                    await listener.close()
            raise
        except Exception as e:
            logger.error(f"{entry.log_prefix}Failed to start listener: {e}", exc_info=True)
            # Detach what this attempt attached: a listener dropped with its
            # handlers still on the shared client keeps dispatching beside the
            # next attempt's (the duplicate-handler trap).
            if listener is not None:
                try:
                    await listener.close()
                except Exception as close_error:
                    logger.warning(f"{entry.log_prefix}Listener cleanup failed: {type(close_error).__name__}")
            entry.listener = None
            entry.listener_task = None

    async def _stop_listener(self, only_dead: bool = False) -> None:
        """Stop listeners — all of them (shutdown), or only dead ones (watchdog)."""
        for entry in self._accounts:
            if only_dead and entry.listener_task is not None and not entry.listener_task.done():
                continue
            await self._stop_account_listener(entry)

    async def _stop_account_listener(self, entry: _AccountRuntime) -> None:
        """Stop one account's real-time listener if running."""
        if entry.listener_task:
            logger.info(f"{entry.log_prefix}Stopping real-time listener...")
            entry.listener_task.cancel()
            try:
                await entry.listener_task
            except asyncio.CancelledError:
                pass
            except Exception:
                # Task already died (e.g. transient ConnectionError); its
                # exception was logged by the restart loop. Awaiting a done
                # task re-raises it, so swallow here to let teardown/restart
                # proceed instead of crashing the process.
                pass
            entry.listener_task = None

        if entry.listener:
            await entry.listener.close()
            entry.listener = None
            logger.info(f"{entry.log_prefix}Real-time listener stopped")

    async def _initial_backup_account(self, entry: _AccountRuntime) -> None:
        """The startup backup for one account, mirroring the scheduled sweep.

        Kept separate from _sweep_account because the startup sequence logs
        'Initial backup completed' between the backup and the gap-fill — the
        pre-8.0 order, which single-account deployments keep byte-for-byte.
        """
        # The connection was just established by _connect(); the ensure below
        # only matters for an account whose startup connect failed (multi-
        # account mode) — it raises into the caller's per-account handler.
        client = entry.connection.client
        if client is None or not entry.connection.is_connected:
            client = await entry.connection.ensure_connected()

        if entry.row_id is None:
            await self._resolve_account_rows()
        if entry.row_id is None:
            raise RuntimeError(f"account {entry.account.index} row not resolved")

        await run_backup(self.config.for_account(entry.account.index), client=client, account_id=entry.row_id)
        logger.info(f"{entry.log_prefix}Initial backup completed")

        # Run gap-fill if enabled
        if self.config.fill_gaps:
            try:
                from .telegram_backup import run_fill_gaps

                logger.info(f"{entry.log_prefix}Running initial gap-fill...")
                result = await run_fill_gaps(
                    self.config.for_account(entry.account.index), client=client, account_id=entry.row_id
                )
                if result.get("errors", 0) > 0:
                    logger.warning(f"{entry.log_prefix}Initial gap-fill completed with {result['errors']} error(s)")
            except Exception as e:
                logger.error(f"{entry.log_prefix}Initial gap-fill failed: {e}", exc_info=True)

        # Reload tracked chats in this account's listener after initial backup
        if entry.listener:
            await entry.listener._load_tracked_chats()

    async def _heartbeat_loop(self) -> None:
        """Touch the liveness file while the event loop is responsive.

        The Docker HEALTHCHECK (scripts/healthcheck_backup.py) compares this
        file's mtime against a threshold: a dead process, a wedged event loop,
        or an asyncio deadlock all stop the touches — the "dead archiver looks
        healthy" failure 9t6.8.10 exists to expose. Started at the very top of
        run_forever, so hour-long initial sweeps keep a fresh heartbeat: they
        await the network constantly, and a responsive loop keeps scheduling
        this task.
        """
        path = os.getenv("HEARTBEAT_FILE", "/tmp/telegram-archive.heartbeat")
        while True:
            try:
                with open(path, "w") as fh:
                    fh.write(str(int(time.time())))
            except OSError as e:
                logger.warning(f"Could not write heartbeat: {type(e).__name__}")
            await asyncio.sleep(30)

    def _drain_interval_seconds(self) -> int:
        """Seconds between timer drains; 0 when there is no timer.

        No timer with transcription off, no TRANSCRIPTION_URL, or
        TRANSCRIPTION_DRAIN_INTERVAL_MINUTES at 0. The type checks keep a
        bare MagicMock config (the tests') from starting one.
        """
        config = self.config
        if getattr(config, "transcription_enabled", False) is not True:
            return 0
        url = getattr(config, "transcription_url", None)
        if not isinstance(url, str) or not url:
            return 0
        minutes = getattr(config, "transcription_drain_interval_minutes", 0)
        if not isinstance(minutes, int) or isinstance(minutes, bool) or minutes <= 0:
            return 0
        return minutes * 60

    async def _drain_loop(self, interval: int, sleep=asyncio.sleep) -> None:
        """Every ``interval`` seconds, drain each account that has transcription work.

        One adapter and one realtime notifier for the life of the process:
        each would log at info level when built, and an idle tick must log
        nothing at that level. The next sleep starts when a tick ends, so two
        timer drains never overlap. A database that cannot be opened is a
        warning and is tried again on the next tick.

        After a tick that ended on the server's side (see ``_drain_tick``)
        the wait doubles, up to a day, and a tick in which the server
        transcribed or took a file sets it back to ``interval``. A server
        that takes a request and then times out, or answers 5xx, spends a
        failed row on the newest waiting file each time, and the drain
        retries that file at once: at a fixed 15 minutes a day of such an
        outage would give up on dozens of files, where the daily pass spent
        one try. A tick with nothing to do leaves the wait as it is.
        """
        from .db import create_adapter
        from .realtime import RealtimeNotifier

        db = None
        notifier = None
        wait = interval
        try:
            while True:
                await sleep(wait)
                if db is None:
                    try:
                        db = await create_adapter()
                    except Exception as e:
                        logger.warning(f"Transcription drain: database not available ({type(e).__name__})")
                        continue
                    notifier = RealtimeNotifier(getattr(db, "db_manager", None))
                verdict = await self._drain_tick(db, notifier)
                if verdict == _DRAIN_PROGRESS:
                    wait = interval
                elif verdict == _DRAIN_TROUBLE:
                    wait = min(wait * 2, max(interval, _DRAIN_MAX_WAIT_SECONDS))
                    logger.info(
                        f"Transcription timer: the drain ended on the server's side; next timer drain in "
                        f"{wait // 60} minutes"
                    )
        finally:
            if db is not None:
                with contextlib.suppress(Exception):
                    await db.close()

    async def _drain_tick(self, db, notifier) -> str | None:
        """One timer drain per account, in config order, for those with work waiting.

        An account whose row is not resolved yet (it never connected) is
        skipped. Its connection is not needed otherwise: a Telegram outage
        does not stop the drain. One account's failure never stops the
        next account or the loop.

        Returns ``_DRAIN_PROGRESS`` when any account's drain had a file
        transcribed or taken by the server, else ``_DRAIN_TROUBLE`` when
        any drain ended on the server's side (``_drain_trouble``), else
        None: nothing waited, or nothing said either way.
        """
        from .transcription import drain_if_waiting

        progress = trouble = False
        for entry in self._accounts:
            if entry.row_id is None:
                continue
            try:
                stats = await drain_if_waiting(
                    self.config.for_account(entry.account.index), db, account_id=entry.row_id, notifier=notifier
                )
            except Exception as e:
                # Type name only, as everywhere here: exception text can carry a URL.
                logger.warning(f"{entry.log_prefix}Transcription drain failed: {type(e).__name__}")
                continue
            if not isinstance(stats, dict):
                continue
            if stats.get("done", 0) > 0 or stats.get("submitted", 0) > 0:
                progress = True
            elif _drain_trouble(stats):
                trouble = True
        if progress:
            return _DRAIN_PROGRESS
        return _DRAIN_TROUBLE if trouble else None

    async def run_forever(self):
        """
        Keep the scheduler running with optional listeners.

        Flow:
        1. Connect to Telegram (one shared connection per account)
        2. Start scheduler
        3. Start listeners if enabled (each on its account's shared connection)
        4. Run initial backup, account by account (shared connections)
        5. Keep running until stopped
        """
        # Liveness heartbeat for the Docker healthcheck — first, so a slow
        # connect or an hours-long initial sweep never reads as dead.
        heartbeat_task = asyncio.create_task(self._heartbeat_loop(), name="health_heartbeat")
        # asyncio-native shutdown (9t6.8.9): SIGTERM/SIGINT cancel THIS task,
        # so a docker stop during connect or an hours-long initial sweep
        # interrupts the in-flight await and the teardown in finally actually
        # runs. The sync handlers from __init__ only flip `running`, which
        # nothing checks until the keep-alive loop — during startup the grace
        # period just expired into SIGKILL.
        self._shutdown_requested = False
        main_task = asyncio.current_task()
        loop = asyncio.get_running_loop()
        registered_signals: list[int] = []
        for signum in (signal.SIGINT, signal.SIGTERM):
            try:
                loop.add_signal_handler(signum, self._request_shutdown, main_task, signum)
                registered_signals.append(signum)
            except NotImplementedError, RuntimeError:
                # Platforms/threads without loop signal support keep the
                # sync fallback from __init__.
                break
        # The outer finally owns the heartbeat's lifetime: startup failures in
        # connect/start must not leave it ticking a "healthy" file behind.
        try:
            # Establish shared connections
            await self._connect()

            # Start scheduler
            self.start()

            # Start real-time listeners if enabled (each uses its shared connection).
            self._listener_enabled = self.config.enable_listener
            await self._start_listener()

            # The transcription drain timer starts before the startup backup, so a
            # press is drained during an hours-long first pass too.
            interval = self._drain_interval_seconds()
            if interval > 0:
                self._drain_task = asyncio.create_task(self._drain_loop(interval), name="transcription_drain")
                logger.info(
                    f"Transcription drain every {interval // 60} minutes (TRANSCRIPTION_DRAIN_INTERVAL_MINUTES)"
                )

            # Run initial backup immediately on startup (uses shared connections)
            logger.info("Running initial backup on startup...")
            async with self._backup_lock:
                try:
                    for entry in self._accounts:
                        try:
                            await self._initial_backup_account(entry)
                        except Exception as e:
                            # Same continuation rule as the scheduled sweep: only a
                            # single-account deployment lets the failure reach the
                            # pre-8.0 catch below.
                            if len(self._accounts) == 1:
                                raise
                            logger.error(f"account {entry.account.index} failed: {type(e).__name__}")
                except Exception as e:
                    logger.error(f"Initial backup failed: {e}", exc_info=True)

            # Keep running until stopped
            try:
                while self.running:
                    await asyncio.sleep(1)

                    # Check if any listener task died, or never came up at all (a failed
                    # restart leaves listener_task as None -- see _start_account_listener),
                    # and restart it either way. Retrying on None (not just "died") is what
                    # keeps a flapping listener from being permanently disabled after a
                    # single failed restart attempt. Only dead entries are restarted --
                    # healthy accounts' listeners keep running untouched.
                    if self._listener_enabled and any(
                        entry.listener_task is None or entry.listener_task.done() for entry in self._accounts
                    ):
                        for entry in self._accounts:
                            if entry.listener_task is not None and entry.listener_task.done():
                                # Check if there was an exception
                                try:
                                    exc = entry.listener_task.exception()
                                    if exc:
                                        logger.error(f"{entry.log_prefix}Listener task died with error: {exc}")
                                except asyncio.CancelledError:
                                    pass

                        logger.warning("Listener task not running, attempting restart...")
                        await self._stop_listener(only_dead=True)
                        # Brief pause before reconnecting, spent with the new
                        # handlers already attached (_start_account_listener).
                        await self._start_listener(delay=5)

            except KeyboardInterrupt:
                logger.info("Keyboard interrupt received")
        except asyncio.CancelledError:
            # A signal (or the embedder) cancelled us mid-await: the graceful
            # path, not an error — teardown runs in finally either way.
            logger.info("Shutdown requested; tearing down gracefully...")
        finally:
            heartbeat_task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await heartbeat_task
            # A drain cancelled mid-request leaves its row queued; the next
            # drain sends it again after ten minutes. Its loop closes its adapter.
            drain_task = getattr(self, "_drain_task", None)
            if drain_task is not None:
                drain_task.cancel()
                try:
                    await drain_task
                except asyncio.CancelledError:
                    pass
                except Exception as e:
                    logger.warning(f"Transcription drain teardown failed: {type(e).__name__}")
                self._drain_task = None
            # Teardown steps are independent: one failing must not skip the
            # rest, or a raised listener close leaves connections open.
            try:
                await self._stop_listener()
            except Exception as e:
                logger.warning(f"Listener teardown failed: {type(e).__name__}")
            try:
                self.stop()
            except Exception as e:
                logger.warning(f"Scheduler stop failed: {type(e).__name__}")
            try:
                await self._disconnect()
            except Exception as e:
                logger.warning(f"Disconnect failed: {type(e).__name__}")
            # Removing a loop handler restores SIG_DFL, so this runs LAST:
            # a second signal during the steps above stays a logged no-op
            # (idempotent _request_shutdown) instead of an instant kill.
            for signum in registered_signals:
                with contextlib.suppress(Exception):
                    loop.remove_signal_handler(signum)


# More fires than a minute-resolution cron can make in a day, the extra hour
# of a DST fall-back included: a bound the loop below can never reach honestly.
# What a timer tick tells the drain loop (``_drain_tick``), and the longest
# wait its back-off reaches.
_DRAIN_PROGRESS = "progress"
_DRAIN_TROUBLE = "trouble"
_DRAIN_MAX_WAIT_SECONDS = 24 * 60 * 60


def _drain_trouble(stats: dict) -> bool:
    """Whether a drain with nothing transcribed or taken ended on the server's side.

    A request the server took and never answered, or failed with a 5xx
    (``stalled``), a server that could not be reached mid-run or refused the
    request (``unreachable``, ``refused``), or a file the server refused
    with a 4xx (``failed`` with ``file_refusals``; the two refusals that end
    a run land here). A file that failed only because it is missing here
    is not the server's doing and does not count.
    """
    if any(stats.get(name, 0) > 0 for name in ("stalled", "unreachable", "refused")):
        return True
    return stats.get("failed", 0) > 0 and stats.get("file_refusals", 0) > 0


_MAX_FIRES_COUNTED = 1600


def fires_in_next_day(schedule: str, now: datetime | None = None, timezone: tzinfo | None = None) -> int | None:
    """How often SCHEDULE fires in the 24 hours after ``now``; None when it does not parse.

    ``timezone`` defaults to the local zone, the one the scheduler uses.

    Fire times are compared in UTC. Python compares two datetimes that share a
    zone by their wall clock, so on a DST fall-back day the second 02:00 reads
    as no later than the first, and APScheduler, asked for the next fire after
    the second one in local time, hands it back again: the loop never ended.
    """
    try:
        trigger = CronTrigger.from_crontab(schedule, timezone=timezone)
    except ValueError:
        return None
    start = (now or datetime.now(trigger.timezone)).astimezone(UTC)
    end = start + timedelta(days=1)
    count = 0
    fire = trigger.get_next_fire_time(None, start)
    while fire is not None and fire.astimezone(UTC) < end and count < _MAX_FIRES_COUNTED:
        count += 1
        following = trigger.get_next_fire_time(fire, fire.astimezone(UTC) + timedelta(microseconds=1))
        if following is None or following.astimezone(UTC) <= fire.astimezone(UTC):
            break
        fire = following
    return count


# More full passes a day than this, with the listener on, gets the note below.
_FREQUENT_PASSES_PER_DAY = 4


def capture_mode_lines(config, now: datetime | None = None, timezone: tzinfo | None = None) -> list[str]:
    """The startup lines that say how messages are captured: live, or only by the scheduled pass."""
    if not config.enable_listener:
        return [f"Capture mode: scheduled only (ENABLE_LISTENER=false); full pass on SCHEDULE ({config.schedule})"]
    lines = [f"Capture mode: real time; full pass on SCHEDULE ({config.schedule})"]
    fires = fires_in_next_day(config.schedule, now, timezone)
    if fires is not None and fires > _FREQUENT_PASSES_PER_DAY:
        lines.append(
            f"SCHEDULE runs a full pass {fires} times a day. With the listener on, frequent full passes "
            "are deprecated: they find little that is new and spend Telegram's rate limits. "
            "A daily pass is enough (default 0 3 * * *)."
        )
    return lines


async def main():
    """Main entry point for the scheduler."""
    try:
        # Load configuration
        from .config import Config, setup_logging, sync_deletions_edits_older_budget, sync_deletions_edits_window

        config = Config()
        setup_logging(config)
        # One process per session: refuse to start beside another writer.
        from .session_lock import hold_session_locks_or_exit

        hold_session_locks_or_exit(account.session_path for account in config.accounts)
        config.log_summary()

        logger.info("=" * 60)
        logger.info("Telegram Backup Automation")
        logger.info("=" * 60)
        logger.info(f"Schedule: {config.schedule}")
        logger.info(f"Backup path: {config.backup_path}")
        logger.info(f"Download media: {config.download_media}")
        logger.info(f"Chat types: {', '.join(config.chat_types) or '(whitelist-only mode)'}")
        # Effective per-account capture scope (8.1, #313) — counts only, never ids.
        for account in config.accounts:
            filters = config.filters_for(account.index)
            if filters.whitelist_mode:
                scope = f"whitelist, {len(filters.chat_ids)} chat(s)"
            else:
                include_count = (
                    len(filters.global_include_ids)
                    + len(filters.private_include_ids)
                    + len(filters.groups_include_ids)
                    + len(filters.channels_include_ids)
                )
                exclude_count = (
                    len(filters.global_exclude_ids)
                    + len(filters.private_exclude_ids)
                    + len(filters.groups_exclude_ids)
                    + len(filters.channels_exclude_ids)
                )
                scope = (
                    f"type-based ({', '.join(filters.chat_types) or 'no types'}), "
                    f"+{include_count} include / -{exclude_count} exclude"
                )
            logger.info(f"Capture scope [account {account.index}]: {scope}")
        for line in capture_mode_lines(config):
            logger.info(line)
        config.log_listener_summary()
        if config.sync_deletions_edits:
            days = sync_deletions_edits_window(config)
            if days > 0:
                logger.warning(f"⚠️  SYNC_DELETIONS_EDITS: ENABLED (messages from the last {days:g} days)")
                budget = sync_deletions_edits_older_budget(config)
                if budget > 0:
                    logger.warning(
                        f"   → Older messages are re-checked up to {budget} per account per run, rotating over the chats "
                        "(SYNC_DELETIONS_EDITS_OLDER_PER_RUN)"
                    )
                else:
                    logger.warning("   → Older messages are re-checked only on a run with SYNC_DELETIONS_EDITS_DAYS=0")
            else:
                logger.warning("⚠️  SYNC_DELETIONS_EDITS: ENABLED")
                logger.warning("   → Will re-check ALL messages for edits/deletions each run")
                logger.warning("   → This is expensive but catches changes made while offline")
        logger.info("=" * 60)

        # Migrate flat _shared/ to sharded layout (idempotent, runs once)
        from .migrate_shared_media import migrate_shared_media

        migrate_shared_media(config.media_path)

        # Create and run scheduler
        scheduler = BackupScheduler(config)
        await scheduler.run_forever()

    except ValueError as e:
        logger.error(f"Configuration error: {e}")
        sys.exit(1)
    except Exception as e:
        logger.error(f"Fatal error: {e}", exc_info=True)
        sys.exit(1)


if __name__ == "__main__":
    asyncio.run(main())
