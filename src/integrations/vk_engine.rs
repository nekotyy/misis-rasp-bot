use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

use crate::database::{get_user, latest_snapshot, upsert_user};
use crate::telegram_engine::EngineContext;
use crate::telegram_ui::BotAction;
use crate::UserRecord;

pub const VK_CHAT_PEER_THRESHOLD: i64 = 2_000_000_000;

#[derive(Debug, Default, Clone)]
pub struct VkEngine {
    pub awaiting_group: HashSet<i64>,
    pub(crate) awaiting_chat_group: HashMap<i64, i64>,
    pub awaiting_feedback: HashMap<i64, String>,
    pub awaiting_admin_json_import: HashSet<i64>,
    pub admin_json_drafts: HashMap<i64, crate::json_import::ImportResult>,
    pub awaiting_broadcast: HashSet<i64>,
    pub broadcast_drafts: HashMap<i64, crate::telegram_admin::BroadcastDraft>,
    pub settings: crate::vk_settings::VkSettingsFlow,
    pub lesson_drafts: HashMap<i64, Value>,
    pub lesson_delete_drafts: HashMap<i64, Value>,
    pub lesson_delete_one_drafts: HashMap<i64, Value>,
    pub awaiting_import_lessons: HashSet<i64>,
    pub import_lessons_drafts: HashMap<i64, Vec<crate::lesson_config::ImportedGroup>>,
    pub users_page: HashMap<i64, usize>,
    pub user_search: HashMap<i64, (String, usize)>,
    pub awaiting_user_search: HashSet<i64>,
    pub recent: HashMap<i64, std::collections::VecDeque<String>>,
    pub owner_target: Option<i64>,
    pub awaiting_owner_reply: bool,
    pub admin_target_id: Option<i64>,
}

#[derive(Debug, Default, Clone)]
pub struct VkPrepared {
    pub snapshot: Option<crate::ScheduleSnapshot>,
    pub variant_days: HashMap<String, crate::DaySchedule>,
}

impl VkPrepared {
    pub fn variant_key(date_iso: &str, variant: i64) -> String {
        format!("{date_iso}:{variant}")
    }

    pub fn is_empty(&self) -> bool {
        self.snapshot.is_none() && self.variant_days.is_empty()
    }
}

impl VkEngine {
    pub fn handle(
        &mut self,
        tx: &rusqlite::Transaction<'_>,
        update: &Value,
        context: &EngineContext<'_>,
        now: &str,
    ) -> Result<Option<Vec<BotAction>>, Box<dyn std::error::Error>> {
        self.handle_with_prepared(tx, update, context, now, None)
    }

    /// `prepared` заполняется приёмником: снимок подписки и варианты недели
    /// скачиваются вне транзакции, чтобы сеть не держала SQLite.
    pub fn handle_with_prepared(
        &mut self,
        tx: &rusqlite::Transaction<'_>,
        update: &Value,
        context: &EngineContext<'_>,
        now: &str,
        prepared: Option<&VkPrepared>,
    ) -> Result<Option<Vec<BotAction>>, Box<dyn std::error::Error>> {
        let event_type = update.get("type").and_then(Value::as_str).unwrap_or("");
        match event_type {
            "message_new" => self.handle_message_new(tx, update, context, now, prepared),
            "message_event" => self.handle_message_event(tx, update, context, now),
            _ => Ok(None),
        }
    }

    fn handle_message_new(
        &mut self,
        tx: &rusqlite::Transaction<'_>,
        update: &Value,
        context: &EngineContext<'_>,
        now: &str,
        prepared: Option<&VkPrepared>,
    ) -> Result<Option<Vec<BotAction>>, Box<dyn std::error::Error>> {
        let Some(message) = vk_message(update) else {
            return Ok(None);
        };

        let peer_id = message.get("peer_id").and_then(Value::as_i64).unwrap_or(0);
        let from_id = message.get("from_id").and_then(Value::as_i64).unwrap_or(0);
        if peer_id == 0 || from_id <= 0 {
            // Игнорируем отрицательные from_id (сообщения от других ботов и групп)
            return Ok(None);
        }

        let is_chat = peer_id >= VK_CHAT_PEER_THRESHOLD;
        let actor_id = if is_chat { peer_id } else { from_id };

        // Регистрация пользователя / беседы в БД
        let existing = get_user(tx, "vk", actor_id)?;
        let mut user = existing.unwrap_or_else(|| UserRecord {
            platform: "vk".into(),
            user_id: actor_id,
            username: None,
            full_name: None,
            subscription_type: None,
            subscription_key: None,
            subscription_title: None,
            subscription_url: None,
            audience_subscription_key: None,
            audience_subscription_title: None,
            audience_subscription_url: None,
            group_name: None,
            schedule_id: None,
            is_admin: false,
            is_editor: false,
            homework_notifications_enabled: true,
            delivery_disabled_auto: false,
            created_at: now.into(),
            last_seen_at: now.into(),
            custom_sticker_file_id: None,
            university_subgroup: None,
        });
        user.last_seen_at = now.into();
        let is_admin =
            !is_chat && (user.is_admin || context.settings.admin_vk_id == Some(actor_id));
        self.admin_target_id = context.settings.admin_vk_id;
        if is_admin {
            user.is_admin = true;
        }
        upsert_user(tx, &user, now)?;

        // Контекст последних сообщений для пересылки владельцу.
        if peer_id < VK_CHAT_PEER_THRESHOLD && !is_admin {
            let text_for_context = message.get("text").and_then(Value::as_str);
            let attachment = vk_attachment_labels(message);
            if !text_for_context.is_some_and(is_vk_service_text)
                && (text_for_context.is_some_and(|text| !text.trim().is_empty())
                    || attachment.is_some())
            {
                let preview = vk_message_preview(text_for_context, attachment.as_deref());
                let bucket = self.recent.entry(actor_id).or_default();
                if bucket.len() >= 5 {
                    bucket.pop_front();
                }
                bucket.push_back(format!(
                    "{} {}",
                    chrono::Local::now().format("%H:%M"),
                    preview
                ));
            }
        }

        // Ответ владельца пользователю после кнопки «Ответить».
        if is_admin {
            if self.awaiting_owner_reply {
                let text = message
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if text.eq_ignore_ascii_case("/cancel") || text.eq_ignore_ascii_case("отмена")
                {
                    self.awaiting_owner_reply = false;
                    return Ok(Some(vec![vk_send_message(
                        peer_id,
                        "Ответ пользователю отменён.",
                        Some(vk_main_keyboard(Some(&user))),
                    )]));
                }
                if !text.is_empty() && !text.starts_with('/') {
                    self.awaiting_owner_reply = false;
                    if let Some(target) = self.owner_target {
                        return Ok(Some(vec![
                            vk_send_message(
                                target,
                                &format!("Ответ от администратора:\n\n{text}"),
                                None,
                            ),
                            vk_send_message(
                                peer_id,
                                &format!("Ответ отправлен пользователю {target}."),
                                Some(vk_main_keyboard(Some(&user))),
                            ),
                        ]));
                    }
                }
            }
            if message.get("text").and_then(Value::as_str) == Some("Ответить")
                && self.owner_target.is_some()
            {
                self.awaiting_owner_reply = true;
                return Ok(Some(vec![vk_send_message(
                    peer_id,
                    "Напиши ответ пользователю одним сообщением или «Отмена».",
                    None,
                )]));
            }
        }

        // Обработка системного события добавления бота в беседу
        if let Some(action) = message.get("action") {
            let action_type = action.get("type").and_then(Value::as_str).unwrap_or("");
            let member_id = action.get("member_id").and_then(Value::as_i64).unwrap_or(0);
            if is_chat
                && matches!(action_type, "chat_invite_user" | "chat_invite_user_by_link")
                && update
                    .get("group_id")
                    .and_then(Value::as_i64)
                    .is_some_and(|id| id > 0 && member_id == -id)
            {
                crate::database::restore_auto_disabled_chat(tx, "vk", peer_id)?;
                let welcome = concat!(
                    "<b>Инструкция по настройке бота в беседе</b>\n\n",
                    "Бот успешно добавлен в вашу беседу.\n\n",
                    "Пошаговая настройка:\n",
                    "1. Предоставьте боту доступ к переписке (или назначьте администратором беседы).\n",
                    "2. Отправьте в беседу команду <b>/startgroup</b> или укажите группу.\n",
                    "3. Например: <b>ИСП-25-1</b>\n\n",
                    "После этого беседе будут доступны расписание и автоматические уведомления об изменениях."
                );
                return Ok(Some(vec![vk_send_message(peer_id, welcome, None)]));
            }
        }

        let raw_text = message
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let text = strip_vk_mention(raw_text);
        let normalized = vk_normalized_text(message);
        let cmd = vk_payload_command(message).unwrap_or_else(|| normalized.clone());

        if is_chat
            && normalized == "/cancel"
            && self.awaiting_chat_group.get(&peer_id) == Some(&from_id)
        {
            self.awaiting_chat_group.remove(&peer_id);
            return Ok(Some(vec![vk_send_message(
                peer_id,
                "Настройка беседы отменена.",
                None,
            )]));
        }

        if is_chat
            && matches!(
                normalized.as_str(),
                "/group_status" | "/settings" | "настройки" | "дополнительно"
            )
        {
            return Ok(Some(vec![vk_send_message(
                peer_id,
                &vk_chat_status(&user),
                Some(vk_simple_keyboard(&[&["Расписание"]])),
            )]));
        }

        if is_chat && matches!(normalized.as_str(), "/group_clear" | "отписаться от группы")
        {
            self.awaiting_chat_group.remove(&peer_id);
            crate::database::clear_user_subscription_in_transaction(tx, "vk", peer_id)?;
            return Ok(Some(vec![vk_send_message(peer_id, "Подписка беседы очищена. Уведомления об изменениях расписания больше не отправляются.", None)]));
        }

        if is_chat
            && matches!(
                normalized.as_str(),
                "включить уведомления" | "отключить уведомления"
            )
        {
            let enabled = normalized == "включить уведомления";
            crate::database::set_notifications_enabled_in_transaction(
                tx, "vk", peer_id, enabled, now,
            )?;
            return Ok(Some(vec![vk_send_message(
                peer_id,
                if enabled {
                    "Уведомления включены."
                } else {
                    "Уведомления выключены."
                },
                None,
            )]));
        }

        // Админ-команды и управление
        if matches!(
            normalized.as_str(),
            "/admin" | "admin" | "админка" | "админ"
        ) {
            if !is_admin {
                return Ok(Some(vec![vk_send_message(
                    peer_id,
                    "Команда доступна только администраторам бота.",
                    None,
                )]));
            }
            self.awaiting_admin_json_import.remove(&actor_id);
            self.admin_json_drafts.remove(&actor_id);
            let text = "<b>Панель администратора VK</b>\n───────────────────────────\nВыбери раздел для управления:";
            let kb = vk_admin_main_keyboard();
            return Ok(Some(vec![vk_send_message(peer_id, text, Some(kb))]));
        }

        if normalized == "закрыть админку" && is_admin {
            self.awaiting_admin_json_import.remove(&actor_id);
            self.admin_json_drafts.remove(&actor_id);
            return Ok(Some(vec![main_menu_screen(
                tx,
                peer_id,
                &user,
                context.now.date(),
            )]));
        }

        if normalized == "назад в админку" && is_admin {
            self.awaiting_admin_json_import.remove(&actor_id);
            self.admin_json_drafts.remove(&actor_id);
            let text = "<b>Панель администратора VK</b>\n───────────────────────────\nВыбери раздел для управления:";
            let kb = vk_admin_main_keyboard();
            return Ok(Some(vec![vk_send_message(peer_id, text, Some(kb))]));
        }

        if (normalized == "расписание и ocr" || normalized == "расписание и оцр") && is_admin
        {
            let text = "<b>Расписание и OCR</b>\n───────────────────────────\nУправление источниками и загрузка готового JSON:";
            let kb = vk_admin_schedule_keyboard();
            return Ok(Some(vec![vk_send_message(peer_id, text, Some(kb))]));
        }

        if matches!(
            normalized.as_str(),
            "расписание с фото" | "сводное расписание" | "управление gemini"
        ) && is_admin
        {
            let text = "OCR через Gemini ещё не перенесён в Rust-версию. Используйте «Импорт OCR JSON» — он работает без Gemini.";
            let kb = vk_admin_schedule_keyboard();
            return Ok(Some(vec![vk_send_message(peer_id, text, Some(kb))]));
        }

        if (normalized == "импорт ocr json" || normalized == "импорт json") && is_admin
        {
            self.awaiting_admin_json_import.insert(actor_id);
            self.admin_json_drafts.remove(&actor_id);
            let prompt = concat!(
                "<b>Импорт готового JSON расписания (OCR)</b>\n───────────────────────────\n\n",
                "Пришли готовый JSON-текст расписания сообщением.\n\n",
                "Поддерживаются форматы:\n",
                "• Одиночная группа: <code>{\"group_name\": \"...\", \"days\": [...]}</code>\n",
                "• Сводное расписание: <code>{\"date_iso\": \"...\", \"groups\": [...]}</code>\n",
                "• Массив групп: <code>[{\"group_name\": \"...\", ...}]</code>"
            );
            let kb = vk_simple_keyboard(&[&["Отменить"]]);
            return Ok(Some(vec![vk_send_message(peer_id, prompt, Some(kb))]));
        }

        if is_admin && self.awaiting_admin_json_import.contains(&actor_id) {
            if normalized == "отменить" {
                self.awaiting_admin_json_import.remove(&actor_id);
                self.admin_json_drafts.remove(&actor_id);
                let text = "Импорт отменён.\n\nВозврат в меню расписания:";
                let kb = vk_admin_schedule_keyboard();
                return Ok(Some(vec![vk_send_message(peer_id, text, Some(kb))]));
            }

            match crate::json_import::parse_schedule_json(&text) {
                Ok(import_result) => {
                    self.awaiting_admin_json_import.remove(&actor_id);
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
                    self.admin_json_drafts.insert(actor_id, import_result);
                    let kb = vk_simple_keyboard(&[
                        &["Подтвердить и разослать"],
                        &["Сохранить без рассылки"],
                        &["Отменить"],
                    ]);
                    return Ok(Some(vec![vk_send_message(peer_id, &preview, Some(kb))]));
                }
                Err(err) => {
                    let err_text = format!(
                        "<b>Ошибка при разборе JSON:</b>\n\n<code>{}</code>\n\nПришли исправленный JSON или нажми «Отменить»:",
                        crate::format::escape_html(&err)
                    );
                    let kb = vk_simple_keyboard(&[&["Отменить"]]);
                    return Ok(Some(vec![vk_send_message(peer_id, &err_text, Some(kb))]));
                }
            }
        }

        if is_admin
            && (normalized == "подтвердить и разослать" || normalized == "сохранить без рассылки")
        {
            let notify = normalized == "подтвердить и разослать";
            if let Some(draft) = self.admin_json_drafts.remove(&actor_id) {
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
                            "<b>Импорт успешно завершён!</b>\n\n• Обновлено групп: <b>{count}</b>\n• Всего пар: <b>{}</b>\n• Оповещение подписчиков: <b>{}</b>",
                            draft.total_lessons,
                            if notify { "Да" } else { "Нет (тихий режим)" },
                        );
                        let kb = vk_admin_schedule_keyboard();
                        return Ok(Some(vec![vk_send_message(peer_id, &text, Some(kb))]));
                    }
                    Err(err) => {
                        let text = format!(
                            "<b>Ошибка при сохранении расписания:</b>\n\n<code>{}</code>",
                            crate::format::escape_html(&err.to_string())
                        );
                        let kb = vk_admin_schedule_keyboard();
                        return Ok(Some(vec![vk_send_message(peer_id, &text, Some(kb))]));
                    }
                }
            } else {
                let text = "Данные импорта устарели. Пришлите JSON заново.";
                let kb = vk_admin_schedule_keyboard();
                return Ok(Some(vec![vk_send_message(peer_id, text, Some(kb))]));
            }
        }

        if normalized == "мониторинг" && is_admin {
            let text = "<b>Мониторинг</b>\n\nСтатус бота, ошибки, последние изменения, группы и статистика по курсам.";
            let kb = vk_admin_monitor_keyboard();
            return Ok(Some(vec![vk_send_message(peer_id, text, Some(kb))]));
        }

        if matches!(normalized.as_str(), "статус" | "обновить статус") && is_admin
        {
            let text = crate::admin_status::build(tx, context.settings, context.now)?;
            let kb = vk_admin_status_keyboard();
            return Ok(Some(vec![vk_send_message(peer_id, &text, Some(kb))]));
        }

        if normalized == "ошибки за день" && is_admin {
            let date = context.now.date().format("%Y-%m-%d").to_string();
            let summary = crate::database::daily_errors_summary(tx, &date)?;
            let errors = crate::database::daily_errors(tx, &date, 15)?;
            let mut lines = vec![
                format!("Ошибки и сбои за сегодня ({date})"),
                "───────────────────────────".to_string(),
                format!(
                    "• Всего ошибок: {} (Службы: {}, Доставка: {})",
                    summary.total, summary.system, summary.delivery
                ),
            ];
            if !summary.by_component.is_empty() {
                let parts: Vec<String> = summary
                    .by_component
                    .iter()
                    .map(|(component, count)| format!("{component}: {count}"))
                    .collect();
                lines.push(format!("• Службы: {}", parts.join(", ")));
            }
            if !summary.by_platform.is_empty() {
                let parts: Vec<String> = summary
                    .by_platform
                    .iter()
                    .map(|(platform, count)| format!("{}: {count}", platform.to_uppercase()))
                    .collect();
                lines.push(format!("• Доставка: {}", parts.join(", ")));
            }
            lines.push("───────────────────────────".to_string());
            if errors.is_empty() {
                lines
                    .push("За сегодня ошибок не зафиксировано. Все службы работают штатно.".into());
            } else {
                lines.push("Последние события:".into());
                for (index, error) in errors.iter().enumerate() {
                    let time = error
                        .created_at
                        .split('T')
                        .nth(1)
                        .map(|value| value.chars().take(8).collect::<String>())
                        .unwrap_or_else(|| error.created_at.clone());
                    let title = if error.system {
                        error.component.clone()
                    } else {
                        error.platform.to_uppercase()
                    };
                    lines.push(format!(
                        "{}. [{time}] {title}: {}",
                        index + 1,
                        error.message
                    ));
                }
            }
            let kb = vk_admin_daily_errors_keyboard();
            return Ok(Some(vec![vk_send_message(
                peer_id,
                &lines.join("\n"),
                Some(kb),
            )]));
        }

        if matches!(
            normalized.as_str(),
            "статистика mini app" | "/miniapp_stats" | "/app_stats"
        ) && is_admin
        {
            let stats = crate::database::collect_miniapp_stats(tx, context.now)?;
            let text = crate::telegram_donate::format_miniapp_stats_report(&stats, now);
            let kb = vk_admin_monitor_keyboard();
            return Ok(Some(vec![vk_send_message(peer_id, &text, Some(kb))]));
        }

        if normalized == "счётчики пар" && is_admin {
            if !context.settings.lesson_counters_enabled {
                return Ok(Some(vec![vk_send_message(
                    peer_id,
                    "Счётчики пар выключены в настройках.",
                    Some(vk_admin_main_keyboard()),
                )]));
            }
            let text = "<b>Счётчики пар</b>\n\nРучной подсчёт и правка счётчиков по группам.";
            let kb = vk_admin_counters_keyboard();
            return Ok(Some(vec![vk_send_message(peer_id, text, Some(kb))]));
        }

        if normalized == "пользователи и рассылки" && is_admin {
            let text =
                "<b>Пользователи и рассылки</b>\n\nПоиск пользователей и рассылки сообщений.";
            let kb = vk_admin_people_keyboard();
            return Ok(Some(vec![vk_send_message(peer_id, text, Some(kb))]));
        }

        if normalized == "разослать" && is_admin {
            self.awaiting_admin_json_import.remove(&actor_id);
            self.admin_json_drafts.remove(&actor_id);
            self.awaiting_broadcast.insert(actor_id);
            self.broadcast_drafts.remove(&actor_id);
            let text = "Массовая рассылка\n───────────────────────────\nОтправьте текст сообщения для рассылки одним сообщением.\nПосле отправки текста откроется окно настройки параметров и предпросмотра.\n\nДля отмены используйте кнопку «Отменить».";
            return Ok(Some(vec![vk_send_message(
                peer_id,
                text,
                Some(vk_simple_keyboard(&[&["Отменить"]])),
            )]));
        }

        if self.awaiting_broadcast.contains(&actor_id) {
            if normalized == "отменить" {
                self.awaiting_broadcast.remove(&actor_id);
                self.broadcast_drafts.remove(&actor_id);
                let text =
                    "<b>Пользователи и рассылки</b>\n\nПоиск пользователей и рассылки сообщений.";
                let kb = vk_admin_people_keyboard();
                return Ok(Some(vec![vk_send_message(peer_id, text, Some(kb))]));
            }
            if !text.is_empty() && !text.starts_with('/') {
                self.awaiting_broadcast.remove(&actor_id);
                let draft = self.broadcast_drafts.entry(actor_id).or_default();
                draft.text = text.clone();
                let preview = format_vk_broadcast_preview(
                    &draft.text,
                    &draft.target_platform,
                    &draft.target_audience,
                );
                let kb = vk_broadcast_keyboard(&draft.target_platform, &draft.target_audience);
                return Ok(Some(vec![vk_send_message(peer_id, &preview, Some(kb))]));
            }
        }

        if is_admin && self.broadcast_drafts.contains_key(&actor_id) {
            let platform = match normalized.as_str() {
                "платформа: везде" | "платформа: [x] везде" => {
                    Some("all")
                }
                "платформа: в тг" | "платформа: [x] в тг" => {
                    Some("telegram")
                }
                "платформа: в вк" | "платформа: [x] в вк" => Some("vk"),
                _ => None,
            };
            let audience = match normalized.as_str() {
                "кому: всем" | "кому: [x] всем" | "всем" => Some("all"),
                "кому: студентам" | "кому: [x] студентам" | "студентам" => {
                    Some("students")
                }
                "кому: преподавателям" | "кому: [x] преподавателям" | "преподавателям" => {
                    Some("teachers")
                }
                _ => None,
            };
            if platform.is_some() || audience.is_some() {
                let draft = self.broadcast_drafts.get_mut(&actor_id).unwrap();
                if let Some(platform) = platform {
                    draft.target_platform = platform.into();
                }
                if let Some(audience) = audience {
                    draft.target_audience = audience.into();
                }
                let draft = draft.clone();
                let preview = format_vk_broadcast_preview(
                    &draft.text,
                    &draft.target_platform,
                    &draft.target_audience,
                );
                let kb = vk_broadcast_keyboard(&draft.target_platform, &draft.target_audience);
                return Ok(Some(vec![vk_send_message(peer_id, &preview, Some(kb))]));
            }
            if normalized == "отменить" {
                self.broadcast_drafts.remove(&actor_id);
                let text =
                    "<b>Пользователи и рассылки</b>\n\nПоиск пользователей и рассылки сообщений.";
                let kb = vk_admin_people_keyboard();
                return Ok(Some(vec![vk_send_message(peer_id, text, Some(kb))]));
            }
            if matches!(
                normalized.as_str(),
                "подтвердить" | "подтвердить рассылку" | "отправить" | "отправить везде"
            ) {
                let Some(draft) = self.broadcast_drafts.remove(&actor_id) else {
                    return Ok(Some(vec![vk_send_message(
                        peer_id,
                        "Сначала пришли текст рассылки.",
                        None,
                    )]));
                };
                if draft.text.trim().is_empty() {
                    return Ok(Some(vec![vk_send_message(
                        peer_id,
                        "Сначала пришли текст рассылки.",
                        None,
                    )]));
                }
                let telegram_text = crate::format::escape_html(&draft.text);
                let event_id = format!("vk-broadcast-{}", context.timestamp as u64);
                let broadcast = crate::notification::Broadcast {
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
                let count = crate::notification::enqueue_broadcast_in_transaction(
                    tx,
                    &broadcast,
                    context.timestamp,
                )?;
                crate::broadcast_progress::start(
                    tx,
                    &event_id,
                    "vk",
                    &peer_id.to_string(),
                    None,
                    &draft.target_platform,
                    &draft.target_audience,
                    &draft.text,
                    count,
                    chrono::Local::now(),
                )?;
                // Прогресс покажет отдельный цикл: он отправит сообщение и
                // запомнит его id для редактирования.
                return Ok(Some(Vec::new()));
            }
        }

        if normalized == "служебное" && is_admin {
            let text = "<b>Служебное</b>\n\nВыгрузка и очистка базы данных.";
            let kb = vk_admin_service_keyboard();
            return Ok(Some(vec![vk_send_message(peer_id, text, Some(kb))]));
        }

        if matches!(normalized.as_str(), "скачать бд" | "скачать пары") && is_admin
        {
            let kind = if normalized == "скачать бд" {
                "download_db"
            } else {
                "download_counters"
            };
            crate::admin_tasks::enqueue(tx, kind, "vk", &peer_id.to_string(), context.timestamp)?;
            let text = "Выгрузка поставлена в очередь. Пришлю файл отдельным сообщением.";
            let kb = if kind == "download_db" {
                vk_admin_service_keyboard()
            } else {
                vk_admin_counters_keyboard()
            };
            return Ok(Some(vec![vk_send_message(peer_id, text, Some(kb))]));
        }

        if matches!(normalized.as_str(), "очистить бд" | "/cleandb" | "cleandb") && is_admin
        {
            crate::admin_tasks::enqueue(
                tx,
                "cleandb",
                "vk",
                &peer_id.to_string(),
                context.timestamp,
            )?;
            let text = "Запущена принудительная очистка базы данных...\n\nПосле завершения очистки служебный отчёт будет выслан администраторам.";
            let kb = vk_simple_keyboard(&[&["Назад в админку"]]);
            return Ok(Some(vec![vk_send_message(peer_id, text, Some(kb))]));
        }

        if matches!(normalized.as_str(), "перепарсить" | "сохранить эталон") && is_admin
        {
            let kind = match normalized.as_str() {
                "перепарсить" => "refresh",
                _ => "baseline",
            };
            crate::admin_tasks::enqueue(tx, kind, "vk", &peer_id.to_string(), context.timestamp)?;
            let text = "Задача поставлена в очередь. Пришлю отчёт после выполнения.";
            let kb = vk_admin_schedule_keyboard();
            return Ok(Some(vec![vk_send_message(peer_id, text, Some(kb))]));
        }

        if normalized == "ручной подсчёт" && is_admin {
            let text = "Ручной подсчёт пар\n\nСчитает пары выбранного дня по расписанию для всех групп — так же, как автоподсчёт в 23:20. Уже учтённые группы пропускаются, ничего не задвоится.";
            let kb = vk_counter_sync_keyboard();
            return Ok(Some(vec![vk_send_message(peer_id, text, Some(kb))]));
        }

        if matches!(
            normalized.as_str(),
            "подсчёт за сегодня" | "подсчёт за вчера"
        ) && is_admin
        {
            let kind = if normalized == "подсчёт за сегодня" {
                "counter_sync:today"
            } else {
                "counter_sync:yesterday"
            };
            crate::admin_tasks::enqueue(tx, kind, "vk", &peer_id.to_string(), context.timestamp)?;
            let text = "Задача поставлена в очередь. Пришлю отчёт после выполнения.";
            let kb = vk_admin_counters_keyboard();
            return Ok(Some(vec![vk_send_message(peer_id, text, Some(kb))]));
        }

        // 1. Команды старта / меню
        if matches!(normalized.as_str(), "/start" | "start" | "начать" | "меню") {
            self.awaiting_group.remove(&actor_id);
            self.awaiting_feedback.remove(&actor_id);
            self.settings.reset_user(actor_id);
            self.lesson_drafts.remove(&actor_id);
            self.lesson_delete_drafts.remove(&actor_id);
            self.lesson_delete_one_drafts.remove(&actor_id);
            self.awaiting_import_lessons.remove(&actor_id);
            self.import_lessons_drafts.remove(&actor_id);
            self.users_page.remove(&actor_id);
            self.user_search.remove(&actor_id);
            self.awaiting_user_search.remove(&actor_id);
            if !is_chat {
                self.awaiting_owner_reply = false;
            }
            if user.subscription_key.is_none() {
                return Ok(Some(vec![
                    self.prompt_schedule_subscription(peer_id, is_chat)
                ]));
            } else {
                return Ok(Some(vec![main_menu_screen(
                    tx,
                    peer_id,
                    &user,
                    context.now.date(),
                )]));
            }
        }

        // 1b. Настройка группы/беседы — как Python is_group_setup_command.
        let setup = vk_group_setup_input(&text);
        if setup.is_some() {
            if !is_chat {
                let instructions = "Настройка бота в беседах ВКонтакте\n\nЧтобы получать расписание и уведомления об изменениях в вашей беседe:\n1. Добавьте бота в беседу из сообщества.\n2. Дайте боту доступ к переписке (или сделайте администратором беседы).\n3. В беседе отправьте команду /startgroup или фразы Настройка группы / Группа.\n4. Укажите название вашей учебной группы (например: ИСП-25-1 или МТО-25).";
                return Ok(Some(vec![vk_send_message(peer_id, instructions, None)]));
            }
            if setup == Some("") {
                self.awaiting_chat_group.insert(peer_id, from_id);
                return Ok(Some(vec![vk_send_message(
                    peer_id,
                    "Пришли название учебной группы, например ИСП-25-1. Можно сразу ввести /group_set ИСП-25-1.",
                    None,
                )]));
            }
        }

        // 2. Ожидание группы
        let chat_input = setup.filter(|_| is_chat).or_else(|| {
            (self.awaiting_chat_group.get(&peer_id) == Some(&from_id)
                && is_vk_group_setup_reply(&normalized)
                && !is_schedule_request(&cmd))
            .then_some(text.as_str())
        });
        if let Some(input) = chat_input.or_else(|| {
            (!is_chat
                && self.awaiting_group.contains(&actor_id)
                && !text.is_empty()
                && !text.starts_with('/')
                && !is_schedule_request(&cmd))
            .then_some(text.as_str())
        }) {
            if let Some(target) = crate::telegram_ui::resolve_subscription_with_snapshots(
                input,
                context.groups,
                context.search,
                context.group_snapshots,
            ) {
                crate::database::set_subscription_in_transaction(tx, "vk", actor_id, &target, now)?;
                self.awaiting_group.remove(&actor_id);
                self.awaiting_chat_group.remove(&peer_id);
                if is_chat {
                    crate::database::restore_auto_disabled_chat(tx, "vk", peer_id)?;
                }
                let updated = crate::database::get_user(tx, "vk", actor_id)?.unwrap_or(user);
                return Ok(Some(vec![main_menu_screen(
                    tx,
                    peer_id,
                    &updated,
                    context.now.date(),
                )]));
            } else {
                return Ok(Some(vec![vk_send_message(
                    peer_id,
                    &if is_chat {
                        "Группа не найдена. Проверь название на сайте и повтори /group_set ИСП-25-1 с названием своей группы.".into()
                    } else {
                        group_prompt_with_error(Some(
                            "Группа не найдена. Проверь написание и попробуй еще раз.",
                        ))
                    },
                    None,
                )]));
            }
        }

        // 2b. Настройки, справка, обращения, персонализация, кабинет, подгруппа.
        if !is_chat {
            if let Some(actions) = self.settings.handle(tx, update, &user, context, now)? {
                return Ok(Some(actions));
            }
        }

        if is_admin && text.starts_with("/reply ") {
            if let Some(actions) = handle_admin_reply(tx, peer_id, &text)? {
                return Ok(Some(actions));
            }
        }

        if is_admin {
            if let Some(actions) = self.handle_admin_lessons(
                tx,
                peer_id,
                actor_id,
                &user,
                context,
                now,
                &normalized,
                &text,
            )? {
                return Ok(Some(actions));
            }
            if self.awaiting_user_search.contains(&actor_id)
                || matches!(
                    normalized.as_str(),
                    "пользователи"
                        | "предыдущая страница"
                        | "следующая страница"
                        | "поиск пользователя"
                        | "искать снова"
                        | "все пользователи"
                        | "тестовая рассылка"
                        | "последнее изменение"
                        | "информация по группам"
                        | "статистика по курсам"
                )
            {
                if let Some(actions) =
                    self.handle_vk_people(tx, peer_id, actor_id, context, now, &normalized, &text)?
                {
                    return Ok(Some(actions));
                }
            }
        }

        if normalized == "назад в меню" {
            self.settings.reset_user(actor_id);
            return Ok(Some(vec![main_menu_screen(
                tx,
                peer_id,
                &user,
                context.now.date(),
            )]));
        }

        if normalized == "отписаться от группы" {
            crate::database::clear_user_subscription_in_transaction(tx, "vk", actor_id)?;
            self.settings.reset_user(actor_id);
            self.awaiting_group.insert(actor_id);
            return Ok(Some(vec![vk_send_message(peer_id, group_prompt(), None)]));
        }

        let snapshot = prepared
            .and_then(|prepared| prepared.snapshot.clone())
            .or_else(|| {
                if let (Some(key), Some(title)) = (
                    user.subscription_key.as_deref(),
                    user.subscription_title.as_deref(),
                ) {
                    if key.is_empty() || title.is_empty() {
                        None
                    } else {
                        latest_snapshot(tx, "current", user.schedule_id, Some(key))
                            .ok()
                            .flatten()
                            .map(|row| row.content)
                    }
                } else {
                    None
                }
            });
        let university = crate::subgroups::is_university_group(Some(&user));
        let university_url = university_subscription(&user);

        // 3. Меню расписания по /rasp и кнопке «Расписание».
        if is_schedule_request(&cmd) && !crate::telegram_ui::has_schedule_subscription(Some(&user))
        {
            return Ok(Some(vec![
                self.prompt_schedule_subscription(peer_id, is_chat)
            ]));
        }

        if matches!(cmd.as_str(), "/rasp" | "расписание" | "start:rasp") {
            let mut actions = Vec::new();
            if let Some(sticker) = user
                .custom_sticker_file_id
                .as_deref()
                .and_then(|value| value.parse::<i64>().ok())
            {
                actions.push(BotAction {
                    method: "messages.send".into(),
                    payload: json!({
                        "peer_id": peer_id,
                        "sticker_id": sticker,
                        "random_id": vk_random(&format!("sticker:{peer_id}:{sticker}"))
                    }),
                });
            }
            actions.push(vk_send_message(
                peer_id,
                "Выбери нужный вариант расписания.",
                Some(vk_schedule_keyboard()),
            ));
            return Ok(Some(actions));
        }

        // 3. Быстрые команды расписания
        let cmd = cmd.as_str();

        if matches!(
            cmd,
            "schedule:today" | "расписание на сегодня" | "сегодня" | "расписание сегодня"
        ) {
            let today = context.now.date();
            let screen = crate::telegram_ui::schedule_screen(
                "today",
                snapshot.as_ref(),
                Some(&user),
                today,
                university,
            );
            let kb = vk_schedule_keyboard_for(university_url.then_some(today));
            return Ok(Some(vec![vk_send_message(peer_id, &screen.text, Some(kb))]));
        }

        if matches!(
            cmd,
            "schedule:tomorrow" | "расписание на завтра" | "завтра" | "расписание завтра"
        ) {
            let today = context.now.date();
            let screen = crate::telegram_ui::schedule_screen(
                "tomorrow",
                snapshot.as_ref(),
                Some(&user),
                today,
                university,
            );
            let kb =
                vk_schedule_keyboard_for(university_url.then(|| today + chrono::Duration::days(1)));
            return Ok(Some(vec![vk_send_message(peer_id, &screen.text, Some(kb))]));
        }

        if matches!(
            cmd,
            "schedule:after" | "schedule:day_after" | "расписание на 2 дня" | "послезавтра"
        ) {
            let today = context.now.date();
            let screen = crate::telegram_ui::schedule_screen(
                "day_after",
                snapshot.as_ref(),
                Some(&user),
                today,
                university,
            );
            let kb =
                vk_schedule_keyboard_for(university_url.then(|| today + chrono::Duration::days(2)));
            return Ok(Some(vec![vk_send_message(peer_id, &screen.text, Some(kb))]));
        }

        // Варианты недели для университета: день уже скачан приёмником.
        if let Some(rest) = normalized
            .strip_prefix("числитель на ")
            .or_else(|| normalized.strip_prefix("знаменатель на "))
            .or_else(|| normalized.strip_prefix("актуальное на "))
        {
            let variant = if normalized.starts_with("числитель") {
                Some(1)
            } else if normalized.starts_with("знаменатель") {
                Some(2)
            } else {
                None
            };
            let date = chrono::NaiveDate::parse_from_str(rest.trim(), "%d.%m.%Y").ok();
            let day = date.and_then(|date| {
                let date_iso = date.to_string();
                match variant {
                    Some(variant) => prepared.and_then(|prepared| {
                        prepared
                            .variant_days
                            .get(&VkPrepared::variant_key(&date_iso, variant))
                            .cloned()
                    }),
                    None => snapshot.as_ref().and_then(|snapshot| {
                        snapshot
                            .days
                            .iter()
                            .find(|day| day.date_iso == date_iso)
                            .cloned()
                    }),
                }
            });
            let kb = vk_schedule_keyboard_for(date);
            return Ok(Some(vec![vk_send_message(
                peer_id,
                &match day {
                    Some(day) => {
                        let subgroup = crate::subgroups::personal_subgroup(Some(&user))
                            .and_then(|n| u32::try_from(n).ok());
                        crate::format::format_day(&day, subgroup, false, context.now.date())
                    }
                    None => "Не удалось загрузить вариант расписания. Попробуй позже.".to_string(),
                },
                Some(kb),
            )]));
        }

        if matches!(cmd, "bells" | "расписание звонков" | "звонки") {
            let screens = crate::telegram_ui::bells_screens(university);
            let bells_text = screens
                .into_iter()
                .map(|s| s.text)
                .collect::<Vec<_>>()
                .join("\n\n");
            let kb = if is_chat {
                vk_schedule_keyboard()
            } else {
                vk_main_keyboard(Some(&user))
            };
            return Ok(Some(vec![vk_send_message(peer_id, &bells_text, Some(kb))]));
        }

        if matches!(cmd, "search" | "найти расписание" | "поиск") {
            if is_chat {
                return Ok(Some(vec![vk_send_message(peer_id, "Для поиска расписания отправь /find ИСП-25-1 с названием группы, фамилией преподавателя или номером аудитории.", None)]));
            }
            self.awaiting_group.insert(actor_id);
            let prompt =
                "Введи название группы, фамилию преподавателя или номер кабинета для поиска:";
            return Ok(Some(vec![vk_send_message(peer_id, prompt, None)]));
        }

        if matches!(cmd, "settings" | "/settings" | "настройки") {
            let settings_text = format_vk_settings(&user);
            let kb = vk_settings_keyboard(&user);
            return Ok(Some(vec![vk_send_message(
                peer_id,
                &settings_text,
                Some(kb),
            )]));
        }

        if matches!(cmd, "/app" | "приложение" | "мини-апп") {
            let text = if context.settings.miniapp_url.is_empty() {
                "Мини-приложение недоступно. Расписание можно посмотреть в меню бота.".into()
            } else {
                format!("<b>Mini App расписания</b>\n\nОткрыть веб-приложение расписания можно по ссылке:\n{}", context.settings.miniapp_url)
            };
            let kb = vk_main_keyboard(Some(&user));
            return Ok(Some(vec![vk_send_message(peer_id, &text, Some(kb))]));
        }

        // Если в беседе сообщение не является командой и бот настроен — не спамим в беседу
        if is_chat {
            return Ok(None);
        }

        // В личном чате: если не распознано, возвращаем меню или подсказку
        let mut actions = Vec::new();
        if !is_admin && !is_vk_service_text(&text) && vk_payload_command(message).is_none() {
            actions = self.owner_forward_actions(peer_id, actor_id, message);
        }
        actions.push(main_menu_screen(tx, peer_id, &user, context.now.date()));
        Ok(Some(actions))
    }

    fn prompt_schedule_subscription(&mut self, peer_id: i64, is_chat: bool) -> BotAction {
        if is_chat {
            vk_send_message(peer_id, "У беседы ещё нет подписки на расписание. Администратор может привязать учебную группу командой /group_set ИСП-25-1.", None)
        } else {
            self.awaiting_group.insert(peer_id);
            vk_send_message(
                peer_id,
                &format!(
                    "У тебя ещё нет подписки на расписание.\n\n{}",
                    group_prompt()
                ),
                None,
            )
        }
    }

    fn owner_forward_actions(
        &mut self,
        peer_id: i64,
        actor_id: i64,
        message: &Value,
    ) -> Vec<BotAction> {
        let Some(admin_id) = self.admin_target_id else {
            return Vec::new();
        };
        let text = message.get("text").and_then(Value::as_str);
        let attachments = vk_attachment_labels(message);
        let forwarded = message
            .get("fwd_messages")
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty());
        let has_content = text.is_some_and(|value| !value.trim().is_empty())
            || attachments.is_some()
            || forwarded;
        if !has_content {
            return Vec::new();
        }
        let mut actions = Vec::new();
        if let Some(cmid) = message
            .get("conversation_message_id")
            .and_then(Value::as_i64)
        {
            let forward = serde_json::json!({
                "peer_id": peer_id,
                "conversation_message_ids": [cmid],
                "is_reply": false
            })
            .to_string();
            actions.push(BotAction {
                method: "messages.send".into(),
                payload: serde_json::json!({
                    "peer_id": admin_id,
                    "message": " ",
                    "forward": forward,
                    "random_id": vk_random(&format!("owner-forward:{peer_id}:{cmid}"))
                }),
            });
        }
        let context_lines: Vec<String> = self
            .recent
            .get(&actor_id)
            .map(|bucket| {
                bucket
                    .iter()
                    .enumerate()
                    .map(|(index, line)| format!("{}. {}", index + 1, line))
                    .collect()
            })
            .unwrap_or_default();
        let context = if context_lines.is_empty() {
            "нет предыдущих сообщений".to_string()
        } else {
            context_lines.join("\n")
        };
        let name = format!("Пользователь (ID: {actor_id})");
        let text = format!(
            "Новое сообщение пользователя\n\nОт: {name} (ID: {actor_id})\nВремя: {}\n\nПоследние сообщения:\n{context}\n\nНажми «Ответить», чтобы ответить пользователю.",
            chrono::Local::now().format("%d.%m.%Y %H:%M:%S")
        );
        let keyboard = serde_json::json!({
            "inline": true,
            "buttons": [
                [{"action": {"type": "text", "label": "Ответить"}}],
                [{"action": {"type": "open_link", "label": "Посмотреть профиль", "link": format!("https://vk.com/id{actor_id}")}}]
            ]
        });
        actions.push(vk_send_message(admin_id, &text, Some(keyboard)));
        self.owner_target = Some(actor_id);
        actions
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_admin_lessons(
        &mut self,
        tx: &rusqlite::Transaction<'_>,
        peer_id: i64,
        actor_id: i64,
        user: &UserRecord,
        context: &EngineContext<'_>,
        now: &str,
        normalized: &str,
        text: &str,
    ) -> Result<Option<Vec<BotAction>>, Box<dyn std::error::Error>> {
        let counters_keyboard = vk_admin_counters_keyboard();
        let send = |message: String, keyboard: Value| {
            Some(vec![vk_send_message(peer_id, &message, Some(keyboard))])
        };

        if normalized == "добавить пару" || normalized == "изменить пару" {
            let mode = if normalized == "изменить пару" {
                "edit"
            } else {
                "add"
            };
            let draft = json!({"step": "group", "mode": mode});
            self.lesson_drafts.insert(actor_id, draft.clone());
            return Ok(send(
                crate::telegram_admin::lesson_prompt("group", Some(&draft), None),
                vk_simple_keyboard(&[&["Отменить"]]),
            ));
        }
        if normalized == "удалить пару" {
            let draft = json!({"step": "group"});
            self.lesson_delete_one_drafts
                .insert(actor_id, draft.clone());
            return Ok(send(
                crate::telegram_admin::lesson_delete_one_prompt("group", Some(&draft), None),
                vk_simple_keyboard(&[&["Отменить"]]),
            ));
        }
        if normalized == "удалить пары" {
            let draft = json!({"step": "group"});
            self.lesson_delete_drafts.insert(actor_id, draft.clone());
            return Ok(send(
                crate::telegram_admin::lesson_delete_prompt("group", Some(&draft), None),
                vk_simple_keyboard(&[&["Отменить"]]),
            ));
        }
        if normalized == "импорт пар из json" {
            self.awaiting_import_lessons.insert(actor_id);
            self.import_lessons_drafts.remove(&actor_id);
            let prompt = "Импорт пар из JSON\n\nПришли JSON-текст с groups и subjects. Формат:\n{\"groups\": [{\"group_name\": \"ИСП-25-1\", \"subjects\": [{\"subject\": \"Литература\", \"teacher\": \"Волошина Н. В.\", \"passed\": 10, \"total\": 62}]}]}";
            return Ok(send(prompt.into(), vk_simple_keyboard(&[&["Отменить"]])));
        }

        if let Some(mut draft) = self.lesson_drafts.get(&actor_id).cloned() {
            if normalized == "отменить" {
                self.lesson_drafts.remove(&actor_id);
                return Ok(send("Правка пары отменена.".into(), counters_keyboard));
            }
            let step = draft
                .get("step")
                .and_then(Value::as_str)
                .unwrap_or("group")
                .to_string();
            let value = text.trim();
            match step.as_str() {
                "group" => {
                    let Some((schedule_id, group_name)) = resolve_vk_group(context, value) else {
                        return Ok(send(
                            crate::telegram_admin::lesson_prompt(
                                "group",
                                Some(&draft),
                                Some("Группа не найдена."),
                            ),
                            vk_simple_keyboard(&[&["Отменить"]]),
                        ));
                    };
                    draft["schedule_id"] = json!(schedule_id);
                    draft["group_name"] = json!(group_name);
                    draft["step"] = json!("subject");
                    self.lesson_drafts.insert(actor_id, draft.clone());
                    Ok(send(
                        crate::telegram_admin::lesson_prompt("subject", Some(&draft), None),
                        vk_simple_keyboard(&[&["Отменить"]]),
                    ))
                }
                "subject" => {
                    if value.is_empty() {
                        return Ok(send(
                            crate::telegram_admin::lesson_prompt(
                                "subject",
                                Some(&draft),
                                Some("Дисциплина не может быть пустой."),
                            ),
                            vk_simple_keyboard(&[&["Отменить"]]),
                        ));
                    }
                    draft["subject"] = json!(value);
                    draft["step"] = json!("teacher");
                    self.lesson_drafts.insert(actor_id, draft.clone());
                    Ok(send(
                        crate::telegram_admin::lesson_prompt("teacher", Some(&draft), None),
                        vk_simple_keyboard(&[&["Отменить"]]),
                    ))
                }
                "teacher" => {
                    if value.is_empty() {
                        return Ok(send(
                            crate::telegram_admin::lesson_prompt(
                                "teacher",
                                Some(&draft),
                                Some("Преподаватель не может быть пустым."),
                            ),
                            vk_simple_keyboard(&[&["Отменить"]]),
                        ));
                    }
                    draft["teacher"] = json!(value);
                    draft["step"] = json!("passed");
                    self.lesson_drafts.insert(actor_id, draft.clone());
                    Ok(send(
                        crate::telegram_admin::lesson_prompt("passed", Some(&draft), None),
                        vk_simple_keyboard(&[&["Пропустить"], &["Отменить"]]),
                    ))
                }
                "passed" => {
                    if value.to_lowercase() == "пропустить" {
                        draft["passed"] = json!(0);
                        draft["step"] = json!("total");
                        self.lesson_drafts.insert(actor_id, draft.clone());
                        return Ok(send(
                            crate::telegram_admin::lesson_prompt("total", Some(&draft), None),
                            vk_simple_keyboard(&[&["Отменить"]]),
                        ));
                    }
                    let Ok(number) = value.parse::<i64>() else {
                        return Ok(send(
                            crate::telegram_admin::lesson_prompt(
                                "passed",
                                Some(&draft),
                                Some("Нужно число."),
                            ),
                            vk_simple_keyboard(&[&["Пропустить"], &["Отменить"]]),
                        ));
                    };
                    draft["passed"] = json!(number.max(0));
                    draft["step"] = json!("total");
                    self.lesson_drafts.insert(actor_id, draft.clone());
                    Ok(send(
                        crate::telegram_admin::lesson_prompt("total", Some(&draft), None),
                        vk_simple_keyboard(&[&["Отменить"]]),
                    ))
                }
                "total" => {
                    let Ok(number) = value.parse::<i64>() else {
                        return Ok(send(
                            crate::telegram_admin::lesson_prompt(
                                "total",
                                Some(&draft),
                                Some("Нужно число."),
                            ),
                            vk_simple_keyboard(&[&["Отменить"]]),
                        ));
                    };
                    draft["total"] = json!(number.max(0));
                    draft["step"] = json!("confirm");
                    self.lesson_drafts.insert(actor_id, draft.clone());
                    Ok(send(
                        crate::telegram_admin::lesson_preview(&draft),
                        vk_simple_keyboard(&[&["Подтвердить"], &["Отменить"]]),
                    ))
                }
                "confirm" => {
                    if normalized != "подтвердить" {
                        return Ok(send(
                            "Подтверди или отмени добавление.".into(),
                            vk_simple_keyboard(&[&["Подтвердить"], &["Отменить"]]),
                        ));
                    }
                    match self.apply_vk_lesson(tx, actor_id, &draft, context, now) {
                        Ok(message) => Ok(send(message, counters_keyboard)),
                        Err(errors) => {
                            self.lesson_drafts.remove(&actor_id);
                            Ok(send(
                                format!("Ошибка валидации:\n\n{errors}"),
                                counters_keyboard,
                            ))
                        }
                    }
                }
                _ => Ok(None),
            }
        } else if let Some(mut draft) = self.lesson_delete_drafts.get(&actor_id).cloned() {
            if normalized == "отменить" {
                self.lesson_delete_drafts.remove(&actor_id);
                return Ok(send("Удаление отменено.".into(), counters_keyboard));
            }
            let step = draft.get("step").and_then(Value::as_str).unwrap_or("group");
            if step == "group" {
                let Some((schedule_id, group_name)) = resolve_vk_group(context, text.trim()) else {
                    return Ok(send(
                        crate::telegram_admin::lesson_delete_prompt(
                            "group",
                            Some(&draft),
                            Some("Группа не найдена."),
                        ),
                        vk_simple_keyboard(&[&["Отменить"]]),
                    ));
                };
                draft["schedule_id"] = json!(schedule_id);
                draft["group_name"] = json!(group_name);
                draft["step"] = json!("confirm");
                self.lesson_delete_drafts.insert(actor_id, draft.clone());
                return Ok(send(
                    crate::telegram_admin::lesson_delete_prompt("confirm", Some(&draft), None),
                    vk_simple_keyboard(&[&["Подтвердить"], &["Отменить"]]),
                ));
            }
            if normalized != "подтвердить" {
                return Ok(send(
                    "Подтверди или отмени удаление.".into(),
                    vk_simple_keyboard(&[&["Подтвердить"], &["Отменить"]]),
                ));
            }
            let path = &context.settings.lesson_counters_path;
            let mut payload = crate::lesson_counters::read_config(path)
                .map_err(|error| format!("Не удалось прочитать конфиг: {error}"))?;
            let schedule_id = draft
                .get("schedule_id")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if crate::lesson_config::delete_group(&mut payload, schedule_id) == 0 {
                self.lesson_delete_drafts.remove(&actor_id);
                return Ok(send(
                    "Группа не найдена в конфиге.".into(),
                    counters_keyboard,
                ));
            }
            crate::lesson_counters::save_config(path, &payload)
                .map_err(|error| format!("Не удалось сохранить конфиг: {error}"))?;
            let _ = crate::lesson_counters::sync_config(path, tx, context.groups, now);
            self.lesson_delete_drafts.remove(&actor_id);
            Ok(send("Пары удалены.".into(), counters_keyboard))
        } else if let Some(mut draft) = self.lesson_delete_one_drafts.get(&actor_id).cloned() {
            if normalized == "отменить" {
                self.lesson_delete_one_drafts.remove(&actor_id);
                return Ok(send("Удаление отменено.".into(), counters_keyboard));
            }
            let step = draft
                .get("step")
                .and_then(Value::as_str)
                .unwrap_or("group")
                .to_string();
            match step.as_str() {
                "group" => {
                    let Some((schedule_id, group_name)) = resolve_vk_group(context, text.trim())
                    else {
                        return Ok(send(
                            crate::telegram_admin::lesson_delete_one_prompt(
                                "group",
                                Some(&draft),
                                Some("Группа не найдена."),
                            ),
                            vk_simple_keyboard(&[&["Отменить"]]),
                        ));
                    };
                    draft["schedule_id"] = json!(schedule_id);
                    draft["group_name"] = json!(group_name);
                    draft["step"] = json!("subject");
                    self.lesson_delete_one_drafts
                        .insert(actor_id, draft.clone());
                    Ok(send(
                        crate::telegram_admin::lesson_delete_one_prompt(
                            "subject",
                            Some(&draft),
                            None,
                        ),
                        vk_simple_keyboard(&[&["Отменить"]]),
                    ))
                }
                "subject" => {
                    if text.trim().is_empty() {
                        return Ok(send(
                            crate::telegram_admin::lesson_delete_one_prompt(
                                "subject",
                                Some(&draft),
                                Some("Дисциплина не может быть пустой."),
                            ),
                            vk_simple_keyboard(&[&["Отменить"]]),
                        ));
                    }
                    draft["subject"] = json!(text.trim());
                    draft["step"] = json!("teacher");
                    self.lesson_delete_one_drafts
                        .insert(actor_id, draft.clone());
                    Ok(send(
                        crate::telegram_admin::lesson_delete_one_prompt(
                            "teacher",
                            Some(&draft),
                            None,
                        ),
                        vk_simple_keyboard(&[&["Отменить"]]),
                    ))
                }
                "teacher" => {
                    if text.trim().is_empty() {
                        return Ok(send(
                            crate::telegram_admin::lesson_delete_one_prompt(
                                "teacher",
                                Some(&draft),
                                Some("Преподаватель не может быть пустым."),
                            ),
                            vk_simple_keyboard(&[&["Отменить"]]),
                        ));
                    }
                    draft["teacher"] = json!(text.trim());
                    draft["step"] = json!("confirm");
                    self.lesson_delete_one_drafts
                        .insert(actor_id, draft.clone());
                    Ok(send(
                        crate::telegram_admin::lesson_delete_one_prompt(
                            "confirm",
                            Some(&draft),
                            None,
                        ),
                        vk_simple_keyboard(&[&["Подтвердить"], &["Отменить"]]),
                    ))
                }
                "confirm" => {
                    if normalized != "подтвердить" {
                        return Ok(send(
                            "Подтверди или отмени удаление.".into(),
                            vk_simple_keyboard(&[&["Подтвердить"], &["Отменить"]]),
                        ));
                    }
                    let path = &context.settings.lesson_counters_path;
                    let mut payload = crate::lesson_counters::read_config(path)
                        .map_err(|error| format!("Не удалось прочитать конфиг: {error}"))?;
                    let schedule_id = draft
                        .get("schedule_id")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let subject = draft.get("subject").and_then(Value::as_str).unwrap_or("");
                    let teacher = draft.get("teacher").and_then(Value::as_str).unwrap_or("");
                    if crate::lesson_config::delete_subject(
                        &mut payload,
                        schedule_id,
                        subject,
                        teacher,
                    ) == 0
                    {
                        self.lesson_delete_one_drafts.remove(&actor_id);
                        return Ok(send("Пара не найдена в конфиге.".into(), counters_keyboard));
                    }
                    crate::lesson_counters::save_config(path, &payload)
                        .map_err(|error| format!("Не удалось сохранить конфиг: {error}"))?;
                    let _ = crate::lesson_counters::sync_config(path, tx, context.groups, now);
                    self.lesson_delete_one_drafts.remove(&actor_id);
                    Ok(send("Пара удалена.".into(), counters_keyboard))
                }
                _ => Ok(None),
            }
        } else if let Some(groups) = self.import_lessons_drafts.get(&actor_id).cloned() {
            if normalized == "отменить" {
                self.import_lessons_drafts.remove(&actor_id);
                return Ok(send("Импорт отменен.".into(), counters_keyboard));
            }
            if normalized == "подтвердить импорт" {
                let path = &context.settings.lesson_counters_path;
                let mut payload = crate::lesson_counters::read_config(path)
                    .map_err(|error| format!("Не удалось прочитать конфиг: {error}"))?;
                let (group_count, subject_count) =
                    crate::lesson_config::apply_import(&mut payload, &groups, context.groups);
                crate::lesson_counters::save_config(path, &payload)
                    .map_err(|error| format!("Не удалось сохранить конфиг: {error}"))?;
                let _ = crate::lesson_counters::sync_config(path, tx, context.groups, now);
                self.import_lessons_drafts.remove(&actor_id);
                return Ok(send(
                    format!("Импорт завершен: {group_count} групп, {subject_count} пар."),
                    counters_keyboard,
                ));
            }
            Ok(None)
        } else if self.awaiting_import_lessons.contains(&actor_id) {
            if normalized == "отменить" {
                self.awaiting_import_lessons.remove(&actor_id);
                return Ok(send("Импорт отменен.".into(), counters_keyboard));
            }
            match crate::lesson_config::parse_import(text) {
                Ok(parsed) => {
                    self.awaiting_import_lessons.remove(&actor_id);
                    let (preview, _, _) =
                        crate::lesson_config::format_import_preview(&parsed, context.groups, false);
                    self.import_lessons_drafts.insert(actor_id, parsed);
                    Ok(send(
                        preview,
                        vk_simple_keyboard(&[&["Подтвердить импорт"], &["Отменить"]]),
                    ))
                }
                Err(error) => Ok(send(
                    format!(
                        "Ошибка обработки JSON:\n{error}\n\nПроверь формат и отправь повторно."
                    ),
                    vk_simple_keyboard(&[&["Отменить"]]),
                )),
            }
        } else {
            let _ = user;
            Ok(None)
        }
    }

    fn apply_vk_lesson(
        &mut self,
        tx: &rusqlite::Transaction<'_>,
        actor_id: i64,
        draft: &Value,
        context: &EngineContext<'_>,
        now: &str,
    ) -> Result<String, String> {
        let path = &context.settings.lesson_counters_path;
        let mut payload = crate::lesson_counters::read_config(path).map_err(|e| e.to_string())?;
        let input = crate::lesson_config::SubjectInput {
            schedule_id: draft
                .get("schedule_id")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            group_name: draft
                .get("group_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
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
        let errors: Vec<String> = crate::lesson_config::validate(&payload)
            .into_iter()
            .filter(|problem| problem.error)
            .map(|problem| problem.message)
            .collect();
        if !errors.is_empty() {
            return Err(errors.join("\n"));
        }
        crate::lesson_counters::save_config(path, &payload)?;
        crate::lesson_counters::sync_config(path, tx, context.groups, now)?;
        self.lesson_drafts.remove(&actor_id);
        let edit = draft.get("mode").and_then(Value::as_str) == Some("edit");
        Ok(if replaced || edit {
            "Пара изменена.".into()
        } else {
            "Пара добавлена.".into()
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_vk_people(
        &mut self,
        tx: &rusqlite::Transaction<'_>,
        peer_id: i64,
        actor_id: i64,
        context: &EngineContext<'_>,
        now: &str,
        normalized: &str,
        text: &str,
    ) -> Result<Option<Vec<BotAction>>, Box<dyn std::error::Error>> {
        let send = |message: String, keyboard: Value| {
            Some(vec![vk_send_message(peer_id, &message, Some(keyboard))])
        };
        if self.awaiting_user_search.contains(&actor_id) {
            if matches!(normalized, "назад в админку") {
                self.awaiting_user_search.remove(&actor_id);
                return Ok(None);
            }
            self.awaiting_user_search.remove(&actor_id);
            let query = text.trim().to_string();
            if query.is_empty() {
                return Ok(send(
                    "Поиск пользователя\n\nПришли запрос одним сообщением.".into(),
                    vk_simple_keyboard(&[&["Отменить"]]),
                ));
            }
            let users = crate::database::list_all_users(tx)?;
            let matches: Vec<&UserRecord> = users
                .iter()
                .filter(|user| vk_user_matches(user, &query))
                .collect();
            if matches.is_empty() {
                return Ok(send(
                    format!("Поиск пользователя\n───────────────────────────\nПо запросу «{query}» ничего не найдено."),
                    vk_simple_keyboard(&[&["Искать снова"], &["Все пользователи"], &["Назад в админку"]]),
                ));
            }
            let owned: Vec<UserRecord> = matches.into_iter().cloned().collect();
            self.user_search.insert(actor_id, (query.clone(), 0));
            return Ok(send(
                vk_users_message(&owned, 0, true),
                vk_users_keyboard(0, vk_total_pages(owned.len()), true),
            ));
        }
        match normalized {
            "пользователи" | "все пользователи" => {
                self.user_search.remove(&actor_id);
                self.users_page.insert(actor_id, 0);
                let users = crate::database::list_all_users(tx)?;
                if users.is_empty() {
                    return Ok(send(
                        "Пользователи бота\n───────────────────────────\nПока никто не зарегистрирован.".into(),
                        vk_simple_keyboard(&[&["Назад в админку"]]),
                    ));
                }
                Ok(send(
                    vk_users_message(&users, 0, false),
                    vk_users_keyboard(0, vk_total_pages(users.len()), false),
                ))
            }
            "поиск пользователя" | "искать снова" => {
                self.awaiting_user_search.insert(actor_id);
                Ok(send(
                    "Поиск пользователя\n\nПришли запрос одним сообщением.\nПоддерживается поиск по айди, @username, имени, фамилии и названию группы.".into(),
                    vk_simple_keyboard(&[&["Отменить"]]),
                ))
            }
            "предыдущая страница" | "следующая страница" => {
                let delta: isize = if normalized == "предыдущая страница" {
                    -1
                } else {
                    1
                };
                if let Some((query, page)) = self.user_search.get(&actor_id).cloned() {
                    let users = crate::database::list_all_users(tx)?;
                    let matches: Vec<&UserRecord> = users
                        .iter()
                        .filter(|user| vk_user_matches(user, &query))
                        .collect();
                    let owned: Vec<UserRecord> = matches.into_iter().cloned().collect();
                    let total = vk_total_pages(owned.len());
                    let page = (page as isize + delta).clamp(0, total as isize - 1) as usize;
                    self.user_search.insert(actor_id, (query, page));
                    return Ok(send(
                        vk_users_message(&owned, page, true),
                        vk_users_keyboard(page, total, true),
                    ));
                }
                let users = crate::database::list_all_users(tx)?;
                let total = vk_total_pages(users.len());
                let page = self.users_page.get(&actor_id).copied().unwrap_or(0);
                let page = (page as isize + delta).clamp(0, total as isize - 1) as usize;
                self.users_page.insert(actor_id, page);
                Ok(send(
                    vk_users_message(&users, page, false),
                    vk_users_keyboard(page, total, false),
                ))
            }
            "тестовая рассылка" => {
                let broadcast = crate::notification::Broadcast {
                    event_id: &format!("vk-test-broadcast-{}", context.timestamp as u64),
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
                Ok(send(
                    format!("Тестовая рассылка\n\nСообщение поставлено в очередь: {count}."),
                    vk_admin_people_keyboard(),
                ))
            }
            "последнее изменение" => {
                let date = context.now.date().format("%Y-%m-%d").to_string();
                let rows = crate::database::daily_change_groups(tx, &date)?;
                let message = crate::telegram_admin::format_daily_change_report(
                    "Последние изменения за сегодня",
                    &rows,
                );
                Ok(send(message, vk_admin_monitor_keyboard()))
            }
            "информация по группам" => {
                let rows = crate::database::group_user_stats(tx)?;
                let message = crate::telegram_admin::format_group_user_stats(&rows);
                Ok(send(message, vk_admin_monitor_keyboard()))
            }
            "статистика по курсам" => {
                let report = crate::course_stats::collect(tx, context.now.date())?;
                let message = crate::course_stats::format_report(&report, false);
                let _ = now;
                Ok(send(message, vk_admin_monitor_keyboard()))
            }
            _ => Ok(None),
        }
    }

    fn handle_message_event(
        &mut self,
        tx: &rusqlite::Transaction<'_>,
        update: &Value,
        context: &EngineContext<'_>,
        now: &str,
    ) -> Result<Option<Vec<BotAction>>, Box<dyn std::error::Error>> {
        let object = update.get("object").and_then(Value::as_object);
        let Some(object) = object else {
            return Ok(None);
        };

        let user_id = object.get("user_id").and_then(Value::as_i64).unwrap_or(0);
        let peer_id = object.get("peer_id").and_then(Value::as_i64).unwrap_or(0);
        let event_id = object.get("event_id").and_then(Value::as_str).unwrap_or("");
        let payload = object.get("payload");

        let cmd_owned: String = match payload {
            Some(Value::Object(map)) => map
                .get("cmd")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            Some(Value::String(s)) => {
                if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(s) {
                    map.get("cmd")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string()
                } else {
                    s.clone()
                }
            }
            _ => String::new(),
        };
        let cmd = cmd_owned.as_str();

        let is_chat = peer_id >= VK_CHAT_PEER_THRESHOLD;
        if is_chat && cmd != "menu:main" {
            return Ok(Some(vec![vk_event_answer(
                event_id,
                user_id,
                peer_id,
                Some("Настройки беседы доступны через /group_status."),
            )]));
        }
        let actor_id = if is_chat { peer_id } else { user_id };
        let existing = get_user(tx, "vk", actor_id)?;
        let mut user = existing.unwrap_or_else(|| UserRecord {
            platform: "vk".into(),
            user_id: actor_id,
            username: None,
            full_name: None,
            subscription_type: None,
            subscription_key: None,
            subscription_title: None,
            subscription_url: None,
            audience_subscription_key: None,
            audience_subscription_title: None,
            audience_subscription_url: None,
            group_name: None,
            schedule_id: None,
            is_admin: false,
            is_editor: false,
            homework_notifications_enabled: true,
            delivery_disabled_auto: false,
            created_at: now.into(),
            last_seen_at: now.into(),
            custom_sticker_file_id: None,
            university_subgroup: None,
        });

        if cmd == "settings:toggle_notifications" {
            let new_val = !user.homework_notifications_enabled;
            crate::database::set_notifications_enabled_in_transaction(
                tx, "vk", user_id, new_val, now,
            )?;
            user.homework_notifications_enabled = new_val;
            let answer_text = if new_val {
                "Уведомления включены"
            } else {
                "Уведомления выключены"
            };
            let actions = vec![
                vk_event_answer(event_id, user_id, peer_id, Some(answer_text)),
                vk_send_message(
                    peer_id,
                    &format_vk_settings(&user),
                    Some(vk_settings_keyboard(&user)),
                ),
            ];
            return Ok(Some(actions));
        }

        if cmd == "settings:subgroup_toggle" {
            let next_subgroup = match user.university_subgroup {
                None => Some(1),
                Some(1) => Some(2),
                _ => None,
            };
            tx.execute(
                "UPDATE users SET university_subgroup=? WHERE platform='vk' AND user_id=?",
                rusqlite::params![next_subgroup, user_id],
            )?;
            user.university_subgroup = next_subgroup;
            let label = match next_subgroup {
                Some(n) => format!("Выбрана {n} подгруппа"),
                None => "Выбраны все подгруппы".to_string(),
            };
            let actions = vec![
                vk_event_answer(event_id, user_id, peer_id, Some(&label)),
                vk_send_message(
                    peer_id,
                    &format_vk_settings(&user),
                    Some(vk_settings_keyboard(&user)),
                ),
            ];
            return Ok(Some(actions));
        }

        if cmd == "menu:main" {
            let actions = vec![
                vk_event_answer(event_id, user_id, peer_id, None),
                if is_chat && !crate::telegram_ui::has_schedule_subscription(Some(&user)) {
                    self.prompt_schedule_subscription(peer_id, true)
                } else {
                    main_menu_screen(tx, peer_id, &user, context.now.date())
                },
            ];
            return Ok(Some(actions));
        }

        Ok(Some(vec![vk_event_answer(
            event_id, user_id, peer_id, None,
        )]))
    }
}

pub(crate) fn vk_message(update: &Value) -> Option<&Value> {
    let object = update.get("object")?;
    Some(
        object
            .get("message")
            .filter(|message| message.is_object())
            .unwrap_or(object),
    )
}

pub(crate) fn vk_normalized_text(message: &Value) -> String {
    strip_vk_mention(
        message
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim(),
    )
    .to_lowercase()
}

pub(crate) fn vk_payload_command(message: &Value) -> Option<String> {
    let payload = message.get("payload")?;
    if let Some(raw) = payload.as_str() {
        return Some(
            serde_json::from_str::<Value>(raw)
                .ok()?
                .get("cmd")?
                .as_str()?
                .to_lowercase(),
        );
    }
    Some(payload.get("cmd")?.as_str()?.to_lowercase())
}

pub(crate) fn vk_group_setup_input(text: &str) -> Option<&str> {
    let (command, args) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    if matches!(
        command.to_ascii_lowercase().as_str(),
        "/group_set" | "/startgroup" | "/group"
    ) {
        return Some(args.trim());
    }
    let folded = text.to_lowercase();
    for alias in [
        "startgroup",
        "group",
        "настройка группы",
        "настройки группы",
        "настроить группу",
        "группа",
    ] {
        if let Some(rest) = folded.strip_prefix(alias) {
            if rest.is_empty() || rest.starts_with([' ', ':', '-']) {
                return Some(
                    text.get(alias.len()..)?
                        .trim_start_matches([' ', ':', '-'])
                        .trim(),
                );
            }
        }
    }
    None
}

fn is_schedule_request(cmd: &str) -> bool {
    matches!(
        cmd,
        "/rasp"
            | "расписание"
            | "start:rasp"
            | "schedule:today"
            | "schedule:tomorrow"
            | "schedule:after"
            | "schedule:day_after"
            | "расписание на сегодня"
            | "расписание сегодня"
            | "сегодня"
            | "расписание на завтра"
            | "расписание завтра"
            | "завтра"
            | "расписание на 2 дня"
            | "послезавтра"
    ) || ["числитель на ", "знаменатель на ", "актуальное на "]
        .iter()
        .any(|prefix| cmd.starts_with(prefix))
}

pub(crate) fn is_vk_group_setup_reply(text: &str) -> bool {
    !text.is_empty()
        && !text.starts_with('/')
        && !is_schedule_request(text)
        && !matches!(
            text,
            "назад в меню" | "найти расписание" | "поиск" | "звонки" | "расписание звонков"
        )
}

fn is_vk_service_text(text: &str) -> bool {
    text.trim_start().starts_with('/')
}

pub(crate) fn strip_vk_mention(text: &str) -> String {
    if let Some(rest) = text.strip_prefix('[') {
        if let Some((_, after_bracket)) = rest.split_once(']') {
            return after_bracket.trim().to_string();
        }
    }
    text.to_string()
}

fn university_subscription(user: &UserRecord) -> bool {
    user.schedule_id.is_some_and(|id| id < 0)
        || user
            .subscription_url
            .as_deref()
            .and_then(crate::sources::university_kind)
            .is_some()
}

fn format_vk_main_menu(
    user: &UserRecord,
    snapshot: Option<&crate::ScheduleSnapshot>,
    today: chrono::NaiveDate,
) -> String {
    let caption = crate::subscription::subscription_caption(
        user.subscription_type.as_deref(),
        user.subscription_title.as_deref(),
        user.audience_subscription_title.as_deref(),
    )
    .unwrap_or_else(|| "Подписка пока не выбрана.".into());
    let mut lines = vec![
        "Привет! Я бот расписания колледжа и университета".to_string(),
        String::new(),
        caption,
    ];
    if university_subscription(user) {
        let week = crate::telegram_ui::snapshot_current_week(snapshot, today);
        lines.push(format!("Учимся по: {}", crate::format::week_name(week)));
        if crate::subgroups::is_university_group(Some(user)) {
            let subgroup = crate::subgroups::personal_subgroup(Some(user))
                .map(|value| value.to_string())
                .unwrap_or_else(|| "все".into());
            lines.push(format!("Подгруппа: {subgroup}"));
        }
    }
    lines.push(String::new());
    lines.push("Используй кнопки ниже для расписания.".into());
    if user.is_admin {
        lines.push("Кнопка «Админка» доступна тебе как администратору.".into());
    }
    lines.join("\n")
}

/// Главное меню: снимок подписки нужен только для строки «Учимся по».
fn main_menu_screen(
    conn: &rusqlite::Connection,
    peer_id: i64,
    user: &UserRecord,
    today: chrono::NaiveDate,
) -> BotAction {
    let snapshot = crate::database::latest_snapshot(
        conn,
        "current",
        user.schedule_id,
        user.subscription_key.as_deref(),
    )
    .ok()
    .flatten()
    .map(|row| row.content);
    let text = format_vk_main_menu(user, snapshot.as_ref(), today);
    let keyboard = if peer_id >= VK_CHAT_PEER_THRESHOLD {
        vk_simple_keyboard(&[&["Расписание"], &["Настройки"]])
    } else {
        vk_main_keyboard(Some(user))
    };
    vk_send_message(peer_id, &text, Some(keyboard))
}

fn vk_chat_status(user: &UserRecord) -> String {
    let mut status = format_vk_settings(user);
    if user.delivery_disabled_auto {
        status
            .push_str("\nДоставка отключена после ошибки. Чтобы восстановить, повтори /group_set.");
    }
    status.push_str("\n\n/group_set ИСП-25-1 - привязать расписание\n/group_clear - очистить подписку\nВключить уведомления\nОтключить уведомления");
    status
}
fn format_vk_settings(user: &UserRecord) -> String {
    let caption = crate::subscription::subscription_caption(
        user.subscription_type.as_deref(),
        user.subscription_title.as_deref(),
        user.audience_subscription_title.as_deref(),
    )
    .unwrap_or_else(|| "Подписка: не выбрана".into());
    let notifs = if user.homework_notifications_enabled {
        "включены"
    } else {
        "выключены"
    };
    format!("Дополнительно\n\n{caption}\nУведомления: {notifs}")
}

fn vk_total_pages(count: usize) -> usize {
    count.div_ceil(20).max(1)
}

fn vk_user_matches(user: &UserRecord, query: &str) -> bool {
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
        &user.user_id.to_string(),
    ]
    .iter()
    .any(|value| value.to_lowercase().contains(&query))
}

fn vk_user_line(user: &UserRecord) -> String {
    let platform = if user.platform == "telegram" {
        "tg"
    } else {
        user.platform.as_str()
    };
    let name = user.full_name.as_deref().unwrap_or("Без имени");
    let nick = if user.platform == "vk" {
        user.full_name.clone().unwrap_or_else(|| "-".into())
    } else {
        user.username
            .as_deref()
            .filter(|name| !name.is_empty())
            .map(|name| format!("@{name}"))
            .or_else(|| user.full_name.clone())
            .unwrap_or_else(|| "-".into())
    };
    let group = user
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
    let link = if user.platform == "vk" {
        format!("https://vk.com/id{}", user.user_id)
    } else if let Some(username) = user.username.as_deref().filter(|name| !name.is_empty()) {
        format!("https://t.me/{username}")
    } else {
        format!("tg://user?id={}", user.user_id)
    };
    format!(
        "• [{platform}] {name} | {nick} | {} | {group}{role_suffix}\n  {link}",
        user.user_id
    )
}

fn vk_users_message(users: &[UserRecord], page: usize, search_results: bool) -> String {
    let total_pages = vk_total_pages(users.len());
    let start = page * 20;
    let end = (start + 20).min(users.len());
    let mut lines = vec![
        if search_results {
            "Результаты поиска".to_string()
        } else {
            "Пользователи бота".to_string()
        },
        "───────────────────────────".into(),
        "Формат: [платформа] Имя | Ник/ФИ | ID | Группа (роли)".into(),
        format!(
            "Страница {}/{} (всего: {}).",
            page + 1,
            total_pages,
            users.len()
        ),
        "───────────────────────────".into(),
    ];
    lines.extend(users[start..end].iter().map(vk_user_line));
    lines.join("\n")
}

fn vk_users_keyboard(page: usize, total_pages: usize, search_results: bool) -> Value {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut nav = Vec::new();
    if page > 0 {
        nav.push("Предыдущая страница".to_string());
    }
    if page + 1 < total_pages {
        nav.push("Следующая страница".to_string());
    }
    if !nav.is_empty() {
        rows.push(nav);
    }
    if search_results {
        rows.push(vec!["Искать снова".into()]);
        rows.push(vec!["Все пользователи".into()]);
    } else {
        rows.push(vec!["Поиск пользователя".into()]);
    }
    rows.push(vec!["Назад в админку".into()]);
    crate::vk_engine::vk_text_keyboard_pub(&rows)
}

fn vk_attachment_labels(message: &Value) -> Option<String> {
    let mut labels = Vec::new();
    for attachment in message
        .get("attachments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let kind = attachment
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("вложение");
        labels.push(kind.to_string());
    }
    if message
        .get("fwd_messages")
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty())
    {
        labels.push("пересланное".into());
    }
    if labels.is_empty() {
        None
    } else {
        Some(labels.join(", "))
    }
}

fn vk_message_preview(text: Option<&str>, attachment: Option<&str>) -> String {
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

fn vk_random(value: &str) -> i64 {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(value.as_bytes());
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    i64::from_le_bytes(bytes).abs().max(1)
}

fn nth_token_rest(text: &str, count: usize) -> String {
    let mut rest = text;
    let mut tokens = text.split_whitespace();
    for _ in 0..count {
        let Some(token) = tokens.next() else {
            return String::new();
        };
        if let Some(position) = rest.find(token) {
            rest = &rest[position + token.len()..];
        }
    }
    rest.trim_start().to_string()
}

/// `/reply tg|vk <id> <текст>`, `/reply <id_обращения> <текст>` или
/// `/reply <id> <текст>` — как в Python-боте.
fn handle_admin_reply(
    tx: &rusqlite::Transaction<'_>,
    peer_id: i64,
    text: &str,
) -> Result<Option<Vec<BotAction>>, Box<dyn std::error::Error>> {
    let rest = text.trim_start_matches("/reply ");
    let tokens: Vec<&str> = rest.split_whitespace().collect();
    if tokens.len() < 2 {
        return Ok(None);
    }
    let first = tokens[0].trim_start_matches('#');
    let mut target_platform = "vk";
    let mut target_user_id: Option<i64> = None;
    let mut feedback_id: Option<i64> = None;
    let reply_text;
    match first.to_lowercase().as_str() {
        "tg" | "telegram" => {
            target_platform = "telegram";
            target_user_id = tokens[1].parse::<i64>().ok();
            reply_text = nth_token_rest(text, 3);
        }
        "vk" => {
            target_user_id = tokens[1].parse::<i64>().ok();
            reply_text = nth_token_rest(text, 3);
        }
        other if other.chars().all(|c| c.is_ascii_digit()) => {
            feedback_id = other.parse::<i64>().ok();
            reply_text = nth_token_rest(text, 2);
            if let Some(feedback_id) = feedback_id {
                if let Some(feedback) = crate::database::get_feedback_message(tx, feedback_id)? {
                    target_platform = if feedback.platform == "telegram" {
                        "telegram"
                    } else {
                        "vk"
                    };
                    target_user_id = Some(feedback.user_id);
                }
            }
        }
        _ => {
            target_user_id = first.parse::<i64>().ok();
            reply_text = nth_token_rest(text, 2);
        }
    }
    let (Some(target_user_id), false) = (target_user_id, reply_text.is_empty()) else {
        return Ok(Some(vec![vk_send_message(
            peer_id,
            "Использование: /reply tg|vk <id> <текст ответа> или /reply <id обращения> <текст ответа>.",
            None,
        )]));
    };
    let mut actions = Vec::new();
    if target_platform == "telegram" {
        actions.push(BotAction {
            method: "sendMessage".into(),
            payload: json!({
                "chat_id": target_user_id,
                "text": format!(
                    "<b>Ответ от администратора:</b>\n\n{}",
                    crate::format::escape_html(&reply_text)
                ),
                "parse_mode": "HTML"
            }),
        });
    } else {
        actions.push(vk_send_message(
            target_user_id,
            &format!("Ответ от администратора:\n\n{reply_text}"),
            None,
        ));
    }
    let feedback = match feedback_id {
        Some(id) => Some(id),
        None => crate::database::get_latest_open_feedback(tx, target_platform, target_user_id)?
            .map(|row| row.id),
    };
    if let Some(id) = feedback {
        let _ = crate::database::answer_feedback_message(
            tx,
            id,
            &reply_text,
            &chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
        );
    }
    actions.push(vk_send_message(
        peer_id,
        &format!("Ответ успешно отправлен пользователю {target_user_id} ({target_platform})!"),
        None,
    ));
    Ok(Some(actions))
}

fn resolve_vk_group(context: &EngineContext<'_>, text: &str) -> Option<(i64, String)> {
    if let Ok(schedule_id) = text.trim().parse::<i64>() {
        let name = context
            .groups
            .by_id(schedule_id)
            .map(|group| group.group_name.clone())
            .unwrap_or_else(|| schedule_id.to_string());
        return Some((schedule_id, name));
    }
    let group = context.groups.find(text.trim())?;
    Some((group.schedule_id?, group.group_name.clone()))
}

fn group_prompt() -> &'static str {
    "Укажи свою группу\n\nНапиши её как на сайте: например, ИСП-25-1 или ТЭ/ПТ-26д.\nНапример: ИСП-25-1\n\nРегистр не важен."
}

fn group_prompt_with_error(error: Option<&str>) -> String {
    let mut text = group_prompt().to_string();
    if let Some(error) = error {
        text.push_str("\n\n");
        text.push_str(error);
    }
    text
}

/// Главное меню: «Расписание», подгруппа или кабинет, «Дополнительно» и
/// «Админка» для администратора — как в Python.
pub fn vk_main_keyboard_for(user: &UserRecord) -> Value {
    vk_main_keyboard(Some(user))
}

pub fn vk_main_keyboard(user: Option<&UserRecord>) -> Value {
    let mut rows: Vec<Vec<Value>> = vec![vec![text_button("Расписание", "primary")]];
    if let Some(user) = user {
        if crate::subgroups::is_university_group(Some(user)) {
            let label = match crate::subgroups::personal_subgroup(Some(user)) {
                Some(number) => format!("Подгруппа: {number}"),
                None => "Выбрать подгруппу".to_string(),
            };
            rows.push(vec![text_button(&label, "secondary")]);
        } else if user.subscription_type.as_deref() == Some("teacher") {
            let label = if user
                .audience_subscription_key
                .as_ref()
                .is_some_and(|value| !value.is_empty())
            {
                "Изменить кабинет"
            } else {
                "Подписаться на кабинет"
            };
            rows.push(vec![text_button(label, "secondary")]);
        }
    }
    rows.push(vec![text_button("Дополнительно", "secondary")]);
    if user.is_some_and(|user| user.is_admin) {
        rows.push(vec![text_button("Админка", "negative")]);
    }
    json!({"one_time": false, "inline": false, "buttons": rows})
}

fn text_button(label: &str, color: &str) -> Value {
    json!({"action": {"type": "text", "label": label}, "color": color})
}

/// Меню расписания: те же кнопки, что в Python `schedule_keyboard()`.
pub fn vk_schedule_keyboard() -> Value {
    vk_schedule_keyboard_for(None)
}

pub fn vk_schedule_keyboard_for(date: Option<chrono::NaiveDate>) -> Value {
    let mut rows: Vec<Vec<String>> = Vec::new();
    if let Some(date) = date {
        let label = date.format("%d.%m.%Y").to_string();
        rows.push(vec![
            format!("Числитель на {label}"),
            format!("Знаменатель на {label}"),
        ]);
        rows.push(vec![format!("Актуальное на {label}")]);
    }
    rows.extend([
        vec!["Расписание на сегодня".to_string()],
        vec!["Расписание на завтра".to_string()],
        vec!["Расписание на 2 дня".to_string()],
        vec!["Расписание звонков".to_string()],
        vec!["Найти расписание".to_string()],
        vec!["Назад в меню".to_string()],
    ]);
    vk_text_keyboard_pub(&rows)
}

pub fn vk_settings_keyboard(user: &UserRecord) -> Value {
    let notif_label = if user.homework_notifications_enabled {
        "Отключить уведомления"
    } else {
        "Включить уведомления"
    };
    let subgroup_label = match user.university_subgroup {
        Some(1) => "Подгруппа: 1",
        Some(2) => "Подгруппа: 2",
        _ => "Выбрать подгруппу",
    };

    json!({
        "one_time": false,
        "inline": true,
        "buttons": [
            [
                {"action": {"type": "callback", "label": notif_label, "payload": "{\"cmd\": \"settings:toggle_notifications\"}"}, "color": "secondary"}
            ],
            [
                {"action": {"type": "callback", "label": subgroup_label, "payload": "{\"cmd\": \"settings:subgroup_toggle\"}"}, "color": "secondary"}
            ],
            [
                {"action": {"type": "callback", "label": "Назад в меню", "payload": "{\"cmd\": \"menu:main\"}"}, "color": "primary"}
            ]
        ]
    })
}

pub fn vk_send_message(peer_id: i64, text: &str, keyboard: Option<Value>) -> BotAction {
    // VK не понимает HTML-разметку Telegram: отправляем очищенный текст.
    let text = crate::format::html_to_plain(text);
    let digest = Sha256::digest(format!("{peer_id}:{text}").as_bytes());
    let mut num_bytes = [0u8; 8];
    num_bytes.copy_from_slice(&digest[..8]);
    let random_id = i64::from_le_bytes(num_bytes).abs();

    let mut payload = json!({
        "peer_id": peer_id,
        "message": text,
        "random_id": random_id,
    });
    if let Some(kb) = keyboard {
        payload["keyboard"] = Value::String(kb.to_string());
    }
    BotAction {
        method: "messages.send".into(),
        payload,
    }
}

pub fn vk_event_answer(
    event_id: &str,
    user_id: i64,
    peer_id: i64,
    text: Option<&str>,
) -> BotAction {
    let mut payload = json!({
        "event_id": event_id,
        "user_id": user_id,
        "peer_id": peer_id,
    });
    if let Some(t) = text {
        payload["event_data"] =
            Value::String(json!({"type": "show_snackbar", "text": t}).to_string());
    }
    BotAction {
        method: "messages.sendMessageEventAnswer".into(),
        payload,
    }
}

fn format_vk_broadcast_preview(text: &str, plat: &str, aud: &str) -> String {
    let platform = match plat {
        "telegram" => "Telegram",
        "vk" => "ВКонтакте",
        _ => "Глобально (везде)",
    };
    let audience = match aud {
        "students" => "Студентам",
        "teachers" => "Преподавателям",
        _ => "Всем пользователям",
    };
    [
        "Предпросмотр рассылки".to_string(),
        "───────────────────────────".to_string(),
        "Параметры отправки:".to_string(),
        format!("• Платформа: {platform}."),
        format!("• Аудитория: {audience}."),
        "───────────────────────────".to_string(),
        "Текст сообщения:".to_string(),
        text.to_string(),
    ]
    .join("\n")
}

fn vk_broadcast_keyboard(plat: &str, aud: &str) -> Value {
    let mark = |active: bool, label: &str| {
        if active {
            format!("[x] {label}")
        } else {
            label.to_string()
        }
    };
    let rows: Vec<Vec<String>> = vec![
        vec![
            format!("Платформа: {}", mark(plat == "all", "Везде")),
            format!("Платформа: {}", mark(plat == "telegram", "В ТГ")),
            format!("Платформа: {}", mark(plat == "vk", "В ВК")),
        ],
        vec![
            format!("Кому: {}", mark(aud == "all", "Всем")),
            format!("Кому: {}", mark(aud == "students", "Студентам")),
            format!("Кому: {}", mark(aud == "teachers", "Преподавателям")),
        ],
        vec!["Подтвердить рассылку".to_string()],
        vec!["Отменить".to_string()],
    ];
    let buttons: Vec<Vec<Value>> = rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|label| {
                    let color = if label.contains("Подтвердить") {
                        "positive"
                    } else if label == "Отменить" {
                        "negative"
                    } else {
                        "secondary"
                    };
                    json!({"action": {"type": "text", "label": label}, "color": color})
                })
                .collect()
        })
        .collect();
    json!({"one_time": false, "inline": false, "buttons": buttons})
}

pub fn vk_text_keyboard_pub(rows: &[Vec<String>]) -> Value {
    let buttons: Vec<Vec<Value>> = rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|label| json!({"action": {"type": "text", "label": label}, "color": "secondary"}))
                .collect()
        })
        .collect();
    json!({"one_time": false, "inline": false, "buttons": buttons})
}

pub fn vk_simple_keyboard(rows: &[&[&str]]) -> Value {
    let buttons: Vec<Vec<Value>> = rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|label| {
                    let color = match *label {
                        "Отменить" | "Закрыть админку" => "negative",
                        "Подтвердить и разослать" => "positive",
                        _ => "secondary",
                    };
                    json!({
                        "action": {
                            "type": "text",
                            "label": *label,
                        },
                        "color": color
                    })
                })
                .collect()
        })
        .collect();
    json!({
        "one_time": false,
        "inline": false,
        "buttons": buttons
    })
}

pub fn vk_admin_main_keyboard() -> Value {
    vk_simple_keyboard(&[
        &["Мониторинг", "Расписание и OCR"],
        &["Счётчики пар", "Пользователи и рассылки"],
        &["Служебное"],
        &["Закрыть админку"],
    ])
}

pub fn vk_admin_schedule_keyboard() -> Value {
    vk_simple_keyboard(&[
        &["Перепарсить", "Сохранить эталон"],
        &["Расписание с фото", "Сводное расписание"],
        &["Импорт OCR JSON", "Управление Gemini"],
        &["Назад в админку"],
    ])
}

pub fn vk_admin_status_keyboard() -> Value {
    vk_simple_keyboard(&[&["Ошибки за день"], &["Обновить статус", "Назад в админку"]])
}

pub fn vk_admin_daily_errors_keyboard() -> Value {
    vk_simple_keyboard(&[&["Статус", "Назад в админку"]])
}

pub fn vk_admin_monitor_keyboard() -> Value {
    vk_simple_keyboard(&[
        &["Статус", "Ошибки за день"],
        &["Последнее изменение", "Информация по группам"],
        &["Статистика по курсам", "Статистика Mini App"],
        &["Назад в админку"],
    ])
}

pub fn vk_admin_counters_keyboard() -> Value {
    vk_simple_keyboard(&[
        &["Ручной подсчёт"],
        &["Добавить пару", "Изменить пару"],
        &["Удалить пару", "Удалить пары"],
        &["Импорт пар из JSON", "Скачать пары"],
        &["Назад в админку"],
    ])
}

pub fn vk_counter_sync_keyboard() -> Value {
    vk_simple_keyboard(&[
        &["Подсчёт за сегодня", "Подсчёт за вчера"],
        &["Назад в админку"],
    ])
}

pub fn vk_admin_people_keyboard() -> Value {
    vk_simple_keyboard(&[
        &["Пользователи", "Разослать"],
        &["Тестовая рассылка"],
        &["Назад в админку"],
    ])
}

pub fn vk_admin_service_keyboard() -> Value {
    vk_simple_keyboard(&[&["Скачать БД"], &["Очистить БД"], &["Назад в админку"]])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vk_start_and_subscription_flow() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();

        let settings = crate::config::Settings::from_map(&Default::default()).unwrap();
        let groups =
            crate::group_catalog::GroupCatalog::new(vec![crate::group_catalog::GroupInfo {
                department_id: 1,
                department_code: "it".into(),
                department_name: "Информационные технологии".into(),
                group_name: "ИСП-25-1".into(),
                schedule_id: Some(101),
                url: "http://example.com".into(),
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

        let mut engine = VkEngine::default();

        // 1. /start для нового пользователя
        let start_update = json!({
            "type": "message_new",
            "object": {
                "message": {
                    "peer_id": 12345,
                    "from_id": 12345,
                    "text": "/start"
                }
            }
        });
        let tx = db.transaction().unwrap();
        let actions = engine
            .handle(&tx, &start_update, &context, "2026-11-09T12:00:00")
            .unwrap()
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].method, "messages.send");
        assert!(actions[0].payload["message"]
            .as_str()
            .unwrap()
            .contains("Укажи свою группу"));

        // 2. Ввод группы
        let group_update = json!({
            "type": "message_new",
            "object": {
                "message": {
                    "peer_id": 12345,
                    "from_id": 12345,
                    "text": "ИСП-25-1"
                }
            }
        });
        let tx = db.transaction().unwrap();
        let actions2 = engine
            .handle(&tx, &group_update, &context, "2026-11-09T12:00:00")
            .unwrap()
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(actions2.len(), 1);
        assert!(actions2[0].payload["message"]
            .as_str()
            .unwrap()
            .contains("Привет! Я бот расписания колледжа и университета"));

        let user = get_user(&db, "vk", 12345).unwrap().unwrap();
        assert_eq!(user.subscription_title.as_deref(), Some("ИСП-25-1"));
        assert_eq!(user.schedule_id, Some(101));

        let snap = crate::ScheduleSnapshot {
            group_name: "ИСП-25-1".into(),
            fetched_at: "2026-11-09T12:00:00".into(),
            days: vec![crate::DaySchedule {
                date_label: "сегодня".into(),
                date_iso: "2026-11-09".into(),
                lessons: vec![crate::Lesson {
                    number: 1,
                    subject: "Программирование".into(),
                    teacher: "Иванов И. И.".into(),
                    classroom: "305".into(),
                }],
                week_variant: None,
                current_week_variant: None,
            }],
        };
        crate::database::save_snapshot(
            &mut db,
            &crate::database::SnapshotInput {
                snapshot_type: "current",
                hash: "h",
                snapshot: &snap,
                schedule_id: Some(101),
                group_name: Some("ИСП-25-1"),
                source_type: Some("group"),
                source_key: Some("group:101"),
                source_title: Some("ИСП-25-1"),
                source_url: None,
                archive_origin: None,
                archive_dates: None,
                archive_projected: false,
                timezone: chrono_tz::UTC,
                created_at: "2026-11-09T12:00:00",
            },
        )
        .unwrap();

        // 3. Запрос расписания на сегодня
        let sched_update = json!({
            "type": "message_new",
            "object": {
                "message": {
                    "peer_id": 12345,
                    "from_id": 12345,
                    "text": "Расписание на сегодня"
                }
            }
        });
        let tx = db.transaction().unwrap();
        let actions3 = engine
            .handle(&tx, &sched_update, &context, "2026-11-09T12:00:00")
            .unwrap()
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(actions3.len(), 1);
        assert!(actions3[0].payload["message"]
            .as_str()
            .unwrap()
            .contains("Расписание на сегодня"));

        // 4. Callback-событие переключения уведомлений
        let cb_update = json!({
            "type": "message_event",
            "object": {
                "user_id": 12345,
                "peer_id": 12345,
                "event_id": "ev_1",
                "payload": {"cmd": "settings:toggle_notifications"}
            }
        });
        let tx = db.transaction().unwrap();
        let actions4 = engine
            .handle(&tx, &cb_update, &context, "2026-11-09T12:00:00")
            .unwrap()
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(actions4.len(), 2);
        assert_eq!(actions4[0].method, "messages.sendMessageEventAnswer");
        assert_eq!(actions4[1].method, "messages.send");

        let user_updated = get_user(&db, "vk", 12345).unwrap().unwrap();
        assert!(!user_updated.homework_notifications_enabled);
    }

    #[test]
    fn vk_admin_ocr_json_import_flow() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();

        let mut settings = crate::config::Settings::from_map(&Default::default()).unwrap();
        settings.admin_vk_id = Some(777);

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

        let mut engine = VkEngine::default();

        // 1. Вход в админку через /admin
        let admin_update = json!({
            "type": "message_new",
            "object": {
                "message": {
                    "peer_id": 777,
                    "from_id": 777,
                    "text": "/admin"
                }
            }
        });
        let tx = db.transaction().unwrap();
        let actions = engine
            .handle(&tx, &admin_update, &context, "2026-11-09T12:00:00")
            .unwrap()
            .unwrap();
        tx.commit().unwrap();
        assert!(actions[0].payload["message"]
            .as_str()
            .unwrap()
            .contains("Панель администратора"));

        // 2. Переход в раздел Расписание и OCR
        let sched_sec_update = json!({
            "type": "message_new",
            "object": {
                "message": {
                    "peer_id": 777,
                    "from_id": 777,
                    "text": "Расписание и OCR"
                }
            }
        });
        let tx = db.transaction().unwrap();
        let actions = engine
            .handle(&tx, &sched_sec_update, &context, "2026-11-09T12:00:00")
            .unwrap()
            .unwrap();
        tx.commit().unwrap();
        assert!(actions[0].payload["message"]
            .as_str()
            .unwrap()
            .contains("Расписание и OCR"));

        // 3. Выбор Импорт OCR JSON
        let import_cmd_update = json!({
            "type": "message_new",
            "object": {
                "message": {
                    "peer_id": 777,
                    "from_id": 777,
                    "text": "Импорт OCR JSON"
                }
            }
        });
        let tx = db.transaction().unwrap();
        let actions = engine
            .handle(&tx, &import_cmd_update, &context, "2026-11-09T12:00:00")
            .unwrap()
            .unwrap();
        tx.commit().unwrap();
        assert!(actions[0].payload["message"]
            .as_str()
            .unwrap()
            .contains("Пришли готовый JSON-текст"));
        assert!(engine.awaiting_admin_json_import.contains(&777));

        // 4. Отправка JSON расписания
        let json_body = r#"{
            "group_name": "ИСП-25-1",
            "days": [
                {
                    "date_iso": "2026-09-01",
                    "date_label": "Вторник",
                    "lessons": [
                        {"number": 1, "subject": "Программирование на Rust"}
                    ]
                }
            ]
        }"#;
        let send_json_update = json!({
            "type": "message_new",
            "object": {
                "message": {
                    "peer_id": 777,
                    "from_id": 777,
                    "text": json_body
                }
            }
        });
        let tx = db.transaction().unwrap();
        let actions = engine
            .handle(&tx, &send_json_update, &context, "2026-11-09T12:00:00")
            .unwrap()
            .unwrap();
        tx.commit().unwrap();
        assert!(actions[0].payload["message"]
            .as_str()
            .unwrap()
            .contains("Предпросмотр импорта расписания"));
        assert!(actions[0].payload["message"]
            .as_str()
            .unwrap()
            .contains("ИСП-25-1"));
        assert!(!engine.awaiting_admin_json_import.contains(&777));
        assert!(engine.admin_json_drafts.contains_key(&777));

        // 5. Подтверждение и применение
        let confirm_update = json!({
            "type": "message_new",
            "object": {
                "message": {
                    "peer_id": 777,
                    "from_id": 777,
                    "text": "Подтвердить и разослать"
                }
            }
        });
        let tx = db.transaction().unwrap();
        let actions = engine
            .handle(&tx, &confirm_update, &context, "2026-11-09T12:00:00")
            .unwrap()
            .unwrap();
        tx.commit().unwrap();
        assert!(actions[0].payload["message"]
            .as_str()
            .unwrap()
            .contains("Импорт успешно завершён"));

        // Проверяем, что снимок сохранился в БД
        let saved =
            crate::database::latest_snapshot(&db, "current", None, Some("group:ИСП-25-1")).unwrap();
        assert!(saved.is_some());
        let snap = saved.unwrap();
        assert_eq!(snap.content.group_name, "ИСП-25-1");
        assert_eq!(
            snap.content.days[0].lessons[0].subject,
            "Программирование на Rust"
        );
    }

    #[test]
    fn vk_admin_users_search_and_monitor_screens_work() {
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
        settings.admin_vk_id = Some(777);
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
        let mut engine = VkEngine::default();
        let mut say = |text: &str| {
            let update = json!({
                "type": "message_new",
                "object": {"message": {"peer_id": 777, "from_id": 777, "text": text}}
            });
            let tx = db.transaction().unwrap();
            let actions = engine
                .handle(&tx, &update, &context, "2026-11-09T12:00:00")
                .unwrap()
                .unwrap();
            tx.commit().unwrap();
            actions[0].payload["message"].as_str().unwrap().to_string()
        };
        let list = say("Пользователи");
        assert!(list.contains("Пользователи бота"));
        assert!(list.contains("Иван Студент"));
        assert!(say("Поиск пользователя").contains("Пришли запрос"));
        let found = say("иванов");
        assert!(found.contains("Результаты поиска"));
        assert!(found.contains("Иванов И. И."));
        assert!(say("Все пользователи").contains("Пользователи бота"));
        assert!(say("Последнее изменение").contains("изменений расписания пока не было"));
        assert!(say("Статистика по курсам").contains("Статистика по курсам"));
        assert!(say("Информация по группам").contains("Информация по учебным группам"));
    }

    #[test]
    fn vk_university_schedule_uses_prepared_snapshot_and_variant() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();
        crate::admin_tasks::ensure_schema(&db).unwrap();
        db.execute(
            "INSERT INTO users(platform,user_id,subscription_type,subscription_key,subscription_title,group_name,schedule_id,created_at,last_seen_at) VALUES ('vk',555,'group','group:-5','Университет','Университет',-5,'now','now')",
            [],
        )
        .unwrap();
        let settings = crate::config::Settings::from_map(&Default::default()).unwrap();
        let context = EngineContext {
            settings: &settings,
            groups: &crate::group_catalog::GroupCatalog::default(),
            search: &crate::search::SearchCatalog::default(),
            group_snapshots: &[],
            now: chrono::NaiveDate::from_ymd_opt(2026, 12, 10)
                .unwrap()
                .and_hms_opt(12, 0, 0)
                .unwrap(),
            timestamp: 100.0,
        };
        let day = |subject: &str| crate::DaySchedule {
            date_label: "10 декабря".into(),
            date_iso: "2026-12-10".into(),
            week_variant: Some(2),
            current_week_variant: Some(2),
            lessons: vec![crate::Lesson {
                number: 1,
                subject: subject.into(),
                teacher: "Спицына О. И.".into(),
                classroom: "305".into(),
            }],
        };
        let prepared = VkPrepared {
            snapshot: Some(crate::ScheduleSnapshot {
                group_name: "Университет".into(),
                fetched_at: "2026-12-10T10:00:00".into(),
                days: vec![day("Актуальная пара")],
            }),
            variant_days: HashMap::from([(
                VkPrepared::variant_key("2026-12-10", 1),
                day("Числитель пара"),
            )]),
        };
        let mut engine = VkEngine::default();
        let mut say = |text: &str| {
            let update = json!({
                "type": "message_new",
                "object": {"message": {"peer_id": 555, "from_id": 555, "conversation_message_id": 1, "text": text}}
            });
            let tx = db.transaction().unwrap();
            let actions = engine
                .handle_with_prepared(
                    &tx,
                    &update,
                    &context,
                    "2026-12-10T12:00:00",
                    Some(&prepared),
                )
                .unwrap()
                .unwrap();
            tx.commit().unwrap();
            actions
        };
        let today = say("Расписание на сегодня");
        let text = today[0].payload["message"].as_str().unwrap();
        assert!(text.contains("Актуальная пара"), "{text}");
        let keyboard = today[0].payload["keyboard"].as_str().unwrap();
        assert!(keyboard.contains("Числитель на 10.12.2026"), "{keyboard}");
        assert!(keyboard.contains("Актуальное на 10.12.2026"), "{keyboard}");
        let variant = say("Числитель на 10.12.2026");
        let text = variant[0].payload["message"].as_str().unwrap();
        assert!(text.contains("Числитель пара"), "{text}");
        let error = say("Знаменатель на 10.12.2026");
        assert!(error[0].payload["message"]
            .as_str()
            .unwrap()
            .contains("Не удалось загрузить вариант расписания"));
    }

    #[test]
    fn vk_main_and_schedule_menus_match_python() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();
        crate::admin_tasks::ensure_schema(&db).unwrap();
        db.execute(
            "INSERT INTO users(platform,user_id,subscription_type,subscription_key,subscription_title,group_name,schedule_id,created_at,last_seen_at) VALUES ('vk',555,'group','group:101','ИСП-25-1','ИСП-25-1',101,'now','now')",
            [],
        )
        .unwrap();
        let settings = crate::config::Settings::from_map(&Default::default()).unwrap();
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
        let mut engine = VkEngine::default();
        let mut say = |text: &str| {
            let update = json!({
                "type": "message_new",
                "object": {"message": {"peer_id": 555, "from_id": 555, "conversation_message_id": 1, "text": text}}
            });
            let tx = db.transaction().unwrap();
            let actions = engine
                .handle(&tx, &update, &context, "2026-11-09T12:00:00")
                .unwrap()
                .unwrap();
            tx.commit().unwrap();
            actions
        };
        let start = say("/start");
        let text = start[0].payload["message"].as_str().unwrap();
        assert!(text.contains("Привет! Я бот расписания колледжа и университета"));
        assert!(text.contains("Твоя группа: ИСП-25-1"));
        assert!(!text.contains("<b>"));
        let keyboard = start[0].payload["keyboard"].as_str().unwrap();
        assert!(keyboard.contains("\"Расписание\""), "{keyboard}");
        assert!(keyboard.contains("\"Дополнительно\""), "{keyboard}");
        assert!(!keyboard.contains("Расписание на сегодня"), "{keyboard}");
        let menu = say("Расписание");
        assert_eq!(
            menu[0].payload["message"].as_str().unwrap(),
            "Выбери нужный вариант расписания."
        );
        let keyboard = menu[0].payload["keyboard"].as_str().unwrap();
        assert!(keyboard.contains("Расписание на 2 дня"), "{keyboard}");
        assert!(keyboard.contains("Найти расписание"), "{keyboard}");
        assert!(keyboard.contains("Назад в меню"), "{keyboard}");
    }

    #[test]
    fn vk_admin_lesson_wizard_saves_config() {
        let dir = tempfile::tempdir().unwrap();
        let counters = dir.path().join("lesson_counters.json");
        std::fs::write(&counters, r#"{"groups":[]}"#).unwrap();
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();
        crate::admin_tasks::ensure_schema(&db).unwrap();
        let mut settings = crate::config::Settings::from_map(&Default::default()).unwrap();
        settings.admin_vk_id = Some(777);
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
        let context = EngineContext {
            settings: &settings,
            groups: &groups,
            search: &crate::search::SearchCatalog::default(),
            group_snapshots: &[],
            now: chrono::NaiveDate::from_ymd_opt(2026, 11, 9)
                .unwrap()
                .and_hms_opt(12, 0, 0)
                .unwrap(),
            timestamp: 100.0,
        };
        let mut engine = VkEngine::default();
        let mut say = |text: &str| {
            let update = json!({
                "type": "message_new",
                "object": {"message": {"peer_id": 777, "from_id": 777, "text": text}}
            });
            let tx = db.transaction().unwrap();
            let actions = engine
                .handle(&tx, &update, &context, "2026-11-09T12:00:00")
                .unwrap()
                .unwrap();
            tx.commit().unwrap();
            actions[0].payload["message"].as_str().unwrap().to_string()
        };
        assert!(say("Добавить пару").contains("Шаг 1/5"));
        assert!(say("ИСП-25-1").contains("Шаг 2/5"));
        assert!(say("Литература").contains("Шаг 3/5"));
        assert!(say("Волошина Н. В.").contains("Шаг 4/5"));
        assert!(say("Пропустить").contains("Шаг 5/5"));
        assert!(say("62").contains("Проверка данных пары"));
        assert!(say("Подтвердить").contains("Пара добавлена"));
        let data = crate::lesson_counters::read_config(&counters).unwrap();
        assert_eq!(data["groups"][0]["schedule_id"], 600);
        assert_eq!(data["groups"][0]["subjects"][0]["passed"], 0);
        assert_eq!(data["groups"][0]["subjects"][0]["total"], 62);
    }

    #[test]
    fn vk_unhandled_message_is_forwarded_and_owner_can_reply() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();
        crate::admin_tasks::ensure_schema(&db).unwrap();
        db.execute(
            "INSERT INTO users(platform,user_id,subscription_type,subscription_key,subscription_title,group_name,schedule_id,created_at,last_seen_at) VALUES ('vk',555,'group','group:1','ИСП-25-1','ИСП-25-1',1,'now','now')",
            [],
        )
        .unwrap();
        let mut settings = crate::config::Settings::from_map(&Default::default()).unwrap();
        settings.admin_vk_id = Some(777);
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
        let mut engine = VkEngine::default();
        fn say(
            db: &mut rusqlite::Connection,
            engine: &mut VkEngine,
            context: &EngineContext<'_>,
            peer: i64,
            text: &str,
        ) -> Vec<BotAction> {
            let update = json!({
                "type": "message_new",
                "object": {"message": {"peer_id": peer, "from_id": peer, "conversation_message_id": 9, "text": text}}
            });
            let tx = db.transaction().unwrap();
            let actions = engine
                .handle(&tx, &update, context, "2026-11-09T12:00:00")
                .unwrap()
                .unwrap();
            tx.commit().unwrap();
            actions
        }
        let forwarded = say(
            &mut db,
            &mut engine,
            &context,
            555,
            "А где проходит физкультура?",
        );
        assert!(forwarded
            .iter()
            .any(|action| action.method == "messages.send"
                && action.payload.get("forward").is_some()));
        let notification = forwarded
            .iter()
            .find(|action| {
                action.payload["message"]
                    .as_str()
                    .is_some_and(|text| text.contains("Новое сообщение пользователя"))
            })
            .expect("нет уведомления");
        assert!(notification.payload["message"]
            .as_str()
            .unwrap()
            .contains("Ответить"));
        assert_eq!(engine.owner_target, Some(555));
        let ask = say(&mut db, &mut engine, &context, 777, "Ответить");
        assert!(ask[0].payload["message"]
            .as_str()
            .unwrap()
            .contains("Напиши ответ"));
        let reply = say(
            &mut db,
            &mut engine,
            &context,
            777,
            "Физкультура в спортзале.",
        );
        assert!(reply.iter().any(|action| action.payload["peer_id"] == 555));
        assert!(reply.iter().any(|action| action.payload["message"]
            .as_str()
            .is_some_and(|text| text.contains("Ответ отправлен"))));
    }

    #[test]
    fn vk_admin_reply_command_reaches_user_and_closes_feedback() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();
        crate::admin_tasks::ensure_schema(&db).unwrap();
        db.execute(
            "INSERT INTO feedback_messages(created_at,platform,user_id,user_name,message_type,message_text,status) VALUES ('2026-11-09T10:00:00','vk',555,'Пользователь','feedback','Не работает поиск','open')",
            [],
        )
        .unwrap();
        let mut settings = crate::config::Settings::from_map(&Default::default()).unwrap();
        settings.admin_vk_id = Some(777);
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
        let mut engine = VkEngine::default();
        let update = json!({
            "type": "message_new",
            "object": {"message": {"peer_id": 777, "from_id": 777, "conversation_message_id": 3, "text": "/reply 1 Спасибо, уже исправлено."}}
        });
        let tx = db.transaction().unwrap();
        let actions = engine
            .handle(&tx, &update, &context, "2026-11-09T12:00:00")
            .unwrap()
            .unwrap();
        tx.commit().unwrap();
        assert!(actions.iter().any(|action| action.payload["peer_id"] == 555
            && action.payload["message"]
                .as_str()
                .is_some_and(|text| text.contains("Ответ от администратора"))));
        let (status, reply): (String, String) = db
            .query_row(
                "SELECT status, reply_text FROM feedback_messages WHERE id=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "answered");
        assert_eq!(reply, "Спасибо, уже исправлено.");
    }

    #[test]
    fn vk_messages_never_contain_html_markup() {
        let action = vk_send_message(1, "<b>Привет</b> &amp; <i>пока</i>", None);
        assert_eq!(action.payload["message"], "Привет & пока");
    }

    #[test]
    fn vk_admin_broadcast_flow_enqueues_recipients() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();
        crate::broadcast_progress::ensure_schema(&db).unwrap();
        db.execute(
            "INSERT INTO users(platform,user_id,subscription_type,subscription_key,subscription_title,group_name,schedule_id,homework_notifications_enabled,delivery_disabled_auto,created_at,last_seen_at) VALUES
             ('vk',555,'group','group:1','ИСП-25-1','ИСП-25-1',1,1,0,'2026-11-01T00:00:00','2026-11-01T00:00:00')",
            [],
        )
        .unwrap();
        let mut settings = crate::config::Settings::from_map(&Default::default()).unwrap();
        settings.admin_vk_id = Some(777);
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
        let mut engine = VkEngine::default();
        let mut say = |text: &str| {
            let update = json!({
                "type": "message_new",
                "object": {"message": {"peer_id": 777, "from_id": 777, "text": text}}
            });
            let tx = db.transaction().unwrap();
            let actions = engine
                .handle(&tx, &update, &context, "2026-11-09T12:00:00")
                .unwrap()
                .unwrap();
            tx.commit().unwrap();
            actions[0].payload["message"].as_str().unwrap().to_string()
        };
        assert!(say("Разослать").contains("Массовая рассылка"));
        assert!(say("Внимание: изменения в расписании").contains("Предпросмотр рассылки"));
        assert!(say("Платформа: В ВК").contains("ВКонтакте"));
        let confirm = json!({
            "type": "message_new",
            "object": {"message": {"peer_id": 777, "from_id": 777, "text": "Подтвердить рассылку"}}
        });
        let tx = db.transaction().unwrap();
        let actions = engine
            .handle(&tx, &confirm, &context, "2026-11-09T12:00:00")
            .unwrap()
            .unwrap();
        tx.commit().unwrap();
        assert!(actions.is_empty(), "прогресс покажет отдельный цикл");
        // В базе уже есть сам администратор (он писал боту) и тестовый подписчик.
        let progress: (i64, i64, String) = db
            .query_row(
                "SELECT total, done, target_platform FROM broadcast_progress",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(progress, (2, 0, "vk".into()));
        let count: i64 = db
            .query_row(
                "SELECT count(*) FROM delivery_outbox WHERE platform='vk'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn vk_admin_sections_and_tasks_do_not_dead_end() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();
        crate::admin_tasks::ensure_schema(&db).unwrap();
        let mut settings = crate::config::Settings::from_map(&Default::default()).unwrap();
        settings.admin_vk_id = Some(777);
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
        let mut engine = VkEngine::default();
        for (text, expected) in [
            ("Служебное", "Служебное"),
            ("Пользователи и рассылки", "Пользователи и рассылки"),
            ("Счётчики пар", "Счётчики пар"),
            ("Мониторинг", "Мониторинг"),
        ] {
            let update = json!({
                "type": "message_new",
                "object": {"message": {"peer_id": 777, "from_id": 777, "text": text}}
            });
            let tx = db.transaction().unwrap();
            let actions = engine
                .handle(&tx, &update, &context, "2026-11-09T12:00:00")
                .unwrap()
                .unwrap();
            tx.commit().unwrap();
            assert!(
                actions[0].payload["message"]
                    .as_str()
                    .unwrap()
                    .contains(expected),
                "{text}"
            );
        }
        let update = json!({
            "type": "message_new",
            "object": {"message": {"peer_id": 777, "from_id": 777, "text": "Перепарсить"}}
        });
        let tx = db.transaction().unwrap();
        engine
            .handle(&tx, &update, &context, "2026-11-09T12:00:00")
            .unwrap()
            .unwrap();
        tx.commit().unwrap();
        let kind: String = db
            .query_row("SELECT kind FROM admin_tasks", [], |row| row.get(0))
            .unwrap();
        assert_eq!(kind, "refresh");
    }
}
