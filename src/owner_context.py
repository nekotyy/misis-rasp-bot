"""Последние сообщения пользователя для пересылки владельцу.

Контекст нужен только для оперативного ответа, поэтому хранится в памяти:
переживать перезапуск бота ему не обязательно.
"""

from __future__ import annotations

from collections import deque
from datetime import datetime

RECENT_MESSAGES_LIMIT = 5
PREVIEW_LIMIT = 160

_recent: dict[tuple[str, int], deque[str]] = {}


def _preview(text: str | None, attachment: str | None) -> str:
    parts: list[str] = []
    if text:
        parts.append(" ".join(text.split()))
    if attachment:
        parts.append(attachment)
    preview = " ".join(parts) or "без текста"
    if len(preview) > PREVIEW_LIMIT:
        preview = f"{preview[: PREVIEW_LIMIT - 3].rstrip()}..."
    return preview


def record_message(
    platform: str,
    user_id: int,
    text: str | None = None,
    attachment: str | None = None,
    *,
    now: datetime | None = None,
) -> None:
    timestamp = now or datetime.now()
    entry = f"{timestamp:%H:%M} {_preview(text, attachment)}"
    bucket = _recent.setdefault((platform, user_id), deque(maxlen=RECENT_MESSAGES_LIMIT))
    bucket.append(entry)


def recent_messages(platform: str, user_id: int, limit: int = RECENT_MESSAGES_LIMIT) -> list[str]:
    if limit <= 0:
        return []
    bucket = _recent.get((platform, user_id))
    if not bucket:
        return []
    return list(bucket)[-limit:]


def format_context_lines(platform: str, user_id: int) -> list[str]:
    messages = recent_messages(platform, user_id)
    if not messages:
        return ["нет предыдущих сообщений"]
    return [f"{index}. {entry}" for index, entry in enumerate(messages, 1)]


def clear_messages(platform: str, user_id: int) -> None:
    _recent.pop((platform, user_id), None)
