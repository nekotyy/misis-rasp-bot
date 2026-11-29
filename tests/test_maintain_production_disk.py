import json
import os
import sqlite3
import tempfile
import unittest
from contextlib import closing
from pathlib import Path

from scripts.maintain_production_disk import FILE_GRACE, old_deploy_backups, old_outbox_attachments


class ProductionDiskMaintenanceTests(unittest.TestCase):
    def test_keeps_three_complete_backups_and_preserves_other_directories(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            backups = [root / f"202611{day:02d}T000000000000Z-0123456789ab" for day in range(1, 7)]
            for backup in backups[:5]:
                backup.mkdir()
                for file in ("bot.db", "runtime.tar.gz", "deployment.json"):
                    (backup / file).write_text("backup")
            backups[5].mkdir()
            (root / "manual").mkdir()

            self.assertEqual(old_deploy_backups(root), backups[:2])

    def test_only_old_files_without_active_or_recent_references_are_deleted(self):
        with tempfile.TemporaryDirectory() as directory:
            runtime = Path(directory)
            attachments = runtime / "outbox_files"
            attachments.mkdir()
            now = FILE_GRACE + 1000
            files = {label: attachments / (str(index) * 32) for index, label in enumerate(
                ("sent", "failed", "expired", "pending", "leased", "fresh_status", "fresh_file", "orphan"),
            )}
            for label, path in files.items():
                path.touch()
                stamp = now if label == "fresh_file" else 900
                os.utime(path, (stamp, stamp))
            (attachments / "manual.zip").touch()
            with closing(sqlite3.connect(runtime / "bot.db")) as db:
                db.execute("CREATE TABLE delivery_outbox (status TEXT, updated_at REAL, lease_until REAL, payload_json TEXT)")
                for label, status, updated_at, lease in (
                    ("sent", "sent", 900, 0),
                    ("failed", "failed", 900, 0),
                    ("expired", "expired", 900, 0),
                    ("pending", "pending", 900, 0),
                    ("failed", "processing", 900, 0),
                    ("leased", "sent", 900, now + 1),
                    ("fresh_status", "failed", now, 0),
                ):
                    payload = {"media": [{"__outbox_file__": "local", "name": files[label].name}]}
                    db.execute("INSERT INTO delivery_outbox VALUES (?, ?, ?, ?)", (status, updated_at, lease, json.dumps(payload)))
                db.commit()

            self.assertEqual(set(old_outbox_attachments(runtime, now=now)), {files[key] for key in ("sent", "expired", "orphan")})
