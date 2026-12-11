use std::io::{Read, Write};

use misis_rasp_core::{
    config::Settings,
    database,
    notification::ApiTransport,
    telegram_engine::{process_poll_updates, EngineContext, HandleOutcome, TelegramEngine},
    telegram_poll::TelegramLongPoll,
};
use serde_json::{json, Value};

fn read_request(stream: &mut std::net::TcpStream) -> String {
    let mut buffer = vec![0u8; 65536];
    let size = stream.read(&mut buffer).unwrap();
    String::from_utf8_lossy(&buffer[..size]).to_string()
}

fn respond(stream: &mut std::net::TcpStream, content_type: &str, body: &str) {
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        content_type,
        body.len(),
        body
    )
    .unwrap();
}

#[tokio::test]
async fn admin_json_document_is_downloaded_and_previewed() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let payload = r#"{"groups":[{"group_name":"ИСП-25-1","subjects":[{"subject":"Литература","teacher":"Волошина Н. В.","passed":10,"total":62}]}]}"#;
    let payload_owned = payload.to_string();
    let server = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&mut stream);
            if request.starts_with("POST /botfake/getFile") {
                respond(
                    &mut stream,
                    "application/json",
                    r#"{"ok":true,"result":{"file_path":"documents/import.json"}}"#,
                );
            } else {
                respond(&mut stream, "application/json", &payload_owned);
            }
        }
    });

    let base = format!("http://{addr}");
    let api = ApiTransport::new(&base, &base, "fake".into(), "".into(), "5.131").unwrap();
    let mut db = rusqlite::Connection::open_in_memory().unwrap();
    database::initialize(&mut db).unwrap();
    let mut settings = Settings::from_map(&Default::default()).unwrap();
    settings.admin_telegram_ids = vec![999];
    let groups = misis_rasp_core::group_catalog::GroupCatalog::new(vec![
        misis_rasp_core::group_catalog::GroupInfo {
            department_id: 1,
            department_code: "ИТ".into(),
            department_name: "Отделение".into(),
            group_name: "ИСП-25-1".into(),
            schedule_id: Some(600),
            url: String::new(),
        },
    ]);
    let now = chrono::NaiveDate::from_ymd_opt(2026, 11, 9)
        .unwrap()
        .and_hms_opt(12, 0, 0)
        .unwrap();
    let search = misis_rasp_core::search::SearchCatalog::default();
    let context = EngineContext {
        settings: &settings,
        groups: &groups,
        search: &search,
        group_snapshots: &[],
        now,
        timestamp: 100.0,
    };
    let mut engine = TelegramEngine::default();
    let start = json!({
        "update_id": 800,
        "callback_query": {
            "id": "cb",
            "from": {"id": 999},
            "message": {"message_id": 1, "chat": {"id": 999}},
            "data": "admin:import_lessons"
        }
    });
    assert!(matches!(
        engine.handle(&mut db, &start, &context).unwrap(),
        HandleOutcome::Handled
    ));
    let document = json!({
        "update_id": 801,
        "message": {
            "message_id": 2,
            "chat": {"id": 999, "type": "private"},
            "from": {"id": 999, "first_name": "Админ"},
            "document": {"file_id": "file-1", "file_name": "import.json"}
        }
    });
    let mut poll = TelegramLongPoll::new(1);
    process_poll_updates(
        &mut poll,
        &api,
        &mut engine,
        &mut db,
        &context,
        None,
        vec![document],
    )
    .await
    .unwrap();
    let preview = misis_rasp_core::outbox::get(&db, "telegram-update:801:0")
        .unwrap()
        .expect("нет предпросмотра импорта");
    let payload: Value = serde_json::from_str(&preview.payload_json).unwrap();
    let text = payload["text"].as_str().unwrap();
    assert!(text.contains("Предпросмотр импорта пар из JSON"), "{text}");
    assert!(text.contains("Волошина Н. В."));
    server.join().unwrap();
}
