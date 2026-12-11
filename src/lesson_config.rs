//! Правка JSON-конфига счётчиков из админки: добавление, изменение, удаление
//! и импорт пар. Форматы и подписи повторяют `web_configurator/lesson_editor.py`.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::format::escape_html;
use crate::group_catalog::GroupCatalog;
use crate::lesson_counters::{normalize_lesson_text, subject_matches, teacher_matches};

#[derive(Debug, Clone, PartialEq)]
pub struct SubjectInput {
    pub schedule_id: i64,
    pub group_name: String,
    pub subject: String,
    pub teacher: String,
    pub passed: i64,
    pub total: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ImportedGroup {
    pub schedule_id: Option<i64>,
    pub group_name: String,
    pub subjects: Vec<ImportedSubject>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ImportedSubject {
    pub subject: String,
    pub teacher: String,
    pub passed: i64,
    pub total: i64,
}

/// Добавляет пару или заменяет существующую. Возвращает true, если запись
/// заменена, false — если добавлена.
pub fn upsert_subject(payload: &mut Value, input: &SubjectInput) -> bool {
    if !payload["groups"].is_array() {
        payload["groups"] = json!([]);
    }
    let groups = payload["groups"].as_array_mut().unwrap();
    let index = groups.iter().position(|group| {
        group.get("schedule_id").and_then(Value::as_i64) == Some(input.schedule_id)
    });
    let index = match index {
        Some(index) => index,
        None => {
            groups.push(json!({
                "schedule_id": input.schedule_id,
                "group_name": input.group_name,
                "subjects": []
            }));
            groups.len() - 1
        }
    };
    if !groups[index]["subjects"].is_array() {
        groups[index]["subjects"] = json!([]);
    }
    groups[index]["group_name"] = json!(input.group_name);
    let subjects = groups[index]["subjects"].as_array_mut().unwrap();
    let subject_norm = normalize_lesson_text(&input.subject);
    let teacher_norm = normalize_lesson_text(&input.teacher);
    for item in subjects.iter_mut() {
        let item_subject = item.get("subject").and_then(Value::as_str).unwrap_or("");
        let item_teacher = item.get("teacher").and_then(Value::as_str).unwrap_or("");
        if subject_matches(&subject_norm, item_subject)
            && teacher_matches(&teacher_norm, item_teacher)
        {
            *item = json!({
                "subject": input.subject,
                "teacher": input.teacher,
                "passed": input.passed,
                "total": input.total
            });
            return true;
        }
    }
    subjects.push(json!({
        "subject": input.subject,
        "teacher": input.teacher,
        "passed": input.passed,
        "total": input.total
    }));
    false
}

pub fn delete_group(payload: &mut Value, schedule_id: i64) -> usize {
    let Some(groups) = payload["groups"].as_array_mut() else {
        return 0;
    };
    let before = groups.len();
    groups.retain(|group| group.get("schedule_id").and_then(Value::as_i64) != Some(schedule_id));
    before - groups.len()
}

pub fn delete_subject(
    payload: &mut Value,
    schedule_id: i64,
    subject: &str,
    teacher: &str,
) -> usize {
    let Some(groups) = payload["groups"].as_array_mut() else {
        return 0;
    };
    let Some(group) = groups
        .iter_mut()
        .find(|group| group.get("schedule_id").and_then(Value::as_i64) == Some(schedule_id))
    else {
        return 0;
    };
    let Some(subjects) = group["subjects"].as_array_mut() else {
        return 0;
    };
    let subject_norm = normalize_lesson_text(subject);
    let teacher_norm = normalize_lesson_text(teacher);
    let before = subjects.len();
    subjects.retain(|item| {
        let item_subject = item.get("subject").and_then(Value::as_str).unwrap_or("");
        let item_teacher = item.get("teacher").and_then(Value::as_str).unwrap_or("");
        !(subject_matches(&subject_norm, item_subject)
            && teacher_matches(&teacher_norm, item_teacher))
    });
    before - subjects.len()
}

/// Разбирает присланный JSON с парами. Поддерживает список групп, объект с
/// `groups`/`counters` и одиночную группу.
pub fn parse_import(raw: &str) -> Result<Vec<ImportedGroup>, String> {
    let payload: Value =
        serde_json::from_str(raw).map_err(|error| format!("Ошибка парсинга JSON: {error}"))?;
    let groups = match &payload {
        Value::Array(items) => items.clone(),
        Value::Object(map) => {
            let list = map
                .get("groups")
                .or_else(|| map.get("counters"))
                .and_then(Value::as_array)
                .cloned();
            match list {
                Some(list) => list,
                None => {
                    if ["subject", "subjects", "schedule_id", "group_name"]
                        .iter()
                        .any(|key| map.contains_key(*key))
                    {
                        vec![payload.clone()]
                    } else {
                        return Err("В JSON не найдено списка групп ('groups').".into());
                    }
                }
            }
        }
        _ => return Err("JSON должен быть объектом или списком групп.".into()),
    };
    let mut imported = Vec::new();
    for group in groups {
        let Some(group) = group.as_object() else {
            continue;
        };
        let schedule_id = group.get("schedule_id").and_then(Value::as_i64);
        let group_name = group
            .get("group_name")
            .or_else(|| group.get("group"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let raw_subjects = group
            .get("subjects")
            .or_else(|| group.get("counters"))
            .cloned()
            .unwrap_or_else(|| json!([]));
        let raw_subjects = match raw_subjects {
            Value::Array(items) => items,
            Value::Object(map) => vec![Value::Object(map)],
            _ => Vec::new(),
        };
        let mut subjects = Vec::new();
        for item in raw_subjects {
            let subject = item
                .get("subject")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let teacher = item
                .get("teacher")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if subject.is_empty() || teacher.is_empty() {
                continue;
            }
            subjects.push(ImportedSubject {
                subject: subject.to_string(),
                teacher: teacher.to_string(),
                passed: item
                    .get("passed")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    .max(0),
                total: item
                    .get("total")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    .max(0),
            });
        }
        if !subjects.is_empty() {
            imported.push(ImportedGroup {
                schedule_id,
                group_name,
                subjects,
            });
        }
    }
    if imported.is_empty() {
        return Err("В предоставленном JSON нет корректных пар/дисциплин.".into());
    }
    Ok(imported)
}

fn group_display(group: &ImportedGroup, catalog: &GroupCatalog) -> String {
    if !group.group_name.is_empty() {
        return group.group_name.clone();
    }
    if let Some(schedule_id) = group.schedule_id {
        if let Some(found) = catalog.by_id(schedule_id) {
            return found.group_name.clone();
        }
        return format!("ID {schedule_id}");
    }
    "Неизвестная группа".into()
}

pub fn format_import_preview(
    groups: &[ImportedGroup],
    catalog: &GroupCatalog,
    html: bool,
) -> (String, usize, usize) {
    let total_groups = groups.len();
    let total_subjects: usize = groups.iter().map(|group| group.subjects.len()).sum();
    let mut lines = Vec::new();
    lines.push(if html {
        "<b>Предпросмотр импорта пар из JSON</b>\n".to_string()
    } else {
        "Предпросмотр импорта пар из JSON\n".to_string()
    });
    lines.push(if html {
        format!("\nНайдено групп: <b>{total_groups}</b>\nНайдено пар/дисциплин: <b>{total_subjects}</b>\n\n")
    } else {
        format!("\nНайдено групп: {total_groups}\nНайдено пар/дисциплин: {total_subjects}\n\n")
    });
    lines.push(if html {
        "<b>Группы и пары для добавления:</b>\n".to_string()
    } else {
        "Группы и пары для добавления:\n".to_string()
    });
    for group in groups.iter().take(5) {
        let display = group_display(group, catalog);
        let count = group.subjects.len();
        let display = if html { escape_html(&display) } else { display };
        lines.push(if html {
            format!("• <b>{display}</b> ({count} пар):")
        } else {
            format!("• {display} ({count} пар):")
        });
        for subject in group.subjects.iter().take(4) {
            lines.push(format!(
                "  — {} ({}) [{}/{}]",
                subject.subject, subject.teacher, subject.passed, subject.total
            ));
        }
        if count > 4 {
            let more = count - 4;
            lines.push(if html {
                format!("  <i>...и еще {more} пар</i>")
            } else {
                format!("  ...и еще {more} пар")
            });
        }
    }
    if total_groups > 5 {
        let more = total_groups - 5;
        lines.push(if html {
            format!("\n<i>...и еще {more} групп(ы).</i>")
        } else {
            format!("\n...и еще {more} групп(ы).")
        });
    }
    lines.push(if html {
        "\n<b>Подтвердить импорт пар в базу данных?</b>".to_string()
    } else {
        "\nПодтвердить импорт пар в базу данных?".to_string()
    });
    (lines.join("\n"), total_groups, total_subjects)
}

pub fn apply_import(
    payload: &mut Value,
    groups: &[ImportedGroup],
    catalog: &GroupCatalog,
) -> (usize, usize) {
    let mut touched = std::collections::HashSet::new();
    let mut subjects_count = 0;
    for group in groups {
        let (schedule_id, group_name) = match group.schedule_id {
            Some(schedule_id) => {
                let name = catalog
                    .by_id(schedule_id)
                    .map(|found| found.group_name.clone())
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| {
                        if group.group_name.is_empty() {
                            schedule_id.to_string()
                        } else {
                            group.group_name.clone()
                        }
                    });
                (Some(schedule_id), name)
            }
            None => {
                let found = catalog.find(&group.group_name);
                (
                    found.and_then(|item| item.schedule_id),
                    found
                        .map(|item| item.group_name.clone())
                        .unwrap_or_else(|| group.group_name.clone()),
                )
            }
        };
        let Some(schedule_id) = schedule_id else {
            continue;
        };
        touched.insert(schedule_id);
        for subject in &group.subjects {
            upsert_subject(
                payload,
                &SubjectInput {
                    schedule_id,
                    group_name: group_name.clone(),
                    subject: subject.subject.clone(),
                    teacher: subject.teacher.clone(),
                    passed: subject.passed,
                    total: subject.total,
                },
            );
            subjects_count += 1;
        }
    }
    (touched.len(), subjects_count)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub error: bool,
    pub message: String,
}

/// Структурная проверка перед сохранением: пара должна иметь непустые
/// дисциплину и преподавателя, а группа — известный schedule_id.
pub fn validate(payload: &Value) -> Vec<Problem> {
    let mut problems = Vec::new();
    let groups = payload["groups"].as_array().cloned().unwrap_or_default();
    for (index, group) in groups.iter().enumerate() {
        let Some(schedule_id) = group.get("schedule_id").and_then(Value::as_i64) else {
            problems.push(Problem {
                error: true,
                message: format!("Группа #{}: не нашел schedule_id.", index + 1),
            });
            continue;
        };
        let name = group
            .get("group_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let Some(subjects) = group.get("subjects").and_then(Value::as_array) else {
            problems.push(Problem {
                error: true,
                message: format!("{name}: subjects должен быть списком."),
            });
            continue;
        };
        for (subject_index, item) in subjects.iter().enumerate() {
            let subject = item
                .get("subject")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let teacher = item
                .get("teacher")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if subject.is_empty() || teacher.is_empty() {
                problems.push(Problem {
                    error: true,
                    message: format!(
                        "{name} ({schedule_id}): у дисциплины #{} нужны subject и teacher.",
                        subject_index + 1
                    ),
                });
            }
        }
    }
    problems
}

pub fn indexes_by_group(payload: &Value) -> HashMap<i64, String> {
    let mut result = HashMap::new();
    for group in payload["groups"].as_array().into_iter().flatten() {
        if let Some(schedule_id) = group.get("schedule_id").and_then(Value::as_i64) {
            let name = group
                .get("group_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            result.insert(schedule_id, name);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> GroupCatalog {
        GroupCatalog::new(vec![crate::group_catalog::GroupInfo {
            department_id: 1,
            department_code: "ИТ".into(),
            department_name: "Отделение".into(),
            group_name: "ИСП-25-1".into(),
            schedule_id: Some(600),
            url: String::new(),
        }])
    }

    #[test]
    fn upsert_replaces_matching_subject_and_adds_new() {
        let mut payload = json!({"groups":[{"schedule_id":600,"group_name":"ИСП-25-1","subjects":[
            {"subject":"Информатика","teacher":"Спицына О. И.","passed":9,"total":11}
        ]}]});
        let replaced = upsert_subject(
            &mut payload,
            &SubjectInput {
                schedule_id: 600,
                group_name: "ИСП-25-1".into(),
                subject: "Информатика".into(),
                teacher: "Спицына О. И.".into(),
                passed: 10,
                total: 12,
            },
        );
        assert!(replaced);
        assert_eq!(
            payload["groups"][0]["subjects"].as_array().unwrap().len(),
            1
        );
        assert_eq!(payload["groups"][0]["subjects"][0]["passed"], 10);
        let added = upsert_subject(
            &mut payload,
            &SubjectInput {
                schedule_id: 600,
                group_name: "ИСП-25-1".into(),
                subject: "Литература".into(),
                teacher: "Волошина Н. В.".into(),
                passed: 1,
                total: 2,
            },
        );
        assert!(!added);
        assert_eq!(
            payload["groups"][0]["subjects"].as_array().unwrap().len(),
            2
        );
    }

    #[test]
    fn delete_group_and_subject_remove_only_matching() {
        let mut payload = json!({"groups":[
            {"schedule_id":1,"group_name":"A","subjects":[{"subject":"Математика","teacher":"Иванов"}]},
            {"schedule_id":2,"group_name":"B","subjects":[]}
        ]});
        assert_eq!(delete_subject(&mut payload, 1, "математика", "иванов"), 1);
        assert_eq!(
            payload["groups"][0]["subjects"].as_array().unwrap().len(),
            0
        );
        assert_eq!(delete_group(&mut payload, 1), 1);
        assert_eq!(payload["groups"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn import_parses_single_group_and_applies_with_catalog() {
        let raw = r#"{"group_name":"ИСП-25-1","subjects":[{"subject":"Литература","teacher":"Волошина Н. В.","passed":10,"total":62}]}"#;
        let groups = parse_import(raw).unwrap();
        assert_eq!(groups.len(), 1);
        let mut payload = json!({"groups":[]});
        let (groups_count, subjects_count) = apply_import(&mut payload, &groups, &catalog());
        assert_eq!(groups_count, 1);
        assert_eq!(subjects_count, 1);
        assert_eq!(payload["groups"][0]["schedule_id"], 600);
        let (preview, total_groups, total_subjects) =
            format_import_preview(&groups, &catalog(), true);
        assert!(preview.contains("Предпросмотр импорта пар из JSON"));
        assert_eq!((total_groups, total_subjects), (1, 1));
    }

    #[test]
    fn validation_reports_missing_subject_fields() {
        let payload = json!({"groups":[{"schedule_id":1,"group_name":"A","subjects":[
            {"subject":"","teacher":"Иванов"}
        ]}]});
        let problems = validate(&payload);
        assert_eq!(problems.len(), 1);
        assert!(problems[0].error);
    }
}
