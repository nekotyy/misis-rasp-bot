from __future__ import annotations

import unittest
from datetime import datetime

from src.owner_context import (
    RECENT_MESSAGES_LIMIT,
    clear_messages,
    format_context_lines,
    recent_messages,
    record_message,
)


class OwnerContextTests(unittest.TestCase):
    def tearDown(self) -> None:
        clear_messages("telegram", 1)
        clear_messages("vk", 1)

    def test_keeps_only_last_five_messages(self) -> None:
        for index in range(1, 8):
            record_message("telegram", 1, f"сообщение {index}")
        messages = recent_messages("telegram", 1)
        self.assertEqual(len(messages), RECENT_MESSAGES_LIMIT)
        self.assertIn("сообщение 3", messages[0])
        self.assertIn("сообщение 7", messages[-1])

    def test_platforms_are_isolated(self) -> None:
        record_message("telegram", 1, "из тг")
        record_message("vk", 1, "из вк")
        self.assertEqual(len(recent_messages("telegram", 1)), 1)
        self.assertIn("из вк", recent_messages("vk", 1)[0])

    def test_attachment_and_text_are_joined(self) -> None:
        record_message("vk", 1, "подпись", "фото")
        self.assertIn("подпись фото", recent_messages("vk", 1)[0])

    def test_empty_message_is_described(self) -> None:
        record_message("vk", 1, None, None)
        self.assertIn("без текста", recent_messages("vk", 1)[0])

    def test_timestamp_and_format_lines(self) -> None:
        record_message("telegram", 1, "привет", now=datetime(2026, 12, 10, 9, 5))
        lines = format_context_lines("telegram", 1)
        self.assertEqual(lines, ["1. 09:05 привет"])

    def test_long_text_is_truncated(self) -> None:
        record_message("telegram", 1, "а" * 500)
        message = recent_messages("telegram", 1)[0]
        self.assertLessEqual(len(message), 180)
        self.assertTrue(message.endswith("..."))

    def test_empty_history_has_placeholder(self) -> None:
        clear_messages("telegram", 1)
        self.assertEqual(format_context_lines("telegram", 1), ["нет предыдущих сообщений"])


if __name__ == "__main__":
    unittest.main()
