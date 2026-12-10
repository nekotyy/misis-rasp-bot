//! Статистика по курсам колледжа: курс считается по году набора в названии
//! группы, студенты — личные аккаунты с подпиской на группу.

use chrono::Datelike;
use rusqlite::Connection;

const COURSES_COUNT: u32 = 4;
const ACADEMIC_YEAR_START_MONTH: u32 = 9;
const VK_CHAT_OFFSET: i64 = 2_000_000_000;
const MAX_IGNORED_IN_TEXT: usize = 10;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Audience {
    pub tg_personal: i64,
    pub vk_personal: i64,
    pub tg_chats: i64,
    pub vk_chats: i64,
}

impl Audience {
    pub fn personal(&self) -> i64 {
        self.tg_personal + self.vk_personal
    }

    pub fn chats(&self) -> i64 {
        self.tg_chats + self.vk_chats
    }

    fn add(&mut self, platform: &str, user_id: i64) {
        let chat = is_chat(platform, user_id);
        match (platform, chat) {
            ("telegram", true) => self.tg_chats += 1,
            ("telegram", false) => self.tg_personal += 1,
            ("vk", true) => self.vk_chats += 1,
            ("vk", false) => self.vk_personal += 1,
            _ => {}
        }
    }

    fn merge(&mut self, other: Audience) {
        self.tg_personal += other.tg_personal;
        self.vk_personal += other.vk_personal;
        self.tg_chats += other.tg_chats;
        self.vk_chats += other.vk_chats;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupLine {
    pub name: String,
    pub audience: Audience,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CourseLine {
    pub course: u32,
    pub admission_year: i32,
    pub groups: Vec<GroupLine>,
}

impl CourseLine {
    pub fn audience(&self) -> Audience {
        let mut total = Audience::default();
        for group in &self.groups {
            total.merge(group.audience);
        }
        total
    }

    pub fn groups_with_audience(&self) -> usize {
        self.groups
            .iter()
            .filter(|group| group.audience.personal() > 0 || group.audience.chats() > 0)
            .count()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TeacherStats {
    pub known: usize,
    pub with_subscribers: usize,
    pub audience: Audience,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CourseStatsReport {
    pub today: chrono::NaiveDate,
    pub academic_year_start: i32,
    pub courses: Vec<CourseLine>,
    pub teachers: TeacherStats,
    pub ignored_groups: Vec<GroupLine>,
}

impl CourseStatsReport {
    pub fn academic_year_label(&self) -> String {
        format!(
            "{}/{}",
            self.academic_year_start,
            self.academic_year_start + 1
        )
    }

    fn courses_audience(&self) -> Audience {
        let mut total = Audience::default();
        for course in &self.courses {
            total.merge(course.audience());
        }
        total
    }

    fn courses_groups(&self) -> usize {
        self.courses.iter().map(|course| course.groups.len()).sum()
    }

    fn everyone_personal(&self) -> i64 {
        self.courses_audience().personal() + self.teachers.audience.personal()
    }
}

pub fn current_academic_year(today: chrono::NaiveDate) -> i32 {
    if today.month() >= ACADEMIC_YEAR_START_MONTH {
        today.year()
    } else {
        today.year() - 1
    }
}

fn compact_group_name(name: &str) -> String {
    crate::subscription::normalize_group(name).replace(' ', "")
}

fn admission_year(value: &str) -> Option<i32> {
    use std::sync::OnceLock;
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    let pattern = PATTERN
        .get_or_init(|| regex::Regex::new(r"^[а-я]+(?:-[а-я]+)*-(\d{2})(?:-\d{1,2})?$").unwrap());
    let captures = pattern.captures(value)?;
    captures
        .get(1)?
        .as_str()
        .parse::<i32>()
        .ok()
        .map(|year| 2000 + year)
}

pub fn parse_admission_year(group_name: &str) -> Option<i32> {
    admission_year(&compact_group_name(group_name))
}

pub fn course_of_group(group_name: &str, today: chrono::NaiveDate) -> Option<u32> {
    let admission_year = parse_admission_year(group_name)?;
    let course = current_academic_year(today) - admission_year + 1;
    if (1..=COURSES_COUNT as i32).contains(&course) {
        Some(course as u32)
    } else {
        None
    }
}

pub fn is_chat(platform: &str, user_id: i64) -> bool {
    (platform == "telegram" && user_id < 0) || (platform == "vk" && user_id >= VK_CHAT_OFFSET)
}

fn plural<'a>(count: i64, one: &'a str, few: &'a str, many: &'a str) -> &'a str {
    let count = count.rem_euclid(100);
    if (11..=14).contains(&count) {
        return many;
    }
    match count.rem_euclid(10) {
        1 => one,
        2..=4 => few,
        _ => many,
    }
}

fn natural_key(name: &str) -> String {
    let normalized = crate::subscription::normalize_group(name);
    let mut result = String::new();
    let mut digits = String::new();
    for ch in normalized.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
        } else {
            if !digits.is_empty() {
                result.push_str(&format!("{:08}", digits.parse::<u64>().unwrap_or(0)));
                digits.clear();
            }
            result.push(ch);
        }
    }
    if !digits.is_empty() {
        result.push_str(&format!("{:08}", digits.parse::<u64>().unwrap_or(0)));
    }
    result
}

pub struct SubscriptionRow {
    pub platform: String,
    pub user_id: i64,
    pub subscription_type: Option<String>,
    pub subscription_key: Option<String>,
    pub subscription_title: Option<String>,
    pub group_name: Option<String>,
}

pub fn subscription_rows(conn: &Connection) -> rusqlite::Result<Vec<SubscriptionRow>> {
    let mut stmt = conn.prepare(
        "SELECT platform,user_id,subscription_type,subscription_key,subscription_title,group_name
         FROM users WHERE subscription_type IN ('group','teacher')",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(SubscriptionRow {
            platform: row.get(0)?,
            user_id: row.get(1)?,
            subscription_type: row.get(2)?,
            subscription_key: row.get(3)?,
            subscription_title: row.get(4)?,
            group_name: row.get(5)?,
        })
    })?;
    rows.collect()
}

pub fn build(
    group_names: &[String],
    subscriptions: &[SubscriptionRow],
    known_teachers: usize,
    today: chrono::NaiveDate,
) -> CourseStatsReport {
    let academic_year = current_academic_year(today);
    let mut display_names: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for name in group_names {
        let clean = name.split_whitespace().collect::<Vec<_>>().join(" ");
        if !clean.is_empty() {
            display_names
                .entry(crate::subscription::normalize_group(&clean))
                .or_insert(clean);
        }
    }
    let mut audiences: std::collections::HashMap<String, Audience> =
        std::collections::HashMap::new();
    let mut teacher_audience = Audience::default();
    let mut teacher_keys = std::collections::HashSet::new();
    for row in subscriptions {
        let title = row
            .subscription_title
            .clone()
            .or_else(|| row.group_name.clone())
            .unwrap_or_default()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        match row.subscription_type.as_deref() {
            Some("teacher") => {
                teacher_audience.add(&row.platform, row.user_id);
                teacher_keys.insert(
                    row.subscription_key
                        .clone()
                        .filter(|key| !key.is_empty())
                        .unwrap_or_else(|| title.clone()),
                );
            }
            Some("group") if !title.is_empty() => {
                let key = crate::subscription::normalize_group(&title);
                display_names.entry(key.clone()).or_insert(title);
                audiences
                    .entry(key)
                    .or_default()
                    .add(&row.platform, row.user_id);
            }
            _ => {}
        }
    }
    let mut courses: Vec<CourseLine> = (1..=COURSES_COUNT)
        .map(|course| CourseLine {
            course,
            admission_year: academic_year - course as i32 + 1,
            groups: Vec::new(),
        })
        .collect();
    let mut ignored = Vec::new();
    for (key, name) in display_names {
        let line = GroupLine {
            name: name.clone(),
            audience: audiences.get(&key).copied().unwrap_or_default(),
        };
        match course_of_group(&name, today) {
            Some(course) => courses[(course - 1) as usize].groups.push(line),
            None => ignored.push(line),
        }
    }
    for course in &mut courses {
        course.groups.sort_by_key(|line| natural_key(&line.name));
    }
    ignored.sort_by_key(|line| natural_key(&line.name));
    CourseStatsReport {
        today,
        academic_year_start: academic_year,
        courses,
        teachers: TeacherStats {
            known: known_teachers,
            with_subscribers: teacher_keys.len(),
            audience: teacher_audience,
        },
        ignored_groups: ignored,
    }
}

pub fn collect(
    conn: &Connection,
    today: chrono::NaiveDate,
) -> Result<CourseStatsReport, Box<dyn std::error::Error>> {
    let group_names: Vec<String> = crate::group_catalog::load_groups(conn)?
        .into_iter()
        .map(|group| group.group_name)
        .collect();
    let subscriptions = subscription_rows(conn)?;
    let known_teachers = crate::search::load_targets(conn, "teacher")?.len();
    Ok(build(&group_names, &subscriptions, known_teachers, today))
}

pub fn format_report(report: &CourseStatsReport, html: bool) -> String {
    let bold = |text: String| if html { format!("<b>{text}</b>") } else { text };
    let safe = |text: &str| {
        if html {
            crate::format::escape_html(text)
        } else {
            text.to_string()
        }
    };
    let platforms = |audience: Audience, chats: bool| {
        if chats {
            format!("TG {} / VK {}", audience.tg_chats, audience.vk_chats)
        } else {
            format!("TG {} / VK {}", audience.tg_personal, audience.vk_personal)
        }
    };
    let separator = "───────────────────────────";
    let mut lines = vec![
        bold("Статистика по курсам".into()),
        format!(
            "Учебный год {}, данные на {}.",
            report.academic_year_label(),
            report.today.format("%d.%m.%Y")
        ),
        separator.into(),
    ];
    for course in &report.courses {
        let audience = course.audience();
        lines.push(format!(
            "{} (набор {}): {} студ. ({})",
            bold(format!("{} курс", course.course)),
            course.admission_year,
            bold(audience.personal().to_string()),
            platforms(audience, false)
        ));
        lines.push(format!(
            "   групп: {} (с подписчиками: {}) · бесед: {}",
            course.groups.len(),
            course.groups_with_audience(),
            audience.chats()
        ));
    }
    let total = report.courses_audience();
    lines.push(separator.into());
    lines.push(format!(
        "{}: {} студ. ({})",
        bold("Итого за 4 курса".into()),
        bold(total.personal().to_string()),
        platforms(total, false)
    ));
    lines.push(format!(
        "   групп: {} · бесед: {} ({})",
        report.courses_groups(),
        total.chats(),
        platforms(total, true)
    ));
    lines.push(separator.into());
    let teachers = &report.teachers;
    let followers = teachers.audience.personal();
    lines.push(format!(
        "{}: {} {} ({})",
        bold("Преподаватели".into()),
        bold(followers.to_string()),
        plural(followers, "подписчик", "подписчика", "подписчиков"),
        platforms(teachers.audience, false)
    ));
    lines.push(format!(
        "   в справочнике сайта: {} · с подписчиками: {} · бесед: {}",
        teachers.known,
        teachers.with_subscribers,
        teachers.audience.chats()
    ));
    lines.push(separator.into());
    lines.push(format!(
        "{}: {}",
        bold("Всего (4 курса + преподаватели)".into()),
        bold(report.everyone_personal().to_string())
    ));
    if !report.ignored_groups.is_empty() {
        let ignored_users: i64 = report
            .ignored_groups
            .iter()
            .map(|line| line.audience.personal())
            .sum();
        let shown = report
            .ignored_groups
            .iter()
            .take(MAX_IGNORED_IN_TEXT)
            .map(|line| safe(&line.name))
            .collect::<Vec<_>>()
            .join(", ");
        let extra = report.ignored_groups.len() - MAX_IGNORED_IN_TEXT;
        let shown = if extra > 0 {
            format!("{shown} и ещё {extra}")
        } else {
            shown
        };
        let ignored_count = report.ignored_groups.len() as i64;
        lines.push(separator.into());
        lines.push(format!(
            "Не учтено: {ignored_count} {} ({ignored_users} {}) — выпустились, ещё не набраны или название нестандартное: {shown}.",
            plural(ignored_count, "группа", "группы", "групп"),
            plural(ignored_users, "подписчик", "подписчика", "подписчиков")
        ));
    }
    lines.push(separator.into());
    lines.push(
        "Студенты — личные аккаунты бота с подпиской на группу. Курс считается по году набора в названии группы: осенью 2026 года «-26» — 1 курс, «-25» — 2 курс и так далее."
            .into(),
    );
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(year: i32, month: u32, day: u32) -> chrono::NaiveDate {
        chrono::NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    #[test]
    fn admission_year_and_course_follow_group_name() {
        assert_eq!(current_academic_year(date(2026, 9, 1)), 2026);
        assert_eq!(current_academic_year(date(2026, 8, 31)), 2025);
        assert_eq!(parse_admission_year("ИСП-25-1"), Some(2025));
        assert_eq!(parse_admission_year("ТЭС-26"), Some(2026));
        assert_eq!(parse_admission_year("МП-М-25"), Some(2025));
        assert_eq!(parse_admission_year("подготовительное"), None);
        let today = date(2026, 10, 1);
        assert_eq!(course_of_group("ИСП-26-1", today), Some(1));
        assert_eq!(course_of_group("ИСП-25-1", today), Some(2));
        assert_eq!(course_of_group("ИСП-20-1", today), None);
    }

    #[test]
    fn report_counts_personal_and_chats_by_course() {
        let today = date(2026, 10, 1);
        let rows = vec![
            SubscriptionRow {
                platform: "telegram".into(),
                user_id: 1,
                subscription_type: Some("group".into()),
                subscription_key: Some("group:1".into()),
                subscription_title: Some("ИСП-26-1".into()),
                group_name: None,
            },
            SubscriptionRow {
                platform: "vk".into(),
                user_id: 2_100_000_000,
                subscription_type: Some("group".into()),
                subscription_key: Some("group:1".into()),
                subscription_title: Some("ИСП-26-1".into()),
                group_name: None,
            },
            SubscriptionRow {
                platform: "telegram".into(),
                user_id: 3,
                subscription_type: Some("teacher".into()),
                subscription_key: Some("teacher:1".into()),
                subscription_title: Some("Иванов".into()),
                group_name: None,
            },
        ];
        let report = build(&[], &rows, 10, today);
        assert_eq!(report.courses[0].groups.len(), 1);
        assert_eq!(report.courses[0].audience().personal(), 1);
        assert_eq!(report.courses[0].audience().chats(), 1);
        assert_eq!(report.teachers.audience.personal(), 1);
        assert_eq!(report.teachers.known, 10);
        let text = format_report(&report, true);
        assert!(text.contains("<b>1 курс</b> (набор 2026)"));
        assert!(text.contains("Учебный год 2026/2027"));
    }
}
