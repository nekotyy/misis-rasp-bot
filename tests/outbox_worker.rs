use std::{sync::Arc, time::Duration};

use axum::{extract::State, routing::post, Json, Router};
use misis_rasp_core::{
    database,
    notification::{run_outbox_worker, ApiTransport},
    outbox::{self, Delivery},
};
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch, Notify};

#[derive(Clone)]
struct SendState {
    received: mpsc::UnboundedSender<String>,
    release: Arc<Notify>,
}

async fn send(State(state): State<SendState>, Json(body): Json<Value>) -> Json<Value> {
    let text = body["text"].as_str().unwrap();
    state.received.send(text.to_string()).unwrap();
    if text == "slow" {
        state.release.notified().await;
    }
    Json(json!({"ok": true, "result": {"message_id": 1}}))
}

#[tokio::test]
async fn slow_send_leaves_another_chat_free_without_reordering_the_same_chat() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("outbox.db");
    let mut db = rusqlite::Connection::open(&path).unwrap();
    database::initialize(&mut db).unwrap();

    let now = chrono::Utc::now().timestamp() as f64;
    let metadata = json!({"campaign_type": "interactive"});
    for (id, chat, peer) in [("slow", 1, "1"), ("next", 1, "1"), ("other", 2, "2")] {
        let payload = json!({"chat_id": chat, "text": id});
        outbox::enqueue(
            &mut db,
            &[Delivery {
                id,
                platform: "telegram",
                peer,
                method: "sendMessage",
                payload: &payload,
                metadata: &metadata,
                ttl: 30.0,
            }],
            now,
        )
        .unwrap();
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let transport =
        Arc::new(ApiTransport::new(&base, &base, "test".into(), String::new(), "5.131").unwrap());
    let (received, mut requests) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let router = Router::new()
        .route("/bottest/sendMessage", post(send))
        .with_state(SendState {
            received,
            release: release.clone(),
        });
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (stop, shutdown) = watch::channel(false);
    let worker = |shutdown| {
        tokio::spawn(run_outbox_worker(
            database::connect_existing(&path).unwrap(),
            transport.clone(),
            "telegram",
            shutdown,
        ))
    };
    let first = worker(shutdown.clone());
    let second = worker(shutdown);

    let received = tokio::time::timeout(Duration::from_secs(3), async {
        let mut ids = [
            requests.recv().await.unwrap(),
            requests.recv().await.unwrap(),
        ];
        ids.sort();
        ids
    })
    .await
    .unwrap();
    assert_eq!(received, ["other", "slow"]);

    release.notify_one();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), requests.recv())
            .await
            .unwrap()
            .as_deref(),
        Some("next")
    );
    stop.send(true).unwrap();
    first.await.unwrap();
    second.await.unwrap();
    server.abort();
    assert_eq!(outbox::get(&db, "next").unwrap().unwrap().status, "sent");
}
