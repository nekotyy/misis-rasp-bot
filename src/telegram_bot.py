from __future__ import annotations

import asyncio
import contextlib
import logging
import os
import re
import tempfile
import zipfile
from collections import defaultdict
from contextlib import nullcontext
from datetime import datetime, timedelta
from html import escape
from pathlib import Path
from secrets import token_hex
from time import monotonic
from typing import Any

import httpx
from aiogram import Bot, Dispatcher, F
from aiogram.enums import ChatMemberStatus, ParseMode
from aiogram.exceptions import (
    TelegramBadRequest,
    TelegramEntityTooLarge,
    TelegramForbiddenError,
    TelegramNetworkError,
    TelegramRetryAfter,
    TelegramServerError,
)
from aiogram.filters import Command, CommandStart
from aiogram.types import (
    CallbackQuery,
    ChatMemberUpdated,
    ErrorEvent,
    FSInputFile,
    InlineKeyboardButton,
    InlineKeyboardMarkup,
    LabeledPrice,
    Message,
    PreCheckoutQuery,
    WebAppInfo,
)

from src.config import Settings
from src.course_stats import collect_course_stats, format_course_stats_report
from src.db import Database
from src.error_reporting import AdminErrorReporter
from src.group_catalog import GroupCatalog
from src.history_view import history_week, parse_history_date
from src.lesson_counters import (
    LessonCounterService,
    format_counter_sync_report,
    normalize_lesson_text,
    resolve_audience_preview_content,
    resolve_group_preview_content,
    resolve_teacher_snapshot,
    snapshot_to_search_content,
    subject_matches,
    sync_lesson_counters_for_date,
    teacher_matches,
)
from src.message_broker import OutboundMessage
from src.miniapp_calendar import today_in_timezone, week_start
from src.miniapp_stats import collect_miniapp_stats, format_miniapp_stats_report
from src.notifier import CAMPAIGN_ADMIN_BROADCAST, Broadcaster, BroadcastProgress
from src.ocr_import import (
    OCR_STAGE_UPLOAD,
    OcrScheduleImporter,
    build_ocr_importer,
    format_admin_gemini_status,
    format_ocr_preview,
    format_ocr_summary_preview,
    format_progress_bar,
)
from src.ocr_schedule import (
    MAX_OCR_IMAGES,
    SUMMARY_RECOGNITION_PROMPT,
    OcrEngineError,
    compress_image_for_ocr,
)
from src.outbox_context import delivery_context
from src.owner_context import format_context_lines, record_message
from src.parser import MANUAL_REFRESH_PAUSE_SECONDS, ScheduleParser, compute_snapshot_hash
from src.schedule_archive import ScheduleDayArchive
from src.schedule_search import ScheduleSearchCatalog, SearchTarget, search_choice_label
from src.schedule_service import (
    ScheduleFormatter,
    get_day_by_offset_from_content,
    university_current_week,
    university_day_variant,
    university_subscription_url,
    university_week_name,
)
from src.schedule_sources import UNIVERSITY_BELLS_HTML
from src.snapshot_acceptance import save_admin_snapshot
from src.subscription_utils import (
    make_audience_subscription,
    make_group_subscription,
    make_teacher_subscription,
    subscription_caption,
)
from src.system_status import (
    BOT_VERSION,
    STARTED_AT,
    check_database_status,
    check_schedule_site,
    format_daily_errors_report,
    format_uptime,
    get_memory_usage_mb,
)
from src.telegram_runtime import telegram_retry_attempts
from src.university_subgroups import available_subgroups, is_university_group, personal_subgroup
from src.vk_runtime import split_vk_text
from web_configurator.lesson_editor import (
    apply_imported_lessons_config,
    format_import_preview,
    load_lesson_config,
    parse_imported_json_payload,
    save_lesson_config,
    upsert_lesson_subject,
    validate_lesson_config,
)

logger = logging.getLogger(__name__)

def generate_progress_bar(percent: int, length: int = 10) -> str:
    percent = max(0, min(100, percent))
    filled_length = int(round(length * percent / 100))
    bar = "█" * filled_length + "░" * (length - filled_length)
    return f"[{bar}] {percent}%"


def format_broadcast_progress_status(
    text: str,
    progress: BroadcastProgress,
    html: bool = True,
) -> str:
    if progress.queued_count:
        title = "Рассылка принята в доставку" if progress.is_finished else "Рассылка ставится в очередь"
        lines = [
            title, "", f"Получателей обработано: {progress.processed_count} / {progress.total_users}.",
            f"Принято в надёжную очередь: {progress.queued_count}.",
            f"Ошибок постановки в очередь: {progress.failed_count}.", "",
            "Сообщения будут отправлены после восстановления связи. Факт доставки учитывается в мониторинге.", "", text,
        ]
        return "\n".join(escape(line) for line in lines) if html else "\n".join(lines)
    platform_map = {
        "all": "Глобально (везде)",
        "telegram": "Telegram",
        "vk": "ВКонтакте",
    }
    audience_map = {
        "all": "Всем",
        "students": "Студентам",
        "teachers": "Преподавателям",
    }
    platform_str = platform_map.get(progress.target_platform, "Глобально (везде)")
    audience_str = audience_map.get(progress.target_audience, "Всем")

    total = progress.total_users
    processed = progress.processed_count
    percent = int(round(processed / total * 100)) if total > 0 else 100
    bar_str = generate_progress_bar(percent)

    if html:
        escaped_text = escape(text)
        if not progress.is_finished:
            return "\n".join([
                "<b>Рассылка выполняется...</b>",
                "",
                "<b>Служебная информация:</b>",
                f"• <b>Платформа:</b> {platform_str}",
                f"• <b>Кому:</b> {audience_str}",
                f"• <b>Время начала:</b> {progress.started_at}",
                "",
                "<b>Текст рассылки:</b>",
                escaped_text,
                "",
                "<b>Прогресс рассылки:</b>",
                "• <b>Состояние:</b> В процессе...",
                f"• <b>Отправлено:</b> {processed} / {total} ({percent}%)",
                f"• <b>Прогресс:</b> <code>{bar_str}</code>",
            ])
        else:
            success_pct = int(round(progress.success_count / total * 100)) if total > 0 else 100
            return "\n".join([
                "<b>Рассылка завершена</b>",
                "",
                "<b>Служебная информация:</b>",
                f"• <b>Платформа:</b> {platform_str}",
                f"• <b>Кому:</b> {audience_str}",
                f"• <b>Время начала:</b> {progress.started_at}",
                f"• <b>Время окончания:</b> {progress.finished_at or '-'}",
                "",
                "<b>Текст рассылки:</b>",
                escaped_text,
                "",
                "<b>Итоги рассылки:</b>",
                f"• <b>Всего получателей:</b> {total}",
                f"• <b>Успешно доставлено:</b> {progress.success_count}",
                f"• <b>Ошибки доставки:</b> {progress.failed_count}",
                f"• <b>Процент успеха:</b> {success_pct}%",
                f"• <b>Прогресс:</b> <code>{generate_progress_bar(100)}</code>",
            ])
    else:
        if not progress.is_finished:
            return "\n".join([
                "Рассылка выполняется...",
                "",
                "Служебная информация:",
                f"• Платформа: {platform_str}",
                f"• Кому: {audience_str}",
                f"• Время начала: {progress.started_at}",
                "",
                "Текст рассылки:",
                text,
                "",
                "Прогресс рассылки:",
                "• Состояние: В процессе...",
                f"• Отправлено: {processed} / {total} ({percent}%)",
                f"• Прогресс: {bar_str}",
            ])
        else:
            success_pct = int(round(progress.success_count / total * 100)) if total > 0 else 100
            return "\n".join([
                "Рассылка завершена",
                "",
                "Служебная информация:",
                f"• Платформа: {platform_str}",
                f"• Кому: {audience_str}",
                f"• Время начала: {progress.started_at}",
                f"• Время окончания: {progress.finished_at or '-'}",
                "",
                "Текст рассылки:",
                text,
                "",
                "Итоги рассылки:",
                f"• Всего получателей: {total}",
                f"• Успешно доставлено: {progress.success_count}",
                f"• Ошибки доставки: {progress.failed_count}",
                f"• Процент успеха: {success_pct}%",
                f"• Прогресс: {generate_progress_bar(100)}",
            ])


async def format_personalization_settings_text(user_id: int, db: Database) -> str:
    user = await db.get_user("telegram", user_id)
    has_sticker = bool(user and user.custom_sticker_file_id)
    sticker_status = "<b>Прикреплен</b>" if has_sticker else "<i>Не установлен</i>"

    return "\n".join([
        "<b>Персонализация уведомлений</b>",
        "",
        f"• Ваш стикер: {sticker_status}",
        "",
        "Вы можете установить свой стикер. Он будет отправляться перед уведомлениями об изменениях и при вызове меню расписания.",
    ])


async def build_personalization_keyboard(user_id: int, db: Database) -> InlineKeyboardMarkup:
    user = await db.get_user("telegram", user_id)
    has_sticker = bool(user and user.custom_sticker_file_id)

    rows = [
        [InlineKeyboardButton(text="Установить стикер", callback_data="settings:pers_set_sticker")],
    ]
    if has_sticker:
        rows.append([InlineKeyboardButton(text="Предпросмотр стикера", callback_data="settings:pers_preview_sticker")])
        rows.append([InlineKeyboardButton(text="Сбросить стикер", callback_data="settings:pers_clear_sticker")])
    rows.append([InlineKeyboardButton(text="Назад", callback_data="menu:settings")])
    return InlineKeyboardMarkup(inline_keyboard=rows)


SUPPORT_CONTACT = "tg: t.me/nekoty или vk: vk.ru/nekotyopk"
USER_ERROR_HTML = (
    "<b>Что-то пошло не так при обработке запроса.</b>\n\n"
    "Администратор уже получил отчёт об ошибке. Попробуй ещё раз через минуту.\n"
    f"Если повторится — напиши: {SUPPORT_CONTACT}"
)
STAR_ICON = ""
GROUP_CHAT_TYPES = {"group", "supergroup"}
TELEGRAM_MESSAGE_LIMIT = 4096
# Через сколько секунд бот сам подтверждает нажатие кнопки, если обработчик ещё работает.
CALLBACK_AUTO_ANSWER_SECONDS = 1.0
MAX_OCR_IMAGE_BYTES = 20 * 1024 * 1024
# Сколько ждать после первого фото альбома, прежде чем начать распознавание:
# Telegram присылает части альбома отдельными сообщениями, обычно в течение
# полусекунды одно за другим.
ADMIN_OCR_ALBUM_WAIT_SECONDS = 1.5
SEARCH_NOT_FOUND_TEXT = (
    "Ничего не найдено.\n\n"
    "Что я пробовал найти:\n"
    "- группу, например: ИСП-25-1;\n"
    "- преподавателя по фамилии;\n"
    "- кабинет, например: 101.\n\n"
    "Проверь раскладку, дефисы и пробелы.\n"
    "Если группа введена точно, но не находится, значит проблема, скорее всего, в каталоге групп на стороне сайта."
)
SCHEDULE_KEYBOARD = InlineKeyboardMarkup(
    inline_keyboard=[
        [InlineKeyboardButton(text="Расписание на сегодня", callback_data="schedule:today")],
        [InlineKeyboardButton(text="Расписание на завтра", callback_data="schedule:tomorrow")],
        [InlineKeyboardButton(text="Расписание на 2 дня", callback_data="schedule:day_after")],
        [InlineKeyboardButton(text="Расписание звонков", callback_data="schedule:bells")],
        [InlineKeyboardButton(text="Найти расписание", callback_data="schedule:find")],
        [InlineKeyboardButton(text="История расписания", callback_data="schedule:history")],
        [InlineKeyboardButton(text="Назад", callback_data="menu:start")],
    ]
)


def university_schedule_keyboard(date_iso: str) -> InlineKeyboardMarkup:
    rows = [
        [InlineKeyboardButton(text=label, callback_data=f"schedule:week:{date_iso}:{variant}")
         for label, variant in (("Числитель", 1), ("Знаменатель", 2))],
        [InlineKeyboardButton(text="Актуальное", callback_data=f"schedule:week:{date_iso}:0")],
    ]
    return InlineKeyboardMarkup(inline_keyboard=rows + SCHEDULE_KEYBOARD.inline_keyboard)

WEEKDAY_BELLS_TEXT = "\n".join(
    [
        "Звонки ОПК СТИ НИТУ МИСИС",
        "",
        "Будни:",
        "",
        "Понедельник(Классный час) 8:30 - 9:20",
        "",
        "1 пара 9:00 - 10:30",
        "",
        "2 пара 10:40 - 12:10",
        "",
        "перерыв 12:10 - 12:40",
        "",
        "3 пара 12:40 - 14:10",
        "",
        "перерыв 14:10 - 14:30",
        "",
        "4 пара 14:30 - 16:00",
        "",
        "5 пара 16:10 - 17:40",
        "",
        "6 пара 17:50 - 19:20",
    ]
)

SATURDAY_BELLS_TEXT = "\n".join(
    [
        "Звонки ОПК СТИ НИТУ МИСИС",
        "",
        "Суббота:",
        "",
        "1 пара 9:00 - 10:30",
        "",
        "2 пара 10:40 - 12:10",
        "",
        "3 пара 12:20 - 13:50",
        "",
        "4 пара 14:00 - 15:30",
        "",
        "5 пара 15:40 - 17:10",
    ]
)

START_KEYBOARD = InlineKeyboardMarkup(
    inline_keyboard=[
        [InlineKeyboardButton(text="Узнать расписание", callback_data="start:rasp")],
        [InlineKeyboardButton(text="Дополнительно", callback_data="menu:settings")],
    ]
)

ADMIN_BACK_KEYBOARD = InlineKeyboardMarkup(
    inline_keyboard=[
        [InlineKeyboardButton(text="« Назад в меню", callback_data="admin:back")],
    ]
)

ADMIN_STATUS_KEYBOARD = InlineKeyboardMarkup(
    inline_keyboard=[
        [InlineKeyboardButton(text="Ошибки за день", callback_data="admin:daily_errors")],
        [
            InlineKeyboardButton(text="Обновить", callback_data="admin:status"),
            InlineKeyboardButton(text="« Назад в меню", callback_data="admin:back"),
        ],
    ]
)

ADMIN_DAILY_ERRORS_KEYBOARD = InlineKeyboardMarkup(
    inline_keyboard=[
        [
            InlineKeyboardButton(text="« Назад к статусу", callback_data="admin:status"),
            InlineKeyboardButton(text="« Назад в меню", callback_data="admin:back"),
        ],
    ]
)

ADMIN_GEMINI_KEYBOARD = InlineKeyboardMarkup(
    inline_keyboard=[
        [
            InlineKeyboardButton(text="Обновить", callback_data="admin:gemini_status"),
            InlineKeyboardButton(text="« Назад в меню", callback_data="admin:back"),
        ],
    ]
)

def _admin_button(text: str, action: str) -> InlineKeyboardButton:
    return InlineKeyboardButton(text=text, callback_data=f"admin:{action}")


_ADMIN_BACK_TO_MENU_ROW = [_admin_button("« Назад в меню", "back")]

ADMIN_KEYBOARD = InlineKeyboardMarkup(
    inline_keyboard=[
        [_admin_button("Мониторинг", "sec:monitor"), _admin_button("Расписание и OCR", "sec:schedule")],
        [_admin_button("Счётчики пар", "sec:counters"), _admin_button("Пользователи и рассылки", "sec:people")],
        [_admin_button("Служебное", "sec:service")],
        [_admin_button("Закрыть админку", "close")],
    ]
)

ADMIN_SECTION_KEYBOARDS: dict[str, InlineKeyboardMarkup] = {
    "monitor": InlineKeyboardMarkup(
        inline_keyboard=[
            [_admin_button("Статус", "status"), _admin_button("Ошибки за день", "daily_errors")],
            [_admin_button("Последнее изменение", "last_change"), _admin_button("Информация по группам", "group_info")],
            [_admin_button("Статистика по курсам", "course_stats"), _admin_button("Статистика Mini App", "miniapp_stats")],
            _ADMIN_BACK_TO_MENU_ROW,
        ]
    ),
    "schedule": InlineKeyboardMarkup(
        inline_keyboard=[
            [_admin_button("Перепарсить", "refresh"), _admin_button("Сохранить эталон", "baseline")],
            [_admin_button("Расписание с фото (OCR)", "ocr_import")],
            [_admin_button("Сводное расписание (все группы)", "ocr_summary_import")],
            [_admin_button("Импорт OCR JSON", "ocr_json_import")],
            [_admin_button("Управление Gemini", "gemini_status")],
            _ADMIN_BACK_TO_MENU_ROW,
        ]
    ),
    "counters": InlineKeyboardMarkup(
        inline_keyboard=[
            [_admin_button("Ручной подсчёт", "counter_sync")],
            [_admin_button("Добавить пару", "lesson_add"), _admin_button("Изменить пару", "lesson_edit")],
            [_admin_button("Удалить пару", "lesson_delete_one"), _admin_button("Удалить пары", "lesson_delete")],
            [_admin_button("Импорт пар из JSON", "import_lessons"), _admin_button("Скачать пары", "download_counters")],
            _ADMIN_BACK_TO_MENU_ROW,
        ]
    ),
    "people": InlineKeyboardMarkup(
        inline_keyboard=[
            [_admin_button("Пользователи", "users"), _admin_button("Разослать", "broadcast")],
            [_admin_button("Тестовая рассылка", "test")],
            _ADMIN_BACK_TO_MENU_ROW,
        ]
    ),
    "service": InlineKeyboardMarkup(
        inline_keyboard=[
            [_admin_button("Скачать БД", "download_db")],
            [_admin_button("Очистить БД", "cleandb")],
            _ADMIN_BACK_TO_MENU_ROW,
        ]
    ),
}

ADMIN_SECTION_TEXTS: dict[str, str] = {
    "monitor": "<b>Мониторинг</b>\nСтатус бота, ошибки, последние изменения, группы и статистика по курсам.",
    "schedule": "<b>Расписание и OCR</b>\nПерепарсинг с сайта, эталоны и загрузка расписания по фото или JSON.",
    "counters": "<b>Счётчики пар</b>\nРучной подсчёт и правка счётчиков по группам.",
    "people": "<b>Пользователи и рассылки</b>\nПоиск пользователей и рассылки сообщений.",
    "service": "<b>Служебное</b>\nВыгрузка и очистка базы данных.",
}

# Разделы, недоступные ограниченному админу (в них есть изменяющие данные действия).
ADMIN_FULL_ONLY_SECTIONS = frozenset({"schedule", "counters", "people", "service"})

ADMIN_COUNTER_SYNC_KEYBOARD = InlineKeyboardMarkup(
    inline_keyboard=[
        [_admin_button("Сегодня", "counter_sync:today"), _admin_button("Вчера", "counter_sync:yesterday")],
        [_admin_button("« Назад к счётчикам", "sec:counters")],
    ]
)

ADMIN_COUNTER_SYNC_TEXT = (
    "<b>Ручной подсчёт пар</b>\n\n"
    "Считает пары выбранного дня по расписанию для всех групп — так же, как автоподсчёт в 23:20. "
    "Уже учтённые группы пропускаются, ничего не задвоится.\n\n"
    "Лучше запускать после последней пары дня: учтённая группа больше не пересчитывается, "
    "даже если расписание потом изменится."
)

ADMIN_KEYBOARD_LIMITED = InlineKeyboardMarkup(
    inline_keyboard=[
        [_admin_button("Мониторинг", "sec:monitor")],
        [_admin_button("Перепарсить", "refresh"), _admin_button("Пользователи", "users")],
        [_admin_button("Скачать пары", "download_counters"), _admin_button("Закрыть админку", "close")],
    ]
)


def format_help_main_text() -> str:
    return "\n".join([
        "<b>Справочное руководство (Wiki)</b>",
        "",
        "Выберите раздел документации для получения подробной информации:",
    ])


def build_help_main_keyboard() -> InlineKeyboardMarkup:
    return InlineKeyboardMarkup(inline_keyboard=[
        [InlineKeyboardButton(text="1. Настройка групп и бесед", callback_data="help:group_setup")],
        [InlineKeyboardButton(text="2. Поиск и подписки", callback_data="help:search_setup")],
        [InlineKeyboardButton(text="3. Уведомления и расписание", callback_data="help:notifications_setup")],
        [InlineKeyboardButton(text="4. Персонализация", callback_data="help:personalization_setup")],
        [InlineKeyboardButton(text="5. Список команд", callback_data="help:commands_list")],
        [InlineKeyboardButton(text="Назад в настройки", callback_data="menu:settings")],
    ])


def format_help_group_setup_text() -> str:
    return "\n".join([
        "<b>Справочник: Настройка групп и бесед</b>",
        "",
        "<b>1. Telegram (Групповые чаты):</b>",
        "• Добавьте бота в ваш групповой чат Telegram.",
        "• Назначьте бота администратором чата (с правом отправки сообщений).",
        "• В чате отправьте команду <code>/startgroup</code> (или <code>/group</code>).",
        "• Укажите название вашей учебной группы (например: <code>ИСП-25-1</code>).",
        "<i>Примечание: настраивать группу могут администраторы чата или пользователь, добавивший бота.</i>",
        "",
        "<b>2. ВКонтакте (Беседы):</b>",
        "• Зайдите в сообщество бота ВКонтакте и нажмите кнопку <b>«Добавить в беседу»</b> (под обложкой или в меню действия) либо перейдите по ссылке <code>vk.ru/app6441755_-237526231</code>.",
        "• Выберите нужную беседу и подтвердите добавление.",
        "• В настройках беседы разрешите боту доступ к переписке (или назначьте администратором).",
        "• Отправьте в беседу команду <code>/startgroup</code> или фразы <code>Настройка группы</code> / <code>Группа</code>.",
        "• Укажите название вашей учебной группы (например: <code>ИСП-25-1</code>).",
        "",
        "<b>3. Изменение и сброс группы в чате:</b>",
        "• Чтобы привязать другую группу, администратор чата может повторно отправить <code>/startgroup</code> и указать новое название.",
        "• После настройки бот автоматически присылает ежедневно расписание и изменения пар.",
    ])


def format_help_personal_setup_text() -> str:
    return "\n".join([
        "<b>Справочник: Поиск расписания и подписки</b>",
        "",
        "<b>1. Поиск учебной группы:</b>",
        "• Введите название группы в формате сайта колледжа (например: <code>ИСП-25-1</code>). Регистр букв не имеет значения.",
        "",
        "<b>2. Поиск преподавателя:</b>",
        "• Введите фамилию преподавателя (например: <code>Иванов</code>). Бот найдет личное расписание преподавателя.",
        "",
        "<b>3. Поиск аудитории / кабинета:</b>",
        "• Введите номер кабинета (например: <code>101</code>). Бот покажет расписание занятий в этом кабинете.",
        "",
        "<b>4. Подписка преподавателя на кабинет:</b>",
        "• Преподаватели могут привязать основной кабинет в меню <b>Дополнительно</b>, чтобы отслеживать замену аудиторий отдельно.",
    ])


def format_help_notifications_text() -> str:
    return "\n".join([
        "<b>Справочник: Уведомления и расписание</b>",
        "",
        "<b>1. Автоматические уведомления об изменениях:</b>",
        "• Бот автоматически отслеживает изменения на сайте колледжа. При публикации замен подписчики получают мгновенное сообщение.",
        "",
        "<b>2. Управление рассылкой:</b>",
        "• В меню <b>Дополнительно</b> вы можете в любой момент временно отключить или снова включить рассылку уведомлений.",
        "",
        "<b>3. Статистика пройденных пар:</b>",
        "• В меню <b>Дополнительно -> Пройденные пары</b> доступна подробная статистика проведённых и оставшихся занятий.",
    ])


def format_help_personalization_text() -> str:
    return "\n".join([
        "<b>Справочник: Персонализация сообщений</b>",
        "",
        "<b>1. Кастомный стикер:</b>",
        "• В меню <b>Дополнительно -> Персонализация</b> вы можете прикрепить собственный стикер.",
        "• Установленный стикер будет присылаться перед уведомлениями об изменениях и сообщениями расписания.",
        "",
        "<b>2. Сброс стикера:</b>",
        "• Отвязать стикер можно в том же меню персонализации в любой момент.",
    ])


def format_help_commands_text() -> str:
    return "\n".join([
        "<b>Справочник: Полный список команд</b>",
        "",
        "<b>Основные команды:</b>",
        "• <code>/start</code> — запуск бота и вывод главного меню",
        "• <code>/rasp</code> — посмотреть расписание",
        "• <code>/settings</code> — открыть меню Дополнительно",
        "• <code>/startgroup</code> — мастер настройки бота в групповом чате или беседе",
        "• <code>/group</code> — быстрый вызов настройки группы",
    ])


def is_group_setup_command(text: str | None) -> bool:
    if not text:
        return False
    raw = " ".join(text.strip().casefold().split())
    if not raw:
        return False
    exact_matches = {
        "/startgroup",
        "/group",
        "startgroup",
        "group",
        "настройка группы",
        "настройки группы",
        "настроить группу",
        "группа",
    }
    if raw in exact_matches:
        return True
    prefixes = (
        "/startgroup",
        "/group",
        "startgroup ",
        "group ",
        "настройка группы",
        "настройки группы",
        "настроить группу",
        "группа ",
        "группа:",
        "группа -",
        "группа-",
    )
    return any(raw.startswith(prefix) for prefix in prefixes)


async def resolve_subscription_input(
    raw_text: str,
    target_group_catalog: GroupCatalog | None = None,
    target_search_catalog: ScheduleSearchCatalog | None = None,
) -> tuple[dict | None, str | None]:
    g_cat = target_group_catalog
    s_cat = target_search_catalog
    group = None
    if g_cat is not None:
        try:
            group = await g_cat.find_group(raw_text)
        except Exception as exc:
            logger.warning("Error finding group in GroupCatalog: %s", exc)
            return None, "Не получилось проверить группу — временная ошибка связи с сайтом расписания. Попробуйте еще раз через несколько минут."

    if group is not None:
        return make_group_subscription(group.group_name, group.schedule_id), None

    if g_cat is not None and getattr(g_cat, "last_error", None) is not None and not getattr(g_cat, "_groups_by_name", {}):
        return None, "Такая группа не найдена. Сайт расписания сейчас недоступен, а среди ранее сохранённых групп её тоже нет — если группа новая, попробуйте еще раз, когда сайт заработает."

    if s_cat is not None:
        try:
            target = await s_cat.find(raw_text)
            if target is not None and target.kind == "teacher":
                return make_teacher_subscription(target), None
        except Exception as exc:
            logger.warning("Error in search_catalog.find: %s", exc)
            return None, "Сайт расписания колледжа сейчас временно недоступен. Попробуйте еще раз через несколько минут."

    return None, SEARCH_NOT_FOUND_TEXT

ADMIN_FILE_MAX_BYTES = 49 * 1024 * 1024

ADMIN_BROADCAST_INPUT_KEYBOARD = InlineKeyboardMarkup(
    inline_keyboard=[
        [InlineKeyboardButton(text="Отменить", callback_data="admin:broadcast_cancel")],
    ]
)

def build_admin_broadcast_preview_keyboard(
    target_platform: str = "all",
    target_audience: str = "all",
) -> InlineKeyboardMarkup:
    plat_all = "[x] Везде" if target_platform == "all" else "Везде"
    plat_tg = "[x] В ТГ" if target_platform == "telegram" else "В ТГ"
    plat_vk = "[x] В ВК" if target_platform == "vk" else "В ВК"

    aud_all = "[x] Всем" if target_audience == "all" else "Всем"
    aud_students = "[x] Студентам" if target_audience == "students" else "Студентам"
    aud_teachers = "[x] Преподавателям" if target_audience == "teachers" else "Преподавателям"

    return InlineKeyboardMarkup(
        inline_keyboard=[
            [
                InlineKeyboardButton(text=plat_all, callback_data="admin:broadcast_plat:all"),
                InlineKeyboardButton(text=plat_tg, callback_data="admin:broadcast_plat:telegram"),
                InlineKeyboardButton(text=plat_vk, callback_data="admin:broadcast_plat:vk"),
            ],
            [
                InlineKeyboardButton(text=aud_all, callback_data="admin:broadcast_aud:all"),
                InlineKeyboardButton(text=aud_students, callback_data="admin:broadcast_aud:students"),
                InlineKeyboardButton(text=aud_teachers, callback_data="admin:broadcast_aud:teachers"),
            ],
            [InlineKeyboardButton(text="Подтвердить", callback_data="admin:broadcast_confirm")],
            [InlineKeyboardButton(text="Отменить", callback_data="admin:broadcast_cancel")],
        ]
    )


ADMIN_BROADCAST_PREVIEW_KEYBOARD = build_admin_broadcast_preview_keyboard("all", "all")

ADMIN_IMPORT_LESSONS_INPUT_KEYBOARD = InlineKeyboardMarkup(
    inline_keyboard=[
        [InlineKeyboardButton(text="Отменить", callback_data="admin:import_lessons_cancel")],
    ]
)

ADMIN_IMPORT_LESSONS_PREVIEW_KEYBOARD = InlineKeyboardMarkup(
    inline_keyboard=[
        [InlineKeyboardButton(text="Подтвердить импорт", callback_data="admin:import_lessons_confirm")],
        [InlineKeyboardButton(text="Отменить", callback_data="admin:import_lessons_cancel")],
    ]
)

ADMIN_OCR_INPUT_KEYBOARD = InlineKeyboardMarkup(
    inline_keyboard=[
        [InlineKeyboardButton(text="Отменить", callback_data="admin:ocr_cancel")],
    ]
)

ADMIN_OCR_PREVIEW_KEYBOARD = InlineKeyboardMarkup(
    inline_keyboard=[
        [InlineKeyboardButton(text="Подтвердить и разослать", callback_data="admin:ocr_confirm")],
        [InlineKeyboardButton(text="Сохранить без рассылки", callback_data="admin:ocr_confirm_silent")],
        [InlineKeyboardButton(text="Отменить", callback_data="admin:ocr_cancel")],
    ]
)

ADMIN_OCR_SUMMARY_INPUT_KEYBOARD = InlineKeyboardMarkup(
    inline_keyboard=[
        [InlineKeyboardButton(text="Отменить", callback_data="admin:ocr_summary_cancel")],
    ]
)

ADMIN_OCR_SUMMARY_PREVIEW_KEYBOARD = InlineKeyboardMarkup(
    inline_keyboard=[
        [InlineKeyboardButton(text="Подтвердить и разослать", callback_data="admin:ocr_summary_confirm")],
        [InlineKeyboardButton(text="Сохранить без рассылки", callback_data="admin:ocr_summary_confirm_silent")],
        [InlineKeyboardButton(text="Добавить ещё фото", callback_data="admin:ocr_summary_add_more")],
        [InlineKeyboardButton(text="Отменить", callback_data="admin:ocr_summary_cancel")],
    ]
)

ADMIN_OCR_JSON_INPUT_KEYBOARD = InlineKeyboardMarkup(
    inline_keyboard=[
        [InlineKeyboardButton(text="Отменить", callback_data="admin:ocr_summary_cancel")],
    ]
)

# Те же admin:ocr_summary_confirm* — предпросмотр и применение не отличают,
# пришёл ли черновик из фото или из готового JSON. Без "Добавить ещё фото":
# для JSON нет смысла копить несколько присланных кусков, весь лист — один JSON.
ADMIN_OCR_JSON_PREVIEW_KEYBOARD = InlineKeyboardMarkup(
    inline_keyboard=[
        [InlineKeyboardButton(text="Подтвердить и разослать", callback_data="admin:ocr_summary_confirm")],
        [InlineKeyboardButton(text="Сохранить без рассылки", callback_data="admin:ocr_summary_confirm_silent")],
        [InlineKeyboardButton(text="Отменить", callback_data="admin:ocr_summary_cancel")],
    ]
)

ADMIN_OCR_MENU_KEYBOARD = InlineKeyboardMarkup(
    inline_keyboard=[
        [InlineKeyboardButton(text="Расписание с фото (OCR)", callback_data="admin:ocr_import")],
        [InlineKeyboardButton(text="Сводное расписание (все группы)", callback_data="admin:ocr_summary_import")],
        [InlineKeyboardButton(text="Импорт OCR JSON", callback_data="admin:ocr_json_import")],
    ]
)

def is_ocr_photo_candidate(chat_type: str, is_admin: bool) -> bool:
    """Нужно ли распознавать присланную картинку.

    Раньше требовалось сначала нажать кнопку в админ-панели, и без неё бот
    молча игнорировал фото — со стороны это выглядело как поломка. Теперь
    достаточно прислать картинку в личку от имени администратора.
    """
    if chat_type in GROUP_CHAT_TYPES:
        return False
    return is_admin


def format_admin_ocr_prompt(error: str = "") -> str:
    lines = ["<b>Импорт расписания с фото</b>", ""]
    if error:
        lines.extend([escape(error), ""])
    lines.extend(
        [
            "Пришли <b>фото</b> или картинку-документ со страницей расписания.",
            "",
            "Чтобы распознавание сработало хорошо:",
            "• в кадр должны попасть название группы и даты;",
            "• снимай ровно, без наклона и бликов;",
            "• лучше один день или неделя целиком, но крупно и в фокусе.",
            "",
            "После распознавания покажу, что получилось, и спрошу подтверждение — "
            "ничего не сохранится и не разошлётся без него.",
        ]
    )
    return "\n".join(lines)


def format_admin_ocr_summary_prompt(error: str = "") -> str:
    lines = ["<b>Импорт сводного расписания</b>", ""]
    if error:
        lines.extend([escape(error), ""])
    lines.extend(
        [
            "Этот режим — для листа с расписанием на один день сразу для нескольких групп "
            "(таблица со столбцами Группа, №, Дисциплина, Преподаватель, Аудитория).",
            "Для расписания одной группы на несколько дней используй обычный «Расписание с фото».",
            "",
            "Пришли <b>фото</b> или несколько фото листа (можно одним альбомом).",
            "",
            "После распознавания покажу, для скольких групп нашёлся источник, и спрошу "
            "подтверждение — ничего не сохранится и не разошлётся без него.",
        ]
    )
    return "\n".join(lines)


def format_admin_ocr_summary_add_more_prompt(queued_count: int) -> str:
    lines = ["<b>Добавляю фото к сводному расписанию</b>", ""]
    if queued_count:
        lines.append(f"Уже загружено фото: {queued_count}.")
    lines.extend(
        [
            "Пришли ещё <b>фото</b> листа (можно несколько или альбомом) — распознаю их вместе с уже загруженными.",
        ]
    )
    return "\n".join(lines)


def format_admin_ocr_json_prompt(error: str = "") -> str:
    lines = ["<b>Импорт готового JSON распознавания</b>", ""]
    if error:
        lines.extend([escape(error), ""])
    lines.extend(
        [
            "Если встроенное распознавание (Gemini) недоступно, перегружено или временно "
            "заблокировано — можно распознать фото любой другой нейросетью самому и прислать "
            "сюда уже готовый результат.",
            "",
            "1. Сфотографируй лист(ы) сводного расписания (один день, много групп).",
            "2. Пришли фото и этот промт любой нейросети с поддержкой картинок:",
            "",
            f"<code>{escape(SUMMARY_RECOGNITION_PROMPT, quote=False)}</code>",
            "",
            "3. Скопируй её JSON-ответ и пришли его сюда — текстом или .json-файлом.",
            "",
            "После разбора покажу, для скольких групп нашёлся источник, и спрошу подтверждение — "
            "ничего не сохранится и не разошлётся без него.",
        ]
    )
    return "\n".join(lines)


DONATE_KEYBOARD = InlineKeyboardMarkup(
    inline_keyboard=[
        [
            InlineKeyboardButton(text="15 звезд", callback_data="donate:stars:15"),
            InlineKeyboardButton(text="25 звезд", callback_data="donate:stars:25"),
        ],
        [
            InlineKeyboardButton(text="50 звезд", callback_data="donate:stars:50"),
            InlineKeyboardButton(text="100 звезд", callback_data="donate:stars:100"),
        ],
        [
            InlineKeyboardButton(text="Отправить свое количество", callback_data="donate:stars:custom"),
        ],
    ]
)

DONATE_CUSTOM_CANCEL_KEYBOARD = InlineKeyboardMarkup(
    inline_keyboard=[
        [InlineKeyboardButton(text="Отменить", callback_data="donate:cancel")],
    ]
)


def format_user_profile_link(platform: str, user_id: int | None, username: str | None = None, html: bool = True) -> str:
    if user_id is None:
        return "неизвестно"

    plat = platform.lower()
    clean_username = username.lstrip("@").strip() if username else None

    if plat == "telegram":
        if clean_username:
            link_text = f"t.me/{clean_username}"
            if html:
                return f'<a href="https://{link_text}">{link_text}</a> (ID: <code>{user_id}</code>)'
            return f"{link_text} (ID: {user_id})"
        else:
            if html:
                return f'<code>{user_id}</code> (<a href="tg://user?id={user_id}">профиль</a>)'
            return f"ID: {user_id}"
    else:  # vk
        link_text = f"vk.ru/{clean_username}" if clean_username else f"vk.ru/id{user_id}"
        if html:
            return f'<a href="https://{link_text}">{link_text}</a> (ID: <code>{user_id}</code>)'
        return f"{link_text} (ID: {user_id})"


_TELEGRAM_ATTACHMENT_LABELS = (
    ("photo", "фото"),
    ("video", "видео"),
    ("animation", "гифка"),
    ("voice", "голосовое"),
    ("video_note", "видеосообщение"),
    ("audio", "аудио"),
    ("document", "документ"),
    ("sticker", "стикер"),
    ("location", "геопозиция"),
    ("contact", "контакт"),
    ("poll", "опрос"),
    ("dice", "кубик"),
)


def describe_telegram_message(message: Message) -> tuple[str | None, str | None]:
    text = getattr(message, "text", None) or getattr(message, "caption", None)
    attachment = next(
        (label for attr, label in _TELEGRAM_ATTACHMENT_LABELS if getattr(message, attr, None) is not None),
        None,
    )
    if getattr(message, "forward_origin", None) is not None:
        attachment = f"пересланное ({attachment})" if attachment else "пересланное"
    return text, attachment


def build_owner_notification(
    platform: str,
    user_id: int,
    username: str | None,
    now: datetime | None = None,
) -> str:
    timestamp = now or datetime.now()
    context_lines = format_context_lines(platform, user_id)
    return "\n".join([
        "<b>Новое сообщение пользователя</b>",
        "",
        f"<b>От:</b> {format_user_profile_link(platform, user_id, username, html=True)}",
        f"<b>Время:</b> {timestamp:%d.%m.%Y %H:%M:%S}",
        "",
        "<b>Последние сообщения:</b>",
        *[escape(line) for line in context_lines],
        "",
        "Нажми «Ответить», чтобы ответить пользователю.",
    ])


async def build_admin_status_text(
    db: Database,
    settings: Settings | None = None,
    ocr_importer=None,
) -> str:
    users = await db.list_users()
    active_groups = await db.get_active_sources()
    active_group_count = sum(1 for item in active_groups if item.get("source_type") == "group")
    active_teacher_count = sum(1 for item in active_groups if item.get("source_type") == "teacher")
    last_change = await db.get_last_change()
    current_snapshot = await db.get_latest_snapshot("current")
    baseline_snapshot = await db.get_latest_snapshot("daily_baseline")
    delivery_stats = await db.get_delivery_stats()
    tg_auto_disabled = await db.count_auto_disabled_users("telegram")
    tg_top_errors = await db.get_top_delivery_errors(platform="telegram", hours=24, limit=3)
    daily_errors_summary = await db.get_daily_errors_summary()
    first_created_at = await db.get_db_first_created_at()

    schedule_url = settings.schedule_url if settings else "http://asu.sf-misis.ru/rasp/600"
    rabbitmq_url = settings.rabbitmq_url if settings else ""
    site_status = await check_schedule_site(ScheduleParser(schedule_url).site_root_url, timeout=3.0)
    db_status = await check_database_status(db)

    vk_users = sum(1 for user in users if user.platform == "vk")
    tg_users = sum(1 for user in users if user.platform == "telegram")
    tg_personal = sum(1 for u in users if u.platform == "telegram" and u.user_id > 0)
    tg_chats = sum(1 for u in users if u.platform == "telegram" and u.user_id < 0)
    vk_personal = sum(1 for u in users if u.platform == "vk" and u.user_id < 2000000000)
    vk_chats = sum(1 for u in users if u.platform == "vk" and u.user_id >= 2000000000)
    total_personal = tg_personal + vk_personal
    total_chats = tg_chats + vk_chats

    chat_groups_map: dict[str, dict[str, int]] = {}
    for u in users:
        is_chat = (u.platform == "telegram" and u.user_id < 0) or (u.platform == "vk" and u.user_id >= 2000000000)
        if not is_chat:
            continue
        g_title = u.subscription_title or u.group_name or "Без группы"
        if g_title not in chat_groups_map:
            chat_groups_map[g_title] = {"total": 0, "tg": 0, "vk": 0}
        chat_groups_map[g_title]["total"] += 1
        if u.platform == "telegram":
            chat_groups_map[g_title]["tg"] += 1
        else:
            chat_groups_map[g_title]["vk"] += 1

    sorted_chat_groups = sorted(chat_groups_map.items(), key=lambda x: x[1]["total"], reverse=True)
    if sorted_chat_groups:
        chat_groups_lines = [
            f"  • {escape(g)}: <b>{stats['total']}</b> (TG: {stats['tg']}, VK: {stats['vk']})."
            for g, stats in sorted_chat_groups[:15]
        ]
        if len(sorted_chat_groups) > 15:
            chat_groups_lines.append(f"  • ... и ещё {len(sorted_chat_groups) - 15} групп.")
    else:
        chat_groups_lines = ["  • Нет настроенных пользовательских групп."]

    last_change_at = escape(last_change["created_at"]) if last_change else "еще не было"
    tg_top_error_lines = "\n".join(
        f"• <b>{item['count']}</b>: {escape(str(item['error_text']))}."
        for item in tg_top_errors
    ) or "• Нет зарегистрированных ошибок."

    def snapshot_line(title: str, snapshot_row: dict | None) -> str:
        if snapshot_row is None:
            return f"{title}: <b>еще не было</b>"
        return (
            f"{title}: <b>{escape(snapshot_row['created_at'])}</b>\n"
            f"  Сайт отдал данные: <b>{escape(snapshot_row['fetched_at'])}</b>"
        )

    uptime_str = format_uptime()
    started_str = STARTED_AT.strftime("%d.%m.%Y %H:%M:%S")
    installed_str = escape(first_created_at or "Не определено")
    if "T" in installed_str:
        installed_str = installed_str.replace("T", " ")
    ram_mb = get_memory_usage_mb()
    db_size_str = db_status.get("size_formatted", "0 Б")

    site_status_label = f"Доступен ({site_status.get('status_code', 200)} OK, {site_status.get('latency_ms', 0)} мс)" if site_status["ok"] else f"Недоступен ({escape(str(site_status.get('error') or 'Ошибка'))})"
    rmq_label = "Подключен" if rabbitmq_url else "Direct Fallback (не настроен)"

    return "\n".join([
        "<b>Статус бота</b>",
        "───────────────────────────",
        "<b>Системная информация:</b>",
        f"• Версия бота: <b>v{BOT_VERSION}</b>.",
        f"• Аптайм: <b>{uptime_str}</b> (старт: {started_str}).",
        f"• Поставлен на сервер: <b>{installed_str}</b>.",
        f"• Память процесса (RAM): <b>{ram_mb} МБ</b>.",
        f"• Размер базы данных: <b>{db_size_str}</b>.",
        "───────────────────────────",
        "<b>Сайт расписания и службы:</b>",
        f"• Сайт МИСИС: <b>{site_status_label}</b>.",
        f"• RabbitMQ: <b>{rmq_label}</b>.",
        "• Telegram Bot API: <b>Работает</b>.",
        "• VK Bot API: <b>Работает</b>.",
        f"• База данных SQLite: <b>OK</b> ({db_size_str}).",
        "• Фоновый планировщик: <b>Активен</b>.",
        "• " + (ocr_importer.status_line(html=True) if ocr_importer is not None else "<b>Распознавание с фото</b>: не настроено") + ".",
        f"• Ошибок за сегодня: <b>{daily_errors_summary['total_errors']}</b> (Службы: {daily_errors_summary['system_errors_total']}, Доставка: {daily_errors_summary['delivery_errors_total']}).",
        "───────────────────────────",
        "<b>Пользователи и источники:</b>",
        f"• Пользователей: <b>{len(users)}</b>.",
        f"• Пользователей с VK: <b>{vk_users}</b>.",
        f"• Пользователей с TG: <b>{tg_users}</b>.",
        f"• Личных пользователей: <b>{total_personal}</b> (TG: {tg_personal}, VK: {vk_personal}).",
        f"• Активных групп: <b>{active_group_count}</b>.",
        f"• Активных преподавателей: <b>{active_teacher_count}</b>.",
        "",
        "<b>Активные пользовательские группы:</b>",
        f"• Всего бесед и групп: <b>{total_chats}</b>.",
        f"• Групповых чатов в Telegram: <b>{tg_chats}</b>.",
        f"• Бесед ВКонтакте: <b>{vk_chats}</b>.",
        "• Где настроен бот:",
        *chat_groups_lines,
        "───────────────────────────",
        "<b>Состояние расписания:</b>",
        f"• Последнее изменение: <b>{last_change_at}</b>.",
        f"• {snapshot_line('Последний обычный парс', current_snapshot)}.",
        f"• {snapshot_line('Последний сохраненный эталон', baseline_snapshot)}.",
        "───────────────────────────",
        "<b>Статистика отправок:</b>",
        f"• Всего событий доставки: <b>{delivery_stats['events_total']}</b>.",
        f"• Успешно / ошибок: <b>{delivery_stats['sent_total']}</b> / <b>{delivery_stats['failed_total']}</b>.",
        f"• За 24 часа (успешно / ошибок): <b>{delivery_stats['sent_last_24h']}</b> / <b>{delivery_stats['failed_last_24h']}</b>.",
        f"• Уведомлений отправлено: <b>{delivery_stats['notifications_sent']}</b>.",
        f"• Админских рассылок отправлено: <b>{delivery_stats['admin_broadcast_sent']}</b>.",
        f"• Служебных уведомлений админу: <b>{delivery_stats['admin_notify_sent']}</b>.",
        f"• Через RabbitMQ / напрямую: <b>{delivery_stats['sent_via_rabbitmq']}</b> / <b>{delivery_stats['sent_direct']}</b>.",
        f"• Ошибок через RabbitMQ / напрямую: <b>{delivery_stats['failed_via_rabbitmq']}</b> / <b>{delivery_stats['failed_direct']}</b>.",
        f"• Доставлено после ретрая: <b>{delivery_stats['sent_after_retry']}</b>.",
        f"• TG (успешно / ошибок): <b>{delivery_stats['tg_sent']}</b> / <b>{delivery_stats['tg_failed']}</b>.",
        f"  - Ошибок через RabbitMQ / напрямую: <b>{delivery_stats['tg_failed_via_rabbitmq']}</b> / <b>{delivery_stats['tg_failed_direct']}</b>.",
        f"  - Ошибок за 24ч: <b>{delivery_stats['tg_failed_last_24h']}</b>.",
        f"  - Перманентных ошибок (всего / 24ч): <b>{delivery_stats['tg_failed_permanent']}</b> / <b>{delivery_stats['tg_failed_permanent_last_24h']}</b>.",
        f"  - TG авто-отключено из-за доставки: <b>{tg_auto_disabled}</b>.",
        f"• VK (успешно / ошибок): <b>{delivery_stats['vk_sent']}</b> / <b>{delivery_stats['vk_failed']}</b>.",
        "───────────────────────────",
        "<b>Топ TG ошибок за 24ч:</b>",
        tg_top_error_lines,
    ])


def build_dispatcher(
    settings: Settings,
    db: Database,
    parser: ScheduleParser,
    broadcaster: Broadcaster | None = None,
    group_catalog: GroupCatalog | None = None,
    search_catalog: ScheduleSearchCatalog | None = None,
    schedule_jobs: Any | None = None,
    ocr_importer: OcrScheduleImporter | None = None,
    error_reporter: AdminErrorReporter | None = None,
) -> Dispatcher:
    dispatcher = Dispatcher()

    async def forward_unhandled_message(message: Message) -> None:
        user = message.from_user
        if (message.chat.type != "private" or user is None
                or user_is_admin(user.id) or not settings.admin_telegram_id):
            return
        try:
            await message.bot.forward_message(settings.admin_telegram_id, message.chat.id, message.message_id)
        except Exception:
            logger.warning("Не удалось переслать сообщение Telegram администратору", exc_info=True)
        profile_url = (
            f"https://t.me/{user.username.lstrip('@')}"
            if getattr(user, "username", None)
            else f"tg://user?id={user.id}"
        )
        owner_keyboard = InlineKeyboardMarkup(inline_keyboard=[
            [InlineKeyboardButton(text="Ответить", callback_data=f"owner:reply:{user.id}")],
            [InlineKeyboardButton(text="Посмотреть профиль", url=profile_url)],
        ])
        try:
            sent = await message.bot.send_message(
                settings.admin_telegram_id,
                build_owner_notification("telegram", user.id, getattr(user, "username", None)),
                reply_markup=owner_keyboard,
            )
            if sent is not None:
                admin_reply_contexts[sent.message_id] = ("telegram", user.id, 0)
        except Exception:
            logger.warning("Не удалось отправить контекст сообщения Telegram администратору", exc_info=True)

    async def outgoing_context_middleware(handler, event, data):
        bot = data.get("bot")
        with delivery_context(f"telegram:{getattr(bot, 'id', '')}:{event.update_id}"):
            return await handler(event, data)

    dispatcher.update.outer_middleware(outgoing_context_middleware)
    # id нажатий, на которые уже ответили: safe_callback_answer и авто-ответ ниже не дублируют друг друга.
    answered_callback_ids: set[str] = set()

    async def early_callback_answer_middleware(handler, event: CallbackQuery, data: dict) -> Any:
        """Подтверждает нажатие кнопки, если обработчик не ответил за секунду.

        Обработчики отвечают на callback в конце, после работы с БД и сайтом. Пока ответа
        нет, у пользователя на кнопке крутятся «часики», а через ~15 с ответ вообще
        становится просроченным. Быстрые обработчики по-прежнему успевают показать свой
        текст (всплывающее уведомление), медленные получают тихое подтверждение.
        """

        async def answer_later() -> None:
            await asyncio.sleep(CALLBACK_AUTO_ANSWER_SECONDS)
            await safe_callback_answer(event)

        timer = asyncio.create_task(answer_later())
        try:
            return await handler(event, data)
        finally:
            timer.cancel()
            answered_callback_ids.discard(getattr(event, "id", None))

    dispatcher.callback_query.outer_middleware(early_callback_answer_middleware)
    reporter = error_reporter or AdminErrorReporter(broadcaster.notify_admins if broadcaster is not None else None)
    context_messages: dict[int, dict[str, list[int]]] = defaultdict(dict)
    search_results: dict[int, dict[str, object]] = {}
    teacher_choices: dict[tuple[int, int], tuple[str, str, list[SearchTarget]]] = {}
    awaiting_schedule_search: set[int] = set()
    awaiting_history_input: dict[int, str] = {}
    history_sessions: dict[int, dict[str, Any]] = {}
    awaiting_group_subscription_input: set[int] = set()
    awaiting_audience_subscription_input: set[int] = set()
    awaiting_admin_broadcast_text: set[int] = set()
    awaiting_admin_user_search: set[int] = set()
    admin_user_search_state: dict[int, dict[str, str]] = {}
    admin_broadcast_drafts: dict[int, dict] = {}
    admin_lesson_drafts: dict[int, dict[str, object]] = {}
    awaiting_admin_lesson_input: set[int] = set()
    admin_lesson_delete_drafts: dict[int, dict[str, object]] = {}
    awaiting_admin_lesson_delete_input: set[int] = set()
    admin_lesson_delete_one_drafts: dict[int, dict[str, object]] = {}
    awaiting_admin_lesson_delete_one_input: set[int] = set()
    awaiting_admin_import_lessons: set[int] = set()
    admin_import_lessons_drafts: dict[int, dict] = {}
    awaiting_admin_ocr_photo: set[int] = set()
    admin_ocr_drafts: dict[int, Any] = {}
    awaiting_admin_ocr_summary_photo: set[int] = set()
    admin_ocr_summary_drafts: dict[int, Any] = {}
    # Фото, накопленные для текущего сводного распознавания — сюда же уходят
    # добавленные через «Добавить ещё фото», чтобы Gemini свёл все страницы
    # листа в один снимок, а не только последнюю присланную пачку.
    admin_ocr_summary_images: dict[int, list[bytes]] = {}
    # JSON, распознанный не встроенным Gemini, а вручную — другой нейросетью
    # (см. "Импорт OCR JSON"). Черновик кладётся в тот же admin_ocr_summary_drafts:
    # предпросмотр/подтверждение/отмена дальше не отличают, откуда он взялся.
    awaiting_admin_ocr_json: set[int] = set()
    # Защита от повторного тапа "Подтвердить": между чтением черновика и его
    # удалением есть await (сам apply/apply_summary), и без этой блокировки
    # два быстрых подряд тапа могли применить один и тот же черновик дважды —
    # обе рассылки в это окно ещё видят черновик на месте.
    admin_ocr_apply_locks: set[int] = set()
    admin_ocr_album_buffers: dict[str, list[Message]] = {}
    # Строгие ссылки на отложенные задачи альбомов: asyncio хранит только слабые.
    album_tasks: set[asyncio.Task] = set()
    awaiting_custom_donate_stars: set[int] = set()
    awaiting_custom_sticker: set[int] = set()
    awaiting_bugreport: set[int] = set()
    awaiting_feedback: set[int] = set()
    awaiting_user_report: dict[int, str] = {}
    user_report_drafts: dict[int, dict[str, str]] = {}
    admin_reply_contexts: dict[int, tuple[str, int, int]] = {}
    # Админ нажал «Ответить» у пересланного сообщения: следующее его сообщение
    # уйдёт пользователю. Ключ — id админа, значение — (платформа, id пользователя).
    awaiting_owner_reply: dict[int, tuple[str, int]] = {}
    message_rate_limit: dict[int, float] = {}
    callback_rate_limit: dict[int, float] = {}
    message_rate_locks: dict[int, asyncio.Lock] = {}
    callback_rate_locks: dict[int, asyncio.Lock] = {}
    lesson_counter_service = LessonCounterService(db, settings.lesson_counters_path)
    admin_counter_sync_lock = asyncio.Lock()
    ocr_service = ocr_importer or build_ocr_importer(settings, db, schedule_jobs, group_catalog)

    async def wait_rate_limit_queue(
        bucket: dict[int, float],
        lock_bucket: dict[int, asyncio.Lock],
        user_id: int,
        cooldown: float,
    ) -> None:
        lock = lock_bucket.setdefault(user_id, asyncio.Lock())
        async with lock:
            now = monotonic()
            next_at = bucket.get(user_id, now)
            delay = next_at - now
            if delay > 0:
                await asyncio.sleep(delay)
            bucket[user_id] = monotonic() + cooldown
    async def register_message_user(message: Message) -> None:
        user = message.from_user
        if user is None:
            return
        full_name = " ".join(part for part in [user.first_name, user.last_name] if part).strip() or None
        is_admin = bool(
            user.id in settings.admin_telegram_ids or user.id in settings.limited_admin_telegram_ids
        )
        existing = await db.get_user("telegram", user.id)
        await db.upsert_user(
            platform="telegram",
            user_id=user.id,
            username=user.username,
            full_name=full_name,
            subscription_type=existing.subscription_type if existing else None,
            subscription_key=existing.subscription_key if existing else None,
            subscription_title=existing.subscription_title if existing else None,
            subscription_url=existing.subscription_url if existing else None,
            group_name=existing.group_name if existing else None,
            schedule_id=existing.schedule_id if existing else None,
            is_admin=is_admin,
            is_editor=existing.is_editor if existing else False,
        )

    async def register_callback_user(callback: CallbackQuery) -> None:
        user = callback.from_user
        full_name = " ".join(part for part in [user.first_name, user.last_name] if part).strip() or None
        existing = await db.get_user("telegram", user.id)
        await db.upsert_user(
            platform="telegram",
            user_id=user.id,
            username=user.username,
            full_name=full_name,
            subscription_type=existing.subscription_type if existing else None,
            subscription_key=existing.subscription_key if existing else None,
            subscription_title=existing.subscription_title if existing else None,
            subscription_url=existing.subscription_url if existing else None,
            group_name=existing.group_name if existing else None,
            schedule_id=existing.schedule_id if existing else None,
            is_admin=user_is_admin(user.id),
            is_editor=existing.is_editor if existing else False,
        )

    async def register_group_chat(message: Message) -> None:
        if message.chat.type not in GROUP_CHAT_TYPES:
            return
        existing = await db.get_user("telegram", message.chat.id)
        title = message.chat.title or str(message.chat.id)
        await db.upsert_user(
            platform="telegram",
            user_id=message.chat.id,
            username=None,
            full_name=f"TG group: {title}",
            subscription_type=existing.subscription_type if existing else None,
            subscription_key=existing.subscription_key if existing else None,
            subscription_title=existing.subscription_title if existing else None,
            subscription_url=existing.subscription_url if existing else None,
            group_name=existing.group_name if existing else None,
            schedule_id=existing.schedule_id if existing else None,
            is_admin=False,
            is_editor=existing.is_editor if existing else False,
        )

    async def user_can_manage_group(message: Message) -> bool:
        if message.from_user is None or message.chat.type not in GROUP_CHAT_TYPES:
            return False
        try:
            member = await message.bot.get_chat_member(message.chat.id, message.from_user.id)
        except TelegramBadRequest:
            return False
        status = str(getattr(member, "status", ""))
        return status in {"administrator", "creator"}

    async def resolve_subscription_input(
        raw_text: str, *, teacher_targets: list[SearchTarget] | None = None,
    ) -> tuple[dict | None, str | None]:
        g_cat = group_catalog
        s_cat = search_catalog
        group = None
        if g_cat is not None:
            try:
                group = await g_cat.find_group(raw_text)
            except Exception as exc:
                logger.warning("Error finding group in GroupCatalog: %s", exc)
                return None, "Не получилось проверить группу — временная ошибка связи с сайтом расписания. Попробуйте еще раз через несколько минут."

        if group is not None:
            return make_group_subscription(group.group_name, group.schedule_id), None

        if g_cat is not None and getattr(g_cat, "last_error", None) is not None and not getattr(g_cat, "_groups_by_name", {}):
            return None, "Такая группа не найдена. Сайт расписания сейчас недоступен, а среди ранее сохранённых групп её тоже нет — если группа новая, попробуйте еще раз, когда сайт заработает."

        if s_cat is not None:
            try:
                targets = await s_cat.find_all(raw_text)
                if teacher_targets is not None:
                    teacher_targets.extend(targets)
                target = targets[0] if len(targets) == 1 else None
                if target is not None and target.kind == "teacher":
                    return make_teacher_subscription(target), None
            except Exception as exc:
                logger.warning("Error in search_catalog.find: %s", exc)
                return None, "Сайт расписания колледжа сейчас временно недоступен. Попробуйте еще раз через несколько минут."

        return None, SEARCH_NOT_FOUND_TEXT

    async def resolve_audience_input(raw_text: str) -> tuple[dict | None, str | None]:
        if search_catalog is None:
            return None, "Справочник сейчас недоступен. Попробуй позже."
        try:
            target = await search_catalog.find(raw_text)
        except httpx.HTTPError:
            return None, "Сайт расписания временно недоступен. Попробуй еще раз через минуту."
        if target is None or target.kind != "audience":
            return None, "Кабинет не найден. Проверь написание и попробуй еще раз."
        return make_audience_subscription(target), None

    def format_group_subscription_status(subscription_type: str | None, subscription_title: str | None) -> str:
        lines = ["<b>Настройка уведомлений для этой группы</b>", ""]
        subscription_line = subscription_caption(subscription_type, subscription_title)
        if subscription_line:
            label, value = subscription_line.split(":", 1)
            value_lines = [part.strip() for part in value.strip().splitlines() if part.strip()]
            if value_lines:
                lines.append(f"{escape(label)}: <b>{escape(value_lines[0])}</b>")
                lines.extend(escape(part) for part in value_lines[1:])
            else:
                lines.append(f"{escape(label)}: <b>-</b>")
        else:
            lines.append("Подписка: <b>не выбрана</b>")
        lines.extend(
            [
                "",
                "Команды:",
                "/group_setup - интерактивная настройка",
                "/group_set ИСП-25-1 - быстрая настройка",
                "/group_clear - очистить подписку",
            ]
        )
        return "\n".join(lines)

    def user_is_admin(user_id: int | None) -> bool:
        if user_id is None:
            return False
        return user_id in settings.admin_telegram_ids or user_id in settings.limited_admin_telegram_ids

    def user_is_full_admin(user_id: int | None) -> bool:
        if user_id is None:
            return False
        return user_id in settings.admin_telegram_ids

    async def owner_context_middleware(handler, event: Message, data: dict) -> Any:
        sender = getattr(event, "from_user", None)
        if (event.chat.type == "private" and sender is not None
                and not user_is_admin(sender.id)):
            text, attachment = describe_telegram_message(event)
            if text or attachment:
                record_message("telegram", sender.id, text, attachment)
        return await handler(event, data)

    dispatcher.message.outer_middleware(owner_context_middleware)

    async def user_is_editor(user_id: int | None) -> bool:
        if user_id is None:
            return False
        user = await db.get_user("telegram", user_id)
        return bool(user and user.is_editor)

    async def get_user_record(user_id: int | None):
        if user_id is None:
            return None
        return await db.get_user("telegram", user_id)
    async def get_saved_snapshot(user_id: int | None) -> dict | None:
        user = await get_user_record(user_id)
        if user is None or not user.subscription_key or not user.subscription_title:
            return None
        snapshot = await db.get_latest_snapshot("current", schedule_id=user.schedule_id, source_key=user.subscription_key)
        cached_day = get_day_by_offset_from_content(snapshot["content"], 0) if snapshot else None
        if snapshot is not None and (
            not university_subscription_url(user, parser) or (cached_day is not None and cached_day.week_variant in (1, 2))
        ):
            return snapshot
        try:
            async with asyncio.timeout(3.0 if snapshot is not None else 6.0):
                if user.subscription_type == "teacher" and user.subscription_title:
                    snapshot_obj = await resolve_teacher_snapshot(db, parser, user.subscription_title, user.subscription_url or "")
                    snapshot_hash = compute_snapshot_hash(snapshot_obj)
                elif user.subscription_type == "audience" and user.subscription_url:
                    # Как в VK: без этой ветки подписка на кабинет без кэша давала «не удалось получить».
                    snapshot_obj, snapshot_hash = await parser.parse_from_url(user.subscription_url)
                elif user.schedule_id is not None:
                    snapshot_obj, snapshot_hash = await parser.parse(user.schedule_id)
                else:
                    return None
        except (httpx.HTTPError, ValueError, TimeoutError) as exc:
            logger.log(
                logging.DEBUG if snapshot is not None else logging.WARNING,
                "Failed to fetch Telegram subscription snapshot for user %s (%s): %s",
                user_id,
                user.subscription_key,
                exc,
            )
            return snapshot
        return {
            "source_type": user.subscription_type,
            "source_key": user.subscription_key,
            "source_title": user.subscription_title,
            "source_url": user.subscription_url,
            "group_name": user.group_name or snapshot_obj.group_name,
            "schedule_id": user.schedule_id,
            "snapshot_hash": snapshot_hash,
            "content": snapshot_obj.to_dict(),
            "fetched_at": snapshot_obj.fetched_at.isoformat(timespec="seconds"),
            "created_at": snapshot_obj.fetched_at.isoformat(timespec="seconds"),
        }

    def format_group_prompt(error_text: str | None = None) -> str:
        lines = [
            "<b>Укажи свою группу</b>",
            "",
            "Напиши её как на сайте: например, ИСП-25-1 или ТЭ/ПТ-26д.",
            "Например: <b>ИСП-25-1</b>",
            "",
            "Регистр не важен.",
        ]
        if error_text:
            lines.extend(["", error_text])
        return "\n".join(lines)

    def format_search_prompt(error_text: str | None = None) -> str:
        lines = [
            "<b>Поиск расписания</b>",
            "",
            "Поиск осуществляется по группам, преподавателям и аудиториям!",
            "",
            "Напиши группу, фамилию преподавателя или аудиторию.",
        ]
        if error_text:
            lines.extend(["", error_text])
        return "\n".join(lines)

    def build_search_result_keyboard() -> InlineKeyboardMarkup:
        return InlineKeyboardMarkup(
            inline_keyboard=[
                [InlineKeyboardButton(text="Найти расписание", callback_data="schedule:find")],
                [InlineKeyboardButton(text="Назад", callback_data="menu:start")],
            ]
        )

    async def build_start_keyboard(user_id: int | None) -> InlineKeyboardMarkup:
        user = await get_user_record(user_id)
        rows: list[list[InlineKeyboardButton]] = [
            [InlineKeyboardButton(text="Узнать расписание", callback_data="start:rasp")],
            [InlineKeyboardButton(text="Дополнительно", callback_data="menu:settings")],
        ]
        if is_university_group(user):
            selected = personal_subgroup(user)
            rows.insert(1, [InlineKeyboardButton(
                text=f"Подгруппа: {selected}" if selected is not None else "Выбрать подгруппу", callback_data="menu:subgroup",
            )])
        if user and user.subscription_type == "teacher":
            rows.insert(
                1,
                [
                    InlineKeyboardButton(
                        text="Изменить кабинет" if user.audience_subscription_key else "Подписаться на кабинет",
                        callback_data="settings:audience_setup",
                    )
                ],
            )
        return InlineKeyboardMarkup(inline_keyboard=rows)

    async def format_welcome(group_name: str | None, is_editor: bool = False) -> str:
        class _WelcomeUser:
            subscription_type = "group" if group_name else None
            subscription_title = group_name

        return await build_welcome_text(_WelcomeUser if group_name else None, is_editor=is_editor)

    async def format_settings_text(user_id: int) -> str:
        return await format_subscription_settings_text(user_id)

    async def build_settings_keyboard(user_id: int) -> InlineKeyboardMarkup:
        return await build_subscription_settings_keyboard(user_id)

    def format_admin_panel() -> str:
        return "\n".join([
            "<b>Панель администратора</b>",
            "───────────────────────────",
            "Выбери раздел.",
        ])

    def format_admin_broadcast_prompt(error_text: str | None = None) -> str:
        lines = [
            "<b>Массовая рассылка</b>",
            "───────────────────────────",
            "Отправьте текст сообщения для рассылки одним сообщением.",
            "После отправки текста откроется окно настройки параметров и предпросмотра.",
            "",
            "Для отмены используйте кнопку «Отменить».",
        ]
        if error_text:
            lines.extend(["", f"<b>Ошибка:</b> {escape(error_text)}."])
        return "\n".join(lines)

    def format_admin_broadcast_preview(
        text: str,
        target_platform: str = "all",
        target_audience: str = "all",
    ) -> str:
        platform_map = {
            "all": "Глобально (везде)",
            "telegram": "Telegram",
            "vk": "ВКонтакте",
        }
        audience_map = {
            "all": "Всем пользователям",
            "students": "Студентам",
            "teachers": "Преподавателям",
        }
        platform_str = platform_map.get(target_platform, "Глобально (везде)")
        audience_str = audience_map.get(target_audience, "Всем пользователям")

        return "\n".join([
            "<b>Предпросмотр рассылки</b>",
            "───────────────────────────",
            "<b>Параметры отправки:</b>",
            f"• Платформа: <b>{escape(platform_str)}</b>.",
            f"• Аудитория: <b>{escape(audience_str)}</b>.",
            "───────────────────────────",
            "<b>Текст сообщения:</b>",
            escape(text),
        ])

    def format_admin_lesson_prompt(step: str, draft: dict[str, object] | None = None, error_text: str | None = None) -> str:
        header = "<b>Редактирование пары</b>" if draft and draft.get("mode") == "edit" else "<b>Добавление пары</b>"
        prompt_map = {
            "group": "Шаг 1/5. Укажите группу или schedule_id.",
            "subject": "Шаг 2/5. Укажите название дисциплины.",
            "teacher": "Шаг 3/5. Укажите ФИО преподавателя.",
            "passed": "Шаг 4/5. Сколько пар уже прошло (число)?",
            "total": "Шаг 5/5. Сколько пар запланировано всего (число)?",
        }
        lines = [header, "───────────────────────────", prompt_map.get(step, "Продолжайте ввод.")]
        if draft and draft.get("group_name"):
            lines.extend(["", f"• Группа: <b>{escape(str(draft['group_name']))}</b>."])
        if error_text:
            lines.extend(["", f"<b>Ошибка:</b> {escape(error_text)}."])
        lines.extend(["───────────────────────────", "Для отмены используйте /cancel."])
        return "\n".join(lines)

    def format_admin_lesson_preview(draft: dict[str, object]) -> str:
        return "\n".join([
            "<b>Проверка данных пары</b>",
            "───────────────────────────",
            f"• Группа: <b>{escape(str(draft.get('group_name', '')))}</b>.",
            f"• Schedule ID: <b>{escape(str(draft.get('schedule_id', '')))}</b>.",
            f"• Дисциплина: <b>{escape(str(draft.get('subject', '')))}</b>.",
            f"• Преподаватель: <b>{escape(str(draft.get('teacher', '')))}</b>.",
            f"• Пройдено пар: <b>{escape(str(draft.get('passed', 0)))}</b>.",
            f"• Всего пар: <b>{escape(str(draft.get('total', 0)))}</b>.",
            "───────────────────────────",
            "Подтвердить сохранение пары?",
        ])

    def admin_lesson_input_keyboard() -> InlineKeyboardMarkup:
        return InlineKeyboardMarkup(
            inline_keyboard=[
                [InlineKeyboardButton(text="Пропустить", callback_data="admin:lesson_skip_passed")],
                [InlineKeyboardButton(text="Отменить", callback_data="admin:lesson_cancel")],
            ]
        )

    def admin_lesson_confirm_keyboard() -> InlineKeyboardMarkup:
        return InlineKeyboardMarkup(
            inline_keyboard=[
                [InlineKeyboardButton(text="Подтвердить", callback_data="admin:lesson_confirm")],
                [InlineKeyboardButton(text="Отменить", callback_data="admin:lesson_cancel")],
            ]
        )

    def admin_lesson_force_confirm_keyboard() -> InlineKeyboardMarkup:
        return InlineKeyboardMarkup(
            inline_keyboard=[
                [InlineKeyboardButton(text="Сохранить несмотря на ошибки", callback_data="admin:lesson_confirm_force")],
                [InlineKeyboardButton(text="Отменить", callback_data="admin:lesson_cancel")],
            ]
        )

    def format_admin_lesson_delete_prompt(
        step: str,
        draft: dict[str, object] | None = None,
        error_text: str | None = None,
    ) -> str:
        header = "<b>Удаление всех пар группы</b>"
        prompt_map = {
            "group": "Шаг 1/2. Укажите группу или schedule_id.",
            "confirm": "Шаг 2/2. Подтвердите удаление всех пар у выбранной группы.",
        }
        lines = [header, "───────────────────────────", prompt_map.get(step, "Продолжайте ввод.")]
        if draft and draft.get("group_name"):
            lines.extend(["", f"• Группа: <b>{escape(str(draft['group_name']))}</b>."])
        if error_text:
            lines.extend(["", f"<b>Ошибка:</b> {escape(error_text)}."])
        lines.extend(["───────────────────────────", "Для отмены используйте /cancel."])
        return "\n".join(lines)

    def admin_lesson_delete_confirm_keyboard() -> InlineKeyboardMarkup:
        return InlineKeyboardMarkup(
            inline_keyboard=[
                [InlineKeyboardButton(text="Подтвердить", callback_data="admin:lesson_delete_confirm")],
                [InlineKeyboardButton(text="Отменить", callback_data="admin:lesson_delete_cancel")],
            ]
        )

    def format_admin_lesson_delete_one_prompt(
        step: str,
        draft: dict[str, object] | None = None,
        error_text: str | None = None,
    ) -> str:
        header = "<b>Удаление пары</b>"
        prompt_map = {
            "group": "Шаг 1/4. Укажите группу или schedule_id.",
            "subject": "Шаг 2/4. Укажите дисциплину.",
            "teacher": "Шаг 3/4. Укажите преподавателя.",
            "confirm": "Шаг 4/4. Подтвердите удаление пары.",
        }
        lines = [header, "───────────────────────────", prompt_map.get(step, "Продолжайте ввод.")]
        if draft and draft.get("group_name"):
            lines.extend(["", f"• Группа: <b>{escape(str(draft['group_name']))}</b>."])
        if draft and draft.get("subject"):
            lines.extend([f"• Дисциплина: <b>{escape(str(draft['subject']))}</b>."])
        if draft and draft.get("teacher"):
            lines.extend([f"• Преподаватель: <b>{escape(str(draft['teacher']))}</b>."])
        if error_text:
            lines.extend(["", f"<b>Ошибка:</b> {escape(error_text)}."])
        lines.extend(["───────────────────────────", "Для отмены используйте /cancel."])
        return "\n".join(lines)

    def admin_lesson_delete_one_confirm_keyboard() -> InlineKeyboardMarkup:
        return InlineKeyboardMarkup(
            inline_keyboard=[
                [InlineKeyboardButton(text="Подтвердить", callback_data="admin:lesson_delete_one_confirm")],
                [InlineKeyboardButton(text="Отменить", callback_data="admin:lesson_delete_one_cancel")],
            ]
        )

    async def send_admin_document(
        bot: Bot,
        chat_id: int,
        file_path: Path,
        caption: str,
    ) -> bool:
        if not file_path.exists():
            return False
        snapshot = db.snapshot() if file_path.resolve() == db.path.resolve() else nullcontext(file_path)
        async with snapshot as source_path:
            size = source_path.stat().st_size
            if size <= ADMIN_FILE_MAX_BYTES:
                await bot.send_document(chat_id, document=FSInputFile(source_path), caption=caption)
                return True

            with tempfile.TemporaryDirectory(prefix="tg-admin-") as tmp_dir:
                zip_path = Path(tmp_dir) / f"{caption}.zip"

                def compress() -> None:
                    with zipfile.ZipFile(zip_path, "w", compression=zipfile.ZIP_DEFLATED) as archive:
                        archive.write(source_path, arcname=caption)

                await asyncio.to_thread(compress)
                if zip_path.stat().st_size > ADMIN_FILE_MAX_BYTES:
                    return False
                try:
                    await bot.send_document(chat_id, document=FSInputFile(zip_path), caption=zip_path.name)
                    return True
                except TelegramEntityTooLarge:
                    return False

    async def sync_lesson_counters_from_file() -> None:
        try:
            active_catalog = group_catalog or GroupCatalog(settings.schedule_url, university_url=settings.university_schedule_url, db=db)
            await active_catalog.ensure_loaded()
            counters = await lesson_counter_service.load_config_file(settings.lesson_counters_path, active_catalog)
            await lesson_counter_service.sync_config(counters)
        except Exception:
            logger.exception("Lesson counters sync failed after admin update.")

    def sort_admin_users(users: list, sort_mode: str) -> list:
        def platform_priority(user: object) -> int:
            return 0 if getattr(user, "platform", None) == "telegram" else 1

        def user_display_label(user: object) -> str:
            return (
                getattr(user, "full_name", None)
                or getattr(user, "username", None)
                or ""
            ).casefold()

        def source_label(user: object) -> str:
            return (
                getattr(user, "subscription_title", None)
                or getattr(user, "group_name", None)
                or ""
            ).casefold()

        if sort_mode == "platform_vk":
            return sorted(
                users,
                key=lambda user: (
                    1 - platform_priority(user),
                    source_label(user),
                    user_display_label(user),
                    user.user_id,
                ),
            )

        if sort_mode == "platform_tg":
            return sorted(
                users,
                key=lambda user: (
                    platform_priority(user),
                    source_label(user),
                    user_display_label(user),
                    user.user_id,
                ),
            )

        def user_kind_priority(user: object) -> int:
            is_teacher = (getattr(user, "subscription_type", None) or "") == "teacher"
            return 1 if is_teacher else 0

        if sort_mode == "kind_teacher":
            return sorted(
                users,
                key=lambda user: (
                    1 - user_kind_priority(user),
                    source_label(user),
                    platform_priority(user),
                    user_display_label(user),
                    user.user_id,
                ),
            )

        return sorted(
            users,
            key=lambda user: (
                user_kind_priority(user),
                source_label(user),
                platform_priority(user),
                user_display_label(user),
                user.user_id,
            ),
        )

    def get_admin_users_toggle_modes(sort_mode: str) -> tuple[str, str]:
        platform_mode = sort_mode if sort_mode in {"platform_tg", "platform_vk"} else "platform_tg"
        kind_mode = sort_mode if sort_mode in {"kind_group", "kind_teacher"} else "kind_group"
        next_platform_mode = "platform_vk" if platform_mode == "platform_tg" else "platform_tg"
        next_kind_mode = "kind_teacher" if kind_mode == "kind_group" else "kind_group"
        return next_kind_mode, next_platform_mode

    def user_search_haystack(user: object) -> str:
        parts = [
            getattr(user, "platform", None),
            getattr(user, "username", None),
            getattr(user, "full_name", None),
            getattr(user, "subscription_title", None),
            getattr(user, "group_name", None),
            str(getattr(user, "user_id", "")),
        ]
        return " ".join(str(part or "").casefold() for part in parts)

    def filter_admin_users(users: list, query: str) -> list:
        normalized = query.strip().casefold()
        if not normalized:
            return users
        return [user for user in users if normalized in user_search_haystack(user)]

    def telegram_profile_link(user: object) -> str:
        username = getattr(user, "username", None)
        if username:
            return f"https://t.me/{username}"
        return f"tg://user?id={user.user_id}"

    def external_profile_link(user: object) -> str:
        if getattr(user, "platform", None) == "vk":
            return f"https://vk.com/id{user.user_id}"
        return telegram_profile_link(user)

    def format_admin_user_row(user: object) -> str:
        platform_label = "tg" if getattr(user, "platform", None) == "telegram" else getattr(user, "platform", None)
        profile_link = external_profile_link(user)
        user_label = getattr(user, "full_name", None) or "Без имени"
        username = getattr(user, "username", None)
        nick_or_name = (
            getattr(user, "full_name", None)
            if getattr(user, "platform", None) == "vk"
            else (f"@{username}" if username else (getattr(user, "full_name", None) or "-"))
        )
        nick_link = f"<a href=\"{escape(profile_link, quote=True)}\">{escape(nick_or_name)}</a>" if nick_or_name != "-" else "-"
        id_link = f"<a href=\"{escape(profile_link, quote=True)}\">{user.user_id}</a>"
        group_label = getattr(user, "subscription_title", None) or getattr(user, "group_name", None) or "-"
        role_flags: list[str] = []
        if getattr(user, "is_admin", False):
            role_flags.append("админ")
        if getattr(user, "is_editor", False):
            role_flags.append("редактор")
        role_suffix = f" ({', '.join(role_flags)})" if role_flags else ""
        return (
            "- "
            f"{escape(str(platform_label or '-'))} | "
            f"{escape(user_label)} | "
            f"{nick_link} | "
            f"{id_link} | "
            f"{escape(group_label)}{escape(role_suffix)}"
        )

    def format_admin_users_list(
        users: list,
        *,
        sort_mode: str,
        page: int,
        title: str,
        summary: str | None = None,
        search_results_mode: bool = False,
    ) -> tuple[str, InlineKeyboardMarkup]:
        sorted_users = sort_admin_users(users, sort_mode)
        user_rows = [format_admin_user_row(user) for user in sorted_users]
        page_size = 20
        total_pages = max(1, (len(user_rows) + page_size - 1) // page_size)
        page = max(0, min(page, total_pages - 1))
        start = page * page_size
        end = start + page_size
        lines = [
            f"<b>{title}</b>",
            "───────────────────────────",
            "Формат: <code>[платформа] | Имя | Ник/ФИ | ID | Группа (роли)</code>.",
        ]
        if summary:
            lines.append(f"• {summary}.")
        lines.extend([
            f"• Страница: <b>{page + 1}/{total_pages}</b> (всего: <b>{len(user_rows)}</b>).",
            "───────────────────────────",
        ])
        lines.extend(user_rows[start:end] or ["Пользователи не найдены."])
        return "\n".join(lines), build_admin_users_keyboard(
            page=page,
            total_pages=total_pages,
            sort_mode=sort_mode,
            search_results_mode=search_results_mode,
        )

    def build_admin_users_keyboard(
        page: int,
        total_pages: int,
        sort_mode: str,
        *,
        search_results_mode: bool = False,
    ) -> InlineKeyboardMarkup:
        nav_row: list[InlineKeyboardButton] = []
        callback_prefix = "admin:users_found" if search_results_mode else "admin:users"
        if page > 0:
            nav_row.append(InlineKeyboardButton(text="<", callback_data=f"{callback_prefix}:{sort_mode}:{page - 1}"))
        if page < total_pages - 1:
            nav_row.append(InlineKeyboardButton(text=">", callback_data=f"{callback_prefix}:{sort_mode}:{page + 1}"))

        next_kind_mode, next_platform_mode = get_admin_users_toggle_modes(sort_mode)
        kind_button_text = "Сначала преподы" if next_kind_mode == "kind_teacher" else "Сначала группы"
        platform_button_text = "Сначала VK" if next_platform_mode == "platform_vk" else "Сначала TG"

        rows: list[list[InlineKeyboardButton]] = []
        if nav_row:
            rows.append(nav_row)
        rows.append([InlineKeyboardButton(text="Поиск", callback_data=f"admin:users_search:{sort_mode}")])
        rows.append([InlineKeyboardButton(text=kind_button_text, callback_data=f"{callback_prefix}:{next_kind_mode}:0")])
        rows.append([InlineKeyboardButton(text=platform_button_text, callback_data=f"{callback_prefix}:{next_platform_mode}:0")])
        if search_results_mode:
            rows.append([InlineKeyboardButton(text="Все пользователи", callback_data="admin:users:kind_group:0")])
        rows.append([InlineKeyboardButton(text="Назад в админку", callback_data="admin:back")])
        return InlineKeyboardMarkup(inline_keyboard=rows)

    async def format_admin_search_results(
        user_id: int,
        *,
        page: int,
        sort_mode: str | None = None,
    ) -> tuple[str, InlineKeyboardMarkup] | None:
        state = admin_user_search_state.get(user_id)
        if state is None:
            return None

        users = await db.list_users()
        matches = filter_admin_users(users, state["query"])
        resolved_sort_mode = sort_mode or state.get("sort_mode") or "kind_group"
        if not matches:
            admin_user_search_state.pop(user_id, None)
            return (
                (
                    "<b>Поиск пользователя</b>\n"
                    "───────────────────────────\n"
                    f"По запросу <b>{escape(state['query'])}</b> ничего не найдено."
                ),
                InlineKeyboardMarkup(
                    inline_keyboard=[
                        [InlineKeyboardButton(text="Искать снова", callback_data=f"admin:users_search:{resolved_sort_mode}")],
                        [InlineKeyboardButton(text="Все пользователи", callback_data="admin:users:kind_group:0")],
                    ]
                ),
            )

        state["sort_mode"] = resolved_sort_mode
        text, reply_markup = format_admin_users_list(
            matches,
            sort_mode=resolved_sort_mode,
            page=page,
            title=f"Результаты поиска: {escape(state['query'])}",
            summary=f"Найдено пользователей: <b>{len(matches)}</b>",
            search_results_mode=True,
        )
        return text, reply_markup

    def build_editors_keyboard(users: list) -> InlineKeyboardMarkup:
        def sort_key(user: object) -> tuple[int, str]:
            label = getattr(user, "full_name", None) or (f"@{user.username}" if user.username else str(user.user_id))
            return (0 if getattr(user, "is_editor", False) else 1, label.casefold())

        rows: list[list[InlineKeyboardButton]] = []
        for user in sorted(users, key=sort_key):
            label = getattr(user, "full_name", None) or (f"@{user.username}" if user.username else str(user.user_id))
            if len(label) > 32:
                label = f"{label[:29]}..."
            prefix = "[x]" if getattr(user, "is_editor", False) else "[+]"
            rows.append([InlineKeyboardButton(text=f"{prefix} {label}", callback_data=f"editor:toggle:{user.user_id}")])
        rows.append([InlineKeyboardButton(text="Назад в админку", callback_data="admin:back")])
        return InlineKeyboardMarkup(inline_keyboard=rows)

    def empty_day_text(label: str) -> str:
        return f"Расписание на {escape(label)}\n\nПар нет."

    def format_snapshot_info(title: str, snapshot_row: dict | None) -> str:
        if snapshot_row is None:
            return f"{title}: <b>еще не было</b>"
        return (
            f"{title}: <b>{escape(snapshot_row['created_at'])}</b>\n"
            f"  Сайт отдал данные: <b>{escape(snapshot_row['fetched_at'])}</b>"
        )

    async def format_admin_status() -> str:
        return await build_admin_status_text(db, settings, ocr_service)

    def format_group_action_report(title: str, rows: list[tuple[str, str, str]]) -> str:
        lines = [f"<b>{title}</b>", "───────────────────────────"]
        if not rows:
            lines.append("Нет записей.")
            return "\n".join(lines)
        lines.append(f"Затронуто источников: <b>{len(rows)}</b>.")
        lines.append("───────────────────────────")
        for index, (group_name, action_time, action_name) in enumerate(rows, start=1):
            lines.append(
                f"{index}. <b>{escape(group_name)}</b> — {escape(action_time)} ({escape(action_name)})."
            )
        return "\n".join(lines)

    def format_daily_change_report(title: str, rows: list[dict]) -> str:
        lines = [f"<b>{title}</b>", "───────────────────────────"]
        if not rows:
            lines.append("Сегодня изменений расписания пока не было.")
            return "\n".join(lines)
        lines.append(f"Всего изменений: <b>{len(rows)}</b>.")
        lines.append("───────────────────────────")
        for index, row in enumerate(rows, start=1):
            name = escape(str(row.get("group_name") or row.get("subscription_title") or "Без названия"))
            t = escape(str(row.get("created_at") or ""))
            lines.append(f"{index}. <b>{name}</b> — <b>{t}</b>.")
        return "\n".join(lines)

    def format_group_user_stats(rows: list[dict[str, int | str]]) -> str:
        lines = [
            "<b>Информация по учебным группам</b>",
            "───────────────────────────",
        ]
        if not rows:
            lines.append("Пока нет пользователей с выбранной учебной группой.")
            return "\n".join(lines)
        total_users = sum(int(row["users_count"]) for row in rows)
        total_personal = sum(int(row.get("personal_count", 0)) for row in rows)
        total_chats = sum(int(row.get("chat_count", 0)) for row in rows)
        lines.append(f"• Всего групп с подписчиками: <b>{len(rows)}</b>.")
        lines.append(f"• Всего подписчиков на группы: <b>{total_users}</b> (Личных: {total_personal}, Бесед/чатов: {total_chats}).")
        lines.append("───────────────────────────")
        lines.append("<b>Список групп:</b>")
        for index, row in enumerate(rows, start=1):
            g_name = escape(str(row["group_name"]))
            u_count = int(row["users_count"])
            p_count = int(row.get("personal_count", 0))
            c_count = int(row.get("chat_count", 0))
            tg_c = int(row.get("tg_chat_count", 0))
            vk_c = int(row.get("vk_chat_count", 0))
            chat_info = f", Бесед: {c_count} [TG: {tg_c}, VK: {vk_c}]" if c_count > 0 else ""
            lines.append(
                f"{index}. <b>{g_name}</b> — <b>{u_count}</b> подп. (Личных: {p_count}{chat_info})."
            )
        return "\n".join(lines)

    async def refresh_all_active_sources() -> list[tuple[str, str, str]]:
        if schedule_jobs is not None:
            return await schedule_jobs.refresh_active_sources()
        sources = await db.get_active_sources()
        if not sources:
            return []

        rows: list[tuple[str, str, str]] = []
        for index, source in enumerate(sources):
            if index and source["source_type"] != "teacher":
                await asyncio.sleep(MANUAL_REFRESH_PAUSE_SECONDS)
            try:
                if source["source_type"] == "audience":
                    snapshot, snapshot_hash = await parser.parse_from_url(source["source_url"])
                elif source["source_type"] == "teacher":
                    snapshot = await resolve_teacher_snapshot(db, parser, str(source.get("source_title") or ""), str(source.get("source_url") or ""))
                    snapshot_hash = compute_snapshot_hash(snapshot)
                else:
                    snapshot, snapshot_hash = await parser.parse(source["schedule_id"])
            except Exception as exc:
                logger.warning("Admin refresh failed for source %s: %s", source["source_title"], exc)
                rows.append((source["source_title"], "-", f"ошибка: {exc}"))
                continue
            if not await save_admin_snapshot(db, source, snapshot, snapshot_hash, snapshot_type="current"):
                rows.append((source["source_title"], "-", "пустой ответ сайта пропущен"))
                continue
            rows.append((source["source_title"], snapshot.fetched_at.strftime("%Y-%m-%d %H:%M"), "перепарсено"))
        return rows

    async def save_baseline_for_all_active_sources() -> list[tuple[str, str, str]]:
        sources = await db.get_active_sources()
        if not sources:
            return []

        rows: list[tuple[str, str, str]] = []
        for index, source in enumerate(sources):
            if index and source["source_type"] != "teacher":
                await asyncio.sleep(MANUAL_REFRESH_PAUSE_SECONDS)
            try:
                if source["source_type"] == "audience":
                    snapshot, snapshot_hash = await parser.parse_from_url(source["source_url"])
                elif source["source_type"] == "teacher":
                    snapshot = await resolve_teacher_snapshot(db, parser, str(source.get("source_title") or ""), str(source.get("source_url") or ""))
                    snapshot_hash = compute_snapshot_hash(snapshot)
                else:
                    snapshot, snapshot_hash = await parser.parse(source["schedule_id"])
            except Exception as exc:
                logger.warning("Admin baseline save failed for source %s: %s", source["source_title"], exc)
                rows.append((source["source_title"], "-", f"ошибка: {exc}"))
                continue
            await db.save_snapshot(
                "daily_baseline",
                snapshot_hash,
                snapshot,
                source["schedule_id"],
                source["group_name"],
                source_type=source["source_type"],
                source_key=source["source_key"],
                source_title=source["source_title"],
                source_url=source["source_url"],
            )
            rows.append((source["source_title"], snapshot.fetched_at.strftime("%Y-%m-%d %H:%M"), "эталон сохранен"))
        return rows

    async def replace_context_message(
        bot: Bot,
        chat_id: int,
        context: str,
        text: str,
        reply_markup: InlineKeyboardMarkup | None = None,
        parse_mode: str | None = ParseMode.HTML,
    ) -> None:
        message_ids = context_messages[chat_id].get(context, [])
        if message_ids:
            try:
                await bot.edit_message_text(
                    chat_id=chat_id,
                    message_id=message_ids[0],
                    text=text,
                    reply_markup=reply_markup,
                    parse_mode=parse_mode,
                )
                for extra_id in message_ids[1:]:
                    await safe_delete_message(bot, chat_id, extra_id)
                context_messages[chat_id][context] = [message_ids[0]]
                return
            except TelegramForbiddenError:
                return
            except (TelegramBadRequest, TelegramNetworkError, TelegramRetryAfter, TelegramServerError):
                pass
        sent = await safe_send_message(bot, chat_id, text, reply_markup=reply_markup, parse_mode=parse_mode)
        context_messages[chat_id][context] = [sent.message_id] if sent is not None else message_ids

    async def send_new_context_message(
        bot: Bot,
        chat_id: int,
        context: str,
        text: str,
        reply_markup: InlineKeyboardMarkup | None = None,
        parse_mode: str | None = ParseMode.HTML,
    ) -> None:
        await clear_context_messages(bot, chat_id, context)
        sent = await safe_send_message(bot, chat_id, text, reply_markup=reply_markup, parse_mode=parse_mode)
        context_messages[chat_id][context] = [sent.message_id] if sent is not None else []

    async def safe_send_message(
        bot: Bot,
        chat_id: int,
        text: str,
        reply_markup: InlineKeyboardMarkup | None = None,
        parse_mode: str | None = ParseMode.HTML,
    ) -> Message | None:
        retries = telegram_retry_attempts(bot)
        for attempt in range(1, retries + 1):
            try:
                return await bot.send_message(chat_id, text, reply_markup=reply_markup, parse_mode=parse_mode)
            except TelegramBadRequest as exc:
                logger.warning("Telegram send_message rejected for chat %s: %s", chat_id, exc)
                return None
            except TelegramForbiddenError:
                return None
            except TelegramRetryAfter as exc:
                if attempt >= retries:
                    logger.warning("Telegram flood control for chat %s: %s", chat_id, exc)
                    return None
                await asyncio.sleep(max(0.0, float(exc.retry_after)) + 0.5)
            except (TelegramNetworkError, TelegramServerError) as exc:
                if attempt >= retries:
                    logger.warning("Telegram send_message failed for chat %s: %s", chat_id, exc)
                    return None
                await asyncio.sleep(0.5 * attempt)
        return None

    async def safe_delete_message(bot: Bot, chat_id: int, message_id: int) -> bool:
        retries = telegram_retry_attempts(bot)
        for attempt in range(1, retries + 1):
            try:
                await bot.delete_message(chat_id=chat_id, message_id=message_id)
                return True
            except (TelegramBadRequest, TelegramForbiddenError, TelegramRetryAfter):
                return False
            except (TelegramNetworkError, TelegramServerError) as exc:
                if attempt >= retries:
                    logger.warning(
                        "Telegram delete_message failed for chat %s message %s: %s",
                        chat_id,
                        message_id,
                        exc,
                    )
                    return False
                await asyncio.sleep(0.5 * attempt)
        return False

    async def clear_context_messages(bot: Bot, chat_id: int, context: str) -> None:
        for message_id in context_messages[chat_id].get(context, []):
            await safe_delete_message(bot, chat_id, message_id)
        context_messages[chat_id][context] = []

    async def try_delete_message(message: Message | None) -> None:
        if message is None:
            return
        retries = telegram_retry_attempts(getattr(message, "bot", None))
        for attempt in range(1, retries + 1):
            try:
                await message.delete()
                return
            except (TelegramBadRequest, TelegramForbiddenError, TelegramRetryAfter):
                return
            except (TelegramNetworkError, TelegramServerError):
                if attempt >= retries:
                    return
                await asyncio.sleep(0.5 * attempt)

    async def clear_context_messages_except(bot: Bot, chat_id: int, context: str, keep_message_id: int) -> None:
        kept_ids: list[int] = []
        for message_id in context_messages[chat_id].get(context, []):
            if message_id == keep_message_id:
                kept_ids.append(message_id)
                continue
            await safe_delete_message(bot, chat_id, message_id)
        context_messages[chat_id][context] = kept_ids
    def reset_user_input_states(user_id: int | None) -> None:
        """Сбрасывает все режимы ожидания ввода пользователя (/start, /cancel, «Назад»).

        Раньше сбрасывалась только часть: админ, нажавший /start посреди добавления пары
        или ожидания JSON, отправлял следующий обычный текст прямо в админский сценарий.
        """
        if user_id is None:
            return
        awaiting_history_input.pop(user_id, None)
        history_sessions.pop(user_id, None)
        for waiting in (
            awaiting_schedule_search,
            awaiting_audience_subscription_input,
            awaiting_admin_broadcast_text,
            awaiting_admin_user_search,
            awaiting_admin_lesson_input,
            awaiting_admin_lesson_delete_input,
            awaiting_admin_lesson_delete_one_input,
            awaiting_admin_import_lessons,
            awaiting_admin_ocr_photo,
            awaiting_admin_ocr_summary_photo,
            awaiting_admin_ocr_json,
            awaiting_custom_donate_stars,
            awaiting_custom_sticker,
            awaiting_bugreport,
            awaiting_feedback,
        ):
            waiting.discard(user_id)
        for drafts in (
            search_results,
            admin_broadcast_drafts,
            admin_lesson_drafts,
            admin_lesson_delete_drafts,
            admin_lesson_delete_one_drafts,
            admin_import_lessons_drafts,
            admin_user_search_state,
            user_report_drafts,
            awaiting_user_report,
        ):
            drafts.pop(user_id, None)
        for key in [key for key in teacher_choices if key[1] == user_id]:
            teacher_choices.pop(key, None)

    async def safe_callback_answer(callback: CallbackQuery, *args, **kwargs) -> None:
        callback_id = getattr(callback, "id", None)
        if callback_id is not None:
            if callback_id in answered_callback_ids:
                # На нажатие уже ответили (например, авто-ответ по таймеру) — второй ответ Telegram отклонит.
                return
            answered_callback_ids.add(callback_id)
        retries = telegram_retry_attempts(getattr(callback, "bot", None))
        for attempt in range(1, retries + 1):
            try:
                await callback.answer(*args, **kwargs)
                return
            except (TelegramBadRequest, TelegramForbiddenError, TelegramRetryAfter):
                return
            except (TelegramNetworkError, TelegramServerError):
                if attempt >= retries:
                    return
                await asyncio.sleep(0.5 * attempt)

    async def wait_callback_rate_limit(callback: CallbackQuery, cooldown: float = 0.8) -> None:
        user_id = callback.from_user.id
        if user_is_admin(user_id):
            return
        await wait_rate_limit_queue(callback_rate_limit, callback_rate_locks, user_id, cooldown)

    async def wait_message_rate_limit(user_id: int, cooldown: float = 0.8) -> None:
        if user_is_admin(user_id):
            return
        await wait_rate_limit_queue(message_rate_limit, message_rate_locks, user_id, cooldown)

    async def safe_edit_message_text(
        message: Message | None,
        text: str,
        reply_markup: InlineKeyboardMarkup | None = None,
        parse_mode: str | None = ParseMode.HTML,
    ) -> bool:
        if message is None:
            return False
        retries = telegram_retry_attempts(getattr(message, "bot", None))
        for attempt in range(1, retries + 1):
            try:
                await message.edit_text(text, reply_markup=reply_markup, parse_mode=parse_mode)
                return True
            except TelegramBadRequest as exc:
                return "message is not modified" in str(exc).lower()
            except TelegramForbiddenError:
                return False
            except TelegramRetryAfter as exc:
                if attempt >= retries:
                    return False
                await asyncio.sleep(max(0.0, float(exc.retry_after)) + 0.5)
            except (TelegramNetworkError, TelegramServerError):
                if attempt >= retries:
                    return False
                await asyncio.sleep(0.5 * attempt)
        return False

    async def notify_user_about_error(bot: Bot, chat_id: int, error: BaseException) -> None:
        try:
            await bot.send_message(chat_id, USER_ERROR_HTML)
        except Exception as exc:
            logger.warning("Не удалось сообщить пользователю %s об ошибке: %s", chat_id, exc)

    async def notify_admin_about_error(
        platform: str,
        user_id: int | None,
        chat_id: int | None,
        error: BaseException,
        update_summary: str | None = None,
    ) -> None:
        username = None
        try:
            db_user = await db.get_user(platform, user_id) if user_id is not None else None
            username = db_user.username if db_user else None
        except Exception:
            logger.warning("Не удалось прочитать пользователя %s для отчёта об ошибке.", user_id)
        details = [
            ("Пользователь", format_user_profile_link(platform, user_id, username, html=False)),
            ("Чат", str(chat_id) if chat_id is not None else "неизвестно"),
        ]
        if update_summary:
            details.append(("Действие", update_summary[:200]))
        await reporter.report_exception(f"{'Telegram' if platform == 'telegram' else platform}-бот", error, details=details)

    def extract_error_context(event: ErrorEvent) -> tuple[int | None, int | None]:
        update = event.update
        if update.message is not None:
            return update.message.from_user.id if update.message.from_user else None, update.message.chat.id
        if update.callback_query is not None:
            callback = update.callback_query
            return callback.from_user.id if callback.from_user else None, callback.message.chat.id if callback.message else None
        return None, None

    async def prompt_group_selection(bot: Bot, chat_id: int, error_text: str | None = None) -> None:
        await send_new_context_message(
            bot,
            chat_id,
            "group_select",
            "\n".join(
                [
                    "<b>Укажи свою группу</b>",
                    "",
                    "Напиши группу в таком же формате, как и на сайте.",
                    "Например: <b>ИСП-25-1</b> или <b>МТО-25</b>",
                    "",
                    "Регистр не важен.",
                    *([ "", error_text ] if error_text else []),
                ]
            ),
        )

    async def prompt_audience_selection(bot: Bot, chat_id: int, user_id: int, error_text: str | None = None) -> None:
        awaiting_audience_subscription_input.add(user_id)
        lines = [
            "<b>Укажи кабинет</b>",
            "",
            "Напиши кабинет точно в таком же формате, как на сайте расписания.",
            "Например: <b>312</b>, <b>305/2</b>, <b>508/2М</b> или <b>с-з</b>.",
            "",
            "Эта подписка работает вместе с преподавателем и помогает быстрее замечать изменения по кабинету.",
        ]
        if error_text:
            lines.extend(["", error_text])
        await send_new_context_message(bot, chat_id, "settings", "\n".join(lines))

    async def ensure_group_selected(bot: Bot, chat_id: int, user_id: int | None) -> bool:
        user = await get_user_record(user_id)
        if user is not None and user.subscription_key and user.subscription_title:
            return True
        await prompt_group_selection(bot, chat_id)
        return False

    async def prompt_schedule_search(bot: Bot, chat_id: int, user_id: int, error_text: str | None = None) -> None:
        teacher_choices.pop((chat_id, user_id), None)
        awaiting_schedule_search.add(user_id)
        await send_new_context_message(
            bot,
            chat_id,
            "schedule",
            format_search_prompt(error_text),
            reply_markup=InlineKeyboardMarkup(inline_keyboard=[[InlineKeyboardButton(text="Назад", callback_data="menu:start")]]),
        )

    async def show_teacher_choices(bot: Bot, chat_id: int, user_id: int, page: int = 0) -> None:
        token, _, targets = teacher_choices[(chat_id, user_id)]
        start = page * 8
        rows = [
            [InlineKeyboardButton(text=search_choice_label(target, targets), callback_data=f"teacher:pick:{token}:{index}")]
            for index, target in enumerate(targets[start:start + 8], start=start)
        ]
        navigation = []
        if page > 0:
            navigation.append(InlineKeyboardButton(text="Предыдущая страница", callback_data=f"teacher:page:{token}:{page - 1}"))
        if start + 8 < len(targets):
            navigation.append(InlineKeyboardButton(text="Следующая страница", callback_data=f"teacher:page:{token}:{page + 1}"))
        if navigation:
            rows.append(navigation)
        rows.append([InlineKeyboardButton(text="Назад", callback_data="menu:start")])
        prompt = ("Нашлось несколько аудиторий. Выбери нужную кнопку или уточни запрос."
                  if targets[0].kind == "audience"
                  else "Нашлось несколько преподавателей. Какой именно нужен?\nВыбери преподавателя кнопкой или уточни запрос.")
        await send_new_context_message(
            bot, chat_id, "schedule", prompt,
            reply_markup=InlineKeyboardMarkup(inline_keyboard=rows),
        )

    @dispatcher.callback_query(F.data.startswith("teacher:"))
    async def handle_teacher_choice(callback: CallbackQuery) -> None:
        await wait_callback_rate_limit(callback)
        await register_callback_user(callback)
        if callback.message is None:
            await safe_callback_answer(callback)
            return
        chat_id = callback.message.chat.id
        key = (chat_id, callback.from_user.id)
        choice = teacher_choices.get(key)
        parts = (callback.data or "").split(":")
        if choice is None or len(parts) != 4 or choice[0] != parts[2] or not parts[3].isdigit():
            await safe_callback_answer(callback, "Этот выбор устарел. Введи запрос заново.", show_alert=True)
            return
        _, action, targets = choice
        index = int(parts[3])
        if parts[1] == "page" and index * 8 < len(targets):
            await show_teacher_choices(callback.bot, chat_id, callback.from_user.id, index)
        elif parts[1] == "pick" and index < len(targets):
            target = targets[index]
            teacher_choices.pop(key, None)
            if action == "search":
                await perform_schedule_search(callback.bot, chat_id, callback.from_user.id, target.title, target=target)
            else:
                await handle_subscription_input(callback.bot, chat_id, callback.from_user.id, target.title, target=target)
        else:
            await safe_callback_answer(callback, "Этот выбор устарел. Введи запрос заново.", show_alert=True)
            return
        await safe_callback_answer(callback)

    async def perform_schedule_search(
        bot: Bot, chat_id: int, user_id: int, query: str, *, target: SearchTarget | None = None,
    ) -> bool:
        teacher_choices.pop((chat_id, user_id), None)
        if search_catalog is None:
            await bot.send_message(chat_id, "Поиск временно недоступен.")
            return False
        try:
            if target is None:
                targets = await search_catalog.find_all(query)
                if len(targets) > 1:
                    teacher_choices[(chat_id, user_id)] = (token_hex(4), "search", targets)
                    await show_teacher_choices(bot, chat_id, user_id)
                    return False
                target = targets[0] if targets else None
        except httpx.HTTPError:
            await send_new_context_message(
                bot,
                chat_id,
                "schedule",
                format_search_prompt("Сайт расписания временно недоступен. Попробуй еще раз через минуту."),
            )
            return False
        if target is None:
            await bot.send_message(chat_id, SEARCH_NOT_FOUND_TEXT)
            return False
        try:
            if target.kind == "teacher":
                content = snapshot_to_search_content(await resolve_teacher_snapshot(db, parser, target.title, target.url))
            elif target.kind == "group":
                content = await resolve_group_preview_content(db, parser, target.url)
            else:
                content = await resolve_audience_preview_content(db, parser, target.url)
        except httpx.HTTPError:
            await send_new_context_message(
                bot,
                chat_id,
                "schedule",
                format_search_prompt("Сайт расписания временно недоступен. Попробуй еще раз через минуту."),
            )
            return False
        snapshot = {
            "title": target.title,
            "kind": target.kind,
            "content": content,
        }
        search_results[user_id] = snapshot
        awaiting_schedule_search.discard(user_id)
        await send_new_context_message(
            bot,
            chat_id,
            "schedule",
            ScheduleFormatter.format_search_snapshot(target.title, snapshot["content"], html=True),
            reply_markup=build_search_result_keyboard(),
        )
        return True

    async def handle_group_input(bot: Bot, chat_id: int, user_id: int, raw_text: str) -> bool:
        return await handle_subscription_input(bot, chat_id, user_id, raw_text)

    async def build_welcome_text(user, is_editor: bool = False) -> str:
        lines = ["<b>Привет! Я бот расписания колледжа и университета</b>"]
        subscription_line = subscription_caption(
            user.subscription_type if user else None,
            user.subscription_title if user else None,
            user.audience_subscription_title if user else None,
        )
        if subscription_line:
            label, value = subscription_line.split(":", 1)
            value_lines = [part.strip() for part in value.strip().splitlines() if part.strip()]
            if value_lines:
                lines.extend(["", f"{escape(label)}: <b>{escape(value_lines[0])}</b>"])
                lines.extend(escape(part) for part in value_lines[1:])
            else:
                lines.extend(["", f"{escape(label)}: <b>-</b>"])
        if isinstance(getattr(user, "user_id", None), int) and university_subscription_url(user, parser):
            saved = await get_saved_snapshot(user.user_id)
            current = university_current_week(saved["content"]) if saved else None
            lines.append(f"Учимся по: <b>{university_week_name(current)}</b>")
            if is_university_group(user):
                lines.append(f"Подгруппа: <b>{personal_subgroup(user) or 'все'}</b>")
        if user and user.subscription_type == "teacher" and not user.audience_subscription_key:
            lines.extend(["", "Ниже можно быстро привязать кабинет, чтобы следить за обновлениями аудитории отдельно."])
        lines.extend(["", "/rasp — посмотреть расписание", "/settings — дополнительно"])
        return "\n".join(lines)

    async def format_subscription_settings_text(user_id: int) -> str:
        user = await db.get_user("telegram", user_id)
        notifications_enabled = user.homework_notifications_enabled if user else True
        lines = ["<b>Дополнительно</b>", ""]
        subscription_line = subscription_caption(
            user.subscription_type if user else None,
            user.subscription_title if user else None,
            user.audience_subscription_title if user else None,
        )
        if subscription_line:
            label, value = subscription_line.split(":", 1)
            value_lines = [part.strip() for part in value.strip().splitlines() if part.strip()]
            if value_lines:
                lines.append(f"{escape(label)}: <b>{escape(value_lines[0])}</b>")
                lines.extend(escape(part) for part in value_lines[1:])
            else:
                lines.append(f"{escape(label)}: <b>-</b>")
        else:
            lines.append("Подписка: <b>не выбрана</b>")
        lines.append(f"Уведомления: <b>{'включены' if notifications_enabled else 'выключены'}</b>")
        return "\n".join(lines)

    def format_project_about_text() -> str:
        return "\n".join(
            [
                "<b>О проекте</b>",
                "",
                "Бот сделан студентом ОИТ, группы ИСП-25-1, в качестве альтернативы официальному боту, который давно не работает. Я не сотрудник колледжа, а просто энтузиаст, который хочет помочь всем получать актуальную информацию о расписании и изменениях. Я не несу никакой ответственности за точность данных, так как получаю их с официального сайта, и не имею возможности оперативно исправлять ошибки в расписании. Если ты заметил неточности, пожалуйста, сообщи об этом администрации колледжа, чтобы они могли исправить информацию на сайте.",
                "",
                "Профиль: <a href=\"https://github.com/nekotyy\">тык</a>",
                "Проект: <a href=\"https://github.com/nekotyy/misis-rasp-bot\">тык</a>",
                "",
                "Если понравилось, поставь звездочку на GitHub",
            ]
        )

    async def build_subscription_settings_keyboard(user_id: int) -> InlineKeyboardMarkup:
        user = await db.get_user("telegram", user_id)
        notifications_enabled = user.homework_notifications_enabled if user else True
        rows: list[list[InlineKeyboardButton]] = [
            [InlineKeyboardButton(text="Пройденные пары", callback_data="settings:lesson_counters")],
            [InlineKeyboardButton(text="О проекте", callback_data="settings:about")],
            [
                InlineKeyboardButton(
                    text="Отключить уведомления" if notifications_enabled else "Включить уведомления",
                    callback_data="settings:toggle_notifications",
                )
            ]
        ]
        if user and user.subscription_type == "teacher":
            rows.append(
                [
                    InlineKeyboardButton(
                        text="Изменить кабинет" if user.audience_subscription_key else "Подписаться на кабинет",
                        callback_data="settings:audience_setup",
                    )
                ]
            )
            if user.audience_subscription_key:
                rows.append([InlineKeyboardButton(text="Убрать кабинет", callback_data="settings:audience_clear")])
        if user and user.subscription_key:
            rows.append([InlineKeyboardButton(text="Отписаться", callback_data="settings:clear_group")])
        app_url = os.getenv("MINIAPP_URL", getattr(settings, "miniapp_url", "https://miniapp.opk.nekoty.ru")).strip()
        rows.append([InlineKeyboardButton(text="Открыть Mini App", web_app=WebAppInfo(url=app_url))])
        rows.append([
            InlineKeyboardButton(text="Обратная связь", callback_data="settings:feedback"),
            InlineKeyboardButton(text="Поддержка", callback_data="settings:support"),
            InlineKeyboardButton(text="Сообщить о баге", callback_data="settings:bugreport"),
        ])
        rows.append([InlineKeyboardButton(text="Персонализация", callback_data="settings:personalization")])
        rows.append([InlineKeyboardButton(text="Помощь", callback_data="settings:help")])
        rows.append([InlineKeyboardButton(text="Назад", callback_data="menu:start")])
        return InlineKeyboardMarkup(inline_keyboard=rows)

    async def format_lesson_counters_text(user_id: int) -> str:
        if not settings.lesson_counters_enabled:
            return "Сейчас данный функционал глобально выключен."
        user = await db.get_user("telegram", user_id)
        if not user or user.subscription_type != "group" or user.schedule_id is None:
            return "Счетчики пар доступны после выбора группы."
        return await lesson_counter_service.format_counters_text(
            user.schedule_id,
            group_name=user.group_name,
            html=True,
        )

    async def handle_subscription_input(
        bot: Bot, chat_id: int, user_id: int, raw_text: str, *, target: SearchTarget | None = None,
    ) -> bool:
        teacher_choices.pop((chat_id, user_id), None)
        targets: list[SearchTarget] = []
        subscription_data, error_text = (
            (make_teacher_subscription(target), None)
            if target is not None else await resolve_subscription_input(raw_text, teacher_targets=targets)
        )
        if subscription_data is None:
            if len(targets) > 1:
                teacher_choices[(chat_id, user_id)] = (token_hex(4), "subscribe", targets)
                await show_teacher_choices(bot, chat_id, user_id)
                return False
            await prompt_group_selection(bot, chat_id, error_text)
            return False
        existing_user = await db.get_user("telegram", user_id)
        await db.set_user_subscription("telegram", user_id, **subscription_data)
        should_clear_audience = subscription_data.get("subscription_type") != "teacher"
        if (
            not should_clear_audience
            and existing_user is not None
            and (
                existing_user.subscription_type != "teacher"
                or existing_user.subscription_key != subscription_data.get("subscription_key")
            )
        ):
            should_clear_audience = True
        if should_clear_audience:
            await db.clear_user_audience_subscription("telegram", user_id)
        editor = await user_is_editor(user_id)
        user = await get_user_record(user_id)
        await clear_context_messages(bot, chat_id, "group_select")
        await send_new_context_message(
            bot,
            chat_id,
            "menu",
            await build_welcome_text(user, is_editor=editor),
            reply_markup=await build_start_keyboard(user_id),
        )
        return True

    async def send_schedule_menu(bot: Bot, chat_id: int) -> None:
        try:
            user = await db.get_user("telegram", chat_id)
            if user and user.custom_sticker_file_id:
                try:
                    await bot.send_sticker(chat_id=chat_id, sticker=user.custom_sticker_file_id)
                except Exception as exc:
                    logger.warning("Failed to send schedule menu custom sticker to %s: %s", chat_id, exc)
        except Exception as exc:
            logger.warning("Failed to fetch user for schedule menu sticker: %s", exc)

        await send_new_context_message(
            bot,
            chat_id,
            "schedule",
            "Выбери нужный вариант расписания.",
            reply_markup=SCHEDULE_KEYBOARD,
        )

    async def send_bells_schedule(bot: Bot, chat_id: int) -> None:
        await clear_context_messages(bot, chat_id, "schedule")
        message_ids: list[int] = []

        user = await get_user_record(chat_id)
        if university_subscription_url(user, parser):
            await send_new_context_message(bot, chat_id, "schedule", UNIVERSITY_BELLS_HTML, reply_markup=SCHEDULE_KEYBOARD)
            return

        weekday_message = await safe_send_message(bot, chat_id, WEEKDAY_BELLS_TEXT)
        if weekday_message is not None:
            message_ids.append(weekday_message.message_id)

        saturday_message = await safe_send_message(bot, chat_id, SATURDAY_BELLS_TEXT)
        if saturday_message is not None:
            message_ids.append(saturday_message.message_id)

        prompt_message = await safe_send_message(
            bot,
            chat_id,
            "Выбери нужный вариант расписания.",
            reply_markup=SCHEDULE_KEYBOARD,
        )
        if prompt_message is not None:
            message_ids.append(prompt_message.message_id)

        context_messages[chat_id]["schedule"] = message_ids

    async def show_history(bot: Bot, chat_id: int, user_id: int) -> None:
        session = history_sessions.get(user_id)
        if not session:
            awaiting_history_input[user_id] = "group"
            await send_new_context_message(bot, chat_id, "schedule", "Введи название группы для поиска истории.",
                                           reply_markup=InlineKeyboardMarkup(inline_keyboard=[[InlineKeyboardButton(text="Назад", callback_data="history:back")]]))
            return
        today = today_in_timezone(settings.app_timezone)
        text, previous, following = await history_week(
            ScheduleDayArchive(db.path), session["key"], session["title"], session["monday"], today, html=True
        )
        navigation = []
        if previous:
            navigation.append(InlineKeyboardButton(text="Предыдущая неделя", callback_data="history:prev"))
        if following:
            navigation.append(InlineKeyboardButton(text="Следующая неделя", callback_data="history:next"))
        rows = ([navigation] if navigation else []) + [
            [InlineKeyboardButton(text="Выбрать дату", callback_data="history:date"),
             InlineKeyboardButton(text="Другая группа", callback_data="history:group")],
            [InlineKeyboardButton(text="Назад к расписанию", callback_data="history:back")],
        ]
        await clear_context_messages(bot, chat_id, "schedule")
        chunks = split_vk_text(text, TELEGRAM_MESSAGE_LIMIT)
        sent_ids = []
        for index, chunk in enumerate(chunks):
            sent = await safe_send_message(
                bot,
                chat_id,
                chunk,
                parse_mode=ParseMode.HTML,
                reply_markup=InlineKeyboardMarkup(inline_keyboard=rows) if index == len(chunks) - 1 else None,
            )
            if sent is not None:
                sent_ids.append(sent.message_id)
        context_messages[chat_id]["schedule"] = sent_ids

    async def send_schedule_response(bot: Bot, chat_id: int, user_id: int, action: str) -> None:
        if action == "history":
            reset_user_input_states(user_id)
            user = await get_user_record(user_id)
            if user and user.subscription_type in {"group", "teacher"} and user.subscription_key:
                title = user.subscription_title or user.group_name or ("Преподаватель" if user.subscription_type == "teacher" else "Группа")
                history_sessions[user_id] = {"key": user.subscription_key, "title": title,
                                             "monday": week_start(today_in_timezone(settings.app_timezone))}
            await show_history(bot, chat_id, user_id)
            return
        awaiting_history_input.pop(user_id, None)
        history_sessions.pop(user_id, None)
        if action == "find":
            await prompt_schedule_search(bot, chat_id, user_id)
            return

        if action == "bells":
            await send_bells_schedule(bot, chat_id)
            return

        user = await get_user_record(user_id)
        university_url = university_subscription_url(user, parser)
        if action.startswith("week:"):
            try:
                _, date_iso, raw_variant = action.split(":")
                variant = int(raw_variant)
                if not university_url or variant not in (0, 1, 2):
                    raise ValueError("Недоступный вариант расписания")
                day = await university_day_variant(parser, university_url, date_iso, variant)
                text = ScheduleFormatter.format_day_card(day, date_iso, subgroup=personal_subgroup(user)) if day else "На эту дату нет данных."
            except (ValueError, httpx.HTTPError):
                await send_new_context_message(bot, chat_id, "schedule", "Не удалось загрузить вариант расписания. Попробуй позже.",
                                               reply_markup=SCHEDULE_KEYBOARD)
                return
            await send_new_context_message(bot, chat_id, "schedule", text, reply_markup=university_schedule_keyboard(date_iso))
            return

        snapshot_row = await get_saved_snapshot(user_id)
        if snapshot_row is None:
            await send_new_context_message(
                bot,
                chat_id,
                "schedule",
                "Не удалось получить расписание для твоей группы.",
                reply_markup=SCHEDULE_KEYBOARD,
            )
            return

        if action == "today":
            day = get_day_by_offset_from_content(snapshot_row["content"], 0)
            text = ScheduleFormatter.format_day_card(day, "сегодня", subgroup=personal_subgroup(user)) if day else empty_day_text("сегодня")
        elif action == "tomorrow":
            day = get_day_by_offset_from_content(snapshot_row["content"], 1)
            text = ScheduleFormatter.format_day_card(day, "завтра", subgroup=personal_subgroup(user)) if day else empty_day_text("завтра")
        elif action == "day_after":
            day = get_day_by_offset_from_content(snapshot_row["content"], 2)
            text = ScheduleFormatter.format_day_card(day, "2 дня", subgroup=personal_subgroup(user)) if day else empty_day_text("2 дня")
        else:
            await send_schedule_menu(bot, chat_id)
            return
        keyboard = SCHEDULE_KEYBOARD
        if university_url:
            offset = {"today": 0, "tomorrow": 1, "day_after": 2}[action]
            date_iso = (datetime.now().date() + timedelta(days=offset)).isoformat()
            keyboard = university_schedule_keyboard(date_iso)
        await send_new_context_message(
            bot,
            chat_id,
            "schedule",
            text,
            reply_markup=keyboard,
        )
    @dispatcher.message(CommandStart())
    async def handle_start(message: Message) -> None:
        await register_message_user(message)
        if message.chat.type in GROUP_CHAT_TYPES:
            await register_group_chat(message)
            await message.bot.send_message(
                message.chat.id,
                "Бот добавлен в группу.\n\n"
                "Для настройки уведомлений используй:\n"
                "/group_setup\n"
                "или\n"
                "/group_set ИСП-25-1\n\n"
                "Текущий статус: /group_status",
            )
            return
        reset_user_input_states(message.from_user.id if message.from_user else None)
        user = await get_user_record(message.from_user.id if message.from_user else None)
        if user is None or not user.subscription_key or not user.subscription_title:
            await prompt_group_selection(message.bot, message.chat.id)
            return
        editor = await user_is_editor(message.from_user.id if message.from_user else None)
        await send_new_context_message(
            message.bot,
            message.chat.id,
            "menu",
            await build_welcome_text(user, is_editor=editor),
            reply_markup=await build_start_keyboard(message.from_user.id if message.from_user else None),
        )

    async def send_reply(message: Message, text: str, reply_markup: InlineKeyboardMarkup | None = None) -> Message | None:
        return await safe_send_message(message.bot, message.chat.id, text, reply_markup=reply_markup)

    async def send_stars_invoice(bot_inst: Bot, chat_id: int, user_id: int, stars: int) -> None:
        prices = [LabeledPrice(label="Пожертвование", amount=stars)]
        await bot_inst.send_invoice(
            chat_id=chat_id,
            title="Поддержка проекта",
            description=f"Пожертвование {stars} звезд на развитие и поддержку работы бота.",
            payload=f"star_donate:{user_id}:{stars}",
            provider_token="",
            currency="XTR",
            prices=prices,
        )

    @dispatcher.message(F.sticker)
    async def handle_sticker_message(message: Message) -> None:
        if message.from_user is None or message.sticker is None:
            return
        if message.from_user.id in awaiting_custom_sticker:
            awaiting_custom_sticker.discard(message.from_user.id)
            sticker_id = message.sticker.file_id
            await db.set_user_custom_sticker("telegram", message.from_user.id, sticker_id)
            await send_new_context_message(
                message.bot,
                message.chat.id,
                "settings",
                await format_personalization_settings_text(message.from_user.id, db),
                reply_markup=await build_personalization_keyboard(message.from_user.id, db),
            )
        else:
            await forward_unhandled_message(message)

    @dispatcher.message(Command("donate"))
    async def handle_donate_command(message: Message) -> None:
        await register_message_user(message)
        if message.chat.type in GROUP_CHAT_TYPES:
            await send_reply(message, "Команда /donate доступна только в личных сообщениях с ботом.")
            return
        if message.from_user:
            awaiting_custom_donate_stars.discard(message.from_user.id)
        prompt_text = (
            f"{STAR_ICON} <b>Развитие бота расписания</b>\n\n"
            "Бот работает 24/7, ежедневно обрабатывает тысячи запросов и мгновенно оповещает об изменениях в парах.\n"
            "Поддерживая проект Telegram Звёздами (Stars), ты помогаешь оплачивать хостинг и ускорять разработку новых возможностей.\n"
            "Любая поддержка помогает проекту расти и оставаться бесплатным для всех студентов.\n\n"
            "Выбери количество звёзд ниже или отправь своё число в чат:"
        )
        await send_new_context_message(
            message.bot,
            message.chat.id,
            "donate",
            prompt_text,
            reply_markup=DONATE_KEYBOARD,
        )

    @dispatcher.message(Command("cleandb"))
    async def handle_cleandb_command(message: Message) -> None:
        await register_message_user(message)
        # Очистка БД — только полному админу, как и одноимённая кнопка в админке.
        if message.from_user is None or not user_is_full_admin(message.from_user.id):
            return

        await send_reply(
            message,
            "<b>Запущена принудительная очистка базы данных через RabbitMQ...</b>\n\n"
            "После завершения очистки служебный отчёт будет выслан администраторам.",
        )
        if schedule_jobs is not None:
            await schedule_jobs.enqueue_or_run_db_cleanup()

    @dispatcher.message(Command("dnremove"))
    async def handle_dnremove_command(message: Message) -> None:
        await register_message_user(message)
        # Возврат платежей — только полному админу: ограниченный админ не должен двигать деньги.
        if message.from_user is None or not user_is_full_admin(message.from_user.id):
            return

        args = (message.text or "").strip().split()
        if len(args) < 2:
            await send_reply(
                message,
                "Использование:\n"
                "<code>/dnremove &lt;id_операции_или_charge_id&gt;</code>\n\n"
                "Пример: <code>/dnremove 1</code> или <code>/dnremove stx1gY...</code>",
            )
            return

        query = args[1].strip()
        donation = await db.get_star_donation(query)

        if donation:
            if donation["refunded"]:
                await send_reply(
                    message,
                    f"Пожертвование <b>#{donation['id']}</b> ({donation['stars']} {STAR_ICON}) уже было возвращено ранее.",
                )
                return

            try:
                await message.bot.refund_star_payment(
                    user_id=donation["user_id"],
                    telegram_payment_charge_id=donation["charge_id"],
                )
            except Exception as exc:
                logger.error("Failed to refund star payment %s: %s", donation["id"], exc)
                await send_reply(message, f"Ошибка при возврате средств в Telegram API:\n<code>{escape(str(exc))}</code>")
                return

            await db.refund_star_donation(donation["id"])

            user_id = donation["user_id"]
            stars = donation["stars"]
            await send_reply(
                message,
                f"<b>Возврат выполнен.</b>\n\n"
                f"Средства за пожертвование <b>#{donation['id']}</b> ({stars} {STAR_ICON}) успешно возвращены пользователю <code>{user_id}</code>.",
            )

            try:
                user_notify_msg = (
                    f"<b>Возврат средств</b>\n\n"
                    f"Средства за пожертвование #{donation['id']} ({stars} {STAR_ICON}) были возвращены администратором на ваш баланс Telegram Stars."
                )
                await message.bot.send_message(user_id, user_notify_msg)
            except Exception as exc:
                logger.warning("Failed to notify user about star refund: %s", exc)
            return

        # Direct refund fallback if user provided charge_id and user_id explicitly
        if len(args) >= 3 and args[2].isdigit():
            target_user_id = int(args[2])
            charge_id = query
            try:
                await message.bot.refund_star_payment(
                    user_id=target_user_id,
                    telegram_payment_charge_id=charge_id,
                )
                await send_reply(
                    message,
                    f"<b>Прямой возврат выполнен.</b>\n\n"
                    f"Запрос на возврат для Charge ID <code>{charge_id}</code> пользователю <code>{target_user_id}</code> отправлен.",
                )
            except Exception as exc:
                await send_reply(message, f"Ошибка прямого возврата:\n<code>{escape(str(exc))}</code>")
            return

        await send_reply(
            message,
            f"Пожертвование с ID или Charge ID <code>{escape(query)}</code> не найдено в базе.\n\n"
            "Если нужно сделать прямой возврат вне базы, укажи User ID вторым параметром:\n"
            "<code>/dnremove &lt;charge_id&gt; &lt;user_id&gt;</code>",
        )

    @dispatcher.pre_checkout_query()
    async def process_pre_checkout(pre_checkout_query: PreCheckoutQuery) -> None:
        await pre_checkout_query.answer(ok=True)

    @dispatcher.message(F.successful_payment)
    async def process_successful_payment(message: Message) -> None:
        if message.successful_payment is None or message.from_user is None:
            return
        payment = message.successful_payment
        stars = payment.total_amount
        charge_id = payment.telegram_payment_charge_id
        user_id = message.from_user.id
        username = message.from_user.username
        full_name = message.from_user.full_name or ""

        donation_id = await db.record_star_donation(
            user_id=user_id,
            username=username,
            full_name=full_name,
            stars=stars,
            charge_id=charge_id,
        )

        thank_you_msg = (
            f"<b>Спасибо за вашу поддержку!</b>\n\n"
            f"Вы пожертвовали <b>{stars} {STAR_ICON}</b>. Благодаря вашей помощи проект становится лучше и продолжает работать 24/7."
        )
        await send_reply(message, thank_you_msg)

        if settings.admin_telegram_id:
            user_info = format_user_profile_link("telegram", user_id, username, html=True)
            now_str = datetime.now().strftime("%d.%m.%Y %H:%M:%S")
            admin_msg = (
                f"{STAR_ICON} <b>Новое пожертвование (Stars)!</b>\n\n"
                f"<b>Отправитель:</b> {user_info}\n"
                f"<b>Количество:</b> {stars} {STAR_ICON}\n"
                f"<b>Дата и время:</b> {now_str}\n"
                f"<b>ID операции:</b> <code>#{donation_id}</code>\n"
                f"<b>Telegram Charge ID:</b> <code>{charge_id}</code>\n\n"
                f"Для возврата средств скопируй команду:\n"
                f"<code>/dnremove {donation_id}</code>\n"
                f"или по Charge ID:\n"
                f"<code>/dnremove {charge_id}</code>"
            )
            try:
                await message.bot.send_message(settings.admin_telegram_id, admin_msg)
            except Exception as exc:
                logger.warning("Failed to send admin donation notification: %s", exc)

    @dispatcher.message(Command("settings"))
    async def handle_settings_command(message: Message) -> None:
        await register_message_user(message)
        if message.chat.type != "private":
            return
        if message.from_user is None:
            return
        await send_new_context_message(
            message.bot,
            message.chat.id,
            "settings",
            await format_subscription_settings_text(message.from_user.id),
            reply_markup=await build_subscription_settings_keyboard(message.from_user.id),
        )

    @dispatcher.message(Command("rasp"))
    async def handle_rasp_command(message: Message) -> None:
        await register_message_user(message)
        if message.chat.type != "private":
            return
        if not await ensure_group_selected(message.bot, message.chat.id, message.from_user.id if message.from_user else None):
            return
        await send_new_context_message(
            message.bot,
            message.chat.id,
            "schedule",
            "Выбери нужный вариант расписания.",
            reply_markup=SCHEDULE_KEYBOARD,
        )
    @dispatcher.message(Command("cancel"))
    async def handle_cancel_command(message: Message) -> None:
        await register_message_user(message)
        if message.chat.type != "private":
            return
        reset_user_input_states(message.from_user.id if message.from_user else None)
        await clear_context_messages(message.bot, message.chat.id, "dz")
        await clear_context_messages(message.bot, message.chat.id, "admin_broadcast")
        await clear_context_messages(message.bot, message.chat.id, "admin_lesson")
        await clear_context_messages(message.bot, message.chat.id, "donate")
        await send_new_context_message(
            message.bot,
            message.chat.id,
            "menu",
            await build_welcome_text(
                await get_user_record(message.from_user.id if message.from_user else None),
                is_editor=await user_is_editor(message.from_user.id if message.from_user else None),
            ),
            reply_markup=await build_start_keyboard(message.from_user.id if message.from_user else None),
        )

    def build_report_confirm_keyboard() -> InlineKeyboardMarkup:
        return InlineKeyboardMarkup(
            inline_keyboard=[
                [
                    InlineKeyboardButton(text="Отправить", callback_data="report:confirm"),
                    InlineKeyboardButton(text="Отмена", callback_data="report:cancel"),
                ]
            ]
        )

    async def prompt_user_report(bot: Bot, chat_id: int, user_id: int, report_type: str) -> None:
        awaiting_user_report[user_id] = report_type
        awaiting_bugreport.discard(user_id)
        awaiting_feedback.discard(user_id)
        type_titles = {
            "bugreport": "Сообщение об ошибке (баг-репорт)",
            "feedback": "Обратная связь разработчику",
            "support": "Запрос в службу поддержки",
        }
        type_prompts = {
            "bugreport": "Опишите проблему, с которой вы столкнулись (какая группа/преподаватель, что отображается неверно или не работает).\n\nОтправьте текст сообщения следующим сообщением:",
            "feedback": "Напишите ваше сообщение, отзыв или предложение разработчикам.\n\nОтправьте текст сообщения следующим сообщением:",
            "support": "Опишите ваш вопрос или сложность в работе с ботом. Администратор ответит вам прямо в этот диалог.\n\nОтправьте текст сообщения следующим сообщением:",
        }
        cancel_kb = InlineKeyboardMarkup(inline_keyboard=[
            [InlineKeyboardButton(text="Отмена", callback_data="report:cancel")]
        ])
        title = type_titles.get(report_type, "Обращение")
        prompt = type_prompts.get(report_type, "Отправьте текст сообщения следующим сообщением:")
        await bot.send_message(chat_id, f"<b>{title}</b>\n\n{prompt}", reply_markup=cancel_kb)

    async def show_report_draft_confirmation(msg: Message, user_id: int, report_type: str, text: str) -> None:
        user_report_drafts[user_id] = {"type": report_type, "text": text}
        awaiting_user_report.pop(user_id, None)
        awaiting_bugreport.discard(user_id)
        awaiting_feedback.discard(user_id)
        type_titles = {
            "bugreport": "Сообщение об ошибке (баг-репорт)",
            "feedback": "Обратная связь разработчику",
            "support": "Запрос в службу поддержки",
        }
        title = type_titles.get(report_type, "Обращение")
        preview = (
            "<b>Подтверждение отправки обращения</b>\n\n"
            f"<b>Тип:</b> {title}\n\n"
            f"<b>Текст обращения:</b>\n{escape(text)}\n\n"
            "Пожалуйста, проверьте текст и подтвердите отправку нажатием кнопки:"
        )
        await send_reply(msg, preview, reply_markup=build_report_confirm_keyboard())

    async def submit_user_report(msg: Message, report_type: str, report_text: str) -> None:
        user_id = msg.from_user.id if msg.from_user else msg.chat.id
        username = msg.from_user.username if msg.from_user else None
        full_name = msg.from_user.full_name if msg.from_user else ""
        user_display = f"{full_name} (@{username})" if username else (full_name or f"User {user_id}")
        fb_id = await db.create_feedback_message(
            platform="telegram",
            user_id=user_id,
            user_name=user_display,
            message_type=report_type,
            message_text=report_text,
        )
        if report_type == "bugreport":
            await send_reply(
                msg,
                f"<b>Баг-репорт #{fb_id} отправлен разработчикам!</b>\n\n"
                "Спасибо за помощь в улучшении сервиса расписания. Мы изучим проблему в ближайшее время.",
            )
        elif report_type == "support":
            await send_reply(
                msg,
                f"<b>Запрос в службу поддержки #{fb_id} отправлен!</b>\n\n"
                "Администратор ответит вам прямо в этот диалог.",
            )
        else:
            await send_reply(
                msg,
                f"<b>Сообщение обратной связи #{fb_id} передано администратору!</b>\n\n"
                "Как только поступит ответ, бот сразу пришлёт его вам в этот диалог.",
            )
        type_title = (
            "<b>Новый баг-репорт</b>" if report_type == "bugreport"
            else ("<b>Запрос в службу поддержки</b>" if report_type == "support" else "<b>Новое сообщение обратной связи</b>")
        )
        now_str = datetime.now().strftime("%d.%m.%Y %H:%M:%S")
        user_link = format_user_profile_link("telegram", user_id, username, html=True)
        admin_msg = (
            f"{type_title} [#{fb_id}]\n\n"
            f"<b>От:</b> {user_link} (ID: <code>{user_id}</code>, Telegram)\n"
            f"<b>Время:</b> {now_str}\n\n"
            f"<b>Текст:</b>\n{escape(report_text)}\n\n"
            "──────────────────\n"
            "<b>Чтобы ответить:</b>\n"
            "• Ответьте (Reply) на это сообщение\n"
            f"• Или командой: <code>/reply tg {user_id} &lt;текст ответа&gt;</code>"
        )
        for a_id in settings.admin_telegram_ids:
            try:
                sent = await msg.bot.send_message(a_id, admin_msg)
                admin_reply_contexts[sent.message_id] = ("telegram", user_id, fb_id)
            except Exception as exc:
                logger.warning("Не удалось уведомить админа TG %s: %s", a_id, exc)
        if broadcaster is not None and settings.admin_vk_id:
            vk_type = (
                "Новый баг-репорт" if report_type == "bugreport"
                else ("Запрос в поддержку" if report_type == "support" else "Новое сообщение обратной связи")
            )
            vk_note = (
                f"[{vk_type} #{fb_id}]\n"
                f"От: {user_display} (ID: {user_id}, Telegram)\n"
                f"Время: {now_str}\n\n"
                f"Текст:\n{report_text}\n\n"
                f"Ответить: /reply tg {user_id} <текст>"
            )
            with contextlib.suppress(Exception):
                await broadcaster.deliver(OutboundMessage(
                    platform="vk",
                    user_id=settings.admin_vk_id,
                    text=vk_note,
                    campaign_type="admin_notify",
                ))

    async def send_admin_reply_to_user(
        msg: Message,
        target_platform: str,
        target_user_id: int,
        reply_text: str,
        feedback_id: int | None = None,
    ) -> None:
        delivered = False
        if target_platform == "telegram":
            try:
                await msg.bot.send_message(
                    target_user_id,
                    f"<b>Ответ от администратора:</b>\n\n{escape(reply_text)}"
                )
                delivered = True
            except Exception as exc:
                logger.warning("Не удалось отправить ответ пользователю TG %s: %s", target_user_id, exc)
                await send_reply(msg, f"Ошибка отправки пользователю Telegram {target_user_id}: {exc}")
                return
        elif target_platform == "vk":
            if broadcaster is not None:
                try:
                    await broadcaster.deliver(OutboundMessage(
                        platform="vk",
                        user_id=target_user_id,
                        text=f"Ответ от администратора:\n\n{reply_text}",
                        campaign_type="feedback_reply",
                    ))
                    delivered = True
                except Exception as exc:
                    logger.warning("Не удалось отправить ответ пользователю VK %s: %s", target_user_id, exc)
                    await send_reply(msg, f"Ошибка отправки пользователю VK {target_user_id}: {exc}")
                    return
            else:
                await send_reply(msg, "Доставка в VK недоступна (отсутствует broadcaster).")
                return
        if delivered:
            if feedback_id:
                await db.answer_feedback_message(feedback_id, reply_text)
            else:
                latest = await db.get_latest_open_feedback(target_platform, target_user_id)
                if latest:
                    await db.answer_feedback_message(latest["id"], reply_text)
            await send_reply(msg, f"Ответ успешно отправлен пользователю <code>{target_user_id}</code> ({target_platform})!")

    @dispatcher.message(Command("miniapp_stats"))
    @dispatcher.message(Command("app_stats"))
    async def handle_miniapp_stats_command(message: Message) -> None:
        await register_message_user(message)
        if message.from_user is None or not user_is_admin(message.from_user.id):
            return
        text = format_miniapp_stats_report(await collect_miniapp_stats(db), html=True)
        await send_reply(message, text)

    @dispatcher.message(Command("app"))
    async def handle_app_command(message: Message) -> None:
        await register_message_user(message)
        app_url = os.getenv("MINIAPP_URL", getattr(settings, "miniapp_url", "https://miniapp.opk.nekoty.ru")).strip()
        text = (
            "<b>Расписание пар ОПК</b>\n\n"
            "Интерактивное приложение с расписанием пар и историей изменений доступно прямо внутри Telegram."
        )
        keyboard = InlineKeyboardMarkup(
            inline_keyboard=[
                [InlineKeyboardButton(text="Открыть расписание", web_app=WebAppInfo(url=app_url))],
            ]
        )
        await send_reply(message, text, reply_markup=keyboard)

    @dispatcher.message(Command("bugreport"))
    async def handle_bugreport_command(message: Message) -> None:
        await register_message_user(message)
        if message.from_user is None:
            return
        parts = message.text.split(maxsplit=1) if message.text else []
        report_text = parts[1].strip() if len(parts) > 1 else ""
        if report_text:
            await show_report_draft_confirmation(message, message.from_user.id, "bugreport", report_text)
            return
        await prompt_user_report(message.bot, message.chat.id, message.from_user.id, "bugreport")

    @dispatcher.message(Command("feedback", "support"))
    async def handle_feedback_command(message: Message) -> None:
        await register_message_user(message)
        if message.from_user is None:
            return
        parts = message.text.split(maxsplit=1) if message.text else []
        cmd = parts[0].lstrip("/").split("@")[0].lower() if parts else "feedback"
        report_type = "support" if cmd == "support" else "feedback"
        fb_text = parts[1].strip() if len(parts) > 1 else ""
        if fb_text:
            await show_report_draft_confirmation(message, message.from_user.id, report_type, fb_text)
            return
        await prompt_user_report(message.bot, message.chat.id, message.from_user.id, report_type)

    @dispatcher.message(Command("reply"))
    async def handle_reply_command(message: Message) -> None:
        await register_message_user(message)
        if message.from_user is None or not user_is_admin(message.from_user.id):
            return
        parts = message.text.split(maxsplit=3) if message.text else []
        if len(parts) < 3:
            await send_reply(
                message,
                "<b>Использование команды ответа:</b>\n\n"
                "• <code>/reply tg &lt;user_id&gt; &lt;текст ответа&gt;</code>\n"
                "• <code>/reply vk &lt;user_id&gt; &lt;текст ответа&gt;</code>\n"
                "• <code>/reply &lt;номер_обращения_id&gt; &lt;текст ответа&gt;</code>\n\n"
                "<i>Либо просто ответьте (Reply) на сообщение уведомления от бота.</i>"
            )
            return
        target_platform = "telegram"
        target_user_id = None
        feedback_id = None
        reply_text = ""
        arg1 = parts[1].lower().lstrip("#")
        if arg1 in {"tg", "telegram"}:
            target_platform = "telegram"
            try:
                target_user_id = int(parts[2])
                reply_text = parts[3] if len(parts) > 3 else ""
            except ValueError:
                await send_reply(message, "Некорректный user_id.")
                return
        elif arg1 in {"vk"}:
            target_platform = "vk"
            try:
                target_user_id = int(parts[2])
                reply_text = parts[3] if len(parts) > 3 else ""
            except ValueError:
                await send_reply(message, "Некорректный user_id.")
                return
        elif arg1.isdigit():
            feedback_id = int(arg1)
            fb = await db.get_feedback_message(feedback_id)
            if fb:
                target_platform = fb["platform"]
                target_user_id = fb["user_id"]
                reply_text = message.text.split(maxsplit=2)[2] if len(parts) >= 3 else ""
            else:
                await send_reply(message, f"Обращение #{feedback_id} не найдено.")
                return
        else:
            try:
                target_user_id = int(arg1)
                reply_text = message.text.split(maxsplit=2)[2] if len(parts) >= 3 else ""
            except ValueError:
                await send_reply(message, "Некорректный формат команды /reply.")
                return
        if not reply_text:
            await send_reply(message, "Укажите текст ответа.")
            return
        await send_admin_reply_to_user(message, target_platform, target_user_id, reply_text, feedback_id)

    @dispatcher.callback_query(F.data.startswith("owner:reply:"))
    async def handle_owner_reply_callback(callback: CallbackQuery) -> None:
        if callback.from_user is None or not user_is_admin(callback.from_user.id):
            await safe_callback_answer(callback, "Недостаточно прав.", show_alert=True)
            return
        try:
            target_user_id = int(callback.data.rsplit(":", 1)[1])
        except (AttributeError, IndexError, ValueError):
            await safe_callback_answer(callback)
            return
        awaiting_owner_reply[callback.from_user.id] = ("telegram", target_user_id)
        await safe_callback_answer(callback, "Напиши ответ следующим сообщением.")
        if callback.message is not None:
            with contextlib.suppress(Exception):
                await callback.bot.send_message(
                    callback.from_user.id,
                    f"Ответ пользователю <code>{target_user_id}</code>.\n"
                    "Отправь текст одним сообщением или /cancel для отмены.",
                )

    @dispatcher.message(Command("admin"))
    async def handle_admin_command(message: Message) -> None:
        await register_message_user(message)
        if message.chat.type != "private":
            return
        if not user_is_admin(message.from_user.id if message.from_user else None):
            await send_new_context_message(message.bot, message.chat.id, "admin", "Команда доступна только администратору.")
            return
        if message.from_user is not None:
            awaiting_admin_broadcast_text.discard(message.from_user.id)
            admin_broadcast_drafts.pop(message.from_user.id, None)
        await clear_context_messages(message.bot, message.chat.id, "admin_broadcast")
        keyboard = ADMIN_KEYBOARD if user_is_full_admin(message.from_user.id) else ADMIN_KEYBOARD_LIMITED
        await send_new_context_message(message.bot, message.chat.id, "admin", format_admin_panel(), keyboard)

    @dispatcher.message(Command("ocr"))
    async def handle_ocr_command(message: Message) -> None:
        await register_message_user(message)
        if message.chat.type != "private":
            return
        if not user_is_full_admin(message.from_user.id if message.from_user else None):
            await send_new_context_message(message.bot, message.chat.id, "admin", "Команда доступна только администратору.")
            return
        await send_new_context_message(
            message.bot,
            message.chat.id,
            "admin_ocr",
            "<b>Импорт расписания с фото</b>\n\nВыбери режим:",
            reply_markup=ADMIN_OCR_MENU_KEYBOARD,
        )

    @dispatcher.message(Command("group_setup"))
    async def handle_group_setup_command(message: Message) -> None:
        await register_message_user(message)
        if message.chat.type not in GROUP_CHAT_TYPES:
            return
        await register_group_chat(message)
        if not await user_can_manage_group(message):
            await message.bot.send_message(message.chat.id, "Настройку может выполнять только администратор группы.")
            return
        awaiting_group_subscription_input.add(message.chat.id)
        await message.bot.send_message(
            message.chat.id,
            "<b>Настройка уведомлений группы</b>\n\n"
            "Отправь название группы (например, <b>ИСП-25-1</b>) "
            "или фамилию преподавателя.\n\n"
            "Либо используй команду: <b>/group_set ИСП-25-1</b>",
        )

    @dispatcher.message(Command("group_set"))
    async def handle_group_set_command(message: Message) -> None:
        await register_message_user(message)
        if message.chat.type not in GROUP_CHAT_TYPES:
            return
        await register_group_chat(message)
        if not await user_can_manage_group(message):
            await message.bot.send_message(message.chat.id, "Настройку может выполнять только администратор группы.")
            return
        raw_text = ""
        if message.text:
            parts = message.text.split(maxsplit=1)
            raw_text = parts[1].strip() if len(parts) > 1 else ""
        if not raw_text:
            await message.bot.send_message(message.chat.id, "Использование: /group_set ИСП-25-1")
            return
        subscription_data, error_text = await resolve_subscription_input(raw_text)
        if subscription_data is None:
            awaiting_group_subscription_input.add(message.chat.id)
            await message.bot.send_message(message.chat.id, error_text)
            return
        await db.set_user_subscription("telegram", message.chat.id, **subscription_data)
        awaiting_group_subscription_input.discard(message.chat.id)
        await message.bot.send_message(
            message.chat.id,
            "Подписка группы обновлена.\n\n"
            + format_group_subscription_status(
                subscription_data.get("subscription_type"),
                subscription_data.get("subscription_title"),
            ),
        )

    @dispatcher.message(Command("group_status"))
    async def handle_group_status_command(message: Message) -> None:
        await register_message_user(message)
        if message.chat.type not in GROUP_CHAT_TYPES:
            return
        await register_group_chat(message)
        group_record = await db.get_user("telegram", message.chat.id)
        await message.bot.send_message(
            message.chat.id,
            format_group_subscription_status(
                group_record.subscription_type if group_record else None,
                group_record.subscription_title if group_record else None,
            ),
        )

    @dispatcher.message(Command("group_clear"))
    async def handle_group_clear_command(message: Message) -> None:
        await register_message_user(message)
        if message.chat.type not in GROUP_CHAT_TYPES:
            return
        await register_group_chat(message)
        if not await user_can_manage_group(message):
            await message.bot.send_message(message.chat.id, "Отключить уведомления может только администратор группы.")
            return
        awaiting_group_subscription_input.discard(message.chat.id)
        await db.clear_user_subscription("telegram", message.chat.id)
        await message.bot.send_message(
            message.chat.id,
            "Подписка группы очищена. Уведомления об изменениях расписания в этот чат больше не отправляются.",
        )

    @dispatcher.callback_query(F.data == "menu:start")
    async def handle_menu_start(callback: CallbackQuery) -> None:
        await wait_callback_rate_limit(callback)
        await register_callback_user(callback)
        reset_user_input_states(callback.from_user.id)
        editor = await user_is_editor(callback.from_user.id)
        user = await get_user_record(callback.from_user.id)
        if callback.message is not None:
            await clear_context_messages(callback.bot, callback.message.chat.id, "admin_broadcast")
            await send_new_context_message(
                callback.bot,
                callback.message.chat.id,
                "menu",
                await build_welcome_text(user, is_editor=editor),
                reply_markup=await build_start_keyboard(callback.from_user.id),
            )
        await safe_callback_answer(callback)

    @dispatcher.callback_query((F.data == "menu:subgroup") | F.data.startswith("subgroup:"))
    async def handle_university_subgroup(callback: CallbackQuery) -> None:
        if callback.message is None or callback.message.chat.id != callback.from_user.id:
            await safe_callback_answer(callback, "Выбери подгруппу в личном чате с ботом.", show_alert=True)
            return
        await register_callback_user(callback)
        user = await get_user_record(callback.from_user.id)
        if not is_university_group(user):
            await safe_callback_answer(callback, "Сначала выбери свою группу университета.", show_alert=True)
            return
        saved = await get_saved_snapshot(user.user_id)
        options = available_subgroups(saved["content"]) if saved else []
        if callback.data == "menu:subgroup":
            rows = [[InlineKeyboardButton(text=f"{number} подгруппа", callback_data=f"subgroup:{user.schedule_id}:{number}")]
                    for number in options]
            rows.extend([[InlineKeyboardButton(text="Все подгруппы", callback_data=f"subgroup:{user.schedule_id}:all")],
                         [InlineKeyboardButton(text="Назад", callback_data="menu:start")]])
            prompt = ("<b>Твоя подгруппа</b>\n\nОбщие пары показываются всегда. Выбери свою подгруппу; "
                      "полное расписание всех подгрупп доступно через поиск.")
            if not options:
                prompt += "\n\nВ сохранённом расписании пока нет данных о подгруппах."
            await send_new_context_message(callback.bot, callback.message.chat.id, "menu", prompt,
                                           reply_markup=InlineKeyboardMarkup(inline_keyboard=rows))
        else:
            try:
                _, raw_group, raw_subgroup = callback.data.split(":")
                group = int(raw_group)
                selected = None if raw_subgroup == "all" else int(raw_subgroup)
                if group != user.schedule_id or (selected is not None and selected not in options):
                    raise ValueError("Устаревшая кнопка")
                if not await db.set_university_subgroup("telegram", user.user_id, group, selected):
                    raise ValueError("Подписка изменилась")
            except (ValueError, TypeError):
                await safe_callback_answer(callback, "Выбор устарел. Открой подгруппы заново.", show_alert=True)
                return
            updated = await get_user_record(user.user_id)
            await send_new_context_message(callback.bot, callback.message.chat.id, "menu", await build_welcome_text(updated),
                                           reply_markup=await build_start_keyboard(user.user_id))
        await safe_callback_answer(callback)

    @dispatcher.callback_query(F.data == "menu:settings")
    async def handle_menu_settings(callback: CallbackQuery) -> None:
        await wait_callback_rate_limit(callback)
        await register_callback_user(callback)
        if callback.message is None:
            await safe_callback_answer(callback)
            return
        settings_text = await format_subscription_settings_text(callback.from_user.id)
        settings_keyboard = await build_subscription_settings_keyboard(callback.from_user.id)
        if not await safe_edit_message_text(callback.message, settings_text, reply_markup=settings_keyboard):
            await replace_context_message(
                callback.bot,
                callback.message.chat.id,
                "settings",
                settings_text,
                reply_markup=settings_keyboard,
            )
        context_messages[callback.message.chat.id]["settings"] = [callback.message.message_id]
        await safe_callback_answer(callback)
    @dispatcher.callback_query(F.data == "start:rasp")
    async def handle_start_rasp(callback: CallbackQuery) -> None:
        await wait_callback_rate_limit(callback)
        await register_callback_user(callback)
        if not await ensure_group_selected(callback.bot, callback.from_user.id, callback.from_user.id):
            await safe_callback_answer(callback)
            return
        await send_schedule_menu(callback.bot, callback.from_user.id)
        await safe_callback_answer(callback)
    @dispatcher.callback_query(F.data.startswith("schedule:"))
    async def handle_schedule_callback(callback: CallbackQuery) -> None:
        await wait_callback_rate_limit(callback)
        await register_callback_user(callback)
        if callback.message is None:
            await safe_callback_answer(callback)
            return
        action = callback.data.split(":", 1)[1]
        await send_schedule_response(
            callback.bot,
            callback.message.chat.id,
            callback.from_user.id,
            action,
        )
        await safe_callback_answer(callback)
    @dispatcher.callback_query(F.data.startswith("history:"))
    async def handle_history_callback(callback: CallbackQuery) -> None:
        await wait_callback_rate_limit(callback)
        await register_callback_user(callback)
        if callback.message is None or callback.from_user is None:
            await safe_callback_answer(callback)
            return
        user_id, chat_id = callback.from_user.id, callback.message.chat.id
        action = callback.data.split(":", 1)[1]
        if action == "back":
            awaiting_history_input.pop(user_id, None)
            history_sessions.pop(user_id, None)
            await send_schedule_menu(callback.bot, chat_id)
        elif action == "date" and user_id not in history_sessions:
            await show_history(callback.bot, chat_id, user_id)
        elif action in {"group", "date"}:
            awaiting_schedule_search.discard(user_id)
            awaiting_history_input[user_id] = action
            prompt = "Введи название группы." if action == "group" else "Введи дату в формате ДД.ММ.ГГГГ."
            await send_new_context_message(callback.bot, chat_id, "schedule", prompt,
                                           reply_markup=InlineKeyboardMarkup(inline_keyboard=[[InlineKeyboardButton(text="Назад", callback_data="history:cancel")]]))
        elif action == "cancel":
            awaiting_history_input.pop(user_id, None)
            await show_history(callback.bot, chat_id, user_id)
        else:
            session = history_sessions.get(user_id)
            if session and action in {"prev", "next"}:
                session["monday"] += timedelta(days=-7 if action == "prev" else 7)
                try:
                    await show_history(callback.bot, chat_id, user_id)
                except ValueError:
                    session["monday"] -= timedelta(days=-7 if action == "prev" else 7)
                    await show_history(callback.bot, chat_id, user_id)
            else:
                await show_history(callback.bot, chat_id, user_id)
        await safe_callback_answer(callback)

    @dispatcher.callback_query(F.data.startswith("report:"))
    async def handle_report_callback(callback: CallbackQuery) -> None:
        await wait_callback_rate_limit(callback)
        await register_callback_user(callback)
        if callback.message is None or callback.from_user is None:
            await safe_callback_answer(callback)
            return
        action = callback.data.split(":", 1)[1]
        user_id = callback.from_user.id
        if action == "cancel":
            user_report_drafts.pop(user_id, None)
            awaiting_user_report.pop(user_id, None)
            awaiting_bugreport.discard(user_id)
            awaiting_feedback.discard(user_id)
            await safe_edit_message_text(
                callback.message,
                "Отправка обращения отменена.",
            )
            await safe_callback_answer(callback, "Отменено")
            return
        if action == "confirm":
            draft = user_report_drafts.pop(user_id, None)
            if not draft:
                await safe_callback_answer(callback, "Черновик обращения не найден", show_alert=True)
                return
            await submit_user_report(callback.message, draft["type"], draft["text"])
            type_title = (
                "Баг-репорт" if draft["type"] == "bugreport"
                else ("Запрос в службу поддержки" if draft["type"] == "support" else "Сообщение обратной связи")
            )
            await safe_edit_message_text(
                callback.message,
                f"<b>{type_title} успешно отправлен!</b>\n\nСпасибо за помощь в улучшении сервиса расписания.",
            )
            await safe_callback_answer(callback, "Отправлено!")
            return
        await safe_callback_answer(callback)

    @dispatcher.callback_query(F.data.startswith("settings:"))
    async def handle_settings_callback(callback: CallbackQuery) -> None:
        await wait_callback_rate_limit(callback)
        await register_callback_user(callback)
        if callback.message is None:
            await safe_callback_answer(callback)
            return
        action = callback.data.split(":", 1)[1]
        if action in {"bugreport", "feedback", "support"}:
            await prompt_user_report(callback.bot, callback.message.chat.id, callback.from_user.id, action)
            await safe_callback_answer(callback)
            return
        if action == "about":
            await safe_edit_message_text(
                callback.message,
                format_project_about_text(),
                reply_markup=await build_subscription_settings_keyboard(callback.from_user.id),
            )
            await safe_callback_answer(callback)
            return
        if action == "lesson_counters":
            await safe_edit_message_text(
                callback.message,
                await format_lesson_counters_text(callback.from_user.id),
                reply_markup=await build_subscription_settings_keyboard(callback.from_user.id),
            )
            await safe_callback_answer(callback)
            return
        if action == "toggle_notifications":
            user = await db.get_user("telegram", callback.from_user.id)
            enabled = not (user.homework_notifications_enabled if user else True)
            await db.set_notifications_enabled("telegram", callback.from_user.id, enabled)
            await safe_edit_message_text(
                callback.message,
                await format_subscription_settings_text(callback.from_user.id),
                reply_markup=await build_subscription_settings_keyboard(callback.from_user.id),
            )
            await safe_callback_answer(callback, "Уведомления обновлены")
            return
        if action == "audience_setup":
            user = await db.get_user("telegram", callback.from_user.id)
            if not user or user.subscription_type != "teacher":
                await safe_callback_answer(callback, "Эта настройка доступна после выбора преподавателя.", show_alert=True)
                return
            await prompt_audience_selection(callback.bot, callback.message.chat.id, callback.from_user.id)
            await safe_callback_answer(callback)
            return
        if action == "help":
            await safe_edit_message_text(
                callback.message,
                format_help_main_text(),
                reply_markup=build_help_main_keyboard(),
            )
            await safe_callback_answer(callback)
            return
        if action == "personalization":
            awaiting_custom_sticker.discard(callback.from_user.id)
            await safe_edit_message_text(
                callback.message,
                await format_personalization_settings_text(callback.from_user.id, db),
                reply_markup=await build_personalization_keyboard(callback.from_user.id, db),
            )
            await safe_callback_answer(callback)
            return

        if action == "pers_preview_sticker":
            user = await db.get_user("telegram", callback.from_user.id)
            if user and user.custom_sticker_file_id:
                try:
                    await callback.bot.send_sticker(chat_id=callback.message.chat.id, sticker=user.custom_sticker_file_id)
                except Exception as exc:
                    logger.warning("Failed to preview sticker for %s: %s", callback.from_user.id, exc)
                    await safe_callback_answer(callback, "Не удалось отправить стикер.", show_alert=True)
                    return
                await clear_context_messages(callback.bot, callback.message.chat.id, "settings")
                await send_new_context_message(
                    callback.bot,
                    callback.message.chat.id,
                    "settings",
                    await format_personalization_settings_text(callback.from_user.id, db),
                    reply_markup=await build_personalization_keyboard(callback.from_user.id, db),
                )
            await safe_callback_answer(callback)
            return

        if action == "pers_set_sticker":
            awaiting_custom_sticker.add(callback.from_user.id)
            await safe_edit_message_text(
                callback.message,
                "Пришли стикер, который будет высылаться перед уведомлениями и при вызове меню расписания:",
                reply_markup=InlineKeyboardMarkup(inline_keyboard=[[InlineKeyboardButton(text="Отмена", callback_data="settings:personalization")]]),
            )
            await safe_callback_answer(callback)
            return

        if action == "pers_clear_sticker":
            await db.clear_user_custom_sticker("telegram", callback.from_user.id)
            await safe_edit_message_text(
                callback.message,
                await format_personalization_settings_text(callback.from_user.id, db),
                reply_markup=await build_personalization_keyboard(callback.from_user.id, db),
            )
            await safe_callback_answer(callback, "Стикер сброшен")
            return

        if action == "audience_clear":
            await db.clear_user_audience_subscription("telegram", callback.from_user.id)
            await safe_edit_message_text(
                callback.message,
                await format_subscription_settings_text(callback.from_user.id),
                reply_markup=await build_subscription_settings_keyboard(callback.from_user.id),
            )
            await safe_callback_answer(callback, "Кабинет отвязан")
            return
        if action == "clear_group":
            await db.clear_user_subscription("telegram", callback.from_user.id)
            await safe_edit_message_text(
                callback.message,
                format_group_prompt("Ты отписался от своей группы. Выбери новую, когда захочешь."),
            )
            context_messages[callback.message.chat.id]["group_select"] = [callback.message.message_id]
            context_messages[callback.message.chat.id]["settings"] = []
            await safe_callback_answer(callback, "Группа сброшена")
            return

    @dispatcher.callback_query(F.data.startswith("help:"))
    async def handle_help_query(callback: CallbackQuery) -> None:
        await wait_callback_rate_limit(callback)
        await register_callback_user(callback)
        if callback.message is None:
            await safe_callback_answer(callback)
            return
        action = callback.data.split(":", 1)[1]
        back_kb = InlineKeyboardMarkup(inline_keyboard=[
            [InlineKeyboardButton(text="Назад в Wiki", callback_data="settings:help")]
        ])
        if action == "group_setup":
            await safe_edit_message_text(callback.message, format_help_group_setup_text(), reply_markup=back_kb)
        elif action in {"personal_setup", "search_setup"}:
            await safe_edit_message_text(callback.message, format_help_personal_setup_text(), reply_markup=back_kb)
        elif action == "notifications_setup":
            await safe_edit_message_text(callback.message, format_help_notifications_text(), reply_markup=back_kb)
        elif action == "personalization_setup":
            await safe_edit_message_text(callback.message, format_help_personalization_text(), reply_markup=back_kb)
        elif action == "commands_list":
            await safe_edit_message_text(callback.message, format_help_commands_text(), reply_markup=back_kb)
        await safe_callback_answer(callback)

    @dispatcher.my_chat_member()
    async def handle_bot_added_to_chat(event: ChatMemberUpdated) -> None:
        if (
            event.new_chat_member.status in {ChatMemberStatus.MEMBER, ChatMemberStatus.ADMINISTRATOR}
            and event.old_chat_member.status not in {ChatMemberStatus.MEMBER, ChatMemberStatus.ADMINISTRATOR}
        ):
            welcome_msg = (
                "<b>Инструкция по настройке бота в групповом чате</b>\n\n"
                "Бот успешно добавлен в ваш чат.\n\n"
                "Пошаговая настройка:\n"
                "1. Назначьте бота администратором чата (с правом отправки сообщений).\n"
                "2. Отправьте в этот чат команду <code>/startgroup</code> (или <code>/group</code>).\n"
                "3. Напишите название вашей учебной группы (например: <code>ИСП-25-1</code>).\n\n"
                "После выполнения настройки бот привяжет расписание и будет автоматически отправлять ежедневные обновления и изменения пар."
            )
            try:
                await event.bot.send_message(event.chat.id, welcome_msg)
            except Exception as exc:
                logger.warning("Failed to send welcome message to chat %s: %s", event.chat.id, exc)

    @dispatcher.message(F.text.func(is_group_setup_command))
    async def handle_startgroup_command(message: Message) -> None:
        await register_message_user(message)
        if message.chat.type == "private":
            me = await message.bot.get_me()
            bot_username = me.username or "bot"
            add_url = f"https://t.me/{bot_username}?startgroup=true"
            msg_text = (
                "<b>Настройка бота в групповом чате Telegram</b>\n\n"
                "Чтобы получать расписание и уведомления об изменениях в вашем чате:\n"
                "1. Нажмите кнопку ниже и добавьте бота в ваш групповой чат.\n"
                "2. Назначьте бота администратором чата (с правом отправки сообщений).\n"
                "3. В чате отправьте команду <code>/startgroup</code> (или <code>/group</code>).\n"
                "4. Напишите название вашей учебной группы (например: <code>ИСП-25-1</code>)."
            )
            keyboard = InlineKeyboardMarkup(inline_keyboard=[
                [InlineKeyboardButton(text="Добавить бота в группу", url=add_url)]
            ])
            await send_new_context_message(message.bot, message.chat.id, "menu", msg_text, reply_markup=keyboard)
            return

        # Executed in group / supergroup
        if message.from_user is not None and not await user_can_manage_group(message):
            await send_reply(
                message,
                "<b>Настройка группы доступна только администраторам чата или пользователю, добавившему бота.</b>"
            )
            return

        awaiting_group_subscription_input.add(message.chat.id)
        await send_reply(
            message,
            "<b>Быстрая настройка группового чата</b>\n\n"
            "Пришлите название вашей учебной группы одним сообщением (например: <code>ИСП-25-1</code> или <code>МТО-25</code>):"
        )

    @dispatcher.callback_query(F.data.startswith("donate:"))
    async def handle_donate_callback(callback: CallbackQuery) -> None:
        await wait_callback_rate_limit(callback, cooldown=0.5)
        await register_callback_user(callback)
        if callback.message is None:
            await safe_callback_answer(callback)
            return

        if callback.data == "donate:cancel":
            awaiting_custom_donate_stars.discard(callback.from_user.id)
            await clear_context_messages(callback.bot, callback.message.chat.id, "donate")
            await safe_callback_answer(callback, "Отменено")
            return

        if callback.data and callback.data.startswith("donate:stars:"):
            val = callback.data.split(":", 2)[2]
            if val == "custom":
                awaiting_custom_donate_stars.add(callback.from_user.id)
                await send_new_context_message(
                    callback.bot,
                    callback.message.chat.id,
                    "donate",
                    "<b>Своё количество звёзд</b>\n\nОтправь числом в чат, сколько звёзд ты хочешь пожертвовать (от 15 до 2000):",
                    reply_markup=DONATE_CUSTOM_CANCEL_KEYBOARD,
                )
                await safe_callback_answer(callback)
                return

            try:
                stars = int(val)
            except ValueError:
                await safe_callback_answer(callback, "Некорректное значение", show_alert=True)
                return

            await send_stars_invoice(callback.bot, callback.message.chat.id, callback.from_user.id, stars)
            await clear_context_messages(callback.bot, callback.message.chat.id, "donate")
            await safe_callback_answer(callback)
            return

    @dispatcher.callback_query(F.data.startswith("admin:"))
    async def handle_admin_callback(callback: CallbackQuery) -> None:
        await wait_callback_rate_limit(callback, cooldown=1.2)
        await register_callback_user(callback)
        if not user_is_admin(callback.from_user.id):
            await safe_callback_answer(callback, "Недостаточно прав.", show_alert=True)
            return
        if callback.message is None:
            await safe_callback_answer(callback)
            return

        action = callback.data.split(":", 1)[1]
        is_full_admin = user_is_full_admin(callback.from_user.id)
        if not is_full_admin and (action in {
            "broadcast", "broadcast_confirm", "broadcast_send", "broadcast_send_all", "broadcast_send_tg", "broadcast_send_vk",
            "baseline", "editors", "test",
            "download_db", "lesson_add", "lesson_edit",
            "lesson_delete", "lesson_delete_one",
            "lesson_confirm", "lesson_confirm_force",
            "lesson_delete_confirm", "lesson_delete_one_confirm", "import_lessons", "import_lessons_confirm", "import_lessons_cancel", "cleandb",
            "ocr_import", "ocr_confirm", "ocr_confirm_silent", "ocr_cancel",
            "ocr_summary_import", "ocr_summary_confirm", "ocr_summary_confirm_silent", "ocr_summary_cancel", "ocr_summary_add_more",
            "ocr_json_import",
            "gemini_status",
            "counter_sync", "counter_sync:today", "counter_sync:yesterday",
        } or (action.startswith("sec:") and action.split(":", 1)[1] in ADMIN_FULL_ONLY_SECTIONS)):
            await safe_callback_answer(callback, "Доступно только полному администратору.", show_alert=True)
            return
        admin_user = await get_user_record(callback.from_user.id)
        if action.startswith("sec:"):
            section_keyboard = ADMIN_SECTION_KEYBOARDS.get(action.split(":", 1)[1])
            if section_keyboard is None:
                await safe_callback_answer(callback)
                return
            await safe_edit_message_text(
                callback.message, ADMIN_SECTION_TEXTS[action.split(":", 1)[1]], reply_markup=section_keyboard
            )
            context_messages[callback.message.chat.id]["admin"] = [callback.message.message_id]
            await safe_callback_answer(callback)
            return
        if action == "counter_sync":
            if not settings.lesson_counters_enabled:
                await safe_callback_answer(callback, "Счётчики пар выключены в настройках.", show_alert=True)
                return
            await safe_edit_message_text(
                callback.message, ADMIN_COUNTER_SYNC_TEXT, reply_markup=ADMIN_COUNTER_SYNC_KEYBOARD
            )
            context_messages[callback.message.chat.id]["admin"] = [callback.message.message_id]
            await safe_callback_answer(callback)
            return
        if action in {"counter_sync:today", "counter_sync:yesterday"}:
            if not settings.lesson_counters_enabled:
                await safe_callback_answer(callback, "Счётчики пар выключены в настройках.", show_alert=True)
                return
            if admin_counter_sync_lock.locked():
                await safe_callback_answer(callback, "Подсчёт уже идёт, подожди отчёта.", show_alert=True)
                return
            target_date = datetime.now().date()
            if action.endswith("yesterday"):
                target_date -= timedelta(days=1)
            target_date_iso = target_date.isoformat()
            async with admin_counter_sync_lock:
                await safe_edit_message_text(
                    callback.message,
                    "<b>Считаю пары...</b>\n\nОпрашиваю сайт по всем группам. Если он тормозит, это может занять несколько минут.",
                )
                context_messages[callback.message.chat.id]["admin"] = [callback.message.message_id]
                await safe_callback_answer(callback, "Подсчёт запущен...")
                try:
                    sync_result = await sync_lesson_counters_for_date(db, parser, lesson_counter_service, target_date_iso)
                    report_text = format_counter_sync_report(sync_result, target_date_iso, html=True)
                except Exception:
                    logger.exception("Ручной подсчёт пар за %s не удался", target_date_iso)
                    report_text = "Не удалось выполнить подсчёт. Подробности в логах сервера."
                await safe_edit_message_text(
                    callback.message, report_text, reply_markup=ADMIN_SECTION_KEYBOARDS["counters"]
                )
            return
        if action == "cleandb":
            await safe_callback_answer(callback, "Запущена принудительная очистка БД...")
            await send_new_context_message(
                callback.bot,
                callback.message.chat.id,
                "admin",
                "<b>Запущена принудительная очистка базы данных через RabbitMQ...</b>\n\n"
                "После завершения очистки служебный отчёт будет выслан администраторам.",
                reply_markup=ADMIN_KEYBOARD,
            )
            if schedule_jobs is not None:
                await schedule_jobs.enqueue_or_run_db_cleanup()
            return
        if action == "broadcast":
            awaiting_admin_broadcast_text.add(callback.from_user.id)
            admin_broadcast_drafts.pop(callback.from_user.id, None)
            await send_new_context_message(
                callback.bot,
                callback.message.chat.id,
                "admin_broadcast",
                format_admin_broadcast_prompt(),
                reply_markup=ADMIN_BROADCAST_INPUT_KEYBOARD,
            )
            await safe_callback_answer(callback)
            return
        if action == "broadcast_cancel":
            awaiting_admin_broadcast_text.discard(callback.from_user.id)
            admin_broadcast_drafts.pop(callback.from_user.id, None)
            await clear_context_messages(callback.bot, callback.message.chat.id, "admin_broadcast")
            await send_new_context_message(
                callback.bot,
                callback.message.chat.id,
                "admin",
                format_admin_panel(),
                reply_markup=ADMIN_KEYBOARD,
            )
            await safe_callback_answer(callback, "Рассылка отменена")
            return
        if action.startswith("broadcast_plat:"):
            plat = action.split(":", 1)[1]
            draft = admin_broadcast_drafts.get(callback.from_user.id)
            if not draft:
                await safe_callback_answer(callback, "Сначала пришли текст рассылки.", show_alert=True)
                return
            if plat in {"all", "telegram", "vk"}:
                draft["target_platform"] = plat
                text = draft.get("text", "")
                target_aud = draft.get("target_audience", "all")
                await safe_edit_message_text(
                    callback.message,
                    format_admin_broadcast_preview(text, target_platform=plat, target_audience=target_aud),
                    reply_markup=build_admin_broadcast_preview_keyboard(plat, target_aud),
                )
            await safe_callback_answer(callback)
            return

        if action.startswith("broadcast_aud:"):
            aud = action.split(":", 1)[1]
            draft = admin_broadcast_drafts.get(callback.from_user.id)
            if not draft:
                await safe_callback_answer(callback, "Сначала пришли текст рассылки.", show_alert=True)
                return
            if aud in {"all", "students", "teachers"}:
                draft["target_audience"] = aud
                text = draft.get("text", "")
                target_plat = draft.get("target_platform", "all")
                await safe_edit_message_text(
                    callback.message,
                    format_admin_broadcast_preview(text, target_platform=target_plat, target_audience=aud),
                    reply_markup=build_admin_broadcast_preview_keyboard(target_plat, aud),
                )
            await safe_callback_answer(callback)
            return

        if action in {"broadcast_confirm", "broadcast_send", "broadcast_send_all", "broadcast_send_tg", "broadcast_send_vk"}:
            draft = admin_broadcast_drafts.get(callback.from_user.id)
            if not draft or not draft.get("text"):
                await safe_callback_answer(callback, "Сначала пришли текст рассылки.", show_alert=True)
                return
            if broadcaster is None:
                await safe_callback_answer(callback, "Сервис рассылки сейчас недоступен.", show_alert=True)
                return

            draft_text = draft["text"]
            target_audience = draft.get("target_audience", "all")
            target_platform = draft.get("target_platform", "all")

            awaiting_admin_broadcast_text.discard(callback.from_user.id)
            admin_broadcast_drafts.pop(callback.from_user.id, None)
            await safe_callback_answer(callback, "Рассылка запущена")

            status_msg = callback.message

            async def on_broadcast_progress(prog: BroadcastProgress) -> None:
                report = format_broadcast_progress_status(draft_text, prog, html=True)
                await safe_edit_message_text(
                    status_msg,
                    report,
                    reply_markup=None,
                )

            await broadcaster.broadcast(
                draft_text,
                telegram_message=escape(draft_text),
                vk_message=draft_text,
                campaign_type=CAMPAIGN_ADMIN_BROADCAST,
                target_platform=target_platform,
                target_audience=target_audience,
                progress_callback=on_broadcast_progress,
            )
            return
        if action == "download_db":
            file_path = settings.database_path
            if not file_path.exists():
                await safe_callback_answer(callback, "Файл базы не найден.", show_alert=True)
                return
            sent = await send_admin_document(callback.message.bot, callback.message.chat.id, file_path, "bot.db")
            if not sent:
                await safe_callback_answer(
                    callback,
                    "Файл слишком большой для Telegram. Сожми базу или скачай с сервера вручную.",
                    show_alert=True,
                )
                return
            await safe_callback_answer(callback, "База отправлена")
            return
        if action == "download_counters":
            file_path = settings.lesson_counters_path
            if not file_path.exists():
                await safe_callback_answer(callback, "Файл счетчиков не найден.", show_alert=True)
                return
            sent = await send_admin_document(
                callback.message.bot,
                callback.message.chat.id,
                file_path,
                "lesson_counters.json",
            )
            if not sent:
                await safe_callback_answer(
                    callback,
                    "Файл слишком большой для Telegram. Сожми JSON или скачай с сервера вручную.",
                    show_alert=True,
                )
                return
            await safe_callback_answer(callback, "Файл отправлен")
            return
        if action == "import_lessons":
            awaiting_admin_import_lessons.add(callback.from_user.id)
            admin_import_lessons_drafts.pop(callback.from_user.id, None)
            prompt_text = (
                "<b>Импорт пар из JSON</b>\n\n"
                "Отправь <b>JSON-файл</b> документа или пришли JSON-текст сообщением.\n\n"
                "Пример формата JSON:\n"
                "<code>{\n"
                '  "groups": [\n'
                '    {\n'
                '      "group_name": "ИСП-25-1",\n'
                '      "subjects": [\n'
                '        {"subject": "Литература", "teacher": "Волошина Н. В.", "passed": 10, "total": 62}\n'
                "      ]\n"
                "    }\n"
                "  ]\n"
                "}</code>"
            )
            await send_new_context_message(
                callback.bot,
                callback.message.chat.id,
                "admin_import_lessons",
                prompt_text,
                reply_markup=ADMIN_IMPORT_LESSONS_INPUT_KEYBOARD,
            )
            await safe_callback_answer(callback)
            return
        if action == "import_lessons_cancel":
            awaiting_admin_import_lessons.discard(callback.from_user.id)
            admin_import_lessons_drafts.pop(callback.from_user.id, None)
            await clear_context_messages(callback.bot, callback.message.chat.id, "admin_import_lessons")
            await send_new_context_message(
                callback.bot,
                callback.message.chat.id,
                "admin",
                format_admin_panel(),
                reply_markup=ADMIN_KEYBOARD,
            )
            await safe_callback_answer(callback, "Импорт отменен")
            return
        if action == "import_lessons_confirm":
            parsed_data = admin_import_lessons_drafts.get(callback.from_user.id)
            if not parsed_data:
                await safe_callback_answer(callback, "Данные для импорта устарели. Начни заново.", show_alert=True)
                return

            active_catalog = search_catalog or group_catalog
            current_payload = load_lesson_config(settings.lesson_counters_path)
            updated_payload, total_groups, total_subjects = await apply_imported_lessons_config(
                parsed_data, current_payload, active_catalog
            )
            save_lesson_config(settings.lesson_counters_path, updated_payload)

            lesson_counter_config = await lesson_counter_service.load_config_file(settings.lesson_counters_path, active_catalog)
            await lesson_counter_service.sync_config(lesson_counter_config)

            awaiting_admin_import_lessons.discard(callback.from_user.id)
            admin_import_lessons_drafts.pop(callback.from_user.id, None)
            await clear_context_messages(callback.bot, callback.message.chat.id, "admin_import_lessons")

            await send_new_context_message(
                callback.bot,
                callback.message.chat.id,
                "admin",
                f"<b>Импорт пар успешно завершен!</b>\n\nИмпортировано/обновлено: <b>{total_groups}</b> групп, <b>{total_subjects}</b> пар.",
                reply_markup=ADMIN_KEYBOARD,
            )
            await safe_callback_answer(callback, "Импорт завершен")
            return
        if action == "ocr_import":
            available, availability_message = ocr_service.availability()
            if not available:
                await safe_callback_answer(callback, availability_message, show_alert=True)
                return
            awaiting_admin_ocr_photo.add(callback.from_user.id)
            admin_ocr_drafts.pop(callback.from_user.id, None)
            await send_new_context_message(
                callback.bot,
                callback.message.chat.id,
                "admin_ocr",
                format_admin_ocr_prompt(),
                reply_markup=ADMIN_OCR_INPUT_KEYBOARD,
            )
            await safe_callback_answer(callback)
            return
        if action == "ocr_cancel":
            awaiting_admin_ocr_photo.discard(callback.from_user.id)
            admin_ocr_drafts.pop(callback.from_user.id, None)
            await clear_context_messages(callback.bot, callback.message.chat.id, "admin_ocr")
            await send_new_context_message(
                callback.bot,
                callback.message.chat.id,
                "admin",
                format_admin_panel(),
                reply_markup=ADMIN_KEYBOARD,
            )
            await safe_callback_answer(callback, "Импорт с фото отменён")
            return
        if action in {"ocr_confirm", "ocr_confirm_silent"}:
            user_id = callback.from_user.id
            if user_id in admin_ocr_apply_locks:
                await safe_callback_answer(callback, "Уже сохраняю расписание, подожди...", show_alert=True)
                return
            draft = admin_ocr_drafts.get(user_id)
            if draft is None:
                await safe_callback_answer(callback, "Данные распознавания устарели. Пришли фото заново.", show_alert=True)
                return
            admin_ocr_apply_locks.add(user_id)
            try:
                notify = action == "ocr_confirm"
                await safe_callback_answer(callback, "Сохраняю расписание...")
                applied, report = await ocr_service.apply(draft, notify=notify)
                if applied:
                    awaiting_admin_ocr_photo.discard(user_id)
                    admin_ocr_drafts.pop(user_id, None)
            finally:
                admin_ocr_apply_locks.discard(user_id)
            await clear_context_messages(callback.bot, callback.message.chat.id, "admin_ocr")
            prefix = "<b>Расписание с фото импортировано</b>" if applied else "<b>Импорт не выполнен</b>"
            await send_new_context_message(
                callback.bot,
                callback.message.chat.id,
                "admin",
                f"{prefix}\n\n{escape(report)}",
                reply_markup=ADMIN_KEYBOARD,
            )
            return
        if action == "ocr_summary_import":
            available, availability_message = ocr_service.availability()
            if not available:
                await safe_callback_answer(callback, availability_message, show_alert=True)
                return
            awaiting_admin_ocr_summary_photo.add(callback.from_user.id)
            awaiting_admin_ocr_photo.discard(callback.from_user.id)
            admin_ocr_summary_drafts.pop(callback.from_user.id, None)
            admin_ocr_summary_images.pop(callback.from_user.id, None)
            await send_new_context_message(
                callback.bot,
                callback.message.chat.id,
                "admin_ocr",
                format_admin_ocr_summary_prompt(),
                reply_markup=ADMIN_OCR_SUMMARY_INPUT_KEYBOARD,
            )
            await safe_callback_answer(callback)
            return
        if action == "ocr_summary_add_more":
            # Черновик и уже накопленные фото остаются на месте — следующее
            # присланное фото добавится к ним, а не заменит их.
            awaiting_admin_ocr_summary_photo.add(callback.from_user.id)
            queued = len(admin_ocr_summary_images.get(callback.from_user.id, []))
            await send_new_context_message(
                callback.bot,
                callback.message.chat.id,
                "admin_ocr",
                format_admin_ocr_summary_add_more_prompt(queued),
                reply_markup=ADMIN_OCR_SUMMARY_INPUT_KEYBOARD,
            )
            await safe_callback_answer(callback)
            return
        if action == "ocr_json_import":
            # В отличие от фото-режимов, не проверяем ocr_service.availability(): весь смысл
            # этого режима — работать даже когда Gemini недоступен, перегружен или забанен.
            awaiting_admin_ocr_json.add(callback.from_user.id)
            awaiting_admin_ocr_summary_photo.discard(callback.from_user.id)
            awaiting_admin_ocr_photo.discard(callback.from_user.id)
            admin_ocr_summary_drafts.pop(callback.from_user.id, None)
            admin_ocr_summary_images.pop(callback.from_user.id, None)
            await send_new_context_message(
                callback.bot,
                callback.message.chat.id,
                "admin_ocr",
                format_admin_ocr_json_prompt(),
                reply_markup=ADMIN_OCR_JSON_INPUT_KEYBOARD,
            )
            await safe_callback_answer(callback)
            return
        if action == "ocr_summary_cancel":
            awaiting_admin_ocr_summary_photo.discard(callback.from_user.id)
            awaiting_admin_ocr_json.discard(callback.from_user.id)
            admin_ocr_summary_drafts.pop(callback.from_user.id, None)
            admin_ocr_summary_images.pop(callback.from_user.id, None)
            await clear_context_messages(callback.bot, callback.message.chat.id, "admin_ocr")
            await send_new_context_message(
                callback.bot,
                callback.message.chat.id,
                "admin",
                format_admin_panel(),
                reply_markup=ADMIN_KEYBOARD,
            )
            await safe_callback_answer(callback, "Импорт сводного расписания отменён")
            return
        if action in {"ocr_summary_confirm", "ocr_summary_confirm_silent"}:
            user_id = callback.from_user.id
            if user_id in admin_ocr_apply_locks:
                await safe_callback_answer(callback, "Уже сохраняю расписание, подожди...", show_alert=True)
                return
            draft = admin_ocr_summary_drafts.get(user_id)
            if draft is None:
                await safe_callback_answer(callback, "Данные распознавания устарели. Пришли фото заново.", show_alert=True)
                return
            admin_ocr_apply_locks.add(user_id)
            try:
                notify = action == "ocr_summary_confirm"
                await safe_callback_answer(callback, "Сохраняю расписание...")
                applied, report = await ocr_service.apply_summary(draft, notify=notify)
                if applied:
                    awaiting_admin_ocr_summary_photo.discard(user_id)
                    admin_ocr_summary_drafts.pop(user_id, None)
                    admin_ocr_summary_images.pop(user_id, None)
            finally:
                admin_ocr_apply_locks.discard(user_id)
            await clear_context_messages(callback.bot, callback.message.chat.id, "admin_ocr")
            prefix = "<b>Сводное расписание импортировано</b>" if applied else "<b>Импорт не выполнен</b>"
            await send_new_context_message(
                callback.bot,
                callback.message.chat.id,
                "admin",
                f"{prefix}\n\n{escape(report)}",
                reply_markup=ADMIN_KEYBOARD,
            )
            return
        if action == "lesson_add":
            admin_lesson_drafts[callback.from_user.id] = {"step": "group"}
            awaiting_admin_lesson_input.add(callback.from_user.id)
            await send_new_context_message(
                callback.bot,
                callback.message.chat.id,
                "admin_lesson",
                format_admin_lesson_prompt("group"),
            )
            await safe_callback_answer(callback)
            return
        if action == "lesson_edit":
            draft = {"step": "group", "mode": "edit"}
            admin_lesson_drafts[callback.from_user.id] = draft
            awaiting_admin_lesson_input.add(callback.from_user.id)
            await send_new_context_message(
                callback.bot,
                callback.message.chat.id,
                "admin_lesson",
                format_admin_lesson_prompt("group", draft),
            )
            await safe_callback_answer(callback)
            return
        if action == "lesson_skip_passed":
            draft = admin_lesson_drafts.get(callback.from_user.id)
            if not draft or draft.get("step") != "passed":
                await safe_callback_answer(callback, 'Пропустить можно только на шаге прошедших пар.', show_alert=True)
                return
            draft.update({"passed": 0, "step": "total"})
            admin_lesson_drafts[callback.from_user.id] = draft
            await safe_edit_message_text(callback.message, format_admin_lesson_prompt("total", draft))
            await safe_callback_answer(callback, 'Пропущено')
            return
        if action == "lesson_cancel":
            admin_lesson_drafts.pop(callback.from_user.id, None)
            awaiting_admin_lesson_input.discard(callback.from_user.id)
            await clear_context_messages(callback.bot, callback.message.chat.id, "admin_lesson")
            await send_new_context_message(
                callback.bot,
                callback.message.chat.id,
                "admin",
                format_admin_panel(),
                reply_markup=ADMIN_KEYBOARD,
            )
            await safe_callback_answer(callback, "Отменено")
            return
        if action == "lesson_delete":
            admin_lesson_delete_drafts[callback.from_user.id] = {"step": "group"}
            awaiting_admin_lesson_delete_input.add(callback.from_user.id)
            await send_new_context_message(
                callback.bot,
                callback.message.chat.id,
                "admin_lesson_delete",
                format_admin_lesson_delete_prompt("group"),
            )
            await safe_callback_answer(callback)
            return
        if action == "lesson_delete_one":
            admin_lesson_delete_one_drafts[callback.from_user.id] = {"step": "group"}
            awaiting_admin_lesson_delete_one_input.add(callback.from_user.id)
            await send_new_context_message(
                callback.bot,
                callback.message.chat.id,
                "admin_lesson_delete_one",
                format_admin_lesson_delete_one_prompt("group"),
            )
            await safe_callback_answer(callback)
            return
        if action == "lesson_delete_cancel":
            admin_lesson_delete_drafts.pop(callback.from_user.id, None)
            awaiting_admin_lesson_delete_input.discard(callback.from_user.id)
            await clear_context_messages(callback.bot, callback.message.chat.id, "admin_lesson_delete")
            await send_new_context_message(
                callback.bot,
                callback.message.chat.id,
                "admin",
                format_admin_panel(),
                reply_markup=ADMIN_KEYBOARD,
            )
            await safe_callback_answer(callback, "Отменено")
            return
        if action == "lesson_delete_one_cancel":
            admin_lesson_delete_one_drafts.pop(callback.from_user.id, None)
            awaiting_admin_lesson_delete_one_input.discard(callback.from_user.id)
            await clear_context_messages(callback.bot, callback.message.chat.id, "admin_lesson_delete_one")
            await send_new_context_message(
                callback.bot,
                callback.message.chat.id,
                "admin",
                format_admin_panel(),
                reply_markup=ADMIN_KEYBOARD,
            )
            await safe_callback_answer(callback, "Отменено")
            return
        if action == "lesson_delete_confirm":
            draft = admin_lesson_delete_drafts.get(callback.from_user.id)
            if not draft:
                await safe_callback_answer(callback, "Черновик не найден.", show_alert=True)
                return
            schedule_id = int(draft.get("schedule_id") or 0)
            payload = load_lesson_config(settings.lesson_counters_path)
            groups = payload.setdefault("groups", [])
            before_count = len(groups)
            groups[:] = [
                item
                for item in groups
                if not (isinstance(item, dict) and int(item.get("schedule_id") or 0) == schedule_id)
            ]
            if len(groups) == before_count:
                await safe_callback_answer(callback, "Группа не найдена в конфиге.", show_alert=True)
                return
            save_lesson_config(settings.lesson_counters_path, payload)
            await sync_lesson_counters_from_file()
            admin_lesson_delete_drafts.pop(callback.from_user.id, None)
            awaiting_admin_lesson_delete_input.discard(callback.from_user.id)
            await safe_edit_message_text(
                callback.message,
                "<b>Пары удалены.</b>",
                reply_markup=ADMIN_KEYBOARD,
            )
            await safe_callback_answer(callback, "Удалено")
            return
        if action == "lesson_delete_one_confirm":
            draft = admin_lesson_delete_one_drafts.get(callback.from_user.id)
            if not draft:
                await safe_callback_answer(callback, "Черновик не найден.", show_alert=True)
                return
            payload = load_lesson_config(settings.lesson_counters_path)
            schedule_id = int(draft.get("schedule_id") or 0)
            subject_input = str(draft.get("subject") or "").strip()
            teacher_input = str(draft.get("teacher") or "").strip()
            groups = payload.setdefault("groups", [])
            group = next(
                (
                    item
                    for item in groups
                    if isinstance(item, dict) and int(item.get("schedule_id") or 0) == schedule_id
                ),
                None,
            )
            if group is None:
                await safe_callback_answer(callback, "Группа не найдена в конфиге.", show_alert=True)
                return
            subjects = group.get("subjects", [])
            if not isinstance(subjects, list):
                await safe_callback_answer(callback, "Некорректная структура subjects.", show_alert=True)
                return
            subject_norm = normalize_lesson_text(subject_input)
            teacher_norm = normalize_lesson_text(teacher_input)
            kept: list[dict[str, object]] = []
            removed = 0
            for item in subjects:
                if not isinstance(item, dict):
                    kept.append(item)
                    continue
                item_subject = str(item.get("subject") or "")
                item_teacher = str(item.get("teacher") or "")
                if subject_matches(subject_norm, item_subject) and teacher_matches(teacher_norm, item_teacher):
                    removed += 1
                    continue
                kept.append(item)
            if removed == 0:
                await safe_callback_answer(callback, "Пара не найдена в конфиге.", show_alert=True)
                return
            group["subjects"] = kept
            save_lesson_config(settings.lesson_counters_path, payload)
            await sync_lesson_counters_from_file()
            admin_lesson_delete_one_drafts.pop(callback.from_user.id, None)
            awaiting_admin_lesson_delete_one_input.discard(callback.from_user.id)
            await safe_edit_message_text(
                callback.message,
                "<b>Пара удалена.</b>",
                reply_markup=ADMIN_KEYBOARD,
            )
            await safe_callback_answer(callback, "Удалено")
            return
        if action == "lesson_confirm":
            draft = admin_lesson_drafts.get(callback.from_user.id)
            if not draft:
                await safe_callback_answer(callback, "Черновик не найден.", show_alert=True)
                return
            payload = load_lesson_config(settings.lesson_counters_path)
            schedule_id = int(draft.get("schedule_id") or 0)
            group_name = str(draft.get("group_name") or schedule_id)
            subject = str(draft.get("subject") or "").strip()
            teacher = str(draft.get("teacher") or "").strip()
            passed = int(draft.get("passed") or 0)
            total = int(draft.get("total") or 0)
            replaced = upsert_lesson_subject(
                payload,
                schedule_id=schedule_id,
                group_name=group_name,
                subject=subject,
                teacher=teacher,
                passed=passed,
                total=total,
            )

            active_catalog = group_catalog or GroupCatalog(settings.schedule_url, university_url=settings.university_schedule_url, db=db)
            await active_catalog.ensure_loaded()
            normalized, problems = await validate_lesson_config(
                payload,
                group_catalog=active_catalog,
                parser=parser,
            )
            has_errors = any(problem.get("level") == "error" for problem in problems)
            if has_errors:
                errors = "\n".join(f"- {problem['message']}" for problem in problems)
                await safe_edit_message_text(
                    callback.message,
                    "<b>Ошибка валидации</b>\n\n" + escape(errors),
                    reply_markup=admin_lesson_force_confirm_keyboard(),
                )
                return
            save_lesson_config(settings.lesson_counters_path, normalized)
            await sync_lesson_counters_from_file()
            admin_lesson_drafts.pop(callback.from_user.id, None)
            awaiting_admin_lesson_input.discard(callback.from_user.id)
            await safe_edit_message_text(
                callback.message,
                "<b>Пара изменена.</b>" if replaced or draft.get("mode") == "edit" else "<b>Пара добавлена.</b>",
                reply_markup=ADMIN_KEYBOARD,
            )
            await safe_callback_answer(callback, "Сохранено")
            return
        if action == "lesson_confirm_force":
            draft = admin_lesson_drafts.get(callback.from_user.id)
            if not draft:
                await safe_callback_answer(callback, "Черновик не найден.", show_alert=True)
                return
            payload = load_lesson_config(settings.lesson_counters_path)
            schedule_id = int(draft.get("schedule_id") or 0)
            group_name = str(draft.get("group_name") or schedule_id)
            subject = str(draft.get("subject") or "").strip()
            teacher = str(draft.get("teacher") or "").strip()
            passed = int(draft.get("passed") or 0)
            total = int(draft.get("total") or 0)
            replaced = upsert_lesson_subject(
                payload,
                schedule_id=schedule_id,
                group_name=group_name,
                subject=subject,
                teacher=teacher,
                passed=passed,
                total=total,
            )

            save_lesson_config(settings.lesson_counters_path, payload)
            await sync_lesson_counters_from_file()
            admin_lesson_drafts.pop(callback.from_user.id, None)
            awaiting_admin_lesson_input.discard(callback.from_user.id)
            await safe_edit_message_text(
                callback.message,
                "<b>Пара изменена (без строгой валидации).</b>" if replaced or draft.get("mode") == "edit" else "<b>Пара добавлена (без строгой валидации).</b>",
                reply_markup=ADMIN_KEYBOARD,
            )
            await safe_callback_answer(callback, "Сохранено")
            return
        if action == "status":
            text = await format_admin_status()
            await safe_edit_message_text(callback.message, text, reply_markup=ADMIN_STATUS_KEYBOARD)
            context_messages[callback.message.chat.id]["admin"] = [callback.message.message_id]
            await safe_callback_answer(callback)
            return
        if action == "daily_errors":
            text = await format_daily_errors_report(db, html=True)
            await safe_edit_message_text(callback.message, text, reply_markup=ADMIN_DAILY_ERRORS_KEYBOARD)
            context_messages[callback.message.chat.id]["admin"] = [callback.message.message_id]
            await safe_callback_answer(callback)
            return
        if action == "gemini_status":
            text = format_admin_gemini_status(ocr_service)
            await safe_edit_message_text(callback.message, text, reply_markup=ADMIN_GEMINI_KEYBOARD)
            context_messages[callback.message.chat.id]["admin"] = [callback.message.message_id]
            await safe_callback_answer(callback)
            return
        if action == "baseline":
            await safe_edit_message_text(
                callback.message,
                "<b>Сохранение эталонов...</b>\n\nПарсю активные источники и записываю новый эталон. Это может занять до минуты.",
            )
            context_messages[callback.message.chat.id]["admin"] = [callback.message.message_id]
            await safe_callback_answer(callback, "Сохраняю эталоны...")
            report_rows = await save_baseline_for_all_active_sources()
            if not report_rows:
                await safe_edit_message_text(
                    callback.message,
                    "Нет активных групп для сохранения эталона.",
                    reply_markup=ADMIN_BACK_KEYBOARD,
                )
                context_messages[callback.message.chat.id]["admin"] = [callback.message.message_id]
                return
            await safe_edit_message_text(
                callback.message,
                format_group_action_report("Эталоны для активных групп", report_rows),
                reply_markup=ADMIN_BACK_KEYBOARD,
            )
            context_messages[callback.message.chat.id]["admin"] = [callback.message.message_id]
            return
        if action == "close":
            editor = await user_is_editor(callback.from_user.id)
            awaiting_admin_user_search.discard(callback.from_user.id)
            admin_user_search_state.pop(callback.from_user.id, None)
            awaiting_admin_broadcast_text.discard(callback.from_user.id)
            awaiting_admin_lesson_input.discard(callback.from_user.id)
            admin_broadcast_drafts.pop(callback.from_user.id, None)
            admin_lesson_drafts.pop(callback.from_user.id, None)
            await clear_context_messages(callback.bot, callback.message.chat.id, "admin_broadcast")
            await clear_context_messages(callback.bot, callback.message.chat.id, "admin_lesson")
            await safe_edit_message_text(callback.message, await build_welcome_text(admin_user, is_editor=editor))
            context_messages[callback.message.chat.id]["menu"] = [callback.message.message_id]
            await safe_callback_answer(callback)
            return
        if action == "back":
            awaiting_admin_user_search.discard(callback.from_user.id)
            admin_user_search_state.pop(callback.from_user.id, None)
            awaiting_admin_broadcast_text.discard(callback.from_user.id)
            awaiting_admin_lesson_input.discard(callback.from_user.id)
            admin_broadcast_drafts.pop(callback.from_user.id, None)
            admin_lesson_drafts.pop(callback.from_user.id, None)
            await clear_context_messages(callback.bot, callback.message.chat.id, "admin_broadcast")
            await clear_context_messages(callback.bot, callback.message.chat.id, "admin_lesson")
            keyboard = ADMIN_KEYBOARD if user_is_full_admin(callback.from_user.id) else ADMIN_KEYBOARD_LIMITED
            await safe_edit_message_text(callback.message, format_admin_panel(), reply_markup=keyboard)
            await safe_callback_answer(callback)
            return

        if action == "refresh":
            await safe_edit_message_text(
                callback.message,
                "<b>Перепарсинг...</b>\n\nПарсю активные источники и обновляю текущие слепки. Это может занять до минуты.",
            )
            context_messages[callback.message.chat.id]["admin"] = [callback.message.message_id]
            await safe_callback_answer(callback, "Перепарсинг запущен...")
            report_rows = await refresh_all_active_sources()
            if not report_rows:
                await safe_edit_message_text(
                    callback.message,
                    "Нет активных групп для перепарсинга.",
                    reply_markup=ADMIN_BACK_KEYBOARD,
                )
                context_messages[callback.message.chat.id]["admin"] = [callback.message.message_id]
                return
            await safe_edit_message_text(
                callback.message,
                format_group_action_report("Перепарсинг активных групп", report_rows),
                reply_markup=ADMIN_BACK_KEYBOARD,
            )
            context_messages[callback.message.chat.id]["admin"] = [callback.message.message_id]
            return
        elif action == "users" or action.startswith("users:"):
            awaiting_admin_user_search.discard(callback.from_user.id)
            admin_user_search_state.pop(callback.from_user.id, None)
            users = await db.list_users()
            sort_mode = "kind_group"
            if not users:
                text = "<b>Пользователи</b>\n\nПока никто не зарегистрирован."
                reply_markup = build_admin_users_keyboard(page=0, total_pages=1, sort_mode=sort_mode)
            else:
                page = 0
                if action.startswith("users:"):
                    action_parts = action.split(":")
                    if len(action_parts) >= 2 and action_parts[1] in {"kind_group", "kind_teacher", "platform_tg", "platform_vk"}:
                        sort_mode = action_parts[1]
                        if len(action_parts) >= 3 and action_parts[2].isdigit():
                            page = int(action_parts[2])
                    elif len(action_parts) >= 2 and action_parts[1].isdigit():
                        page = int(action_parts[1])

                users = sort_admin_users(users, sort_mode)

                user_rows: list[str] = []
                for user in users:
                    user_rows.append(format_admin_user_row(user))

                page_size = 20
                total_pages = max(1, (len(user_rows) + page_size - 1) // page_size)
                page = max(0, min(page, total_pages - 1))
                start = page * page_size
                end = start + page_size
                page_rows = user_rows[start:end]

                lines = [
                    "<b>Пользователи</b>",
                    "",
                    "Формат: платформа | юзер | ник/ФИ | айди | группа (роли)",
                    "",
                    f"Страница {page + 1}/{total_pages}",
                    "",
                ]
                lines.extend(page_rows)

                text = "\n".join(lines)
                reply_markup = build_admin_users_keyboard(page=page, total_pages=total_pages, sort_mode=sort_mode)
        elif action.startswith("users_found:"):
            awaiting_admin_user_search.discard(callback.from_user.id)
            action_parts = action.split(":")
            sort_mode = "kind_group"
            page = 0
            if len(action_parts) >= 2 and action_parts[1] in {"kind_group", "kind_teacher", "platform_tg", "platform_vk"}:
                sort_mode = action_parts[1]
                if len(action_parts) >= 3 and action_parts[2].isdigit():
                    page = int(action_parts[2])
            search_result = await format_admin_search_results(callback.from_user.id, page=page, sort_mode=sort_mode)
            if search_result is None:
                text = "<b>Поиск пользователя</b>\n\nПоиск уже неактуален. Запусти его еще раз."
                reply_markup = InlineKeyboardMarkup(
                    inline_keyboard=[
                        [InlineKeyboardButton(text="Поиск", callback_data="admin:users_search:kind_group")],
                        [InlineKeyboardButton(text="Все пользователи", callback_data="admin:users:kind_group:0")],
                        [InlineKeyboardButton(text="« Назад в меню", callback_data="admin:back")],
                    ]
                )
            else:
                text, reply_markup = search_result
        elif action.startswith("users_search:"):
            sort_mode = action.split(":", 1)[1] if ":" in action else "kind_group"
            awaiting_admin_user_search.add(callback.from_user.id)
            admin_user_search_state.pop(callback.from_user.id, None)
            text = (
                "<b>Поиск пользователя</b>\n\n"
                "Пришли запрос одним сообщением.\n"
                "Поддерживается поиск по айди, @username, имени, фамилии и названию группы."
            )
            reply_markup = InlineKeyboardMarkup(
                inline_keyboard=[
                    [InlineKeyboardButton(text="Назад к списку", callback_data=f"admin:users:{sort_mode}:0")],
                    [InlineKeyboardButton(text="« Назад в меню", callback_data="admin:back")],
                ]
            )
        elif action == "editors":
            users = [user for user in await db.list_users("telegram")]
            text = "<b>Управление редакторами</b>\n\nНажми на пользователя, чтобы выдать или снять роль редактора."
            reply_markup = build_editors_keyboard(users)
        elif action == "last_change":
            today_prefix = datetime.now().date().isoformat()
            daily_changes = await db.get_daily_change_groups(today_prefix)
            text = format_daily_change_report("Последние изменения за сегодня", daily_changes)
            reply_markup = ADMIN_BACK_KEYBOARD
        elif action == "group_info":
            text = format_group_user_stats(await db.get_group_user_stats())
            reply_markup = ADMIN_BACK_KEYBOARD
        elif action == "course_stats":
            text = format_course_stats_report(await collect_course_stats(db), html=True)
            reply_markup = ADMIN_BACK_KEYBOARD
        elif action == "miniapp_stats":
            text = format_miniapp_stats_report(await collect_miniapp_stats(db), html=True)
            reply_markup = ADMIN_BACK_KEYBOARD
        else:
            if broadcaster is not None:
                await broadcaster.broadcast_test_message()
            text = "<b>Тестовая рассылка</b>\n\nСообщение отправлено всем зарегистрированным пользователям."
            reply_markup = ADMIN_BACK_KEYBOARD

        await safe_edit_message_text(callback.message, text, reply_markup=reply_markup)
        context_messages[callback.message.chat.id]["admin"] = [callback.message.message_id]
        await safe_callback_answer(callback)

    @dispatcher.callback_query(F.data.startswith("editor:toggle:"))
    async def handle_editor_toggle(callback: CallbackQuery) -> None:
        await wait_callback_rate_limit(callback, cooldown=1.2)
        await register_callback_user(callback)
        if not user_is_full_admin(callback.from_user.id):
            await safe_callback_answer(callback, "Недостаточно прав.", show_alert=True)
            return
        user_id = int(callback.data.split(":")[-1])
        target = await db.get_user("telegram", user_id)
        if target is None:
            await safe_callback_answer(callback, "Пользователь не найден.", show_alert=True)
            return
        await db.set_editor("telegram", user_id, not target.is_editor)
        users = [user for user in await db.list_users("telegram")]
        await safe_edit_message_text(
            callback.message,
            "<b>Управление редакторами</b>\n\nНажми на пользователя, чтобы выдать или снять роль редактора.",
            reply_markup=build_editors_keyboard(users),
        )
        await safe_callback_answer(callback, "Роль обновлена")
    @dispatcher.message(F.photo | F.document)
    async def handle_admin_ocr_photo(message: Message) -> None:
        await register_message_user(message)
        if message.from_user is None:
            return
        # Импорт с фото доступен только полному админу (подтверждение ограниченному и так запрещено),
        # иначе его фото впустую тратили бы запросы к Gemini.
        if not is_ocr_photo_candidate(message.chat.type, user_is_full_admin(message.from_user.id)):
            await forward_unhandled_message(message)
            return

        if message.from_user.id in awaiting_admin_ocr_json:
            # Иначе документ (JSON-файл) перехватило бы распознавание фото ниже
            # и отбраковало бы как "не картинку".
            await handle_admin_ocr_json_document(message)
            return

        # Сводный режим требует явного нажатия кнопки: это более заметное по
        # последствиям действие (сразу много групп разом), в отличие от обычного
        # режима оно не должно включаться само по первому присланному фото.
        summary = message.from_user.id in awaiting_admin_ocr_summary_photo
        if not summary:
            # Кнопка в админке не обязательна: админ прислал фото в личку — значит,
            # хочет импортировать расписание. Раньше без кнопки бот молчал.
            awaiting_admin_ocr_photo.add(message.from_user.id)

        media_group_id = message.media_group_id
        if media_group_id is None:
            await run_admin_ocr_import_safely([message], summary=summary)
            return

        # Альбом Telegram приходит несколькими отдельными сообщениями с общим
        # media_group_id. Копим их и запускаем распознавание один раз, спустя
        # небольшую паузу после первого сообщения — остальные части долетают
        # за доли секунды.
        buffer = admin_ocr_album_buffers.setdefault(media_group_id, [])
        buffer.append(message)
        if len(buffer) == 1:
            task = asyncio.create_task(finalize_admin_ocr_album(media_group_id, summary))
            album_tasks.add(task)
            task.add_done_callback(album_tasks.discard)

    async def finalize_admin_ocr_album(media_group_id: str, summary: bool) -> None:
        await asyncio.sleep(ADMIN_OCR_ALBUM_WAIT_SECONDS)
        messages = admin_ocr_album_buffers.pop(media_group_id, [])
        if not messages:
            return
        await run_admin_ocr_import_safely(messages, summary=summary)

    async def run_admin_ocr_import_safely(messages: list[Message], *, summary: bool) -> None:
        first = messages[0]
        try:
            if summary:
                await run_admin_ocr_summary_import(messages)
            else:
                await run_admin_ocr_import(messages)
        except Exception as exc:
            logger.exception("Импорт расписания с фото упал.")
            prompt_text = (
                format_admin_ocr_summary_prompt(f"Внутренняя ошибка: {type(exc).__name__}: {exc}")
                if summary
                else format_admin_ocr_prompt(f"Внутренняя ошибка: {type(exc).__name__}: {exc}")
            )
            await send_new_context_message(
                first.bot,
                first.chat.id,
                "admin_ocr",
                prompt_text,
                reply_markup=ADMIN_OCR_SUMMARY_INPUT_KEYBOARD if summary else ADMIN_OCR_INPUT_KEYBOARD,
            )

    async def run_admin_ocr_import(messages: list[Message]) -> None:
        first = messages[0]
        if first.from_user is None:
            return
        await wait_message_rate_limit(first.from_user.id)

        available, availability_message = ocr_service.availability()
        if not available:
            await send_new_context_message(
                first.bot,
                first.chat.id,
                "admin_ocr",
                format_admin_ocr_prompt(availability_message),
            )
            return

        if len(messages) > MAX_OCR_IMAGES:
            await send_new_context_message(
                first.bot,
                first.chat.id,
                "admin_ocr",
                format_admin_ocr_prompt(f"Слишком много фото за раз (максимум {MAX_OCR_IMAGES}). Пришли частями."),
                reply_markup=ADMIN_OCR_INPUT_KEYBOARD,
            )
            return

        images, download_error = await download_admin_images(messages)
        if images is None:
            await send_new_context_message(
                first.bot,
                first.chat.id,
                "admin_ocr",
                format_admin_ocr_prompt(download_error),
                reply_markup=ADMIN_OCR_INPUT_KEYBOARD,
            )
            return

        upload_label = OCR_STAGE_UPLOAD if len(images) == 1 else f"{OCR_STAGE_UPLOAD} ({len(images)} фото)"
        progress_message = await safe_send_message(
            first.bot,
            first.chat.id,
            format_progress_bar(upload_label, 10),
        )

        async def report_progress(stage: str, percent: int) -> None:
            if progress_message is None:
                return
            try:
                await first.bot.edit_message_text(
                    chat_id=first.chat.id,
                    message_id=progress_message.message_id,
                    text=format_progress_bar(stage, percent),
                )
            except (TelegramBadRequest, TelegramNetworkError):
                # Индикатор не должен ронять импорт: не обновился — и ладно.
                logger.debug("Не удалось обновить индикатор прогресса OCR.", exc_info=True)

        try:
            draft = await asyncio.wait_for(
                ocr_service.build_draft(images, progress=report_progress),
                timeout=ocr_service.recognize_timeout,
            )
        except TimeoutError:
            logger.warning("Распознавание фото не уложилось в %s с.", ocr_service.recognize_timeout)
            await send_new_context_message(
                first.bot,
                first.chat.id,
                "admin_ocr",
                format_admin_ocr_prompt(
                    f"Распознавание не уложилось в {ocr_service.recognize_timeout:.0f} с и было прервано. "
                    "Пришли фото поменьше/по одному или увеличь OCR_TIMEOUT_SECONDS."
                ),
                reply_markup=ADMIN_OCR_INPUT_KEYBOARD,
            )
            return
        except OcrEngineError as exc:
            await send_new_context_message(
                first.bot,
                first.chat.id,
                "admin_ocr",
                format_admin_ocr_prompt(f"Не удалось распознать фото: {exc}"),
                reply_markup=ADMIN_OCR_INPUT_KEYBOARD,
            )
            return
        except Exception as exc:
            logger.exception("Ошибка распознавания расписания с фото.")
            await send_new_context_message(
                first.bot,
                first.chat.id,
                "admin_ocr",
                format_admin_ocr_prompt(f"Внутренняя ошибка: {type(exc).__name__}: {exc}"),
                reply_markup=ADMIN_OCR_INPUT_KEYBOARD,
            )
            return

        if progress_message is not None:
            await safe_delete_message(first.bot, first.chat.id, progress_message.message_id)

        admin_ocr_drafts[first.from_user.id] = draft
        preview = format_ocr_preview(draft, html=True, max_length=TELEGRAM_MESSAGE_LIMIT)
        await send_new_context_message(
            first.bot,
            first.chat.id,
            "admin_ocr",
            preview,
            reply_markup=ADMIN_OCR_PREVIEW_KEYBOARD if draft.can_apply else ADMIN_OCR_INPUT_KEYBOARD,
        )

    async def run_admin_ocr_summary_import(messages: list[Message]) -> None:
        first = messages[0]
        if first.from_user is None:
            return
        await wait_message_rate_limit(first.from_user.id)

        available, availability_message = ocr_service.availability()
        if not available:
            await send_new_context_message(
                first.bot,
                first.chat.id,
                "admin_ocr",
                format_admin_ocr_summary_prompt(availability_message),
            )
            return

        # Фото копятся между заходами: «Добавить ещё фото» не заменяет уже
        # загруженные страницы листа, а дозаписывает к ним новые.
        previous_images = admin_ocr_summary_images.get(first.from_user.id, [])
        has_existing_draft = first.from_user.id in admin_ocr_summary_drafts
        retry_keyboard = ADMIN_OCR_SUMMARY_PREVIEW_KEYBOARD if has_existing_draft else ADMIN_OCR_SUMMARY_INPUT_KEYBOARD

        if len(previous_images) + len(messages) > MAX_OCR_IMAGES:
            await send_new_context_message(
                first.bot,
                first.chat.id,
                "admin_ocr",
                format_admin_ocr_summary_prompt(
                    f"Слишком много фото (уже загружено {len(previous_images)}, максимум {MAX_OCR_IMAGES} всего). "
                    "Подтверди текущий черновик или отмени и начни заново."
                    if previous_images
                    else f"Слишком много фото за раз (максимум {MAX_OCR_IMAGES}). Пришли частями."
                ),
                reply_markup=retry_keyboard,
            )
            return

        new_images, download_error = await download_admin_images(messages)
        if new_images is None:
            await send_new_context_message(
                first.bot,
                first.chat.id,
                "admin_ocr",
                format_admin_ocr_summary_prompt(download_error),
                reply_markup=retry_keyboard,
            )
            return

        images = previous_images + new_images
        admin_ocr_summary_images[first.from_user.id] = images

        upload_label = OCR_STAGE_UPLOAD if len(images) == 1 else f"{OCR_STAGE_UPLOAD} ({len(images)} фото)"
        progress_message = await safe_send_message(
            first.bot,
            first.chat.id,
            format_progress_bar(upload_label, 10),
        )

        async def report_progress(stage: str, percent: int) -> None:
            if progress_message is None:
                return
            try:
                await first.bot.edit_message_text(
                    chat_id=first.chat.id,
                    message_id=progress_message.message_id,
                    text=format_progress_bar(stage, percent),
                )
            except (TelegramBadRequest, TelegramNetworkError):
                logger.debug("Не удалось обновить индикатор прогресса OCR.", exc_info=True)

        try:
            draft = await asyncio.wait_for(
                ocr_service.build_summary_draft(images, progress=report_progress),
                timeout=ocr_service.recognize_timeout,
            )
        except TimeoutError:
            logger.warning("Распознавание сводного фото не уложилось в %s с.", ocr_service.recognize_timeout)
            await send_new_context_message(
                first.bot,
                first.chat.id,
                "admin_ocr",
                format_admin_ocr_summary_prompt(
                    f"Распознавание не уложилось в {ocr_service.recognize_timeout:.0f} с и было прервано. "
                    "Пришли фото поменьше/по одному или увеличь OCR_TIMEOUT_SECONDS."
                ),
                reply_markup=retry_keyboard,
            )
            return
        except OcrEngineError as exc:
            await send_new_context_message(
                first.bot,
                first.chat.id,
                "admin_ocr",
                format_admin_ocr_summary_prompt(f"Не удалось распознать фото: {exc}"),
                reply_markup=retry_keyboard,
            )
            return
        except Exception as exc:
            logger.exception("Ошибка распознавания сводного расписания с фото.")
            await send_new_context_message(
                first.bot,
                first.chat.id,
                "admin_ocr",
                format_admin_ocr_summary_prompt(f"Внутренняя ошибка: {type(exc).__name__}: {exc}"),
                reply_markup=retry_keyboard,
            )
            return

        if progress_message is not None:
            await safe_delete_message(first.bot, first.chat.id, progress_message.message_id)

        admin_ocr_summary_drafts[first.from_user.id] = draft
        preview = format_ocr_summary_preview(draft, html=True, max_length=TELEGRAM_MESSAGE_LIMIT)
        await send_new_context_message(
            first.bot,
            first.chat.id,
            "admin_ocr",
            preview,
            reply_markup=ADMIN_OCR_SUMMARY_PREVIEW_KEYBOARD if draft.can_apply else ADMIN_OCR_SUMMARY_INPUT_KEYBOARD,
        )

    async def process_admin_ocr_json(message: Message, raw_data: str) -> None:
        """Разбирает JSON, распознанный вручную (не Gemini), в тот же черновик сводного листа.

        Не зависит от ocr_service.availability() — этим и ценен как запасной путь,
        когда встроенный OCR недоступен, перегружен или временно забанен Google (429).
        """
        if message.from_user is None:
            return
        if not raw_data.strip():
            await send_new_context_message(
                message.bot,
                message.chat.id,
                "admin_ocr",
                format_admin_ocr_json_prompt("Пришли JSON-файл или JSON-текст сообщением."),
                reply_markup=ADMIN_OCR_JSON_INPUT_KEYBOARD,
            )
            return

        try:
            draft = await ocr_service.build_summary_draft_from_json(raw_data)
        except OcrEngineError as exc:
            await send_new_context_message(
                message.bot,
                message.chat.id,
                "admin_ocr",
                format_admin_ocr_json_prompt(f"Не удалось разобрать: {exc}"),
                reply_markup=ADMIN_OCR_JSON_INPUT_KEYBOARD,
            )
            return
        except Exception as exc:
            logger.exception("Импорт готового JSON расписания упал.")
            await send_new_context_message(
                message.bot,
                message.chat.id,
                "admin_ocr",
                format_admin_ocr_json_prompt(f"Внутренняя ошибка: {type(exc).__name__}: {exc}"),
                reply_markup=ADMIN_OCR_JSON_INPUT_KEYBOARD,
            )
            return

        awaiting_admin_ocr_json.discard(message.from_user.id)
        admin_ocr_summary_drafts[message.from_user.id] = draft
        preview = format_ocr_summary_preview(draft, html=True, max_length=TELEGRAM_MESSAGE_LIMIT)
        await send_new_context_message(
            message.bot,
            message.chat.id,
            "admin_ocr",
            preview,
            reply_markup=ADMIN_OCR_JSON_PREVIEW_KEYBOARD if draft.can_apply else ADMIN_OCR_JSON_INPUT_KEYBOARD,
        )

    async def handle_admin_ocr_json_document(message: Message) -> None:
        if message.document is None:
            await process_admin_ocr_json(message, "")
            return
        try:
            file_info = await message.bot.get_file(message.document.file_id)
            file_bytes = await message.bot.download_file(file_info.file_path)
            raw_data = file_bytes.read().decode("utf-8")
        except Exception as exc:
            await send_new_context_message(
                message.bot,
                message.chat.id,
                "admin_ocr",
                format_admin_ocr_json_prompt(f"Не удалось прочитать документ: {exc}\nПришли JSON-текст сообщением."),
                reply_markup=ADMIN_OCR_JSON_INPUT_KEYBOARD,
            )
            return
        await process_admin_ocr_json(message, raw_data)

    async def download_admin_image(message: Message) -> tuple[bytes | None, str]:
        file_id = ""
        if message.photo:
            file_id = message.photo[-1].file_id
        elif message.document is not None:
            mime_type = (message.document.mime_type or "").lower()
            if not mime_type.startswith("image/"):
                return None, "Это не картинка. Пришли фото расписания или изображение документом."
            if (message.document.file_size or 0) > MAX_OCR_IMAGE_BYTES:
                return None, "Файл слишком большой. Пришли фото поменьше (до 20 МБ)."
            file_id = message.document.file_id
        if not file_id:
            return None, "Не вижу изображения. Пришли фото расписания."

        try:
            file_info = await message.bot.get_file(file_id)
            buffer = await message.bot.download_file(file_info.file_path)
            image_bytes = buffer.read()
            image_bytes = await asyncio.to_thread(compress_image_for_ocr, image_bytes)
            return image_bytes, ""
        except (TelegramBadRequest, TelegramNetworkError, OSError) as exc:
            logger.warning("Не удалось скачать изображение для OCR: %s", exc)
            return None, f"Не удалось скачать изображение: {exc}"

    async def download_admin_images(messages: list[Message]) -> tuple[list[bytes] | None, str]:
        """Скачивает все фото альбома. Если хоть одно не скачалось — прерывает всё целиком.

        Частичный импорт хуже честной ошибки: админ должен понимать, что именно
        распозналось, а не гадать, какого фото не хватает в результате.
        """
        images: list[bytes] = []
        for index, message in enumerate(messages, start=1):
            image_bytes, error = await download_admin_image(message)
            if image_bytes is None:
                prefix = f"Фото {index}/{len(messages)}: " if len(messages) > 1 else ""
                return None, f"{prefix}{error}"
            images.append(image_bytes)
        return images, ""

    @dispatcher.message(F.text)
    async def handle_text_message(message: Message) -> None:
        await register_message_user(message)
        if message.from_user is None or message.text is None:
            return
        await wait_message_rate_limit(message.from_user.id)

        if message.chat.type in GROUP_CHAT_TYPES:
            await register_group_chat(message)
            if message.chat.id not in awaiting_group_subscription_input:
                return
            if message.text.startswith("/"):
                return
            if not await user_can_manage_group(message):
                await send_reply(
                    message,
                    "Настройка группы доступна только администраторам чата или пользователю, добавившему бота."
                )
                return
            subscription_data, error_text = await resolve_subscription_input(message.text.strip())
            if subscription_data is None:
                await message.bot.send_message(message.chat.id, error_text)
                return
            await db.set_user_subscription("telegram", message.chat.id, **subscription_data)
            awaiting_group_subscription_input.discard(message.chat.id)
            await message.bot.send_message(
                message.chat.id,
                "Подписка группы обновлена.\n\n"
                + format_group_subscription_status(
                    subscription_data.get("subscription_type"),
                    subscription_data.get("subscription_title"),
                ),
            )
            return

        owner_target = awaiting_owner_reply.get(message.from_user.id)
        if owner_target is not None and user_is_admin(message.from_user.id):
            stripped = message.text.strip()
            if stripped.casefold() in {"/cancel", "отмена"}:
                awaiting_owner_reply.pop(message.from_user.id, None)
                await send_reply(message, "Ответ пользователю отменён.")
                return
            if stripped.startswith("/"):
                return
            awaiting_owner_reply.pop(message.from_user.id, None)
            await send_admin_reply_to_user(message, owner_target[0], owner_target[1], stripped)
            return

        if getattr(message, "forward_origin", None) and not user_is_admin(message.from_user.id):
            await forward_unhandled_message(message)
            return

        reply_to = getattr(message, "reply_to_message", None)
        raw_text = getattr(message, "text", "") or ""
        from_user = getattr(message, "from_user", None)
        if reply_to and from_user and user_is_admin(from_user.id) and not raw_text.startswith("/"):
            orig_msg_id = getattr(reply_to, "message_id", None)
            context = admin_reply_contexts.get(orig_msg_id) if orig_msg_id is not None else None
            if context:
                t_plat, t_uid, fb_id = context
                await send_admin_reply_to_user(message, t_plat, t_uid, raw_text.strip(), fb_id)
                return
            orig_text = getattr(reply_to, "text", "") or ""
            id_match = re.search(r"\[#(\d+)\]", orig_text)
            if id_match:
                fb = await db.get_feedback_message(int(id_match.group(1)))
                if fb:
                    await send_admin_reply_to_user(message, fb["platform"], fb["user_id"], raw_text.strip(), fb["id"])
                    return
            user_match = re.search(r"ID:\s*<code>(\d+)</code>.*?(Telegram|VK|ВКонтакте)", orig_text, re.IGNORECASE)
            if user_match:
                t_uid = int(user_match.group(1))
                t_plat = "vk" if "vk" in user_match.group(2).lower() or "вконтакте" in user_match.group(2).lower() else "telegram"
                await send_admin_reply_to_user(message, t_plat, t_uid, raw_text.strip())
                return

        if from_user and (from_user.id in awaiting_user_report or from_user.id in awaiting_bugreport or from_user.id in awaiting_feedback):
            if raw_text.startswith("/") and raw_text != "/cancel":
                return
            if raw_text == "/cancel" or raw_text.lower() == "отмена":
                awaiting_user_report.pop(from_user.id, None)
                awaiting_bugreport.discard(from_user.id)
                awaiting_feedback.discard(from_user.id)
                user_report_drafts.pop(from_user.id, None)
                await send_reply(message, "Отправка обращения отменена.")
                return
            r_type = awaiting_user_report.pop(from_user.id, None)
            if not r_type:
                r_type = "bugreport" if from_user.id in awaiting_bugreport else "feedback"
            awaiting_bugreport.discard(from_user.id)
            awaiting_feedback.discard(from_user.id)
            await show_report_draft_confirmation(message, from_user.id, r_type, raw_text.strip())
            return

        if message.from_user.id in awaiting_audience_subscription_input:
            if message.text.startswith("/"):
                return
            audience_data, error_text = await resolve_audience_input(message.text.strip())
            if audience_data is None:
                await prompt_audience_selection(message.bot, message.chat.id, message.from_user.id, error_text)
                return
            await db.set_user_audience_subscription("telegram", message.from_user.id, **audience_data)
            awaiting_audience_subscription_input.discard(message.from_user.id)
            await send_new_context_message(
                message.bot,
                message.chat.id,
                "menu",
                await build_welcome_text(await get_user_record(message.from_user.id), is_editor=await user_is_editor(message.from_user.id)),
                reply_markup=await build_start_keyboard(message.from_user.id),
            )
            return

        text_normalized = message.text.strip().casefold()

        if text_normalized in {"узнать расписание", "расписание"}:
            if not await ensure_group_selected(message.bot, message.chat.id, message.from_user.id):
                return
            await send_schedule_menu(message.bot, message.chat.id)
            return

        if text_normalized in {
            "расписание на сегодня",
            "расписание на завтра",
            "расписание на 2 дня",
            "расписание звонков",
            "найти расписание",
        }:
            if not await ensure_group_selected(message.bot, message.chat.id, message.from_user.id):
                return
            action_map = {
                "расписание на сегодня": "today",
                "расписание на завтра": "tomorrow",
                "расписание на 2 дня": "day_after",
                "расписание звонков": "bells",
                "найти расписание": "find",
            }
            await send_schedule_response(
                message.bot,
                message.chat.id,
                message.from_user.id,
                action_map[text_normalized],
            )
            return

        if user_is_admin(message.from_user.id) and message.from_user.id in awaiting_admin_lesson_input:
            draft = admin_lesson_drafts.get(message.from_user.id, {"step": "group"})
            step = str(draft.get("step") or "group")
            text = message.text.strip()
            if step == "group":
                active_catalog = group_catalog or GroupCatalog(settings.schedule_url, university_url=settings.university_schedule_url, db=db)
                await active_catalog.ensure_loaded()
                if text.isdigit():
                    schedule_id = int(text)
                    group = await active_catalog.get_by_schedule_id(schedule_id)
                    draft.update(
                        {
                            "schedule_id": schedule_id,
                            "group_name": group.group_name if group else str(schedule_id),
                            "step": "subject",
                        }
                    )
                    admin_lesson_drafts[message.from_user.id] = draft
                    await send_new_context_message(
                        message.bot,
                        message.chat.id,
                        "admin_lesson",
                        format_admin_lesson_prompt("subject", draft),
                    )
                    return
                group = await active_catalog.find_group(text)
                if group is None:
                    await send_new_context_message(
                        message.bot,
                        message.chat.id,
                        "admin_lesson",
                        format_admin_lesson_prompt("group", draft, "Группа не найдена."),
                    )
                    return
                draft.update({"schedule_id": group.schedule_id, "group_name": group.group_name, "step": "subject"})
                admin_lesson_drafts[message.from_user.id] = draft
                await send_new_context_message(
                    message.bot,
                    message.chat.id,
                    "admin_lesson",
                    format_admin_lesson_prompt("subject", draft),
                )
                return
            if step == "subject":
                if not text:
                    await send_new_context_message(
                        message.bot,
                        message.chat.id,
                        "admin_lesson",
                        format_admin_lesson_prompt("subject", draft, "Дисциплина не может быть пустой."),
                    )
                    return
                draft.update({"subject": text, "step": "teacher"})
                admin_lesson_drafts[message.from_user.id] = draft
                await send_new_context_message(
                    message.bot,
                    message.chat.id,
                    "admin_lesson",
                    format_admin_lesson_prompt("teacher", draft),
                )
                return
            if step == "teacher":
                if not text:
                    await send_new_context_message(
                        message.bot,
                        message.chat.id,
                        "admin_lesson",
                        format_admin_lesson_prompt("teacher", draft, "Преподаватель не может быть пустым."),
                    )
                    return
                draft.update({"teacher": text, "step": "passed"})
                admin_lesson_drafts[message.from_user.id] = draft
                await send_new_context_message(
                    message.bot,
                    message.chat.id,
                    "admin_lesson",
                    format_admin_lesson_prompt("passed", draft),
                    reply_markup=admin_lesson_input_keyboard(),
                )
                return
            if step == "passed":
                if not text.isdigit():
                    await send_new_context_message(
                        message.bot,
                        message.chat.id,
                        "admin_lesson",
                        format_admin_lesson_prompt("passed", draft, "Нужно число."),
                        reply_markup=admin_lesson_input_keyboard(),
                    )
                    return
                draft.update({"passed": int(text), "step": "total"})
                admin_lesson_drafts[message.from_user.id] = draft
                await send_new_context_message(
                    message.bot,
                    message.chat.id,
                    "admin_lesson",
                    format_admin_lesson_prompt("total", draft),
                )
                return
            if step == "total":
                if not text.isdigit():
                    await send_new_context_message(
                        message.bot,
                        message.chat.id,
                        "admin_lesson",
                        format_admin_lesson_prompt("total", draft, "Нужно число."),
                    )
                    return
                draft.update({"total": int(text), "step": "confirm"})
                admin_lesson_drafts[message.from_user.id] = draft
                await send_new_context_message(
                    message.bot,
                    message.chat.id,
                    "admin_lesson",
                    format_admin_lesson_preview(draft),
                    reply_markup=admin_lesson_confirm_keyboard(),
                )
                return

        if user_is_admin(message.from_user.id) and message.from_user.id in awaiting_admin_lesson_delete_input:
            draft = admin_lesson_delete_drafts.get(message.from_user.id, {"step": "group"})
            step = str(draft.get("step") or "group")
            text = message.text.strip()
            if step == "group":
                active_catalog = group_catalog or GroupCatalog(settings.schedule_url, university_url=settings.university_schedule_url, db=db)
                await active_catalog.ensure_loaded()
                if text.isdigit():
                    schedule_id = int(text)
                    group = await active_catalog.get_by_schedule_id(schedule_id)
                    draft.update(
                        {
                            "schedule_id": schedule_id,
                            "group_name": group.group_name if group else str(schedule_id),
                            "step": "confirm",
                        }
                    )
                    admin_lesson_delete_drafts[message.from_user.id] = draft
                    await send_new_context_message(
                        message.bot,
                        message.chat.id,
                        "admin_lesson_delete",
                        format_admin_lesson_delete_prompt("confirm", draft),
                        reply_markup=admin_lesson_delete_confirm_keyboard(),
                    )
                    return
                group = await active_catalog.find_group(text)
                if group is None:
                    await send_new_context_message(
                        message.bot,
                        message.chat.id,
                        "admin_lesson_delete",
                        format_admin_lesson_delete_prompt("group", draft, "Группа не найдена."),
                    )
                    return
                draft.update({"schedule_id": group.schedule_id, "group_name": group.group_name, "step": "confirm"})
                admin_lesson_delete_drafts[message.from_user.id] = draft
                await send_new_context_message(
                    message.bot,
                    message.chat.id,
                    "admin_lesson_delete",
                    format_admin_lesson_delete_prompt("confirm", draft),
                    reply_markup=admin_lesson_delete_confirm_keyboard(),
                )
                return

        if user_is_admin(message.from_user.id) and message.from_user.id in awaiting_admin_lesson_delete_one_input:
            draft = admin_lesson_delete_one_drafts.get(message.from_user.id, {"step": "group"})
            step = str(draft.get("step") or "group")
            text = message.text.strip()
            if step == "group":
                active_catalog = group_catalog or GroupCatalog(settings.schedule_url, university_url=settings.university_schedule_url, db=db)
                await active_catalog.ensure_loaded()
                if text.isdigit():
                    schedule_id = int(text)
                    group = await active_catalog.get_by_schedule_id(schedule_id)
                    draft.update(
                        {
                            "schedule_id": schedule_id,
                            "group_name": group.group_name if group else str(schedule_id),
                            "step": "subject",
                        }
                    )
                    admin_lesson_delete_one_drafts[message.from_user.id] = draft
                    await send_new_context_message(
                        message.bot,
                        message.chat.id,
                        "admin_lesson_delete_one",
                        format_admin_lesson_delete_one_prompt("subject", draft),
                    )
                    return
                group = await active_catalog.find_group(text)
                if group is None:
                    await send_new_context_message(
                        message.bot,
                        message.chat.id,
                        "admin_lesson_delete_one",
                        format_admin_lesson_delete_one_prompt("group", draft, "Группа не найдена."),
                    )
                    return
                draft.update({"schedule_id": group.schedule_id, "group_name": group.group_name, "step": "subject"})
                admin_lesson_delete_one_drafts[message.from_user.id] = draft
                await send_new_context_message(
                    message.bot,
                    message.chat.id,
                    "admin_lesson_delete_one",
                    format_admin_lesson_delete_one_prompt("subject", draft),
                )
                return
            if step == "subject":
                if not text:
                    await send_new_context_message(
                        message.bot,
                        message.chat.id,
                        "admin_lesson_delete_one",
                        format_admin_lesson_delete_one_prompt("subject", draft, "Дисциплина не может быть пустой."),
                    )
                    return
                draft.update({"subject": text, "step": "teacher"})
                admin_lesson_delete_one_drafts[message.from_user.id] = draft
                await send_new_context_message(
                    message.bot,
                    message.chat.id,
                    "admin_lesson_delete_one",
                    format_admin_lesson_delete_one_prompt("teacher", draft),
                )
                return
            if step == "teacher":
                if not text:
                    await send_new_context_message(
                        message.bot,
                        message.chat.id,
                        "admin_lesson_delete_one",
                        format_admin_lesson_delete_one_prompt("teacher", draft, "Преподаватель не может быть пустым."),
                    )
                    return
                draft.update({"teacher": text, "step": "confirm"})
                admin_lesson_delete_one_drafts[message.from_user.id] = draft
                await send_new_context_message(
                    message.bot,
                    message.chat.id,
                    "admin_lesson_delete_one",
                    format_admin_lesson_delete_one_prompt("confirm", draft),
                    reply_markup=admin_lesson_delete_one_confirm_keyboard(),
                )
                return

        if message.from_user and message.from_user.id in awaiting_custom_donate_stars:
            text = (message.text or "").strip()
            try:
                stars = int(text)
                if not (15 <= stars <= 2000):
                    raise ValueError("out of range")
            except ValueError:
                await send_new_context_message(
                    message.bot,
                    message.chat.id,
                    "donate",
                    "Пожалуйста, введи целое число от 15 до 2000 звёзд. Попробуй ещё раз:",
                    reply_markup=DONATE_CUSTOM_CANCEL_KEYBOARD,
                )
                return

            awaiting_custom_donate_stars.discard(message.from_user.id)
            await clear_context_messages(message.bot, message.chat.id, "donate")
            await send_stars_invoice(message.bot, message.chat.id, message.from_user.id, stars)
            return

        if user_is_admin(message.from_user.id) and message.from_user.id in awaiting_admin_ocr_json:
            # Документ (.json-файл) сюда не долетает — его перехватывает F.document
            # выше (handle_admin_ocr_photo); здесь только текстовая вставка JSON.
            await process_admin_ocr_json(message, (message.text or "").strip())
            return

        if user_is_admin(message.from_user.id) and message.from_user.id in awaiting_admin_import_lessons:
            raw_data = ""
            if message.document:
                try:
                    file_info = await message.bot.get_file(message.document.file_id)
                    file_bytes = await message.bot.download_file(file_info.file_path)
                    raw_data = file_bytes.read().decode("utf-8")
                except Exception as exc:
                    await send_new_context_message(
                        message.bot,
                        message.chat.id,
                        "admin_import_lessons",
                        f"Не удалось прочитать документ: {exc}\nПришли JSON-текст сообщением.",
                        reply_markup=ADMIN_IMPORT_LESSONS_INPUT_KEYBOARD,
                    )
                    return
            elif message.text:
                raw_data = message.text.strip()

            if not raw_data:
                await send_new_context_message(
                    message.bot,
                    message.chat.id,
                    "admin_import_lessons",
                    "Пришли JSON-файл или отправь JSON-текст сообщением.",
                    reply_markup=ADMIN_IMPORT_LESSONS_INPUT_KEYBOARD,
                )
                return

            parsed_data, error_msg = parse_imported_json_payload(raw_data)
            if error_msg or not parsed_data:
                await send_new_context_message(
                    message.bot,
                    message.chat.id,
                    "admin_import_lessons",
                    f"<b>Ошибка обработки JSON:</b>\n{error_msg}\n\nПроверь формат и отправь повторно.",
                    reply_markup=ADMIN_IMPORT_LESSONS_INPUT_KEYBOARD,
                )
                return

            admin_import_lessons_drafts[message.from_user.id] = parsed_data
            awaiting_admin_import_lessons.discard(message.from_user.id)

            active_catalog = search_catalog or group_catalog
            preview_text, _, _ = await format_import_preview(parsed_data, active_catalog, html=True)

            await send_new_context_message(
                message.bot,
                message.chat.id,
                "admin_import_lessons",
                preview_text,
                reply_markup=ADMIN_IMPORT_LESSONS_PREVIEW_KEYBOARD,
            )
            return

        if (
            user_is_admin(message.from_user.id)
            and message.from_user.id in awaiting_admin_broadcast_text
        ):
            draft_text = message.text.strip()
            if not draft_text:
                await send_new_context_message(
                    message.bot,
                    message.chat.id,
                    "admin_broadcast",
                    format_admin_broadcast_prompt("Текст не должен быть пустым."),
                    reply_markup=ADMIN_BROADCAST_INPUT_KEYBOARD,
                )
                return
            awaiting_admin_broadcast_text.discard(message.from_user.id)
            admin_broadcast_drafts[message.from_user.id] = {
                "text": draft_text,
                "target_audience": "all",
            }
            await send_new_context_message(
                message.bot,
                message.chat.id,
                "admin_broadcast",
                format_admin_broadcast_preview(draft_text, target_audience="all"),
                reply_markup=build_admin_broadcast_preview_keyboard("all"),
            )
            return
        if user_is_admin(message.from_user.id) and message.from_user.id in awaiting_admin_user_search:
            query = message.text.strip()
            users = await db.list_users()
            matches = filter_admin_users(users, query)
            awaiting_admin_user_search.discard(message.from_user.id)
            admin_user_search_state.pop(message.from_user.id, None)
            if not matches:
                await send_new_context_message(
                    message.bot,
                    message.chat.id,
                    "admin",
                    (
                        "<b>Поиск пользователя</b>\n\n"
                        f"По запросу <b>{escape(query)}</b> ничего не найдено."
                    ),
                    reply_markup=InlineKeyboardMarkup(
                        inline_keyboard=[
                            [InlineKeyboardButton(text="Искать снова", callback_data="admin:users_search:kind_group")],
                            [InlineKeyboardButton(text="Все пользователи", callback_data="admin:users:kind_group:0")],
                        ]
                    ),
                )
                return
            admin_user_search_state[message.from_user.id] = {"query": query, "sort_mode": "kind_group"}
            text, reply_markup = format_admin_users_list(
                matches,
                sort_mode="kind_group",
                page=0,
                title=f"Результаты поиска: {escape(query)}",
                summary=f"Найдено пользователей: {len(matches)}",
                search_results_mode=True,
            )
            await send_new_context_message(
                message.bot,
                message.chat.id,
                "admin",
                text,
                reply_markup=reply_markup,
            )
            return
        history_mode = awaiting_history_input.get(message.from_user.id)
        if history_mode:
            await try_delete_message(message)
            if history_mode == "group":
                try:
                    group = await group_catalog.find_group(message.text.strip()) if group_catalog else None
                except Exception as exc:
                    logger.warning("Не удалось найти группу для истории: %s", exc)
                    await send_new_context_message(message.bot, message.chat.id, "schedule", "Не удалось проверить группу. Попробуй ещё раз позже.",
                                                   reply_markup=InlineKeyboardMarkup(inline_keyboard=[[InlineKeyboardButton(text="Назад", callback_data="history:cancel")]]))
                    return
                if group is None:
                    await send_new_context_message(message.bot, message.chat.id, "schedule", "Группа не найдена. Попробуй ещё раз.",
                                                   reply_markup=InlineKeyboardMarkup(inline_keyboard=[[InlineKeyboardButton(text="Назад", callback_data="history:cancel")]]))
                    return
                subscription = make_group_subscription(group.group_name, group.schedule_id)
                history_sessions[message.from_user.id] = {"key": subscription["subscription_key"], "title": group.group_name,
                                                          "monday": week_start(today_in_timezone(settings.app_timezone))}
            else:
                try:
                    history_sessions[message.from_user.id]["monday"] = parse_history_date(message.text, today_in_timezone(settings.app_timezone))
                except (KeyError, ValueError):
                    await send_new_context_message(message.bot, message.chat.id, "schedule", "Укажи дату за последние три месяца в формате ДД.ММ.ГГГГ.",
                                                   reply_markup=InlineKeyboardMarkup(inline_keyboard=[[InlineKeyboardButton(text="Назад", callback_data="history:cancel")]]))
                    return
            awaiting_history_input.pop(message.from_user.id, None)
            await show_history(message.bot, message.chat.id, message.from_user.id)
            return
        user = await get_user_record(message.from_user.id)
        if user is None or not user.subscription_key or not user.subscription_title:
            if message.text.startswith("/"):
                await prompt_group_selection(message.bot, message.chat.id)
                return
            if await handle_subscription_input(message.bot, message.chat.id, message.from_user.id, message.text):
                await try_delete_message(message)
            elif (message.chat.id, message.from_user.id) not in teacher_choices:
                await forward_unhandled_message(message)
            return
        if message.from_user.id in awaiting_schedule_search:
            await try_delete_message(message)
            await perform_schedule_search(message.bot, message.chat.id, message.from_user.id, message.text)
            return
        if not message.text.startswith("/"):
            await forward_unhandled_message(message)
        await send_new_context_message(
            message.bot,
            message.chat.id,
            "menu",
            await build_welcome_text(user, is_editor=await user_is_editor(message.from_user.id)),
            reply_markup=await build_start_keyboard(message.from_user.id),
        )

    @dispatcher.message()
    async def handle_other_message(message: Message) -> None:
        await forward_unhandled_message(message)

    @dispatcher.errors()
    async def handle_telegram_errors(event: ErrorEvent, bot: Bot) -> bool:
        error = event.exception
        user_id, chat_id = extract_error_context(event)
        update = event.update
        update_summary = None
        if update.message is not None:
            update_summary = f"сообщение: {(update.message.text or update.message.caption or '')[:150]}"
        elif update.callback_query is not None:
            update_summary = f"кнопка: {update.callback_query.data}"
            # Иначе у пользователя на кнопке ещё ~15 секунд крутятся «часики».
            await safe_callback_answer(update.callback_query, "Произошла ошибка, администратор уже в курсе.", show_alert=False)
        logger.error(
            "Telegram handler failed for chat %s: %s",
            chat_id,
            error,
            exc_info=error,
            extra={"skip_admin_report": True},
        )
        # Пользователь сам закрыл доступ боту — ни ему, ни админу тут писать нечего.
        if isinstance(error, TelegramForbiddenError):
            return True
        if chat_id is not None:
            await notify_user_about_error(bot, chat_id, error)
        try:
            await notify_admin_about_error("telegram", user_id, chat_id, error, update_summary)
        except Exception:
            logger.warning("Не удалось отправить отчёт об ошибке Telegram админу.", exc_info=True)
        return True

    return dispatcher
