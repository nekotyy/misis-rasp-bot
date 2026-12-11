use rusqlite::{params, OptionalExtension, Transaction};

pub fn get_or_create_account(
    db: &Transaction<'_>,
    platform: &str,
    user_id: i64,
    username: Option<&str>,
    full_name: Option<&str>,
    now: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let existing: Option<String> = db
        .query_row(
            "SELECT account_id FROM account_identities WHERE platform=? AND user_id=?",
            params![platform, user_id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(id) = existing {
        db.execute("UPDATE account_identities SET username=COALESCE(?,username),full_name=COALESCE(?,full_name),last_seen_at=? WHERE platform=? AND user_id=?",params![username,full_name,now,platform,user_id])?;
        return Ok(id);
    }
    let mut random = [0_u8; 8];
    getrandom::getrandom(&mut random).map_err(|_| "Не удалось получить случайный идентификатор")?;
    let id = format!(
        "acc_{}",
        random
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    db.execute("INSERT INTO accounts (id,theme,accent,density,reduced_motion,notifications_enabled,created_at,updated_at) VALUES (?,'system','default','comfortable',0,1,?,?)",params![id,now,now])?;
    db.execute("INSERT INTO account_identities (account_id,platform,user_id,username,full_name,created_at,last_seen_at) VALUES (?,?,?,?,?,?,?)",params![id,platform,user_id,username,full_name,now,now])?;
    db.execute("INSERT OR IGNORE INTO account_subscriptions (account_id,subscription_type,subscription_key,subscription_title,subscription_url,group_name,schedule_id,university_subgroup,is_primary,notifications_enabled,created_at,updated_at) SELECT ?,COALESCE(subscription_type,'group'),subscription_key,subscription_title,subscription_url,group_name,schedule_id,COALESCE(university_subgroup,0),1,CASE WHEN homework_notifications_enabled THEN 1 ELSE 0 END,?,? FROM users WHERE platform=? AND user_id=? AND subscription_key IS NOT NULL AND subscription_key != ''",params![id,now,now,platform,user_id])?;
    Ok(id)
}

pub struct AccountSubscription<'a> {
    pub subscription_type: &'a str,
    pub key: &'a str,
    pub title: Option<&'a str>,
    pub url: Option<&'a str>,
    pub group_name: Option<&'a str>,
    pub schedule_id: Option<i64>,
    pub subgroup: i64,
    pub primary: bool,
    pub notifications: bool,
}
pub fn add_subscription(
    tx: &Transaction<'_>,
    account_id: &str,
    sub: &AccountSubscription<'_>,
    now: &str,
) -> rusqlite::Result<i64> {
    let mut primary = sub.primary;
    if sub.subscription_type == "group" && !primary {
        let exists: Option<i64> = tx.query_row("SELECT 1 FROM account_subscriptions WHERE account_id=? AND subscription_type='group' AND is_primary=1 LIMIT 1",[account_id],|r|r.get(0)).optional()?;
        primary = exists.is_none();
    }
    if primary {
        tx.execute("UPDATE account_subscriptions SET is_primary=0 WHERE account_id=? AND subscription_type=?",params![account_id,sub.subscription_type])?;
    }
    tx.execute("INSERT INTO account_subscriptions (account_id,subscription_type,subscription_key,subscription_title,subscription_url,group_name,schedule_id,university_subgroup,is_primary,notifications_enabled,created_at,updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(account_id,subscription_type,subscription_key) DO UPDATE SET subscription_title=excluded.subscription_title,subscription_url=excluded.subscription_url,group_name=excluded.group_name,schedule_id=excluded.schedule_id,university_subgroup=excluded.university_subgroup,is_primary=CASE WHEN excluded.is_primary=1 THEN 1 ELSE account_subscriptions.is_primary END,notifications_enabled=excluded.notifications_enabled,updated_at=excluded.updated_at",params![account_id,sub.subscription_type,sub.key,sub.title,sub.url,sub.group_name,sub.schedule_id,sub.subgroup,primary,sub.notifications,now,now])?;
    if primary {
        sync_primary(tx, account_id)?;
    }
    tx.query_row("SELECT id FROM account_subscriptions WHERE account_id=? AND subscription_type=? AND subscription_key=?",params![account_id,sub.subscription_type,sub.key],|r|r.get(0))
}
pub fn sync_primary(tx: &Transaction<'_>, account_id: &str) -> rusqlite::Result<()> {
    tx.execute("UPDATE users SET (subscription_type,subscription_key,subscription_title,subscription_url,group_name,schedule_id,university_subgroup) = (SELECT s.subscription_type,s.subscription_key,s.subscription_title,s.subscription_url,s.group_name,s.schedule_id,CASE WHEN users.subscription_key IS s.subscription_key THEN NULLIF(s.university_subgroup,0) ELSE NULL END FROM account_subscriptions AS s WHERE s.account_id=? AND s.is_primary=1 LIMIT 1) WHERE (platform,user_id) IN (SELECT platform,user_id FROM account_identities WHERE account_id=?)",params![account_id,account_id])?;
    Ok(())
}

#[derive(Default)]
pub struct Preferences<'a> {
    pub theme: Option<&'a str>,
    pub accent: Option<&'a str>,
    pub density: Option<&'a str>,
    pub reduced_motion: Option<bool>,
    pub notifications_enabled: Option<bool>,
}
pub fn update_preferences(
    tx: &Transaction<'_>,
    account_id: &str,
    prefs: &Preferences<'_>,
    now: &str,
) -> Result<bool, Box<dyn std::error::Error>> {
    if prefs
        .theme
        .is_some_and(|v| !matches!(v, "system" | "light" | "dark"))
    {
        return Err("Некорректная тема".into());
    }
    if prefs
        .density
        .is_some_and(|v| !matches!(v, "comfortable" | "compact"))
    {
        return Err("Некорректная плотность".into());
    }
    let changed = tx.execute("UPDATE accounts SET theme=COALESCE(?,theme),accent=COALESCE(?,accent),density=COALESCE(?,density),reduced_motion=COALESCE(?,reduced_motion),notifications_enabled=COALESCE(?,notifications_enabled),updated_at=? WHERE id=?",params![prefs.theme,prefs.accent,prefs.density,prefs.reduced_motion,prefs.notifications_enabled,now,account_id])?;
    if changed != 0 {
        if let Some(enabled) = prefs.notifications_enabled {
            tx.execute("UPDATE users SET homework_notifications_enabled=? WHERE (platform,user_id) IN (SELECT platform,user_id FROM account_identities WHERE account_id=?)",params![enabled,account_id])?;
        }
    }
    Ok(changed != 0)
}
pub fn update_subscription(
    tx: &Transaction<'_>,
    account_id: &str,
    id: i64,
    primary: Option<bool>,
    subgroup: Option<i64>,
    notifications: Option<bool>,
    now: &str,
) -> rusqlite::Result<bool> {
    let row: Option<(String,bool)> = tx.query_row("SELECT subscription_type,is_primary FROM account_subscriptions WHERE id=? AND account_id=?",params![id,account_id],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    let Some((kind, was_primary)) = row else {
        return Ok(false);
    };
    if primary == Some(true) && !was_primary {
        tx.execute("UPDATE account_subscriptions SET is_primary=0 WHERE account_id=? AND subscription_type=?",params![account_id,kind])?;
    }
    tx.execute("UPDATE account_subscriptions SET is_primary=COALESCE(?,is_primary),university_subgroup=COALESCE(?,university_subgroup),notifications_enabled=COALESCE(?,notifications_enabled),updated_at=? WHERE id=? AND account_id=?",params![primary,subgroup,notifications,now,id,account_id])?;
    if primary == Some(true) || (was_primary && subgroup.is_some()) {
        sync_primary(tx, account_id)?;
    }
    Ok(true)
}
pub fn remove_subscription(
    tx: &Transaction<'_>,
    account_id: &str,
    id: i64,
) -> rusqlite::Result<bool> {
    let row: Option<(String,bool)> = tx.query_row("SELECT subscription_type,is_primary FROM account_subscriptions WHERE id=? AND account_id=?",params![id,account_id],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    let Some((kind, primary)) = row else {
        return Ok(false);
    };
    tx.execute(
        "DELETE FROM account_subscriptions WHERE id=? AND account_id=?",
        params![id, account_id],
    )?;
    if primary {
        let next: Option<i64> = tx.query_row("SELECT id FROM account_subscriptions WHERE account_id=? AND subscription_type=? ORDER BY id LIMIT 1",params![account_id,kind],|r|r.get(0)).optional()?;
        if let Some(next) = next {
            tx.execute(
                "UPDATE account_subscriptions SET is_primary=1 WHERE id=?",
                [next],
            )?;
        }
        sync_primary(tx, account_id)?;
    }
    Ok(true)
}

/// Готовый к показу код связывания: в базе лежит только его хеш.
pub fn create_link_request(
    tx: &Transaction<'_>,
    account_id: &str,
    platform: &str,
    user_id: i64,
    ttl_seconds: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(String, String), Box<dyn std::error::Error>> {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    let mut random = [0_u8; 32];
    getrandom::getrandom(&mut random).map_err(|_| "Не удалось получить случайный код")?;
    let raw_token = URL_SAFE_NO_PAD.encode(random);
    let token_hash = crate::miniapp_auth::hash_session_token(&raw_token);
    let expires = (now + chrono::Duration::seconds(ttl_seconds))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    let created = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    tx.execute(
        "INSERT INTO account_link_requests (token_hash,initiator_account_id,initiator_platform,initiator_user_id,expires_at,created_at) VALUES (?,?,?,?,?,?)",
        params![token_hash, account_id, platform, user_id, expires, created],
    )?;
    Ok((raw_token, expires))
}

/// Сливает аккаунт-инициатор с аккаунтом подтвердившей стороны. Пустой
/// аккаунт подтвердившей стороны удаляется. Повторное использование кода и
/// связывание аккаунта с самим собой отклоняются.
pub fn confirm_link(
    tx: &Transaction<'_>,
    raw_token: &str,
    target_platform: &str,
    target_user_id: i64,
    primary_choice: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<bool, Box<dyn std::error::Error>> {
    use rusqlite::OptionalExtension;
    let token_hash = crate::miniapp_auth::hash_session_token(raw_token);
    let now_iso = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    let request: Option<(String, String)> = tx
        .query_row(
            "SELECT initiator_account_id, expires_at FROM account_link_requests WHERE token_hash=? AND used_at IS NULL",
            [&token_hash],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((initiator_account_id, expires_at)) = request else {
        return Ok(false);
    };
    let expires_ok = chrono::DateTime::parse_from_rfc3339(&expires_at)
        .map(|value| value > now)
        .unwrap_or(expires_at.as_str() > now_iso.as_str());
    if !expires_ok {
        return Ok(false);
    }
    let target_account_id =
        get_or_create_account(tx, target_platform, target_user_id, None, None, &now_iso)?;
    if target_account_id == initiator_account_id {
        return Ok(false);
    }

    tx.execute(
        "UPDATE account_identities SET account_id=? WHERE account_id=?",
        params![initiator_account_id, target_account_id],
    )?;

    struct Subscription {
        kind: String,
        key: String,
        title: Option<String>,
        url: Option<String>,
        group_name: Option<String>,
        schedule_id: Option<i64>,
        subgroup: i64,
        primary: bool,
        notifications: bool,
    }
    let subscriptions: Vec<Subscription> = {
        let mut stmt = tx.prepare(
            "SELECT subscription_type,subscription_key,subscription_title,subscription_url,group_name,schedule_id,university_subgroup,is_primary,notifications_enabled FROM account_subscriptions WHERE account_id=?",
        )?;
        let rows = stmt.query_map([&target_account_id], |r| {
            Ok(Subscription {
                kind: r.get(0)?,
                key: r.get(1)?,
                title: r.get(2)?,
                url: r.get(3)?,
                group_name: r.get(4)?,
                schedule_id: r.get(5)?,
                subgroup: r.get(6)?,
                primary: r.get(7)?,
                notifications: r.get(8)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for sub in &subscriptions {
        let exists: Option<i64> = tx
            .query_row(
                "SELECT id FROM account_subscriptions WHERE account_id=? AND subscription_type=? AND subscription_key=?",
                params![initiator_account_id, sub.kind, sub.key],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_some() {
            continue;
        }
        let make_primary = sub.primary && primary_choice == "target";
        tx.execute(
            "INSERT INTO account_subscriptions (account_id,subscription_type,subscription_key,subscription_title,subscription_url,group_name,schedule_id,university_subgroup,is_primary,notifications_enabled,created_at,updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
            params![initiator_account_id, sub.kind, sub.key, sub.title, sub.url, sub.group_name, sub.schedule_id, sub.subgroup, make_primary, sub.notifications, now_iso, now_iso],
        )?;
    }
    if primary_choice == "target" {
        let target_primary: Option<String> = tx
            .query_row(
                "SELECT subscription_key FROM account_subscriptions WHERE account_id=? AND subscription_type='group' AND is_primary=1 LIMIT 1",
                [&target_account_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(key) = target_primary {
            tx.execute(
                "UPDATE account_subscriptions SET is_primary=CASE WHEN subscription_key=? THEN 1 ELSE 0 END WHERE account_id=? AND subscription_type='group'",
                params![key, initiator_account_id],
            )?;
        }
    }
    sync_primary(tx, &initiator_account_id)?;
    tx.execute(
        "UPDATE account_link_requests SET used_at=?,confirmed_target_account_id=? WHERE token_hash=?",
        params![now_iso, target_account_id, token_hash],
    )?;
    tx.execute("DELETE FROM accounts WHERE id=?", [&target_account_id])?;
    Ok(true)
}

/// Отвязывает платформу в отдельный аккаунт с копией настроек и подписок и
/// отзывает её сессии Mini App.
pub fn unlink_identity(
    tx: &Transaction<'_>,
    account_id: &str,
    platform: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<String, Box<dyn std::error::Error>> {
    use rusqlite::OptionalExtension;
    let identities: i64 = tx.query_row(
        "SELECT count(*) FROM account_identities WHERE account_id=?",
        [account_id],
        |r| r.get(0),
    )?;
    if identities < 2 {
        return Err("Нельзя отвязать единственную платформу аккаунта".into());
    }
    let identity: Option<(i64,)> = tx
        .query_row(
            "SELECT user_id FROM account_identities WHERE account_id=? AND platform=?",
            params![account_id, platform],
            |r| Ok((r.get(0)?,)),
        )
        .optional()?;
    let Some((user_id,)) = identity else {
        return Err(format!("Платформа {platform} не привязана к аккаунту").into());
    };
    let settings: (String, String, String, bool, bool) = tx.query_row(
        "SELECT theme,accent,density,reduced_motion,notifications_enabled FROM accounts WHERE id=?",
        [account_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    let mut random = [0_u8; 8];
    getrandom::getrandom(&mut random).map_err(|_| "Не удалось получить идентификатор")?;
    let new_account_id = format!(
        "acc_{}",
        random
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    let now_iso = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    tx.execute(
        "INSERT INTO accounts (id,theme,accent,density,reduced_motion,notifications_enabled,created_at,updated_at) VALUES (?,?,?,?,?,?,?,?)",
        params![new_account_id, settings.0, settings.1, settings.2, settings.3, settings.4, now_iso, now_iso],
    )?;
    tx.execute(
        "UPDATE account_identities SET account_id=? WHERE platform=? AND user_id=?",
        params![new_account_id, platform, user_id],
    )?;
    tx.execute(
        "INSERT INTO account_subscriptions (account_id,subscription_type,subscription_key,subscription_title,subscription_url,group_name,schedule_id,university_subgroup,is_primary,notifications_enabled,created_at,updated_at) SELECT ?,subscription_type,subscription_key,subscription_title,subscription_url,group_name,schedule_id,university_subgroup,is_primary,notifications_enabled,?,? FROM account_subscriptions WHERE account_id=?",
        params![new_account_id, now_iso, now_iso, account_id],
    )?;
    tx.execute(
        "UPDATE miniapp_sessions SET revoked_at=? WHERE platform=? AND user_id=? AND revoked_at IS NULL",
        params![now_iso, platform, user_id],
    )?;
    Ok(new_account_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn link_and_unlink_move_identities_and_subscriptions() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();
        let tx = db.transaction().unwrap();
        let now = chrono::Utc::now();
        let initiator = get_or_create_account(&tx, "telegram", 1, None, None, "now").unwrap();
        let sub = AccountSubscription {
            subscription_type: "group",
            key: "group:-1",
            title: Some("Группа"),
            url: Some("url"),
            group_name: Some("Группа"),
            schedule_id: Some(-1),
            subgroup: 0,
            primary: true,
            notifications: true,
        };
        add_subscription(&tx, &initiator, &sub, "now").unwrap();
        let (token, expires) =
            create_link_request(&tx, &initiator, "telegram", 1, 300, now).unwrap();
        assert!(expires.contains('T'));
        // Чужой аккаунт со своей подпиской.
        let other = get_or_create_account(&tx, "vk", 2, None, None, "now").unwrap();
        add_subscription(
            &tx,
            &other,
            &AccountSubscription {
                key: "teacher:5",
                subscription_type: "teacher",
                title: Some("Иванов"),
                url: None,
                group_name: None,
                schedule_id: None,
                subgroup: 0,
                primary: false,
                notifications: true,
            },
            "now",
        )
        .unwrap();
        assert!(confirm_link(&tx, &token, "vk", 2, "initiator", now).unwrap());
        let identities: i64 = tx
            .query_row(
                "SELECT count(*) FROM account_identities WHERE account_id=?",
                [&initiator],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(identities, 2);
        let subs: i64 = tx
            .query_row(
                "SELECT count(*) FROM account_subscriptions WHERE account_id=?",
                [&initiator],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(subs, 2);
        // Повторное использование кода отклоняется.
        assert!(!confirm_link(&tx, &token, "vk", 2, "initiator", now).unwrap());
        let new_account = unlink_identity(&tx, &initiator, "vk", now).unwrap();
        assert!(new_account.starts_with("acc_"));
        let remaining: i64 = tx
            .query_row(
                "SELECT count(*) FROM account_identities WHERE account_id=?",
                [&initiator],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 1);
        let moved_subs: i64 = tx
            .query_row(
                "SELECT count(*) FROM account_subscriptions WHERE account_id=?",
                [&new_account],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(moved_subs, 2);
        tx.commit().unwrap();
    }

    #[test]
    fn creates_identity_and_migrates_existing_user_once() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE accounts(id TEXT PRIMARY KEY,theme TEXT,accent TEXT,density TEXT,reduced_motion INTEGER,notifications_enabled INTEGER,created_at TEXT,updated_at TEXT); CREATE TABLE account_identities(account_id TEXT,platform TEXT,user_id INTEGER,username TEXT,full_name TEXT,created_at TEXT,last_seen_at TEXT,PRIMARY KEY(platform,user_id)); CREATE TABLE account_subscriptions(id INTEGER PRIMARY KEY AUTOINCREMENT,account_id TEXT,subscription_type TEXT,subscription_key TEXT,subscription_title TEXT,subscription_url TEXT,group_name TEXT,schedule_id INTEGER,university_subgroup INTEGER,is_primary INTEGER,notifications_enabled INTEGER,created_at TEXT,updated_at TEXT, UNIQUE(account_id,subscription_type,subscription_key)); CREATE TABLE users(platform TEXT,user_id INTEGER,subscription_type TEXT,subscription_key TEXT,subscription_title TEXT,subscription_url TEXT,group_name TEXT,schedule_id INTEGER,university_subgroup INTEGER,homework_notifications_enabled INTEGER); INSERT INTO users VALUES ('telegram',1,'group','group:-1','Group','url','Group',-1,2,0);").unwrap();
        let tx = db.transaction().unwrap();
        let id = get_or_create_account(&tx, "telegram", 1, None, None, "now").unwrap();
        assert!(id.starts_with("acc_") && id.len() == 20);
        assert_eq!(
            get_or_create_account(&tx, "telegram", 1, Some("name"), None, "later").unwrap(),
            id
        );
        let row:(String,i64,i64)=tx.query_row("SELECT subscription_key,university_subgroup,notifications_enabled FROM account_subscriptions",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
        assert_eq!(row, ("group:-1".into(), 2, 0));
        let count: i64 = tx
            .query_row("SELECT count(*) FROM accounts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        tx.execute("INSERT INTO users (platform,user_id,subscription_key,university_subgroup) VALUES ('vk',2,'group:-1',2)",[]).unwrap();
        tx.execute(
            "INSERT INTO account_identities(account_id,platform,user_id) VALUES (?,'vk',2)",
            [&id],
        )
        .unwrap();
        let sub = AccountSubscription {
            subscription_type: "group",
            key: "group:-2",
            title: Some("Другие"),
            url: Some("url"),
            group_name: Some("Другие"),
            schedule_id: Some(-2),
            subgroup: 0,
            primary: true,
            notifications: true,
        };
        add_subscription(&tx, &id, &sub, "later").unwrap();
        let (key,subgroup):(String,Option<i64>)=tx.query_row("SELECT subscription_key,university_subgroup FROM users WHERE platform='telegram' AND user_id=1",[],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
        assert_eq!(key, "group:-2");
        assert_eq!(subgroup, None);
        let vk_key: String = tx
            .query_row(
                "SELECT subscription_key FROM users WHERE platform='vk' AND user_id=2",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(vk_key, "group:-2");
        let new_id:i64=tx.query_row("SELECT id FROM account_subscriptions WHERE account_id=? AND subscription_key='group:-2'",[&id],|r|r.get(0)).unwrap();
        assert!(update_subscription(&tx, &id, new_id, None, Some(1), None, "new").unwrap());
        let prefs = Preferences {
            theme: Some("dark"),
            notifications_enabled: Some(false),
            ..Default::default()
        };
        assert!(update_preferences(&tx, &id, &prefs, "new").unwrap());
        let flags: Vec<i64> = {
            let mut q = tx
                .prepare("SELECT homework_notifications_enabled FROM users ORDER BY platform")
                .unwrap();
            q.query_map([], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        assert_eq!(flags, vec![0, 0]);
        assert!(update_preferences(
            &tx,
            &id,
            &Preferences {
                theme: Some("invalid"),
                ..Default::default()
            },
            "new"
        )
        .is_err());
        assert!(remove_subscription(&tx, &id, new_id).unwrap());
        let current: String = tx
            .query_row(
                "SELECT subscription_key FROM users WHERE platform='telegram'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(current, "group:-1");
    }
}
