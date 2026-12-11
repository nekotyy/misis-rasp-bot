use std::io::{Read, Write};
use std::sync::Arc;

use misis_rasp_core::config::Settings;
use misis_rasp_core::notification::ApiTransport;
use tokio::sync::Mutex;

#[tokio::test]
async fn finished_broadcast_edits_admin_message_with_report() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buffer = vec![0u8; 65536];
        let size = stream.read(&mut buffer).unwrap();
        let request = String::from_utf8_lossy(&buffer[..size]).to_string();
        assert!(
            request.contains("POST /botfake/editMessageText"),
            "{request}"
        );
        assert!(request.contains("Рассылка завершена"), "{request}");
        let body = r#"{"ok":true,"result":{"message_id":5}}"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
        seen_tx.send(()).unwrap();
    });

    let mut db = rusqlite::Connection::open_in_memory().unwrap();
    misis_rasp_core::database::initialize(&mut db).unwrap();
    misis_rasp_core::broadcast_progress::ensure_schema(&db).unwrap();
    db.execute_batch(
        "INSERT INTO broadcast_progress(event_id,platform,chat_id,message_id,target_platform,audience,broadcast_text,total,started_at,last_processed,done) VALUES
         ('ev-1','telegram','999',5,'all','students','Текст',2,'11.12.2026 10:00:00',-1,0);
         INSERT INTO delivery_outbox(delivery_id,platform,peer_key,method,payload_json,metadata_json,status,created_at,updated_at,expires_at,next_attempt_at) VALUES
         ('bcast:ev-1:a','telegram','1','sendMessage','{}','{}','sent',1,1,2,1),
         ('bcast:ev-1:b','telegram','2','sendMessage','{}','{}','failed',1,1,2,1);",
    )
    .unwrap();

    let base = format!("http://{addr}");
    let transport =
        Arc::new(ApiTransport::new(&base, &base, "fake".into(), "".into(), "5.199").unwrap());
    let settings = Arc::new(Settings::from_map(&Default::default()).unwrap());
    let db = Arc::new(Mutex::new(db));
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let database = db.clone();
    let monitor = tokio::spawn(async move {
        misis_rasp_core::broadcast_progress::run_monitor(
            settings,
            transport,
            database,
            shutdown_rx,
        )
        .await;
    });
    seen_rx.await.unwrap();
    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), monitor)
        .await
        .unwrap();
    server.join().unwrap();
    let db = db.lock().await;
    let (done, finished): (i64, Option<String>) = db
        .query_row(
            "SELECT done,finished_at FROM broadcast_progress WHERE event_id='ev-1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(done, 1);
    assert!(finished.is_some());
}
