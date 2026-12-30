use misis_rasp_core::{
    config::Settings,
    database,
    notification::ApiTransport,
    vk_poll::VkLongPoll,
    vk_runtime::{self, VkRuntime},
};
use std::io::{BufRead, BufReader, Write};
use tokio::sync::Mutex;

/// Один локальный HTTP-сервер отвечает сначала на groups.getLongPollServer,
/// затем на сам long poll. Цепочка проверяется без обращения к VK.
fn serve(base: &str, batches: &[&str]) -> (std::thread::JoinHandle<()>, String) {
    serve_with_positions(base, batches, &[])
}

fn serve_with_positions(
    base: &str,
    batches: &[&str],
    positions: &[&str],
) -> (std::thread::JoinHandle<()>, String) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let base = base.replace("PORT", &addr.port().to_string());
    let first = format!(r#"{{"response":{{"server":"{base}/poll","key":"k","ts":"100"}}}}"#);
    let responses =
        std::iter::once(first).chain(batches.iter().enumerate().map(|(index, updates)| {
            format!(r#"{{"ts":"{}","updates":[{updates}]}}"#, 101 + index)
        }));
    let responses: Vec<_> = responses.collect();
    let positions: Vec<_> = positions.iter().map(|ts| ts.to_string()).collect();
    let handle = std::thread::spawn(move || {
        for (index, body) in responses.into_iter().enumerate() {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = String::new();
            BufReader::new(&mut stream).read_line(&mut request).unwrap();
            if let Some(ts) = index.checked_sub(1).and_then(|i| positions.get(i)) {
                assert!(request.contains(&format!("&ts={ts}&")), "{request}");
            }
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        }
    });
    (handle, base)
}

const START: &str =
    r#"{"type":"message_new","object":{"message":{"peer_id":42,"from_id":42,"text":"/start"}}}"#;

#[tokio::test]
async fn event_is_stored_before_checkpoint_advances() {
    let (server, base) = serve("http://127.0.0.1:PORT", &[START]);
    let api = ApiTransport::new(&base, &base, String::new(), "fake".into(), "5.131").unwrap();
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    database::initialize(&mut conn).unwrap();
    let db = Mutex::new(conn);

    let dir = tempfile::tempdir().unwrap();
    let checkpoint = dir.path().join("vk_polling.json");
    let poll = VkLongPoll::with_checkpoint(987, 1, checkpoint.clone()).unwrap();
    let mut runtime = VkRuntime::new(poll);
    let settings = Settings::from_map(&Default::default()).unwrap();

    let result = vk_runtime::poll_once(&mut runtime, &api, &db, &settings, None)
        .await
        .unwrap();
    assert_eq!(result.processed, 1);

    let db = db.lock().await;
    let stored: i64 = db
        .query_row(
            "SELECT count(*) FROM delivery_outbox WHERE platform='vk'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, 1);
    drop(db);
    assert_eq!(
        misis_rasp_core::vk_poll::load_checkpoint(&checkpoint, 987).unwrap(),
        Some("101".into())
    );
    server.join().unwrap();
}

#[tokio::test]
async fn private_schedule_search_shows_group_teacher_and_room_without_resubscribing() {
    let queries = [
        ("ИСП-25-5", "ИСП-25-5"),
        ("Иванов", "Иванов И. И."),
        ("305", "305"),
    ];
    let updates: Vec<_> = queries
        .iter()
        .flat_map(|(query, _)| ["Найти расписание", *query])
        .chain([
            "Найти расписание",
            "Несуществующий запрос",
            "Иванов",
            "Найти расписание",
            "Назад в меню",
            "ИСП-25-5",
        ])
        .enumerate()
        .map(|(index, text)| {
            serde_json::json!({"type":"message_new","object":{"message":{
                "peer_id":42,"from_id":42,"conversation_message_id":index + 1,"text":text
            }}})
            .to_string()
        })
        .collect();
    let second_batch = [
        updates[1..11].join(","),
        updates[0].clone(),
        updates[9].clone(),
        updates[11].clone(),
    ]
    .join(",");
    let (server, base) = serve("http://127.0.0.1:PORT", &[&updates[0], &second_batch]);
    let api = ApiTransport::new(&base, &base, String::new(), "fake".into(), "5.131").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("bot.db");
    let mut conn = rusqlite::Connection::open(&db_path).unwrap();
    database::initialize(&mut conn).unwrap();
    let today = chrono::Utc::now().date_naive().to_string();
    let lesson_day = (chrono::Utc::now().date_naive() + chrono::Duration::days(1)).to_string();
    let fetched_at = format!("{today}T12:00:00");
    let target_url = "http://127.0.0.1:1/rasp/105";
    let room_url = "http://127.0.0.1:1/rasp/305";
    misis_rasp_core::group_catalog::save_groups(
        &mut conn,
        &[misis_rasp_core::group_catalog::GroupInfo {
            department_id: 1,
            department_code: "ИСП".into(),
            department_name: "Информатика".into(),
            group_name: "ИСП-25-5".into(),
            schedule_id: Some(105),
            url: target_url.into(),
        }],
        &fetched_at,
    )
    .unwrap();
    misis_rasp_core::search::save_targets(
        &mut conn,
        "audience",
        &[("305".into(), room_url.into())],
        &fetched_at,
    )
    .unwrap();
    conn.execute_batch("INSERT INTO users(platform,user_id,subscription_type,subscription_key,subscription_title,group_name,schedule_id,created_at,last_seen_at) VALUES ('vk',42,'group','group:101','ИСП-25-1','ИСП-25-1',101,'now','now');").unwrap();
    let snapshot = misis_rasp_core::ScheduleSnapshot {
        group_name: "ИСП-25-5".into(),
        fetched_at: fetched_at.clone(),
        days: vec![misis_rasp_core::DaySchedule {
            date_iso: lesson_day.clone(),
            date_label: lesson_day,
            week_variant: None,
            current_week_variant: None,
            lessons: vec![misis_rasp_core::Lesson {
                number: 1,
                subject: "Математика".into(),
                teacher: "Иванов И. И.".into(),
                classroom: "305".into(),
            }],
        }],
    };
    for (kind, key, title, url, id) in [
        ("group", "group:105", "ИСП-25-5", target_url, Some(105)),
        ("audience", "audience:305", "305", room_url, None),
    ] {
        database::save_snapshot(
            &mut conn,
            &database::SnapshotInput {
                snapshot_type: "current",
                hash: key,
                snapshot: &snapshot,
                schedule_id: id,
                group_name: id.map(|_| title),
                source_type: Some(kind),
                source_key: Some(key),
                source_title: Some(title),
                source_url: Some(url),
                archive_origin: None,
                archive_dates: None,
                archive_projected: false,
                timezone: chrono_tz::UTC,
                created_at: &fetched_at,
            },
        )
        .unwrap();
    }
    let db = Mutex::new(conn);
    let mut settings = Settings::from_map(&Default::default()).unwrap();
    settings.database_path = db_path;
    let parser = misis_rasp_core::parser::ScheduleParser::new(
        "",
        "",
        std::time::Duration::from_secs(1),
        1,
        std::time::Duration::ZERO,
    )
    .unwrap();
    let mut runtime = VkRuntime::new(VkLongPoll::new(987, 1, None).unwrap());

    let result = vk_runtime::poll_once(&mut runtime, &api, &db, &settings, Some(&parser))
        .await
        .unwrap();
    assert_eq!(result.processed, 1);
    let result = vk_runtime::poll_once(&mut runtime, &api, &db, &settings, Some(&parser))
        .await
        .unwrap();
    assert_eq!(result.processed, updates.len() - 1);
    server.join().unwrap();
    let db = db.lock().await;
    let response = |id| {
        let item = misis_rasp_core::outbox::get(&db, &format!("vk-m:42:{id}:0"))
            .unwrap()
            .unwrap();
        serde_json::from_str::<serde_json::Value>(&item.payload_json).unwrap()
    };
    for (index, (_, title)) in queries.iter().enumerate() {
        let prompt = response(index * 2 + 1);
        assert!(prompt["message"]
            .as_str()
            .unwrap()
            .starts_with("Введи название группы"));
        assert!(prompt["keyboard"]
            .as_str()
            .unwrap()
            .contains("Назад в меню"));
        let result = response(index * 2 + 2);
        let message = result["message"].as_str().unwrap();
        assert!(
            message.starts_with(&format!("Расписание для {title}")),
            "{message}"
        );
        assert!(message.contains("Математика"), "{message}");
    }
    assert_eq!(
        response(8)["message"],
        misis_rasp_core::telegram_ui::SEARCH_NOT_FOUND
    );
    assert!(response(9)["message"]
        .as_str()
        .unwrap()
        .contains("Математика"));
    for id in [11, 12] {
        assert!(response(id)["message"]
            .as_str()
            .unwrap()
            .contains("Твоя группа: ИСП-25-1"));
    }
    let user = database::get_user(&db, "vk", 42).unwrap().unwrap();
    assert_eq!(user.subscription_key.as_deref(), Some("group:101"));
    assert_eq!(user.group_name.as_deref(), Some("ИСП-25-1"));
    assert_eq!(user.schedule_id, Some(101));
}

#[tokio::test]
async fn write_failure_keeps_checkpoint_and_redelivers_event() {
    let (server, base) =
        serve_with_positions("http://127.0.0.1:PORT", &[START, START], &["100", "100"]);
    let api = ApiTransport::new(&base, &base, String::new(), "fake".into(), "5.131").unwrap();
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    database::initialize(&mut conn).unwrap();
    conn.execute_batch("DROP TABLE delivery_outbox").unwrap();
    let db = Mutex::new(conn);

    let dir = tempfile::tempdir().unwrap();
    let checkpoint = dir.path().join("vk_polling.json");
    let poll = VkLongPoll::with_checkpoint(987, 1, checkpoint.clone()).unwrap();
    let mut runtime = VkRuntime::new(poll);
    let settings = Settings::from_map(&Default::default()).unwrap();

    let result = vk_runtime::poll_once(&mut runtime, &api, &db, &settings, None).await;
    assert!(result.is_err());
    // Позиция осталась на стартовом значении: событие придёт повторно.
    assert_eq!(
        misis_rasp_core::vk_poll::load_checkpoint(&checkpoint, 987).unwrap(),
        Some("100".into())
    );
    assert_eq!(runtime.poll.last_ts.as_deref(), Some("100"));
    let mut repaired = rusqlite::Connection::open_in_memory().unwrap();
    database::initialize(&mut repaired).unwrap();
    *db.lock().await = repaired;
    let result = vk_runtime::poll_once(&mut runtime, &api, &db, &settings, None)
        .await
        .unwrap();
    assert_eq!(result.processed, 1);
    assert_eq!(
        misis_rasp_core::vk_poll::load_checkpoint(&checkpoint, 987).unwrap(),
        Some("102".into())
    );
    let db = db.lock().await;
    assert_eq!(misis_rasp_core::outbox::counts(&db).unwrap()["pending"], 1);
    server.join().unwrap();
}
