use misis_rasp_core::{
    config::Settings,
    database,
    integrations::telegram_runtime,
    notification::ApiTransport,
    telegram_engine::{PollOutcome, TelegramEngine},
    telegram_poll::TelegramLongPoll,
};
use std::io::{Read, Write};
use tokio::sync::Mutex;

#[tokio::test]
async fn inline_search_returns_public_schedules_without_registering_the_sender() {
    use misis_rasp_core::{group_catalog, outbox};
    use serde_json::{json, Value};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0; 8192];
        let size = stream.read(&mut buf).unwrap();
        let request = String::from_utf8_lossy(&buf[..size]);
        assert!(request.contains("\"inline_query\""));
        let updates = [
            "иcп 25",
            "Иванов",
            "101",
            "",
            "несуществующая группа",
            "ИСП-25-3",
            "Абилов",
            "102",
        ]
        .into_iter()
        .enumerate()
        .map(|(index, query)| {
            json!({
                "update_id": index + 1,
                "inline_query": {"id":index.to_string(),"from":{"id":42},"query":query,"offset":""}
            })
        })
        .collect::<Vec<_>>();
        let body = json!({"ok":true,"result":updates}).to_string();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
    });
    let base = format!("http://{addr}");
    let api = ApiTransport::new(&base, &base, "fake".into(), "".into(), "5.131").unwrap();
    let site = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", site.local_addr().unwrap());
    let pages = std::thread::spawn(move || {
        for stream in site.incoming().take(2) {
            let mut stream = stream.unwrap();
            let mut buf = [0; 4096];
            let n = stream.read(&mut buf).unwrap();
            let request = String::from_utf8_lossy(&buf[..n]);
            let row = if request.starts_with("GET /raspprep/918 ") {
                "<tr><td>2</td><td>Математика</td><td>ИСП-25-3</td><td>102</td></tr>"
            } else {
                assert!(request.starts_with("GET /raspAud/398 "));
                ""
            };
            let body = format!("<div class='titleDate'>1 января 2099</div><div class='rasp'><table><tr><td>№</td></tr>{row}</table></div>");
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        }
    });
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    database::initialize(&mut conn).unwrap();
    let groups = [1, 2, 3, 4, 5].map(|id| group_catalog::GroupInfo {
        department_id: 1,
        department_code: "ИСП".into(),
        department_name: "Отделение".into(),
        group_name: format!("ИСП-25-{id}"),
        schedule_id: Some(id),
        url: format!("https://college.example/rasp/{id}"),
    });
    group_catalog::save_groups(&mut conn, &groups, "now").unwrap();
    let snapshot = json!({"group_name":"ИСП-25-1","fetched_at":"2026-11-08T12:00:00",
        "days":[{"date_iso":"2099-01-01","lessons":[{"number":1,"subject":"Физика","teacher":"Иванов","classroom":"101"}]}]});
    conn.execute("INSERT INTO schedule_snapshots(snapshot_type,source_type,source_key,group_name,schedule_id,snapshot_hash,content_json,fetched_at,created_at) VALUES ('current','group','group:1','ИСП-25-1',1,'h',?,'now','now')", [snapshot.to_string()]).unwrap();
    misis_rasp_core::search::save_targets(
        &mut conn,
        "audience",
        &[
            ("101".into(), "http://127.0.0.1:1/room/101".into()),
            ("102".into(), format!("{origin}/raspAud/398")),
        ],
        "now",
    )
    .unwrap();
    misis_rasp_core::search::save_targets(
        &mut conn,
        "teacher",
        &[("Абилов О.Ю.".into(), format!("{origin}/raspprep/918"))],
        "now",
    )
    .unwrap();
    let parser = misis_rasp_core::parser::ScheduleParser::new(
        &origin,
        "",
        std::time::Duration::from_secs(2),
        1,
        std::time::Duration::ZERO,
    )
    .unwrap();
    let db = Mutex::new(conn);
    let settings = Settings::from_map(&Default::default()).unwrap();
    let mut poll = TelegramLongPoll::new(25);
    let mut engine = TelegramEngine::default();
    let result =
        telegram_runtime::poll_once(&mut poll, &api, &mut engine, &db, &settings, Some(&parser))
            .await;
    server.join().unwrap();
    assert!(matches!(result, Ok(PollOutcome::Processed(8))));
    assert_eq!(poll.next_offset(), Some(9));
    let db = db.lock().await;
    assert!(database::get_user(&db, "telegram", 42).unwrap().is_none());
    let answer = |id| {
        let row = outbox::get(&db, &format!("telegram-update:{id}:0"))
            .unwrap()
            .unwrap();
        assert_eq!(row.method, "answerInlineQuery");
        assert_eq!(row.expires_at - row.created_at, 8.0);
        serde_json::from_str::<Value>(&row.payload_json).unwrap()
    };
    let groups = answer(1);
    assert_eq!(groups["inline_query_id"], "0");
    let results = groups["results"].as_array().unwrap();
    assert_eq!(results.len(), 5);
    for (index, item) in results.iter().enumerate() {
        assert_eq!(item["title"], format!("Группа ИСП-25-{}", index + 1));
    }
    let exact = answer(6);
    assert_eq!(exact["results"].as_array().unwrap().len(), 1);
    assert_eq!(exact["results"][0]["title"], "Группа ИСП-25-3");
    assert_eq!(groups["results"][0]["type"], "article");
    let message = |id| {
        answer(id)["results"][0]["input_message_content"]["message_text"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let check_link = |id, url: &str| {
        let content = &answer(id)["results"][0]["input_message_content"];
        let text = content["message_text"].as_str().unwrap();
        let caption = "На сайте расписания ОПК СТИ НИТУ МИСИС";
        assert!(text.ends_with(caption));
        assert!(!text.contains(url));
        assert_eq!(content["link_preview_options"]["is_disabled"], true);
        let offset = text.strip_suffix(caption).unwrap().encode_utf16().count();
        let length = caption.encode_utf16().count();
        assert_eq!(
            content["entities"],
            json!([
                {"type":"spoiler","offset":offset,"length":length},
                {"type":"text_link","offset":offset,"length":length,"url":url}
            ])
        );
    };
    check_link(1, "https://college.example/rasp/1");
    assert!(message(3).contains("Физика"));
    assert!(message(7).contains("Математика"));
    assert!(message(7).contains("ИСП-25-3"));
    check_link(7, &format!("{origin}/raspprep/918"));
    assert!(message(8).contains("1 января 2099 года пар нет"));
    check_link(8, &format!("{origin}/raspAud/398"));
    pages.join().unwrap();
    assert!(
        groups["results"][0]["input_message_content"]["message_text"]
            .as_str()
            .unwrap()
            .contains("Физика")
    );
    assert_eq!(
        groups["results"][1]["input_message_content"]["entities"][1]["url"],
        "https://college.example/rasp/2"
    );
    assert!(answer(2).to_string().contains("Физика"));
    check_link(3, "http://127.0.0.1:1/room/101");
    for id in [4, 5] {
        assert_eq!(answer(id)["results"], json!([]));
        assert!(answer(id)["button"]["start_parameter"].is_string());
    }
}

#[tokio::test]
async fn network_wait_does_not_hold_database_and_event_is_saved_before_ack() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (received_tx, received_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0; 8192];
        let _ = stream.read(&mut buf).unwrap();
        received_tx.send(()).unwrap();
        release_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let body = r#"{"ok":true,"result":[{"update_id":20,"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/start"}}]}"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
    });
    let base = format!("http://{addr}");
    let api = ApiTransport::new(&base, &base, "fake".into(), "".into(), "5.131").unwrap();
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    database::initialize(&mut conn).unwrap();
    let db = Mutex::new(conn);
    let settings = Settings::from_map(&Default::default()).unwrap();
    let mut poll = TelegramLongPoll::new(25);
    let mut engine = TelegramEngine::default();
    let operation = telegram_runtime::poll_once(&mut poll, &api, &mut engine, &db, &settings, None);
    let check = async {
        received_rx.await.unwrap();
        assert!(
            db.try_lock().is_ok(),
            "SQLite was locked while waiting for Telegram"
        );
        release_tx.send(()).unwrap();
    };
    let (result, ()) = tokio::join!(operation, check);
    assert!(matches!(result, Ok(PollOutcome::Processed(1))));
    assert_eq!(poll.next_offset(), Some(21));
    let db = db.lock().await;
    assert!(misis_rasp_core::outbox::get(&db, "telegram-update:20:0")
        .unwrap()
        .is_some());
    server.join().unwrap();
}

#[tokio::test]
async fn unknown_event_is_acknowledged_without_stopping_the_receiver() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0; 8192];
        let _ = stream.read(&mut buf).unwrap();
        let body = r#"{"ok":true,"result":[{"update_id":21,"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/unknown"}}]}"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
    });
    let base = format!("http://{addr}");
    let api = ApiTransport::new(&base, &base, "fake".into(), "".into(), "5.131").unwrap();
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    database::initialize(&mut conn).unwrap();
    let db = Mutex::new(conn);
    let settings = Settings::from_map(&Default::default()).unwrap();
    let mut poll = TelegramLongPoll::new(25);
    let mut engine = TelegramEngine::default();
    let result = telegram_runtime::poll_once(&mut poll, &api, &mut engine, &db, &settings, None)
        .await
        .unwrap();
    // Неизвестное событие подтверждается: иначе одно сообщение заморозило бы бота.
    assert!(matches!(result, PollOutcome::Processed(1)));
    assert_eq!(poll.next_offset(), Some(22));
    server.join().unwrap();
}

#[tokio::test]
async fn supervisor_honors_shutdown_before_network_access() {
    let api = ApiTransport::new(
        "http://127.0.0.1:1",
        "http://127.0.0.1:1",
        "fake".into(),
        "".into(),
        "5.131",
    )
    .unwrap();
    let db = Mutex::new(rusqlite::Connection::open_in_memory().unwrap());
    let settings = Settings::from_map(&Default::default()).unwrap();
    let mut poll = TelegramLongPoll::new(25);
    let mut engine = TelegramEngine::default();
    let (_shutdown_tx, mut shutdown) = tokio::sync::watch::channel(true);
    let reason = telegram_runtime::run_until_shutdown(
        &mut poll,
        &api,
        &mut engine,
        &db,
        &settings,
        None,
        &mut shutdown,
    )
    .await;
    assert_eq!(reason, telegram_runtime::RuntimeStop::Shutdown);
    assert_eq!(poll.next_offset(), None);
}

#[tokio::test]
async fn supervisor_cancels_pending_long_poll_on_shutdown() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (received_tx, received_rx) = tokio::sync::oneshot::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut buf = [0; 8192];
        let _ = stream.read(&mut buf).unwrap();
        received_tx.send(()).unwrap();
        let _ = stream.read(&mut buf);
    });
    let base = format!("http://{addr}");
    let api = ApiTransport::new(&base, &base, "fake".into(), "".into(), "5.131").unwrap();
    let db = Mutex::new(rusqlite::Connection::open_in_memory().unwrap());
    let settings = Settings::from_map(&Default::default()).unwrap();
    let mut poll = TelegramLongPoll::new(25);
    let mut engine = TelegramEngine::default();
    let (shutdown_tx, mut shutdown) = tokio::sync::watch::channel(false);
    let run = telegram_runtime::run_until_shutdown(
        &mut poll,
        &api,
        &mut engine,
        &db,
        &settings,
        None,
        &mut shutdown,
    );
    let stop = async {
        received_rx.await.unwrap();
        shutdown_tx.send(true).unwrap();
    };
    let (reason, ()) = tokio::join!(run, stop);
    assert_eq!(reason, telegram_runtime::RuntimeStop::Shutdown);
    assert_eq!(poll.next_offset(), None);
    server.join().unwrap();
}

#[tokio::test]
async fn retry_after_wait_can_be_cancelled_without_an_early_retry() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (answered_tx, answered_rx) = tokio::sync::oneshot::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0; 8192];
        let _ = stream.read(&mut buf).unwrap();
        let body = r#"{"ok":false,"error_code":429,"description":"rate limited","parameters":{"retry_after":120}}"#;
        write!(
            stream,
            "HTTP/1.1 429 Too Many Requests\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
        answered_tx.send(()).unwrap();
        listener.set_nonblocking(true).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(listener.accept().is_err(), "retried before retry_after");
    });
    let base = format!("http://{addr}");
    let api = ApiTransport::new(&base, &base, "fake".into(), "".into(), "5.131").unwrap();
    let db = Mutex::new(rusqlite::Connection::open_in_memory().unwrap());
    let settings = Settings::from_map(&Default::default()).unwrap();
    let mut poll = TelegramLongPoll::new(25);
    let mut engine = TelegramEngine::default();
    let (shutdown_tx, mut shutdown) = tokio::sync::watch::channel(false);
    let run = telegram_runtime::run_until_shutdown(
        &mut poll,
        &api,
        &mut engine,
        &db,
        &settings,
        None,
        &mut shutdown,
    );
    let stop = async {
        answered_rx.await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        shutdown_tx.send(true).unwrap();
    };
    let (reason, ()) = tokio::join!(run, stop);
    assert_eq!(reason, telegram_runtime::RuntimeStop::Shutdown);
    server.join().unwrap();
}

#[tokio::test]
async fn immediately_empty_poll_does_not_spin_network_requests() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (answered_tx, answered_rx) = tokio::sync::oneshot::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0; 8192];
        let _ = stream.read(&mut buf).unwrap();
        let body = r#"{"ok":true,"result":[]}"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
        answered_tx.send(()).unwrap();
        listener.set_nonblocking(true).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(180));
        assert!(
            listener.accept().is_err(),
            "immediately repeated an empty poll"
        );
    });
    let base = format!("http://{addr}");
    let api = ApiTransport::new(&base, &base, "fake".into(), "".into(), "5.131").unwrap();
    let db = Mutex::new(rusqlite::Connection::open_in_memory().unwrap());
    let settings = Settings::from_map(&Default::default()).unwrap();
    let mut poll = TelegramLongPoll::new(25);
    let mut engine = TelegramEngine::default();
    let (shutdown_tx, mut shutdown) = tokio::sync::watch::channel(false);
    let run = telegram_runtime::run_until_shutdown(
        &mut poll,
        &api,
        &mut engine,
        &db,
        &settings,
        None,
        &mut shutdown,
    );
    let stop = async {
        answered_rx.await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        shutdown_tx.send(true).unwrap();
    };
    let (reason, ()) = tokio::join!(run, stop);
    assert_eq!(reason, telegram_runtime::RuntimeStop::Shutdown);
    server.join().unwrap();
}

#[tokio::test]
async fn conflicting_poll_receiver_stops_without_retry_or_ack() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0; 8192];
        let _ = stream.read(&mut buf).unwrap();
        let body = r#"{"ok":false,"error_code":409,"description":"conflict"}"#;
        write!(
            stream,
            "HTTP/1.1 409 Conflict\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
    });
    let base = format!("http://{addr}");
    let api = ApiTransport::new(&base, &base, "fake".into(), "".into(), "5.131").unwrap();
    let db = Mutex::new(rusqlite::Connection::open_in_memory().unwrap());
    let settings = Settings::from_map(&Default::default()).unwrap();
    let mut poll = TelegramLongPoll::new(25);
    let mut engine = TelegramEngine::default();
    let (_shutdown_tx, mut shutdown) = tokio::sync::watch::channel(false);
    let reason = telegram_runtime::run_until_shutdown(
        &mut poll,
        &api,
        &mut engine,
        &db,
        &settings,
        None,
        &mut shutdown,
    )
    .await;
    assert_eq!(
        reason,
        telegram_runtime::RuntimeStop::AuthenticationOrConflict
    );
    assert_eq!(poll.next_offset(), None);
    server.join().unwrap();
}
