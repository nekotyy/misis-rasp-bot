//! Приём VK long poll в рабочем процессе: сеть без блокировки SQLite,
//! обработка события в транзакции и сдвиг позиции только после записи ответов.

use chrono::Utc;
use rusqlite::Connection;
use serde_json::Value;
use tokio::sync::{watch, Mutex};

use crate::{
    config::Settings,
    database,
    group_catalog::{load_groups, GroupCatalog},
    notification::{ApiTransport, DeliveryFailure},
    search::{load_targets, SearchCatalog},
    telegram_engine::EngineContext,
    telegram_ui::BotAction,
    vk_engine::VkEngine,
    vk_poll::{Deduplicator, PollResult, VkLongPoll},
};

/// Номер сообщества берётся у самого токена: отдельная настройка не нужна и
/// не может разойтись с ботом, который отвечает пользователям.
pub fn group_id_from(value: &Value) -> Option<i64> {
    value
        .get("id")
        .and_then(Value::as_i64)
        .or_else(|| value.pointer("/0/id").and_then(Value::as_i64))
        .or_else(|| value.pointer("/groups/0/id").and_then(Value::as_i64))
        .or_else(|| value.pointer("/items/0/id").and_then(Value::as_i64))
}

pub async fn resolve_group_id(api: &ApiTransport) -> Result<i64, DeliveryFailure> {
    let response = api
        .send("vk", "groups.getById", &serde_json::json!({}))
        .await?;
    group_id_from(&response).ok_or(DeliveryFailure::InvalidResponse)
}

pub struct VkRuntime {
    pub poll: VkLongPoll,
    pub engine: VkEngine,
    pub dedup: Deduplicator,
}

impl VkRuntime {
    pub fn new(poll: VkLongPoll) -> Self {
        Self {
            poll,
            engine: VkEngine::default(),
            dedup: Deduplicator::new(2000),
        }
    }
}

pub enum VkPollError {
    Transport(DeliveryFailure),
    Checkpoint(std::io::Error),
    Database(rusqlite::Error),
    Handler(Box<dyn std::error::Error>),
}

impl std::fmt::Debug for VkPollError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(error) => write!(f, "Transport({error:?})"),
            Self::Checkpoint(error) => write!(f, "Checkpoint({error})"),
            Self::Database(error) => write!(f, "Database({error})"),
            Self::Handler(error) => write!(f, "Handler({error})"),
        }
    }
}

pub struct VkPollResult {
    pub processed: usize,
    pub history_lost: bool,
}

fn inline_ttl(method: &str) -> f64 {
    if method.starts_with("messages.sendMessageEventAnswer") {
        8.0
    } else {
        86400.0
    }
}

fn enqueue_actions(
    tx: &rusqlite::Transaction<'_>,
    key: &str,
    actions: &[BotAction],
    now: f64,
) -> rusqlite::Result<()> {
    for (index, action) in actions.iter().enumerate() {
        let id = format!("vk-{key}:{index}");
        let peer = action
            .payload
            .get("peer_id")
            .and_then(Value::as_i64)
            .map(|n| n.to_string())
            .unwrap_or_else(|| format!("{}:{id}", action.method));
        let metadata = serde_json::json!({"campaign_type": "interactive"});
        let item = crate::outbox::Delivery {
            id: &id,
            platform: "vk",
            peer: &peer,
            method: &action.method,
            payload: &action.payload,
            metadata: &metadata,
            ttl: inline_ttl(&action.method),
        };
        crate::outbox::enqueue_in_transaction(tx, &[item], now)?;
    }
    Ok(())
}

/// Сетевой запрос выполняется до захвата общего подключения. Позиция VK
/// сдвигается только после коммита: при сбое события придут повторно.
pub async fn poll_once(
    runtime: &mut VkRuntime,
    api: &ApiTransport,
    db: &Mutex<Connection>,
    settings: &Settings,
) -> Result<VkPollResult, VkPollError> {
    let batch = runtime
        .poll
        .poll_once(api)
        .await
        .map_err(VkPollError::Transport)?;
    crate::health::mark_vk_ok();
    let (ts, updates) = match batch {
        PollResult::Batch { ts, updates } => (ts, updates),
        PollResult::Refreshed => {
            return Ok(VkPollResult {
                processed: 0,
                history_lost: false,
            })
        }
        PollResult::HistoryLost => {
            return Ok(VkPollResult {
                processed: 0,
                history_lost: true,
            })
        }
    };
    let mut processed = 0;
    if !updates.is_empty() {
        let timezone: chrono_tz::Tz = settings.app_timezone.parse().map_err(|_| {
            VkPollError::Handler(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid APP_TIMEZONE",
            )))
        })?;
        let mut db = db.lock().await;
        let now = Utc::now();
        let now_naive = now.with_timezone(&timezone).naive_local();
        let now_text = now_naive.format("%Y-%m-%dT%H:%M:%S").to_string();
        let groups = GroupCatalog::new(load_groups(&db).map_err(VkPollError::Database)?);
        let teachers = load_targets(&db, "teacher").map_err(VkPollError::Database)?;
        let audiences = load_targets(&db, "audience").map_err(VkPollError::Database)?;
        let search = SearchCatalog::new(&teachers, &audiences);
        let snapshots: Vec<_> = database::latest_group_snapshots(&db, "current")
            .map_err(VkPollError::Handler)?
            .into_iter()
            .map(|row| row.content)
            .collect();
        let context = EngineContext {
            settings,
            groups: &groups,
            search: &search,
            group_snapshots: &snapshots,
            now: now_naive,
            timestamp: now.timestamp() as f64,
        };
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(VkPollError::Database)?;
        let mut fresh = Vec::new();
        for update in &updates {
            if runtime.dedup.seen(update) {
                continue;
            }
            let key = crate::vk_poll::dedup_key(update)
                .unwrap_or_else(|| format!("batch-{ts}-{processed}"));
            let actions = runtime
                .engine
                .handle(&tx, update, &context, &now_text)
                .map_err(VkPollError::Handler)?;
            if let Some(actions) = actions {
                enqueue_actions(&tx, &key, &actions, context.timestamp)
                    .map_err(VkPollError::Database)?;
            }
            fresh.push(update.clone());
            processed += 1;
        }
        tx.commit().map_err(VkPollError::Database)?;
        for update in &fresh {
            runtime.dedup.remember(update);
        }
    }
    runtime
        .poll
        .acknowledge(&ts)
        .map_err(VkPollError::Checkpoint)?;
    Ok(VkPollResult {
        processed,
        history_lost: false,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum VkRuntimeStop {
    Shutdown,
    HandlerFailure,
    StorageFailure,
    Authentication,
    Transport,
}

/// Ошибка обработчика останавливает цикл: событие не подтверждается, а
/// позиция не сдвигается, чтобы его можно было обработать после исправления.
pub async fn run_until_shutdown(
    runtime: &mut VkRuntime,
    api: &ApiTransport,
    db: &Mutex<Connection>,
    settings: &Settings,
    shutdown: &mut watch::Receiver<bool>,
) -> VkRuntimeStop {
    let mut retry_seconds = 1_u64;
    loop {
        if *shutdown.borrow() {
            return VkRuntimeStop::Shutdown;
        }
        let result = tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() { return VkRuntimeStop::Shutdown; }
                continue;
            }
            result = poll_once(runtime, api, db, settings) => result,
        };
        let delay = match result {
            Ok(result) => {
                retry_seconds = 1;
                if result.processed == 0 {
                    std::time::Duration::from_millis(250)
                } else {
                    continue;
                }
            }
            Err(VkPollError::Handler(_)) => return VkRuntimeStop::HandlerFailure,
            Err(VkPollError::Checkpoint(_)) | Err(VkPollError::Database(_)) => {
                return VkRuntimeStop::StorageFailure
            }
            // Код 5 — ключ доступа отозван: повтор не поможет, нужен новый токен.
            Err(VkPollError::Transport(DeliveryFailure::Vk { code: 5, .. })) => {
                return VkRuntimeStop::Authentication
            }
            Err(VkPollError::Transport(_)) => {
                let delay = std::time::Duration::from_secs(retry_seconds);
                retry_seconds = retry_seconds.saturating_mul(2).min(60);
                delay
            }
        };
        tokio::select! {
            changed = shutdown.changed() => if changed.is_err() || *shutdown.borrow() { return VkRuntimeStop::Shutdown; },
            _ = tokio::time::sleep(delay) => {},
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn group_id_is_read_from_every_known_response_shape() {
        assert_eq!(group_id_from(&json!({"id": 1})), Some(1));
        assert_eq!(group_id_from(&json!([{"id": 2}])), Some(2));
        assert_eq!(group_id_from(&json!({"groups": [{"id": 3}]})), Some(3));
        assert_eq!(group_id_from(&json!({"items": [{"id": 4}]})), Some(4));
        assert_eq!(group_id_from(&json!({"error": {"error_code": 5}})), None);
    }

    #[test]
    fn interactive_answers_expire_quickly() {
        assert_eq!(inline_ttl("messages.sendMessageEventAnswer"), 8.0);
        assert_eq!(inline_ttl("messages.send"), 86400.0);
    }
}
