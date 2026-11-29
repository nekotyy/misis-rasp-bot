#!/usr/bin/python3
"""Ограничивает рост резервных копий деплоя и вложений завершённых доставок."""

import argparse
import json
import re
import shutil
import sqlite3
from collections.abc import Iterator
from contextlib import closing
from pathlib import Path
from time import time

BACKUPS = Path("/var/backups/misis-rasp-bot")
RUNTIME = Path("/opt/misis-rasp-bot/runtime")
DEPLOY_LOCK = Path("/var/lib/misis-deploy/deploy.lock")
KEEP_BACKUPS = 3
FILE_GRACE = 48 * 60 * 60
TERMINAL_STATUSES = {"sent", "failed", "expired"}


def old_deploy_backups(root: Path) -> list[Path]:
    files = ("bot.db", "runtime.tar.gz", "deployment.json")
    backups = sorted(
        path for path in root.iterdir()
        if re.fullmatch(r"\d{8}T\d{12}Z-[0-9a-f]{12}", path.name)
        and not path.is_symlink() and path.is_dir()
        and all((path / name).is_file() and not (path / name).is_symlink() and (path / name).stat().st_size
                for name in files)
    )
    return backups[:-KEEP_BACKUPS]


def attachment_names(payload: object) -> Iterator[str]:
    if isinstance(payload, dict):
        if payload.get("__outbox_file__") == "local":
            yield payload["name"]
        else:
            for child in payload.values():
                yield from attachment_names(child)
    elif isinstance(payload, list):
        for child in payload:
            yield from attachment_names(child)


def old_outbox_attachments(runtime: Path, *, now: float) -> list[Path]:
    root = runtime / "outbox_files"
    if root.is_symlink() or not root.is_dir():
        return []
    cutoff = now - FILE_GRACE
    database = (runtime / "bot.db").as_uri() + "?mode=ro"
    protected = set()
    with closing(sqlite3.connect(database, uri=True)) as db:
        for status, updated_at, lease_until, raw in db.execute(
            """SELECT status, updated_at, lease_until, payload_json FROM delivery_outbox
               WHERE instr(payload_json, '__outbox_file__') > 0""",
        ):
            if status not in TERMINAL_STATUSES or updated_at >= cutoff or lease_until > now:
                protected.update(attachment_names(json.loads(raw)))
    return [
        path for path in root.iterdir()
        if path.name not in protected and re.fullmatch(r"[0-9a-f]{32}", path.name)
        and not path.is_symlink() and path.is_file() and path.stat().st_mtime < cutoff
    ]


def main() -> None:
    import fcntl

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--apply", action="store_true")
    args = parser.parse_args()
    with DEPLOY_LOCK.open("a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            print("Пропуск очистки: выполняется деплой.")
            return
        backups = old_deploy_backups(BACKUPS)
        attachments = old_outbox_attachments(RUNTIME, now=time())
        size = sum(path.stat().st_size for path in attachments)
        for path in backups:
            print(f"Резервная копия: {path.name}")
            if args.apply:
                shutil.rmtree(path)
        if args.apply:
            for path in attachments:
                path.unlink(missing_ok=True)
        print(f"Копий: {len(backups)}. Вложений: {len(attachments)}, {size / 2**20:.0f} МиБ. Применено: {args.apply}.")


if __name__ == "__main__":
    main()
