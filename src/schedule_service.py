from __future__ import annotations

from datetime import date, datetime, timedelta
from html import escape

from src.models import ChangeSummary, DaySchedule, Lesson, ScheduleSnapshot, UserRecord
from src.parser import ScheduleParser
from src.schedule_sources import university_kind
from src.university_subgroups import filter_content, filter_day, filter_snapshot

# Насколько долго валидный непустой кэш защищает источник от перезаписи пустым
# результатом с сайта: после падения сайт иногда отвечает 200 с пустой таблицей
# вместо ошибки, и без этой защиты фоновая синхронизация тут же затирает
# валидный кэш "текущего" расписания, а бот начинает показывать "пар нет".
EMPTY_FETCH_GRACE_PERIOD = timedelta(hours=12)


def snapshot_is_all_empty(snapshot: ScheduleSnapshot) -> bool:
    return bool(snapshot.days) and all(not day.lessons for day in snapshot.days)


def content_has_lessons(content: dict) -> bool:
    return any(day.get("lessons") for day in content.get("days", []))


def looks_like_stale_site_glitch(previous_current: dict | None, snapshot: ScheduleSnapshot) -> bool:
    """Похоже ли, что сайт после сбоя вернул 200 с пустым расписанием вместо ошибки.

    True, если новый снимок пуст на всех днях, а предыдущий "текущий" снимок того же
    источника не старше EMPTY_FETCH_GRACE_PERIOD и содержал реальные пары — именно
    такая картина наблюдалась после восстановления сайта расписания.
    """
    if previous_current is None or not snapshot_is_all_empty(snapshot):
        return False
    if not content_has_lessons(previous_current["content"]):
        return False
    try:
        previous_fetched_at = datetime.fromisoformat(previous_current["fetched_at"])
    except (TypeError, ValueError):
        return False
    return datetime.now() - previous_fetched_at < EMPTY_FETCH_GRACE_PERIOD

MONTHS_RU = {
    1: "января",
    2: "февраля",
    3: "марта",
    4: "апреля",
    5: "мая",
    6: "июня",
    7: "июля",
    8: "августа",
    9: "сентября",
    10: "октября",
    11: "ноября",
    12: "декабря",
}


def university_week_name(variant: int | None) -> str:
    return {1: "Числитель", 2: "Знаменатель"}.get(variant, "неделя не определена")


def university_current_week(content: dict, *, today: date | None = None) -> int | None:
    """Неделя с сайта с календарным сдвигом от даты сохранённого снимка."""
    variant = next((day.get("current_week_variant") for day in content.get("days", [])
                    if day.get("current_week_variant") in (1, 2)), None)
    if variant is None:
        return None
    try:
        fetched = datetime.fromisoformat(content["fetched_at"]).date()
    except (KeyError, TypeError, ValueError):
        return None
    current = today or datetime.now().date()
    delta = ((current - timedelta(days=current.weekday())) - (fetched - timedelta(days=fetched.weekday()))).days // 7
    return 3 - variant if delta % 2 else variant


def day_from_content(raw: dict, *, fetched_at: str | None = None) -> DaySchedule:
    return DaySchedule(
        date_label=raw["date_label"], date_iso=raw["date_iso"],
        lessons=[Lesson(number=item["number"], subject=item["subject"], teacher=item["teacher"], classroom=item["classroom"])
                 for item in raw.get("lessons", [])],
        week_variant=raw.get("week_variant"),
        current_week_variant=university_current_week({"days": [raw], "fetched_at": fetched_at}),
    )


def university_week_header(day: DaySchedule, *, html: bool = False, subgroup: int | None = None) -> str:
    if day.week_variant not in (1, 2):
        return ""
    selected = university_week_name(day.week_variant)
    current = university_week_name(day.current_week_variant)
    personal = (f"\nПодгруппа: <b>{subgroup}</b>" if html else f"\nПодгруппа: {subgroup}") if subgroup is not None else ""
    if html:
        return f"<b>{selected}</b>\nУчимся по: <b>{current}</b>\nВыбрано: <b>{selected}</b>{personal}\n\n"
    return f"{selected}\nУчимся по: {current}\nВыбрано: {selected}{personal}\n\n"


def format_human_date(date_val: str | None, default_year: int | None = None) -> str:
    if not date_val:
        return ""
    val = str(date_val).strip()

    # If YYYY-MM-DD
    if len(val) >= 10 and val[4] == "-" and val[7] == "-":
        try:
            parts = val.split("-")
            year = int(parts[0])
            month = int(parts[1])
            day = int(parts[2][:2])
            month_name = MONTHS_RU.get(month, f"{month:02d}")
            return f"{day} {month_name} {year} года"
        except (ValueError, IndexError):
            pass

    # If DD.MM or DD.MM.YYYY
    if "." in val:
        parts = val.split(".")
        try:
            day = int(parts[0])
            month = int(parts[1])
            month_name = MONTHS_RU.get(month, f"{month:02d}")
            if len(parts) >= 3 and len(parts[2]) >= 4:
                year = int(parts[2][:4])
                return f"{day} {month_name} {year} года"
            curr_year = default_year or datetime.now().year
            return f"{day} {month_name} {curr_year} года"
        except (ValueError, IndexError):
            pass

    return val


class ScheduleFormatter:
    @staticmethod
    def format_day(day: DaySchedule) -> str:
        human_label = format_human_date(day.date_label or day.date_iso)
        if not day.lessons:
            return f"{human_label}\nПар нет."
        lines = [human_label]
        for lesson in sorted(day.lessons, key=lambda item: item.number):
            lines.append(
                f"{lesson.number}. {lesson.subject} | {lesson.teacher} | ауд. {lesson.classroom}"
            )
        return "\n".join(lines)

    @staticmethod
    def format_day_card(
        day: DaySchedule, title: str, *, subgroup: int | None = None, empty_text: str = "Пар нет.",
    ) -> str:
        day = filter_day(day, subgroup)
        human_label = escape(format_human_date(day.date_label or day.date_iso))
        if not day.lessons:
            return university_week_header(day, html=True, subgroup=subgroup) + f"Расписание на {human_label}\n\n{escape(empty_text)}"

        lines = [f"Расписание на {human_label}", ""]
        for lesson in sorted(day.lessons, key=lambda item: item.number):
            lines.append(
                f"<b>{lesson.number}.</b> в <b>{escape(lesson.classroom)}</b> "
                f"по <b>{escape(lesson.subject)}</b> у <b>{escape(lesson.teacher)}</b>"
            )
        return university_week_header(day, html=True, subgroup=subgroup) + "\n".join(lines)

    @staticmethod
    def format_day_plain(day: DaySchedule, *, subgroup: int | None = None, empty_text: str = "Пар нет.") -> str:
        day = filter_day(day, subgroup)
        human_label = format_human_date(day.date_label or day.date_iso)
        if not day.lessons:
            return university_week_header(day, subgroup=subgroup) + f"Расписание на {human_label}\n\n{empty_text}"
        lines = [f"Расписание на {human_label}", ""]
        for lesson in sorted(day.lessons, key=lambda item: item.number):
            lines.append(f"{lesson.number}. в {lesson.classroom} по {lesson.subject} у {lesson.teacher}")
        return university_week_header(day, subgroup=subgroup) + "\n".join(lines)

    @staticmethod
    def format_range(days: list[DaySchedule], title: str | None = None) -> str:
        blocks = [ScheduleFormatter.format_day(day) for day in days]
        if title:
            return f"{title}\n\n" + "\n\n".join(blocks)
        return "\n\n".join(blocks)

    @staticmethod
    def format_search_snapshot(title: str, content: dict, days_count: int = 3, *, html: bool = False) -> str:
        """Показывает не весь известный снимок, а только ближайшие `days_count` дней.

        У препода снимок собирается из всех его групп сразу (`build_teacher_schedule_snapshot`)
        и может охватывать очень широкий диапазон дат; у группы из OCR-фото список дней
        со временем только растёт, потому что новые фото вливаются в старые (`merge_ocr_days`),
        а не заменяют их. Без ограничения предпросмотр при поиске превращался в "вообще все
        пары за всё время" вместо разумного окна на ближайшие дни.

        `html=True` (Telegram) отдаёт тот же вид, что и обычное расписание (`format_day_card`):
        жирным номер/кабинет/предмет/препод, значения экранированы — без этого текст,
        пришедший с сайта или распознанный OCR, мог сломать разбор HTML и письмо вообще
        не доходило до пользователя. `html=False` (VK) — как `format_day_plain`.
        """
        safe_title = escape(title) if html else title
        lines = [f"Расписание для {safe_title}", ""]
        today = datetime.now().date().isoformat()
        days = sorted(
            (day for day in content.get("days", []) if str(day.get("date_iso") or "") >= today),
            key=lambda day: str(day.get("date_iso") or ""),
        )[:days_count]
        added_any = False
        for day in days:
            lessons = sorted(day.get("lessons", []), key=lambda item: item["number"])
            if not lessons:
                continue
            added_any = True
            if day.get("week_variant") in (1, 2):
                parsed = day_from_content(day, fetched_at=content.get("fetched_at"))
                lines.append(ScheduleFormatter.format_day_card(parsed, "") if html else ScheduleFormatter.format_day_plain(parsed))
                lines.append("")
                continue
            raw_date = day.get("date_label") or day.get("date_iso") or ""
            human_date = format_human_date(raw_date)
            lines.append(escape(human_date) if html else human_date)
            for lesson in lessons:
                if html:
                    lines.append(
                        f"<b>{lesson['number']}.</b> в <b>{escape(str(lesson['classroom']))}</b> "
                        f"по <b>{escape(str(lesson['subject']))}</b> у <b>{escape(str(lesson['teacher']))}</b>"
                    )
                else:
                    lines.append(
                        f"{lesson['number']}. в {lesson['classroom']} "
                        f"по {lesson['subject']} у {lesson['teacher']}"
                    )
            lines.append("")
        if not added_any:
            lines.append("Пар нет.")
        elif lines[-1] == "":
            lines.pop()
        return "\n".join(lines)


class ScheduleComparator:
    @staticmethod
    def compare(previous: dict | None, current: ScheduleSnapshot, *, subgroup: int | None = None,
                notify_cancellations: bool = False) -> ChangeSummary | None:
        if previous is None:
            return None
        if subgroup is not None:
            previous = dict(previous, content=filter_content(previous["content"], subgroup))
            current = filter_snapshot(current, subgroup)

        prev_days = {day["date_iso"]: day for day in previous["content"]["days"]}
        current_days = {day.date_iso: day for day in current.days}
        today = datetime.now().date()
        days_to_check = 3 if today.weekday() == 5 else 2
        allowed_dates = {
            (today + timedelta(days=offset)).isoformat()
            for offset in range(days_to_check)
        }

        changed_dates: list[str] = []
        payload: dict[str, str] = {}
        changed_days: list[DaySchedule] = []

        for date_iso, day in current_days.items():
            if date_iso not in allowed_dates:
                continue
            prev_day = prev_days.get(date_iso)
            if not day.lessons and (not notify_cancellations or not prev_day or not prev_day.get("lessons")):
                continue
            if (notify_cancellations and not day.lessons) or ScheduleComparator._day_changed(prev_day, day):
                changed_dates.append(day.date_label)
                payload[day.date_label] = ScheduleFormatter.format_day_plain(day, subgroup=subgroup)
                changed_days.append(day)

        if not changed_dates:
            return None

        plain_blocks = ["Обнаружены изменения в расписании!"]
        telegram_blocks = ["<b>Обнаружены изменения в расписании!</b>"]
        for day in changed_days:
            plain_blocks.extend(["", payload[day.date_label]])
            telegram_blocks.extend(["", ScheduleFormatter.format_day_card(day, day.date_label, subgroup=subgroup)])

        return ChangeSummary(
            changed_dates=changed_dates,
            message="\n".join(plain_blocks),
            payload=payload,
            telegram_message="\n".join(telegram_blocks),
            vk_message="\n".join(plain_blocks),
        )

    @staticmethod
    def _day_changed(prev_day: dict | None, current_day: DaySchedule) -> bool:
        # Список (мультимножество), а не dict, намеренно: dict, ключом которого был бы
        # номер пары, схлопнул бы две разные пары с одинаковым номером в один слот —
        # ровно так бывает у личного расписания препода, где в один день пара №1 может
        # идти сразу в нескольких его группах. Сортировка снимает и другую сторону той
        # же проблемы: чувствительность к порядку, в котором пары пришли на вход.
        current_list = sorted(
            (lesson.number, lesson.subject, lesson.teacher, lesson.classroom)
            for lesson in current_day.lessons
        )

        if prev_day is None:
            return bool(current_list)

        prev_list = sorted(
            (lesson["number"], lesson["subject"], lesson["teacher"], lesson["classroom"])
            for lesson in prev_day["lessons"]
        )
        if not current_list:
            return False
        return prev_list != current_list


def filter_days(snapshot: ScheduleSnapshot, days_count: int) -> list[DaySchedule]:
    today = datetime.now().date().isoformat()
    future_days = [day for day in snapshot.days if day.date_iso >= today]
    return future_days[:days_count]


def _offset_date_iso(offset: int) -> str:
    return (datetime.now().date() + timedelta(days=offset)).isoformat()


def get_day_by_offset(snapshot: ScheduleSnapshot, offset: int) -> DaySchedule | None:
    """День, чья дата ровно сегодня+offset — а не offset-й по счёту день из имеющихся.

    Если в снимке нет данных именно на этот календарный день (например, фото
    для OCR не покрыло сегодняшний день, а покрыло только завтрашний), это
    должно означать «нет данных на сегодня», а не подставлять ближайший
    следующий день под чужим ярлыком.
    """
    target_date = _offset_date_iso(offset)
    for day in snapshot.days:
        if day.date_iso == target_date:
            return day
    return None


def get_day_by_offset_from_content(content: dict, offset: int) -> DaySchedule | None:
    target_date = _offset_date_iso(offset)
    for day in content.get("days", []):
        if day.get("date_iso", "") != target_date:
            continue
        return day_from_content(day, fetched_at=content.get("fetched_at"))
    return None


def university_subscription_url(user: UserRecord | None, parser: ScheduleParser) -> str:
    if user is None:
        return ""
    if user.schedule_id is not None and user.schedule_id < 0:
        return parser.build_schedule_url(user.schedule_id)
    url = user.subscription_url or ""
    return url if university_kind(url) else ""


async def university_day_variant(parser: ScheduleParser, url: str, date_iso: str, variant: int) -> DaySchedule | None:
    # Дата зашита в кнопку: после полуночи она всё ещё открывает тот же день.
    datetime.strptime(date_iso, "%Y-%m-%d")
    if variant == 0:
        snapshot, _ = await parser.parse_from_url(url)
    else:
        snapshot = await parser.parse_university_variant(url, variant, date_iso)
    return next((day for day in snapshot.days if day.date_iso == date_iso), None)
