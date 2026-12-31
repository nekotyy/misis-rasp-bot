use chrono::{DateTime, TimeZone, Utc};
use misis_rasp_core::{config::Settings, database, notification::prepare_notification, outbox};
use std::{sync::Arc, time::Duration};
use tokio::sync::watch;

const EVENT: &str = "new_year_2027";
const GREETING: &str = "Дорогие студенты и преподаватели ОПК СТИ НИТУ «МИСИС»!

От всей души поздравляю вас с наступающим Новым 2027 годом!

Уходящий год у каждого из нас был своим. Кто-то впервые переступил порог колледжа, кто-то прошёл первую производственную практику, а для кого-то этот учебный год станет последним в стенах ОПК.

Хочется пожелать каждому из нас здоровья, спокойствия, успешной сдачи экзаменов и уверенности в своём будущем. Пусть в новом году будет больше поводов гордиться собой, а рядом всегда будут люди, готовые поддержать.

Отдельное спасибо преподавателям за терпение, знания и веру в нас, студентов.

С Новым годом!";

fn midnight() -> DateTime<Utc> {
    chrono_tz::Europe::Moscow
        .with_ymd_and_hms(2027, 1, 1, 0, 0, 0)
        .unwrap()
        .to_utc()
}

pub async fn run(settings: Arc<Settings>, mut shutdown: watch::Receiver<bool>) {
    if Utc::now() < midnight() {
        println!("Новогодняя рассылка запланирована на 01.01.2027 в 00:00 МСК.");
    }
    while !*shutdown.borrow() {
        let delay = match tick(&settings, Utc::now()) {
            Ok(None) => return,
            Ok(Some(delay)) => delay.min(Duration::from_secs(60)),
            Err(error) => {
                eprintln!("Не удалось поставить новогоднюю рассылку в очередь: {error}");
                Duration::from_secs(5)
            }
        };
        tokio::select! {
            _ = tokio::time::sleep(delay) => {},
            _ = shutdown.changed() => return,
        }
    }
}

fn tick(settings: &Settings, now: DateTime<Utc>) -> rusqlite::Result<Option<Duration>> {
    let start = midnight();
    if now < start {
        return Ok(Some((start - now).to_std().unwrap()));
    }
    if now >= start + chrono::Duration::minutes(5) {
        return Ok(None);
    }

    let mut db = database::connect_existing(&settings.database_path)?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let queued: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM delivery_outbox WHERE delivery_id GLOB ?)",
        [format!("bcast:{EVENT}:*")],
        |r| r.get(0),
    )?;
    if queued {
        return Ok(None);
    }

    let mut telegram = 0;
    let mut vk = 0;
    let timestamp = now.timestamp_millis() as f64 / 1000.0;
    let expires = (start + chrono::Duration::hours(1)).timestamp() as f64;
    for (platform, token, count, rate) in [
        (
            "telegram",
            &settings.telegram_bot_token,
            &mut telegram,
            20.0,
        ),
        ("vk", &settings.vk_bot_token, &mut vk, 10.0),
    ] {
        if token.is_empty() {
            continue;
        }
        let mut stmt = tx.prepare(
            "WITH peers(user_id) AS (
                 SELECT user_id FROM users WHERE platform=?1
                 UNION
                 SELECT chat_id FROM telegram_chats WHERE ?1='telegram' AND is_member=1
             )
             SELECT p.user_id FROM peers p
             LEFT JOIN users u ON u.platform=?1 AND u.user_id=p.user_id
             LEFT JOIN account_identities i ON i.platform=?1 AND i.user_id=p.user_id
             LEFT JOIN accounts a ON a.id=i.account_id
             LEFT JOIN telegram_chats c ON ?1='telegram' AND c.chat_id=p.user_id
             WHERE COALESCE(u.homework_notifications_enabled,1)=1
               AND COALESCE(u.delivery_disabled_auto,0)=0
               AND COALESCE(a.notifications_enabled,1)=1
               AND COALESCE(c.is_member,1)=1
             ORDER BY p.user_id",
        )?;
        for id in stmt.query_map([platform], |r| r.get::<_, i64>(0))? {
            let id = id?;
            let key = format!("{EVENT}:{platform}:{id}");
            let due = timestamp + f64::from(*count) / rate;
            for message in prepare_notification(platform, id, GREETING, EVENT, &key, None) {
                outbox::enqueue_in_transaction(
                    &tx,
                    &[outbox::Delivery {
                        id: &format!("bcast:{EVENT}:{}", message.id),
                        platform,
                        peer: &message.peer,
                        method: &message.method,
                        payload: &message.payload,
                        metadata: &message.metadata,
                        ttl: expires - due,
                    }],
                    due,
                )?;
            }
            *count += 1;
        }
    }
    tx.commit()?;
    println!("Новогодняя рассылка в очереди. Telegram {telegram}, VK {vk}.");
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, Settings, rusqlite::Connection) {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings::from_map(
            &[
                (
                    "DATABASE_PATH".into(),
                    dir.path().join("test.db").display().to_string(),
                ),
                ("NEW_YEAR_2027_ENABLED".into(), "true".into()),
                ("TELEGRAM_BOT_TOKEN".into(), "test".into()),
                ("VK_BOT_TOKEN".into(), "test".into()),
            ]
            .into(),
        )
        .unwrap();
        let mut db = database::connect(&settings.database_path).unwrap();
        database::initialize(&mut db).unwrap();
        (dir, settings, db)
    }

    #[test]
    fn queues_once_at_moscow_midnight_for_both_platforms() {
        let (_dir, settings, mut db) = setup();
        db.execute_batch(
            "INSERT INTO users(platform,user_id,created_at,last_seen_at) VALUES
             ('telegram',1,'now','now'),('vk',1,'now','now');",
        )
        .unwrap();
        let midnight = Utc.with_ymd_and_hms(2026, 12, 31, 21, 0, 0).unwrap();
        let second = Duration::from_secs(1);
        assert_eq!(tick(&settings, midnight - second).unwrap(), Some(second));
        assert!(outbox::counts(&db).unwrap().is_empty());
        assert_eq!(tick(&settings, midnight).unwrap(), None);
        db.execute(
            "INSERT INTO users(platform,user_id,created_at,last_seen_at)
                    VALUES('telegram',2,'now','now')",
            [],
        )
        .unwrap();
        assert_eq!(tick(&settings, midnight + second).unwrap(), None);
        assert_eq!(outbox::counts(&db).unwrap()["pending"], 2);
        for (platform, key) in [("telegram", "text"), ("vk", "message")] {
            let ids =
                outbox::reserve_due(&mut db, platform, midnight.timestamp() as f64, 10).unwrap();
            assert_eq!(ids.len(), 1);
            let row = outbox::get(&db, &ids[0]).unwrap().unwrap();
            let payload: serde_json::Value = serde_json::from_str(&row.payload_json).unwrap();
            assert_eq!(payload[key], GREETING);
            assert!(payload.get("keyboard").is_none() && payload.get("reply_markup").is_none());
        }
    }

    #[test]
    fn includes_unlinked_chats_without_overriding_mutes_or_membership() {
        let (_dir, settings, mut db) = setup();
        db.execute_batch(
            "INSERT INTO users(platform,user_id,homework_notifications_enabled,delivery_disabled_auto,created_at,last_seen_at) VALUES
             ('telegram',-1,1,0,'now','now'),('telegram',-2,0,0,'now','now'),
             ('telegram',-3,1,0,'now','now'),('telegram',5,1,0,'now','now'),
             ('vk',2000000001,1,0,'now','now'),('vk',6,1,1,'now','now');
             INSERT INTO telegram_chats(chat_id,is_member,updated_at) VALUES
             (-1,1,'now'),(-2,1,'now'),(-3,0,'now'),(-4,1,'now');
             INSERT INTO accounts(id,notifications_enabled,created_at,updated_at) VALUES('a',0,'now','now');
             INSERT INTO account_identities(account_id,platform,user_id,created_at,last_seen_at)
             VALUES('a','telegram',5,'now','now');",
        ).unwrap();
        let now = midnight() + Duration::from_secs(30);
        tick(&settings, now).unwrap();
        let mut peers = Vec::new();
        for platform in ["telegram", "vk"] {
            for id in
                outbox::reserve_due(&mut db, platform, now.timestamp() as f64 + 1.0, 10).unwrap()
            {
                peers.push(outbox::get(&db, &id).unwrap().unwrap().peer_key);
            }
        }
        peers.sort();
        assert_eq!(peers, ["-1", "-4", "2000000001"]);
    }

    #[test]
    fn rolls_back_partial_delivery_and_retries_only_within_the_window() {
        let (_dir, settings, mut db) = setup();
        db.execute_batch(
            "INSERT INTO users(platform,user_id,created_at,last_seen_at) VALUES
             ('telegram',1,'now','now'),('vk',2,'now','now');
             CREATE TRIGGER fail_vk BEFORE INSERT ON delivery_outbox WHEN NEW.platform='vk'
             BEGIN SELECT RAISE(ABORT,'offline'); END;",
        )
        .unwrap();
        assert!(tick(&settings, midnight()).is_err());
        assert!(outbox::counts(&db).unwrap().is_empty());
        db.execute_batch("DROP TRIGGER fail_vk").unwrap();
        assert_eq!(
            tick(&settings, midnight() + Duration::from_secs(300)).unwrap(),
            None
        );
        assert!(outbox::counts(&db).unwrap().is_empty());
        tick(&settings, midnight() + Duration::from_secs(5)).unwrap();
        assert_eq!(outbox::counts(&db).unwrap()["pending"], 2);
        let deadline = midnight().timestamp() as f64 + 3600.0;
        assert!(outbox::reserve_due(&mut db, "telegram", deadline, 10)
            .unwrap()
            .is_empty());
        assert_eq!(outbox::counts(&db).unwrap()["expired"], 2);
    }
}
