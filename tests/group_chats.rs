use chrono::NaiveDate;
use misis_rasp_core::database;
use misis_rasp_core::group_catalog::{GroupCatalog, GroupInfo};
use misis_rasp_core::notification::{self, ApiTransport, ProcessOutcome};
use misis_rasp_core::search::SearchCatalog;
use misis_rasp_core::sync::{self, ApplyOptions, AtomicApplyResult, DeliveryPlatforms, Source};
use misis_rasp_core::telegram_engine::{process_poll_updates, EngineContext, TelegramEngine};
use misis_rasp_core::telegram_poll::TelegramLongPoll;
use misis_rasp_core::vk_engine::VkEngine;
use misis_rasp_core::{DaySchedule, Lesson, ScheduleSnapshot};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;

const TELEGRAM_CHAT: i64 = -100123;
const VK_CHAT: i64 = 2_000_000_123;

fn vk_update(peer: i64, text: &str) -> Value {
    json!({"type":"message_new","object":{"message":{"peer_id":peer,"from_id":42,"text":text}}})
}

fn telegram_message(id: i64, chat: Value, text: &str) -> Value {
    json!({"update_id":id,"message":{"chat":chat,"from":{"id":42},"message_id":id,"text":text}})
}

fn http_request(listener: &TcpListener, path: &str, body_contains: &[&str], response: Value) {
    let (mut stream, _) = listener.accept().unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .unwrap();
    let mut reader = BufReader::new(&mut stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(line.starts_with(&format!("POST {path} ")), "{line}");
    let mut length = 0;
    loop {
        line.clear();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" || line.is_empty() {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let body = String::from_utf8(body).unwrap();
    for expected in body_contains {
        assert!(body.contains(expected), "{body}");
    }
    let response = response.to_string();
    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
}

#[tokio::test]
async fn chat_bindings_drive_both_schedule_buttons_and_change_delivery() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        http_request(
            &listener,
            "/bottest/getChatMember",
            &["-100123", "42"],
            json!({"ok":true,"result":{"status":"administrator"}}),
        );
        for expected in ["Подписка группы обновлена", "schedule:tomorrow", "Физика"]
        {
            http_request(
                &listener,
                "/bottest/sendMessage",
                &["-100123", expected],
                json!({"ok":true,"result":{"message_id":1}}),
            );
        }
        http_request(
            &listener,
            "/bottest/sendMessage",
            &["-100123", "Математика", "schedule:tomorrow"],
            json!({"ok":true,"result":{"message_id":1}}),
        );
        http_request(
            &listener,
            "/messages.send",
            &["peer_id=2000000123", "keyboard=", "random_id="],
            json!({"response":1}),
        );
    });
    let api = ApiTransport::new(&base, &base, "test".into(), "test".into(), "5.199").unwrap();
    let mut db = Connection::open_in_memory().unwrap();
    database::initialize(&mut db).unwrap();
    let settings = misis_rasp_core::config::Settings::from_map(&Default::default()).unwrap();
    let groups = GroupCatalog::new(vec![GroupInfo {
        department_id: 1,
        department_code: "ИСП".into(),
        department_name: "Отделение".into(),
        group_name: "ИСП-25-1".into(),
        schedule_id: Some(123),
        url: "https://example.test/rasp/123".into(),
    }]);
    let search = SearchCatalog::default();
    let now = NaiveDate::from_ymd_opt(2026, 12, 15)
        .unwrap()
        .and_hms_opt(12, 0, 0)
        .unwrap();
    let context = EngineContext {
        settings: &settings,
        groups: &groups,
        search: &search,
        group_snapshots: &[],
        now,
        timestamp: 100.0,
    };
    let chat = json!({"id":TELEGRAM_CHAT,"type":"supergroup","title":"Учебная"});
    let mut engine = TelegramEngine::default();
    let mut poll = TelegramLongPoll::new(0);
    process_poll_updates(
        &mut poll,
        &api,
        &mut engine,
        &mut db,
        &context,
        None,
        vec![
            telegram_message(1, chat.clone(), "/group_set ИСП-25-1"),
            telegram_message(2, chat.clone(), "/rasp"),
        ],
    )
    .await
    .unwrap();
    let mut vk = VkEngine::default();
    let tx = db.transaction().unwrap();
    let actions = vk
        .handle(
            &tx,
            &vk_update(VK_CHAT, "[club123|@bot] /group_set ИСП-25-1"),
            &context,
            "now",
        )
        .unwrap()
        .unwrap();
    assert!(actions[0].payload["message"]
        .to_string()
        .contains("ИСП-25-1"));
    tx.commit().unwrap();
    db.execute_batch("INSERT INTO users(platform,user_id,subscription_key,schedule_id,created_at,last_seen_at) VALUES ('telegram',42,'group:999',999,'now','now'),('vk',2000000124,'group:123',123,'now','now'),('telegram',-100124,'group:999',999,'now','now'); UPDATE users SET homework_notifications_enabled=0 WHERE user_id=2000000124;").unwrap();
    let source = Source {
        source_type: "group",
        source_key: "group:123",
        source_title: "ИСП-25-1",
        source_url: "https://example.test/rasp/123",
        group_name: Some("ИСП-25-1"),
        schedule_id: Some(123),
    };
    let mut snapshot = ScheduleSnapshot {
        group_name: "ИСП-25-1".into(),
        fetched_at: "2026-12-15T12:00:00".into(),
        days: vec![DaySchedule {
            date_iso: "2026-12-16".into(),
            date_label: "16 декабря".into(),
            week_variant: None,
            current_week_variant: None,
            lessons: vec![Lesson {
                number: 1,
                subject: "Физика".into(),
                teacher: String::new(),
                classroom: String::new(),
            }],
        }],
    };
    let options = ApplyOptions {
        notify: true,
        trust_empty: false,
        observed_dates: None,
        manual_origin: "scheduler",
        timezone: chrono_tz::Europe::Moscow,
        now,
    };
    let platforms = DeliveryPlatforms {
        telegram: true,
        vk: true,
    };
    assert!(matches!(
        sync::apply_and_enqueue(&mut db, &source, &snapshot, "old", &options, &platforms, 100.0)
            .unwrap(),
        AtomicApplyResult::FirstBaseline
    ));
    process_poll_updates(&mut poll, &api, &mut engine, &mut db, &context, None, vec![
        json!({"update_id":3,"callback_query":{"id":"tomorrow","from":{"id":42},"message":{"chat":chat},"data":"schedule:tomorrow"}})
    ]).await.unwrap();
    let telegram = misis_rasp_core::outbox::get(&db, "telegram-update:3:0")
        .unwrap()
        .unwrap();
    assert_eq!(telegram.peer_key, TELEGRAM_CHAT.to_string());
    assert!(
        telegram.payload_json.contains("Физика"),
        "{}",
        telegram.payload_json
    );
    let tx = db.transaction().unwrap();
    let actions = vk
        .handle(
            &tx,
            &vk_update(VK_CHAT, "[club123|@bot] Расписание на завтра"),
            &context,
            "now",
        )
        .unwrap()
        .unwrap();
    assert_eq!(actions[0].payload["peer_id"], VK_CHAT);
    assert!(actions[0].payload["message"].to_string().contains("Физика"));
    tx.commit().unwrap();

    db.execute("UPDATE users SET delivery_disabled_auto=1,homework_notifications_enabled=0 WHERE user_id=?", [TELEGRAM_CHAT]).unwrap();
    for update in 1..=3 {
        assert_eq!(
            notification::process_one(&mut db, &api, &format!("telegram-update:{update}:0"), 101.0)
                .await
                .unwrap(),
            ProcessOutcome::Sent
        );
    }
    let restored = database::get_user(&db, "telegram", TELEGRAM_CHAT)
        .unwrap()
        .unwrap();
    assert!(restored.homework_notifications_enabled && !restored.delivery_disabled_auto);
    snapshot.days[0].lessons[0].subject = "Математика".into();
    assert!(matches!(
        sync::apply_and_enqueue(&mut db, &source, &snapshot, "new", &options, &platforms, 100.0)
            .unwrap(),
        AtomicApplyResult::Changed {
            queued: 2,
            duplicate: false,
            ..
        }
    ));
    assert!(matches!(
        sync::apply_and_enqueue(&mut db, &source, &snapshot, "new", &options, &platforms, 100.0)
            .unwrap(),
        AtomicApplyResult::Unchanged
    ));
    let recipients = db.prepare("SELECT delivery_id,peer_key FROM delivery_outbox WHERE json_extract(metadata_json,'$.campaign_type')='notification' ORDER BY platform").unwrap()
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(
        recipients
            .iter()
            .map(|(_, peer)| peer.as_str())
            .collect::<Vec<_>>(),
        ["-100123", "2000000123"]
    );
    for (delivery, _) in recipients {
        assert_eq!(
            notification::process_one(&mut db, &api, &delivery, 101.0)
                .await
                .unwrap(),
            ProcessOutcome::Sent
        );
    }
    server.join().unwrap();
}

#[test]
fn missing_subscriptions_get_setup_help_and_service_commands_stay_out_of_support() {
    let mut db = Connection::open_in_memory().unwrap();
    database::initialize(&mut db).unwrap();
    db.execute("INSERT INTO users(platform,user_id,subscription_key,subscription_title,created_at,last_seen_at) VALUES ('telegram',42,'group:123','ИСП-25-1','now','now')", []).unwrap();
    let settings =
        misis_rasp_core::config::Settings::from_map(&std::collections::HashMap::from([(
            "ADMIN_TELEGRAM_ID".into(),
            "99".into(),
        )]))
        .unwrap();
    let groups = GroupCatalog::new(vec![GroupInfo {
        department_id: 1,
        department_code: "ИСП".into(),
        department_name: "Отделение".into(),
        group_name: "ИСП-25-1".into(),
        schedule_id: Some(123),
        url: "https://example.test/rasp/123".into(),
    }]);
    let search = SearchCatalog::default();
    let context = EngineContext {
        settings: &settings,
        groups: &groups,
        search: &search,
        group_snapshots: &[],
        now: NaiveDate::from_ymd_opt(2026, 12, 15)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap(),
        timestamp: 100.0,
    };
    let mut telegram = TelegramEngine::default();
    let private = json!({"id":42,"type":"private"});
    for (update, text) in [
        (1, "/rasp"),
        (2, "/settings"),
        (3, "/unknown"),
        (4, "Нужна помощь"),
    ] {
        telegram
            .handle(
                &mut db,
                &telegram_message(update, private.clone(), text),
                &context,
            )
            .unwrap();
    }
    for id in [1, 2] {
        let response = misis_rasp_core::outbox::get(&db, &format!("telegram-update:{id}:0"))
            .unwrap()
            .unwrap();
        assert_eq!(response.peer_key, "42");
        assert_eq!(response.method, "sendMessage");
    }
    let forwards: i64 = db
        .query_row(
            "SELECT count(*) FROM delivery_outbox WHERE method='forwardMessage'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(forwards, 1);
    let support = misis_rasp_core::outbox::get(&db, "telegram-update:4:1")
        .unwrap()
        .unwrap();
    assert!(!support.payload_json.contains("/rasp"));
    assert!(!support.payload_json.contains("/settings"));

    for (id, chat, kind, expected) in [
        (5, 43, "private", "У тебя ещё нет подписки на расписание."),
        (6, TELEGRAM_CHAT, "supergroup", "/group_set ИСП-25-1"),
    ] {
        let update = json!({"update_id":id,"callback_query":{"id":format!("tomorrow-{id}"),"from":{"id":43},"message":{"chat":{"id":chat,"type":kind}},"data":"schedule:tomorrow"}});
        telegram.handle(&mut db, &update, &context).unwrap();
        let response = misis_rasp_core::outbox::get(&db, &format!("telegram-update:{id}:0"))
            .unwrap()
            .unwrap();
        assert_eq!(response.peer_key, chat.to_string());
        assert!(
            response.payload_json.contains(expected),
            "{}",
            response.payload_json
        );
    }
    let mut group_name = telegram_message(7, json!({"id":43,"type":"private"}), "ИСП-25-1");
    group_name["message"]["from"]["id"] = json!(43);
    telegram.handle(&mut db, &group_name, &context).unwrap();
    let subscription = database::get_user(&db, "telegram", 43).unwrap().unwrap();
    assert_eq!(subscription.subscription_key.as_deref(), Some("group:123"));
    let chat = database::get_user(&db, "telegram", TELEGRAM_CHAT)
        .unwrap()
        .unwrap();
    assert!(chat.subscription_key.is_none());

    let mut vk = VkEngine::default();
    let tx = db.transaction().unwrap();
    for peer in [42, VK_CHAT] {
        let actions = vk
            .handle(
                &tx,
                &vk_update(peer, "Расписание на завтра"),
                &context,
                "now",
            )
            .unwrap()
            .unwrap();
        let reply = actions[0].payload["message"].as_str().unwrap();
        assert!(reply.contains("ещё нет подписки"), "{reply}");
        assert_eq!(reply.contains("/group_set"), peer == VK_CHAT);
    }
    assert!(vk
        .handle(
            &tx,
            &vk_update(VK_CHAT, "обычное сообщение"),
            &context,
            "now"
        )
        .unwrap()
        .is_none());
}
