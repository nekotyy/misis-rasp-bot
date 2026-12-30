use crate::{
    group_catalog::GroupCatalog,
    search::SearchCatalog,
    telegram_ui::{BotAction, SelectionFlow, SelectionRequest},
};
use rusqlite::{Connection, TransactionBehavior};
use serde_json::Value;

pub enum HandleOutcome {
    Handled,
    Unsupported,
}
#[derive(Default)]
pub struct TelegramEngine {
    pub(super) inline_pages: crate::telegram_search::InlinePages,
    bot_username: Option<String>,
    selection: SelectionFlow,
    search: crate::telegram_search::SearchFlow,
    group: crate::telegram_group::GroupFlow,
    personalization: crate::telegram_personalization::PersonalizationFlow,
    audience: crate::telegram_audience::AudienceFlow,
    report: crate::telegram_report::ReportFlow,
    donate: crate::telegram_donate::DonateFlow,
    admin: crate::telegram_admin::AdminFlow,
    recent: std::collections::HashMap<(String, i64), std::collections::VecDeque<String>>,
    pub awaiting_owner_reply: std::collections::HashMap<i64, (String, i64)>,
}
pub struct EngineContext<'a> {
    pub settings: &'a crate::config::Settings,
    pub groups: &'a GroupCatalog,
    pub search: &'a SearchCatalog,
    pub group_snapshots: &'a [crate::ScheduleSnapshot],
    pub now: chrono::NaiveDateTime,
    pub timestamp: f64,
}
fn reset_user_id(update: &Value) -> Option<i64> {
    if crate::telegram_group::chat_id(update).is_some() {
        return None;
    }
    if update
        .pointer("/callback_query/data")
        .and_then(Value::as_str)
        == Some("menu:start")
    {
        return update
            .pointer("/callback_query/from/id")
            .and_then(Value::as_i64);
    }
    if update.pointer("/message/chat/type").and_then(Value::as_str) != Some("private") {
        return None;
    }
    let command = update
        .pointer("/message/text")
        .and_then(Value::as_str)
        .and_then(|text| text.split_whitespace().next())
        .and_then(|command| command.split('@').next());
    if matches!(command, Some("/start" | "/cancel")) {
        update.pointer("/message/from/id").and_then(Value::as_i64)
    } else {
        None
    }
}
impl TelegramEngine {
    pub fn is_awaiting_import_lessons(&self, user_id: i64) -> bool {
        self.admin.awaiting_import_lessons.contains(&user_id)
    }

    pub fn handle(
        &mut self,
        db: &mut Connection,
        update: &Value,
        context: &EngineContext<'_>,
    ) -> Result<HandleOutcome, Box<dyn std::error::Error>> {
        self.handle_with_snapshot(db, update, context, None, None, None)
    }
    fn handle_with_snapshot(
        &mut self,
        db: &mut Connection,
        update: &Value,
        context: &EngineContext<'_>,
        resolved: Option<Option<&crate::ScheduleSnapshot>>,
        override_actions: Option<Vec<BotAction>>,
        group_access: Option<bool>,
    ) -> Result<HandleOutcome, Box<dyn std::error::Error>> {
        let Some(update_id) = update.get("update_id").and_then(Value::as_i64) else {
            return Ok(HandleOutcome::Unsupported);
        };
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let seen: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM telegram_processed_updates WHERE update_id=?)",
            [update_id],
            |r| r.get(0),
        )?;
        if seen {
            tx.commit()?;
            return Ok(HandleOutcome::Handled);
        }
        if let Some(query) = update.get("inline_query") {
            let Some(id) = query.get("id").and_then(Value::as_str) else {
                return Ok(HandleOutcome::Unsupported);
            };
            let text = query
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let answer =
                crate::telegram_search::inline_answer(&tx, context, id, text, &self.inline_pages)?;
            commit_actions(tx, update_id, &[answer], context.timestamp)?;
            return Ok(HandleOutcome::Handled);
        }
        let now = context.now.format("%Y-%m-%dT%H:%M:%S").to_string();
        let migrated = crate::telegram_group::record_chat(&tx, update, &now)?;
        if let Some(actions) =
            crate::telegram_group::membership_actions(update).or_else(|| migrated.then(Vec::new))
        {
            if !actions.is_empty() {
                if let Some(chat) = update
                    .pointer("/my_chat_member/chat/id")
                    .and_then(Value::as_i64)
                {
                    crate::database::restore_auto_disabled_chat(&tx, "telegram", chat)?;
                }
            }
            commit_actions(tx, update_id, &actions, context.timestamp)?;
            return Ok(HandleOutcome::Handled);
        }
        let reset_user = reset_user_id(update);
        let group_chat = crate::telegram_group::chat_id(update);
        let mut selection = self.selection.clone();
        let mut search = reset_user
            .filter(|id| self.search.has_user(*id))
            .map(|_| self.search.clone());
        let mut group = self.group.interested(update).then(|| self.group.clone());
        let mut personalization = (group_chat.is_none()
            && (self.personalization.interested(update)
                || reset_user.is_some_and(|id| self.personalization.has_user(id))))
        .then(|| self.personalization.clone());
        let mut audience = (group_chat.is_none()
            && (self.audience.interested(update)
                || reset_user.is_some_and(|id| self.audience.has_user(id))))
        .then(|| self.audience.clone());
        let mut report = (group_chat.is_none()
            && (self.report.interested(update)
                || reset_user.is_some_and(|id| self.report.has_user(id))))
        .then(|| self.report.clone());
        let mut donate = (group_chat.is_none()
            && (self.donate.interested(update)
                || reset_user.is_some_and(|id| self.donate.has_user(id))))
        .then(|| self.donate.clone());
        let mut admin = (group_chat.is_none()
            && (self.admin.interested(update)
                || reset_user.is_some_and(|id| self.admin.has_user(id))))
        .then(|| self.admin.clone());
        let actor = if let Some(chat) = group_chat {
            crate::telegram_ui::register_group_chat(&tx, update, &now)?;
            crate::database::get_user(&tx, "telegram", chat)?
        } else {
            crate::telegram_ui::register_actor(
                &tx,
                update,
                &context.settings.admin_telegram_ids,
                &context.settings.limited_admin_telegram_ids,
                &now,
            )?
        };
        let Some(user) = actor else {
            return Ok(HandleOutcome::Unsupported);
        };
        if update.pointer("/message/chat/type").and_then(Value::as_str) == Some("private") {
            if let Some(message) = update.get("message") {
                let from_id = message
                    .pointer("/from/id")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let is_admin = context.settings.admin_telegram_ids.contains(&from_id)
                    || context
                        .settings
                        .limited_admin_telegram_ids
                        .contains(&from_id)
                    || user.is_admin;
                if !is_admin && from_id != 0 {
                    record_recent(&mut self.recent, from_id, message);
                }
            }
        }
        if let Some(id) = reset_user {
            selection.reset_user(id);
            if let Some(search) = search.as_mut() {
                search.reset_user(id);
            }
            if let Some(personalization) = personalization.as_mut() {
                personalization.reset_user(id);
            }
            if let Some(audience) = audience.as_mut() {
                audience.reset_user(id);
            }
            if let Some(report) = report.as_mut() {
                report.reset_user(id);
            }
            if let Some(donate) = donate.as_mut() {
                donate.reset_user(id);
            }
            if let Some(admin) = admin.as_mut() {
                admin.reset_user(id);
            }
        }
        let snapshot = if let Some(resolved) = resolved {
            resolved.cloned()
        } else if let (Some(key), Some(title)) = (
            user.subscription_key.as_deref(),
            user.subscription_title.as_deref(),
        ) {
            if key.is_empty() || title.is_empty() {
                None
            } else {
                crate::database::latest_snapshot(&tx, "current", user.schedule_id, Some(key))?
                    .map(|row| row.content)
            }
        } else {
            None
        };
        let university = crate::subgroups::is_university_group(Some(&user))
            || user
                .subscription_url
                .as_deref()
                .and_then(crate::sources::university_kind)
                .is_some();
        let callback = update.get("callback_query");
        let personal_actions = match personalization.as_mut() {
            Some(flow) => flow.handle(&tx, update, &user)?,
            None => None,
        };
        let audience_actions = match audience.as_mut() {
            Some(flow) => flow.handle(&tx, update, &user, context, &now)?,
            None => None,
        };
        let report_actions = match report.as_mut() {
            Some(flow) => flow.handle(&tx, update, &user, context, &now)?,
            None => None,
        };
        let donate_actions = match donate.as_mut() {
            Some(flow) => flow.handle(&tx, update, &user, context, &now)?,
            None => None,
        };
        let admin_actions = match admin.as_mut() {
            Some(flow) => flow.handle(&tx, update, &user, context, &now)?,
            None => None,
        };
        let actions = if let Some(actions) = override_actions {
            actions
        } else if let Some(actions) = admin_actions {
            actions
        } else if let Some(actions) = donate_actions {
            actions
        } else if let Some(actions) = report_actions {
            actions
        } else if let Some(actions) = audience_actions {
            actions
        } else if let Some(actions) = personal_actions {
            actions
        } else if let Some(actions) = match group.as_mut() {
            Some(group) => group.handle(&tx, update, group_access, context, &now)?,
            None => None,
        } {
            actions
        } else if group_chat.is_some() {
            crate::telegram_ui::route_group(update, snapshot.as_ref(), context.now.date(), &user)
        } else if let Some(actions) =
            crate::telegram_subgroup::handle(&tx, update, &user, snapshot.as_ref(), &now)?
        {
            actions
        } else if let Some(callback) = callback.filter(|v| {
            v.get("data")
                .and_then(Value::as_str)
                .is_some_and(|s| s.starts_with("teacher:"))
        }) {
            let Some(chat_id) = callback.pointer("/message/chat/id").and_then(Value::as_i64) else {
                return Ok(HandleOutcome::Unsupported);
            };
            let Some(callback_id) = callback.get("id").and_then(Value::as_str) else {
                return Ok(HandleOutcome::Unsupported);
            };
            selection.choose_in_transaction(
                &tx,
                chat_id,
                user.user_id,
                callback_id,
                callback["data"].as_str().unwrap(),
                &now,
            )?
        } else if let Some(message) = update.get("message").filter(|_| {
            user.subscription_key.as_ref().is_none_or(|s| s.is_empty())
                || user
                    .subscription_title
                    .as_ref()
                    .is_none_or(|s| s.is_empty())
        }) {
            let text = message.get("text").and_then(Value::as_str).unwrap_or("");
            let chat = message.pointer("/chat/id").and_then(Value::as_i64);
            let private = message.pointer("/chat/type").and_then(Value::as_str) == Some("private");
            if private && !text.is_empty() && !text.starts_with('/') {
                let Some(chat_id) = chat else {
                    return Ok(HandleOutcome::Unsupported);
                };
                selection.input_in_transaction(
                    &tx,
                    &SelectionRequest {
                        platform: "telegram",
                        chat_id,
                        user_id: user.user_id,
                        input: text,
                        groups: context.groups,
                        search: context.search,
                        snapshots: context.group_snapshots,
                        now: &now,
                    },
                )?
            } else {
                let Some(actions) = crate::telegram_ui::route_stateful_in_transaction(
                    &tx,
                    update,
                    snapshot.as_ref(),
                    context.now.date(),
                    university,
                    &context.settings.miniapp_url,
                    &now,
                )?
                else {
                    return Ok(HandleOutcome::Unsupported);
                };
                actions
            }
        } else if let Some(message) = update.get("message").filter(|message| {
            message.pointer("/chat/type").and_then(Value::as_str) == Some("private")
                && message
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.starts_with('/'))
        }) {
            let forwarded = owner_forward_actions(&self.recent, update, context.settings);
            if message.pointer("/reply_to_message").is_some()
                || message.pointer("/forward_origin").is_some()
            {
                if forwarded.is_empty() {
                    return Ok(HandleOutcome::Unsupported);
                }
                forwarded
            } else {
                let Some(chat) = message.pointer("/chat/id").and_then(Value::as_i64) else {
                    return Ok(HandleOutcome::Unsupported);
                };
                let week = crate::telegram_ui::snapshot_current_week(
                    snapshot.as_ref(),
                    context.now.date(),
                );
                let mut actions = forwarded;
                actions.push(BotAction {
                    method: "sendMessage".into(),
                    payload: serde_json::json!({"chat_id":chat,"text":crate::telegram_ui::welcome_text(Some(&user),week,university),"parse_mode":"HTML","reply_markup":crate::telegram_ui::start_keyboard(Some(&user))}),
                });
                actions
            }
        } else {
            let forwarded = owner_forward_actions(&self.recent, update, context.settings);
            if !forwarded.is_empty() {
                forwarded
            } else {
                let Some(actions) = crate::telegram_ui::route_stateful_in_transaction(
                    &tx,
                    update,
                    snapshot.as_ref(),
                    context.now.date(),
                    university,
                    &context.settings.miniapp_url,
                    &now,
                )?
                else {
                    return Ok(HandleOutcome::Unsupported);
                };
                actions
            }
        };
        commit_actions(tx, update_id, &actions, context.timestamp)?;
        self.selection = selection;
        if let Some(search) = search {
            self.search = search;
        }
        if let Some(group) = group {
            self.group = group;
        }
        if let Some(personalization) = personalization {
            self.personalization = personalization;
        }
        if let Some(audience) = audience {
            self.audience = audience;
        }
        if let Some(report) = report {
            self.report = report;
        }
        if let Some(donate) = donate {
            self.donate = donate;
        }
        if let Some(admin) = admin {
            self.admin = admin;
        }
        Ok(HandleOutcome::Handled)
    }
}
fn commit_actions(
    tx: rusqlite::Transaction<'_>,
    update_id: i64,
    actions: &[BotAction],
    timestamp: f64,
) -> rusqlite::Result<()> {
    enqueue_actions_in_transaction(&tx, update_id, actions, timestamp)?;
    tx.execute(
        "INSERT INTO telegram_processed_updates(update_id,processed_at) VALUES (?,?)",
        rusqlite::params![update_id, timestamp],
    )?;
    tx.commit()
}

pub fn ensure_schema(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS telegram_processed_updates(
            update_id INTEGER PRIMARY KEY, processed_at REAL NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_telegram_processed_at ON telegram_processed_updates(processed_at);
        CREATE TABLE IF NOT EXISTS telegram_chats(
            chat_id INTEGER PRIMARY KEY CHECK(chat_id < 0),
            title TEXT,
            is_member INTEGER CHECK(is_member IN (0, 1)),
            updated_at TEXT NOT NULL
        );",
    )
}
pub fn enqueue_actions(
    db: &mut Connection,
    update_id: i64,
    actions: &[BotAction],
    now: f64,
) -> rusqlite::Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    enqueue_actions_in_transaction(&tx, update_id, actions, now)?;
    tx.commit()
}
pub fn enqueue_actions_in_transaction(
    tx: &rusqlite::Transaction<'_>,
    update_id: i64,
    actions: &[BotAction],
    now: f64,
) -> rusqlite::Result<()> {
    for (index, action) in actions.iter().enumerate() {
        let id = format!("telegram-update:{update_id}:{index}");
        let peer = action
            .payload
            .get("chat_id")
            .and_then(|v| {
                v.as_i64()
                    .map(|n| n.to_string())
                    .or_else(|| v.as_str().map(str::to_owned))
            })
            .unwrap_or_else(|| format!("{}:{id}", action.method));
        let metadata = serde_json::json!({"campaign_type":"interactive"});
        let ttl = if matches!(
            action.method.as_str(),
            "answerCallbackQuery" | "answerInlineQuery"
        ) {
            8.0
        } else {
            86400.0
        };
        let item = crate::outbox::Delivery {
            id: &id,
            platform: "telegram",
            peer: &peer,
            method: &action.method,
            payload: &action.payload,
            metadata: &metadata,
            ttl,
        };
        crate::outbox::enqueue_in_transaction(tx, &[item], now)?;
    }
    Ok(())
}

pub fn cleanup_processed(db: &Connection, now: f64) -> rusqlite::Result<usize> {
    db.execute(
        "DELETE FROM telegram_processed_updates WHERE processed_at<?",
        [now - 90.0 * 86400.0],
    )
}

pub enum PollError {
    Transport(crate::notification::DeliveryFailure),
    Handler(Box<dyn std::error::Error>),
}

impl std::fmt::Debug for PollError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(error) => write!(f, "Transport({error:?})"),
            Self::Handler(error) => write!(f, "Handler({error})"),
        }
    }
}
pub enum PollOutcome {
    Processed(usize),
    Unsupported {
        processed: usize,
        update_id: Option<i64>,
    },
}
async fn week_actions(
    parser: &crate::parser::ScheduleParser,
    update: &Value,
    user: Option<&crate::UserRecord>,
    now: chrono::NaiveDateTime,
) -> Option<Vec<BotAction>> {
    let callback = update.get("callback_query")?;
    let id = callback.get("id")?.as_str()?;
    let chat_id = callback.pointer("/message/chat/id")?.as_i64()?;
    let data = callback
        .get("data")?
        .as_str()?
        .strip_prefix("schedule:week:")?;
    let result: Result<(String, String), Box<dyn std::error::Error>> = async {
        let (date, variant) = data.split_once(':').ok_or("Неверный вариант")?;
        let date = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")?;
        let variant: u8 = variant.parse()?;
        let user = user.ok_or("Пользователь не найден")?;
        let url = if let Some(schedule_id) = user.schedule_id.filter(|id| *id < 0) {
            parser.build_schedule_url(schedule_id)?
        } else {
            user.subscription_url
                .as_deref()
                .filter(|url| crate::sources::university_kind(url).is_some())
                .ok_or("Источник недоступен")?
                .to_owned()
        };
        let snapshot = match variant {
            0 => parser.parse_from_url(&url, now).await?.0,
            1 | 2 => parser.parse_university_variant(&url, variant, date).await?,
            _ => return Err("Неверный вариант".into()),
        };
        let date_iso = date.to_string();
        let text = snapshot
            .days
            .iter()
            .find(|day| day.date_iso == date_iso)
            .map(|day| {
                crate::format::format_day(
                    day,
                    crate::subgroups::personal_subgroup(Some(user))
                        .and_then(|n| u32::try_from(n).ok()),
                    true,
                    now.date(),
                )
            })
            .unwrap_or_else(|| "На эту дату нет данных.".into());
        Ok((text, date_iso))
    }
    .await;
    let (text, keyboard) = match result {
        Ok((text, date)) => (text, crate::telegram_ui::university_keyboard(&date)),
        Err(_) => (
            "Не удалось загрузить вариант расписания. Попробуй позже.".into(),
            crate::notification::telegram_keyboard(),
        ),
    };
    Some(vec![
        BotAction {
            method: "sendMessage".into(),
            payload: serde_json::json!({"chat_id": chat_id, "text": text, "parse_mode": "HTML", "reply_markup": keyboard}),
        },
        BotAction {
            method: "answerCallbackQuery".into(),
            payload: serde_json::json!({"callback_query_id": id}),
        },
    ])
}
pub async fn poll_iteration(
    poll: &mut crate::telegram_poll::TelegramLongPoll,
    api: &crate::notification::ApiTransport,
    engine: &mut TelegramEngine,
    db: &mut Connection,
    context: &EngineContext<'_>,
) -> Result<PollOutcome, PollError> {
    poll_iteration_with_parser(poll, api, engine, db, context, None).await
}
pub async fn poll_iteration_with_parser(
    poll: &mut crate::telegram_poll::TelegramLongPoll,
    api: &crate::notification::ApiTransport,
    engine: &mut TelegramEngine,
    db: &mut Connection,
    context: &EngineContext<'_>,
    parser: Option<&crate::parser::ScheduleParser>,
) -> Result<PollOutcome, PollError> {
    let updates = poll.fetch(api).await.map_err(PollError::Transport)?;
    process_poll_updates(poll, api, engine, db, context, parser, updates).await
}

/// Обрабатывает уже полученные обновления, чтобы ожидание сети можно было
/// выполнять без удержания общей блокировки подключения SQLite.
/// Импорт пар из JSON-файла: Telegram присылает документ, а не текст.
/// Документ скачивается до обработки и подменяет текст сообщения.
async fn load_import_document(
    update: &mut Value,
    engine: &TelegramEngine,
    api: &crate::notification::ApiTransport,
) -> Result<Option<String>, String> {
    let Some(message) = update.get("message") else {
        return Ok(None);
    };
    let Some(from_id) = message.pointer("/from/id").and_then(Value::as_i64) else {
        return Ok(None);
    };
    let Some(file_id) = message
        .pointer("/document/file_id")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return Ok(None);
    };
    if !engine.is_awaiting_import_lessons(from_id) {
        return Ok(None);
    }
    let bytes = api.get_telegram_document(&file_id).await?;
    let text = String::from_utf8(bytes).map_err(|_| {
        "Не удалось прочитать документ: файл не в UTF-8. Пришли JSON-текст сообщением.".to_string()
    })?;
    if text.trim().is_empty() {
        return Err("Пришли JSON-файл или отправь JSON-текст сообщением.".into());
    }
    if let Some(object) = update.get_mut("message").and_then(Value::as_object_mut) {
        object.insert("text".into(), Value::String(text));
    }
    Ok(Some("document".into()))
}

pub async fn process_poll_updates(
    poll: &mut crate::telegram_poll::TelegramLongPoll,
    api: &crate::notification::ApiTransport,
    engine: &mut TelegramEngine,
    db: &mut Connection,
    context: &EngineContext<'_>,
    parser: Option<&crate::parser::ScheduleParser>,
    updates: Vec<Value>,
) -> Result<PollOutcome, PollError> {
    let mut processed = 0;
    for mut update in updates {
        let from_id = update
            .pointer("/callback_query/from/id")
            .or_else(|| update.pointer("/message/from/id"))
            .and_then(Value::as_i64);
        let is_admin = from_id
            .map(|id| {
                context.settings.admin_telegram_ids.contains(&id)
                    || context.settings.limited_admin_telegram_ids.contains(&id)
            })
            .unwrap_or(false);
        let group_chat = crate::telegram_group::chat_id(&update);
        if let Some(recipient) = update
            .pointer("/message/text")
            .and_then(Value::as_str)
            .and_then(|text| text.split_whitespace().next())
            .filter(|command| command.starts_with('/') && group_chat.is_some())
            .and_then(|command| command.split_once('@').map(|(_, recipient)| recipient))
        {
            if engine.bot_username.is_none() {
                let bot = api
                    .send("telegram", "getMe", &serde_json::json!({}))
                    .await
                    .map_err(PollError::Transport)?;
                engine.bot_username = bot
                    .get("username")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
            if !engine
                .bot_username
                .as_deref()
                .is_some_and(|username| username.eq_ignore_ascii_case(recipient))
            {
                if poll.acknowledge(&update) {
                    processed += 1;
                }
                continue;
            }
        }
        if let (Some(admin_id), Some(update_id)) =
            (from_id, update.get("update_id").and_then(Value::as_i64))
        {
            if is_admin && group_chat.is_none() {
                if let Some(target) = update
                    .pointer("/callback_query/data")
                    .and_then(Value::as_str)
                    .and_then(|data| data.strip_prefix("owner:reply:"))
                {
                    if let Ok(target_id) = target.parse::<i64>() {
                        engine
                            .awaiting_owner_reply
                            .insert(admin_id, ("telegram".into(), target_id));
                        let callback_id = update
                            .pointer("/callback_query/id")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let actions = vec![
                            BotAction {
                                method: "answerCallbackQuery".into(),
                                payload: serde_json::json!({"callback_query_id": callback_id, "text": "Напиши ответ следующим сообщением."}),
                            },
                            BotAction {
                                method: "sendMessage".into(),
                                payload: serde_json::json!({
                                    "chat_id": admin_id,
                                    "text": format!("Ответ пользователю <code>{target_id}</code>.\nОтправь текст одним сообщением или /cancel для отмены."),
                                    "parse_mode": "HTML"
                                }),
                            },
                        ];
                        enqueue_actions(db, update_id, &actions, context.timestamp)
                            .map_err(|error| PollError::Handler(Box::new(error)))?;
                        if poll.acknowledge(&update) {
                            processed += 1;
                        }
                        continue;
                    }
                }
                if let Some((platform, target_id)) =
                    engine.awaiting_owner_reply.get(&admin_id).cloned()
                {
                    if let Some(text) = update.pointer("/message/text").and_then(Value::as_str) {
                        let text = text.trim();
                        if text.eq_ignore_ascii_case("/cancel")
                            || text.eq_ignore_ascii_case("отмена")
                        {
                            engine.awaiting_owner_reply.remove(&admin_id);
                            let actions = vec![BotAction {
                                method: "sendMessage".into(),
                                payload: serde_json::json!({"chat_id": admin_id, "text": "Ответ пользователю отменён.", "parse_mode": "HTML"}),
                            }];
                            enqueue_actions(db, update_id, &actions, context.timestamp)
                                .map_err(|error| PollError::Handler(Box::new(error)))?;
                            if poll.acknowledge(&update) {
                                processed += 1;
                            }
                            continue;
                        }
                        if !text.is_empty() && !text.starts_with('/') {
                            engine.awaiting_owner_reply.remove(&admin_id);
                            let mut actions = Vec::new();
                            if platform == "telegram" {
                                actions.push(BotAction {
                                    method: "sendMessage".into(),
                                    payload: serde_json::json!({
                                        "chat_id": target_id,
                                        "text": format!("<b>Ответ от администратора:</b>\n\n{}", crate::format::escape_html(text)),
                                        "parse_mode": "HTML"
                                    }),
                                });
                            }
                            actions.push(BotAction {
                                method: "sendMessage".into(),
                                payload: serde_json::json!({
                                    "chat_id": admin_id,
                                    "text": format!("Ответ успешно отправлен пользователю <code>{target_id}</code> ({platform})!"),
                                    "parse_mode": "HTML"
                                }),
                            });
                            enqueue_actions(db, update_id, &actions, context.timestamp)
                                .map_err(|error| PollError::Handler(Box::new(error)))?;
                            if poll.acknowledge(&update) {
                                processed += 1;
                            }
                            continue;
                        }
                    }
                }
            }
        }

        let imported = if group_chat.is_none() {
            load_import_document(&mut update, engine, api).await
        } else {
            Ok(None)
        };
        match imported {
            Ok(None) => {}
            Ok(Some(_)) => {}
            Err(error) => {
                let chat_id = update.pointer("/message/chat/id").and_then(Value::as_i64);
                let update_id = update.get("update_id").and_then(Value::as_i64);
                if let (Some(chat_id), Some(update_id)) = (chat_id, update_id) {
                    let actions = vec![BotAction {
                        method: "sendMessage".into(),
                        payload: serde_json::json!({
                            "chat_id": chat_id,
                            "text": format!("<b>Ошибка обработки JSON:</b>\n{}", crate::format::escape_html(&error)),
                            "parse_mode": "HTML"
                        }),
                    }];
                    enqueue_actions(db, update_id, &actions, context.timestamp)
                        .map_err(|error| PollError::Handler(Box::new(error)))?;
                }
                if poll.acknowledge(&update) {
                    processed += 1;
                }
                continue;
            }
        }

        let data = update
            .pointer("/callback_query/data")
            .and_then(Value::as_str);
        let command = update
            .pointer("/message/text")
            .and_then(Value::as_str)
            .and_then(|text| text.split_whitespace().next())
            .and_then(|text| text.split('@').next());
        let schedule_request = matches!(
            data,
            Some("schedule:today" | "schedule:tomorrow" | "schedule:day_after")
        );
        let generic_private_text = update.pointer("/message/chat/type").and_then(Value::as_str)
            == Some("private")
            && update.pointer("/message/reply_to_message").is_none()
            && update
                .pointer("/message/text")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.starts_with('/'))
            && !engine.audience.takes_precedence(&update)
            && !engine.report.takes_precedence(&update)
            && !engine.donate.takes_precedence(&update)
            && !engine.admin.interested(&update)
            && !engine.search.interested(&update);
        let needs_snapshot = matches!(
            data,
            Some(
                "schedule:today"
                    | "schedule:tomorrow"
                    | "schedule:day_after"
                    | "menu:start"
                    | "menu:subgroup"
            )
        ) || data.is_some_and(|data| data.starts_with("subgroup:"))
            || generic_private_text
            || (matches!(command, Some("/start" | "/cancel"))
                && update.pointer("/message/chat/type").and_then(Value::as_str) == Some("private"));
        let actor_id = group_chat.or(from_id);
        let is_week = data.is_some_and(|s| s.starts_with("schedule:week:"));
        let already_processed = match update.get("update_id").and_then(Value::as_i64) {
            Some(id) => db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM telegram_processed_updates WHERE update_id=?)",
                    [id],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(|err| PollError::Handler(Box::new(err)))?,
            _ => false,
        };
        let resolved = if let (Some(parser), Some(actor_id)) = (
            parser.filter(|_| needs_snapshot && !already_processed),
            actor_id,
        ) {
            let user = crate::database::get_user(db, "telegram", actor_id)
                .map_err(|err| PollError::Handler(Box::new(err)))?;
            match user {
                Some(user)
                    if schedule_request
                        || user.schedule_id.is_some_and(|id| id < 0)
                        || user
                            .subscription_url
                            .as_deref()
                            .and_then(crate::sources::university_kind)
                            .is_some() =>
                {
                    Some(
                        crate::snapshot_resolver::resolve(db, parser, &user, context.now)
                            .await
                            .map_err(PollError::Handler)?,
                    )
                }
                _ => None,
            }
        } else {
            None
        };
        let private_group_setup = crate::telegram_group::needs_bot_identity(&update);
        let private_setup_actions = if private_group_setup && !already_processed {
            let bot = api
                .send("telegram", "getMe", &serde_json::json!({}))
                .await
                .map_err(PollError::Transport)?;
            crate::telegram_group::private_setup_actions(
                &update,
                bot.get("username").and_then(Value::as_str).unwrap_or("bot"),
            )
        } else {
            None
        };
        let mut next_search = parser
            .filter(|_| {
                !already_processed
                    && !private_group_setup
                    && (group_chat.is_some()
                        || update.pointer("/message/reply_to_message").is_none())
                    && reset_user_id(&update).is_none()
                    && (group_chat.is_some()
                        || (!engine.audience.takes_precedence(&update)
                            && !engine.report.takes_precedence(&update)
                            && !engine.donate.takes_precedence(&update)
                            && !engine.admin.interested(&update)))
                    && engine.search.interested(&update)
            })
            .map(|_| engine.search.clone());
        let search_actions = if let (Some(parser), Some(search)) = (parser, next_search.as_mut()) {
            search
                .process(
                    db,
                    parser,
                    &update,
                    (context.groups, context.search, context.group_snapshots),
                    context.now,
                )
                .await
                .map_err(PollError::Handler)?
        } else {
            None
        };
        let week_actions = if let (Some(parser), Some(actor_id)) =
            (parser.filter(|_| is_week && !already_processed), actor_id)
        {
            let user = crate::database::get_user(db, "telegram", actor_id)
                .map_err(|err| PollError::Handler(Box::new(err)))?;
            week_actions(parser, &update, user.as_ref(), context.now).await
        } else {
            None
        };
        let group_access = if !already_processed {
            match engine.group.requires_authorization(&update) {
                Some((chat, actor)) => Some(
                    crate::telegram_group::check_admin(api, chat, actor)
                        .await
                        .map_err(PollError::Transport)?,
                ),
                None => None,
            }
        } else {
            None
        };
        let handled = engine.handle_with_snapshot(
            db,
            &update,
            context,
            resolved.as_ref().map(Option::as_ref),
            private_setup_actions.or(search_actions).or(week_actions),
            group_access,
        );
        let handled = match handled {
            Ok(outcome) => outcome,
            Err(error) => {
                if error.downcast_ref::<rusqlite::Error>().is_some() {
                    // Ошибка хранилища: событие нельзя подтверждать, нужен останов.
                    return Err(PollError::Handler(error));
                }
                let message = error.to_string();
                eprintln!("Telegram: ошибка обработки события: {message}");
                let created = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string();
                let _ = db.execute(
                    "INSERT INTO system_errors(component,error_type,message,details,created_at) VALUES ('telegram','handler',?,'',?)",
                    rusqlite::params![message, created],
                );
                let text = format!(
                    "<b>Ошибка обработки события Telegram</b>\n\n<code>{}</code>",
                    crate::format::escape_html(&message)
                );
                let actions: Vec<BotAction> = context
                    .settings
                    .admin_telegram_ids
                    .iter()
                    .map(|admin_id| BotAction {
                        method: "sendMessage".into(),
                        payload: serde_json::json!({
                            "chat_id": admin_id,
                            "text": text,
                            "parse_mode": "HTML"
                        }),
                    })
                    .collect();
                if !actions.is_empty() {
                    if let Some(update_id) = update.get("update_id").and_then(Value::as_i64) {
                        let _ = enqueue_actions(db, update_id, &actions, context.timestamp);
                    }
                }
                if !poll.acknowledge(&update) {
                    return Ok(PollOutcome::Unsupported {
                        processed,
                        update_id: None,
                    });
                }
                processed += 1;
                continue;
            }
        };
        match handled {
            HandleOutcome::Handled => {
                if let Some(search) = next_search {
                    engine.search = search;
                }
                if !poll.acknowledge(&update) {
                    return Ok(PollOutcome::Unsupported {
                        processed,
                        update_id: None,
                    });
                }
                processed += 1;
            }
            HandleOutcome::Unsupported => {
                // Python молча пропускает события без зарегистрированного
                // обработчика. Подтверждаем такое событие, чтобы одно
                // неизвестное сообщение не останавливало весь приём.
                if !poll.acknowledge(&update) {
                    return Ok(PollOutcome::Unsupported {
                        processed,
                        update_id: None,
                    });
                }
                eprintln!(
                    "Telegram: пропущено неподдержанное событие {:?}",
                    update.get("update_id")
                );
                processed += 1;
            }
        }
    }
    Ok(PollOutcome::Processed(processed))
}

fn attachment_label(message: &Value) -> Option<&'static str> {
    const LABELS: [(&str, &str); 12] = [
        ("photo", "фото"),
        ("video", "видео"),
        ("animation", "гифка"),
        ("voice", "голосовое"),
        ("video_note", "видеосообщение"),
        ("audio", "аудио"),
        ("document", "документ"),
        ("sticker", "стикер"),
        ("location", "геопозиция"),
        ("contact", "контакт"),
        ("poll", "опрос"),
        ("dice", "кубик"),
    ];
    LABELS
        .iter()
        .find(|(key, _)| message.get(*key).is_some())
        .map(|(_, label)| *label)
}

fn message_preview(text: Option<&str>, attachment: Option<&str>) -> String {
    let mut parts = Vec::new();
    if let Some(text) = text.map(str::trim).filter(|text| !text.is_empty()) {
        parts.push(text.split_whitespace().collect::<Vec<_>>().join(" "));
    }
    if let Some(attachment) = attachment {
        parts.push(attachment.to_string());
    }
    let preview = if parts.is_empty() {
        "без текста".to_string()
    } else {
        parts.join(" ")
    };
    if preview.chars().count() > 160 {
        let mut short: String = preview.chars().take(157).collect();
        short = short.trim_end().to_string();
        format!("{short}...")
    } else {
        preview
    }
}

fn record_recent(
    recent: &mut std::collections::HashMap<(String, i64), std::collections::VecDeque<String>>,
    user_id: i64,
    message: &Value,
) {
    if is_service_message(message) {
        return;
    }
    let text = message
        .get("text")
        .or_else(|| message.get("caption"))
        .and_then(Value::as_str);
    let attachment = attachment_label(message).map(str::to_string);
    let mut preview = message_preview(text, attachment.as_deref());
    if message.get("forward_origin").is_some() {
        preview = format!("пересланное ({preview})");
    }
    let bucket = recent.entry(("telegram".to_string(), user_id)).or_default();
    if bucket.len() >= 5 {
        bucket.pop_front();
    }
    bucket.push_back(format!(
        "{} {}",
        chrono::Local::now().format("%H:%M"),
        preview
    ));
}

/// Пересылает необработанное личное сообщение владельцу и присылает контекст
/// с кнопками «Ответить» и «Посмотреть профиль». Для админов и групп пусто.
fn owner_forward_actions(
    recent: &std::collections::HashMap<(String, i64), std::collections::VecDeque<String>>,
    update: &Value,
    settings: &crate::config::Settings,
) -> Vec<BotAction> {
    let Some(message) = update.get("message") else {
        return Vec::new();
    };
    if message.pointer("/chat/type").and_then(Value::as_str) != Some("private")
        || is_service_message(message)
    {
        return Vec::new();
    }
    let Some(from_id) = message.pointer("/from/id").and_then(Value::as_i64) else {
        return Vec::new();
    };
    if settings.admin_telegram_ids.contains(&from_id)
        || settings.limited_admin_telegram_ids.contains(&from_id)
    {
        return Vec::new();
    }
    let Some(admin_id) = settings.admin_telegram_ids.first() else {
        return Vec::new();
    };
    let Some(chat_id) = message.pointer("/chat/id").and_then(Value::as_i64) else {
        return Vec::new();
    };
    let Some(message_id) = message.get("message_id").and_then(Value::as_i64) else {
        return Vec::new();
    };
    let has_text = message
        .get("text")
        .or_else(|| message.get("caption"))
        .and_then(Value::as_str)
        .is_some_and(|text| !text.trim().is_empty());
    if !has_text && attachment_label(message).is_none() && message.get("forward_origin").is_none() {
        return Vec::new();
    }
    let mut actions = vec![BotAction {
        method: "forwardMessage".into(),
        payload: serde_json::json!({
            "chat_id": admin_id,
            "from_chat_id": chat_id,
            "message_id": message_id
        }),
    }];
    let display = message
        .pointer("/from/full_name")
        .and_then(Value::as_str)
        .or_else(|| message.pointer("/from/first_name").and_then(Value::as_str))
        .unwrap_or("Пользователь");
    let username = message.pointer("/from/username").and_then(Value::as_str);
    let profile = username
        .filter(|name| !name.is_empty())
        .map(|name| format!("https://t.me/{name}"))
        .unwrap_or_else(|| format!("tg://user?id={from_id}"));
    let context_lines: Vec<String> = recent
        .get(&("telegram".to_string(), from_id))
        .map(|bucket| {
            bucket
                .iter()
                .enumerate()
                .map(|(index, line)| format!("{}. {}", index + 1, crate::format::escape_html(line)))
                .collect()
        })
        .unwrap_or_default();
    let context = if context_lines.is_empty() {
        "нет предыдущих сообщений".to_string()
    } else {
        context_lines.join("\n")
    };
    let text = format!(
        "<b>Новое сообщение пользователя</b>\n\n<b>От:</b> <a href=\"{}\">{}</a> (ID: <code>{from_id}</code>)\n<b>Время:</b> {}\n\n<b>Последние сообщения:</b>\n{context}\n\nНажми «Ответить», чтобы ответить пользователю.",
        crate::format::escape_html(&profile),
        crate::format::escape_html(display),
        chrono::Local::now().format("%d.%m.%Y %H:%M:%S")
    );
    let keyboard = serde_json::json!({
        "inline_keyboard": [
            [{"text": "Ответить", "callback_data": format!("owner:reply:{from_id}")}],
            [{"text": "Посмотреть профиль", "url": profile}]
        ]
    });
    actions.push(BotAction {
        method: "sendMessage".into(),
        payload: serde_json::json!({"chat_id": admin_id, "text": text, "parse_mode": "HTML", "reply_markup": keyboard}),
    });
    actions
}

fn is_service_message(message: &Value) -> bool {
    ["text", "caption"].into_iter().any(|field| {
        message
            .get(field)
            .and_then(Value::as_str)
            .is_some_and(|text| text.trim_start().starts_with('/'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn unhandled_private_message_is_forwarded_to_owner_with_context() {
        let mut db = Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();
        db.execute(
            "INSERT INTO users(platform,user_id,subscription_type,subscription_key,subscription_title,group_name,schedule_id,created_at,last_seen_at) VALUES ('telegram',42,'group','group:1','ИСП-25-1','ИСП-25-1',1,'now','now')",
            [],
        )
        .unwrap();
        let mut settings = crate::config::Settings::from_map(&Default::default()).unwrap();
        settings.admin_telegram_ids = vec![999];
        let groups = GroupCatalog::default();
        let search = SearchCatalog::default();
        let context = EngineContext {
            settings: &settings,
            groups: &groups,
            search: &search,
            group_snapshots: &[],
            now: chrono::NaiveDate::from_ymd_opt(2026, 11, 9)
                .unwrap()
                .and_hms_opt(12, 0, 0)
                .unwrap(),
            timestamp: 100.0,
        };
        let mut engine = TelegramEngine::default();
        let update = json!({"update_id":700,"message":{"message_id":5,"chat":{"id":42,"type":"private"},"from":{"id":42,"first_name":"Иван"},"text":"Подскажите, где 305 кабинет?"}});
        assert!(matches!(
            engine.handle(&mut db, &update, &context).unwrap(),
            HandleOutcome::Handled
        ));
        let count: i64 = db
            .query_row(
                "SELECT count(*) FROM delivery_outbox WHERE method='forwardMessage'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
        let notification = crate::outbox::get(&db, "telegram-update:700:1")
            .unwrap()
            .unwrap();
        assert!(notification
            .payload_json
            .contains("Новое сообщение пользователя"));
        assert!(notification.payload_json.contains("owner:reply:42"));
        assert!(notification
            .payload_json
            .contains("Подскажите, где 305 кабинет?"));
    }

    #[tokio::test]
    async fn owner_reply_is_delivered_to_user_and_confirmed() {
        let mut db = Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();
        let mut settings = crate::config::Settings::from_map(&Default::default()).unwrap();
        settings.admin_telegram_ids = vec![999];
        let groups = GroupCatalog::default();
        let search = SearchCatalog::default();
        let context = EngineContext {
            settings: &settings,
            groups: &groups,
            search: &search,
            group_snapshots: &[],
            now: chrono::NaiveDate::from_ymd_opt(2026, 11, 9)
                .unwrap()
                .and_hms_opt(12, 0, 0)
                .unwrap(),
            timestamp: 100.0,
        };
        let mut engine = TelegramEngine::default();
        let mut poll = crate::telegram_poll::TelegramLongPoll::new(1);
        let updates = vec![
            json!({"update_id":710,"callback_query":{"id":"cb","from":{"id":999},"message":{"message_id":1,"chat":{"id":999}},"data":"owner:reply:42"}}),
            json!({"update_id":711,"message":{"message_id":2,"chat":{"id":999,"type":"private"},"from":{"id":999},"text":"Кабинет на третьем этаже."}}),
        ];
        process_poll_updates(
            &mut poll,
            &crate::notification::ApiTransport::new(
                "http://127.0.0.1:1",
                "http://127.0.0.1:1",
                "t".into(),
                "".into(),
                "5.131",
            )
            .unwrap(),
            &mut engine,
            &mut db,
            &context,
            None,
            updates,
        )
        .await
        .unwrap();
        let delivered = crate::outbox::get(&db, "telegram-update:711:0")
            .unwrap()
            .unwrap();
        assert!(delivered.payload_json.contains("\"chat_id\":42"));
        assert!(delivered.payload_json.contains("Ответ от администратора"));
        let confirmation = crate::outbox::get(&db, "telegram-update:711:1")
            .unwrap()
            .unwrap();
        assert!(confirmation
            .payload_json
            .contains("Ответ успешно отправлен"));
    }

    #[test]
    fn start_registers_user_and_persists_response_once() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(crate::outbox::SCHEMA).unwrap();
        ensure_schema(&db).unwrap();
        db.execute_batch("CREATE TABLE users(platform TEXT,user_id INTEGER,username TEXT,full_name TEXT,subscription_type TEXT,subscription_key TEXT,subscription_title TEXT,subscription_url TEXT,audience_subscription_key TEXT,audience_subscription_title TEXT,audience_subscription_url TEXT,group_name TEXT,schedule_id INTEGER,is_admin INTEGER,is_editor INTEGER,homework_notifications_enabled INTEGER,delivery_disabled_auto INTEGER,created_at TEXT,last_seen_at TEXT,custom_sticker_file_id TEXT,university_subgroup INTEGER,PRIMARY KEY(platform,user_id));").unwrap();
        let settings = crate::config::Settings::from_map(&Default::default()).unwrap();
        let groups = GroupCatalog::default();
        let search = SearchCatalog::default();
        let now = chrono::NaiveDate::from_ymd_opt(2026, 11, 8)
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
        let update = json!({"update_id":10,"message":{"chat":{"id":42,"type":"private"},"from":{"id":42,"first_name":"Иван"},"text":"/start"}});
        let mut engine = TelegramEngine::default();
        assert!(matches!(
            engine.handle(&mut db, &update, &context).unwrap(),
            HandleOutcome::Handled
        ));
        assert!(matches!(
            engine.handle(&mut db, &update, &context).unwrap(),
            HandleOutcome::Handled
        ));
        assert_eq!(
            crate::database::get_user(&db, "telegram", 42)
                .unwrap()
                .unwrap()
                .full_name
                .as_deref(),
            Some("Иван")
        );
        let count: i64 = db
            .query_row("SELECT count(*) FROM delivery_outbox", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        let row = crate::outbox::get(&db, "telegram-update:10:0")
            .unwrap()
            .unwrap();
        assert!(row.payload_json.contains("Укажи свою группу"));
        db.execute_batch("CREATE TABLE account_identities(account_id TEXT,platform TEXT,user_id INTEGER); CREATE TABLE accounts(id TEXT,theme TEXT,accent TEXT,density TEXT,reduced_motion INTEGER,notifications_enabled INTEGER,updated_at TEXT); CREATE TRIGGER fail_delivery BEFORE INSERT ON delivery_outbox BEGIN SELECT RAISE(ABORT,'failure'); END;").unwrap();
        let callback = json!({"update_id":11,"callback_query":{"id":"cb","from":{"id":42,"first_name":"Иван"},"message":{"message_id":7,"chat":{"id":42}},"data":"settings:toggle_notifications"}});
        assert!(engine.handle(&mut db, &callback, &context).is_err());
        assert!(
            crate::database::get_user(&db, "telegram", 42)
                .unwrap()
                .unwrap()
                .homework_notifications_enabled
        );
        let marked: i64 = db
            .query_row(
                "SELECT count(*) FROM telegram_processed_updates WHERE update_id=11",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(marked, 0);
        db.execute_batch("DROP TRIGGER fail_delivery").unwrap();
        assert!(matches!(
            engine.handle(&mut db, &callback, &context).unwrap(),
            HandleOutcome::Handled
        ));
        assert!(matches!(
            engine.handle(&mut db, &callback, &context).unwrap(),
            HandleOutcome::Handled
        ));
        assert!(
            !crate::database::get_user(&db, "telegram", 42)
                .unwrap()
                .unwrap()
                .homework_notifications_enabled
        );
        let group = json!({"update_id":12,"message":{"chat":{"id":-100,"type":"supergroup","title":"Учебная"},"from":{"id":42,"first_name":"Иван"},"text":"/start"}});
        assert!(matches!(
            engine.handle(&mut db, &group, &context).unwrap(),
            HandleOutcome::Handled
        ));
        assert_eq!(
            crate::database::get_user(&db, "telegram", -100)
                .unwrap()
                .unwrap()
                .full_name
                .as_deref(),
            Some("TG group: Учебная")
        );
        assert_eq!(cleanup_processed(&db, 100.0 + 89.0 * 86400.0).unwrap(), 0);
        assert_eq!(cleanup_processed(&db, 100.0 + 91.0 * 86400.0).unwrap(), 3);
    }
}

#[cfg(test)]
mod selection_integration_tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn new_user_can_select_group_and_replayed_input_is_not_applied_twice() {
        let mut db = Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();
        let groups = GroupCatalog::new(vec![crate::group_catalog::GroupInfo {
            department_id: 1,
            department_code: "ИСП".into(),
            department_name: "Отделение".into(),
            group_name: "ИСП-25".into(),
            schedule_id: Some(123),
            url: "http://college/rasp/123".into(),
        }]);
        let search = SearchCatalog::default();
        let settings = crate::config::Settings::from_map(&Default::default()).unwrap();
        let now = chrono::NaiveDate::from_ymd_opt(2026, 11, 8)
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
        let mut engine = TelegramEngine::default();
        let start = json!({"update_id":1,"message":{"chat":{"id":42,"type":"private"},"from":{"id":42,"first_name":"Иван"},"text":"/start"}});
        assert!(matches!(
            engine.handle(&mut db, &start, &context).unwrap(),
            HandleOutcome::Handled
        ));
        let input = json!({"update_id":2,"message":{"chat":{"id":42,"type":"private"},"from":{"id":42,"first_name":"Иван"},"text":"ИCП 25"}});
        assert!(matches!(
            engine.handle(&mut db, &input, &context).unwrap(),
            HandleOutcome::Handled
        ));
        assert_eq!(
            crate::database::get_user(&db, "telegram", 42)
                .unwrap()
                .unwrap()
                .subscription_key
                .as_deref(),
            Some("group:123")
        );
        let count: i64 = db
            .query_row(
                "SELECT count(*) FROM account_subscriptions WHERE subscription_key='group:123'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
        assert!(matches!(
            engine.handle(&mut db, &input, &context).unwrap(),
            HandleOutcome::Handled
        ));
        let count: i64 = db
            .query_row(
                "SELECT count(*) FROM delivery_outbox WHERE delivery_id LIKE 'telegram-update:2:%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }
}

#[cfg(test)]
mod week_tests {
    use super::*;
    #[tokio::test]
    async fn invalid_week_request_returns_recoverable_response_and_acknowledges() {
        let parser = crate::parser::ScheduleParser::new(
            "",
            "",
            std::time::Duration::from_secs(1),
            1,
            std::time::Duration::ZERO,
        )
        .unwrap();
        let update = serde_json::json!({"callback_query":{"id":"cb","from":{"id":42},"message":{"chat":{"id":42}},"data":"schedule:week:2026-11-08:3"}});
        let now = chrono::NaiveDate::from_ymd_opt(2026, 11, 8)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap();
        let actions = week_actions(&parser, &update, None, now).await.unwrap();
        assert!(actions[0].payload["text"]
            .as_str()
            .unwrap()
            .contains("Не удалось"));
        assert_eq!(actions[1].method, "answerCallbackQuery");
    }
}

#[cfg(test)]
mod help_integration_tests {
    use super::*;
    #[test]
    fn help_callback_queues_navigation_and_acknowledgement() {
        let mut db = Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();
        let settings = crate::config::Settings::from_map(&Default::default()).unwrap();
        let groups = GroupCatalog::default();
        let search = SearchCatalog::default();
        let context = EngineContext {
            settings: &settings,
            groups: &groups,
            search: &search,
            group_snapshots: &[],
            now: chrono::NaiveDate::from_ymd_opt(2026, 11, 8)
                .unwrap()
                .and_hms_opt(12, 0, 0)
                .unwrap(),
            timestamp: 100.0,
        };
        let update = serde_json::json!({"update_id":95,"callback_query":{"id":"cb","from":{"id":42},"message":{"message_id":7,"chat":{"id":42}},"data":"settings:help"}});
        assert!(matches!(
            TelegramEngine::default()
                .handle(&mut db, &update, &context)
                .unwrap(),
            HandleOutcome::Handled
        ));
        assert!(crate::outbox::get(&db, "telegram-update:95:0")
            .unwrap()
            .unwrap()
            .payload_json
            .contains("help:group_setup"));
        assert!(crate::outbox::get(&db, "telegram-update:95:1")
            .unwrap()
            .is_some());
    }
}

#[cfg(test)]
mod membership_integration_tests {
    use super::*;
    #[test]
    fn bot_added_welcome_is_queued_once() {
        let mut db = Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();
        let settings = crate::config::Settings::from_map(&Default::default()).unwrap();
        let groups = GroupCatalog::default();
        let search = SearchCatalog::default();
        let context = EngineContext {
            settings: &settings,
            groups: &groups,
            search: &search,
            group_snapshots: &[],
            now: chrono::NaiveDate::from_ymd_opt(2026, 11, 8)
                .unwrap()
                .and_hms_opt(12, 0, 0)
                .unwrap(),
            timestamp: 100.0,
        };
        let update = serde_json::json!({"update_id":90,"my_chat_member":{
            "chat":{"id":-100,"type":"supergroup","title":"Группа без расписания"},
            "old_chat_member":{"status":"left"},"new_chat_member":{"status":"member"}
        }});
        let mut engine = TelegramEngine::default();
        assert!(matches!(
            engine.handle(&mut db, &update, &context).unwrap(),
            HandleOutcome::Handled
        ));
        assert!(matches!(
            engine.handle(&mut db, &update, &context).unwrap(),
            HandleOutcome::Handled
        ));
        let count:i64=db.query_row("SELECT count(*) FROM delivery_outbox WHERE delivery_id LIKE 'telegram-update:90:%'",[],|r|r.get(0)).unwrap();
        assert_eq!(count, 1);
        assert!(crate::database::get_user(&db, "telegram", -100)
            .unwrap()
            .is_none());
        let chat = |db: &Connection, id: i64| {
            db.query_row(
                "SELECT title, is_member FROM telegram_chats WHERE chat_id=?",
                [id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
            )
            .unwrap()
        };
        assert_eq!(chat(&db, -100), ("Группа без расписания".into(), true));
        let mut removed = update.clone();
        removed["update_id"] = 91.into();
        removed["my_chat_member"]["new_chat_member"]["status"] = "kicked".into();
        engine.handle(&mut db, &removed, &context).unwrap();
        crate::database::initialize(&mut db).unwrap();
        engine.handle(&mut db, &update, &context).unwrap();
        assert_eq!(chat(&db, -100), ("Группа без расписания".into(), false));
        let migration = serde_json::json!({"update_id":92,"message":{
            "chat":{"id":-200,"type":"supergroup","title":"Новое название"},
            "migrate_from_chat_id":-100
        }});
        engine.handle(&mut db, &migration, &context).unwrap();
        assert!(!chat(&db, -100).1);
        assert_eq!(chat(&db, -200), ("Новое название".into(), true));
    }
}

#[cfg(test)]
mod subgroup_integration_tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn subgroup_choice_and_reply_are_queued_atomically() {
        let mut db = Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();
        db.execute("INSERT INTO users(platform,user_id,subscription_type,subscription_key,subscription_title,group_name,schedule_id,created_at,last_seen_at) VALUES ('telegram',42,'group','group:-123','Университет','Университет',-123,'now','now')",[]).unwrap();
        let snapshot = crate::ScheduleSnapshot {
            group_name: "Университет".into(),
            fetched_at: "2026-11-08".into(),
            days: vec![crate::DaySchedule {
                date_label: "8 ноября".into(),
                date_iso: "2026-11-08".into(),
                week_variant: Some(1),
                current_week_variant: Some(1),
                lessons: vec![crate::Lesson {
                    number: 1,
                    subject: "Физика (2 подгруппа)".into(),
                    teacher: "Иванов".into(),
                    classroom: "101".into(),
                }],
            }],
        };
        crate::database::save_snapshot(
            &mut db,
            &crate::database::SnapshotInput {
                snapshot_type: "current",
                hash: "h",
                snapshot: &snapshot,
                schedule_id: Some(-123),
                group_name: Some("Университет"),
                source_type: Some("group"),
                source_key: Some("group:-123"),
                source_title: Some("Университет"),
                source_url: None,
                archive_origin: None,
                archive_dates: None,
                archive_projected: false,
                timezone: chrono_tz::UTC,
                created_at: "now",
            },
        )
        .unwrap();
        let settings = crate::config::Settings::from_map(&Default::default()).unwrap();
        let groups = GroupCatalog::default();
        let search = SearchCatalog::default();
        let context = EngineContext {
            settings: &settings,
            groups: &groups,
            search: &search,
            group_snapshots: &[],
            now: chrono::NaiveDate::from_ymd_opt(2026, 11, 8)
                .unwrap()
                .and_hms_opt(12, 0, 0)
                .unwrap(),
            timestamp: 100.0,
        };
        let update = json!({"update_id":60,"callback_query":{"id":"cb","from":{"id":42},"message":{"chat":{"id":42}},"data":"subgroup:-123:2"}});
        let mut engine = TelegramEngine::default();
        db.execute_batch("CREATE TRIGGER fail_subgroup BEFORE INSERT ON delivery_outbox BEGIN SELECT RAISE(ABORT,'failure'); END;").unwrap();
        assert!(engine.handle(&mut db, &update, &context).is_err());
        assert_eq!(
            crate::database::get_user(&db, "telegram", 42)
                .unwrap()
                .unwrap()
                .university_subgroup,
            None
        );
        db.execute_batch("DROP TRIGGER fail_subgroup").unwrap();
        assert!(matches!(
            engine.handle(&mut db, &update, &context).unwrap(),
            HandleOutcome::Handled
        ));
        assert_eq!(
            crate::database::get_user(&db, "telegram", 42)
                .unwrap()
                .unwrap()
                .university_subgroup,
            Some(2)
        );
        assert!(crate::outbox::get(&db, "telegram-update:60:0")
            .unwrap()
            .is_some());
    }
}
