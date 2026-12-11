//! Фоновое обслуживание каталогов: заполнение справочников поиска и
//! периодическое обновление групп, как задания планировщика в Python.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use rusqlite::Connection;
use tokio::sync::{watch, Mutex};

use crate::{config::Settings, group_catalog, parser::ScheduleParser, search};

/// Python обновляет недоступные отделения каждые 30 минут; частота полного
/// обновления каталога задаётся `GROUP_CATALOG_REFRESH_DAYS`.
pub const DEPARTMENT_RETRY: Duration = Duration::from_secs(30 * 60);

fn now_text() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string()
}

/// Заполняет пустые справочники преподавателей и аудиторий. Заполненные
/// справочники не трогаются: сеть вызывается только при пустой базе.
pub async fn bootstrap_search_targets(
    parser: &ScheduleParser,
    college: &str,
    university: &str,
    db: &Mutex<Connection>,
) -> Result<usize, String> {
    let mut saved = 0;
    for kind in ["teacher", "audience"] {
        let cached = {
            let db = db.lock().await;
            search::load_targets(&db, kind).map_err(|error| error.to_string())?
        };
        if !cached.is_empty() {
            continue;
        }
        let pairs = search::fetch_pairs(parser, college, university, kind, &cached).await?;
        if pairs.is_empty() {
            continue;
        }
        let now = now_text();
        let mut db = db.lock().await;
        search::save_targets(&mut db, kind, &pairs, &now).map_err(|error| error.to_string())?;
        saved += pairs.len();
    }
    Ok(saved)
}

async fn refresh_groups(
    parser: &ScheduleParser,
    settings: &Settings,
    db: &Mutex<Connection>,
) -> Result<(usize, Vec<(i64, String)>), String> {
    let college = group_catalog::college_origin(&settings.schedule_url);
    let cached = {
        let db = db.lock().await;
        group_catalog::load_groups(&db).map_err(|error| error.to_string())?
    };
    let refresh =
        group_catalog::fetch_catalog(parser, &college, &settings.university_schedule_url, &cached)
            .await?;
    let now = now_text();
    let mut db = db.lock().await;
    group_catalog::save_groups(&mut db, &refresh.groups, &now)
        .map_err(|error| error.to_string())?;
    Ok((refresh.groups.len(), refresh.failed_departments))
}

async fn retry_departments(
    parser: &ScheduleParser,
    settings: &Settings,
    db: &Mutex<Connection>,
    failed: &[(i64, String)],
) -> Result<(usize, Vec<(i64, String)>), String> {
    let college = group_catalog::college_origin(&settings.schedule_url);
    let cached = {
        let db = db.lock().await;
        group_catalog::load_groups(&db).map_err(|error| error.to_string())?
    };
    let result = group_catalog::retry_departments(parser, &college, failed, &cached).await;
    if result.recovered {
        let now = now_text();
        let mut db = db.lock().await;
        group_catalog::save_groups(&mut db, &result.groups, &now)
            .map_err(|error| error.to_string())?;
    }
    Ok((result.groups.len(), result.remaining))
}

/// Запускается один раз на процесс. Останавливается по сигналу и не мешает
/// приёму событий: сеть выполняется вне блокировки SQLite.
pub async fn run(
    parser: Arc<ScheduleParser>,
    settings: Arc<Settings>,
    db: Arc<Mutex<Connection>>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut failed: Vec<(i64, String)> = Vec::new();
    let mut retry = tokio::time::interval_at(
        tokio::time::Instant::now() + DEPARTMENT_RETRY,
        DEPARTMENT_RETRY,
    );
    let refresh_period =
        Duration::from_secs((settings.group_catalog_refresh_days.max(1) as u64) * 24 * 60 * 60);
    let mut refresh =
        tokio::time::interval_at(tokio::time::Instant::now() + refresh_period, refresh_period);
    retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            _ = retry.tick() => {
                if failed.is_empty() {
                    continue;
                }
                match retry_departments(&parser, &settings, &db, &failed).await {
                    Ok((total, remaining)) => {
                        if remaining.len() < failed.len() {
                            println!("Каталог групп: отделения домётаны, всего {total}");
                        }
                        failed = remaining;
                    }
                    Err(error) => eprintln!("Не удалось доместь отделения каталога: {error}"),
                }
            }
            _ = refresh.tick() => {
                match refresh_groups(&parser, &settings, &db).await {
                    Ok((total, remaining)) => {
                        println!("Каталог групп обновлён: {total}");
                        failed = remaining;
                    }
                    Err(error) => eprintln!("Плановое обновление каталога групп не удалось: {error}"),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn periods_match_python_schedule() {
        let settings = Settings::from_map(&Default::default()).unwrap();
        assert_eq!(settings.group_catalog_refresh_days, 90);
        assert_eq!(DEPARTMENT_RETRY.as_secs(), 30 * 60);
    }

    #[tokio::test]
    async fn bootstrap_keeps_cached_targets_and_does_not_touch_network() {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut conn).unwrap();
        search::save_targets(
            &mut conn,
            "teacher",
            &[("Иванов И. И.".into(), "http://college/raspprep/1".into())],
            "now",
        )
        .unwrap();
        search::save_targets(
            &mut conn,
            "audience",
            &[("101".into(), "http://college/raspAud/1".into())],
            "now",
        )
        .unwrap();
        let db = Mutex::new(conn);
        let parser = ScheduleParser::new(
            "http://127.0.0.1:1",
            "",
            Duration::from_millis(50),
            1,
            Duration::ZERO,
        )
        .unwrap();
        let saved = bootstrap_search_targets(&parser, "http://127.0.0.1:1", "", &db)
            .await
            .unwrap();
        assert_eq!(saved, 0);
        let db = db.lock().await;
        assert_eq!(search::load_targets(&db, "teacher").unwrap().len(), 1);
        assert_eq!(search::load_targets(&db, "audience").unwrap().len(), 1);
    }

    #[tokio::test]
    async fn unavailable_site_leaves_empty_catalog_empty() {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut conn).unwrap();
        let db = Mutex::new(conn);
        let parser = ScheduleParser::new(
            "http://127.0.0.1:1",
            "",
            Duration::from_millis(50),
            1,
            Duration::ZERO,
        )
        .unwrap();
        let result = bootstrap_search_targets(&parser, "http://127.0.0.1:1", "", &db).await;
        assert!(result.is_err());
        let db = db.lock().await;
        assert!(search::load_targets(&db, "teacher").unwrap().is_empty());
    }
}
