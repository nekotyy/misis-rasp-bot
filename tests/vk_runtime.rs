use misis_rasp_core::{
    config::Settings,
    database,
    notification::ApiTransport,
    vk_poll::VkLongPoll,
    vk_runtime::{self, VkRuntime},
};
use std::io::{Read, Write};
use tokio::sync::Mutex;

/// Один локальный HTTP-сервер отвечает сначала на groups.getLongPollServer,
/// затем на сам long poll. Цепочка проверяется без обращения к VK.
fn serve(base: &str, updates: &str) -> (std::thread::JoinHandle<()>, String) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let base = base.replace("PORT", &addr.port().to_string());
    let first = format!(r#"{{"response":{{"server":"{base}/poll","key":"k","ts":"100"}}}}"#);
    let second = format!(r#"{{"ts":"101","updates":[{updates}]}}"#);
    let handle = std::thread::spawn(move || {
        for body in [first, second] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0; 8192];
            let _ = stream.read(&mut buf).unwrap();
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
    let (server, base) = serve("http://127.0.0.1:PORT", START);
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
async fn write_failure_keeps_checkpoint_and_redelivers_event() {
    let (server, base) = serve("http://127.0.0.1:PORT", START);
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
    server.join().unwrap();
}
