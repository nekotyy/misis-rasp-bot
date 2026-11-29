"""Просмотр сохранённого расписания за календарную неделю."""

from __future__ import annotations

import json
from collections import defaultdict
from datetime import date, datetime, timedelta
from html import escape

from src.lesson_counters import normalize_lesson_text, teacher_matches
from src.miniapp_calendar import history_bounds, week_start
from src.models import DaySchedule, Lesson
from src.schedule_archive import ScheduleDayArchive


def parse_history_date(text: str, today: date) -> date:
    try:
        selected = datetime.strptime(text.strip(), "%d.%m.%Y").date()
    except ValueError:
        selected = date.fromisoformat(text.strip())
    first, _ = history_bounds(today)
    if not first <= selected <= today:
        raise ValueError("Дата вне доступного периода")
    return week_start(selected)


async def _merge_college_teacher_days(
    archive: ScheduleDayArchive, by_date: dict[str, list[dict]], title: str, start: date, end: date,
) -> None:
    teacher = normalize_lesson_text(title)
    covered: dict[str, set[str]] = defaultdict(set)
    lessons: dict[str, list[Lesson]] = defaultdict(list)
    for group, completeness, raw in await archive.get_college_group_days(start, end):
        day = DaySchedule.from_dict(json.loads(raw))
        normalized_group = normalize_lesson_text(group)
        if normalized_group in covered[day.date_iso] or (not day.lessons and completeness != "complete"):
            continue
        covered[day.date_iso].add(normalized_group)
        for lesson in day.lessons:
            if teacher_matches(teacher, lesson.teacher):
                lessons[day.date_iso].append(Lesson(lesson.number, lesson.subject, group, lesson.classroom))

    for day_iso in by_date.keys() | lessons.keys():
        entries = by_date.get(day_iso, [])
        archived = next((entry for entry in entries if entry["week_variant"] == 0), None)
        recovered = lessons[day_iso]
        if archived is not None:
            original = DaySchedule.from_dict(archived["content"])
            recovered.extend(lesson for lesson in original.lessons
                             if normalize_lesson_text(lesson.teacher) not in covered[day_iso])
        elif recovered:
            archived = {"week_variant": 0, "completeness": "unknown"}
            by_date.setdefault(day_iso, []).insert(0, archived)
        if archived is not None:
            recovered.sort(key=lambda lesson: (lesson.number, lesson.teacher, lesson.subject, lesson.classroom))
            archived["content"] = DaySchedule(day_iso, day_iso, recovered).to_dict()


async def history_week(
    archive: ScheduleDayArchive,
    key: str,
    title: str,
    monday: date,
    today: date,
    *,
    html: bool = False,
) -> tuple[str, bool, bool]:
    first, last = history_bounds(today)
    monday = week_start(monday)
    if not week_start(first) <= monday <= week_start(today):
        raise ValueError("Неделя вне доступного периода")
    start = max(monday, first)
    end = min(monday + timedelta(days=5), last)
    records = await archive.get_days(key, start, end) if start <= end else []
    by_date: dict[str, list[dict]] = {}
    for record in records:
        by_date.setdefault(record["date_iso"], []).append(record)
    college_teacher = key.startswith(("teacher:", "teacher-pending:")) and not key.startswith("teacher:-")
    if college_teacher and start <= end:
        await _merge_college_teacher_days(archive, by_date, title, start, end)
    relation = "с" if college_teacher else "у"
    weekdays = ("Понедельник", "Вторник", "Среда", "Четверг", "Пятница", "Суббота")
    title_line = f"<b>История расписания:</b> {escape(title)}" if html else f"История расписания: {title}"
    lines = [title_line, f"Неделя: {monday:%d.%m.%Y} — {monday + timedelta(days=5):%d.%m.%Y}"]
    for offset, name in enumerate(weekdays):
        current = monday + timedelta(days=offset)
        day_header = f"<b>{name}, {current:%d.%m.%Y}</b>" if html else f"{name}, {current:%d.%m.%Y}"
        lines.append(f"\n{day_header}")
        if current < first or current > last:
            lines.append("За пределами доступной истории.")
            continue
        entries = by_date.get(current.isoformat(), [])
        if not entries:
            lines.append("Расписание за этот день не сохранено.")
            continue
        for entry in entries:
            day = DaySchedule.from_dict(entry["content"])
            if entry["week_variant"]:
                var_label = "Числитель:" if entry["week_variant"] == 1 else "Знаменатель:"
                lines.append(f"<b>{var_label}</b>" if html else var_label)
            if day.lessons:
                for lesson in sorted(day.lessons, key=lambda item: item.number):
                    if html:
                        lines.append(
                            f"<b>{lesson.number}.</b> в <b>{escape(lesson.classroom)}</b> "
                            f"по <b>{escape(lesson.subject)}</b> {relation} <b>{escape(lesson.teacher)}</b>"
                        )
                    else:
                        lines.append(
                            f"{lesson.number}. в {lesson.classroom} "
                            f"по {lesson.subject} {relation} {lesson.teacher}"
                        )
            else:
                lines.append("Пар нет." if entry["completeness"] == "complete" else "Пары не сохранены.")
    return "\n".join(lines), monday > week_start(first), monday < week_start(today)
