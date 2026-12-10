"""Регрессы UX VK-бота: беседы, упоминания бота, навигация по админке, ошибки."""

from __future__ import annotations

import asyncio
import json
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, patch

from src.config import Settings
from src.db import Database
from src.delivery_outbox import DeliveryOutbox
from src.owner_context import clear_messages
from src.subscription_utils import make_group_subscription
from src.vk_bot import USER_ERROR_TEXT, build_vk_bot, strip_vk_bot_mention

ADMIN_ID = 111
USER_ID = 222
CHAT_PEER = 2_000_000_005


def _settings(db_path: Path) -> MagicMock:
    settings = MagicMock(spec=Settings)
    settings.telegram_bot_token = "123456:FAKE-TOKEN"
    settings.vk_bot_token = "vk_fake_token"
    settings.vk_disable_ssl_verify = False
    settings.admin_telegram_ids = []
    settings.limited_admin_telegram_ids = []
    settings.admin_vk_id = ADMIN_ID
    settings.schedule_url = "http://localhost/schedule"
    settings.database_path = db_path
    settings.lesson_counters_enabled = False
    settings.lesson_counters_path = db_path.parent / "lesson_counters.json"
    settings.ocr_timeout_seconds = 180.0
    return settings


class StripMentionTests(unittest.TestCase):
    def test_mention_before_button_label_is_removed(self) -> None:
        self.assertEqual(strip_vk_bot_mention("[club237526231|@misisrasp] Расписание"), "Расписание")
        self.assertEqual(strip_vk_bot_mention("[public1|Бот], /startgroup"), "/startgroup")
        self.assertEqual(strip_vk_bot_mention("@club237526231 Помощь"), "Помощь")

    def test_plain_text_is_unchanged(self) -> None:
        self.assertEqual(strip_vk_bot_mention("  ИСП-25-1 "), "ИСП-25-1")
        self.assertEqual(strip_vk_bot_mention(None), "")


class VkBotUxTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.db_path = Path(self._tmp.name) / "vk_ux.db"
        self.db = Database(self.db_path)
        await self.db.initialize()
        for user_id in (ADMIN_ID, USER_ID):
            await self.db.upsert_user(platform="vk", user_id=user_id, username=None, full_name="Тест")
            await self.db.set_user_subscription("vk", user_id, **make_group_subscription("ИСП-25-1", 600))

        self.group_catalog = MagicMock()
        self.group_catalog.find_group = AsyncMock(return_value=SimpleNamespace(group_name="ИСП-25-1", schedule_id=600))
        self.search_catalog = MagicMock()
        self.search_catalog.find = AsyncMock(return_value=None)
        self.bot = build_vk_bot(
            settings=_settings(self.db_path),
            db=self.db,
            parser=MagicMock(),
            broadcaster=None,
            group_catalog=self.group_catalog,
            search_catalog=self.search_catalog,
            schedule_jobs=None,
        )

        async def fake_request(method: str, params: dict, version: str | None = None):
            if method == "users.get":
                return {"response": []}
            if method == "messages.getConversationMembers":
                return {"response": {"count": 1, "items": [{"member_id": USER_ID, "is_admin": True}]}}
            if method == "messages.send":
                return {"response": 1}
            return {"response": None}

        self.bot.api.request = AsyncMock(side_effect=fake_request)
        clear_messages("vk", USER_ID)
        self.handler = next(
            item.handler for item in self.bot.labeler.message_view.handlers if item.handler.__name__ == "all_messages_handler"
        )

    async def asyncTearDown(self) -> None:
        self._tmp.cleanup()

    async def send(self, text: str, *, user_id: int = USER_ID, peer_id: int | None = None) -> None:
        await self.handler(SimpleNamespace(id=123, peer_id=peer_id or user_id, from_id=user_id, text=text, action=None, attachments=[]))

    def sent(self) -> list[dict]:
        return [call.args[1] for call in self.bot.api.request.await_args_list if call.args[0] == "messages.send"]

    def last_screen(self) -> tuple[str, list[str]]:
        params = self.sent()[-1]
        keyboard = json.loads(params["keyboard"]) if params.get("keyboard") else {"buttons": []}
        return params["message"], [button["action"]["label"] for row in keyboard["buttons"] for button in row]

    async def test_chat_chatter_is_ignored(self) -> None:
        await self.send("привет всем, кто идёт на пары?", peer_id=CHAT_PEER)
        self.assertEqual(self.sent(), [])

    async def test_unhandled_message_and_attachment_are_forwarded_to_main_admin(self) -> None:
        await self.send("Привет")
        await self.handler(SimpleNamespace(
            id=124, peer_id=USER_ID, from_id=USER_ID, text="", action=None, attachments=[object()],
        ))
        forwards = [params for params in self.sent() if params.get("forward_messages")]
        self.assertEqual(len(forwards), 2)
        self.assertTrue(all(params["peer_id"] == ADMIN_ID for params in forwards))

        notifications = [
            params for params in self.sent()
            if params.get("peer_id") == ADMIN_ID and not params.get("forward_messages")
        ]
        self.assertEqual(len(notifications), 2)
        self.assertIn("Последние сообщения", notifications[-1]["message"])
        self.assertIn("Привет", notifications[-1]["message"])
        keyboard = json.loads(notifications[-1]["keyboard"])
        labels = [button["action"]["label"] for row in keyboard["buttons"] for button in row]
        self.assertEqual(labels, ["Ответить", "Посмотреть профиль"])

    async def test_admin_reply_button_sends_message_to_user(self) -> None:
        await self.send("Привет")
        await self.send("Ответить", user_id=ADMIN_ID, peer_id=ADMIN_ID)
        await self.send("Здравствуйте, чем помочь?", user_id=ADMIN_ID, peer_id=ADMIN_ID)
        to_user = [
            params for params in self.sent()
            if params.get("peer_id") == USER_ID and "Ответ от администратора" in params.get("message", "")
        ]
        self.assertEqual(len(to_user), 1)
        self.assertIn("Здравствуйте", to_user[0]["message"])

    async def test_chat_setup_saves_subscription_for_the_chat(self) -> None:
        await self.send("[club1|@bot] /startgroup", peer_id=CHAT_PEER)
        self.assertIn("Быстрая настройка беседы", self.sent()[-1]["message"])

        await self.send("ИСП-25-1", peer_id=CHAT_PEER)

        chat = await self.db.get_user("vk", CHAT_PEER)
        self.assertIsNotNone(chat, "у беседы должна появиться своя запись — иначе подписка не сохраняется")
        self.assertEqual(chat.subscription_title, "ИСП-25-1")
        self.assertIn("Беседа подписана", self.sent()[-1]["message"])
        users = await self.db.get_users_for_notifications("vk", schedule_id=600)
        self.assertIn(CHAT_PEER, [user.user_id for user in users])

    async def test_admin_button_works_from_search_mode(self) -> None:
        await self.send("Найти расписание", user_id=ADMIN_ID)
        await self.send("Админка", user_id=ADMIN_ID)
        text, labels = self.last_screen()
        self.assertIn("Админ-панель", text)
        self.search_catalog.find.assert_not_awaited()

    async def test_search_prompt_has_back_button(self) -> None:
        await self.send("Найти расписание")
        _, labels = self.last_screen()
        self.assertEqual(labels, ["Назад в меню"])

    async def test_back_from_status_returns_to_admin_not_user_menu(self) -> None:
        await self.send("Админка", user_id=ADMIN_ID)
        await self.send("Ошибки за день", user_id=ADMIN_ID)
        _, labels = self.last_screen()
        self.assertIn("Назад в админку", labels)
        await self.send("Назад в админку", user_id=ADMIN_ID)
        text, _ = self.last_screen()
        self.assertIn("Админ-панель", text)

    async def test_admin_can_download_database_using_real_vk_uploader(self) -> None:
        original = self.bot.api.request.side_effect

        async def document_request(method, params, version=None):
            if method == "docs.getMessagesUploadServer":
                return {"response": {"upload_url": "https://upload.example.test/document"}}
            if method == "docs.save":
                return {"response": {"type": "doc", "doc": {"owner_id": ADMIN_ID, "id": 7, "access_key": "key"}}}
            return await original(method, params, version)

        self.bot.api.request.side_effect = document_request
        uploaded_path = self.db_path.parent / "uploaded.db"

        async def upload_file(url, *, method, data):
            self.assertEqual(data["file"].name, "bot.db")
            uploaded_path.write_bytes(data["file"].getvalue())
            return '{"file":"uploaded"}'

        async with self.db._connect() as keeper:
            await (await keeper.execute("SELECT COUNT(*) FROM users")).fetchone()
            await self.db.upsert_user("vk", 333, None, "Последняя запись в WAL")
            self.assertGreater(Path(str(self.db_path) + "-wal").stat().st_size, 0)
            with patch.object(self.bot.api.http_client, "request_text", AsyncMock(side_effect=upload_file)) as upload:
                await self.send("Скачать БД", user_id=ADMIN_ID)
                await self.bot.wait_admin_jobs()

        upload.assert_awaited_once()
        self.assertEqual((await Database(uploaded_path).get_user("vk", 333)).full_name, "Последняя запись в WAL")
        self.assertEqual(self.sent()[-1]["attachment"], f"doc{ADMIN_ID}_7_key")
        self.assertIn("Служебное", self.last_screen()[1])

    async def test_non_admin_cannot_download_database_or_counters(self) -> None:
        with patch("src.vk_bot.ResilientDocMessagesUploader.upload", AsyncMock()) as upload:
            await self.send("Скачать БД")
            await self.send("Скачать пары")
            await self.bot.wait_admin_jobs()
        upload.assert_not_awaited()
        self.assertFalse(any("attachment" in params for params in self.sent()))

    async def test_admin_database_download_through_outbox_contains_latest_data(self) -> None:
        service = DeliveryOutbox(self.db, poll_interval=0.01)
        service.bind_vk(self.bot.api)
        delivered = []

        async def send(row):
            payload = service.files.decode(json.loads(row["payload_json"]))
            if row["method"] == "outbox.sendDocument":
                snapshot = Database(Path(payload["document"].path))
                self.assertEqual((await snapshot.get_user("vk", 333)).full_name, "Последняя запись в WAL")
                labels = [button["action"]["label"] for buttons in json.loads(payload["keyboard"])["buttons"] for button in buttons]
                self.assertIn("Служебное", labels)
            delivered.append(row["method"])
            return {"response": 7}

        service._senders["vk"] = send
        async with self.db._connect() as keeper:
            await (await keeper.execute("SELECT COUNT(*) FROM users")).fetchone()
            await self.db.upsert_user("vk", 333, None, "Последняя запись в WAL")
            await service.start()
            try:
                await self.send("Скачать БД", user_id=ADMIN_ID)
                await self.bot.wait_admin_jobs(timeout=5)
            finally:
                await service.stop()
        self.assertEqual(delivered, ["messages.send", "outbox.sendDocument"])
        self.assertEqual(await service.store.counts(), {"sent": 2})

    async def test_missing_counters_file_restores_admin_keyboard(self) -> None:
        await self.send("Скачать пары", user_id=ADMIN_ID)
        await self.bot.wait_admin_jobs()
        text, labels = self.last_screen()
        self.assertIn("lesson_counters.json не найден", text)
        self.assertIn("Служебное", labels)

    async def test_slow_download_does_not_block_admin_menu_or_start_duplicates(self) -> None:
        started, release = asyncio.Event(), asyncio.Event()

        async def upload_file(*args, **kwargs):
            started.set()
            await release.wait()
            return "doc1_7"

        with patch("src.vk_bot.ResilientDocMessagesUploader.upload", AsyncMock(side_effect=upload_file)) as upload:
            try:
                await asyncio.wait_for(self.send("Скачать БД", user_id=ADMIN_ID), timeout=2)
                await asyncio.wait_for(started.wait(), timeout=2)
                await self.send("Скачать БД", user_id=ADMIN_ID)
                self.assertIn("Выгрузка БД уже идёт", self.last_screen()[0])
                await self.send("Назад в админку", user_id=ADMIN_ID)
                self.assertIn("Админ-панель", self.last_screen()[0])
                self.assertEqual(upload.await_count, 1)
            finally:
                release.set()
                await self.bot.wait_admin_jobs()

    async def test_outbox_menu_reply_is_delivered_while_document_is_uploading(self) -> None:
        service = DeliveryOutbox(self.db, poll_interval=0.01)
        service.bind_vk(self.bot.api)
        started, release = asyncio.Event(), asyncio.Event()
        delivered = []

        async def send(row):
            payload = json.loads(row["payload_json"])
            if row["method"] == "outbox.sendDocument":
                started.set()
                await release.wait()
            delivered.append(payload["message"])
            return {"response": 7}

        service._senders["vk"] = send
        await service.start()
        try:
            await self.send("Скачать БД", user_id=ADMIN_ID)
            await asyncio.wait_for(started.wait(), timeout=5)
            await asyncio.wait_for(self.send("Назад в админку", user_id=ADMIN_ID), timeout=5)
            self.assertIn("Админ-панель\n\nВыбери раздел.", delivered)
            self.assertNotIn("bot.db", delivered)
        finally:
            release.set()
            await self.bot.wait_admin_jobs(timeout=5)
            await service.stop()

    async def _invite(self, member_id: int) -> None:
        await self.handler(
            SimpleNamespace(
                peer_id=CHAT_PEER,
                from_id=USER_ID,
                text="",
                action=SimpleNamespace(type="chat_invite_user", member_id=member_id),
                attachments=[],
            )
        )

    async def test_setup_instructions_only_when_bot_itself_is_invited(self) -> None:
        await self._invite(member_id=555)
        self.assertEqual(self.sent(), [], "приглашение обычного участника не должно слать инструкцию")
        await self._invite(member_id=-237526231)
        self.assertIn("Инструкция по настройке бота в беседе", self.sent()[-1]["message"])

    async def test_mention_prefixed_button_is_recognized(self) -> None:
        await self.send("[club1|@bot] Дополнительно")
        text, _ = self.last_screen()
        self.assertIn("Дополнительно", text)

    async def test_update_failure_notifies_user_with_friendly_text(self) -> None:
        update = {"object": {"message": {"peer_id": USER_ID, "from_id": USER_ID, "text": "x"}}}
        await self.bot.report_update_failure(update, RuntimeError("boom"))
        self.assertEqual(self.sent()[-1]["message"], USER_ERROR_TEXT)

    async def test_profile_refresh_failure_does_not_block_reply(self) -> None:
        original = self.bot.api.request.side_effect

        async def failing_users_get(method, params, version=None):
            if method == "users.get":
                raise RuntimeError("VK users.get down")
            return await original(method, params, version)

        self.bot.api.request.side_effect = failing_users_get
        await self.send("Дополнительно", user_id=333)
        self.assertTrue(self.sent(), "бот должен ответить, даже если профиль не обновился")


    async def test_app_command_sends_button_with_vk_miniapp_url(self) -> None:
        await self.send("/app")
        params = self.sent()[-1]
        self.assertIn("Расписание пар ОПК", params["message"])
        self.assertIn("Интерактивное мини-приложение", params["message"])
        self.assertIn("keyboard", params)
        kb = json.loads(params["keyboard"])
        self.assertTrue(kb.get("inline"))
        btn = kb["buttons"][0][0]
        self.assertEqual(btn["action"]["type"], "open_link")
        self.assertEqual(btn["action"]["link"], "https://vk.ru/app54881149")
        self.assertEqual(btn["action"]["label"], "Открыть расписание")
        self.assertNotIn("miniapp.opk.nekoty.ru", params["message"])

    async def test_interactive_bugreport_and_support_flow_with_gui(self) -> None:
        # 1. Trigger /support
        await self.send("/support")
        msg, buttons = self.last_screen()
        self.assertIn("Служба поддержки", msg)
        self.assertIn("Отмена", buttons)

        # 2. User types issue
        await self.send("Не работает кнопка обновления")
        msg, buttons = self.last_screen()
        self.assertIn("Подтверждение отправки", msg)
        self.assertIn("Не работает кнопка обновления", msg)
        self.assertIn("Отправить обращение", buttons)
        self.assertIn("Отмена", buttons)

        # 3. User confirms
        await self.send("Отправить обращение")
        msg, _ = self.last_screen()
        self.assertIn("Запрос в службу поддержки", msg)
        self.assertIn("отправлен", msg)
        self.assertNotIn("✅", msg)

        # 4. Check DB
        latest = await self.db.get_latest_open_feedback("vk", USER_ID)
        self.assertIsNotNone(latest)
        self.assertEqual(latest["message_type"], "support")
        self.assertEqual(latest["message_text"], "Не работает кнопка обновления")

    async def test_interactive_report_cancel_flow(self) -> None:
        await self.send("Сообщить о баге")
        msg, buttons = self.last_screen()
        self.assertIn("Сообщение об ошибке (баг-репорт)", msg)
        self.assertIn("Отмена", buttons)

        await self.send("Ошибочный текст")
        msg, buttons = self.last_screen()
        self.assertIn("Подтверждение отправки", msg)

        await self.send("Отмена")
        msg, _ = self.last_screen()
        self.assertIn("Отправка обращения отменена", msg)

        latest = await self.db.get_latest_open_feedback("vk", USER_ID)
        self.assertIsNone(latest)

if __name__ == "__main__":
    unittest.main()
