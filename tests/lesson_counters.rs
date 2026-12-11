use std::time::Duration;

use misis_rasp_core::{
    database, lesson_counters, parser::ScheduleParser, DaySchedule, Lesson, ScheduleSnapshot,
};

fn sample_snapshot(date: &str) -> ScheduleSnapshot {
    ScheduleSnapshot {
        group_name: "ИСП-25-1".into(),
        fetched_at: "2026-12-10T12:00:00".into(),
        days: vec![DaySchedule {
            date_label: "10 декабря".into(),
            date_iso: date.into(),
            week_variant: None,
            current_week_variant: None,
            lessons: vec![
                Lesson {
                    number: 1,
                    subject: "Информатика".into(),
                    teacher: "Спицына О. И.".into(),
                    classroom: "305".into(),
                },
                Lesson {
                    number: 2,
                    subject: "Информатика (1 подгруппа)".into(),
                    teacher: "Спицына О. И.".into(),
                    classroom: "305".into(),
                },
                Lesson {
                    number: 3,
                    subject: "Консульт.".into(),
                    teacher: "Спицына О. И.".into(),
                    classroom: "305".into(),
                },
            ],
        }],
    }
}

#[tokio::test]
async fn cached_snapshot_is_counted_once_and_uncounted_lessons_are_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let counters = dir.path().join("lesson_counters.json");
    std::fs::write(
        &counters,
        r#"{"groups":[{"schedule_id":1,"group_name":"ИСП-25-1","subjects":[
            {"subject":"Информатика","teacher":"Спицына О. И.","passed":9,"total":11}
        ]}]}"#,
    )
    .unwrap();

    let mut db = rusqlite::Connection::open_in_memory().unwrap();
    database::initialize(&mut db).unwrap();
    db.execute(
        "INSERT INTO groups(schedule_id,group_name,department_id,department_code,department_name,url,updated_at) VALUES (1,'ИСП-25-1',1,'ИТ','Отделение','http://example','now')",
        [],
    )
    .unwrap();
    let snapshot = sample_snapshot("2026-12-10");
    database::save_snapshot(
        &mut db,
        &database::SnapshotInput {
            snapshot_type: "current",
            hash: "h",
            snapshot: &snapshot,
            schedule_id: Some(1),
            group_name: Some("ИСП-25-1"),
            source_type: Some("group"),
            source_key: Some("group:1"),
            source_title: Some("ИСП-25-1"),
            source_url: None,
            archive_origin: None,
            archive_dates: None,
            archive_projected: false,
            timezone: chrono_tz::UTC,
            created_at: "2026-12-10T12:00:00",
        },
    )
    .unwrap();

    // Сайт недоступен: используется сохранённый снимок.
    let parser = ScheduleParser::new(
        "http://127.0.0.1:9",
        "",
        Duration::from_millis(80),
        1,
        Duration::ZERO,
    )
    .unwrap();
    let target = chrono::NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();
    let now = target.and_hms_opt(23, 20, 0).unwrap();
    let first = lesson_counters::sync_for_date(&counters, &mut db, &parser, target, now).await;
    assert_eq!(first.processed, vec!["ИСП-25-1".to_string()]);
    assert!(first.failed.is_empty(), "{:?}", first.failed);

    let data = lesson_counters::read_config(&counters).unwrap();
    let subjects = data["groups"][0]["subjects"].as_array().unwrap();
    assert_eq!(subjects[0]["passed"], 11, "две пары добавлены к девяти");

    let second = lesson_counters::sync_for_date(&counters, &mut db, &parser, target, now).await;
    assert_eq!(second.skipped_already_done, vec!["ИСП-25-1".to_string()]);
    let data = lesson_counters::read_config(&counters).unwrap();
    assert_eq!(
        data["groups"][0]["subjects"][0]["passed"], 11,
        "повтор не задваивает"
    );
}
