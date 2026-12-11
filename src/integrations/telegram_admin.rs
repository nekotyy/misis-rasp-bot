use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

use crate::database::list_all_users;
use crate::notification::{enqueue_broadcast_in_transaction, Broadcast};
use crate::telegram_engine::EngineContext;
use crate::telegram_ui::BotAction;
use crate::UserRecord;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BroadcastDraft {
    pub text: String,
    pub target_platform: String,
    pub target_audience: String,
}

impl Default for BroadcastDraft {
    fn default() -> Self {
        Self {
            text: String::new(),
            target_platform: "all".into(),
            target_audience: "all".into(),
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct AdminFlow {
    pub awaiting_broadcast: HashSet<i64>,
    pub broadcast_drafts: HashMap<i64, BroadcastDraft>,
    pub awaiting_json_import: HashSet<i64>,
    pub json_import_drafts: HashMap<i64, crate::json_import::ImportResult>,
    pub lesson_drafts: HashMap<i64, Value>,
    pub lesson_delete_drafts: HashMap<i64, Value>,
    pub lesson_delete_one_drafts: HashMap<i64, Value>,
    pub awaiting_import_lessons: HashSet<i64>,
    pub import_lessons_drafts: HashMap<i64, Vec<crate::lesson_config::ImportedGroup>>,
    pub awaiting_user_search: HashSet<i64>,
    pub user_search_state: HashMap<i64, (String, String)>,
}

#[cfg(test)]
fn cleanup_utc(timestamp: f64) -> rusqlite::Result<String> {
    if !timestamp.is_finite() {
        return Err(rusqlite::Error::InvalidParameterName(
            "invalid cleanup timestamp".into(),
        ));
    }
    let datetime = chrono::DateTime::from_timestamp(timestamp.floor() as i64, 0)
        .ok_or_else(|| rusqlite::Error::InvalidParameterName("invalid cleanup timestamp".into()))?;
    Ok(datetime.format("%Y-%m-%dT%H:%M:%S").to_string())
}

impl AdminFlow {
    pub fn interested(&self, update: &Value) -> bool {
        let text = update.pointer("/message/text").and_then(Value::as_str);
        let from_id = update
            .pointer("/message/from/id")
            .or_else(|| update.pointer("/callback_query/from/id"))
            .and_then(Value::as_i64);
        let callback_data = update
            .pointer("/callback_query/data")
            .and_then(Value::as_str);

        if let Some(data) = callback_data {
            if data.starts_with("admin:") {
                return true;
            }
        }

        if let Some(text) = text {
            let cmd = text
                .split_whitespace()
                .next()
                .and_then(|c| c.split('@').next())
                .unwrap_or("");
            if matches!(cmd, "/admin" | "/cleandb") {
                return true;
            }
            if let Some(id) = from_id {
                if self.awaiting_broadcast.contains(&id)
                    || self.awaiting_json_import.contains(&id)
                    || self.awaiting_import_lessons.contains(&id)
                    || self.lesson_drafts.contains_key(&id)
                    || self.lesson_delete_drafts.contains_key(&id)
                    || self.lesson_delete_one_drafts.contains_key(&id)
                    || self.awaiting_user_search.contains(&id)
                {
                    return true;
                }
            }
        }

        false
    }

    pub fn has_user(&self, user_id: i64) -> bool {
        self.awaiting_broadcast.contains(&user_id)
            || self.broadcast_drafts.contains_key(&user_id)
            || self.awaiting_json_import.contains(&user_id)
            || self.json_import_drafts.contains_key(&user_id)
            || self.lesson_drafts.contains_key(&user_id)
            || self.lesson_delete_drafts.contains_key(&user_id)
            || self.lesson_delete_one_drafts.contains_key(&user_id)
            || self.awaiting_import_lessons.contains(&user_id)
            || self.import_lessons_drafts.contains_key(&user_id)
            || self.awaiting_user_search.contains(&user_id)
            || self.user_search_state.contains_key(&user_id)
    }

    pub fn reset_user(&mut self, user_id: i64) {
        self.awaiting_broadcast.remove(&user_id);
        self.broadcast_drafts.remove(&user_id);
        self.awaiting_json_import.remove(&user_id);
        self.json_import_drafts.remove(&user_id);
        self.lesson_drafts.remove(&user_id);
        self.lesson_delete_drafts.remove(&user_id);
        self.lesson_delete_one_drafts.remove(&user_id);
        self.awaiting_import_lessons.remove(&user_id);
        self.import_lessons_drafts.remove(&user_id);
        self.awaiting_user_search.remove(&user_id);
        self.user_search_state.remove(&user_id);
    }

    pub fn handle(
        &mut self,
        tx: &rusqlite::Transaction<'_>,
        update: &Value,
        user: &UserRecord,
        context: &EngineContext<'_>,
        now: &str,
    ) -> rusqlite::Result<Option<Vec<BotAction>>> {
        let is_full_admin = context.settings.admin_telegram_ids.contains(&user.user_id);
        let is_admin = is_full_admin
            || context
                .settings
                .limited_admin_telegram_ids
                .contains(&user.user_id)
            || user.is_admin;

        // 1. Проверяем callback query
        if let Some(callback) = update.get("callback_query") {
            let Some(data) = callback.get("data").and_then(Value::as_str) else {
                return Ok(None);
            };
            if !data.starts_with("admin:") {
                return Ok(None);
            }
            let callback_id = callback.get("id").and_then(Value::as_str).unwrap_or("");
            let chat_id = callback
                .pointer("/message/chat/id")
                .and_then(Value::as_i64)
                .unwrap_or(user.user_id);
            let message_id = callback
                .pointer("/message/message_id")
                .and_then(Value::as_i64);

            if !is_admin {
                return Ok(Some(vec![answer_callback(
                    callback_id,
                    Some("Недостаточно прав."),
                    true,
                )]));
            }

            let action = data.trim_start_matches("admin:");
            let actions = self.handle_callback_action(
                tx,
                action,
                callback_id,
                chat_id,
                message_id,
                user,
                is_full_admin,
                context,
                now,
            )?;
            return Ok(Some(actions));
        }

        // 2. Проверяем сообщения
        if let Some(message) = update.get("message") {
            let chat_id = message
                .pointer("/chat/id")
                .and_then(Value::as_i64)
                .unwrap_or(user.user_id);
            let text = message.get("text").and_then(Value::as_str).unwrap_or("");
            let cmd = text
                .split_whitespace()
                .next()
                .and_then(|c| c.split('@').next())
                .unwrap_or("");

            if cmd == "/admin" {
                if !is_admin {
                    return Ok(Some(vec![send_message(
                        chat_id,
                        "Команда доступна только администратору.",
                        None,
                    )]));
                }
                self.reset_user(user.user_id);
                let kb = if is_full_admin {
                    admin_main_keyboard()
                } else {
                    admin_limited_keyboard()
                };
                return Ok(Some(vec![send_message(
                    chat_id,
                    &format_admin_panel(),
                    Some(kb),
                )]));
            }

            if cmd == "/cleandb" {
                if !is_full_admin {
                    return Ok(Some(vec![send_message(
                        chat_id,
                        "Команда доступна только главному администратору.",
                        None,
                    )]));
                }
                crate::admin_tasks::enqueue(
                    tx,
                    "cleandb",
                    "telegram",
                    &chat_id.to_string(),
                    context.timestamp,
                )?;
                return Ok(Some(vec![send_message(
                    chat_id,
                    "<b>Запущена принудительная очистка базы данных...</b>\n\nПосле завершения очистки служебный отчёт будет выслан администраторам.",
                    None,
                )]));
            }

            if is_admin {
                if let Some(draft) = self.lesson_drafts.get(&user.user_id).cloned() {
                    return self.handle_lesson_step(tx, chat_id, user, context, text, draft, now);
                }
                if let Some(draft) = self.lesson_delete_drafts.get(&user.user_id).cloned() {
                    return self
                        .handle_lesson_delete_step(tx, chat_id, user, context, text, draft, now);
                }
                if let Some(draft) = self.lesson_delete_one_drafts.get(&user.user_id).cloned() {
                    return self.handle_lesson_delete_one_step(
                        tx, chat_id, user, context, text, draft, now,
                    );
                }
                if self.awaiting_import_lessons.contains(&user.user_id) && !text.starts_with('/') {
                    return self.handle_import_lessons_text(tx, chat_id, user, context, text, now);
                }
                if self.awaiting_user_search.contains(&user.user_id) && !text.starts_with('/') {
                    self.awaiting_user_search.remove(&user.user_id);
                    let query = text.trim().to_string();
                    let users = list_all_users(tx)?;
                    let matches: Vec<UserRecord> = users
                        .into_iter()
                        .filter(|candidate| user_matches_query(candidate, &query))
                        .collect();
                    if matches.is_empty() {
                        let message = format!(
                            "<b>Поиск пользователя</b>\n\nПо запросу <b>{}</b> ничего не найдено.",
                            crate::format::escape_html(&query)
                        );
                        let kb = json!({
                            "inline_keyboard": [
                                [{"text": "Искать снова", "callback_data": "admin:users_search:kind_group"}],
                                [{"text": "Все пользователи", "callback_data": "admin:users:kind_group:0"}]
                            ]
                        });
                        return Ok(Some(vec![send_message(chat_id, &message, Some(kb))]));
                    }
                    self.user_search_state
                        .insert(user.user_id, (query.clone(), "kind_group".into()));
                    let (message, kb) = format_search_results(&matches, "kind_group", 0, &query);
                    return Ok(Some(vec![send_message(chat_id, &message, Some(kb))]));
                }
            }

            // Если администратор вводит текст рассылки
            if self.awaiting_broadcast.contains(&user.user_id) && !text.starts_with('/') {
                self.awaiting_broadcast.remove(&user.user_id);
                let draft = self.broadcast_drafts.entry(user.user_id).or_default();
                draft.text = text.to_string();
                let kb = broadcast_preview_keyboard(&draft.target_platform, &draft.target_audience);
                let preview = format_broadcast_preview(
                    &draft.text,
                    &draft.target_platform,
                    &draft.target_audience,
                );
                return Ok(Some(vec![send_message(chat_id, &preview, Some(kb))]));
            }

            // Если администратор отправляет JSON расписания (OCR)
            if self.awaiting_json_import.contains(&user.user_id) && !text.starts_with('/') {
                match crate::json_import::parse_schedule_json(text) {
                    Ok(import_result) => {
                        self.awaiting_json_import.remove(&user.user_id);
                        let groups_list = import_result
                            .snapshots
                            .iter()
                            .map(|s| {
                                format!(
                                    "• <b>{}</b> (пар: {})",
                                    crate::format::escape_html(&s.group_name),
                                    s.days.iter().map(|d| d.lessons.len()).sum::<usize>()
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        let preview = format!(
                            "<b>Предпросмотр импорта расписания (OCR JSON)</b>\n───────────────────────────\n\n\
                            Групп в импорте: <b>{}</b>\nВсего пар: <b>{}</b>\n\n\
                            {}\n\n\
                            Выбери действие для применения:",
                            import_result.snapshots.len(),
                            import_result.total_lessons,
                            groups_list,
                        );
                        self.json_import_drafts.insert(user.user_id, import_result);
                        let kb = json!({
                            "inline_keyboard": [
                                [{"text": "Подтвердить и разослать", "callback_data": "admin:ocr_summary_confirm"}],
                                [{"text": "Сохранить без рассылки", "callback_data": "admin:ocr_summary_confirm_silent"}],
                                [{"text": "Отменить", "callback_data": "admin:ocr_summary_cancel"}]
                            ]
                        });
                        return Ok(Some(vec![send_message(chat_id, &preview, Some(kb))]));
                    }
                    Err(err) => {
                        let err_text = format!(
                            "<b>Ошибка при разборе JSON:</b>\n\n<code>{}</code>\n\nПришли исправленный JSON или отмени импорт:",
                            crate::format::escape_html(&err)
                        );
                        let kb = json!({
                            "inline_keyboard": [
                                [{"text": "Отменить", "callback_data": "admin:ocr_summary_cancel"}]
                            ]
                        });
                        return Ok(Some(vec![send_message(chat_id, &err_text, Some(kb))]));
                    }
                }
            }
        }

        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_callback_action(
        &mut self,
        tx: &rusqlite::Transaction<'_>,
        action: &str,
        callback_id: &str,
        chat_id: i64,
        message_id: Option<i64>,
        user: &UserRecord,
        is_full_admin: bool,
        context: &EngineContext<'_>,
        now: &str,
    ) -> rusqlite::Result<Vec<BotAction>> {
        // Проверка прав на действия, требующие полного администратора.
        // Набор совпадает с Python: ограниченному админу доступен перепарсинг.
        if !is_full_admin
            && (matches!(
                action,
                "broadcast"
                    | "broadcast_confirm"
                    | "broadcast_send"
                    | "broadcast_send_all"
                    | "broadcast_send_tg"
                    | "broadcast_send_vk"
                    | "baseline"
                    | "test"
                    | "download_db"
                    | "import_lessons"
                    | "import_lessons_confirm"
                    | "import_lessons_cancel"
                    | "cleandb"
                    | "ocr_import"
                    | "ocr_summary_import"
                    | "gemini_status"
                    | "ocr_json_import"
                    | "ocr_summary_cancel"
                    | "ocr_summary_confirm"
                    | "ocr_summary_confirm_silent"
                    | "ocr_summary_add_more"
                    | "counter_sync"
                    | "counter_sync:today"
                    | "counter_sync:yesterday"
                    | "lesson_add"
                    | "lesson_edit"
                    | "lesson_delete"
                    | "lesson_delete_one"
                    | "lesson_confirm"
                    | "lesson_confirm_force"
                    | "lesson_delete_confirm"
                    | "lesson_delete_one_confirm"
            ) || (action.starts_with("sec:")
                && matches!(&action[4..], "schedule" | "counters" | "people" | "service")))
        {
            return Ok(vec![answer_callback(
                callback_id,
                Some("Доступно только полному администратору."),
                true,
            )]);
        }

        if action == "close" {
            self.reset_user(user.user_id);
            let welcome = crate::telegram_ui::welcome_text(Some(user), None, false);
            let kb = crate::notification::telegram_keyboard();
            return Ok(vec![
                edit_or_send(chat_id, message_id, &welcome, Some(kb)),
                answer_callback(callback_id, None, false),
            ]);
        }

        if action == "menu" || action == "back" {
            self.reset_user(user.user_id);
            let kb = if is_full_admin {
                admin_main_keyboard()
            } else {
                admin_limited_keyboard()
            };
            return Ok(vec![
                edit_or_send(chat_id, message_id, &format_admin_panel(), Some(kb)),
                answer_callback(callback_id, None, false),
            ]);
        }

        if let Some(sec) = action.strip_prefix("sec:") {
            let (text, kb) = match sec {
                "monitor" => (
                    "<b>Мониторинг</b>\nСтатус бота, ошибки, последние изменения, группы и статистика по курсам.",
                    admin_monitor_keyboard(),
                ),
                "schedule" => (
                    "<b>Расписание и OCR</b>\nПерепарсинг с сайта, эталоны и загрузка расписания по фото или JSON.",
                    admin_schedule_keyboard(),
                ),
                "counters" => (
                    "<b>Счётчики пар</b>\nРучной подсчёт и правка счётчиков по группам.",
                    admin_counters_keyboard(),
                ),
                "people" => (
                    "<b>Пользователи и рассылки</b>\nПоиск пользователей и рассылки сообщений.",
                    admin_people_keyboard(),
                ),
                "service" => (
                    "<b>Служебное</b>\nВыгрузка и очистка базы данных.",
                    admin_service_keyboard(),
                ),
                _ => return Ok(vec![answer_callback(callback_id, None, false)]),
            };
            return Ok(vec![
                edit_or_send(chat_id, message_id, text, Some(kb)),
                answer_callback(callback_id, None, false),
            ]);
        }

        if action == "status" {
            let text = crate::admin_status::build(tx, context.settings, context.now)
                .map_err(|error| rusqlite::Error::InvalidParameterName(error.to_string()))?;
            return Ok(vec![
                edit_or_send(chat_id, message_id, &text, Some(admin_status_keyboard())),
                answer_callback(callback_id, None, false),
            ]);
        }

        if action == "miniapp_stats" {
            let stats = crate::database::collect_miniapp_stats(tx, context.now)?;
            let text = crate::telegram_donate::format_miniapp_stats_report(&stats, now);
            return Ok(vec![
                edit_or_send(chat_id, message_id, &text, Some(admin_back_keyboard())),
                answer_callback(callback_id, None, false),
            ]);
        }

        if action == "daily_errors" {
            let date = context.now.date().format("%Y-%m-%d").to_string();
            let (text, kb) = daily_errors_report(tx, &date)?;
            return Ok(vec![
                edit_or_send(chat_id, message_id, &text, Some(kb)),
                answer_callback(callback_id, None, false),
            ]);
        }

        if action == "cleandb" {
            crate::admin_tasks::enqueue(
                tx,
                "cleandb",
                "telegram",
                &chat_id.to_string(),
                context.timestamp,
            )?;
            let text = "<b>Запущена принудительная очистка базы данных...</b>\n\nПосле завершения очистки служебный отчёт будет выслан администраторам.";
            return Ok(vec![
                edit_or_send(chat_id, message_id, text, Some(admin_back_keyboard())),
                answer_callback(
                    callback_id,
                    Some("Запущена принудительная очистка БД..."),
                    false,
                ),
            ]);
        }

        if action == "counter_sync" {
            if !context.settings.lesson_counters_enabled {
                return Ok(vec![answer_callback(
                    callback_id,
                    Some("Счётчики пар выключены в настройках."),
                    true,
                )]);
            }
            let text = "<b>Ручной подсчёт пар</b>\n\nСчитает пары выбранного дня по расписанию для всех групп — так же, как автоподсчёт в 23:20. Уже учтённые группы пропускаются, ничего не задвоится.";
            return Ok(vec![
                edit_or_send(chat_id, message_id, text, Some(counter_sync_keyboard())),
                answer_callback(callback_id, None, false),
            ]);
        }

        if matches!(
            action,
            "refresh" | "baseline" | "counter_sync:today" | "counter_sync:yesterday"
        ) {
            if action.starts_with("counter_sync") && !context.settings.lesson_counters_enabled {
                return Ok(vec![answer_callback(
                    callback_id,
                    Some("Счётчики пар выключены в настройках."),
                    true,
                )]);
            }
            crate::admin_tasks::enqueue(
                tx,
                action,
                "telegram",
                &chat_id.to_string(),
                context.timestamp,
            )?;
            let (title, done) = match action {
                "refresh" => ("Перепарсинг поставлен в очередь", "Перепарсинг запущен"),
                "baseline" => (
                    "Сохранение эталонов поставлено в очередь",
                    "Эталоны в работе",
                ),
                "counter_sync:today" | "counter_sync:yesterday" => {
                    ("Ручной подсчёт поставлен в очередь", "Подсчёт запущен")
                }
                _ => ("Задача поставлена в очередь", "Задача в работе"),
            };
            let text = format!(
                "<b>{title}</b>\n───────────────────────────\nПришлю отчёт после выполнения."
            );
            return Ok(vec![
                edit_or_send(chat_id, message_id, &text, Some(admin_back_keyboard())),
                answer_callback(callback_id, Some(done), false),
            ]);
        }

        // Пользователи и пагинация
        if action == "users" || action.starts_with("users:") {
            let users = list_all_users(tx)?;
            let (sort_mode, page) = users_sort_and_page(action);
            let (text, kb) = format_all_users(&users, sort_mode, page);
            return Ok(vec![
                edit_or_send(chat_id, message_id, &text, Some(kb)),
                answer_callback(callback_id, None, false),
            ]);
        }

        if action.starts_with("users_search:") {
            let sort_mode = action
                .strip_prefix("users_search:")
                .filter(|mode| is_users_sort_mode(mode))
                .unwrap_or("kind_group");
            self.awaiting_user_search.insert(user.user_id);
            self.user_search_state.remove(&user.user_id);
            let text = "<b>Поиск пользователя</b>\n\nПришли запрос одним сообщением.\nПоддерживается поиск по айди, @username, имени, фамилии и названию группы.";
            let kb = json!({
                "inline_keyboard": [
                    [{"text": "Назад к списку", "callback_data": format!("admin:users:{sort_mode}:0")}],
                    [{"text": "« Назад в меню", "callback_data": "admin:back"}]
                ]
            });
            return Ok(vec![
                edit_or_send(chat_id, message_id, text, Some(kb)),
                answer_callback(callback_id, None, false),
            ]);
        }

        if action.starts_with("users_found:") {
            self.awaiting_user_search.remove(&user.user_id);
            let users_action = action.replacen("users_found", "users", 1);
            let (sort_mode, page) = users_sort_and_page(&users_action);
            let sort_mode = sort_mode.to_string();
            let (sort_mode, page) = (sort_mode.as_str(), page);
            let Some((query, _)) = self.user_search_state.get(&user.user_id).cloned() else {
                let text =
                    "<b>Поиск пользователя</b>\n\nПоиск уже неактуален. Запусти его еще раз.";
                let kb = json!({
                    "inline_keyboard": [
                        [{"text": "Поиск", "callback_data": "admin:users_search:kind_group"}],
                        [{"text": "Все пользователи", "callback_data": "admin:users:kind_group:0"}],
                        [{"text": "« Назад в меню", "callback_data": "admin:back"}]
                    ]
                });
                return Ok(vec![
                    edit_or_send(chat_id, message_id, text, Some(kb)),
                    answer_callback(callback_id, None, false),
                ]);
            };
            self.user_search_state
                .insert(user.user_id, (query.clone(), sort_mode.to_string()));
            let users = list_all_users(tx)?;
            let matches: Vec<&UserRecord> = users
                .iter()
                .filter(|candidate| user_matches_query(candidate, &query))
                .collect();
            if matches.is_empty() {
                let text = format!(
                    "<b>Поиск пользователя</b>\n\nПо запросу <b>{}</b> ничего не найдено.",
                    crate::format::escape_html(&query)
                );
                let kb = json!({
                    "inline_keyboard": [
                        [{"text": "Искать снова", "callback_data": "admin:users_search:kind_group"}],
                        [{"text": "Все пользователи", "callback_data": "admin:users:kind_group:0"}]
                    ]
                });
                return Ok(vec![
                    edit_or_send(chat_id, message_id, &text, Some(kb)),
                    answer_callback(callback_id, None, false),
                ]);
            }
            let owned: Vec<UserRecord> = matches.into_iter().cloned().collect();
            let (text, kb) = format_search_results(&owned, sort_mode, page, &query);
            return Ok(vec![
                edit_or_send(chat_id, message_id, &text, Some(kb)),
                answer_callback(callback_id, None, false),
            ]);
        }

        // OCR через Gemini не переносится: фото и управление сессией остаются в
        // Python-версии, JSON-импорт расписания работает без Gemini.
        if matches!(
            action,
            "ocr_import" | "ocr_summary_import" | "gemini_status"
        ) {
            return Ok(vec![answer_callback(
                callback_id,
                Some(
                    "OCR через Gemini ещё не перенесён в Rust-версию. Используйте импорт OCR JSON.",
                ),
                true,
            )]);
        }

        // Импорт OCR JSON
        if action == "ocr_json_import" {
            self.awaiting_json_import.insert(user.user_id);
            self.json_import_drafts.remove(&user.user_id);
            let prompt = concat!(
                "<b>Импорт готового JSON расписания (OCR)</b>\n───────────────────────────\n\n",
                "Пришли готовый JSON-текст расписания сообщением.\n\n",
                "Поддерживаются форматы:\n",
                "• Одиночная группа: <code>{\"group_name\": \"...\", \"days\": [...]}</code>\n",
                "• Сводное расписание: <code>{\"date_iso\": \"...\", \"groups\": [...]}</code>\n",
                "• Массив групп: <code>[{\"group_name\": \"...\", ...}]</code>\n"
            );
            let kb = json!({
                "inline_keyboard": [
                    [{"text": "Отменить", "callback_data": "admin:ocr_summary_cancel"}]
                ]
            });
            return Ok(vec![
                edit_or_send(chat_id, message_id, prompt, Some(kb)),
                answer_callback(callback_id, None, false),
            ]);
        }

        if action == "ocr_summary_cancel" {
            self.json_import_drafts.remove(&user.user_id);
            self.awaiting_json_import.remove(&user.user_id);
            return Ok(vec![
                edit_or_send(
                    chat_id,
                    message_id,
                    "<b>Расписание и OCR</b>\nПерепарсинг с сайта, эталоны и загрузка расписания по фото или JSON.",
                    Some(admin_schedule_keyboard()),
                ),
                answer_callback(callback_id, Some("Импорт отменён"), false),
            ]);
        }

        if action == "ocr_summary_confirm" || action == "ocr_summary_confirm_silent" {
            let notify = action == "ocr_summary_confirm";
            if let Some(draft) = self.json_import_drafts.remove(&user.user_id) {
                let now_ts = context.timestamp;
                match crate::json_import::apply_import_in_transaction(
                    tx,
                    &draft.snapshots,
                    notify,
                    now,
                    now_ts,
                ) {
                    Ok(count) => {
                        let text = format!(
                            "<b>Импорт успешно завершён!</b>\n\n• Обновлено групп: <b>{count}</b>\n• Всего пар: <b>{}</b>\n• Оповещение подписчиков: <b>{}</b>",                            draft.total_lessons,
                            if notify { "Да" } else { "Нет (тихий режим)" },
                        );
                        return Ok(vec![
                            edit_or_send(
                                chat_id,
                                message_id,
                                &text,
                                Some(admin_schedule_keyboard()),
                            ),
                            answer_callback(callback_id, Some("Расписание применено"), false),
                        ]);
                    }
                    Err(err) => {
                        let text = format!(
                            "<b>Ошибка при сохранении расписания:</b>\n\n<code>{}</code>",
                            crate::format::escape_html(&err.to_string())
                        );
                        return Ok(vec![
                            edit_or_send(
                                chat_id,
                                message_id,
                                &text,
                                Some(admin_schedule_keyboard()),
                            ),
                            answer_callback(callback_id, Some("Ошибка сохранения"), false),
                        ]);
                    }
                }
            } else {
                let text = "Данные импорта устарели. Пришлите JSON заново.";
                return Ok(vec![
                    edit_or_send(chat_id, message_id, text, Some(admin_schedule_keyboard())),
                    answer_callback(callback_id, None, false),
                ]);
            }
        }

        if matches!(action, "download_counters" | "download_db") {
            crate::admin_tasks::enqueue(
                tx,
                action,
                "telegram",
                &chat_id.to_string(),
                context.timestamp,
            )?;
            let text = "<b>Выгрузка поставлена в очередь</b>\n───────────────────────────\nПришлю файл отдельным сообщением.";
            return Ok(vec![
                edit_or_send(chat_id, message_id, text, Some(admin_back_keyboard())),
                answer_callback(callback_id, Some("Выгрузка запущена"), false),
            ]);
        }

        if action == "course_stats" {
            let report = crate::course_stats::collect(tx, context.now.date())
                .map_err(|error| rusqlite::Error::InvalidParameterName(error.to_string()))?;
            let text = crate::course_stats::format_report(&report, true);
            return Ok(vec![
                edit_or_send(chat_id, message_id, &text, Some(admin_back_keyboard())),
                answer_callback(callback_id, None, false),
            ]);
        }

        if action == "last_change" {
            let date = context.now.date().format("%Y-%m-%d").to_string();
            let rows = crate::database::daily_change_groups(tx, &date)?;
            let text = format_daily_change_report("Последние изменения за сегодня", &rows);
            return Ok(vec![
                edit_or_send(chat_id, message_id, &text, Some(admin_back_keyboard())),
                answer_callback(callback_id, None, false),
            ]);
        }

        if action == "group_info" {
            let rows = crate::database::group_user_stats(tx)?;
            let text = format_group_user_stats(&rows);
            return Ok(vec![
                edit_or_send(chat_id, message_id, &text, Some(admin_back_keyboard())),
                answer_callback(callback_id, None, false),
            ]);
        }

        if action == "test" {
            let broadcast = crate::notification::Broadcast {
                event_id: &format!("test-broadcast-{}", context.timestamp as u64),
                plain: "Тестовое уведомление: бот активен и рассылка работает.",
                telegram: None,
                vk: None,
                campaign: "notification",
                target_platform: "all",
                audience: "all",
                schedule_id: None,
                subscription_key: None,
                subgroup: None,
            };
            let count = crate::notification::enqueue_broadcast_in_transaction(
                tx,
                &broadcast,
                context.timestamp,
            )?;
            let text = format!(
                "<b>Тестовая рассылка</b>\n\nСообщение поставлено в очередь: <b>{count}</b>."
            );
            return Ok(vec![
                edit_or_send(chat_id, message_id, &text, Some(admin_back_keyboard())),
                answer_callback(callback_id, Some("Тестовая рассылка запущена"), false),
            ]);
        }

        // Рассылка (Broadcast)
        if action == "broadcast" {
            self.awaiting_broadcast.insert(user.user_id);
            self.broadcast_drafts.remove(&user.user_id);
            let prompt = "<b>Массовая рассылка</b>\n───────────────────────────\nОтправьте текст сообщения для рассылки одним сообщением.\nПосле отправки текста откроется окно настройки параметров и предпросмотра.\n\nДля отмены используйте кнопку «Отменить».";
            let kb = json!({
                "inline_keyboard": [
                    [{"text": "Отменить", "callback_data": "admin:broadcast_cancel"}]
                ]
            });
            return Ok(vec![
                edit_or_send(chat_id, message_id, prompt, Some(kb)),
                answer_callback(callback_id, None, false),
            ]);
        }

        if action == "broadcast_cancel" {
            self.reset_user(user.user_id);
            return Ok(vec![
                edit_or_send(
                    chat_id,
                    message_id,
                    &format_admin_panel(),
                    Some(admin_main_keyboard()),
                ),
                answer_callback(callback_id, Some("Рассылка отменена"), false),
            ]);
        }

        if let Some(plat) = action.strip_prefix("broadcast_plat:") {
            let draft = self.broadcast_drafts.entry(user.user_id).or_default();
            draft.target_platform = plat.into();
            let preview = format_broadcast_preview(
                &draft.text,
                &draft.target_platform,
                &draft.target_audience,
            );
            let kb = broadcast_preview_keyboard(&draft.target_platform, &draft.target_audience);
            return Ok(vec![
                edit_or_send(chat_id, message_id, &preview, Some(kb)),
                answer_callback(callback_id, None, false),
            ]);
        }

        if let Some(aud) = action.strip_prefix("broadcast_aud:") {
            let draft = self.broadcast_drafts.entry(user.user_id).or_default();
            draft.target_audience = aud.into();
            let preview = format_broadcast_preview(
                &draft.text,
                &draft.target_platform,
                &draft.target_audience,
            );
            let kb = broadcast_preview_keyboard(&draft.target_platform, &draft.target_audience);
            return Ok(vec![
                edit_or_send(chat_id, message_id, &preview, Some(kb)),
                answer_callback(callback_id, None, false),
            ]);
        }

        if matches!(
            action,
            "broadcast_confirm"
                | "broadcast_send"
                | "broadcast_send_all"
                | "broadcast_send_tg"
                | "broadcast_send_vk"
        ) {
            let Some(draft) = self.broadcast_drafts.remove(&user.user_id) else {
                return Ok(vec![answer_callback(
                    callback_id,
                    Some("Сначала пришли текст рассылки."),
                    true,
                )]);
            };
            if draft.text.trim().is_empty() {
                return Ok(vec![answer_callback(
                    callback_id,
                    Some("Сначала пришли текст рассылки."),
                    true,
                )]);
            }

            let event_id = format!("broadcast-{}", context.timestamp as u64);
            let telegram_text = crate::format::escape_html(&draft.text);
            let broadcast = Broadcast {
                event_id: &event_id,
                plain: &draft.text,
                telegram: Some(&telegram_text),
                vk: Some(&draft.text),
                campaign: "admin_broadcast",
                target_platform: &draft.target_platform,
                audience: &draft.target_audience,
                schedule_id: None,
                subscription_key: None,
                subgroup: None,
            };

            let count = enqueue_broadcast_in_transaction(tx, &broadcast, context.timestamp)?;
            self.awaiting_broadcast.remove(&user.user_id);
            crate::broadcast_progress::start(
                tx,
                &event_id,
                "telegram",
                &chat_id.to_string(),
                message_id,
                &draft.target_platform,
                &draft.target_audience,
                &draft.text,
                count,
                chrono::Local::now(),
            )?;
            let job = crate::broadcast_progress::ProgressJob {
                event_id: event_id.clone(),
                platform: "telegram".into(),
                chat_id: chat_id.to_string(),
                message_id,
                target_platform: draft.target_platform.clone(),
                audience: draft.target_audience.clone(),
                text: draft.text.clone(),
                total: count as i64,
                started_at: chrono::Local::now().format("%d.%m.%Y %H:%M:%S").to_string(),
                finished_at: None,
                last_processed: 0,
            };
            let report = crate::broadcast_progress::format_progress(&job, 0, true);
            return Ok(vec![
                edit_or_send(
                    chat_id,
                    message_id,
                    &report,
                    Some(json!({"inline_keyboard": []})),
                ),
                answer_callback(callback_id, Some("Рассылка запущена"), false),
            ]);
        }

        if matches!(action, "lesson_add" | "lesson_edit") {
            let mode = if action == "lesson_edit" {
                "edit"
            } else {
                "add"
            };
            let draft = json!({"step": "group", "mode": mode});
            self.lesson_drafts.insert(user.user_id, draft.clone());
            let text = lesson_prompt("group", Some(&draft), None);
            return Ok(vec![
                edit_or_send(chat_id, message_id, &text, None),
                answer_callback(callback_id, None, false),
            ]);
        }

        if action == "lesson_skip_passed" {
            let Some(mut draft) = self.lesson_drafts.get(&user.user_id).cloned() else {
                return Ok(vec![answer_callback(
                    callback_id,
                    Some("Пропустить можно только на шаге прошедших пар."),
                    true,
                )]);
            };
            if draft.get("step").and_then(Value::as_str) != Some("passed") {
                return Ok(vec![answer_callback(
                    callback_id,
                    Some("Пропустить можно только на шаге прошедших пар."),
                    true,
                )]);
            }
            draft["passed"] = json!(0);
            draft["step"] = json!("total");
            self.lesson_drafts.insert(user.user_id, draft.clone());
            return Ok(vec![
                edit_or_send(
                    chat_id,
                    message_id,
                    &lesson_prompt("total", Some(&draft), None),
                    None,
                ),
                answer_callback(callback_id, Some("Пропущено"), false),
            ]);
        }

        if action == "lesson_cancel" {
            self.lesson_drafts.remove(&user.user_id);
            return Ok(vec![
                edit_or_send(
                    chat_id,
                    message_id,
                    &format_admin_panel(),
                    Some(admin_main_keyboard()),
                ),
                answer_callback(callback_id, Some("Отменено"), false),
            ]);
        }

        if action == "lesson_delete" {
            let draft = json!({"step": "group"});
            self.lesson_delete_drafts
                .insert(user.user_id, draft.clone());
            return Ok(vec![
                edit_or_send(
                    chat_id,
                    message_id,
                    &lesson_delete_prompt("group", Some(&draft), None),
                    None,
                ),
                answer_callback(callback_id, None, false),
            ]);
        }

        if action == "lesson_delete_one" {
            let draft = json!({"step": "group"});
            self.lesson_delete_one_drafts
                .insert(user.user_id, draft.clone());
            return Ok(vec![
                edit_or_send(
                    chat_id,
                    message_id,
                    &lesson_delete_one_prompt("group", Some(&draft), None),
                    None,
                ),
                answer_callback(callback_id, None, false),
            ]);
        }

        if matches!(action, "lesson_delete_cancel" | "lesson_delete_one_cancel") {
            self.lesson_delete_drafts.remove(&user.user_id);
            self.lesson_delete_one_drafts.remove(&user.user_id);
            return Ok(vec![
                edit_or_send(
                    chat_id,
                    message_id,
                    &format_admin_panel(),
                    Some(admin_main_keyboard()),
                ),
                answer_callback(callback_id, Some("Отменено"), false),
            ]);
        }

        if matches!(action, "lesson_confirm" | "lesson_confirm_force") {
            let Some(draft) = self.lesson_drafts.get(&user.user_id).cloned() else {
                return Ok(vec![answer_callback(
                    callback_id,
                    Some("Черновик не найден."),
                    true,
                )]);
            };
            let force = action == "lesson_confirm_force";
            match self.apply_lesson_draft(tx, user.user_id, &draft, context, now, force) {
                Ok(message) => {
                    return Ok(vec![
                        edit_or_send(chat_id, message_id, &message, Some(admin_main_keyboard())),
                        answer_callback(callback_id, Some("Сохранено"), false),
                    ])
                }
                Err(errors) => {
                    let text = format!(
                        "<b>Ошибка валидации</b>\n\n{}",
                        crate::format::escape_html(&errors)
                    );
                    return Ok(vec![
                        edit_or_send(chat_id, message_id, &text, Some(lesson_force_keyboard())),
                        answer_callback(callback_id, Some("Есть ошибки"), false),
                    ]);
                }
            }
        }

        if action == "lesson_delete_confirm" {
            let Some(draft) = self.lesson_delete_drafts.get(&user.user_id).cloned() else {
                return Ok(vec![answer_callback(
                    callback_id,
                    Some("Черновик не найден."),
                    true,
                )]);
            };
            let path = &context.settings.lesson_counters_path;
            let mut payload = match crate::lesson_counters::read_config(path) {
                Ok(payload) => payload,
                Err(error) => {
                    return Ok(vec![answer_callback(
                        callback_id,
                        Some(&format!("Не удалось прочитать конфиг: {error}")),
                        true,
                    )])
                }
            };
            let schedule_id = draft
                .get("schedule_id")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if crate::lesson_config::delete_group(&mut payload, schedule_id) == 0 {
                return Ok(vec![answer_callback(
                    callback_id,
                    Some("Группа не найдена в конфиге."),
                    true,
                )]);
            }
            if let Err(error) = crate::lesson_counters::save_config(path, &payload) {
                return Ok(vec![answer_callback(callback_id, Some(&error), true)]);
            }
            let _ = crate::lesson_counters::sync_config(path, tx, context.groups, now);
            self.lesson_delete_drafts.remove(&user.user_id);
            return Ok(vec![
                edit_or_send(
                    chat_id,
                    message_id,
                    "<b>Пары удалены.</b>",
                    Some(admin_main_keyboard()),
                ),
                answer_callback(callback_id, Some("Удалено"), false),
            ]);
        }

        if action == "lesson_delete_one_confirm" {
            let Some(draft) = self.lesson_delete_one_drafts.get(&user.user_id).cloned() else {
                return Ok(vec![answer_callback(
                    callback_id,
                    Some("Черновик не найден."),
                    true,
                )]);
            };
            let path = &context.settings.lesson_counters_path;
            let mut payload = match crate::lesson_counters::read_config(path) {
                Ok(payload) => payload,
                Err(error) => {
                    return Ok(vec![answer_callback(
                        callback_id,
                        Some(&format!("Не удалось прочитать конфиг: {error}")),
                        true,
                    )])
                }
            };
            let schedule_id = draft
                .get("schedule_id")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let subject = draft.get("subject").and_then(Value::as_str).unwrap_or("");
            let teacher = draft.get("teacher").and_then(Value::as_str).unwrap_or("");
            if crate::lesson_config::delete_subject(&mut payload, schedule_id, subject, teacher)
                == 0
            {
                return Ok(vec![answer_callback(
                    callback_id,
                    Some("Пара не найдена в конфиге."),
                    true,
                )]);
            }
            if let Err(error) = crate::lesson_counters::save_config(path, &payload) {
                return Ok(vec![answer_callback(callback_id, Some(&error), true)]);
            }
            let _ = crate::lesson_counters::sync_config(path, tx, context.groups, now);
            self.lesson_delete_one_drafts.remove(&user.user_id);
            return Ok(vec![
                edit_or_send(
                    chat_id,
                    message_id,
                    "<b>Пара удалена.</b>",
                    Some(admin_main_keyboard()),
                ),
                answer_callback(callback_id, Some("Удалено"), false),
            ]);
        }

        if action == "import_lessons" {
            self.awaiting_import_lessons.insert(user.user_id);
            self.import_lessons_drafts.remove(&user.user_id);
            let prompt = "<b>Импорт пар из JSON</b>\n\nОтправь <b>JSON-файл</b> документа или пришли JSON-текст сообщением.\n\nПример формата JSON:\n<code>{\n  \"groups\": [\n    {\n      \"group_name\": \"ИСП-25-1\",\n      \"subjects\": [\n        {\"subject\": \"Литература\", \"teacher\": \"Волошина Н. В.\", \"passed\": 10, \"total\": 62}\n      ]\n    }\n  ]\n}</code>";
            return Ok(vec![
                edit_or_send(chat_id, message_id, prompt, Some(import_input_keyboard())),
                answer_callback(callback_id, None, false),
            ]);
        }

        if action == "import_lessons_cancel" {
            self.awaiting_import_lessons.remove(&user.user_id);
            self.import_lessons_drafts.remove(&user.user_id);
            return Ok(vec![
                edit_or_send(
                    chat_id,
                    message_id,
                    &format_admin_panel(),
                    Some(admin_main_keyboard()),
                ),
                answer_callback(callback_id, Some("Импорт отменен"), false),
            ]);
        }

        if action == "import_lessons_confirm" {
            let Some(groups) = self.import_lessons_drafts.get(&user.user_id).cloned() else {
                return Ok(vec![answer_callback(
                    callback_id,
                    Some("Данные для импорта устарели. Начни заново."),
                    true,
                )]);
            };
            let path = &context.settings.lesson_counters_path;
            let mut payload = match crate::lesson_counters::read_config(path) {
                Ok(payload) => payload,
                Err(error) => {
                    return Ok(vec![answer_callback(
                        callback_id,
                        Some(&format!("Не удалось прочитать конфиг: {error}")),
                        true,
                    )])
                }
            };
            let (group_count, subject_count) =
                crate::lesson_config::apply_import(&mut payload, &groups, context.groups);
            if let Err(error) = crate::lesson_counters::save_config(path, &payload) {
                return Ok(vec![answer_callback(callback_id, Some(&error), true)]);
            }
            let _ = crate::lesson_counters::sync_config(path, tx, context.groups, now);
            self.awaiting_import_lessons.remove(&user.user_id);
            self.import_lessons_drafts.remove(&user.user_id);
            let text = format!(
                "<b>Импорт пар успешно завершен!</b>\n\nИмпортировано/обновлено: <b>{group_count}</b> групп, <b>{subject_count}</b> пар."
            );
            return Ok(vec![
                edit_or_send(chat_id, message_id, &text, Some(admin_main_keyboard())),
                answer_callback(callback_id, Some("Импорт завершен"), false),
            ]);
        }

        Ok(vec![answer_callback(callback_id, None, false)])
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_lesson_step(
        &mut self,
        tx: &rusqlite::Transaction<'_>,
        chat_id: i64,
        user: &UserRecord,
        context: &EngineContext<'_>,
        text: &str,
        draft: Value,
        now: &str,
    ) -> rusqlite::Result<Option<Vec<BotAction>>> {
        let step = draft
            .get("step")
            .and_then(Value::as_str)
            .unwrap_or("group")
            .to_string();
        let text = text.trim();
        let mut draft = draft;
        match step.as_str() {
            "group" => {
                let Some((schedule_id, group_name)) = resolve_lesson_group(context, text) else {
                    let prompt = lesson_prompt("group", Some(&draft), Some("Группа не найдена."));
                    return Ok(Some(vec![send_message(chat_id, &prompt, None)]));
                };
                draft["schedule_id"] = json!(schedule_id);
                draft["group_name"] = json!(group_name);
                draft["step"] = json!("subject");
                self.lesson_drafts.insert(user.user_id, draft.clone());
                Ok(Some(vec![send_message(
                    chat_id,
                    &lesson_prompt("subject", Some(&draft), None),
                    None,
                )]))
            }
            "subject" => {
                if text.is_empty() {
                    let prompt = lesson_prompt(
                        "subject",
                        Some(&draft),
                        Some("Дисциплина не может быть пустой."),
                    );
                    return Ok(Some(vec![send_message(chat_id, &prompt, None)]));
                }
                draft["subject"] = json!(text);
                draft["step"] = json!("teacher");
                self.lesson_drafts.insert(user.user_id, draft.clone());
                Ok(Some(vec![send_message(
                    chat_id,
                    &lesson_prompt("teacher", Some(&draft), None),
                    None,
                )]))
            }
            "teacher" => {
                if text.is_empty() {
                    let prompt = lesson_prompt(
                        "teacher",
                        Some(&draft),
                        Some("Преподаватель не может быть пустым."),
                    );
                    return Ok(Some(vec![send_message(chat_id, &prompt, None)]));
                }
                draft["teacher"] = json!(text);
                draft["step"] = json!("passed");
                self.lesson_drafts.insert(user.user_id, draft.clone());
                Ok(Some(vec![send_message(
                    chat_id,
                    &lesson_prompt("passed", Some(&draft), None),
                    Some(lesson_input_keyboard()),
                )]))
            }
            "passed" => {
                let Ok(value) = text.parse::<i64>() else {
                    let prompt = lesson_prompt("passed", Some(&draft), Some("Нужно число."));
                    return Ok(Some(vec![send_message(
                        chat_id,
                        &prompt,
                        Some(lesson_input_keyboard()),
                    )]));
                };
                draft["passed"] = json!(value.max(0));
                draft["step"] = json!("total");
                self.lesson_drafts.insert(user.user_id, draft.clone());
                Ok(Some(vec![send_message(
                    chat_id,
                    &lesson_prompt("total", Some(&draft), None),
                    None,
                )]))
            }
            "total" => {
                let Ok(value) = text.parse::<i64>() else {
                    let prompt = lesson_prompt("total", Some(&draft), Some("Нужно число."));
                    return Ok(Some(vec![send_message(chat_id, &prompt, None)]));
                };
                draft["total"] = json!(value.max(0));
                draft["step"] = json!("confirm");
                self.lesson_drafts.insert(user.user_id, draft.clone());
                Ok(Some(vec![send_message(
                    chat_id,
                    &lesson_preview(&draft),
                    Some(lesson_confirm_keyboard()),
                )]))
            }
            _ => {
                let _ = tx;
                let _ = now;
                Ok(None)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_lesson_delete_step(
        &mut self,
        tx: &rusqlite::Transaction<'_>,
        chat_id: i64,
        user: &UserRecord,
        context: &EngineContext<'_>,
        text: &str,
        draft: Value,
        _now: &str,
    ) -> rusqlite::Result<Option<Vec<BotAction>>> {
        let _ = tx;
        let Some((schedule_id, group_name)) = resolve_lesson_group(context, text.trim()) else {
            let prompt = lesson_delete_prompt("group", Some(&draft), Some("Группа не найдена."));
            return Ok(Some(vec![send_message(chat_id, &prompt, None)]));
        };
        let mut draft = draft;
        draft["schedule_id"] = json!(schedule_id);
        draft["group_name"] = json!(group_name);
        draft["step"] = json!("confirm");
        self.lesson_delete_drafts
            .insert(user.user_id, draft.clone());
        Ok(Some(vec![send_message(
            chat_id,
            &lesson_delete_prompt("confirm", Some(&draft), None),
            Some(lesson_delete_confirm_keyboard()),
        )]))
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_lesson_delete_one_step(
        &mut self,
        tx: &rusqlite::Transaction<'_>,
        chat_id: i64,
        user: &UserRecord,
        context: &EngineContext<'_>,
        text: &str,
        draft: Value,
        _now: &str,
    ) -> rusqlite::Result<Option<Vec<BotAction>>> {
        let _ = tx;
        let text = text.trim();
        let mut draft = draft;
        let step = draft.get("step").and_then(Value::as_str).unwrap_or("group");
        match step {
            "group" => {
                let Some((schedule_id, group_name)) = resolve_lesson_group(context, text) else {
                    let prompt =
                        lesson_delete_one_prompt("group", Some(&draft), Some("Группа не найдена."));
                    return Ok(Some(vec![send_message(chat_id, &prompt, None)]));
                };
                draft["schedule_id"] = json!(schedule_id);
                draft["group_name"] = json!(group_name);
                draft["step"] = json!("subject");
                self.lesson_delete_one_drafts
                    .insert(user.user_id, draft.clone());
                Ok(Some(vec![send_message(
                    chat_id,
                    &lesson_delete_one_prompt("subject", Some(&draft), None),
                    None,
                )]))
            }
            "subject" => {
                if text.is_empty() {
                    let prompt = lesson_delete_one_prompt(
                        "subject",
                        Some(&draft),
                        Some("Дисциплина не может быть пустой."),
                    );
                    return Ok(Some(vec![send_message(chat_id, &prompt, None)]));
                }
                draft["subject"] = json!(text);
                draft["step"] = json!("teacher");
                self.lesson_delete_one_drafts
                    .insert(user.user_id, draft.clone());
                Ok(Some(vec![send_message(
                    chat_id,
                    &lesson_delete_one_prompt("teacher", Some(&draft), None),
                    None,
                )]))
            }
            "teacher" => {
                if text.is_empty() {
                    let prompt = lesson_delete_one_prompt(
                        "teacher",
                        Some(&draft),
                        Some("Преподаватель не может быть пустым."),
                    );
                    return Ok(Some(vec![send_message(chat_id, &prompt, None)]));
                }
                draft["teacher"] = json!(text);
                draft["step"] = json!("confirm");
                self.lesson_delete_one_drafts
                    .insert(user.user_id, draft.clone());
                Ok(Some(vec![send_message(
                    chat_id,
                    &lesson_delete_one_prompt("confirm", Some(&draft), None),
                    Some(lesson_delete_one_confirm_keyboard()),
                )]))
            }
            _ => Ok(None),
        }
    }

    fn handle_import_lessons_text(
        &mut self,
        tx: &rusqlite::Transaction<'_>,
        chat_id: i64,
        user: &UserRecord,
        context: &EngineContext<'_>,
        text: &str,
        _now: &str,
    ) -> rusqlite::Result<Option<Vec<BotAction>>> {
        let _ = tx;
        let parsed = match crate::lesson_config::parse_import(text) {
            Ok(parsed) => parsed,
            Err(error) => {
                let message = format!(
                    "<b>Ошибка обработки JSON:</b>\n{}\n\nПроверь формат и отправь повторно.",
                    crate::format::escape_html(&error)
                );
                return Ok(Some(vec![send_message(
                    chat_id,
                    &message,
                    Some(import_input_keyboard()),
                )]));
            }
        };
        self.import_lessons_drafts
            .insert(user.user_id, parsed.clone());
        self.awaiting_import_lessons.remove(&user.user_id);
        let (preview, _, _) =
            crate::lesson_config::format_import_preview(&parsed, context.groups, true);
        Ok(Some(vec![send_message(
            chat_id,
            &preview,
            Some(import_preview_keyboard()),
        )]))
    }

    fn apply_lesson_draft(
        &mut self,
        tx: &rusqlite::Transaction<'_>,
        user_id: i64,
        draft: &Value,
        context: &EngineContext<'_>,
        now: &str,
        force: bool,
    ) -> Result<String, String> {
        let path = &context.settings.lesson_counters_path;
        let mut payload = crate::lesson_counters::read_config(path).map_err(|e| e.to_string())?;
        let schedule_id = draft
            .get("schedule_id")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let group_name = draft
            .get("group_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let input = crate::lesson_config::SubjectInput {
            schedule_id,
            group_name,
            subject: draft
                .get("subject")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string(),
            teacher: draft
                .get("teacher")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string(),
            passed: draft
                .get("passed")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .max(0),
            total: draft
                .get("total")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .max(0),
        };
        let replaced = crate::lesson_config::upsert_subject(&mut payload, &input);
        if !force {
            let problems = crate::lesson_config::validate(&payload);
            let errors: Vec<&str> = problems
                .iter()
                .filter(|problem| problem.error)
                .map(|problem| problem.message.as_str())
                .collect();
            if !errors.is_empty() {
                return Err(errors.join("\n"));
            }
        }
        crate::lesson_counters::save_config(path, &payload)?;
        crate::lesson_counters::sync_config(path, tx, context.groups, now)?;
        self.lesson_drafts.remove(&user_id);
        let edit_mode = draft.get("mode").and_then(Value::as_str) == Some("edit");
        Ok(if replaced || edit_mode {
            if force {
                "<b>Пара изменена (без строгой валидации).</b>".into()
            } else {
                "<b>Пара изменена.</b>".into()
            }
        } else if force {
            "<b>Пара добавлена (без строгой валидации).</b>".into()
        } else {
            "<b>Пара добавлена.</b>".into()
        })
    }
}

fn resolve_lesson_group(context: &EngineContext<'_>, text: &str) -> Option<(i64, String)> {
    if let Ok(schedule_id) = text.parse::<i64>() {
        let name = context
            .groups
            .by_id(schedule_id)
            .map(|group| group.group_name.clone())
            .unwrap_or_else(|| schedule_id.to_string());
        return Some((schedule_id, name));
    }
    let group = context.groups.find(text)?;
    Some((group.schedule_id?, group.group_name.clone()))
}

pub(crate) fn lesson_prompt(step: &str, draft: Option<&Value>, error: Option<&str>) -> String {
    let header = match draft
        .and_then(|draft| draft.get("mode"))
        .and_then(Value::as_str)
    {
        Some("edit") => "Редактирование пары",
        _ => "Добавление пары",
    };
    let prompt = match step {
        "group" => "Шаг 1/5. Укажите группу или schedule_id.",
        "subject" => "Шаг 2/5. Укажите название дисциплины.",
        "teacher" => "Шаг 3/5. Укажите ФИО преподавателя.",
        "passed" => "Шаг 4/5. Сколько пар уже прошло (число)?",
        "total" => "Шаг 5/5. Сколько пар запланировано всего (число)?",
        _ => "Продолжайте ввод.",
    };
    let mut lines = vec![
        header.to_string(),
        "───────────────────────────".into(),
        prompt.into(),
    ];
    if let Some(group_name) = draft
        .and_then(|draft| draft.get("group_name"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    {
        lines.push(String::new());
        lines.push(format!(
            "• Группа: {}.",
            crate::format::escape_html(group_name)
        ));
    }
    if let Some(error) = error {
        lines.push(String::new());
        lines.push(format!("Ошибка: {}.", crate::format::escape_html(error)));
    }
    lines.push("───────────────────────────".into());
    lines.push("Для отмены используйте /cancel.".into());
    lines.join("\n")
}

pub(crate) fn lesson_preview(draft: &Value) -> String {
    let value = |key: &str| {
        draft
            .get(key)
            .map(|value| match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default()
    };
    [
        "<b>Проверка данных пары</b>".to_string(),
        "───────────────────────────".to_string(),
        format!(
            "• Группа: <b>{}</b>.",
            crate::format::escape_html(&value("group_name"))
        ),
        format!(
            "• Schedule ID: <b>{}</b>.",
            crate::format::escape_html(&value("schedule_id"))
        ),
        format!(
            "• Дисциплина: <b>{}</b>.",
            crate::format::escape_html(&value("subject"))
        ),
        format!(
            "• Преподаватель: <b>{}</b>.",
            crate::format::escape_html(&value("teacher"))
        ),
        format!(
            "• Пройдено пар: <b>{}</b>.",
            crate::format::escape_html(&value("passed"))
        ),
        format!(
            "• Всего пар: <b>{}</b>.",
            crate::format::escape_html(&value("total"))
        ),
        "───────────────────────────".to_string(),
        "Подтвердить сохранение пары?".to_string(),
    ]
    .join("\n")
}

fn lesson_input_keyboard() -> Value {
    json!({"inline_keyboard":[
        [{"text":"Пропустить","callback_data":"admin:lesson_skip_passed"}],
        [{"text":"Отменить","callback_data":"admin:lesson_cancel"}]
    ]})
}

fn lesson_confirm_keyboard() -> Value {
    json!({"inline_keyboard":[
        [{"text":"Подтвердить","callback_data":"admin:lesson_confirm"}],
        [{"text":"Отменить","callback_data":"admin:lesson_cancel"}]
    ]})
}

fn lesson_force_keyboard() -> Value {
    json!({"inline_keyboard":[
        [{"text":"Сохранить несмотря на ошибки","callback_data":"admin:lesson_confirm_force"}],
        [{"text":"Отменить","callback_data":"admin:lesson_cancel"}]
    ]})
}

pub(crate) fn lesson_delete_prompt(
    step: &str,
    draft: Option<&Value>,
    error: Option<&str>,
) -> String {
    let prompt = match step {
        "group" => "Шаг 1/2. Укажите группу или schedule_id.",
        "confirm" => "Шаг 2/2. Подтвердите удаление всех пар у выбранной группы.",
        _ => "Продолжайте ввод.",
    };
    let mut lines = vec![
        "<b>Удаление всех пар группы</b>".to_string(),
        "───────────────────────────".into(),
        prompt.into(),
    ];
    if let Some(group_name) = draft
        .and_then(|draft| draft.get("group_name"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    {
        lines.push(String::new());
        lines.push(format!(
            "• Группа: <b>{}</b>.",
            crate::format::escape_html(group_name)
        ));
    }
    if let Some(error) = error {
        lines.push(String::new());
        lines.push(format!(
            "<b>Ошибка:</b> {}.",
            crate::format::escape_html(error)
        ));
    }
    lines.push("───────────────────────────".into());
    lines.push("Для отмены используйте /cancel.".into());
    lines.join("\n")
}

fn lesson_delete_confirm_keyboard() -> Value {
    json!({"inline_keyboard":[
        [{"text":"Подтвердить","callback_data":"admin:lesson_delete_confirm"}],
        [{"text":"Отменить","callback_data":"admin:lesson_delete_cancel"}]
    ]})
}

pub(crate) fn lesson_delete_one_prompt(
    step: &str,
    draft: Option<&Value>,
    error: Option<&str>,
) -> String {
    let prompt = match step {
        "group" => "Шаг 1/4. Укажите группу или schedule_id.",
        "subject" => "Шаг 2/4. Укажите дисциплину.",
        "teacher" => "Шаг 3/4. Укажите преподавателя.",
        "confirm" => "Шаг 4/4. Подтвердите удаление пары.",
        _ => "Продолжайте ввод.",
    };
    let mut lines = vec![
        "<b>Удаление пары</b>".to_string(),
        "───────────────────────────".into(),
        prompt.into(),
    ];
    for (key, label) in [
        ("group_name", "Группа"),
        ("subject", "Дисциплина"),
        ("teacher", "Преподаватель"),
    ] {
        if let Some(value) = draft
            .and_then(|draft| draft.get(key))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            lines.push(format!(
                "• {label}: <b>{}</b>.",
                crate::format::escape_html(value)
            ));
        }
    }
    if let Some(error) = error {
        lines.push(String::new());
        lines.push(format!(
            "<b>Ошибка:</b> {}.",
            crate::format::escape_html(error)
        ));
    }
    lines.push("───────────────────────────".into());
    lines.push("Для отмены используйте /cancel.".into());
    lines.join("\n")
}

fn lesson_delete_one_confirm_keyboard() -> Value {
    json!({"inline_keyboard":[
        [{"text":"Подтвердить","callback_data":"admin:lesson_delete_one_confirm"}],
        [{"text":"Отменить","callback_data":"admin:lesson_delete_one_cancel"}]
    ]})
}

fn import_input_keyboard() -> Value {
    json!({"inline_keyboard":[[{"text":"Отменить","callback_data":"admin:import_lessons_cancel"}]]})
}

fn import_preview_keyboard() -> Value {
    json!({"inline_keyboard":[
        [{"text":"Подтвердить импорт","callback_data":"admin:import_lessons_confirm"}],
        [{"text":"Отменить","callback_data":"admin:import_lessons_cancel"}]
    ]})
}

pub(crate) fn format_daily_change_report(title: &str, rows: &[(String, String)]) -> String {
    let mut lines = vec![
        format!("<b>{title}</b>"),
        "───────────────────────────".into(),
    ];
    if rows.is_empty() {
        lines.push("Сегодня изменений расписания пока не было.".into());
        return lines.join("\n");
    }
    lines.push(format!("Всего изменений: <b>{}</b>.", rows.len()));
    lines.push("───────────────────────────".into());
    for (index, (name, time)) in rows.iter().enumerate() {
        lines.push(format!(
            "{}. <b>{}</b> — <b>{}</b>.",
            index + 1,
            crate::format::escape_html(name),
            crate::format::escape_html(time)
        ));
    }
    lines.join("\n")
}

pub(crate) fn format_group_user_stats(rows: &[crate::database::GroupUserStat]) -> String {
    let mut lines = vec![
        "<b>Информация по учебным группам</b>".to_string(),
        "───────────────────────────".into(),
    ];
    if rows.is_empty() {
        lines.push("Пока нет пользователей с выбранной учебной группой.".into());
        return lines.join("\n");
    }
    let total_users: i64 = rows.iter().map(|row| row.users_count).sum();
    let total_personal: i64 = rows.iter().map(|row| row.personal_count).sum();
    let total_chats: i64 = rows.iter().map(|row| row.chat_count).sum();
    lines.push(format!(
        "• Всего групп с подписчиками: <b>{}</b>.",
        rows.len()
    ));
    lines.push(format!(
        "• Всего подписчиков на группы: <b>{total_users}</b> (Личных: {total_personal}, Бесед/чатов: {total_chats})."
    ));
    lines.push("───────────────────────────".into());
    lines.push("<b>Список групп:</b>".into());
    for (index, row) in rows.iter().enumerate() {
        let chat_info = if row.chat_count > 0 {
            format!(
                ", Бесед: {} [TG: {}, VK: {}]",
                row.chat_count, row.tg_chat_count, row.vk_chat_count
            )
        } else {
            String::new()
        };
        lines.push(format!(
            "{}. <b>{}</b> — <b>{}</b> подп. (Личных: {}{chat_info}).",
            index + 1,
            crate::format::escape_html(&row.group_name),
            row.users_count,
            row.personal_count
        ));
    }
    lines.join("\n")
}

pub fn format_admin_panel() -> String {
    [
        "<b>Панель администратора</b>",
        "───────────────────────────",
        "Выбери раздел.",
    ]
    .join("\n")
}

fn component_title(component: &str) -> &str {
    match component {
        "schedule_site" => "Сайт расписания МИСИС",
        "schedule_sync" => "Синхронизация расписания",
        "rabbitmq" => "RabbitMQ Брокер",
        "web_dashboard" => "Веб-дашборд (Борда)",
        "telegram" => "Telegram Bot API",
        "vk" => "VK Bot API",
        "database" => "База данных SQLite",
        "scheduler" => "Фоновый планировщик",
        "delivery" => "Служба доставки уведомлений",
        "delivery_outbox" => "Надёжная очередь исходящих сообщений",
        "ocr" => "Распознавание расписания с фото",
        "vk_polling" => "Приём сообщений VK (long poll)",
        "telegram_polling" => "Приём сообщений Telegram (polling)",
        other => other,
    }
}

/// Отчёт об ошибках дня в том же виде, что `format_daily_errors_report`.
fn daily_errors_report(
    conn: &rusqlite::Connection,
    date: &str,
) -> rusqlite::Result<(String, Value)> {
    use crate::format::escape_html;
    let summary = crate::database::daily_errors_summary(conn, date)?;
    let errors = crate::database::daily_errors(conn, date, 30)?;
    let mut lines = vec![
        format!("<b>Ошибки и сбои за сегодня ({date})</b>"),
        "───────────────────────────".to_string(),
        format!(
            "• <b>Всего ошибок:</b> <b>{}</b> (Службы/системы: {}, Доставка: {})",
            summary.total, summary.system, summary.delivery
        ),
    ];
    if !summary.by_component.is_empty() {
        let parts: Vec<String> = summary
            .by_component
            .iter()
            .map(|(component, count)| format!("{}: <b>{count}</b>", component_title(component)))
            .collect();
        lines.push(format!("• <b>Службы:</b> {}", parts.join(", ")));
    }
    if !summary.by_platform.is_empty() {
        let parts: Vec<String> = summary
            .by_platform
            .iter()
            .map(|(platform, count)| format!("{}: <b>{count}</b>", platform.to_uppercase()))
            .collect();
        lines.push(format!("• <b>Доставка:</b> {}", parts.join(", ")));
    }
    lines.push("───────────────────────────".to_string());
    if errors.is_empty() {
        lines.push("<i>За сегодня ошибок не зафиксировано. Все службы работают штатно.</i>".into());
        return Ok((lines.join("\n"), admin_daily_errors_keyboard()));
    }
    lines.push("<b>Последние события:</b>".into());
    for (index, error) in errors.iter().take(15).enumerate() {
        let time = error
            .created_at
            .split('T')
            .nth(1)
            .map(|value| value.chars().take(8).collect::<String>())
            .unwrap_or_else(|| error.created_at.clone());
        let title = if error.system {
            component_title(&error.component).to_string()
        } else {
            error.platform.to_uppercase()
        };
        lines.push(format!(
            "{}. <b>[{time}]</b> <b>{title}</b>: <code>{}</code>",
            index + 1,
            escape_html(&error.message)
        ));
    }
    if errors.len() > 15 {
        lines.push(format!("\n<i>... и ещё {} событий.</i>", errors.len() - 15));
    }
    Ok((lines.join("\n"), admin_daily_errors_keyboard()))
}

pub fn format_admin_status_report(stats: &crate::database::AdminStatusSummary) -> String {
    format!(
        "<b>Системный статус</b>\n───────────────────────────\n\
        Пользователи всего: <b>{}</b>\n\
        • Telegram: <b>{}</b> (ЛС: {}, чаты: {})\n\
        • ВКонтакте: <b>{}</b> (ЛС: {}, беседы: {})\n\n\
        Подписки:\n\
        • На группы: <b>{}</b>\n\
        • На преподавателей: <b>{}</b>\n\n\
        Очередь сообщений (Outbox):\n\
        • В ожидании: <b>{}</b>\n\
        • Доставлено: <b>{}</b>\n\
        • Ошибок: <b>{}</b>",
        stats.total_users,
        stats.telegram_users,
        stats.telegram_personal,
        stats.telegram_chats,
        stats.vk_users,
        stats.vk_personal,
        stats.vk_chats,
        stats.group_subscriptions,
        stats.teacher_subscriptions,
        stats.outbox_pending,
        stats.outbox_sent,
        stats.outbox_failed,
    )
}

fn format_broadcast_preview(text: &str, plat: &str, aud: &str) -> String {
    let plat_str = match plat {
        "telegram" => "Telegram",
        "vk" => "ВКонтакте",
        _ => "Глобально (везде)",
    };
    let aud_str = match aud {
        "students" => "Студентам",
        "teachers" => "Преподавателям",
        _ => "Всем пользователям",
    };
    [
        "<b>Предпросмотр рассылки</b>".to_string(),
        "───────────────────────────".to_string(),
        "<b>Параметры отправки:</b>".to_string(),
        format!("• Платформа: <b>{plat_str}</b>."),
        format!("• Аудитория: <b>{aud_str}</b>."),
        "───────────────────────────".to_string(),
        "<b>Текст сообщения:</b>".to_string(),
        crate::format::escape_html(text),
    ]
    .join("\n")
}

fn is_users_sort_mode(mode: &str) -> bool {
    matches!(
        mode,
        "kind_group" | "kind_teacher" | "platform_tg" | "platform_vk"
    )
}

fn users_sort_and_page(action: &str) -> (&str, usize) {
    let parts: Vec<&str> = action.split(':').collect();
    if let Some(mode) = parts.get(1).filter(|mode| is_users_sort_mode(mode)) {
        let page = parts
            .get(2)
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        (mode, page)
    } else {
        ("kind_group", 0)
    }
}

fn platform_priority(user: &UserRecord) -> u8 {
    if user.platform == "telegram" {
        0
    } else {
        1
    }
}

fn source_label(user: &UserRecord) -> String {
    user.subscription_title
        .as_deref()
        .or(user.group_name.as_deref())
        .unwrap_or("")
        .to_lowercase()
}

fn user_display_label(user: &UserRecord) -> String {
    user.full_name
        .as_deref()
        .or(user.username.as_deref())
        .unwrap_or("")
        .to_lowercase()
}

fn user_kind_priority(user: &UserRecord) -> u8 {
    if user.subscription_type.as_deref() == Some("teacher") {
        1
    } else {
        0
    }
}

fn sort_admin_users<'a>(users: &'a [UserRecord], sort_mode: &str) -> Vec<&'a UserRecord> {
    let mut result: Vec<&UserRecord> = users.iter().collect();
    match sort_mode {
        "platform_vk" => result.sort_by_key(|user| {
            (
                1 - platform_priority(user),
                source_label(user),
                user_display_label(user),
                user.user_id,
            )
        }),
        "platform_tg" => result.sort_by_key(|user| {
            (
                platform_priority(user),
                source_label(user),
                user_display_label(user),
                user.user_id,
            )
        }),
        "kind_teacher" => result.sort_by_key(|user| {
            (
                1 - user_kind_priority(user),
                source_label(user),
                platform_priority(user),
                user_display_label(user),
                user.user_id,
            )
        }),
        _ => result.sort_by_key(|user| {
            (
                user_kind_priority(user),
                source_label(user),
                platform_priority(user),
                user_display_label(user),
                user.user_id,
            )
        }),
    }
    result
}

fn user_profile_link(user: &UserRecord) -> String {
    if user.platform == "vk" {
        format!("https://vk.com/id{}", user.user_id)
    } else if let Some(username) = user.username.as_deref().filter(|name| !name.is_empty()) {
        format!("https://t.me/{username}")
    } else {
        format!("tg://user?id={}", user.user_id)
    }
}

fn format_user_row(user: &UserRecord) -> String {
    let platform_label = if user.platform == "telegram" {
        "tg"
    } else {
        user.platform.as_str()
    };
    let link = crate::format::escape_html(&user_profile_link(user));
    let user_label = user.full_name.as_deref().unwrap_or("Без имени");
    let nick = if user.platform == "vk" {
        user.full_name.clone()
    } else {
        user.username
            .as_deref()
            .filter(|name| !name.is_empty())
            .map(|name| format!("@{name}"))
            .or_else(|| user.full_name.clone())
    };
    let nick_link = match nick.filter(|value| value != "-") {
        Some(value) => format!(
            "<a href=\"{link}\">{}</a>",
            crate::format::escape_html(&value)
        ),
        None => "-".into(),
    };
    let id_link = format!("<a href=\"{link}\">{}</a>", user.user_id);
    let group_label = user
        .subscription_title
        .as_deref()
        .or(user.group_name.as_deref())
        .unwrap_or("-");
    let mut roles = Vec::new();
    if user.is_admin {
        roles.push("админ");
    }
    if user.is_editor {
        roles.push("редактор");
    }
    let role_suffix = if roles.is_empty() {
        String::new()
    } else {
        format!(" ({})", roles.join(", "))
    };
    format!(
        "- {} | {} | {} | {} | {}{}",
        crate::format::escape_html(platform_label),
        crate::format::escape_html(user_label),
        nick_link,
        id_link,
        crate::format::escape_html(group_label),
        crate::format::escape_html(&role_suffix)
    )
}

fn users_keyboard(page: usize, total_pages: usize, sort_mode: &str, search_results: bool) -> Value {
    let prefix = if search_results {
        "admin:users_found"
    } else {
        "admin:users"
    };
    let mut rows: Vec<Value> = Vec::new();
    let mut nav = Vec::new();
    if page > 0 {
        nav.push(
            json!({"text": "<", "callback_data": format!("{prefix}:{sort_mode}:{}", page - 1)}),
        );
    }
    if page + 1 < total_pages {
        nav.push(
            json!({"text": ">", "callback_data": format!("{prefix}:{sort_mode}:{}", page + 1)}),
        );
    }
    if !nav.is_empty() {
        rows.push(Value::Array(nav));
    }
    rows.push(
        json!([{"text": "Поиск", "callback_data": format!("admin:users_search:{sort_mode}")}]),
    );
    let (next_kind, next_platform) = match sort_mode {
        "platform_vk" => ("kind_teacher", "platform_tg"),
        "platform_tg" => ("kind_teacher", "platform_vk"),
        "kind_teacher" => ("kind_group", "platform_vk"),
        _ => ("kind_teacher", "platform_vk"),
    };
    let kind_label = if next_kind == "kind_teacher" {
        "Сначала преподы"
    } else {
        "Сначала группы"
    };
    let platform_label = if next_platform == "platform_vk" {
        "Сначала VK"
    } else {
        "Сначала TG"
    };
    rows.push(json!([{"text": kind_label, "callback_data": format!("{prefix}:{next_kind}:0")}]));
    rows.push(
        json!([{"text": platform_label, "callback_data": format!("{prefix}:{next_platform}:0")}]),
    );
    if search_results {
        rows.push(
            json!([{"text": "Все пользователи", "callback_data": "admin:users:kind_group:0"}]),
        );
    }
    rows.push(json!([{"text": "Назад в админку", "callback_data": "admin:back"}]));
    json!({"inline_keyboard": rows})
}

fn format_all_users(users: &[UserRecord], sort_mode: &str, page: usize) -> (String, Value) {
    if users.is_empty() {
        return (
            "<b>Пользователи</b>\n\nПока никто не зарегистрирован.".into(),
            users_keyboard(0, 1, sort_mode, false),
        );
    }
    let sorted = sort_admin_users(users, sort_mode);
    let rows: Vec<String> = sorted.iter().map(|user| format_user_row(user)).collect();
    const PAGE_SIZE: usize = 20;
    let total_pages = rows.len().div_ceil(PAGE_SIZE).max(1);
    let page = page.min(total_pages - 1);
    let start = page * PAGE_SIZE;
    let end = (start + PAGE_SIZE).min(rows.len());
    let mut lines = vec![
        "<b>Пользователи</b>".to_string(),
        String::new(),
        "Формат: платформа | юзер | ник/ФИ | айди | группа (роли)".into(),
        String::new(),
        format!("Страница {}/{}", page + 1, total_pages),
        String::new(),
    ];
    lines.extend(rows[start..end].iter().cloned());
    (
        lines.join("\n"),
        users_keyboard(page, total_pages, sort_mode, false),
    )
}

fn format_search_results(
    users: &[UserRecord],
    sort_mode: &str,
    page: usize,
    query: &str,
) -> (String, Value) {
    let sorted = sort_admin_users(users, sort_mode);
    let rows: Vec<String> = sorted.iter().map(|user| format_user_row(user)).collect();
    const PAGE_SIZE: usize = 20;
    let total_pages = rows.len().div_ceil(PAGE_SIZE).max(1);
    let page = page.min(total_pages - 1);
    let start = page * PAGE_SIZE;
    let end = (start + PAGE_SIZE).min(rows.len());
    let mut lines = vec![
        format!(
            "<b>Результаты поиска: {}</b>",
            crate::format::escape_html(query)
        ),
        "───────────────────────────".into(),
        "Формат: <code>[платформа] | Имя | Ник/ФИ | ID | Группа (роли)</code>.".into(),
        format!("• Найдено пользователей: <b>{}</b>.", rows.len()),
        format!(
            "• Страница: <b>{}/{total_pages}</b> (всего: <b>{}</b>).",
            page + 1,
            rows.len()
        ),
        "───────────────────────────".into(),
    ];
    if rows.is_empty() {
        lines.push("Пользователи не найдены.".into());
    } else {
        lines.extend(rows[start..end].iter().cloned());
    }
    (
        lines.join("\n"),
        users_keyboard(page, total_pages, sort_mode, true),
    )
}

fn user_matches_query(user: &UserRecord, query: &str) -> bool {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return true;
    }
    [
        user.platform.as_str(),
        user.username.as_deref().unwrap_or(""),
        user.full_name.as_deref().unwrap_or(""),
        user.subscription_title.as_deref().unwrap_or(""),
        user.group_name.as_deref().unwrap_or(""),
    ]
    .iter()
    .any(|value| value.to_lowercase().contains(&query))
        || user.user_id.to_string().contains(&query)
}

pub fn admin_main_keyboard() -> Value {
    json!({
        "inline_keyboard": [
            [
                {"text": "Мониторинг", "callback_data": "admin:sec:monitor"},
                {"text": "Расписание и OCR", "callback_data": "admin:sec:schedule"}
            ],
            [
                {"text": "Счётчики пар", "callback_data": "admin:sec:counters"},
                {"text": "Пользователи и рассылки", "callback_data": "admin:sec:people"}
            ],
            [
                {"text": "Служебное", "callback_data": "admin:sec:service"}
            ],
            [
                {"text": "Закрыть админку", "callback_data": "admin:close"}
            ]
        ]
    })
}

pub fn admin_limited_keyboard() -> Value {
    json!({
        "inline_keyboard": [
            [{"text": "Мониторинг", "callback_data": "admin:sec:monitor"}],
            [
                {"text": "Перепарсить", "callback_data": "admin:refresh"},
                {"text": "Пользователи", "callback_data": "admin:users"}
            ],
            [{"text": "Закрыть админку", "callback_data": "admin:close"}]
        ]
    })
}

pub fn admin_monitor_keyboard() -> Value {
    json!({
        "inline_keyboard": [
            [
                {"text": "Статус", "callback_data": "admin:status"},
                {"text": "Ошибки за день", "callback_data": "admin:daily_errors"}
            ],
            [
                {"text": "Последнее изменение", "callback_data": "admin:last_change"},
                {"text": "Информация по группам", "callback_data": "admin:group_info"}
            ],
            [
                {"text": "Статистика по курсам", "callback_data": "admin:course_stats"},
                {"text": "Статистика Mini App", "callback_data": "admin:miniapp_stats"}
            ],
            [
                {"text": "« Назад в меню", "callback_data": "admin:back"}
            ]
        ]
    })
}

pub fn admin_schedule_keyboard() -> Value {
    json!({
        "inline_keyboard": [
            [
                {"text": "Перепарсить", "callback_data": "admin:refresh"},
                {"text": "Сохранить эталон", "callback_data": "admin:baseline"}
            ],
            [
                {"text": "Расписание с фото (OCR)", "callback_data": "admin:ocr_import"}
            ],
            [
                {"text": "Сводное расписание (все группы)", "callback_data": "admin:ocr_summary_import"}
            ],
            [
                {"text": "Импорт OCR JSON", "callback_data": "admin:ocr_json_import"}
            ],
            [
                {"text": "Управление Gemini", "callback_data": "admin:gemini_status"}
            ],
            [
                {"text": "« Назад в меню", "callback_data": "admin:back"}
            ]
        ]
    })
}

pub fn admin_counters_keyboard() -> Value {
    json!({
        "inline_keyboard": [
            [
                {"text": "Ручной подсчёт", "callback_data": "admin:counter_sync"}
            ],
            [
                {"text": "Добавить пару", "callback_data": "admin:lesson_add"},
                {"text": "Изменить пару", "callback_data": "admin:lesson_edit"}
            ],
            [
                {"text": "Удалить пару", "callback_data": "admin:lesson_delete_one"},
                {"text": "Удалить пары", "callback_data": "admin:lesson_delete"}
            ],
            [
                {"text": "Импорт пар из JSON", "callback_data": "admin:import_lessons"},
                {"text": "Скачать пары", "callback_data": "admin:download_counters"}
            ],
            [
                {"text": "« Назад в меню", "callback_data": "admin:back"}
            ]
        ]
    })
}

pub fn admin_people_keyboard() -> Value {
    json!({
        "inline_keyboard": [
            [
                {"text": "Пользователи", "callback_data": "admin:users"},
                {"text": "Разослать", "callback_data": "admin:broadcast"}
            ],
            [
                {"text": "Тестовая рассылка", "callback_data": "admin:test"}
            ],
            [
                {"text": "« Назад в меню", "callback_data": "admin:back"}
            ]
        ]
    })
}

pub fn admin_service_keyboard() -> Value {
    json!({
        "inline_keyboard": [
            [
                {"text": "Скачать БД", "callback_data": "admin:download_db"}
            ],
            [
                {"text": "Очистить БД", "callback_data": "admin:cleandb"}
            ],
            [
                {"text": "« Назад в меню", "callback_data": "admin:back"}
            ]
        ]
    })
}

pub fn admin_back_keyboard() -> Value {
    json!({
        "inline_keyboard": [
            [{"text": "« Назад в меню", "callback_data": "admin:back"}]
        ]
    })
}

fn admin_status_keyboard() -> Value {
    json!({
        "inline_keyboard": [
            [{"text": "Ошибки за день", "callback_data": "admin:daily_errors"}],
            [
                {"text": "Обновить", "callback_data": "admin:status"},
                {"text": "« Назад в меню", "callback_data": "admin:back"}
            ]
        ]
    })
}

fn admin_daily_errors_keyboard() -> Value {
    json!({
        "inline_keyboard": [
            [
                {"text": "« Назад к статусу", "callback_data": "admin:status"},
                {"text": "« Назад в меню", "callback_data": "admin:back"}
            ]
        ]
    })
}

fn counter_sync_keyboard() -> Value {
    json!({
        "inline_keyboard": [
            [
                {"text": "Сегодня", "callback_data": "admin:counter_sync:today"},
                {"text": "Вчера", "callback_data": "admin:counter_sync:yesterday"}
            ],
            [
                {"text": "« Назад к счётчикам", "callback_data": "admin:sec:counters"}
            ]
        ]
    })
}

fn broadcast_preview_keyboard(plat: &str, aud: &str) -> Value {
    let mark = |active: bool, label: &str| {
        if active {
            format!("[x] {label}")
        } else {
            label.to_string()
        }
    };
    json!({
        "inline_keyboard": [
            [
                {"text": mark(plat == "all", "Везде"), "callback_data": "admin:broadcast_plat:all"},
                {"text": mark(plat == "telegram", "В ТГ"), "callback_data": "admin:broadcast_plat:telegram"},
                {"text": mark(plat == "vk", "В ВК"), "callback_data": "admin:broadcast_plat:vk"}
            ],
            [
                {"text": mark(aud == "all", "Всем"), "callback_data": "admin:broadcast_aud:all"},
                {"text": mark(aud == "students", "Студентам"), "callback_data": "admin:broadcast_aud:students"},
                {"text": mark(aud == "teachers", "Преподавателям"), "callback_data": "admin:broadcast_aud:teachers"}
            ],
            [{"text": "Подтвердить", "callback_data": "admin:broadcast_confirm"}],
            [{"text": "Отменить", "callback_data": "admin:broadcast_cancel"}]
        ]
    })
}

fn send_message(chat_id: i64, text: &str, reply_markup: Option<Value>) -> BotAction {
    let mut payload = json!({
        "chat_id": chat_id,
        "text": text,
        "parse_mode": "HTML",
    });
    if let Some(kb) = reply_markup {
        payload["reply_markup"] = kb;
    }
    BotAction {
        method: "sendMessage".into(),
        payload,
    }
}

fn edit_or_send(
    chat_id: i64,
    message_id: Option<i64>,
    text: &str,
    reply_markup: Option<Value>,
) -> BotAction {
    if let Some(msg_id) = message_id {
        let mut payload = json!({
            "chat_id": chat_id,
            "message_id": msg_id,
            "text": text,
            "parse_mode": "HTML",
        });
        if let Some(kb) = reply_markup {
            payload["reply_markup"] = kb;
        }
        BotAction {
            method: "editMessageText".into(),
            payload,
        }
    } else {
        send_message(chat_id, text, reply_markup)
    }
}

fn answer_callback(callback_id: &str, text: Option<&str>, show_alert: bool) -> BotAction {
    let mut payload = json!({
        "callback_query_id": callback_id,
    });
    if let Some(text) = text {
        payload["text"] = json!(text);
    }
    if show_alert {
        payload["show_alert"] = json!(true);
    }
    BotAction {
        method: "answerCallbackQuery".into(),
        payload,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn cleanup_time_uses_utc_and_rejects_invalid_timestamp() {
        assert_eq!(super::cleanup_utc(0.0).unwrap(), "1970-01-01T00:00:00");
        assert!(super::cleanup_utc(f64::NAN).is_err());
        assert!(super::cleanup_utc(f64::INFINITY).is_err());
    }
    use super::*;
    use crate::telegram_engine::{EngineContext, HandleOutcome, TelegramEngine};

    fn send_callback(
        db: &mut rusqlite::Connection,
        engine: &mut TelegramEngine,
        context: &EngineContext<'_>,
        id: i64,
        data: &str,
    ) -> HandleOutcome {
        let update = json!({
            "update_id": id,
            "callback_query": {
                "id": format!("cb{id}"),
                "from": {"id": 999},
                "message": {"message_id": 1, "chat": {"id": 999}},
                "data": data
            }
        });
        engine.handle(db, &update, context).unwrap()
    }

    #[test]
    fn admin_command_and_panel_access() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();

        let mut settings = crate::config::Settings::from_map(&Default::default()).unwrap();
        settings.admin_telegram_ids = vec![999];

        let catalog = crate::group_catalog::GroupCatalog::default();
        let search = crate::search::SearchCatalog::default();
        let now = chrono::NaiveDate::from_ymd_opt(2026, 11, 9)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap();
        let context = EngineContext {
            settings: &settings,
            groups: &catalog,
            search: &search,
            group_snapshots: &[],
            now,
            timestamp: 100.0,
        };

        let mut engine = TelegramEngine::default();

        // Не админ
        let non_admin_update = json!({
            "update_id": 601,
            "message": {
                "message_id": 1,
                "chat": {"id": 111, "type": "private"},
                "from": {"id": 111, "first_name": "Обычный"},
                "text": "/admin"
            }
        });
        assert!(matches!(
            engine.handle(&mut db, &non_admin_update, &context).unwrap(),
            HandleOutcome::Handled
        ));
        let row = crate::outbox::get(&db, "telegram-update:601:0")
            .unwrap()
            .unwrap();
        assert!(row
            .payload_json
            .contains("Команда доступна только администратору"));

        // Админ
        let admin_update = json!({
            "update_id": 602,
            "message": {
                "message_id": 2,
                "chat": {"id": 999, "type": "private"},
                "from": {"id": 999, "first_name": "Админ"},
                "text": "/admin"
            }
        });
        assert!(matches!(
            engine.handle(&mut db, &admin_update, &context).unwrap(),
            HandleOutcome::Handled
        ));
        let row2 = crate::outbox::get(&db, "telegram-update:602:0")
            .unwrap()
            .unwrap();
        assert!(row2.payload_json.contains("Панель администратора"));

        // Callback admin:sec:monitor
        let cb_monitor = json!({
            "update_id": 603,
            "callback_query": {
                "id": "cb_mon",
                "from": {"id": 999},
                "message": {"message_id": 2, "chat": {"id": 999}},
                "data": "admin:sec:monitor"
            }
        });
        assert!(matches!(
            engine.handle(&mut db, &cb_monitor, &context).unwrap(),
            HandleOutcome::Handled
        ));
        let row3 = crate::outbox::get(&db, "telegram-update:603:0")
            .unwrap()
            .unwrap();
        assert!(row3.payload_json.contains("Мониторинг"));

        // Callback admin:status
        let cb_status = json!({
            "update_id": 604,
            "callback_query": {
                "id": "cb_stat",
                "from": {"id": 999},
                "message": {"message_id": 2, "chat": {"id": 999}},
                "data": "admin:status"
            }
        });
        assert!(matches!(
            engine.handle(&mut db, &cb_status, &context).unwrap(),
            HandleOutcome::Handled
        ));
        let row4 = crate::outbox::get(&db, "telegram-update:604:0")
            .unwrap()
            .unwrap();
        assert!(row4.payload_json.contains("Статус бота"));

        // Callback admin:users
        let cb_users = json!({
            "update_id": 605,
            "callback_query": {
                "id": "cb_usr",
                "from": {"id": 999},
                "message": {"message_id": 2, "chat": {"id": 999}},
                "data": "admin:users"
            }
        });
        assert!(matches!(
            engine.handle(&mut db, &cb_users, &context).unwrap(),
            HandleOutcome::Handled
        ));
        let row5 = crate::outbox::get(&db, "telegram-update:605:0")
            .unwrap()
            .unwrap();
        assert!(row5.payload_json.contains("Пользователи"));
    }

    #[test]
    fn admin_broadcast_flow() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();
        crate::broadcast_progress::ensure_schema(&db).unwrap();

        let mut settings = crate::config::Settings::from_map(&Default::default()).unwrap();
        settings.admin_telegram_ids = vec![999];

        let catalog = crate::group_catalog::GroupCatalog::default();
        let search = crate::search::SearchCatalog::default();
        let now = chrono::NaiveDate::from_ymd_opt(2026, 11, 9)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap();
        let context = EngineContext {
            settings: &settings,
            groups: &catalog,
            search: &search,
            group_snapshots: &[],
            now,
            timestamp: 100.0,
        };

        let mut engine = TelegramEngine::default();

        // 1. Старт рассылки admin:broadcast
        let start_bc = json!({
            "update_id": 610,
            "callback_query": {
                "id": "cb_bc",
                "from": {"id": 999},
                "message": {"message_id": 2, "chat": {"id": 999}},
                "data": "admin:broadcast"
            }
        });
        assert!(matches!(
            engine.handle(&mut db, &start_bc, &context).unwrap(),
            HandleOutcome::Handled
        ));

        // 2. Ввод текста
        let text_bc = json!({
            "update_id": 611,
            "message": {
                "message_id": 3,
                "chat": {"id": 999, "type": "private"},
                "from": {"id": 999, "first_name": "Админ"},
                "text": "Внимание! Изменения в расписании на понедельник."
            }
        });
        assert!(matches!(
            engine.handle(&mut db, &text_bc, &context).unwrap(),
            HandleOutcome::Handled
        ));
        let prev_row = crate::outbox::get(&db, "telegram-update:611:0")
            .unwrap()
            .unwrap();
        assert!(prev_row.payload_json.contains("Предпросмотр рассылки"));

        // 3. Отправка рассылки
        let send_bc = json!({
            "update_id": 612,
            "callback_query": {
                "id": "cb_send",
                "from": {"id": 999},
                "message": {"message_id": 4, "chat": {"id": 999}},
                "data": "admin:broadcast_send"
            }
        });
        assert!(matches!(
            engine.handle(&mut db, &send_bc, &context).unwrap(),
            HandleOutcome::Handled
        ));
        let edit_row = crate::outbox::get(&db, "telegram-update:612:0")
            .unwrap()
            .unwrap();
        assert!(edit_row.payload_json.contains("Рассылка выполняется"));
        let ack_row = crate::outbox::get(&db, "telegram-update:612:1")
            .unwrap()
            .unwrap();
        assert!(ack_row.payload_json.contains("Рассылка запущена"));
        let total: i64 = db
            .query_row("SELECT total FROM broadcast_progress", [], |row| row.get(0))
            .unwrap();
        assert_eq!(total, 1);
    }

    #[test]
    fn refresh_and_baseline_are_queued_for_the_worker() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();
        crate::admin_tasks::ensure_schema(&db).unwrap();
        let mut settings = crate::config::Settings::from_map(&Default::default()).unwrap();
        settings.admin_telegram_ids = vec![999];
        let context = EngineContext {
            settings: &settings,
            groups: &crate::group_catalog::GroupCatalog::default(),
            search: &crate::search::SearchCatalog::default(),
            group_snapshots: &[],
            now: chrono::NaiveDate::from_ymd_opt(2026, 11, 9)
                .unwrap()
                .and_hms_opt(12, 0, 0)
                .unwrap(),
            timestamp: 100.0,
        };
        let mut engine = TelegramEngine::default();
        for (update_id, action) in [(801, "admin:refresh"), (802, "admin:baseline")] {
            let update = json!({
                "update_id": update_id,
                "callback_query": {
                    "id": "cb",
                    "from": {"id": 999},
                    "message": {"message_id": 1, "chat": {"id": 999}},
                    "data": action
                }
            });
            assert!(matches!(
                engine.handle(&mut db, &update, &context).unwrap(),
                HandleOutcome::Handled
            ));
        }
        let kinds: Vec<String> = db
            .prepare("SELECT kind FROM admin_tasks ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(kinds, vec!["refresh", "baseline"]);
        let queued = crate::outbox::get(&db, "telegram-update:801:0")
            .unwrap()
            .unwrap();
        assert!(queued.payload_json.contains("поставлен в очередь"));
    }

    #[test]
    fn users_search_and_sort_modes_follow_python() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();
        db.execute_batch(
            "INSERT INTO users(platform,user_id,full_name,subscription_type,subscription_key,subscription_title,group_name,created_at,last_seen_at) VALUES
             ('telegram',10,'Иван Студент','group','group:1','ИСП-25-1','ИСП-25-1','now','now'),
             ('vk',20,'Пётр Студент','group','group:1','ИСП-25-1','ИСП-25-1','now','now'),
             ('telegram',30,'Иванов Иван','teacher','teacher:1','Иванов И. И.','','now','now');",
        )
        .unwrap();
        let mut settings = crate::config::Settings::from_map(&Default::default()).unwrap();
        settings.admin_telegram_ids = vec![999];
        let context = EngineContext {
            settings: &settings,
            groups: &crate::group_catalog::GroupCatalog::default(),
            search: &crate::search::SearchCatalog::default(),
            group_snapshots: &[],
            now: chrono::NaiveDate::from_ymd_opt(2026, 11, 9)
                .unwrap()
                .and_hms_opt(12, 0, 0)
                .unwrap(),
            timestamp: 100.0,
        };
        let mut engine = TelegramEngine::default();
        assert!(matches!(
            send_callback(
                &mut db,
                &mut engine,
                &context,
                601,
                "admin:users_search:kind_group"
            ),
            HandleOutcome::Handled
        ));
        let update = json!({"update_id":602,"message":{"message_id":2,"chat":{"id":999,"type":"private"},"from":{"id":999},"text":"иванов"}});
        engine.handle(&mut db, &update, &context).unwrap();
        let results = crate::outbox::get(&db, "telegram-update:602:0")
            .unwrap()
            .unwrap();
        assert!(results.payload_json.contains("Результаты поиска: иванов"));
        assert!(results.payload_json.contains("Иванов И. И."));
        assert!(!results.payload_json.contains("Пётр Студент"));
        assert!(matches!(
            send_callback(
                &mut db,
                &mut engine,
                &context,
                603,
                "admin:users_found:kind_group:0"
            ),
            HandleOutcome::Handled
        ));
        assert!(matches!(
            send_callback(
                &mut db,
                &mut engine,
                &context,
                604,
                "admin:users:kind_teacher:0"
            ),
            HandleOutcome::Handled
        ));
        let list = crate::outbox::get(&db, "telegram-update:604:0")
            .unwrap()
            .unwrap();
        assert!(list.payload_json.contains("Сначала группы"));
        assert!(list.payload_json.contains("Сначала VK"));
    }

    #[test]
    fn lesson_add_flow_saves_config_and_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let counters = dir.path().join("lesson_counters.json");
        std::fs::write(&counters, r#"{"groups":[]}"#).unwrap();
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();
        let mut settings = crate::config::Settings::from_map(&Default::default()).unwrap();
        settings.admin_telegram_ids = vec![999];
        settings.lesson_counters_path = counters.clone();
        let groups =
            crate::group_catalog::GroupCatalog::new(vec![crate::group_catalog::GroupInfo {
                department_id: 1,
                department_code: "ИТ".into(),
                department_name: "Отделение".into(),
                group_name: "ИСП-25-1".into(),
                schedule_id: Some(600),
                url: String::new(),
            }]);
        let search = crate::search::SearchCatalog::default();
        let now = chrono::NaiveDate::from_ymd_opt(2026, 11, 9)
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
        assert!(
            groups.find("ИСП-25-1").is_some(),
            "каталог не находит группу"
        );
        let mut next_id = 910;
        assert!(matches!(
            send_callback(&mut db, &mut engine, &context, 901, "admin:lesson_add"),
            HandleOutcome::Handled
        ));
        for text in ["ИСП-25-1", "Литература", "Волошина Н. В.", "10", "62"]
        {
            next_id += 1;
            let update = json!({
                "update_id": next_id,
                "message": {
                    "message_id": 2,
                    "chat": {"id": 999, "type": "private"},
                    "from": {"id": 999, "first_name": "Админ"},
                    "text": text
                }
            });
            assert!(matches!(
                engine.handle(&mut db, &update, &context).unwrap(),
                HandleOutcome::Handled
            ));
        }
        assert!(matches!(
            send_callback(&mut db, &mut engine, &context, 950, "admin:lesson_confirm"),
            HandleOutcome::Handled
        ));
        let data = crate::lesson_counters::read_config(&counters).unwrap();
        assert_eq!(data["groups"][0]["schedule_id"], 600);
        assert_eq!(data["groups"][0]["subjects"][0]["passed"], 10);
        let passed: i64 = db
            .query_row(
                "SELECT passed_count FROM lesson_counters WHERE schedule_id=600",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(passed, 10);
    }

    #[test]
    fn import_lessons_flow_merges_into_config() {
        let dir = tempfile::tempdir().unwrap();
        let counters = dir.path().join("lesson_counters.json");
        std::fs::write(&counters, r#"{"groups":[]}"#).unwrap();
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();
        let mut settings = crate::config::Settings::from_map(&Default::default()).unwrap();
        settings.admin_telegram_ids = vec![999];
        settings.lesson_counters_path = counters.clone();
        let groups =
            crate::group_catalog::GroupCatalog::new(vec![crate::group_catalog::GroupInfo {
                department_id: 1,
                department_code: "ИТ".into(),
                department_name: "Отделение".into(),
                group_name: "ИСП-25-1".into(),
                schedule_id: Some(600),
                url: String::new(),
            }]);
        let search = crate::search::SearchCatalog::default();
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
        let start = json!({"update_id":950,"callback_query":{"id":"c1","from":{"id":999},"message":{"message_id":1,"chat":{"id":999}},"data":"admin:import_lessons"}});
        engine.handle(&mut db, &start, &context).unwrap();
        let payload = r#"{"groups":[{"group_name":"ИСП-25-1","subjects":[{"subject":"Литература","teacher":"Волошина Н. В.","passed":10,"total":62}]}]}"#;
        let text = json!({"update_id":951,"message":{"message_id":2,"chat":{"id":999,"type":"private"},"from":{"id":999,"first_name":"Админ"},"text":payload}});
        let actions = engine.handle(&mut db, &text, &context).unwrap();
        assert!(matches!(actions, HandleOutcome::Handled));
        let confirm = json!({"update_id":952,"callback_query":{"id":"c2","from":{"id":999},"message":{"message_id":3,"chat":{"id":999}},"data":"admin:import_lessons_confirm"}});
        engine.handle(&mut db, &confirm, &context).unwrap();
        let data = crate::lesson_counters::read_config(&counters).unwrap();
        assert_eq!(data["groups"][0]["schedule_id"], 600);
        assert_eq!(
            data["groups"][0]["subjects"][0]["teacher"],
            "Волошина Н. В."
        );
    }

    #[test]
    fn admin_ocr_json_import_flow() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();

        let mut settings = crate::config::Settings::from_map(&Default::default()).unwrap();
        settings.admin_telegram_ids = vec![999];

        let groups = crate::group_catalog::GroupCatalog::default();
        let search = crate::search::SearchCatalog::default();
        let now = chrono::NaiveDate::from_ymd_opt(2026, 11, 9)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap();
        let context = EngineContext {
            settings: &settings,
            groups: &groups,
            search: &search,
            group_snapshots: &[],
            timestamp: 1700000000.0,
            now,
        };

        let mut engine = crate::telegram_engine::TelegramEngine::default();

        // 1. Callback admin:ocr_json_import
        let start_import = json!({
            "update_id": 701,
            "callback_query": {
                "id": "cb_import",
                "from": {"id": 999},
                "message": {"message_id": 1, "chat": {"id": 999}},
                "data": "admin:ocr_json_import"
            }
        });
        assert!(matches!(
            engine.handle(&mut db, &start_import, &context).unwrap(),
            HandleOutcome::Handled
        ));
        let prompt_row = crate::outbox::get(&db, "telegram-update:701:0")
            .unwrap()
            .unwrap();
        assert!(prompt_row.payload_json.contains("Импорт готового JSON"));

        // 2. Отправка JSON расписания
        let json_data = r#"{
            "group_name": "БПИ-24",
            "days": [
                {
                    "date_iso": "2026-09-01",
                    "date_label": "Вторник",
                    "lessons": [
                        {"number": 1, "subject": "Архитектура компьютеров"}
                    ]
                }
            ]
        }"#;
        let msg_json = json!({
            "update_id": 702,
            "message": {
                "message_id": 2,
                "chat": {"id": 999, "type": "private"},
                "from": {"id": 999, "first_name": "Админ"},
                "text": json_data
            }
        });
        assert!(matches!(
            engine.handle(&mut db, &msg_json, &context).unwrap(),
            HandleOutcome::Handled
        ));
        let prev_row = crate::outbox::get(&db, "telegram-update:702:0")
            .unwrap()
            .unwrap();
        assert!(prev_row
            .payload_json
            .contains("Предпросмотр импорта расписания"));
        assert!(prev_row.payload_json.contains("БПИ-24"));

        // 3. Подтверждение импорта admin:ocr_summary_confirm
        let confirm_cb = json!({
            "update_id": 703,
            "callback_query": {
                "id": "cb_conf",
                "from": {"id": 999},
                "message": {"message_id": 3, "chat": {"id": 999}},
                "data": "admin:ocr_summary_confirm"
            }
        });
        assert!(matches!(
            engine.handle(&mut db, &confirm_cb, &context).unwrap(),
            HandleOutcome::Handled
        ));
        let res_row = crate::outbox::get(&db, "telegram-update:703:0")
            .unwrap()
            .unwrap();
        assert!(res_row.payload_json.contains("Импорт успешно завершён"));

        // Проверяем сохранение снимка
        let snap = crate::database::latest_snapshot(&db, "current", None, Some("group:БПИ-24"))
            .unwrap()
            .unwrap();
        assert_eq!(snap.content.group_name, "БПИ-24");
        assert_eq!(
            snap.content.days[0].lessons[0].subject,
            "Архитектура компьютеров"
        );
    }
}
