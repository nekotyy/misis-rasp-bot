//! Пользовательские сценарии VK: настройки, справка, обращения, персонализация,
//! кабинет и подгруппа. Тексты и раскладки повторяют Python-бота.

use std::collections::{HashMap, HashSet};

use rusqlite::Transaction;
use serde_json::{json, Value};

use crate::telegram_engine::EngineContext;
use crate::telegram_ui::BotAction;
use crate::UserRecord;

#[derive(Debug, Default, Clone)]
pub struct VkSettingsFlow {
    pub awaiting_sticker: HashSet<i64>,
    pub awaiting_report: HashMap<i64, String>,
    pub report_drafts: HashMap<i64, (String, String)>,
    pub awaiting_audience: HashSet<i64>,
    pub subgroup_menu: HashSet<i64>,
}

impl VkSettingsFlow {
    pub fn has_user(&self, user_id: i64) -> bool {
        self.awaiting_sticker.contains(&user_id)
            || self.awaiting_report.contains_key(&user_id)
            || self.report_drafts.contains_key(&user_id)
            || self.awaiting_audience.contains(&user_id)
            || self.subgroup_menu.contains(&user_id)
    }

    pub fn reset_user(&mut self, user_id: i64) {
        self.awaiting_sticker.remove(&user_id);
        self.awaiting_report.remove(&user_id);
        self.report_drafts.remove(&user_id);
        self.awaiting_audience.remove(&user_id);
        self.subgroup_menu.remove(&user_id);
    }

    pub fn interested(&self, user_id: i64, update: &Value) -> bool {
        if self.has_user(user_id) {
            return true;
        }
        let Some(text) = update
            .pointer("/object/message/text")
            .and_then(Value::as_str)
        else {
            return false;
        };
        let normalized = normalized(text);
        matches!(
            normalized.as_str(),
            "дополнительно"
                | "настройки"
                | "/settings"
                | "пройденные пары"
                | "мини-приложение"
                | "приложение"
                | "mini app"
                | "/app"
                | "о проекте"
                | "помощь"
                | "помощь / инструкция"
                | "1. настройка групп и бесед"
                | "2. поиск и подписки"
                | "3. уведомления и расписание"
                | "4. персонализация"
                | "5. список команд"
                | "персонализация"
                | "персонализация уведомлений"
                | "установить стикер"
                | "предпросмотр стикера"
                | "сбросить стикер"
                | "назад к настройкам"
                | "обратная связь"
                | "написать разработчику"
                | "поддержка"
                | "служба поддержки"
                | "сообщить о баге"
                | "баг-репорт"
                | "/feedback"
                | "/support"
                | "/bugreport"
                | "отключить уведомления"
                | "включить уведомления"
                | "подписаться на кабинет"
                | "изменить кабинет"
                | "убрать кабинет"
                | "выбрать подгруппу"
                | "все подгруппы"
                | "отписаться от группы"
        ) || normalized.starts_with("/feedback ")
            || normalized.starts_with("/support ")
            || normalized.starts_with("/bugreport ")
            || normalized.starts_with("/app ")
            || normalized.starts_with("подгруппа:")
    }

    #[allow(clippy::too_many_arguments)]
    pub fn handle(
        &mut self,
        tx: &Transaction<'_>,
        update: &Value,
        user: &UserRecord,
        context: &EngineContext<'_>,
        now: &str,
    ) -> Result<Option<Vec<BotAction>>, Box<dyn std::error::Error>> {
        let Some(message) = update.pointer("/object/message") else {
            return Ok(None);
        };
        let peer_id = message.get("peer_id").and_then(Value::as_i64).unwrap_or(0);
        let user_id = user.user_id;
        if peer_id == 0 {
            return Ok(None);
        }
        let raw_text = message
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let normalized = normalized(raw_text);

        // Ожидание стикера.
        if self.awaiting_sticker.contains(&user_id) {
            if matches!(normalized.as_str(), "отменить" | "отмена" | "/cancel") {
                self.awaiting_sticker.remove(&user_id);
                return Ok(Some(vec![personalization_screen(user)]));
            }
            if let Some(sticker) = sticker_id(message) {
                self.awaiting_sticker.remove(&user_id);
                tx.execute(
                    "UPDATE users SET custom_sticker_file_id=? WHERE platform='vk' AND user_id=?",
                    rusqlite::params![sticker.to_string(), user_id],
                )?;
                let mut updated = user.clone();
                updated.custom_sticker_file_id = Some(sticker.to_string());
                let mut actions = vec![text_action(
                    peer_id,
                    "Стикер установлен.\n\n".to_string() + &personalization_text(&updated),
                    Some(personalization_keyboard(&updated)),
                )];
                actions.push(sticker_action(peer_id, sticker));
                return Ok(Some(actions));
            }
            return Ok(Some(vec![text_action(
                peer_id,
                "Пришли стикер. Если передумал, нажми Отменить.".into(),
                Some(simple_keyboard(&[&["Отменить"]])),
            )]));
        }

        // Ожидание текста обращения.
        if let Some(kind) = self.awaiting_report.get(&user_id).cloned() {
            if matches!(normalized.as_str(), "отмена" | "отменить" | "/cancel") {
                self.awaiting_report.remove(&user_id);
                return Ok(Some(vec![text_action(
                    peer_id,
                    "Отправка обращения отменена.".into(),
                    Some(main_keyboard(user)),
                )]));
            }
            if !raw_text.is_empty() && !raw_text.starts_with('/') {
                self.awaiting_report.remove(&user_id);
                self.report_drafts
                    .insert(user_id, (kind.clone(), raw_text.to_string()));
                return Ok(Some(vec![text_action(
                    peer_id,
                    report_confirm_text(&kind, raw_text),
                    Some(simple_keyboard(&[&["Отправить обращение"], &["Отмена"]])),
                )]));
            }
            return Ok(None);
        }

        // Подтверждение обращения.
        if let Some((kind, text)) = self.report_drafts.get(&user_id).cloned() {
            if matches!(normalized.as_str(), "отправить обращение" | "отправить")
            {
                self.report_drafts.remove(&user_id);
                let display = user
                    .full_name
                    .clone()
                    .or_else(|| user.username.clone())
                    .unwrap_or_else(|| format!("id{user_id}"));
                let fb_id = crate::database::create_feedback_message(
                    tx,
                    "vk",
                    user_id,
                    Some(&display),
                    &kind,
                    &text,
                    now,
                )?;
                let confirmation = match kind.as_str() {
                    "bugreport" => format!(
                        "Баг-репорт #{fb_id} отправлен разработчикам!\n\nСпасибо за помощь в улучшении сервиса расписания. Мы изучим проблему в ближайшее время."
                    ),
                    "support" => format!(
                        "Запрос в службу поддержки #{fb_id} отправлен!\n\nАдминистратор ответит вам прямо в этот диалог."
                    ),
                    _ => format!(
                        "Сообщение обратной связи #{fb_id} передано администратору!\n\nКак только администратор ответит, бот сразу пришлёт ответ в этот диалог."
                    ),
                };
                notify_admins(
                    tx,
                    context,
                    &kind,
                    &display,
                    user_id,
                    &text,
                    fb_id,
                    now,
                    context.timestamp,
                )?;
                return Ok(Some(vec![text_action(
                    peer_id,
                    confirmation,
                    Some(main_keyboard(user)),
                )]));
            }
            if matches!(normalized.as_str(), "отмена" | "отменить" | "/cancel") {
                self.report_drafts.remove(&user_id);
                return Ok(Some(vec![text_action(
                    peer_id,
                    "Отправка обращения отменена.".into(),
                    Some(main_keyboard(user)),
                )]));
            }
        }

        // Ожидание кабинета.
        if self.awaiting_audience.contains(&user_id) {
            if matches!(normalized.as_str(), "отмена" | "отменить" | "/cancel") {
                self.awaiting_audience.remove(&user_id);
                return Ok(Some(vec![settings_screen(user, None)]));
            }
            let found = context
                .search
                .find_all(raw_text, context.groups)
                .into_iter()
                .find(|target| target.kind == "audience");
            let Some(target) = found else {
                return Ok(Some(vec![text_action(
                    peer_id,
                    "Кабинет не найден. Проверь написание и попробуй еще раз.\n\nНапример: 312, 305/2 или с-з.".into(),
                    Some(simple_keyboard(&[&["Отменить"]])),
                )]));
            };
            let key = crate::sources::source_key_from_url("audience", &target.url);
            crate::database::set_audience_subscription_in_transaction(
                tx,
                "vk",
                user_id,
                &key,
                &target.title,
                &target.url,
                now,
            )?;
            self.awaiting_audience.remove(&user_id);
            let mut updated = user.clone();
            updated.audience_subscription_key = Some(key);
            updated.audience_subscription_title = Some(target.title.clone());
            updated.audience_subscription_url = Some(target.url.clone());
            return Ok(Some(vec![settings_screen(
                &updated,
                Some("Кабинет сохранён."),
            )]));
        }

        // Явные нажатия и команды.
        if matches!(
            normalized.as_str(),
            "дополнительно" | "настройки" | "/settings"
        ) {
            return Ok(Some(vec![settings_screen(user, None)]));
        }
        if matches!(normalized.as_str(), "назад к настройкам" | "назад в меню")
        {
            self.reset_user(user_id);
            if normalized == "назад к настройкам" {
                return Ok(Some(vec![settings_screen(user, None)]));
            }
            return Ok(None);
        }
        if matches!(normalized.as_str(), "помощь" | "помощь / инструкция") {
            return Ok(Some(vec![text_action(
                peer_id,
                "Справочное руководство (Wiki)\n\nВыберите раздел документации для получения подробной информации:".into(),
                Some(help_keyboard()),
            )]));
        }
        if let Some(section) = help_section(&normalized) {
            return Ok(Some(vec![text_action(
                peer_id,
                section.to_string(),
                Some(help_keyboard()),
            )]));
        }
        if normalized == "пройденные пары" {
            let content = if !context.settings.lesson_counters_enabled {
                "Сейчас данный функционал глобально выключен.".to_string()
            } else if user.subscription_type.as_deref() != Some("group")
                || user.schedule_id.is_none()
            {
                "Счетчики пар доступны после выбора группы.".to_string()
            } else {
                crate::lesson_counters::format_counters_text(
                    &context.settings.lesson_counters_path,
                    tx,
                    user.schedule_id,
                    user.group_name.as_deref(),
                    false,
                )
            };
            return Ok(Some(vec![text_action(
                peer_id,
                content,
                Some(settings_keyboard(user)),
            )]));
        }
        if matches!(normalized.as_str(), "о проекте") {
            return Ok(Some(vec![text_action(
                peer_id,
                about_text(),
                Some(settings_keyboard(user)),
            )]));
        }
        if matches!(
            normalized.as_str(),
            "мини-приложение" | "приложение" | "mini app" | "/app"
        ) || normalized.starts_with("/app ")
        {
            if context.settings.miniapp_url.is_empty() {
                return Ok(Some(vec![text_action(
                    peer_id,
                    "Мини-приложение недоступно. Расписание можно посмотреть в меню бота.".into(),
                    Some(settings_keyboard(user)),
                )]));
            }
            let text = "Расписание пар ОПК\n\nИнтерактивное мини-приложение с расписанием пар и историей изменений доступно прямо внутри ВКонтакте по кнопке ниже:\n\nОфициальное сообщество: https://vk.ru/nekotyopk";
            return Ok(Some(vec![text_action(
                peer_id,
                text.into(),
                Some(open_link_keyboard(
                    "https://vk.ru/app54881149",
                    "Открыть расписание",
                )),
            )]));
        }
        if matches!(
            normalized.as_str(),
            "отключить уведомления" | "включить уведомления"
        ) {
            let enabled = normalized == "включить уведомления";
            crate::database::set_notifications_enabled_in_transaction(
                tx, "vk", user_id, enabled, now,
            )?;
            let mut updated = user.clone();
            updated.homework_notifications_enabled = enabled;
            let extra = if enabled {
                "Уведомления включены."
            } else {
                "Уведомления отключены."
            };
            return Ok(Some(vec![settings_screen(&updated, Some(extra))]));
        }
        if matches!(
            normalized.as_str(),
            "персонализация" | "персонализация уведомлений"
        ) {
            self.reset_user(user_id);
            return Ok(Some(vec![personalization_screen(user)]));
        }
        if normalized == "установить стикер" {
            self.awaiting_sticker.insert(user_id);
            return Ok(Some(vec![text_action(
                peer_id,
                "Пришли стикер, который будет высылаться перед уведомлениями и при вызове меню расписания:".into(),
                Some(simple_keyboard(&[&["Отменить"]])),
            )]));
        }
        if normalized == "предпросмотр стикера" {
            let Some(sticker) = user
                .custom_sticker_file_id
                .as_deref()
                .and_then(|value| value.parse::<i64>().ok())
            else {
                return Ok(Some(vec![personalization_screen(user)]));
            };
            return Ok(Some(vec![
                sticker_action(peer_id, sticker),
                personalization_screen(user),
            ]));
        }
        if normalized == "сбросить стикер" {
            tx.execute(
                "UPDATE users SET custom_sticker_file_id=NULL WHERE platform='vk' AND user_id=?",
                [user_id],
            )?;
            let mut updated = user.clone();
            updated.custom_sticker_file_id = None;
            return Ok(Some(vec![text_action(
                peer_id,
                "Стикер сброшен.\n\n".to_string() + &personalization_text(&updated),
                Some(personalization_keyboard(&updated)),
            )]));
        }
        if matches!(
            normalized.as_str(),
            "подписаться на кабинет" | "изменить кабинет"
        ) {
            if user.subscription_type.as_deref() != Some("teacher") {
                return Ok(Some(vec![settings_screen(
                    user,
                    Some("Сначала выбери преподавателя."),
                )]));
            }
            self.awaiting_audience.insert(user_id);
            return Ok(Some(vec![text_action(
                peer_id,
                "<b>Укажи кабинет</b>\n\nНапиши кабинет точно в таком же формате, как на сайте расписания.\nНапример: <b>312</b>, <b>305/2</b>, <b>508/2М</b> или <b>с-з</b>."
                    .replace("<b>", "")
                    .replace("</b>", ""),
                Some(simple_keyboard(&[&["Отменить"]])),
            )]));
        }
        if normalized == "убрать кабинет" {
            crate::database::clear_audience_in_transaction(tx, "vk", user_id)?;
            let mut updated = user.clone();
            updated.audience_subscription_key = None;
            updated.audience_subscription_title = None;
            updated.audience_subscription_url = None;
            return Ok(Some(vec![settings_screen(
                &updated,
                Some("Кабинет отвязан."),
            )]));
        }
        if let Some(kind) = report_kind(&normalized) {
            let inline = inline_report_text(&normalized);
            if !inline.is_empty() {
                self.report_drafts.insert(user_id, (kind.clone(), inline));
                return Ok(Some(vec![text_action(
                    peer_id,
                    report_confirm_text(&kind, self.report_drafts[&user_id].1.as_str()),
                    Some(simple_keyboard(&[&["Отправить обращение"], &["Отмена"]])),
                )]));
            }
            self.awaiting_report.insert(user_id, kind.clone());
            return Ok(Some(vec![text_action(
                peer_id,
                report_prompt(&kind).to_string(),
                Some(simple_keyboard(&[&["Отмена"]])),
            )]));
        }
        if matches!(normalized.as_str(), "выбрать подгруппу" | "все подгруппы")
            || normalized.starts_with("подгруппа:")
            || is_subgroup_choice(&normalized)
        {
            return self.handle_subgroup(tx, peer_id, user, now, &normalized);
        }
        Ok(None)
    }

    fn handle_subgroup(
        &mut self,
        tx: &Transaction<'_>,
        peer_id: i64,
        user: &UserRecord,
        now: &str,
        normalized: &str,
    ) -> Result<Option<Vec<BotAction>>, Box<dyn std::error::Error>> {
        let user_id = user.user_id;
        if peer_id != user_id || user.subscription_type.as_deref() != Some("group") {
            return Ok(Some(vec![text_action(
                peer_id,
                "Выбор подгруппы доступен для своей группы университета в личном чате.".into(),
                None,
            )]));
        }
        let snapshot = {
            let key = user.subscription_key.as_deref();
            crate::database::latest_snapshot(tx, "current", user.schedule_id, key)
                .ok()
                .flatten()
        };
        let options = snapshot
            .as_ref()
            .map(|stored| crate::subgroups::available_subgroups(&stored.content))
            .unwrap_or_default();
        if matches!(normalized, "выбрать подгруппу") || normalized.starts_with("подгруппа:")
        {
            self.subgroup_menu.insert(user_id);
            let mut prompt = "Твоя подгруппа\n\nОбщие пары показываются всегда. Полное расписание доступно через поиск.".to_string();
            if options.is_empty() {
                prompt.push_str("\n\nВ сохранённом расписании пока нет данных о подгруппах.");
            }
            let mut rows: Vec<Vec<String>> = options
                .iter()
                .map(|number| vec![format!("{number} подгруппа")])
                .collect();
            rows.push(vec!["Все подгруппы".into()]);
            rows.push(vec!["Назад в меню".into()]);
            return Ok(Some(vec![text_action(
                peer_id,
                prompt,
                Some(text_keyboard(&rows)),
            )]));
        }
        let selected = if normalized == "все подгруппы" {
            None
        } else {
            normalized
                .split_whitespace()
                .next()
                .and_then(|value| value.parse::<i64>().ok())
        };
        if selected.is_some_and(|value| !options.iter().any(|option| *option as i64 == value)) {
            return Ok(Some(vec![text_action(
                peer_id,
                "Выбор устарел. Открой подгруппы заново.".into(),
                Some(simple_keyboard(&[&["Назад в меню"]])),
            )]));
        }
        if !crate::database::set_university_subgroup_in_transaction(
            tx,
            "vk",
            user_id,
            user.schedule_id.unwrap_or(0),
            selected,
            now,
        )? {
            return Ok(Some(vec![text_action(
                peer_id,
                "Подписка изменилась. Открой подгруппы заново.".into(),
                Some(simple_keyboard(&[&["Назад в меню"]])),
            )]));
        }
        self.subgroup_menu.remove(&user_id);
        Ok(Some(vec![text_action(
            peer_id,
            "Главное меню бота\n───────────────────────────\nПодгруппа сохранена.".into(),
            Some(main_keyboard(user)),
        )]))
    }
}

fn normalized(text: &str) -> String {
    text.trim().to_lowercase()
}

fn is_subgroup_choice(text: &str) -> bool {
    text.split_whitespace()
        .next()
        .map(|value| value.chars().all(|c| c.is_ascii_digit()))
        .unwrap_or(false)
        && text.ends_with("подгруппа")
}

fn sticker_id(message: &Value) -> Option<i64> {
    message
        .get("attachments")
        .and_then(Value::as_array)?
        .iter()
        .find_map(|attachment| {
            attachment
                .pointer("/sticker/sticker_id")
                .and_then(Value::as_i64)
        })
}

fn text_keyboard(rows: &[Vec<String>]) -> Value {
    let buttons: Vec<Vec<Value>> = rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|label| {
                    json!({
                        "action": {"type": "text", "label": label},
                        "color": if label == "Отменить" || label == "Отмена" { "negative" }
                        else if label.starts_with("Отправить") { "positive" }
                        else { "secondary" }
                    })
                })
                .collect()
        })
        .collect();
    json!({"one_time": false, "inline": false, "buttons": buttons})
}

fn simple_keyboard(rows: &[&[&str]]) -> Value {
    text_keyboard(
        &rows
            .iter()
            .map(|row| row.iter().map(|label| label.to_string()).collect())
            .collect::<Vec<Vec<String>>>(),
    )
}

fn open_link_keyboard(link: &str, label: &str) -> Value {
    json!({
        "inline": true,
        "buttons": [[{
            "action": {"type": "open_link", "link": link, "label": label}
        }]]
    })
}

fn main_keyboard(user: &UserRecord) -> Value {
    crate::vk_engine::vk_main_keyboard(Some(user))
}

fn settings_keyboard(user: &UserRecord) -> Value {
    let notifications = if user.homework_notifications_enabled {
        "Отключить уведомления"
    } else {
        "Включить уведомления"
    };
    let mut rows: Vec<Vec<String>> = vec![
        vec!["Пройденные пары".into()],
        vec![
            "Обратная связь".into(),
            "Поддержка".into(),
            "Сообщить о баге".into(),
        ],
        vec!["Персонализация".into()],
        vec!["О проекте".into()],
        vec!["Помощь".into()],
        vec![notifications.into()],
    ];
    if user.subscription_type.as_deref() == Some("teacher") {
        let has_room = user
            .audience_subscription_key
            .as_ref()
            .is_some_and(|value| !value.is_empty());
        rows.push(vec![if has_room {
            "Изменить кабинет".into()
        } else {
            "Подписаться на кабинет".into()
        }]);
        if has_room {
            rows.push(vec!["Убрать кабинет".into()]);
        }
    }
    if user
        .subscription_key
        .as_ref()
        .is_some_and(|value| !value.is_empty())
    {
        rows.push(vec!["Отписаться от группы".into()]);
    }
    rows.push(vec!["Назад в меню".into()]);
    text_keyboard(&rows)
}

fn settings_text(user: &UserRecord, extra: Option<&str>) -> String {
    let caption = crate::subscription::subscription_caption(
        user.subscription_type.as_deref(),
        user.subscription_title.as_deref(),
        user.audience_subscription_title.as_deref(),
    )
    .unwrap_or_else(|| "Подписка: не выбрана".into());
    let notifications = if user.homework_notifications_enabled {
        "включены"
    } else {
        "выключены"
    };
    let mut lines = vec![
        "Дополнительно".to_string(),
        String::new(),
        caption,
        format!("Уведомления: {notifications}"),
    ];
    if let Some(extra) = extra {
        lines.push(String::new());
        lines.push(extra.to_string());
    }
    lines.join("\n")
}

fn settings_screen(user: &UserRecord, extra: Option<&str>) -> BotAction {
    text_action(
        user.user_id,
        settings_text(user, extra),
        Some(settings_keyboard(user)),
    )
}

fn text_action(peer_id: i64, text: String, keyboard: Option<Value>) -> BotAction {
    crate::vk_engine::vk_send_message(peer_id, &text, keyboard)
}

fn sticker_action(peer_id: i64, sticker: i64) -> BotAction {
    let random_id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| (duration.as_nanos() as i64) & 0x7fff_ffff)
        .unwrap_or(1);
    BotAction {
        method: "messages.send".into(),
        payload: json!({"peer_id": peer_id, "sticker_id": sticker, "random_id": random_id}),
    }
}

fn help_keyboard() -> Value {
    text_keyboard(&[
        vec!["1. Настройка групп и бесед".into()],
        vec!["2. Поиск и подписки".into()],
        vec!["3. Уведомления и расписание".into()],
        vec!["4. Персонализация".into()],
        vec!["5. Список команд".into()],
        vec!["Назад в меню".into()],
    ])
}

fn help_section(text: &str) -> Option<&'static str> {
    Some(match text {
        "1. настройка групп и бесед" => {
            "Справочник: Настройка групп и бесед\n\n1. ВКонтакте (Беседы):\n- Зайдите в сообщество бота ВКонтакте и нажмите кнопку «Добавить в беседу» (под обложкой или в меню действий) либо перейдите по ссылке vk.ru/app6441755_-237526231\n- Выберите нужную беседу и подтвердите добавление.\n- В настройках беседы разрешите боту доступ к переписке (или назначьте администратором).\n- В беседе отправьте команду /startgroup или фразы Настройка группы / Группа.\n- Укажите название вашей учебной группы (например: ИСП-25-1).\n\n2. Telegram (Групповые чаты):\n- Добавьте бота в ваш групповой чат Telegram.\n- Назначьте администратором с правом отправки сообщений.\n- В чате отправьте /startgroup и напишите название группы.\n\n3. Изменение и сброс группы в беседе:\n- Повторно отправьте /startgroup в беседу для смены учебной группы.\n- После привязки бот автоматически рассылает расписание и замены пар."
        }
        "2. поиск и подписки" => {
            "Справочник: Поиск расписания и подписки\n\n1. Поиск учебной группы:\n- Напишите название группы в формате сайта колледжа (например: ИСП-25-1).\n\n2. Поиск преподавателя:\n- Напишите фамилию преподавателя (например: Иванов). Бот найдет личное расписание преподавателя.\n\n3. Поиск аудитории / кабинета:\n- Напишите номер кабинета (например: 101). Бот покажет расписание занятий в этом кабинете."
        }
        "3. уведомления и расписание" => {
            "Справочник: Уведомления и расписание\n\n1. Автоматические уведомления об изменениях:\n- Бот отслеживает публикации замен на сайте колледжа и автоматически высылает обновления.\n\n2. Включение и отключение уведомлений:\n- В меню Дополнительно можно выключить или включить получение уведомлений."
        }
        "4. персонализация" => {
            "Справочник: Персонализация сообщений\n\n1. Кастомный стикер:\n- В меню Дополнительно -> Персонализация вы можете прикрепить стикер.\n- Прикрепленный стикер отправляется перед сообщениями расписания и уведомлений."
        }
        "5. список команд" => {
            "Справочник: Полный список команд\n\nОсновные команды:\n- /start — запуск бота и переход в главное меню\n- /rasp — посмотреть расписание\n- /app — ссылка на веб-приложение Mini App\n- /bugreport — сообщить об ошибке или сбое\n- /feedback — написать создателю бота с возможностью ответа\n- /settings — открыть меню Дополнительно\n- /startgroup — мастер настройки бота в беседe или групповом чате\n- /group — быстрый вызов настройки группы"
        }
        _ => return None,
    })
}

fn about_text() -> String {
    "О проекте\n\nБот сделан студентом ОИТ, группы ИСП-25-1, в качестве альтернативы официальному боту, который давно не работает. Я не сотрудник колледжа, а просто энтузиаст, который хочет помочь всем получать актуальную информацию о расписании и изменениях. Я не несу никакой ответственности за точность данных, так как получаю их с официального сайта, и не имею возможности оперативно исправлять ошибки в расписании. Если ты заметил неточности, пожалуйста, сообщи об этом администрации колледжа, чтобы они могли исправить информацию на сайте.\n\nПрофиль: github.com/nekotyy\nПроект: github.com/nekotyy/misis-rasp-bot\n\nЕсли понравилось, поставь звездочку на GitHub".into()
}

fn personalization_text(user: &UserRecord) -> String {
    let status = if user
        .custom_sticker_file_id
        .as_ref()
        .is_some_and(|value| !value.is_empty())
    {
        "Прикреплен"
    } else {
        "Не установлен"
    };
    format!("Персонализация уведомлений\n\n• Ваш стикер: {status}\n\nВы можете установить свой стикер. Он будет отправляться перед автоматическими уведомлениями и при вызове меню расписания.")
}

fn personalization_keyboard(user: &UserRecord) -> Value {
    let mut rows: Vec<Vec<String>> = vec![vec!["Установить стикер".into()]];
    if user
        .custom_sticker_file_id
        .as_ref()
        .is_some_and(|value| !value.is_empty())
    {
        rows.push(vec![
            "Предпросмотр стикера".into(),
            "Сбросить стикер".into(),
        ]);
    }
    rows.push(vec!["Назад к настройкам".into()]);
    text_keyboard(&rows)
}

fn personalization_screen(user: &UserRecord) -> BotAction {
    text_action(
        user.user_id,
        personalization_text(user),
        Some(personalization_keyboard(user)),
    )
}

fn report_kind(normalized: &str) -> Option<String> {
    let is_bug = matches!(normalized, "сообщить о баге" | "баг-репорт" | "/bugreport")
        || normalized.starts_with("/bugreport ");
    let is_feedback = matches!(
        normalized,
        "обратная связь" | "написать разработчику" | "/feedback"
    ) || normalized.starts_with("/feedback ");
    let is_support = matches!(normalized, "поддержка" | "служба поддержки" | "/support")
        || normalized.starts_with("/support ");
    if is_bug {
        Some("bugreport".into())
    } else if is_support {
        Some("support".into())
    } else if is_feedback {
        Some("feedback".into())
    } else {
        None
    }
}

fn inline_report_text(normalized: &str) -> String {
    let rest = normalized
        .split_once(char::is_whitespace)
        .map(|(_, rest)| rest.trim())
        .unwrap_or("");
    if normalized.starts_with('/') {
        rest.to_string()
    } else {
        String::new()
    }
}

fn report_prompt(kind: &str) -> &'static str {
    match kind {
        "bugreport" => "Сообщение об ошибке (баг-репорт)\n\nОпишите проблему, с которой вы столкнулись (какая группа, что именно не работает).\n\nОтправьте ваш текст сообщением ниже (или нажмите «Отмена»):",
        "support" => "Служба поддержки\n\nОпишите ваш вопрос или сложность в работе с ботом. Администратор ответит вам в этот диалог.\n\nОтправьте ваш текст сообщением ниже (или нажмите «Отмена»):",
        _ => "Обратная связь разработчику\n\nНапишите ваше сообщение, отзыв или предложение разработчикам.\n\nОтправьте ваш текст сообщением ниже (или нажмите «Отмена»):",
    }
}

fn report_confirm_text(kind: &str, text: &str) -> String {
    let title = match kind {
        "bugreport" => "Сообщение об ошибке (баг-репорт)",
        "support" => "Запрос в службу поддержки",
        _ => "Обратная связь разработчику",
    };
    format!("Подтверждение отправки обращения\n\nТип: {title}\n\nТекст обращения:\n{text}\n\nПожалуйста, проверьте текст и подтвердите отправку нажатием кнопки:")
}

#[allow(clippy::too_many_arguments)]
fn notify_admins(
    tx: &Transaction<'_>,
    context: &EngineContext<'_>,
    kind: &str,
    display: &str,
    user_id: i64,
    text: &str,
    fb_id: i64,
    now: &str,
    timestamp: f64,
) -> Result<(), Box<dyn std::error::Error>> {
    let tg_title = match kind {
        "bugreport" => "Новый баг-репорт",
        "support" => "Запрос в службу поддержки",
        _ => "Новое сообщение обратной связи",
    };
    let vk_title = match kind {
        "bugreport" => "Новый баг-репорт",
        "support" => "Запрос в службу поддержки",
        _ => "Новое сообщение обратной связи",
    };
    let tg_text = format!(
        "<b>{tg_title}</b> [#{fb_id}]\n\n<b>От:</b> {} (ID: <code>{user_id}</code>, ВКонтакте)\n<b>Время:</b> {now}\n\n<b>Текст:</b>\n{}\n\n──────────────────\n<b>Чтобы ответить:</b>\n• Ответьте (Reply) на это сообщение\n• Или командой: <code>/reply vk {user_id} &lt;текст ответа&gt;</code>",
        crate::format::escape_html(display),
        crate::format::escape_html(text)
    );
    for admin_id in &context.settings.admin_telegram_ids {
        enqueue_message(
            tx,
            "telegram",
            &admin_id.to_string(),
            "sendMessage",
            json!({"chat_id": admin_id, "text": tg_text, "parse_mode": "HTML"}),
            timestamp,
        )?;
    }
    if let Some(admin_id) = context.settings.admin_vk_id {
        let vk_text = format!(
            "[{vk_title} #{fb_id}]\nОт: {display} (ID: {user_id}, ВКонтакте)\nВремя: {now}\n\nТекст:\n{text}\n\n──────────────────\nЧтобы ответить: /reply vk {user_id} <текст ответа>"
        );
        enqueue_message(
            tx,
            "vk",
            &admin_id.to_string(),
            "messages.send",
            json!({"peer_id": admin_id, "message": vk_text, "random_id": fb_id}),
            timestamp,
        )?;
    }
    Ok(())
}

fn enqueue_message(
    tx: &Transaction<'_>,
    platform: &str,
    peer: &str,
    method: &str,
    payload: Value,
    now: f64,
) -> Result<(), Box<dyn std::error::Error>> {
    let id = format!("feedback-admin:{platform}:{peer}:{now}");
    let metadata = json!({"campaign_type": "feedback"});
    let delivery = crate::outbox::Delivery {
        id: &id,
        platform,
        peer,
        method,
        payload: &payload,
        metadata: &metadata,
        ttl: 86400.0,
    };
    crate::outbox::enqueue_in_transaction(tx, &[delivery], now)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram_engine::EngineContext;

    fn user() -> UserRecord {
        UserRecord {
            platform: "vk".into(),
            user_id: 1,
            username: None,
            full_name: Some("Иван".into()),
            subscription_type: Some("group".into()),
            subscription_key: Some("group:1".into()),
            subscription_title: Some("ИСП-25-1".into()),
            subscription_url: None,
            audience_subscription_key: None,
            audience_subscription_title: None,
            audience_subscription_url: None,
            group_name: Some("ИСП-25-1".into()),
            schedule_id: Some(1),
            is_admin: false,
            is_editor: false,
            homework_notifications_enabled: true,
            delivery_disabled_auto: false,
            created_at: String::new(),
            last_seen_at: String::new(),
            custom_sticker_file_id: None,
            university_subgroup: None,
        }
    }

    fn message(text: &str) -> Value {
        json!({"object": {"message": {"peer_id": 1, "from_id": 1, "text": text}}})
    }

    fn ctx<'a>(
        settings: &'a crate::config::Settings,
        groups: &'a crate::group_catalog::GroupCatalog,
        search: &'a crate::search::SearchCatalog,
    ) -> EngineContext<'a> {
        EngineContext {
            settings,
            groups,
            search,
            group_snapshots: &[],
            now: chrono::NaiveDate::from_ymd_opt(2026, 11, 9)
                .unwrap()
                .and_hms_opt(12, 0, 0)
                .unwrap(),
            timestamp: 100.0,
        }
    }

    #[test]
    fn feedback_flow_persists_and_notifies_admins() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();
        let mut settings = crate::config::Settings::from_map(&Default::default()).unwrap();
        settings.admin_telegram_ids = vec![999];
        settings.admin_vk_id = Some(777);
        let groups = crate::group_catalog::GroupCatalog::default();
        let search = crate::search::SearchCatalog::default();
        let context = ctx(&settings, &groups, &search);
        let mut flow = VkSettingsFlow::default();
        let tx = db.transaction().unwrap();
        let prompt = flow
            .handle(
                &tx,
                &message("Обратная связь"),
                &user(),
                &context,
                "2026-11-09T12:00:00",
            )
            .unwrap()
            .unwrap();
        assert!(prompt[0].payload["message"]
            .as_str()
            .unwrap()
            .contains("Обратная связь разработчику"));
        let confirm = flow
            .handle(
                &tx,
                &message("Не работает поиск"),
                &user(),
                &context,
                "2026-11-09T12:00:00",
            )
            .unwrap()
            .unwrap();
        assert!(confirm[0].payload["message"]
            .as_str()
            .unwrap()
            .contains("Подтверждение отправки обращения"));
        let done = flow
            .handle(
                &tx,
                &message("Отправить обращение"),
                &user(),
                &context,
                "2026-11-09T12:00:00",
            )
            .unwrap()
            .unwrap();
        assert!(done[0].payload["message"]
            .as_str()
            .unwrap()
            .contains("передано администратору"));
        tx.commit().unwrap();
        let (kind, text): (String, String) = db
            .query_row(
                "SELECT message_type, message_text FROM feedback_messages",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(kind, "feedback");
        assert_eq!(text, "Не работает поиск");
        let admins: i64 = db
            .query_row(
                "SELECT count(*) FROM delivery_outbox WHERE delivery_id LIKE 'feedback-admin:%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(admins, 2);
    }

    #[test]
    fn sticker_can_be_set_and_reset() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();
        db.execute(
            "INSERT INTO users(platform,user_id,subscription_type,subscription_key,subscription_title,group_name,schedule_id,created_at,last_seen_at) VALUES ('vk',1,'group','group:1','ИСП-25-1','ИСП-25-1',1,'now','now')",
            [],
        )
        .unwrap();
        let settings = crate::config::Settings::from_map(&Default::default()).unwrap();
        let groups = crate::group_catalog::GroupCatalog::default();
        let search = crate::search::SearchCatalog::default();
        let context = ctx(&settings, &groups, &search);
        let mut flow = VkSettingsFlow::default();
        let tx = db.transaction().unwrap();
        flow.handle(
            &tx,
            &message("Установить стикер"),
            &user(),
            &context,
            "2026-11-09T12:00:00",
        )
        .unwrap();
        let with_sticker = json!({"object": {"message": {"peer_id": 1, "from_id": 1, "text": "",
            "attachments": [{"type": "sticker", "sticker": {"sticker_id": 4242}}]}}});
        flow.handle(&tx, &with_sticker, &user(), &context, "2026-11-09T12:00:00")
            .unwrap();
        let stored: Option<String> = tx
            .query_row(
                "SELECT custom_sticker_file_id FROM users WHERE platform='vk' AND user_id=1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored.as_deref(), Some("4242"));
        let mut updated = user();
        updated.custom_sticker_file_id = Some("4242".into());
        flow.handle(
            &tx,
            &message("Сбросить стикер"),
            &updated,
            &context,
            "2026-11-09T12:00:00",
        )
        .unwrap();
        let stored: Option<String> = tx
            .query_row(
                "SELECT custom_sticker_file_id FROM users WHERE platform='vk' AND user_id=1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, None);
        tx.commit().unwrap();
    }

    #[test]
    fn subgroup_choice_is_saved_from_snapshot() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();
        db.execute(
            "INSERT INTO users(platform,user_id,subscription_type,subscription_key,subscription_title,group_name,schedule_id,created_at,last_seen_at) VALUES ('vk',1,'group','group:-5','Университет','Университет',-5,'now','now')",
            [],
        )
        .unwrap();
        let snapshot = crate::ScheduleSnapshot {
            group_name: "Университет".into(),
            fetched_at: "2026-11-09T12:00:00".into(),
            days: vec![crate::DaySchedule {
                date_label: "9 ноября".into(),
                date_iso: "2026-11-09".into(),
                week_variant: Some(1),
                current_week_variant: Some(1),
                lessons: vec![crate::Lesson {
                    number: 1,
                    subject: "Информатика (2 подгруппа)".into(),
                    teacher: "Спицына О. И.".into(),
                    classroom: "305".into(),
                }],
            }],
        };
        crate::database::save_snapshot(
            &mut db,
            &crate::database::SnapshotInput {
                snapshot_type: "current",
                hash: "h",
                snapshot: &snapshot,
                schedule_id: Some(-5),
                group_name: Some("Университет"),
                source_type: Some("group"),
                source_key: Some("group:-5"),
                source_title: Some("Университет"),
                source_url: None,
                archive_origin: None,
                archive_dates: None,
                archive_projected: false,
                timezone: chrono_tz::UTC,
                created_at: "2026-11-09T12:00:00",
            },
        )
        .unwrap();
        let settings = crate::config::Settings::from_map(&Default::default()).unwrap();
        let groups = crate::group_catalog::GroupCatalog::default();
        let search = crate::search::SearchCatalog::default();
        let context = ctx(&settings, &groups, &search);
        let mut university_user = user();
        university_user.subscription_key = Some("group:-5".into());
        university_user.schedule_id = Some(-5);
        let mut flow = VkSettingsFlow::default();
        let tx = db.transaction().unwrap();
        let menu = flow
            .handle(
                &tx,
                &message("Выбрать подгруппу"),
                &university_user,
                &context,
                "2026-11-09T12:00:00",
            )
            .unwrap()
            .unwrap();
        let labels = menu[0].payload["keyboard"].as_str().unwrap();
        assert!(labels.contains("2 подгруппа"), "{labels}");
        flow.handle(
            &tx,
            &message("2 подгруппа"),
            &university_user,
            &context,
            "2026-11-09T12:00:00",
        )
        .unwrap();
        let saved: Option<i64> = tx
            .query_row(
                "SELECT university_subgroup FROM users WHERE platform='vk' AND user_id=1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(saved, Some(2));
        tx.commit().unwrap();
    }

    #[test]
    fn report_kind_and_commands_are_recognized() {
        assert_eq!(report_kind("/feedback").as_deref(), Some("feedback"));
        assert_eq!(report_kind("/bugreport").as_deref(), Some("bugreport"));
        assert_eq!(report_kind("поддержка").as_deref(), Some("support"));
        assert_eq!(report_kind("привет"), None);
    }

    #[test]
    fn settings_keyboard_omits_miniapp_button() {
        let user = UserRecord {
            platform: "vk".into(),
            user_id: 1,
            username: None,
            full_name: None,
            subscription_type: Some("group".into()),
            subscription_key: Some("group:1".into()),
            subscription_title: Some("ИСП-25-1".into()),
            subscription_url: None,
            audience_subscription_key: None,
            audience_subscription_title: None,
            audience_subscription_url: None,
            group_name: None,
            schedule_id: Some(1),
            is_admin: false,
            is_editor: false,
            homework_notifications_enabled: true,
            delivery_disabled_auto: false,
            created_at: String::new(),
            last_seen_at: String::new(),
            custom_sticker_file_id: None,
            university_subgroup: None,
        };
        let keyboard = settings_keyboard(&user);
        let labels: Vec<&str> = keyboard["buttons"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row[0]["action"]["label"].as_str().unwrap())
            .collect();
        assert_eq!(labels[0], "Пройденные пары");
        assert!(!labels.contains(&"Мини-приложение"));
        assert_eq!(labels[1], "Обратная связь");
        assert_eq!(labels[2], "Персонализация");
        assert_eq!(labels[3], "О проекте");
        assert_eq!(labels[4], "Помощь");
        assert_eq!(labels[5], "Отключить уведомления");
        assert!(labels.contains(&"Отписаться от группы"));
        assert_eq!(labels.last().copied(), Some("Назад в меню"));
    }
}
