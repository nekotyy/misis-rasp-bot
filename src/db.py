import json
import logging
import os
import re
import tempfile
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager
from datetime import UTC, datetime, timedelta
from pathlib import Path
from time import monotonic
from typing import Any

import aiosqlite

from src.account_schema import ACCOUNTS_SCHEMA_V1
from src.account_service import AccountService
from src.models import ScheduleSnapshot, UserRecord
from src.outbox_store import OUTBOX_SCHEMA
from src.schedule_archive import archive_accepted_snapshot
from src.schedule_archive_schema import (
    SCHEDULE_ARCHIVE_BACKFILL_SCHEMA_V1,
    SCHEDULE_ARCHIVE_MARKERS_SCHEMA_V1,
    SCHEDULE_ARCHIVE_SCHEMA_V1,
)

logger = logging.getLogger(__name__)


# Бот и веб-админка пишут в одну SQLite из разных процессов. Штатные 5 секунд
# ожидания блокировки под нагрузкой (рассылка + автоподсчёт) заканчивались
# "database is locked" и падением обработчика у пользователя.
SQLITE_BUSY_TIMEOUT_SECONDS = 30.0


class Database:
    def __init__(self, path: Path) -> None:
        self.path = path

    def _connect(self) -> aiosqlite.Connection:
        return aiosqlite.connect(self.path, timeout=SQLITE_BUSY_TIMEOUT_SECONDS)

    @asynccontextmanager
    async def snapshot(self) -> AsyncIterator[Path]:
        """Временная согласованная копия SQLite, включая подтверждённые записи WAL."""
        with tempfile.TemporaryDirectory(prefix="bot-backup-") as directory:
            path = Path(directory) / self.path.name
            async with (
                aiosqlite.connect(self.path.resolve().as_uri() + "?mode=ro", uri=True, timeout=SQLITE_BUSY_TIMEOUT_SECONDS) as source,
                aiosqlite.connect(path) as target,
            ):
                await source.backup(target)
            yield path

    async def initialize(self) -> None:
        async with self._connect() as db:
            await db.executescript(OUTBOX_SCHEMA)
            await db.executescript(SCHEDULE_ARCHIVE_SCHEMA_V1)
            await db.executescript(SCHEDULE_ARCHIVE_BACKFILL_SCHEMA_V1)
            await db.executescript(SCHEDULE_ARCHIVE_MARKERS_SCHEMA_V1)
            await db.executescript(ACCOUNTS_SCHEMA_V1)
            await db.executescript(
                """
                PRAGMA journal_mode=WAL;

                CREATE TABLE IF NOT EXISTS users (
                    platform TEXT NOT NULL,
                    user_id INTEGER NOT NULL,
                    username TEXT,
                    full_name TEXT,
                    subscription_type TEXT,
                    subscription_key TEXT,
                    subscription_title TEXT,
                    subscription_url TEXT,
                    audience_subscription_key TEXT,
                    audience_subscription_title TEXT,
                    audience_subscription_url TEXT,
                    group_name TEXT,
                    schedule_id INTEGER,
                    is_admin INTEGER NOT NULL DEFAULT 0,
                    is_editor INTEGER NOT NULL DEFAULT 0,
                    homework_notifications_enabled INTEGER NOT NULL DEFAULT 1,
                    delivery_disabled_auto INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL,
                    last_seen_at TEXT NOT NULL,
                    PRIMARY KEY (platform, user_id)
                );

                CREATE TABLE IF NOT EXISTS schedule_snapshots (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    snapshot_type TEXT NOT NULL,
                    source_type TEXT,
                    source_key TEXT,
                    source_title TEXT,
                    source_url TEXT,
                    group_name TEXT,
                    schedule_id INTEGER,
                    snapshot_hash TEXT NOT NULL,
                    content_json TEXT NOT NULL,
                    fetched_at TEXT NOT NULL,
                    created_at TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS change_events (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    source_type TEXT,
                    source_key TEXT,
                    source_title TEXT,
                    source_url TEXT,
                    group_name TEXT,
                    schedule_id INTEGER,
                    snapshot_hash TEXT NOT NULL,
                    message TEXT NOT NULL,
                    changed_dates_json TEXT NOT NULL,
                    payload_json TEXT NOT NULL,
                    created_at TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS delivery_events (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    message_id TEXT,
                    campaign_type TEXT NOT NULL,
                    platform TEXT NOT NULL,
                    user_id INTEGER NOT NULL,
                    via_broker INTEGER NOT NULL DEFAULT 0,
                    status TEXT NOT NULL,
                    attempt INTEGER NOT NULL DEFAULT 1,
                    error_text TEXT,
                    created_at TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS lesson_counters (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    schedule_id INTEGER,
                    subject TEXT NOT NULL,
                    teacher TEXT NOT NULL,
                    subject_norm TEXT NOT NULL,
                    teacher_norm TEXT NOT NULL,
                    passed_count INTEGER NOT NULL DEFAULT 0,
                    total_count INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL,
                    UNIQUE(schedule_id, subject_norm, teacher_norm)
                );

                CREATE TABLE IF NOT EXISTS lesson_counter_events (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    counter_id INTEGER NOT NULL,
                    schedule_id INTEGER,
                    date_iso TEXT NOT NULL,
                    lesson_number INTEGER NOT NULL,
                    subject TEXT NOT NULL,
                    teacher TEXT NOT NULL,
                    classroom TEXT,
                    created_at TEXT NOT NULL,
                    UNIQUE(counter_id, date_iso, lesson_number),
                    FOREIGN KEY(counter_id) REFERENCES lesson_counters(id) ON DELETE CASCADE
                );

                CREATE TABLE IF NOT EXISTS web_users (
                    login TEXT PRIMARY KEY,
                    password_hash TEXT NOT NULL,
                    permissions_json TEXT NOT NULL,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL
                );

                CREATE TABLE IF NOT EXISTS star_donations (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    user_id INTEGER NOT NULL,
                    username TEXT,
                    full_name TEXT,
                    stars INTEGER NOT NULL,
                    charge_id TEXT NOT NULL,
                    refunded INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL,
                    refunded_at TEXT
                );

                CREATE TABLE IF NOT EXISTS daily_lesson_counter_logs (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    target_date_iso TEXT NOT NULL,
                    group_name TEXT NOT NULL,
                    processed_at TEXT NOT NULL,
                    UNIQUE(target_date_iso, group_name)
                );

                CREATE TABLE IF NOT EXISTS system_errors (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    component TEXT NOT NULL,
                    error_type TEXT NOT NULL,
                    message TEXT NOT NULL,
                    details TEXT,
                    created_at TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS ocr_status_snapshot (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    payload_json TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS groups (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    schedule_id INTEGER,
                    group_name TEXT NOT NULL,
                    department_id INTEGER NOT NULL DEFAULT 0,
                    department_code TEXT NOT NULL DEFAULT '',
                    department_name TEXT NOT NULL DEFAULT '',
                    url TEXT NOT NULL DEFAULT '',
                    updated_at TEXT NOT NULL
                );

                CREATE UNIQUE INDEX IF NOT EXISTS idx_groups_group_name ON groups(group_name);
                CREATE UNIQUE INDEX IF NOT EXISTS idx_groups_schedule_id ON groups(schedule_id) WHERE schedule_id IS NOT NULL;

                CREATE TABLE IF NOT EXISTS search_targets (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    kind TEXT NOT NULL,
                    title TEXT NOT NULL,
                    url TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );

                CREATE UNIQUE INDEX IF NOT EXISTS idx_search_targets_kind_url ON search_targets(kind, url);

                CREATE TABLE IF NOT EXISTS feedback_messages (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    created_at TEXT NOT NULL,
                    platform TEXT NOT NULL,
                    user_id INTEGER NOT NULL,
                    user_name TEXT,
                    message_type TEXT NOT NULL,
                    message_text TEXT NOT NULL,
                    status TEXT NOT NULL DEFAULT 'open',
                    reply_text TEXT,
                    replied_at TEXT
                );

                CREATE INDEX IF NOT EXISTS idx_feedback_platform_user ON feedback_messages(platform, user_id);
                """
            )
            await self._ensure_column(db, "users", "group_name", "TEXT")
            await self._ensure_column(db, "users", "schedule_id", "INTEGER")
            await self._ensure_column(db, "users", "subscription_type", "TEXT")
            await self._ensure_column(db, "users", "subscription_key", "TEXT")
            await self._ensure_column(db, "users", "subscription_title", "TEXT")
            await self._ensure_column(db, "users", "subscription_url", "TEXT")
            await self._ensure_column(db, "users", "audience_subscription_key", "TEXT")
            await self._ensure_column(db, "users", "audience_subscription_title", "TEXT")
            await self._ensure_column(db, "users", "audience_subscription_url", "TEXT")
            await self._ensure_column(db, "users", "is_editor", "INTEGER NOT NULL DEFAULT 0")
            await self._ensure_column(db, "users", "homework_notifications_enabled", "INTEGER NOT NULL DEFAULT 1")
            await self._ensure_column(db, "users", "delivery_disabled_auto", "INTEGER NOT NULL DEFAULT 0")
            await self._ensure_column(db, "users", "custom_sticker_file_id", "TEXT")
            await self._ensure_column(db, "users", "university_subgroup", "INTEGER")
            await self._ensure_column(db, "schedule_snapshots", "source_type", "TEXT")
            await self._ensure_column(db, "schedule_snapshots", "source_key", "TEXT")
            await self._ensure_column(db, "schedule_snapshots", "source_title", "TEXT")
            await self._ensure_column(db, "schedule_snapshots", "source_url", "TEXT")
            await self._ensure_column(db, "schedule_snapshots", "group_name", "TEXT")
            await self._ensure_column(db, "schedule_snapshots", "schedule_id", "INTEGER")
            await self._ensure_column(db, "change_events", "source_type", "TEXT")
            await self._ensure_column(db, "change_events", "source_key", "TEXT")
            await self._ensure_column(db, "change_events", "source_title", "TEXT")
            await self._ensure_column(db, "change_events", "source_url", "TEXT")
            await self._ensure_column(db, "change_events", "group_name", "TEXT")
            await self._ensure_column(db, "change_events", "schedule_id", "INTEGER")
            await self._ensure_column(db, "delivery_events", "message_id", "TEXT")
            await self._ensure_column(db, "delivery_events", "campaign_type", "TEXT NOT NULL DEFAULT 'notification'")
            await self._ensure_column(db, "delivery_events", "platform", "TEXT NOT NULL DEFAULT 'telegram'")
            await self._ensure_column(db, "delivery_events", "user_id", "INTEGER NOT NULL DEFAULT 0")
            await self._ensure_column(db, "delivery_events", "via_broker", "INTEGER NOT NULL DEFAULT 0")
            await self._ensure_column(db, "delivery_events", "status", "TEXT NOT NULL DEFAULT 'sent'")
            await self._ensure_column(db, "delivery_events", "attempt", "INTEGER NOT NULL DEFAULT 1")
            await self._ensure_column(db, "delivery_events", "error_text", "TEXT")
            await self._ensure_column(db, "delivery_events", "created_at", "TEXT")
            await self._ensure_column(db, "lesson_counters", "schedule_id", "INTEGER")
            await self._ensure_column(db, "lesson_counters", "subject", "TEXT NOT NULL DEFAULT ''")
            await self._ensure_column(db, "lesson_counters", "teacher", "TEXT NOT NULL DEFAULT ''")
            await self._ensure_column(db, "lesson_counters", "subject_norm", "TEXT NOT NULL DEFAULT ''")
            await self._ensure_column(db, "lesson_counters", "teacher_norm", "TEXT NOT NULL DEFAULT ''")
            await self._ensure_column(db, "lesson_counters", "passed_count", "INTEGER NOT NULL DEFAULT 0")
            await self._ensure_column(db, "lesson_counters", "total_count", "INTEGER NOT NULL DEFAULT 0")
            await self._ensure_column(db, "lesson_counters", "created_at", "TEXT")
            await self._ensure_column(db, "lesson_counters", "updated_at", "TEXT")
            await self._ensure_column(db, "lesson_counter_events", "counter_id", "INTEGER NOT NULL DEFAULT 0")
            await self._ensure_column(db, "lesson_counter_events", "schedule_id", "INTEGER")
            await self._ensure_column(db, "lesson_counter_events", "date_iso", "TEXT NOT NULL DEFAULT ''")
            await self._ensure_column(db, "lesson_counter_events", "lesson_number", "INTEGER NOT NULL DEFAULT 0")
            await self._ensure_column(db, "lesson_counter_events", "subject", "TEXT NOT NULL DEFAULT ''")
            await self._ensure_column(db, "lesson_counter_events", "teacher", "TEXT NOT NULL DEFAULT ''")
            await self._ensure_column(db, "lesson_counter_events", "classroom", "TEXT")
            await self._ensure_column(db, "lesson_counter_events", "created_at", "TEXT")
            await db.execute(
                """
                UPDATE users
                SET
                    subscription_type = COALESCE(subscription_type, CASE WHEN schedule_id IS NOT NULL THEN 'group' END),
                    subscription_key = COALESCE(subscription_key, CASE WHEN schedule_id IS NOT NULL THEN 'group:' || schedule_id END),
                    subscription_title = COALESCE(subscription_title, group_name),
                    subscription_url = COALESCE(subscription_url, CASE WHEN schedule_id IS NOT NULL THEN 'rasp:' || schedule_id END)
                """
            )
            await db.execute(
                """
                UPDATE schedule_snapshots
                SET
                    source_type = COALESCE(source_type, CASE WHEN schedule_id IS NOT NULL THEN 'group' END),
                    source_key = COALESCE(source_key, CASE WHEN schedule_id IS NOT NULL THEN 'group:' || schedule_id END),
                    source_title = COALESCE(source_title, group_name),
                    source_url = COALESCE(source_url, CASE WHEN schedule_id IS NOT NULL THEN 'rasp:' || schedule_id END)
                """
            )
            await db.execute(
                """
                UPDATE change_events
                SET
                    source_type = COALESCE(source_type, CASE WHEN schedule_id IS NOT NULL THEN 'group' END),
                    source_key = COALESCE(source_key, CASE WHEN schedule_id IS NOT NULL THEN 'group:' || schedule_id END),
                    source_title = COALESCE(source_title, group_name),
                    source_url = COALESCE(source_url, CASE WHEN schedule_id IS NOT NULL THEN 'rasp:' || schedule_id END)
                """
            )
            await db.execute(
                """
                DELETE FROM change_events
                WHERE id IN (
                    SELECT newer.id
                    FROM change_events AS newer
                    JOIN change_events AS older
                        ON newer.source_key = older.source_key
                        AND newer.snapshot_hash = older.snapshot_hash
                        AND substr(newer.created_at, 1, 10) = substr(older.created_at, 1, 10)
                        AND newer.source_key IS NOT NULL
                        AND newer.id > older.id
                )
                """
            )
            await db.execute(
                """
                DROP INDEX IF EXISTS idx_change_events_source_key_snapshot_hash
                """
            )
            await db.execute(
                """
                DROP INDEX IF EXISTS idx_change_events_source_key_snapshot_hash_day
                """
            )
            await db.execute(
                """
                CREATE UNIQUE INDEX IF NOT EXISTS idx_change_events_source_key_snapshot_hash_day
                ON change_events(source_key, snapshot_hash, substr(created_at, 1, 10))
                """
            )
            await db.execute(
                """
                CREATE INDEX IF NOT EXISTS idx_delivery_events_status_campaign
                ON delivery_events(status, campaign_type)
                """
            )
            await db.execute(
                """
                CREATE INDEX IF NOT EXISTS idx_delivery_events_status_broker
                ON delivery_events(status, via_broker)
                """
            )
            await db.execute(
                """
                CREATE INDEX IF NOT EXISTS idx_delivery_events_platform_status_created
                ON delivery_events(platform, status, created_at)
                """
            )
            await db.execute(
                """
                CREATE INDEX IF NOT EXISTS idx_delivery_events_platform_user_id
                ON delivery_events(platform, user_id, id)
                """
            )
            await db.execute(
                """
                CREATE UNIQUE INDEX IF NOT EXISTS idx_lesson_counters_source
                ON lesson_counters(schedule_id, subject_norm, teacher_norm)
                """
            )
            await db.execute(
                """
                CREATE UNIQUE INDEX IF NOT EXISTS idx_lesson_counter_events_once
                ON lesson_counter_events(counter_id, date_iso, lesson_number)
                """
            )
            await db.commit()

    _SAFE_IDENTIFIER_RE = re.compile(r"^[a-zA-Z_][a-zA-Z0-9_]*$")

    _TELEGRAM_PERMANENT_FAILURE_PHRASES = (
        "telegramforbiddenerror",
        "forbidden: bot was blocked by the user",
        "bot was blocked by the user",
        "chat not found",
        "user is deactivated",
        "have no rights to send a message",
    )

    @classmethod
    def _telegram_permanent_failure_sql(cls, column: str = "error_text") -> str:
        """SQL condition matching Telegram delivery errors that mean the user is permanently unreachable."""
        conditions = " OR ".join(
            f"lower(COALESCE({column}, '')) LIKE '%{phrase}%'" for phrase in cls._TELEGRAM_PERMANENT_FAILURE_PHRASES
        )
        return f"({conditions})"

    @staticmethod
    def _source_scope_condition(schedule_id: int | None, source_key: str | None) -> tuple[str, tuple]:
        """Условие (без WHERE/AND), сужающее выборку до одного источника: source_key приоритетнее schedule_id, оба None — без ограничения (пустая строка)."""
        if source_key is not None:
            return "source_key = ?", (source_key,)
        if schedule_id is not None:
            return "schedule_id = ?", (schedule_id,)
        return "", ()

    async def _ensure_column(self, db: aiosqlite.Connection, table_name: str, column_name: str, definition: str) -> None:
        if not self._SAFE_IDENTIFIER_RE.match(table_name) or not self._SAFE_IDENTIFIER_RE.match(column_name):
            raise ValueError(f"Unsafe identifier: {table_name!r} / {column_name!r}")
        cursor = await db.execute(f"PRAGMA table_info({table_name})")
        columns = await cursor.fetchall()
        if any(column[1] == column_name for column in columns):
            return
        await db.execute(f"ALTER TABLE {table_name} ADD COLUMN {column_name} {definition}")

    async def upsert_user(
        self,
        platform: str,
        user_id: int,
        username: str | None,
        full_name: str | None,
        subscription_type: str | None = None,
        subscription_key: str | None = None,
        subscription_title: str | None = None,
        subscription_url: str | None = None,
        audience_subscription_key: str | None = None,
        audience_subscription_title: str | None = None,
        audience_subscription_url: str | None = None,
        group_name: str | None = None,
        schedule_id: int | None = None,
        is_admin: bool = False,
        is_editor: bool = False,
    ) -> None:
        now = datetime.now().isoformat(timespec="seconds")
        async with self._connect() as db:
            await db.execute(
                """
                INSERT INTO users (
                    platform, user_id, username, full_name, subscription_type, subscription_key, subscription_title, subscription_url, audience_subscription_key, audience_subscription_title, audience_subscription_url, group_name, schedule_id, is_admin, is_editor, homework_notifications_enabled, delivery_disabled_auto, created_at, last_seen_at
                )
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(platform, user_id) DO UPDATE SET
                    username = excluded.username,
                    full_name = excluded.full_name,
                    subscription_type = COALESCE(excluded.subscription_type, users.subscription_type),
                    subscription_key = COALESCE(excluded.subscription_key, users.subscription_key),
                    subscription_title = COALESCE(excluded.subscription_title, users.subscription_title),
                    subscription_url = COALESCE(excluded.subscription_url, users.subscription_url),
                    university_subgroup = CASE
                        WHEN excluded.subscription_key IS NOT NULL AND excluded.subscription_key IS NOT users.subscription_key THEN NULL
                        ELSE users.university_subgroup
                    END,
                    audience_subscription_key = COALESCE(excluded.audience_subscription_key, users.audience_subscription_key),
                    audience_subscription_title = COALESCE(excluded.audience_subscription_title, users.audience_subscription_title),
                    audience_subscription_url = COALESCE(excluded.audience_subscription_url, users.audience_subscription_url),
                    group_name = COALESCE(excluded.group_name, users.group_name),
                    schedule_id = COALESCE(excluded.schedule_id, users.schedule_id),
                    is_admin = excluded.is_admin,
                    is_editor = COALESCE(users.is_editor, excluded.is_editor),
                    -- Пользователь снова пишет боту — значит, доставка возможна:
                    -- снимаем автоотключение (например, после разблокировки бота).
                    homework_notifications_enabled = CASE
                        WHEN users.delivery_disabled_auto = 1 THEN 1
                        ELSE users.homework_notifications_enabled
                    END,
                    delivery_disabled_auto = 0,
                    last_seen_at = excluded.last_seen_at
                """,
                (
                    platform,
                    user_id,
                    username,
                    full_name,
                    subscription_type,
                    subscription_key,
                    subscription_title,
                    subscription_url,
                    audience_subscription_key,
                    audience_subscription_title,
                    audience_subscription_url,
                    group_name,
                    schedule_id,
                    int(is_admin),
                    int(is_editor),
                    1,
                    0,
                    now,
                    now,
                ),
            )
            await db.commit()

    async def list_users(
        self,
        platform: str | None = None,
        schedule_id: int | None = None,
        subscription_key: str | None = None,
        target_audience: str = "all",
    ) -> list[UserRecord]:
        query = """
            SELECT
                platform,
                user_id,
                username,
                full_name,
                subscription_type,
                subscription_key,
                subscription_title,
                subscription_url,
                audience_subscription_key,
                audience_subscription_title,
                audience_subscription_url,
                group_name,
                schedule_id,
                is_admin,
                is_editor,
                homework_notifications_enabled,
                delivery_disabled_auto,
                created_at,
                last_seen_at,
                custom_sticker_file_id,
                university_subgroup
            FROM users
        """
        clauses: list[str] = []
        params: list[object] = []
        if platform:
            clauses.append("platform = ?")
            params.append(platform)
        if schedule_id is not None:
            clauses.append("schedule_id = ?")
            params.append(schedule_id)
        if subscription_key is not None:
            clauses.append("subscription_key = ?")
            params.append(subscription_key)
        if target_audience == "teachers":
            clauses.append("subscription_type = 'teacher'")
        elif target_audience == "students":
            clauses.append("(COALESCE(subscription_type, 'group') != 'teacher')")
        if clauses:
            query += " WHERE " + " AND ".join(clauses)
        query += " ORDER BY platform, created_at"

        async with self._connect() as db:
            cursor = await db.execute(query, tuple(params))
            rows = await cursor.fetchall()

        return [self._row_to_user_record(row) for row in rows]

    @staticmethod
    def _row_to_user_record(row) -> UserRecord:
        return UserRecord(
            platform=row[0],
            user_id=row[1],
            username=row[2],
            full_name=row[3],
            subscription_type=row[4],
            subscription_key=row[5],
            subscription_title=row[6],
            subscription_url=row[7],
            audience_subscription_key=row[8],
            audience_subscription_title=row[9],
            audience_subscription_url=row[10],
            group_name=row[11],
            schedule_id=row[12],
            is_admin=bool(row[13]),
            is_editor=bool(row[14]),
            homework_notifications_enabled=bool(row[15]),
            delivery_disabled_auto=bool(row[16]),
            created_at=row[17],
            last_seen_at=row[18],
            custom_sticker_file_id=row[19] if len(row) > 19 else None,
            university_subgroup=row[20] if len(row) > 20 else None,
        )

    async def get_users_for_platform(
        self,
        platform: str,
        schedule_id: int | None = None,
        subscription_key: str | None = None,
        target_audience: str = "all",
    ) -> list[UserRecord]:
        return await self.list_users(
            platform=platform,
            schedule_id=schedule_id,
            subscription_key=subscription_key,
            target_audience=target_audience,
        )

    async def get_user(self, platform: str, user_id: int) -> UserRecord | None:
        async with self._connect() as db:
            cursor = await db.execute(
                """
                SELECT
                    platform,
                    user_id,
                    username,
                    full_name,
                    subscription_type,
                    subscription_key,
                    subscription_title,
                    subscription_url,
                    audience_subscription_key,
                    audience_subscription_title,
                    audience_subscription_url,
                    group_name,
                    schedule_id,
                    is_admin,
                    is_editor,
                    homework_notifications_enabled,
                    delivery_disabled_auto,
                    created_at,
                    last_seen_at,
                    custom_sticker_file_id,
                    university_subgroup
                FROM users
                WHERE platform = ? AND user_id = ?
                LIMIT 1
                """,
                (platform, user_id),
            )
            row = await cursor.fetchone()
        if not row:
            return None
        return self._row_to_user_record(row)

    async def set_user_group(self, platform: str, user_id: int, group_name: str, schedule_id: int) -> None:
        await self.set_user_subscription(
            platform=platform,
            user_id=user_id,
            subscription_type="group",
            subscription_key=f"group:{schedule_id}",
            subscription_title=group_name,
            subscription_url=f"rasp:{schedule_id}",
            group_name=group_name,
            schedule_id=schedule_id,
        )

    async def set_user_subscription(
        self,
        platform: str,
        user_id: int,
        subscription_type: str,
        subscription_key: str,
        subscription_title: str,
        subscription_url: str,
        group_name: str | None = None,
        schedule_id: int | None = None,
    ) -> None:
        async with self._connect() as db:
            await db.execute(
                """
                UPDATE users
                SET
                    subscription_type = ?,
                    subscription_key = ?,
                    subscription_title = ?,
                    subscription_url = ?,
                    group_name = ?,
                    schedule_id = ?,
                    university_subgroup = CASE WHEN subscription_key IS ? THEN university_subgroup ELSE NULL END
                WHERE platform = ? AND user_id = ?
                """,
                (
                    subscription_type,
                    subscription_key,
                    subscription_title,
                    subscription_url,
                    group_name,
                    schedule_id,
                    subscription_key,
                    platform,
                    user_id,
                ),
            )
            account = await AccountService.get_or_create_account(db, platform, user_id)
            await AccountService.add_subscription(
                db,
                account.id,
                subscription_type=subscription_type,
                subscription_key=subscription_key,
                subscription_title=subscription_title,
                subscription_url=subscription_url,
                group_name=group_name,
                schedule_id=schedule_id,
                is_primary=True,
            )
            await db.commit()

    async def clear_user_group(self, platform: str, user_id: int) -> None:
        await self.clear_user_subscription(platform, user_id)

    async def set_university_subgroup(self, platform: str, user_id: int, schedule_id: int, subgroup: int | None) -> bool:
        if subgroup is not None and (type(subgroup) is not int or not 1 <= subgroup <= 99):
            raise ValueError("Недопустимая подгруппа")
        async with self._connect() as db:
            cursor = await db.execute(
                """UPDATE users SET university_subgroup = ? WHERE platform = ? AND user_id = ?
                   AND subscription_type = 'group' AND schedule_id = ? AND schedule_id < 0""",
                (subgroup, platform, user_id, schedule_id),
            )
            if cursor.rowcount:
                account = await AccountService.get_account_by_identity(db, platform, user_id)
                if account and account.primary_subscription:
                    await AccountService.update_subscription(
                        db,
                        account.id,
                        account.primary_subscription.id,
                        university_subgroup=subgroup or 0,
                    )
            await db.commit()
        return bool(cursor.rowcount)

    async def get_university_notification_subgroups(self, subscription_key: str) -> list[int | None]:
        async with self._connect() as db:
            rows = await (await db.execute(
                """SELECT DISTINCT university_subgroup FROM users WHERE subscription_key = ?
                   AND subscription_type = 'group' AND schedule_id < 0 AND homework_notifications_enabled = 1
                   ORDER BY university_subgroup""", (subscription_key,),
            )).fetchall()
        return [row[0] for row in rows]

    async def set_user_audience_subscription(
        self,
        platform: str,
        user_id: int,
        audience_subscription_key: str,
        audience_subscription_title: str,
        audience_subscription_url: str,
    ) -> None:
        async with self._connect() as db:
            await db.execute(
                """
                UPDATE users
                SET
                    audience_subscription_key = ?,
                    audience_subscription_title = ?,
                    audience_subscription_url = ?
                WHERE platform = ? AND user_id = ?
                """,
                (
                    audience_subscription_key,
                    audience_subscription_title,
                    audience_subscription_url,
                    platform,
                    user_id,
                ),
            )
            account = await AccountService.get_or_create_account(db, platform, user_id)
            await AccountService.add_subscription(
                db,
                account.id,
                subscription_type="audience",
                subscription_key=audience_subscription_key,
                subscription_title=audience_subscription_title,
                subscription_url=audience_subscription_url,
                group_name=audience_subscription_title,
                is_primary=False,
            )
            await db.commit()

    async def clear_user_audience_subscription(self, platform: str, user_id: int) -> None:
        async with self._connect() as db:
            await db.execute(
                """
                UPDATE users
                SET
                    audience_subscription_key = NULL,
                    audience_subscription_title = NULL,
                    audience_subscription_url = NULL
                WHERE platform = ? AND user_id = ?
                """,
                (platform, user_id),
            )
            account = await AccountService.get_account_by_identity(db, platform, user_id)
            if account:
                for sub in account.subscriptions:
                    if sub.subscription_type == "audience":
                        await AccountService.remove_subscription(db, account.id, sub.id)
            await db.commit()

    async def clear_user_subscription(self, platform: str, user_id: int) -> None:
        async with self._connect() as db:
            await db.execute(
                """
                UPDATE users
                SET
                    subscription_type = NULL,
                    subscription_key = NULL,
                    subscription_title = NULL,
                    subscription_url = NULL,
                    audience_subscription_key = NULL,
                    audience_subscription_title = NULL,
                    audience_subscription_url = NULL,
                    group_name = NULL,
                    schedule_id = NULL,
                    university_subgroup = NULL
                WHERE platform = ? AND user_id = ?
                """,
                (platform, user_id),
            )
            account = await AccountService.get_account_by_identity(db, platform, user_id)
            if account:
                for sub in account.subscriptions:
                    if sub.is_primary:
                        await AccountService.remove_subscription(db, account.id, sub.id)
            await db.commit()

    async def set_editor(self, platform: str, user_id: int, is_editor: bool) -> None:
        async with self._connect() as db:
            await db.execute(
                """
                UPDATE users
                SET is_editor = ?
                WHERE platform = ? AND user_id = ?
                """,
                (int(is_editor), platform, user_id),
            )
            await db.commit()

    async def set_notifications_enabled(self, platform: str, user_id: int, enabled: bool) -> None:
        async with self._connect() as db:
            await db.execute(
                """
                UPDATE users
                SET
                    homework_notifications_enabled = ?,
                    delivery_disabled_auto = CASE WHEN ? = 1 THEN 0 ELSE delivery_disabled_auto END
                WHERE platform = ? AND user_id = ?
                """,
                (int(enabled), int(enabled), platform, user_id),
            )
            account = await AccountService.get_account_by_identity(db, platform, user_id)
            if account:
                await AccountService.update_preferences(
                    db,
                    account.id,
                    notifications_enabled=enabled,
                )
            await db.commit()

    async def mark_delivery_auto_disabled(self, platform: str, user_id: int, disabled: bool) -> None:
        async with self._connect() as db:
            await db.execute(
                """
                UPDATE users
                SET
                    delivery_disabled_auto = ?,
                    homework_notifications_enabled = CASE WHEN ? = 1 THEN 0 ELSE homework_notifications_enabled END
                WHERE platform = ? AND user_id = ?
                """,
                (int(disabled), int(disabled), platform, user_id),
            )
            await db.commit()

    async def count_auto_disabled_users(self, platform: str) -> int:
        async with self._connect() as db:
            cursor = await db.execute(
                """
                SELECT COUNT(*)
                FROM users
                WHERE platform = ? AND delivery_disabled_auto = 1
                """,
                (platform,),
            )
            row = await cursor.fetchone()
        return int(row[0] if row else 0)

    async def auto_disable_undeliverable_telegram_users(self) -> int:
        async with self._connect() as db:
            cursor = await db.execute(
                f"""
                UPDATE users
                SET
                    delivery_disabled_auto = 1,
                    homework_notifications_enabled = 0
                WHERE
                    platform = 'telegram'
                    AND homework_notifications_enabled = 1
                    AND EXISTS (
                        SELECT 1
                        FROM delivery_events AS last_event
                        WHERE
                            last_event.platform = 'telegram'
                            AND last_event.user_id = users.user_id
                            AND last_event.id = (
                                SELECT last_inner.id
                                FROM delivery_events AS last_inner
                                WHERE
                                    last_inner.platform = 'telegram'
                                    AND last_inner.user_id = users.user_id
                                ORDER BY last_inner.id DESC
                                LIMIT 1
                            )
                            AND last_event.status = 'failed'
                            AND last_event.created_at > COALESCE(users.last_seen_at, '')
                            AND {self._telegram_permanent_failure_sql("last_event.error_text")}
                    )
                """
            )
            await db.commit()
        return max(0, int(cursor.rowcount or 0))

    async def get_users_for_notifications(
        self,
        platform: str,
        schedule_id: int | None = None,
        subscription_key: str | None = None,
        target_audience: str = "all",
    ) -> list[UserRecord]:
        primary_users = await self.get_users_for_platform(
            platform,
            schedule_id=schedule_id,
            subscription_key=subscription_key,
            target_audience=target_audience,
        )
        active_primary = [u for u in primary_users if u.homework_notifications_enabled and not u.delivery_disabled_auto]

        # Дополнительные подписки из account_subscriptions
        query = """
            SELECT
                u.platform,
                u.user_id,
                u.username,
                u.full_name,
                s.subscription_type,
                s.subscription_key,
                s.subscription_title,
                s.subscription_url,
                u.audience_subscription_key,
                u.audience_subscription_title,
                u.audience_subscription_url,
                s.group_name,
                s.schedule_id,
                u.is_admin,
                u.is_editor,
                s.notifications_enabled,
                u.delivery_disabled_auto,
                u.created_at,
                u.last_seen_at,
                u.custom_sticker_file_id,
                s.university_subgroup
            FROM account_subscriptions s
            JOIN account_identities ai ON ai.account_id = s.account_id
            JOIN accounts a ON a.id = s.account_id
            JOIN users u ON u.platform = ai.platform AND u.user_id = ai.user_id
            WHERE ai.platform = ?
              AND s.is_primary = 0
              AND s.notifications_enabled = 1
              AND a.notifications_enabled = 1
              AND u.delivery_disabled_auto = 0
        """
        clauses = []
        params: list[Any] = [platform]
        if schedule_id is not None:
            clauses.append("s.schedule_id = ?")
            params.append(schedule_id)
        if subscription_key is not None:
            clauses.append("s.subscription_key = ?")
            params.append(subscription_key)
        if target_audience == "teachers":
            clauses.append("s.subscription_type = 'teacher'")
        elif target_audience == "students":
            clauses.append("(COALESCE(s.subscription_type, 'group') != 'teacher')")
        if clauses:
            query += " AND " + " AND ".join(clauses)

        async with self._connect() as db:
            cursor = await db.execute(query, tuple(params))
            rows = await cursor.fetchall()

        additional_users = [self._row_to_user_record(row) for row in rows]
        seen_user_ids = {u.user_id for u in active_primary}
        deduped = list(active_primary)
        for u in additional_users:
            if u.user_id not in seen_user_ids:
                seen_user_ids.add(u.user_id)
                deduped.append(u)
        return deduped

    async def get_group_user_stats(self) -> list[dict[str, int | str]]:
        async with self._connect() as db:
            cursor = await db.execute(
                """
                SELECT
                    subscription_title,
                    COUNT(*) AS users_count,
                    SUM(CASE WHEN (platform = 'telegram' AND user_id > 0) OR (platform = 'vk' AND user_id < 2000000000) THEN 1 ELSE 0 END) AS personal_count,
                    SUM(CASE WHEN (platform = 'telegram' AND user_id < 0) OR (platform = 'vk' AND user_id >= 2000000000) THEN 1 ELSE 0 END) AS chat_count,
                    SUM(CASE WHEN platform = 'telegram' AND user_id < 0 THEN 1 ELSE 0 END) AS tg_chat_count,
                    SUM(CASE WHEN platform = 'vk' AND user_id >= 2000000000 THEN 1 ELSE 0 END) AS vk_chat_count
                FROM users
                WHERE subscription_type = 'group'
                  AND subscription_title IS NOT NULL
                  AND subscription_title != ''
                GROUP BY subscription_key, subscription_title
                ORDER BY users_count DESC, subscription_title ASC
                """
            )
            rows = await cursor.fetchall()

        return [
            {
                "group_name": str(row[0]),
                "users_count": int(row[1] or 0),
                "personal_count": int(row[2] or 0),
                "chat_count": int(row[3] or 0),
                "tg_chat_count": int(row[4] or 0),
                "vk_chat_count": int(row[5] or 0),
            }
            for row in rows
        ]

    async def get_subscription_rows(self) -> list[dict[str, int | str | None]]:
        """Подписки пользователей на группы и преподавателей — сырьё для статистики по курсам."""
        async with self._connect() as db:
            cursor = await db.execute(
                """
                SELECT platform, user_id, subscription_type, subscription_key, subscription_title, group_name
                FROM users
                WHERE subscription_type IN ('group', 'teacher')
                """
            )
            rows = await cursor.fetchall()
        return [
            {
                "platform": row[0],
                "user_id": row[1],
                "subscription_type": row[2],
                "subscription_key": row[3],
                "subscription_title": row[4],
                "group_name": row[5],
            }
            for row in rows
        ]

    async def get_active_sources(self) -> list[dict]:
        async with self._connect() as db:
            cursor = await db.execute(
                """
                SELECT source_type, source_key, source_title, source_url, schedule_id, group_name, SUM(users_count)
                FROM (
                    SELECT
                        subscription_type AS source_type,
                        subscription_key AS source_key,
                        subscription_title AS source_title,
                        subscription_url AS source_url,
                        schedule_id,
                        group_name,
                        COUNT(*) AS users_count
                    FROM users
                    WHERE subscription_key IS NOT NULL
                    GROUP BY subscription_type, subscription_key, subscription_title, subscription_url, schedule_id, group_name

                    UNION ALL

                    SELECT
                        'audience' AS source_type,
                        audience_subscription_key AS source_key,
                        audience_subscription_title AS source_title,
                        audience_subscription_url AS source_url,
                        NULL AS schedule_id,
                        audience_subscription_title AS group_name,
                        COUNT(*) AS users_count
                    FROM users
                    WHERE audience_subscription_key IS NOT NULL
                    GROUP BY audience_subscription_key, audience_subscription_title, audience_subscription_url

                    UNION ALL

                    SELECT
                        subscription_type AS source_type,
                        subscription_key AS source_key,
                        subscription_title AS source_title,
                        subscription_url AS source_url,
                        schedule_id,
                        group_name,
                        COUNT(*) AS users_count
                    FROM account_subscriptions
                    WHERE is_primary = 0 AND subscription_key IS NOT NULL
                    GROUP BY subscription_type, subscription_key, subscription_title, subscription_url, schedule_id, group_name
                )
                GROUP BY source_type, source_key, source_title, source_url, schedule_id, group_name
                ORDER BY source_title
                """
            )
            rows = await cursor.fetchall()
        return [
            {
                "source_type": row[0],
                "source_key": row[1],
                "source_title": row[2],
                "source_url": row[3],
                "schedule_id": row[4],
                "group_name": row[5],
                "users_count": row[6],
            }
            for row in rows
            if row[1] is not None and row[2]
        ]

    async def save_groups(self, groups: list[dict]) -> None:
        """Полностью заменяет каталог групп сайта.

        Сайт отдаёт список целиком при каждой загрузке, поэтому проще снести
        старый набор и вставить новый, чем разбираться с добавлением,
        переименованием и исчезновением отдельных групп.
        """
        now = datetime.now().isoformat()
        async with self._connect() as db:
            await db.execute("DELETE FROM groups")
            await db.executemany(
                """
                INSERT INTO groups
                    (schedule_id, group_name, department_id, department_code, department_name, url, updated_at)
                VALUES (?, ?, ?, ?, ?, ?, ?)
                """,
                [
                    (
                        group["schedule_id"],
                        group["group_name"],
                        group["department_id"],
                        group["department_code"],
                        group["department_name"],
                        group["url"],
                        now,
                    )
                    for group in groups
                ],
            )
            await db.commit()

    async def get_pending_group_sources(self) -> list[dict]:
        """Группы без назначенного сайтом schedule_id (OCR-only, group-pending:*), для

        которых уже есть хоть один сохранённый снимок расписания. У таких групп нет
        отдельного каталога вроде таблицы groups — единственный сигнал об их
        существовании — то, что для них когда-либо сохраняли snapshot_type='current'."""
        async with self._connect() as db:
            cursor = await db.execute(
                """
                SELECT source_key, group_name
                FROM schedule_snapshots
                WHERE id IN (
                    SELECT MAX(id)
                    FROM schedule_snapshots
                    WHERE snapshot_type = 'current'
                      AND source_type = 'group'
                      AND schedule_id IS NULL
                      AND source_key IS NOT NULL
                    GROUP BY source_key
                )
                """
            )
            rows = await cursor.fetchall()
        return [{"source_key": row[0], "group_name": row[1]} for row in rows if row[1]]

    async def get_all_groups(self) -> list[dict]:
        """Список групп, сохранённый при последней успешной загрузке с сайта."""
        async with self._connect() as db:
            try:
                cursor = await db.execute(
                    "SELECT schedule_id, group_name, department_id, department_code, department_name, url FROM groups"
                )
            except aiosqlite.OperationalError as exc:
                logger.warning("Failed to read groups catalog table (likely missing/mid-migration): %s", exc)
                return []
            rows = await cursor.fetchall()
        return [
            {
                "schedule_id": row[0],
                "group_name": row[1],
                "department_id": row[2],
                "department_code": row[3],
                "department_name": row[4],
                "url": row[5],
            }
            for row in rows
        ]

    async def save_search_targets(self, kind: str, targets: list[dict]) -> None:
        """Полностью заменяет кэш справочника (преподаватели/аудитории) для одного kind.

        Как и с группами, сайт отдаёт список целиком при каждой загрузке — проще
        снести старый набор своего kind и вставить новый, чем разбираться с
        переименованиями и исчезновением отдельных записей.
        """
        now = datetime.now().isoformat()
        async with self._connect() as db:
            await db.execute("DELETE FROM search_targets WHERE kind = ?", (kind,))
            await db.executemany(
                "INSERT INTO search_targets (kind, title, url, updated_at) VALUES (?, ?, ?, ?)",
                [(kind, target["title"], target["url"], now) for target in targets],
            )
            await db.commit()

    async def get_search_targets(self, kind: str) -> list[dict]:
        """Последний сохранённый в БД снимок справочника (преподаватели/аудитории) для kind."""
        async with self._connect() as db:
            try:
                cursor = await db.execute(
                    "SELECT title, url FROM search_targets WHERE kind = ?", (kind,)
                )
            except aiosqlite.OperationalError as exc:
                logger.warning("Failed to read search_targets table (likely missing/mid-migration): %s", exc)
                return []
            rows = await cursor.fetchall()
        return [{"title": row[0], "url": row[1]} for row in rows]

    async def add_pending_groups(self, group_names: list[str]) -> None:
        """Добавляет группы без schedule_id — например, увиденные на фото, а не на сайте.

        В отличие от `save_groups`, ничего не удаляет: существующую запись
        (с ID или без) не трогает, добавляет только новые имена. Как только
        `save_groups` в следующий раз получит полный список с сайта, эти
        временные записи заменятся настоящими — с реальным ID.
        """
        names = [name.strip() for name in group_names if name.strip()]
        if not names:
            return
        now = datetime.now().isoformat()
        async with self._connect() as db:
            await db.executemany(
                """
                INSERT OR IGNORE INTO groups
                    (schedule_id, group_name, department_id, department_code, department_name, url, updated_at)
                VALUES (NULL, ?, 0, '', '', '', ?)
                """,
                [(name, now) for name in names],
            )
            await db.commit()

    async def get_pending_group_subscribers(self) -> list[dict]:
        """Подписки-заглушки на группы, которых ещё не было на сайте на момент OCR-загрузки.

        Как только каталог групп находит на сайте настоящий schedule_id с тем же именем,
        этих подписчиков нужно перевести на него (`promote_pending_group_subscription`) —
        иначе они навсегда останутся без обычной синхронизации с сайтом, а новые студенты
        не смогут найти такую группу поиском вообще (сайт для неё уже приоритетнее ОСR).
        """
        async with self._connect() as db:
            cursor = await db.execute(
                """
                SELECT DISTINCT subscription_key, subscription_title
                FROM users
                WHERE subscription_key LIKE 'group-pending:%' AND subscription_title IS NOT NULL
                """
            )
            rows = await cursor.fetchall()
        return [{"subscription_key": row[0], "subscription_title": row[1]} for row in rows]

    async def promote_pending_group_subscription(self, pending_key: str, group_name: str, schedule_id: int) -> int:
        """Переводит подписчиков OCR-заглушки группы на настоящий источник с сайта.

        Старый snapshot-кэш под group-pending:* не трогаем и не переносим — первая
        обычная синхронизация с сайта сама заведёт для нового source_key свежий baseline
        (см. apply_snapshot: baseline is None -> тихо сохраняет, без рассылки).
        """
        async with self._connect() as db:
            new_key = f"group:{schedule_id}"
            cursor = await db.execute(
                """
                UPDATE users
                SET subscription_key = ?, subscription_title = ?, subscription_url = ?,
                    group_name = ?, schedule_id = ?
                WHERE subscription_key = ?
                """,
                (new_key, group_name, f"rasp:{schedule_id}", group_name, schedule_id, pending_key),
            )
            moved = cursor.rowcount
            if moved:
                await db.execute(
                    "UPDATE OR IGNORE schedule_day_archive SET source_key = ? WHERE source_key = ?",
                    (new_key, pending_key),
                )
                await db.execute(
                    "UPDATE OR IGNORE schedule_day_references SET source_key = ? WHERE source_key = ?",
                    (new_key, pending_key),
                )
                await db.execute(
                    "UPDATE OR IGNORE account_subscriptions SET subscription_key = ?, subscription_title = ?, subscription_url = ?, group_name = ?, schedule_id = ? WHERE subscription_key = ?",
                    (new_key, group_name, f"rasp:{schedule_id}", group_name, schedule_id, pending_key),
                )
            await db.commit()
        return moved

    async def get_pending_teacher_subscribers(self) -> list[dict]:
        """Подписки на преподавателей без ID на сайте (teacher-pending:*).

        Такой ключ получается, когда справочник /prep в момент подписки был недоступен или
        имя написано иначе, чем на сайте: расписание препода тогда собирается из групп.
        """
        async with aiosqlite.connect(self.path) as db:
            cursor = await db.execute(
                """
                SELECT DISTINCT subscription_key, subscription_title
                FROM users
                WHERE subscription_type = 'teacher'
                  AND subscription_key LIKE 'teacher-pending:%'
                  AND subscription_title IS NOT NULL
                """
            )
            rows = await cursor.fetchall()
        return [{"subscription_key": row[0], "subscription_title": row[1]} for row in rows]

    async def promote_pending_teacher_subscription(
        self, pending_key: str, new_key: str, title: str, url: str
    ) -> int:
        """Переводит подписчиков teacher-pending:* на ключ преподавателя с сайта (teacher:<id>).

        Последние снимки current/daily_baseline копируются под новый ключ (если у него своих
        ещё нет), чтобы сравнение изменений не обнулилось. Всё в одной транзакции.
        """
        now = datetime.now().isoformat(timespec="seconds")
        async with aiosqlite.connect(self.path) as db:
            cursor = await db.execute(
                """
                UPDATE users
                SET subscription_key = ?, subscription_title = ?, subscription_url = ?
                WHERE subscription_key = ? AND subscription_type = 'teacher'
                """,
                (new_key, title, url, pending_key),
            )
            moved = cursor.rowcount
            if moved:
                await db.execute(
                    "UPDATE OR IGNORE schedule_day_archive SET source_key = ? WHERE source_key = ?",
                    (new_key, pending_key),
                )
                await db.execute(
                    "UPDATE OR IGNORE schedule_day_references SET source_key = ? WHERE source_key = ?",
                    (new_key, pending_key),
                )
                for snapshot_type in ("current", "daily_baseline"):
                    await db.execute(
                        """
                        INSERT INTO schedule_snapshots (
                            snapshot_type, source_type, source_key, source_title, source_url,
                            group_name, schedule_id, snapshot_hash, content_json, fetched_at, created_at
                        )
                        SELECT snapshot_type, source_type, ?, ?, ?, group_name, schedule_id,
                               snapshot_hash, content_json, fetched_at, ?
                        FROM schedule_snapshots
                        WHERE source_key = ? AND snapshot_type = ?
                          AND NOT EXISTS (
                              SELECT 1 FROM schedule_snapshots WHERE source_key = ? AND snapshot_type = ?
                          )
                        ORDER BY id DESC
                        LIMIT 1
                        """,
                        (new_key, title, url, now, pending_key, snapshot_type, new_key, snapshot_type),
                    )
            await db.commit()
        return moved

    async def save_snapshot(
        self,
        snapshot_type: str,
        snapshot_hash: str,
        snapshot: ScheduleSnapshot,
        schedule_id: int | None,
        group_name: str | None,
        source_type: str | None = None,
        source_key: str | None = None,
        source_title: str | None = None,
        source_url: str | None = None,
        *,
        archive_origin: str | None = None,
        archive_dates: set[str] | None = None,
        archive_projected: bool = False,
    ) -> None:
        content_json = json.dumps(self._snapshot_to_dict(snapshot), ensure_ascii=False)
        now = datetime.now().isoformat(timespec="seconds")
        async with self._connect() as db:
            cursor = await db.execute(
                """
                INSERT INTO schedule_snapshots (
                    snapshot_type, source_type, source_key, source_title, source_url, group_name, schedule_id, snapshot_hash, content_json, fetched_at, created_at
                )
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                """,
                (
                    snapshot_type,
                    source_type,
                    source_key,
                    source_title or group_name or snapshot.group_name,
                    source_url,
                    group_name or source_title or snapshot.group_name,
                    schedule_id,
                    snapshot_hash,
                    content_json,
                    snapshot.fetched_at.isoformat(timespec="seconds"),
                    now,
                ),
            )
            if archive_origin and source_key and source_type:
                await archive_accepted_snapshot(
                    db, snapshot, source_key=source_key, source_type=source_type,
                    origin=archive_origin, timezone=os.getenv("APP_TIMEZONE", "Europe/Moscow"),
                    snapshot_id=cursor.lastrowid, dates=archive_dates, source_url=source_url or "",
                )
            if archive_projected or archive_origin:
                await db.execute(
                    "INSERT INTO schedule_archive_projected_snapshots (snapshot_id) VALUES (?)", (cursor.lastrowid,),
                )
            await db.commit()

    async def get_latest_snapshot(
        self,
        snapshot_type: str,
        schedule_id: int | None = None,
        source_key: str | None = None,
    ) -> dict | None:
        condition, condition_params = self._source_scope_condition(schedule_id, source_key)
        scope_sql = f" AND {condition}" if condition else ""
        async with self._connect() as db:
            cursor = await db.execute(
                f"""
                SELECT source_type, source_key, source_title, source_url, group_name, schedule_id, snapshot_hash, content_json, fetched_at, created_at
                FROM schedule_snapshots
                WHERE snapshot_type = ?{scope_sql}
                ORDER BY id DESC
                LIMIT 1
                """,
                (snapshot_type, *condition_params),
            )
            row = await cursor.fetchone()

        if not row:
            return None
        return {
            "source_type": row[0],
            "source_key": row[1],
            "source_title": row[2],
            "source_url": row[3],
            "group_name": row[4],
            "schedule_id": row[5],
            "snapshot_hash": row[6],
            "content": json.loads(row[7]),
            "fetched_at": row[8],
            "created_at": row[9],
        }

    async def get_latest_group_snapshots(self, snapshot_type: str = "current") -> list[dict]:
        """Последний снимок каждой группы (по source_key), независимо от подписчиков препода.

        Используется, чтобы собрать личное расписание преподавателя из уже
        известных группам данных (с сайта или из ручной/OCR загрузки), не
        обращаясь к отдельной странице препода на сайте — так подписка на
        препода продолжает работать, даже если сайт расписания недоступен.
        """
        async with self._connect() as db:
            cursor = await db.execute(
                """
                SELECT s.source_type, s.source_key, s.source_title, s.source_url, s.group_name, s.schedule_id,
                       s.snapshot_hash, s.content_json, s.fetched_at, s.created_at
                FROM schedule_snapshots AS s
                INNER JOIN (
                    SELECT source_key, MAX(id) AS max_id
                    FROM schedule_snapshots
                    WHERE snapshot_type = ? AND source_type = 'group' AND source_key IS NOT NULL
                    GROUP BY source_key
                ) AS latest ON latest.max_id = s.id
                ORDER BY s.source_key
                """,
                (snapshot_type,),
            )
            rows = await cursor.fetchall()
        return [
            {
                "source_type": row[0],
                "source_key": row[1],
                "source_title": row[2],
                "source_url": row[3],
                "group_name": row[4],
                "schedule_id": row[5],
                "snapshot_hash": row[6],
                "content": json.loads(row[7]),
                "fetched_at": row[8],
                "created_at": row[9],
            }
            for row in rows
        ]

    async def record_change(
        self,
        snapshot_hash: str,
        message: str,
        changed_dates: list[str],
        payload: dict,
        schedule_id: int | None,
        group_name: str | None,
        source_type: str | None = None,
        source_key: str | None = None,
        source_title: str | None = None,
        source_url: str | None = None,
    ) -> bool:
        now = datetime.now().isoformat(timespec="seconds")
        async with self._connect() as db:
            cursor = await db.execute(
                """
                INSERT OR IGNORE INTO change_events (
                    source_type, source_key, source_title, source_url, group_name, schedule_id, snapshot_hash, message, changed_dates_json, payload_json, created_at
                )
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                """,
                (
                    source_type,
                    source_key,
                    source_title or group_name,
                    source_url,
                    group_name,
                    schedule_id,
                    snapshot_hash,
                    message,
                    json.dumps(changed_dates, ensure_ascii=False),
                    json.dumps(payload, ensure_ascii=False),
                    now,
                ),
            )
            await db.commit()
        return cursor.rowcount > 0

    async def get_last_change(
        self,
        schedule_id: int | None = None,
        source_key: str | None = None,
    ) -> dict | None:
        condition, condition_params = self._source_scope_condition(schedule_id, source_key)
        where_sql = f"WHERE {condition}" if condition else ""
        async with self._connect() as db:
            cursor = await db.execute(
                f"""
                SELECT source_type, source_key, source_title, source_url, group_name, schedule_id, message, changed_dates_json, payload_json, created_at
                FROM change_events
                {where_sql}
                ORDER BY id DESC
                LIMIT 1
                """,
                condition_params,
            )
            row = await cursor.fetchone()

        if not row:
            return None
        return {
            "source_type": row[0],
            "source_key": row[1],
            "source_title": row[2],
            "source_url": row[3],
            "group_name": row[4],
            "schedule_id": row[5],
            "message": row[6],
            "changed_dates": json.loads(row[7]),
            "payload": json.loads(row[8]),
            "created_at": row[9],
        }

    async def get_daily_change_groups(self, day_prefix: str) -> list[dict]:
        async with self._connect() as db:
            cursor = await db.execute(
                """
                SELECT source_title, MAX(created_at) AS created_at
                FROM change_events
                WHERE created_at LIKE ?
                GROUP BY source_key, source_title
                ORDER BY source_title
                """,
                (f"{day_prefix}%",),
            )
            rows = await cursor.fetchall()

        return [
            {
                "group_name": row[0],
                "created_at": row[1],
            }
            for row in rows
            if row[0] and row[1]
        ]

    async def record_delivery_event(
        self,
        *,
        campaign_type: str,
        platform: str,
        user_id: int,
        via_broker: bool,
        status: str,
        attempt: int = 1,
        message_id: str | None = None,
        error_text: str | None = None,
    ) -> None:
        now = datetime.now().isoformat(timespec="seconds")
        safe_error_text = (error_text or "").strip() or None
        if safe_error_text and len(safe_error_text) > 500:
            safe_error_text = f"{safe_error_text[:497]}..."
        async with self._connect() as db:
            await db.execute(
                """
                INSERT INTO delivery_events (
                    message_id,
                    campaign_type,
                    platform,
                    user_id,
                    via_broker,
                    status,
                    attempt,
                    error_text,
                    created_at
                )
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
                """,
                (
                    message_id,
                    campaign_type,
                    platform,
                    user_id,
                    int(via_broker),
                    status,
                    max(1, attempt),
                    safe_error_text,
                    now,
                ),
            )
            await db.commit()

    async def get_delivery_stats(self) -> dict[str, int]:
        threshold_24h = (datetime.now() - timedelta(days=1)).isoformat(timespec="seconds")
        async with self._connect() as db:
            permanent_failure_sql = self._telegram_permanent_failure_sql()
            cursor = await db.execute(
                f"""
                SELECT
                    COUNT(*),
                    SUM(CASE WHEN status = 'sent' THEN 1 ELSE 0 END),
                    SUM(CASE WHEN status = 'failed' THEN 1 ELSE 0 END),
                    SUM(CASE WHEN status = 'sent' AND campaign_type = 'notification' THEN 1 ELSE 0 END),
                    SUM(CASE WHEN status = 'sent' AND campaign_type = 'admin_broadcast' THEN 1 ELSE 0 END),
                    SUM(CASE WHEN status = 'sent' AND campaign_type = 'admin_notify' THEN 1 ELSE 0 END),
                    SUM(CASE WHEN status = 'sent' AND via_broker = 1 THEN 1 ELSE 0 END),
                    SUM(CASE WHEN status = 'sent' AND via_broker = 0 THEN 1 ELSE 0 END),
                    SUM(CASE WHEN status = 'sent' AND via_broker = 1 AND attempt > 1 THEN 1 ELSE 0 END),
                    SUM(CASE WHEN status = 'sent' AND platform = 'telegram' THEN 1 ELSE 0 END),
                    SUM(CASE WHEN status = 'sent' AND platform = 'vk' THEN 1 ELSE 0 END),
                    SUM(CASE WHEN status = 'failed' AND platform = 'telegram' THEN 1 ELSE 0 END),
                    SUM(CASE WHEN status = 'failed' AND platform = 'vk' THEN 1 ELSE 0 END),
                    SUM(CASE WHEN status = 'sent' AND created_at >= ? THEN 1 ELSE 0 END),
                    SUM(CASE WHEN status = 'failed' AND created_at >= ? THEN 1 ELSE 0 END),
                    SUM(CASE WHEN status = 'failed' AND via_broker = 1 THEN 1 ELSE 0 END),
                    SUM(CASE WHEN status = 'failed' AND via_broker = 0 THEN 1 ELSE 0 END),
                    SUM(CASE WHEN status = 'failed' AND platform = 'telegram' AND via_broker = 1 THEN 1 ELSE 0 END),
                    SUM(CASE WHEN status = 'failed' AND platform = 'telegram' AND via_broker = 0 THEN 1 ELSE 0 END),
                    SUM(CASE WHEN status = 'failed' AND platform = 'telegram' AND created_at >= ? THEN 1 ELSE 0 END),
                    SUM(CASE WHEN status = 'failed' AND platform = 'telegram' AND {permanent_failure_sql} THEN 1 ELSE 0 END),
                    SUM(CASE WHEN status = 'failed' AND platform = 'telegram' AND created_at >= ? AND {permanent_failure_sql} THEN 1 ELSE 0 END)
                FROM delivery_events
                """,
                (threshold_24h, threshold_24h, threshold_24h, threshold_24h),
            )
            row = await cursor.fetchone()

        if not row:
            return {
                "events_total": 0,
                "sent_total": 0,
                "failed_total": 0,
                "notifications_sent": 0,
                "admin_broadcast_sent": 0,
                "admin_notify_sent": 0,
                "sent_via_rabbitmq": 0,
                "sent_direct": 0,
                "sent_after_retry": 0,
                "tg_sent": 0,
                "vk_sent": 0,
                "tg_failed": 0,
                "vk_failed": 0,
                "sent_last_24h": 0,
                "failed_last_24h": 0,
                "failed_via_rabbitmq": 0,
                "failed_direct": 0,
                "tg_failed_via_rabbitmq": 0,
                "tg_failed_direct": 0,
                "tg_failed_last_24h": 0,
                "tg_failed_permanent": 0,
                "tg_failed_permanent_last_24h": 0,
            }

        return {
            "events_total": int(row[0] or 0),
            "sent_total": int(row[1] or 0),
            "failed_total": int(row[2] or 0),
            "notifications_sent": int(row[3] or 0),
            "admin_broadcast_sent": int(row[4] or 0),
            "admin_notify_sent": int(row[5] or 0),
            "sent_via_rabbitmq": int(row[6] or 0),
            "sent_direct": int(row[7] or 0),
            "sent_after_retry": int(row[8] or 0),
            "tg_sent": int(row[9] or 0),
            "vk_sent": int(row[10] or 0),
            "tg_failed": int(row[11] or 0),
            "vk_failed": int(row[12] or 0),
            "sent_last_24h": int(row[13] or 0),
            "failed_last_24h": int(row[14] or 0),
            "failed_via_rabbitmq": int(row[15] or 0),
            "failed_direct": int(row[16] or 0),
            "tg_failed_via_rabbitmq": int(row[17] or 0),
            "tg_failed_direct": int(row[18] or 0),
            "tg_failed_last_24h": int(row[19] or 0),
            "tg_failed_permanent": int(row[20] or 0),
            "tg_failed_permanent_last_24h": int(row[21] or 0),
        }

    async def get_top_delivery_errors(
        self,
        *,
        platform: str,
        status: str = "failed",
        hours: int = 24,
        limit: int = 5,
    ) -> list[dict[str, int | str]]:
        safe_limit = max(1, min(limit, 20))
        threshold = (datetime.now() - timedelta(hours=max(1, hours))).isoformat(timespec="seconds")
        async with self._connect() as db:
            cursor = await db.execute(
                """
                SELECT
                    COALESCE(NULLIF(error_text, ''), '(без текста)') AS error_text,
                    COUNT(*) AS total_count,
                    SUM(CASE WHEN via_broker = 1 THEN 1 ELSE 0 END) AS via_broker_count,
                    SUM(CASE WHEN via_broker = 0 THEN 1 ELSE 0 END) AS direct_count
                FROM delivery_events
                WHERE platform = ? AND status = ? AND created_at >= ?
                GROUP BY error_text
                ORDER BY total_count DESC, error_text ASC
                LIMIT ?
                """,
                (platform, status, threshold, safe_limit),
            )
            rows = await cursor.fetchall()

        return [
            {
                "error_text": str(row[0]),
                "count": int(row[1] or 0),
                "via_broker": int(row[2] or 0),
                "direct": int(row[3] or 0),
            }
            for row in rows
        ]


    async def has_baseline_for_date(
        self,
        day_prefix: str,
        schedule_id: int | None = None,
        source_key: str | None = None,
    ) -> bool:
        condition, condition_params = self._source_scope_condition(schedule_id, source_key)
        scope_sql = f" AND {condition}" if condition else ""
        async with self._connect() as db:
            cursor = await db.execute(
                f"""
                SELECT 1
                FROM schedule_snapshots
                WHERE snapshot_type = 'daily_baseline'{scope_sql}
                  AND created_at LIKE ?
                LIMIT 1
                """,
                (*condition_params, f"{day_prefix}%"),
            )
            row = await cursor.fetchone()
        return row is not None

    async def upsert_lesson_counter_seed(
        self,
        *,
        schedule_id: int | None,
        subject: str,
        teacher: str,
        subject_norm: str,
        teacher_norm: str,
        passed_count: int,
        total_count: int,
    ) -> None:
        now = datetime.now().isoformat(timespec="seconds")
        async with self._connect() as db:
            await db.execute(
                """
                INSERT INTO lesson_counters (
                    schedule_id, subject, teacher, subject_norm, teacher_norm, passed_count, total_count, created_at, updated_at
                )
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(schedule_id, subject_norm, teacher_norm) DO UPDATE SET
                    subject = excluded.subject,
                    teacher = excluded.teacher,
                    total_count = excluded.total_count,
                    updated_at = excluded.updated_at
                """,
                (
                    schedule_id,
                    subject,
                    teacher,
                    subject_norm,
                    teacher_norm,
                    max(0, passed_count),
                    max(0, total_count),
                    now,
                    now,
                ),
            )
            await db.commit()

    async def list_lesson_counters(self, schedule_id: int | None = None) -> list[dict]:
        async with self._connect() as db:
            if schedule_id is None:
                cursor = await db.execute(
                    """
                    SELECT id, schedule_id, subject, teacher, subject_norm, teacher_norm, passed_count, total_count, updated_at
                    FROM lesson_counters
                    ORDER BY subject COLLATE NOCASE, teacher COLLATE NOCASE
                    """
                )
            else:
                cursor = await db.execute(
                    """
                    SELECT id, schedule_id, subject, teacher, subject_norm, teacher_norm, passed_count, total_count, updated_at
                    FROM lesson_counters
                    WHERE schedule_id = ?
                    ORDER BY subject COLLATE NOCASE, teacher COLLATE NOCASE
                    """,
                    (schedule_id,),
                )
            rows = await cursor.fetchall()
        return [
            {
                "id": row[0],
                "schedule_id": row[1],
                "subject": row[2],
                "teacher": row[3],
                "subject_norm": row[4],
                "teacher_norm": row[5],
                "passed_count": row[6],
                "total_count": row[7],
                "updated_at": row[8],
            }
            for row in rows
        ]

    async def delete_lesson_counters_not_in(self, keys: set[tuple[int | None, str, str]]) -> int:
        existing = await self.list_lesson_counters()
        ids_to_delete = [
            int(counter["id"])
            for counter in existing
            if (counter["schedule_id"], counter["subject_norm"], counter["teacher_norm"]) not in keys
        ]
        if not ids_to_delete:
            return 0
        placeholders = ",".join("?" for _ in ids_to_delete)
        async with self._connect() as db:
            await db.execute(f"DELETE FROM lesson_counters WHERE id IN ({placeholders})", ids_to_delete)
            await db.commit()
        return len(ids_to_delete)

    def _snapshot_to_dict(self, snapshot: ScheduleSnapshot) -> dict:
        return snapshot.to_dict()

    async def record_star_donation(
        self,
        *,
        user_id: int,
        username: str | None,
        full_name: str | None,
        stars: int,
        charge_id: str,
    ) -> int:
        now = datetime.now().isoformat(timespec="seconds")
        async with self._connect() as db:
            cursor = await db.execute(
                """
                INSERT INTO star_donations (user_id, username, full_name, stars, charge_id, created_at)
                VALUES (?, ?, ?, ?, ?, ?)
                """,
                (user_id, username, full_name, stars, charge_id, now),
            )
            await db.commit()
            return cursor.lastrowid

    async def get_star_donation(self, query: int | str) -> dict | None:
        raw_str = str(query).strip()
        async with self._connect() as db:
            if raw_str.isdigit():
                sql = """
                SELECT id, user_id, username, full_name, stars, charge_id, refunded, created_at, refunded_at
                FROM star_donations
                WHERE id = ? OR charge_id = ?
                """
                params = (int(raw_str), raw_str)
            else:
                sql = """
                SELECT id, user_id, username, full_name, stars, charge_id, refunded, created_at, refunded_at
                FROM star_donations
                WHERE charge_id = ?
                """
                params = (raw_str,)

            async with db.execute(sql, params) as cursor:
                row = await cursor.fetchone()
                if not row:
                    return None
                return {
                    "id": row[0],
                    "user_id": row[1],
                    "username": row[2],
                    "full_name": row[3],
                    "stars": row[4],
                    "charge_id": row[5],
                    "refunded": bool(row[6]),
                    "created_at": row[7],
                    "refunded_at": row[8],
                }

    async def refund_star_donation(self, donation_id: int) -> bool:
        now = datetime.now().isoformat(timespec="seconds")
        async with self._connect() as db:
            cursor = await db.execute(
                """
                UPDATE star_donations
                SET refunded = 1, refunded_at = ?
                WHERE id = ? AND refunded = 0
                """,
                (now, donation_id),
            )
            await db.commit()
            return cursor.rowcount > 0

    async def set_user_custom_sticker(self, platform: str, user_id: int, sticker_file_id: str) -> None:
        async with self._connect() as db:
            await db.execute(
                "UPDATE users SET custom_sticker_file_id = ? WHERE platform = ? AND user_id = ?",
                (sticker_file_id, platform, user_id),
            )
            await db.commit()

    async def clear_user_custom_sticker(self, platform: str, user_id: int) -> None:
        async with self._connect() as db:
            await db.execute(
                "UPDATE users SET custom_sticker_file_id = NULL WHERE platform = ? AND user_id = ?",
                (platform, user_id),
            )
            await db.commit()

    async def cleanup_old_records(self, days: int = 90) -> dict:
        cutoff_days = max(1, days)
        cutoff_offset = f"-{cutoff_days} days"
        started_at = datetime.now()
        start_time = monotonic()
        size_before_bytes = self.path.stat().st_size if self.path.exists() else 0
        deleted_counts: dict[str, int] = {}

        async with self._connect() as db:
            # 1. delivery_events
            try:
                cursor = await db.execute(
                    "DELETE FROM delivery_events WHERE datetime(created_at) < datetime('now', ?)",
                    (cutoff_offset,),
                )
                deleted_counts["delivery_events"] = cursor.rowcount if cursor.rowcount is not None else 0
            except Exception as exc:
                logger.warning("Failed to cleanup old delivery_events: %s", exc)
                deleted_counts["delivery_events"] = 0

            # 2. change_events
            try:
                cursor = await db.execute(
                    "DELETE FROM change_events WHERE datetime(created_at) < datetime('now', ?)",
                    (cutoff_offset,),
                )
                deleted_counts["change_events"] = cursor.rowcount if cursor.rowcount is not None else 0
            except Exception as exc:
                logger.warning("Failed to cleanup old change_events: %s", exc)
                deleted_counts["change_events"] = 0

            # До реализации и успешного завершения backfill нельзя удалять
            # единственный источник исторических дней. Остальные журналы
            # продолжают очищаться по обычной политике.
            deleted_counts["schedule_snapshots"] = 0
            logger.warning("Очистка снимков приостановлена до восстановления архива расписания.")

            # 4. system_errors
            try:
                cursor = await db.execute(
                    "DELETE FROM system_errors WHERE datetime(created_at) < datetime('now', ?)",
                    (cutoff_offset,),
                )
                deleted_counts["system_errors"] = cursor.rowcount if cursor.rowcount is not None else 0
            except Exception as exc:
                logger.warning("Failed to cleanup old system_errors: %s", exc)
                deleted_counts["system_errors"] = 0

            await db.commit()
            try:
                await db.execute("VACUUM")
            except Exception as vacuum_exc:
                logger.warning("Database VACUUM failed after cleanup: %s", vacuum_exc)

        size_after_bytes = self.path.stat().st_size if self.path.exists() else 0
        elapsed_seconds = round(monotonic() - start_time, 2)
        total_deleted = sum(deleted_counts.values())

        report_data = {
            "cutoff_days": cutoff_days,
            "started_at": started_at.strftime("%d.%m.%Y %H:%M:%S"),
            "finished_at": datetime.now().strftime("%d.%m.%Y %H:%M:%S"),
            "elapsed_seconds": elapsed_seconds,
            "deleted_counts": deleted_counts,
            "total_deleted": total_deleted,
            "size_before_bytes": size_before_bytes,
            "size_after_bytes": size_after_bytes,
            "freed_bytes": max(0, size_before_bytes - size_after_bytes),
        }
        logger.info("Database cleanup completed: %s", report_data)
        return report_data

    async def is_daily_counter_processed(self, target_date_iso: str, group_name: str) -> bool:
        async with self._connect() as db:
            cursor = await db.execute(
                """
                SELECT 1 FROM daily_lesson_counter_logs
                WHERE target_date_iso = ? AND group_name = ?
                """,
                (target_date_iso, group_name),
            )
            row = await cursor.fetchone()
            return row is not None

    async def mark_daily_counter_processed(self, target_date_iso: str, group_name: str) -> None:
        now_str = datetime.now().isoformat()
        async with self._connect() as db:
            await db.execute(
                """
                INSERT OR IGNORE INTO daily_lesson_counter_logs (target_date_iso, group_name, processed_at)
                VALUES (?, ?, ?)
                """,
                (target_date_iso, group_name, now_str),
            )
            await db.commit()

    async def log_system_error(
        self,
        component: str,
        error_type: str,
        message: str,
        details: str | None = None,
        created_at: str | None = None,
    ) -> None:
        now_str = created_at or datetime.now().isoformat(timespec="seconds")
        safe_msg = (message or "").strip()[:500]
        safe_details = (details or "").strip()[:1000] if details else None
        async with self._connect() as db:
            await db.execute(
                """
                INSERT INTO system_errors (component, error_type, message, details, created_at)
                VALUES (?, ?, ?, ?, ?)
                """,
                (component, error_type, safe_msg, safe_details, now_str),
            )
            await db.commit()

    async def save_ocr_status_snapshot(self, payload: dict) -> None:
        now_str = datetime.now().isoformat(timespec="seconds")
        async with self._connect() as db:
            await db.execute(
                """
                INSERT INTO ocr_status_snapshot (id, payload_json, updated_at)
                VALUES (1, ?, ?)
                ON CONFLICT(id) DO UPDATE SET payload_json = excluded.payload_json, updated_at = excluded.updated_at
                """,
                (json.dumps(payload, ensure_ascii=False), now_str),
            )
            await db.commit()

    async def get_ocr_status_snapshot(self) -> dict | None:
        async with self._connect() as db:
            cursor = await db.execute("SELECT payload_json, updated_at FROM ocr_status_snapshot WHERE id = 1")
            row = await cursor.fetchone()
        if not row:
            return None
        try:
            payload = json.loads(row[0])
        except json.JSONDecodeError:
            return None
        payload["snapshot_updated_at"] = row[1]
        return payload

    async def get_daily_errors(
        self,
        date_prefix: str | None = None,
        limit: int = 100,
    ) -> list[dict[str, Any]]:
        target_date = date_prefix or datetime.now().date().isoformat()
        like_pattern = f"{target_date}%"
        errors: list[dict[str, Any]] = []
        async with self._connect() as db:
            # 1. System errors
            cursor = await db.execute(
                """
                SELECT id, component, error_type, message, details, created_at
                FROM system_errors
                WHERE created_at LIKE ?
                ORDER BY id DESC
                LIMIT ?
                """,
                (like_pattern, limit),
            )
            rows = await cursor.fetchall()
            for row in rows:
                errors.append({
                    "kind": "system",
                    "id": row[0],
                    "component": row[1],
                    "error_type": row[2],
                    "message": row[3],
                    "details": row[4],
                    "created_at": row[5],
                })

            # 2. Delivery errors
            cursor = await db.execute(
                """
                SELECT id, campaign_type, platform, user_id, via_broker, status, attempt, error_text, created_at
                FROM delivery_events
                WHERE status = 'failed' AND created_at LIKE ?
                ORDER BY id DESC
                LIMIT ?
                """,
                (like_pattern, limit),
            )
            rows = await cursor.fetchall()
            for row in rows:
                errors.append({
                    "kind": "delivery",
                    "id": row[0],
                    "campaign_type": row[1],
                    "platform": row[2],
                    "user_id": row[3],
                    "via_broker": bool(row[4]),
                    "status": row[5],
                    "attempt": row[6],
                    "message": row[7] or "Неизвестная ошибка доставки",
                    "details": f"Platform: {row[2]}, user_id: {row[3]}, via_broker: {row[4]}",
                    "created_at": row[8],
                })

        # Sort all errors by created_at DESC
        errors.sort(key=lambda x: x.get("created_at") or "", reverse=True)
        return errors[:limit]

    async def get_daily_errors_summary(self, date_prefix: str | None = None) -> dict[str, Any]:
        target_date = date_prefix or datetime.now().date().isoformat()
        like_pattern = f"{target_date}%"
        async with self._connect() as db:
            cursor = await db.execute(
                """
                SELECT component, COUNT(*) AS cnt
                FROM system_errors
                WHERE created_at LIKE ?
                GROUP BY component
                """,
                (like_pattern,),
            )
            system_counts = {row[0]: row[1] for row in await cursor.fetchall()}

            cursor = await db.execute(
                """
                SELECT platform, COUNT(*) AS cnt
                FROM delivery_events
                WHERE status = 'failed' AND created_at LIKE ?
                GROUP BY platform
                """,
                (like_pattern,),
            )
            delivery_counts = {row[0]: row[1] for row in await cursor.fetchall()}

        total_system = sum(system_counts.values())
        total_delivery = sum(delivery_counts.values())
        return {
            "total_errors": total_system + total_delivery,
            "system_errors_total": total_system,
            "delivery_errors_total": total_delivery,
            "by_component": system_counts,
            "by_delivery_platform": delivery_counts,
            "date": target_date,
        }

    async def get_db_first_created_at(self) -> str | None:
        async with self._connect() as db:
            cursor = await db.execute(
                """
                SELECT MIN(created_at) FROM (
                    SELECT created_at FROM users WHERE created_at IS NOT NULL
                    UNION ALL
                    SELECT created_at FROM schedule_snapshots WHERE created_at IS NOT NULL
                    UNION ALL
                    SELECT created_at FROM change_events WHERE created_at IS NOT NULL
                )
                """
            )
            row = await cursor.fetchone()
            if row and row[0]:
                return str(row[0])

        if self.path.exists():
            try:
                mtime = datetime.fromtimestamp(self.path.stat().st_ctime)
                return mtime.isoformat(timespec="seconds")
            except OSError as exc:
                logger.warning("Failed to stat database file for first-created-at fallback: %s", exc)
        return None


    async def create_feedback_message(
        self,
        platform: str,
        user_id: int,
        user_name: str | None,
        message_type: str,
        message_text: str,
    ) -> int:
        """Сохраняет баг-репорт или сообщение обратной связи и возвращает id записи."""
        now_iso = datetime.now(UTC).isoformat()
        async with self._connect() as db:
            cursor = await db.execute(
                """
                INSERT INTO feedback_messages (
                    created_at, platform, user_id, user_name, message_type, message_text, status
                ) VALUES (?, ?, ?, ?, ?, ?, 'open')
                """,
                (now_iso, platform, user_id, user_name, message_type, message_text),
            )
            await db.commit()
            return cursor.lastrowid or 0

    async def get_feedback_message(self, feedback_id: int) -> dict | None:
        """Возвращает запись обращения по его id."""
        async with self._connect() as db:
            cursor = await db.execute(
                """
                SELECT id, created_at, platform, user_id, user_name, message_type, message_text, status, reply_text, replied_at
                FROM feedback_messages WHERE id = ?
                """,
                (feedback_id,),
            )
            row = await cursor.fetchone()
            if not row:
                return None
            return {
                "id": row[0],
                "created_at": row[1],
                "platform": row[2],
                "user_id": row[3],
                "user_name": row[4],
                "message_type": row[5],
                "message_text": row[6],
                "status": row[7],
                "reply_text": row[8],
                "replied_at": row[9],
            }

    async def answer_feedback_message(self, feedback_id: int, reply_text: str) -> bool:
        """Помечает обращение отвеченным и сохраняет текст ответа."""
        now_iso = datetime.now(UTC).isoformat()
        async with self._connect() as db:
            cursor = await db.execute(
                """
                UPDATE feedback_messages
                SET status = 'answered', reply_text = ?, replied_at = ?
                WHERE id = ?
                """,
                (reply_text, now_iso, feedback_id),
            )
            await db.commit()
            return cursor.rowcount > 0

    async def get_latest_open_feedback(self, platform: str, user_id: int) -> dict | None:
        """Возвращает последнее открытое обращение от указанного пользователя."""
        async with self._connect() as db:
            cursor = await db.execute(
                """
                SELECT id, created_at, platform, user_id, user_name, message_type, message_text, status, reply_text, replied_at
                FROM feedback_messages
                WHERE platform = ? AND user_id = ?
                ORDER BY id DESC LIMIT 1
                """,
                (platform, user_id),
            )
            row = await cursor.fetchone()
            if not row:
                return None
            return {
                "id": row[0],
                "created_at": row[1],
                "platform": row[2],
                "user_id": row[3],
                "user_name": row[4],
                "message_type": row[5],
                "message_text": row[6],
                "status": row[7],
                "reply_text": row[8],
                "replied_at": row[9],
            }
