//! Счётчики пар. JSON-файл — источник отображения (как в Python), таблица
//! `lesson_counters` — снимок для поиска и расписания преподавателя, а
//! `daily_lesson_counter_logs` не даёт учесть один день дважды.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use chrono::{NaiveDate, NaiveDateTime};
use rusqlite::Connection;
use serde_json::{json, Value};
use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::UnicodeNormalization;

use crate::format::escape_html;
use crate::integrations::parser::ScheduleParser;
use crate::ScheduleSnapshot;

pub const MAX_FAILED_GROUPS_IN_REPORT: usize = 10;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncResult {
    pub processed: Vec<String>,
    pub skipped_already_done: Vec<String>,
    pub failed: Vec<(String, String)>,
}

impl SyncResult {
    pub fn is_empty(&self) -> bool {
        self.processed.is_empty() && self.skipped_already_done.is_empty() && self.failed.is_empty()
    }
}

/// Файл существует, но не читается: перезаписывать нельзя, иначе сотрутся все счётчики.
#[derive(Debug)]
pub struct ConfigReadError(pub String);

impl std::fmt::Display for ConfigReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

pub fn read_config(path: &Path) -> Result<Value, ConfigReadError> {
    if !path.exists() {
        return Ok(json!({"groups": []}));
    }
    let text = std::fs::read_to_string(path).map_err(|error| {
        ConfigReadError(format!("Не удалось прочитать {}: {error}", path.display()))
    })?;
    let payload: Value = serde_json::from_str(&text)
        .map_err(|error| ConfigReadError(format!("{}: {error}", path.display())))?;
    match payload {
        Value::Array(items) => Ok(json!({"groups": items})),
        Value::Object(mut map) => {
            if !map.contains_key("groups") {
                map.insert("groups".into(), Value::Array(Vec::new()));
            }
            Ok(Value::Object(map))
        }
        other => Err(ConfigReadError(format!(
            "{}: неожиданный формат ({})",
            path.display(),
            match other {
                Value::Null => "null",
                Value::Bool(_) => "bool",
                Value::Number(_) => "number",
                Value::String(_) => "string",
                _ => "value",
            }
        ))),
    }
}

pub fn save_config(path: &Path, data: &Value) -> Result<(), String> {
    atomic_write(path, data)
}

fn atomic_write(path: &Path, data: &Value) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|error| error.to_string())?;
    serde_json::to_writer_pretty(&mut file, data).map_err(|error| error.to_string())?;
    file.persist(path)
        .map_err(|error| error.error.to_string())?;
    Ok(())
}

pub fn normalize_lesson_text(value: &str) -> String {
    let normalized: String = value.nfkc().collect();
    let lowered: String = normalized.as_str().case_fold().collect();
    let replaced = lowered.replace('ё', "е");
    let cleaned: String = replaced
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' || c == '-' || c.is_whitespace() {
                c
            } else {
                ' '
            }
        })
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn is_uncounted_lesson(subject: &str, teacher: &str) -> bool {
    normalize_lesson_text(subject) == "консульт"
        || normalize_lesson_text(teacher) == "консультирующий"
}

fn push_candidate(set: &mut HashSet<String>, value: &str) {
    let normalized = normalize_lesson_text(value);
    let trimmed = normalized.trim_matches(|c: char| c == '-' || c.is_whitespace());
    if !trimmed.is_empty() {
        set.insert(trimmed.to_string());
    }
}

pub fn extract_subject_candidates(value: &str) -> HashSet<String> {
    let mut candidates = HashSet::new();
    let normalized = normalize_lesson_text(value);
    if normalized.is_empty() {
        return candidates;
    }
    push_candidate(&mut candidates, &normalized);
    let simplified = normalized
        .replace(['-', '_'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    push_candidate(&mut candidates, &simplified);

    // "(?:^| )по (?P<subject>.+?)(?: у |$)"
    for segment in segments_after_po(&simplified, true) {
        push_candidate(&mut candidates, &segment);
        let mut words: Vec<&str> = segment.split_whitespace().collect();
        while words
            .first()
            .is_some_and(|word| word.starts_with("консульт") || word.starts_with("консультац"))
        {
            words.remove(0);
        }
        if !words.is_empty() {
            push_candidate(&mut candidates, &words.join(" "));
            push_candidate(&mut candidates, words[words.len() - 1]);
        }
    }
    for segment in segments_after_po(&simplified, false) {
        push_candidate(&mut candidates, &segment);
    }
    candidates
}

/// Приближение двух Python-регулярок: либо "по " с пробелом, либо "по" сразу
/// с текстом. Сегмент заканчивается на " у " или в конце строки.
fn segments_after_po(text: &str, with_space: bool) -> Vec<String> {
    let mut result = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let needle: Vec<char> = if with_space {
        "по ".chars().collect()
    } else {
        "по".chars().collect()
    };
    let mut index = 0;
    while index + needle.len() <= chars.len() {
        let at_boundary = index == 0 || chars[index - 1] == ' ';
        if at_boundary && chars[index..index + needle.len()] == needle[..] {
            let start = index + needle.len();
            if with_space {
                let rest: String = chars[start..].iter().collect();
                let end = rest
                    .find(" у ")
                    .map(|offset| start + rest[..offset].chars().count());
                let segment: String = match end {
                    Some(end) => chars[start..end].iter().collect(),
                    None => rest,
                };
                if !segment.trim().is_empty() {
                    result.push(segment.trim().to_string());
                }
            } else {
                // Вторая регулярка допускает только латиницу/цифры/пробелы/дефис.
                let rest: String = chars[start..].iter().collect();
                let allowed: String = rest
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == ' ' || *c == '_' || *c == '-')
                    .collect();
                if let Some(offset) = allowed.find(" у ") {
                    let segment = &allowed[..offset];
                    if !segment.trim().is_empty() {
                        result.push(segment.trim().to_string());
                    }
                }
            }
        }
        index += 1;
    }
    result
}

pub fn subject_matches(config_subject_norm: &str, lesson_subject: &str) -> bool {
    if config_subject_norm.is_empty() {
        return false;
    }
    let candidates = extract_subject_candidates(lesson_subject);
    if candidates.contains(config_subject_norm) {
        return true;
    }
    let words: Vec<&str> = config_subject_norm.split_whitespace().collect();
    if words.len() == 1 {
        let needle = words[0];
        return candidates
            .iter()
            .any(|candidate| candidate.split_whitespace().any(|word| word == needle));
    }
    false
}

pub fn teacher_matches(config_teacher_norm: &str, lesson_teacher: &str) -> bool {
    let lesson_norm = normalize_lesson_text(lesson_teacher);
    if config_teacher_norm.is_empty() || lesson_norm.is_empty() {
        return false;
    }
    if config_teacher_norm == lesson_norm {
        return true;
    }
    let config_parts: Vec<&str> = config_teacher_norm.split_whitespace().collect();
    let lesson_parts: Vec<&str> = lesson_norm.split_whitespace().collect();
    if let (Some(config_first), Some(lesson_first)) = (config_parts.first(), lesson_parts.first()) {
        if config_first == lesson_first {
            return config_parts.len() == 1 || lesson_norm.contains(config_teacher_norm);
        }
    }
    false
}

/// Группы с настроенными счётчиками прямо из JSON (не из БД).
pub fn configured_groups(path: &Path) -> Vec<(i64, String)> {
    let Ok(data) = read_config(path) else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for group in data["groups"].as_array().into_iter().flatten() {
        let Some(schedule_id) = group.get("schedule_id").and_then(Value::as_i64) else {
            continue;
        };
        let name = group
            .get("group_name")
            .or_else(|| group.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let name = if name.is_empty() {
            format!("Группа #{schedule_id}")
        } else {
            name.to_string()
        };
        result.push((schedule_id, name));
    }
    result
}

fn find_group<'a>(
    data: &'a Value,
    schedule_id: Option<i64>,
    group_name: &str,
) -> Option<&'a Value> {
    let groups = data["groups"].as_array()?;
    for group in groups {
        let name = group
            .get("group_name")
            .or_else(|| group.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !group_name.trim().is_empty() && name.to_lowercase() == group_name.trim().to_lowercase()
        {
            return Some(group);
        }
        if schedule_id.is_some() && group.get("schedule_id").and_then(Value::as_i64) == schedule_id
        {
            return Some(group);
        }
    }
    None
}

fn total_text(value: Option<&Value>) -> (String, bool) {
    match value {
        None => ("##?".into(), true),
        Some(Value::Null) => ("##?".into(), true),
        Some(Value::String(text)) if text.trim() == "##?" => ("##?".into(), true),
        Some(value) => match value.as_i64() {
            Some(total) if total > 0 => (total.to_string(), false),
            _ => ("##?".into(), true),
        },
    }
}

pub fn format_counters_text(
    path: &Path,
    db: &Connection,
    schedule_id: Option<i64>,
    group_name: Option<&str>,
    html: bool,
) -> String {
    let mut json_counters: Vec<Value> = Vec::new();
    if let Ok(data) = read_config(path) {
        if let Some(group) = find_group(&data, schedule_id, group_name.unwrap_or("")) {
            json_counters = group
                .get("subjects")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
        }
    }
    json_counters.retain(|item| {
        !is_uncounted_lesson(
            item.get("display_name")
                .or_else(|| item.get("subject"))
                .and_then(Value::as_str)
                .unwrap_or(""),
            item.get("teacher").and_then(Value::as_str).unwrap_or(""),
        )
    });
    let db_counters = match schedule_id {
        Some(id) => crate::database::list_lesson_counters(db, Some(id)).unwrap_or_default(),
        None => Vec::new(),
    };
    let db_counters: Vec<_> = db_counters
        .into_iter()
        .filter(|row| !is_uncounted_lesson(&row.subject, &row.teacher))
        .collect();

    if json_counters.is_empty() && db_counters.is_empty() {
        return "Список дисциплин пока не настроен.".into();
    }

    let mut lines: Vec<String> = Vec::new();
    if let Some(group_name) = group_name {
        let title = if html {
            escape_html(group_name)
        } else {
            group_name.to_string()
        };
        lines.push(if html {
            format!("Информация для - <b>{title}</b>")
        } else {
            format!("Информация для - {title}")
        });
        lines.push(String::new());
        lines.push("В текущем семестре будут следующие пары:".into());
        lines.push(String::new());
    }

    let mut blocks: Vec<String> = Vec::new();
    let mut has_unspecified = false;
    if !json_counters.is_empty() {
        for item in &json_counters {
            let subject = item
                .get("display_name")
                .or_else(|| item.get("subject"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let teacher = item
                .get("teacher")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let passed = item
                .get("passed")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .max(0);
            let (total, unspecified) = total_text(item.get("total"));
            has_unspecified |= unspecified;
            let (subject, teacher) = if html {
                (
                    format!("<b>{}</b>", escape_html(subject)),
                    escape_html(teacher),
                )
            } else {
                (subject.to_string(), teacher.to_string())
            };
            blocks.push(if teacher.is_empty() {
                format!("{subject}\nПрошло - {passed}, всего - {total}")
            } else {
                format!("{subject}\n{teacher}\nПрошло - {passed}, всего - {total}")
            });
        }
    } else {
        for row in &db_counters {
            let (subject, teacher) = if html {
                (
                    format!("<b>{}</b>", escape_html(&row.subject)),
                    escape_html(&row.teacher),
                )
            } else {
                (row.subject.clone(), row.teacher.clone())
            };
            let total = if row.total_count > 0 {
                row.total_count.to_string()
            } else {
                has_unspecified = true;
                "##?".to_string()
            };
            blocks.push(format!(
                "{subject}\n{teacher}\nПрошло - {}, всего - {total}",
                row.passed_count.max(0)
            ));
        }
    }
    lines.push(blocks.join("\n\n"));

    if has_unspecified {
        lines.push(String::new());
        lines.push(if html {
            "<i>Замечена пара с не указанным итоговым количеством пар (##?). Обратитесь к администратору (<a href=\"https://t.me/nekoty\">t.me/nekoty</a> или <a href=\"https://vk.ru/nekotyy\">vk.ru/nekotyy</a>), чтобы указать итоговое количество пар.</i>".into()
        } else {
            "Замечена пара с не указанным итоговым количеством пар (##?). Обратитесь к администратору (t.me/nekoty или vk.ru/nekotyy), чтобы указать итоговое количество пар.".into()
        });
    }
    lines.join("\n")
}

pub fn apply_increments(
    path: &Path,
    group_name: &str,
    schedule_id: Option<i64>,
    increments: &[(String, String, i64)],
) -> Result<(), String> {
    let increments: Vec<_> = increments
        .iter()
        .filter(|(subject, teacher, count)| *count > 0 && !is_uncounted_lesson(subject, teacher))
        .cloned()
        .collect();
    if increments.is_empty() {
        return Ok(());
    }
    let mut data = read_config(path).map_err(|error| error.to_string())?;
    if !data["groups"].is_array() {
        data["groups"] = json!([]);
    }
    let groups = data["groups"].as_array_mut().unwrap();
    let target_index = groups.iter().position(|group| {
        let name = group
            .get("group_name")
            .or_else(|| group.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        (!group_name.trim().is_empty() && name.to_lowercase() == group_name.trim().to_lowercase())
            || (schedule_id.is_some()
                && group.get("schedule_id").and_then(Value::as_i64) == schedule_id)
    });
    let index = match target_index {
        Some(index) => index,
        None => {
            groups.push(json!({
                "group_name": group_name,
                "schedule_id": schedule_id,
                "subjects": []
            }));
            groups.len() - 1
        }
    };
    if !groups[index]["subjects"].is_array() {
        groups[index]["subjects"] = json!([]);
    }
    let subjects = groups[index]["subjects"].as_array_mut().unwrap();
    for (subject, teacher, count) in increments {
        let subject_norm = normalize_lesson_text(&subject);
        let teacher_norm = normalize_lesson_text(&teacher);
        let mut found = None;
        for (item_index, item) in subjects.iter().enumerate() {
            let item_subject = normalize_lesson_text(
                item.get("display_name")
                    .or_else(|| item.get("subject"))
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            );
            let item_teacher =
                normalize_lesson_text(item.get("teacher").and_then(Value::as_str).unwrap_or(""));
            if subject_matches(&item_subject, &subject)
                && (item_teacher.is_empty() || teacher_matches(&item_teacher, &teacher))
            {
                found = Some(item_index);
                break;
            }
            if item_subject == subject_norm && item_teacher == teacher_norm {
                found = Some(item_index);
                break;
            }
        }
        match found {
            Some(item) => {
                let passed = subjects[item]
                    .get("passed")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                subjects[item]["passed"] = json!(passed + count);
            }
            None => subjects.push(json!({
                "group_name": group_name,
                "subject": subject,
                "display_name": subject,
                "teacher": teacher,
                "passed": count,
                "total": Value::Null
            })),
        }
    }
    atomic_write(path, &data)
}

pub struct ConfigItem {
    pub schedule_id: i64,
    pub subject: String,
    pub teacher: String,
    pub passed: i64,
    pub total: i64,
}

fn parse_counter_item(item: &Value, schedule_id: i64) -> Option<ConfigItem> {
    let subject = item
        .get("subject")
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    let teacher = item
        .get("teacher")
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    if subject.is_empty() || teacher.is_empty() {
        return None;
    }
    let passed = item
        .get("passed")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let total = item
        .get("total")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    Some(ConfigItem {
        schedule_id,
        subject,
        teacher,
        passed,
        total,
    })
}

pub fn config_items(path: &Path, catalog: &crate::group_catalog::GroupCatalog) -> Vec<ConfigItem> {
    let Ok(data) = read_config(path) else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for group in data["groups"].as_array().into_iter().flatten() {
        let schedule_id = match group.get("schedule_id").and_then(Value::as_i64) {
            Some(id) => id,
            None => {
                let name = group
                    .get("group_name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                match catalog.find(name).and_then(|item| item.schedule_id) {
                    Some(id) => id,
                    None => continue,
                }
            }
        };
        if group.get("subject").is_some() && group.get("teacher").is_some() {
            if let Some(item) = parse_counter_item(group, schedule_id) {
                result.push(item);
            }
            continue;
        }
        for counter in group
            .get("subjects")
            .or_else(|| group.get("counters"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(item) = parse_counter_item(counter, schedule_id) {
                result.push(item);
            }
        }
    }
    result
}

pub fn sync_config(
    path: &Path,
    db: &Connection,
    catalog: &crate::group_catalog::GroupCatalog,
    now: &str,
) -> Result<usize, String> {
    let items = config_items(path, catalog);
    let mut active: Vec<(Option<i64>, String, String)> = Vec::new();
    for item in &items {
        let subject_norm = normalize_lesson_text(&item.subject);
        let teacher_norm = normalize_lesson_text(&item.teacher);
        active.push((
            Some(item.schedule_id),
            subject_norm.clone(),
            teacher_norm.clone(),
        ));
        crate::database::upsert_lesson_counter_seed(
            db,
            Some(item.schedule_id),
            &item.subject,
            &item.teacher,
            &subject_norm,
            &teacher_norm,
            item.passed,
            item.total,
            now,
        )
        .map_err(|error| error.to_string())?;
    }
    let deleted = crate::database::delete_lesson_counters_not_in(db, &active)
        .map_err(|error| error.to_string())?;
    Ok(deleted)
}

fn snapshot_has_lessons(snapshot: &ScheduleSnapshot) -> bool {
    snapshot.days.iter().any(|day| {
        day.lessons
            .iter()
            .any(|lesson| !lesson.subject.trim().is_empty())
    })
}

fn pairs_from_snapshot(
    snapshot: &ScheduleSnapshot,
    target: NaiveDate,
) -> Option<Vec<(String, String)>> {
    let days: Vec<(String, Vec<(String, String)>)> = snapshot
        .days
        .iter()
        .map(|day| {
            (
                day.date_iso.clone(),
                day.lessons
                    .iter()
                    .map(|lesson| {
                        (
                            lesson.subject.trim().to_string(),
                            lesson.teacher.trim().to_string(),
                        )
                    })
                    .collect(),
            )
        })
        .collect();
    pairs_from_days(&days, target)
}

/// Дата внутри охваченного периода без пары — это «пар нет»; дата вне
/// периода — «не знаем», такой день нельзя помечать учтённым с нулём.
fn pairs_from_days(
    days: &[(String, Vec<(String, String)>)],
    target: NaiveDate,
) -> Option<Vec<(String, String)>> {
    let target = target.format("%Y-%m-%d").to_string();
    for (date, pairs) in days {
        if date == &target {
            return Some(pairs.clone());
        }
    }
    let mut known: Vec<&str> = days
        .iter()
        .map(|(date, _)| date.as_str())
        .filter(|date| !date.is_empty())
        .collect();
    known.sort_unstable();
    if let (Some(first), Some(last)) = (known.first(), known.last()) {
        if *first <= target.as_str() && target.as_str() <= *last {
            return Some(Vec::new());
        }
    }
    None
}

async fn day_pairs(
    db: &Connection,
    parser: &ScheduleParser,
    schedule_id: Option<i64>,
    source_key: Option<&str>,
    target: NaiveDate,
    now: NaiveDateTime,
) -> Result<Vec<(String, String)>, String> {
    let mut site_error: Option<String> = None;
    if let Some(schedule_id) = schedule_id {
        match parser.parse(schedule_id, now).await {
            Ok((snapshot, _)) if snapshot_has_lessons(&snapshot) && !snapshot.days.is_empty() => {
                if let Some(pairs) = pairs_from_snapshot(&snapshot, target) {
                    return Ok(pairs);
                }
            }
            Ok(_) => {}
            Err(error) => site_error = Some(error.to_string()),
        }
        if let Ok(Some(cached)) =
            crate::database::latest_snapshot(db, "current", Some(schedule_id), None)
        {
            if let Some(pairs) = pairs_from_snapshot(&cached.content, target) {
                return Ok(pairs);
            }
        }
    } else if let Some(source_key) = source_key {
        if let Ok(Some(cached)) =
            crate::database::latest_snapshot(db, "current", None, Some(source_key))
        {
            if let Some(pairs) = pairs_from_snapshot(&cached.content, target) {
                return Ok(pairs);
            }
        }
    } else {
        return Ok(Vec::new());
    }
    if let Some(error) = site_error {
        return Err(error);
    }
    if schedule_id.is_none() {
        return Ok(Vec::new());
    }
    Err(format!(
        "нет данных за {} ни на сайте, ни в кэше",
        target.format("%Y-%m-%d")
    ))
}

struct Source {
    schedule_id: Option<i64>,
    source_key: Option<String>,
    group_name: String,
}

/// Считает пары за дату по всем настроенным группам, группам каталога и
/// OCR-группам со снимком. Повторный запуск не задваивает учтённое.
pub async fn sync_for_date(
    path: &Path,
    db: &mut Connection,
    parser: &ScheduleParser,
    target: NaiveDate,
    now: NaiveDateTime,
) -> SyncResult {
    let mut result = SyncResult::default();
    let mut sources: Vec<Source> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let register = |source: Source, sources: &mut Vec<Source>, seen: &mut HashSet<String>| {
        let key = match source.schedule_id {
            Some(id) => format!("sid:{id}"),
            None => format!(
                "key:{}",
                source
                    .source_key
                    .clone()
                    .unwrap_or_else(|| source.group_name.clone())
            ),
        };
        if seen.insert(key) {
            sources.push(source);
        }
    };
    for (schedule_id, group_name) in configured_groups(path) {
        register(
            Source {
                schedule_id: Some(schedule_id),
                source_key: None,
                group_name,
            },
            &mut sources,
            &mut seen,
        );
    }
    if let Ok(groups) = crate::group_catalog::load_groups(db) {
        for group in groups {
            if let Some(schedule_id) = group.schedule_id {
                register(
                    Source {
                        schedule_id: Some(schedule_id),
                        source_key: None,
                        group_name: group.group_name,
                    },
                    &mut sources,
                    &mut seen,
                );
            }
        }
    }
    if let Ok(pending) = crate::database::pending_group_sources(db) {
        for (source_key, group_name) in pending {
            register(
                Source {
                    schedule_id: None,
                    source_key: Some(source_key),
                    group_name,
                },
                &mut sources,
                &mut seen,
            );
        }
    }

    let now_text = now.format("%Y-%m-%dT%H:%M:%S").to_string();
    for source in sources {
        let date_iso = target.format("%Y-%m-%d").to_string();
        match crate::database::is_daily_counter_processed(db, &date_iso, &source.group_name) {
            Ok(true) => {
                result.skipped_already_done.push(source.group_name);
                continue;
            }
            Ok(false) => {}
            Err(error) => {
                result
                    .failed
                    .push((source.group_name.clone(), error.to_string()));
                continue;
            }
        }
        let pairs = day_pairs(
            db,
            parser,
            source.schedule_id,
            source.source_key.as_deref(),
            target,
            now,
        )
        .await;
        let pairs = match pairs {
            Ok(pairs) => pairs,
            Err(error) => {
                result.failed.push((source.group_name.clone(), error));
                continue;
            }
        };
        let mut counts: HashMap<(String, String), i64> = HashMap::new();
        for (subject, teacher) in pairs {
            if !subject.is_empty() {
                *counts.entry((subject, teacher)).or_insert(0) += 1;
            }
        }
        if !counts.is_empty() {
            let increments: Vec<(String, String, i64)> = counts
                .into_iter()
                .map(|((subject, teacher), count)| (subject, teacher, count))
                .collect();
            if let Err(error) =
                apply_increments(path, &source.group_name, source.schedule_id, &increments)
            {
                result.failed.push((source.group_name.clone(), error));
                continue;
            }
        }
        if let Err(error) = crate::database::mark_daily_counter_processed(
            db,
            &date_iso,
            &source.group_name,
            &now_text,
        ) {
            result
                .failed
                .push((source.group_name.clone(), error.to_string()));
            continue;
        }
        result.processed.push(source.group_name);
    }
    result
}

pub fn format_sync_report(result: &SyncResult, target: NaiveDate, html: bool) -> String {
    let date = target.format("%Y-%m-%d").to_string();
    let title = format!(
        "Ручной подсчёт пар за {}",
        crate::format::human_date(
            &date,
            target.format("%Y").to_string().parse().unwrap_or(2026)
        )
    );
    let mut lines = vec![
        if html {
            format!("<b>{title}</b>")
        } else {
            title
        },
        String::new(),
    ];
    if result.is_empty() {
        lines.push("Нет ни одной группы для подсчёта.".into());
        return lines.join("\n");
    }
    lines.push(format!("Учтено групп: {}", result.processed.len()));
    if !result.skipped_already_done.is_empty() {
        lines.push(format!(
            "Уже было учтено раньше (пропущено, чтобы не задвоить): {}",
            result.skipped_already_done.len()
        ));
    }
    if !result.failed.is_empty() {
        lines.push(format!("Ошибок: {}", result.failed.len()));
        for (group, error) in result.failed.iter().take(MAX_FAILED_GROUPS_IN_REPORT) {
            let group = if html {
                escape_html(group)
            } else {
                group.clone()
            };
            let error: String = error.chars().take(80).collect();
            let error = if html { escape_html(&error) } else { error };
            lines.push(format!("• {group}: {error}"));
        }
        if result.failed.len() > MAX_FAILED_GROUPS_IN_REPORT {
            lines.push(format!(
                "…и ещё {}",
                result.failed.len() - MAX_FAILED_GROUPS_IN_REPORT
            ));
        }
        lines.push(
            "Группы с ошибкой можно пересчитать повторным запуском — учтённые не задвоятся.".into(),
        );
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalization_and_matching_follow_python() {
        assert_eq!(normalize_lesson_text("  Информатика  "), "информатика");
        assert_eq!(
            normalize_lesson_text("Физ-ра (1 подгруппа)"),
            "физ-ра 1 подгруппа"
        );
        assert!(is_uncounted_lesson("Консульт.", "Иванов И. И."));
        assert!(is_uncounted_lesson("Математика", "Консультирующий"));
        assert!(subject_matches("информатика", "Информатика (1 подгруппа)"));
        assert!(subject_matches("литература", "Литература"));
        assert!(teacher_matches("волошина н в", "Волошина Н. В."));
        assert!(teacher_matches("волошина", "Волошина Н. В."));
        assert!(!teacher_matches("волошина", "Левченко Т. Н."));
    }

    #[test]
    fn increments_update_matching_subject_and_create_new() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("counters.json");
        std::fs::write(
            &path,
            r#"{"groups":[{"schedule_id":600,"group_name":"ИСП-25-1","subjects":[
                {"subject":"Информатика","teacher":"Спицына О. И.","passed":9,"total":11}
            ]}]}"#,
        )
        .unwrap();
        apply_increments(
            &path,
            "ИСП-25-1",
            Some(600),
            &[
                (
                    "Информатика (1 подгруппа)".into(),
                    "Спицына О. И.".into(),
                    2,
                ),
                ("Литература".into(), "Волошина Н. В.".into(), 1),
                ("Консульт.".into(), "Иванов".into(), 5),
            ],
        )
        .unwrap();
        let data = read_config(&path).unwrap();
        let subjects = data["groups"][0]["subjects"].as_array().unwrap();
        assert_eq!(subjects.len(), 2);
        assert_eq!(subjects[0]["passed"], 11);
        assert_eq!(subjects[1]["subject"], "Литература");
        assert_eq!(subjects[1]["passed"], 1);
        assert!(subjects[1]["total"].is_null());
        let text = format_counters_text(
            &path,
            &Connection::open_in_memory().unwrap(),
            Some(600),
            Some("ИСП-25-1"),
            true,
        );
        assert!(text.contains("<b>Информатика</b>"));
        assert!(text.contains("Прошло - 11, всего - 11"));
        assert!(text.contains("##?"));
    }

    #[test]
    fn day_pairs_treats_gap_inside_period_as_empty() {
        let days = vec![
            (
                "2026-11-09".into(),
                vec![("Математика".into(), "Иванов".into())],
            ),
            (
                "2026-11-11".into(),
                vec![("Физика".into(), "Петров".into())],
            ),
        ];
        let target = NaiveDate::from_ymd_opt(2026, 11, 10).unwrap();
        assert_eq!(pairs_from_days(&days, target), Some(Vec::new()));
        let outside = NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        assert_eq!(pairs_from_days(&days, outside), None);
    }

    #[test]
    fn report_mentions_failures_and_retry() {
        let result = SyncResult {
            processed: vec!["ИСП-25-1".into()],
            skipped_already_done: vec!["ТЭОР-25-1".into()],
            failed: vec![("БПИ-24".into(), "нет данных".into())],
        };
        let report =
            format_sync_report(&result, NaiveDate::from_ymd_opt(2026, 11, 9).unwrap(), true);
        assert!(report.contains("<b>Ручной подсчёт пар за 9 ноября 2026 года</b>"));
        assert!(report.contains("Учтено групп: 1"));
        assert!(report.contains("Ошибок: 1"));
        assert!(report.contains("БПИ-24: нет данных"));
    }
}
