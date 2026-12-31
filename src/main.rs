use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

use misis_rasp_core::config::Settings;
use misis_rasp_core::cron_sync::{
    run_baseline_cron, run_cleanup_cron, run_sync_cron, BaselineKind, BaselineSchedule,
    BaselineTrigger, CleanupSchedule, SyncSchedule, SyncTrigger,
};
use misis_rasp_core::database;
use misis_rasp_core::integrations::telegram_runtime;
use misis_rasp_core::notification::ApiTransport;
use misis_rasp_core::parser::ScheduleParser;
use misis_rasp_core::scheduler::Scheduler;
use misis_rasp_core::telegram_engine::{self, TelegramEngine};
use misis_rasp_core::telegram_poll::TelegramLongPoll;
use misis_rasp_core::vk_poll::VkLongPoll;
use misis_rasp_core::vk_runtime::{self, VkRuntime};
use misis_rasp_core::web_server::{create_router, AppState};

mod new_year;

/// Паузы перезапуска приёмников повторяют Python: Telegram 15 с, VK 5 с.
const TELEGRAM_RESTART: Duration = Duration::from_secs(15);
const VK_RESTART: Duration = Duration::from_secs(5);
const VK_SETUP_RETRY: Duration = Duration::from_secs(15);

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("Запуск сервиса misis-rasp-bot на Rust...");
    misis_rasp_core::admin_status::mark_started();

    let settings = Settings::from_env().unwrap_or_else(|e| {
        eprintln!("Ошибка загрузки конфигурации: {e}");
        std::process::exit(1);
    });

    println!("Подключение к базе данных {:?}", settings.database_path);
    let mut conn = rusqlite::Connection::open(&settings.database_path)?;
    database::initialize(&mut conn)?;
    telegram_engine::ensure_schema(&conn)?;
    misis_rasp_core::admin_tasks::ensure_schema(&conn)?;
    misis_rasp_core::broadcast_progress::ensure_schema(&conn)?;

    // Архивный backfill выполняется один раз при старте отдельным подключением,
    // чтобы не соревноваться за mutex веб-сервера и ботов.
    {
        let path = settings.database_path.clone();
        let timezone = settings.app_timezone.clone();
        std::thread::spawn(move || {
            let mut conn = match database::connect_existing(&path) {
                Ok(conn) => conn,
                Err(error) => {
                    eprintln!("Не удалось открыть базу для восстановления архива: {error}");
                    return;
                }
            };
            let Ok(tz) = timezone.parse::<chrono_tz::Tz>() else {
                eprintln!("Некорректная зона для восстановления архива: {timezone}");
                return;
            };
            match misis_rasp_core::archive_backfill::run_all(&mut conn, tz) {
                Ok(result) => println!(
                    "Восстановление архива завершено: обработано {}, пропущено {}",
                    result.processed, result.skipped
                ),
                Err(error) => eprintln!("Восстановление архива остановлено: {error}"),
            }
        });
    }
    // Сеть каждого фонового задания не должна удерживать mutex веб-сервера.
    // Все подключения работают с той же проверенной базой в режиме WAL.
    let schedule_conn = database::connect_existing(&settings.database_path)?;

    let db_mutex = Arc::new(Mutex::new(conn));
    // Синхронизация и эталоны остаются последовательными, чтобы не менять
    // порядок обработки расписания и сохранения контрольных точек.
    let db_schedule = Arc::new(Mutex::new(schedule_conn));
    let settings_arc = Arc::new(settings);

    let transport = Arc::new(ApiTransport::new(
        "https://api.telegram.org",
        "https://api.vk.com/method",
        settings_arc.telegram_bot_token.clone(),
        settings_arc.vk_bot_token.clone(),
        "5.131",
    )?);

    let scheduler = Arc::new(Scheduler::new((*settings_arc).clone(), transport.clone())?);

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

    for platform in ["telegram", "vk"] {
        for _ in 0..2 {
            let conn = database::connect_existing(&settings_arc.database_path)?;
            tokio::spawn(misis_rasp_core::notification::run_outbox_worker(
                conn,
                transport.clone(),
                platform,
                shutdown_rx.clone(),
            ));
        }
    }

    if settings_arc.new_year_2027_enabled {
        tokio::spawn(new_year::run(settings_arc.clone(), shutdown_rx.clone()));
    }

    // 2. Фоновый планировщик синхронизации расписания
    let sched_sync = scheduler.clone();
    let db_sync = db_schedule.clone();
    let (sync_tx, mut sync_rx) = tokio::sync::mpsc::channel(1);
    let sync_trigger = SyncTrigger::new(sync_tx);
    let sync_timezone = settings_arc.app_timezone.parse::<chrono_tz::Tz>()?;
    let sync_schedule = SyncSchedule::new()?;
    let cron_shutdown = shutdown_rx.clone();
    let baseline_shutdown = cron_shutdown.clone();
    let cleanup_shutdown = cron_shutdown.clone();
    let cron_trigger = sync_trigger.clone();
    let _sync_cron = tokio::spawn(async move {
        if run_sync_cron(
            sync_schedule,
            sync_timezone,
            cron_trigger,
            cron_shutdown.clone(),
        )
        .await
        .is_err()
        {
            eprintln!("Не удалось вычислить время следующей синхронизации");
        }
    });
    tokio::spawn(async move {
        let mut notify = false;
        loop {
            let now = chrono::Utc::now();
            let now_dt = sched_sync.local_time(now);
            let now_ts = now.timestamp() as f64;
            let mut db = db_sync.lock().await;
            match sched_sync
                .sync_active_sources(&mut db, now_dt, now_ts, notify)
                .await
            {
                Ok(Some(report)) => println!(
                    "Синхронизация расписания. Обновлено {}, с ошибками {}.",
                    report.updated, report.failed
                ),
                Ok(None) => {}
                Err(error) => eprintln!("Не удалось выполнить синхронизацию расписания: {error}"),
            }
            drop(db);
            if notify {
                sync_trigger.finished();
            }
            if sync_rx.recv().await.is_none() {
                break;
            }
            notify = true;
        }
    });

    // 3. Эталон в полночь и попытка восстановить пропущенные источники в 05:00.
    let baseline_schedule = BaselineSchedule::new()?;
    let (baseline_tx, mut baseline_rx) = tokio::sync::mpsc::channel(1);
    let baseline_trigger = BaselineTrigger::new(baseline_tx);
    let cron_baseline_trigger = baseline_trigger.clone();
    let _baseline_cron = tokio::spawn(async move {
        if run_baseline_cron(
            baseline_schedule,
            sync_timezone,
            cron_baseline_trigger,
            baseline_shutdown,
        )
        .await
        .is_err()
        {
            eprintln!("Не удалось вычислить время сохранения эталонов");
        }
    });
    let sched_daily = scheduler.clone();
    let db_daily = db_schedule.clone();
    tokio::spawn(async move {
        while let Some(kind) = baseline_rx.recv().await {
            let mut db = db_daily.lock().await;
            let now_dt = sched_daily.local_time(chrono::Utc::now());
            let result = match kind {
                BaselineKind::Daily => sched_daily.save_daily_baselines(&mut db, now_dt).await,
                BaselineKind::Fallback => {
                    sched_daily
                        .save_missing_daily_baselines(&mut db, now_dt)
                        .await
                }
            };
            if result.is_err() {
                eprintln!("Не удалось сохранить эталоны расписания");
            }
            baseline_trigger.finished();
        }
    });

    // Еженедельная очистка журналов по понедельникам в 04:30.
    let sched_cleanup = scheduler.clone();
    let db_cleanup = db_schedule.clone();
    let cleanup_schedule = CleanupSchedule::new()?;
    let (cleanup_tx, mut cleanup_rx) = tokio::sync::mpsc::channel(1);
    let cleanup_trigger = SyncTrigger::new(cleanup_tx);
    let cron_cleanup_trigger = cleanup_trigger.clone();
    let _cleanup_cron = tokio::spawn(async move {
        if run_cleanup_cron(
            cleanup_schedule,
            sync_timezone,
            cron_cleanup_trigger,
            cleanup_shutdown,
        )
        .await
        .is_err()
        {
            eprintln!("Не удалось вычислить время очистки журналов");
        }
    });
    tokio::spawn(async move {
        while cleanup_rx.recv().await.is_some() {
            let mut db = db_cleanup.lock().await;
            let now_str = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string();
            if sched_cleanup
                .cleanup_old_records(&db, 90, &now_str)
                .is_err()
            {
                eprintln!("Не удалось очистить устаревшие журналы");
            }
            #[cfg(target_os = "linux")]
            match misis_rasp_core::storage::outbox_maintenance::cleanup_batch(
                &mut db,
                chrono::Utc::now(),
                500,
            ) {
                Ok(result) => println!(
                    "Обслуживание outbox: удалено записей {}, файлов {}",
                    result.removed_rows, result.removed_files
                ),
                Err(error) => eprintln!("Обслуживание outbox не завершено: {error}"),
            }
            cleanup_trigger.finished();
        }
    });

    // 4. Приём Telegram и VK.
    let parser = Arc::new(ScheduleParser::new(
        &settings_arc.schedule_url,
        &settings_arc.university_schedule_url,
        Duration::from_secs(20),
        3,
        Duration::from_secs(1),
    )?);

    // Каталог групп нужен поиску и вводу группы. Пустая база заполняется при
    // старте, как ensure_loaded в Python; при недоступном сайте бот продолжает
    // работу с тем, что уже сохранено.
    {
        let cached = {
            let db = db_mutex.lock().await;
            misis_rasp_core::group_catalog::load_groups(&db)?
        };
        if cached.is_empty() {
            let college =
                misis_rasp_core::group_catalog::college_origin(&settings_arc.schedule_url);
            match misis_rasp_core::group_catalog::fetch_catalog(
                &parser,
                &college,
                &settings_arc.university_schedule_url,
                &cached,
            )
            .await
            {
                Ok(refresh) => {
                    let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string();
                    let mut db = db_mutex.lock().await;
                    misis_rasp_core::group_catalog::save_groups(&mut db, &refresh.groups, &now)?;
                    println!("Каталог групп загружен: {}", refresh.groups.len());
                    if !refresh.failed_departments.is_empty() {
                        eprintln!(
                            "Не загружены отделения: {}",
                            refresh.failed_departments.len()
                        );
                    }
                }
                Err(error) => eprintln!("Не удалось загрузить каталог групп: {error}"),
            }
        } else {
            println!("Каталог групп: {} записей из базы", cached.len());
        }
    }

    // Счётчики пар: JSON-конфиг переносится в таблицу-снимок для поиска.
    if settings_arc.lesson_counters_enabled {
        let db = db_mutex.lock().await;
        if let Ok(groups) = misis_rasp_core::group_catalog::load_groups(&db) {
            let catalog = misis_rasp_core::group_catalog::GroupCatalog::new(groups);
            let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string();
            match misis_rasp_core::lesson_counters::sync_config(
                &settings_arc.lesson_counters_path,
                &db,
                &catalog,
                &now,
            ) {
                Ok(deleted) if deleted > 0 => {
                    println!("Счётчики пар: удалено записей вне конфига: {deleted}")
                }
                Ok(_) => {}
                Err(error) => {
                    eprintln!("Не удалось синхронизировать конфиг счётчиков пар: {error}")
                }
            }
        }
    }

    // Справочники преподавателей и аудиторий заполняются один раз, затем
    // каталог групп обновляется раз в 90 дней и домётывает отделения каждые
    // 30 минут — расписание заданий как в Python.
    {
        let catalog_parser = parser.clone();
        let catalog_settings = settings_arc.clone();
        let catalog_db = db_mutex.clone();
        let catalog_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            let college =
                misis_rasp_core::group_catalog::college_origin(&catalog_settings.schedule_url);
            match misis_rasp_core::catalog_jobs::bootstrap_search_targets(
                &catalog_parser,
                &college,
                &catalog_settings.university_schedule_url,
                &catalog_db,
            )
            .await
            {
                Ok(0) => {}
                Ok(saved) => println!("Справочники поиска загружены: {saved}"),
                Err(error) => eprintln!("Не удалось загрузить справочники поиска: {error}"),
            }
            misis_rasp_core::catalog_jobs::run(
                catalog_parser,
                catalog_settings,
                catalog_db,
                catalog_shutdown,
            )
            .await;
        });
    }

    if settings_arc.telegram_bot_token.is_empty() {
        println!("TELEGRAM_BOT_TOKEN не задан. Приём Telegram не запускается.");
    }
    if settings_arc.vk_bot_token.is_empty() {
        println!("VK_BOT_TOKEN не задан. Приём VK не запускается.");
    }
    if !settings_arc.telegram_bot_token.is_empty() || !settings_arc.vk_bot_token.is_empty() {
        let api = transport.clone();
        let db = db_mutex.clone();
        let settings = settings_arc.clone();
        let parser = parser.clone();
        let shutdown = shutdown_rx.clone();
        // Приёмники держат подключение SQLite между сетевыми ожиданиями и
        // поэтому не обязаны быть Send. Выделенный однопоточный runtime
        // повторяет модель Python: боты не блокируют HTTP-сервер.
        std::thread::spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    eprintln!("Не удалось запустить runtime приёмников: {error}");
                    return;
                }
            };
            runtime.block_on(async move {
                let telegram = async {
                    if settings.telegram_bot_token.is_empty() {
                        return;
                    }
                    let mut shutdown = shutdown.clone();
                    let mut poll = TelegramLongPoll::new(25);
                    let mut engine = TelegramEngine::default();
                    loop {
                        if *shutdown.borrow() {
                            break;
                        }
                        let reason = telegram_runtime::run_until_shutdown(
                            &mut poll,
                            &api,
                            &mut engine,
                            &db,
                            &settings,
                            Some(&parser),
                            &mut shutdown,
                        )
                        .await;
                        if reason == telegram_runtime::RuntimeStop::Shutdown {
                            break;
                        }
                        eprintln!("Приём Telegram остановлен: {reason:?}. Перезапуск через 15 с.");
                        tokio::select! {
                            _ = tokio::time::sleep(TELEGRAM_RESTART) => {},
                            _ = shutdown.changed() => {},
                        }
                    }
                };
                let vk = async {
                    if settings.vk_bot_token.is_empty() {
                        return;
                    }
                    let mut shutdown = shutdown.clone();
                    let checkpoint = settings.database_path.with_extension("vk_polling.json");
                    loop {
                        if *shutdown.borrow() {
                            break;
                        }
                        let group_id = match vk_runtime::resolve_group_id(&api).await {
                            Ok(group_id) => group_id,
                            Err(_) => {
                                eprintln!(
                                    "Не удалось определить сообщество VK. Повтор через 15 с."
                                );
                                tokio::select! {
                                    _ = tokio::time::sleep(VK_SETUP_RETRY) => {},
                                    _ = shutdown.changed() => {},
                                }
                                continue;
                            }
                        };
                        let poll = match VkLongPoll::with_checkpoint(
                            group_id,
                            25,
                            checkpoint.clone(),
                        ) {
                            Ok(poll) => poll,
                            Err(error) => {
                                eprintln!(
                                    "Не удалось открыть позицию VK long poll: {error}. Повтор через 15 с."
                                );
                                tokio::select! {
                                    _ = tokio::time::sleep(VK_SETUP_RETRY) => {},
                                    _ = shutdown.changed() => {},
                                }
                                continue;
                            }
                        };
                        let mut runtime = VkRuntime::new(poll);
                        loop {
                            let reason = vk_runtime::run_until_shutdown(
                                &mut runtime, &api, &db, &settings, Some(&parser), &mut shutdown,
                            )
                            .await;
                            if reason == vk_runtime::VkRuntimeStop::Shutdown {
                                return;
                            }
                            eprintln!("Приём VK остановлен: {reason:?}. Перезапуск через 5 с.");
                            tokio::select! {
                                _ = tokio::time::sleep(VK_RESTART) => {},
                                _ = shutdown.changed() => {},
                            }
                            if *shutdown.borrow() {
                                return;
                            }
                        }
                    }
                };
                tokio::join!(telegram, vk);
            });
        });
    }

    // 5. Работник административных задач: перепарсинг и эталоны требуют сети,
    // поэтому выполняются вне транзакции события, а отчёт уходит в outbox.
    {
        let worker_db = Arc::new(Mutex::new(database::connect_existing(
            &settings_arc.database_path,
        )?));
        let worker_scheduler = scheduler.clone();
        let worker_shutdown = shutdown_rx.clone();
        std::thread::spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    eprintln!("Не удалось запустить runtime административных задач: {error}");
                    return;
                }
            };
            runtime.block_on(async move {
                let mut shutdown = worker_shutdown;
                loop {
                    tokio::select! {
                        changed = shutdown.changed() => {
                            if changed.is_err() || *shutdown.borrow() {
                                break;
                            }
                        }
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                    }
                    let claimed = {
                        let mut db = worker_db.lock().await;
                        misis_rasp_core::admin_tasks::claim_next(
                            &mut db,
                            chrono::Utc::now().timestamp() as f64,
                        )
                        .ok()
                        .flatten()
                    };
                    let Some(task) = claimed else { continue };
                    let now = chrono::Utc::now();
                    let (success, report) = match task.kind.as_str() {
                        "refresh" => {
                            let mut db = worker_db.lock().await;
                            match worker_scheduler
                                .sync_active_sources(
                                    &mut db,
                                    worker_scheduler.local_time(now),
                                    now.timestamp() as f64,
                                    true,
                                )
                                .await
                            {
                                Ok(Some(report)) => (
                                    report.updated > 0,
                                    format!(
                                        "Обновлено источников: {}. Не удалось обновить: {}.",
                                        report.updated, report.failed
                                    ),
                                ),
                                Ok(None) => (
                                    false,
                                    "Синхронизация расписания уже выполняется.".into(),
                                ),
                                Err(error) => (false, format!("Перепарсинг не удался: {error}")),
                            }
                        }
                        "baseline" => {
                            let mut db = worker_db.lock().await;
                            match worker_scheduler
                                .save_daily_baselines(&mut db, worker_scheduler.local_time(now))
                                .await
                            {
                                Ok(_) => (true, "Эталоны активных групп сохранены.".to_string()),
                                Err(error) => (false, format!("Эталоны не сохранены: {error}")),
                            }
                        }
                        "download_counters" | "download_db" => {
                            let (path, filename) = if task.kind == "download_db" {
                                (worker_scheduler.settings.database_path.clone(), "bot.db")
                            } else {
                                (
                                    worker_scheduler.settings.lesson_counters_path.clone(),
                                    "lesson_counters.json",
                                )
                            };
                            let send_path = if task.kind == "download_db" {
                                let target = path.with_extension("admin-export.db");
                                let _ = std::fs::remove_file(&target);
                                {
                                    let db = worker_db.lock().await;
                                    if db
                                        .execute(
                                            "VACUUM INTO ?",
                                            [target.to_string_lossy().to_string()],
                                        )
                                        .is_err()
                                    {
                                        eprintln!("Не удалось подготовить копию базы для выгрузки");
                                    }
                                }
                                target
                            } else {
                                path
                            };
                            let peer: i64 = task.chat_id.parse().unwrap_or(0);
                            let result = if task.platform == "vk" {
                                worker_scheduler
                                    .transport
                                    .send_vk_document(peer, &send_path, filename, "Выгрузка")
                                    .await
                            } else {
                                worker_scheduler
                                    .transport
                                    .send_telegram_document(peer, &send_path, filename, "Выгрузка")
                                    .await
                            };
                            if task.kind == "download_db" {
                                let _ = std::fs::remove_file(&send_path);
                            }
                            match result {
                                Ok(()) => (true, "Файл отправлен.".to_string()),
                                Err(error) => {
                                    (false, format!("Не удалось отправить файл: {error}"))
                                }
                            }
                        }
                        "cleandb" => {
                            let db = worker_db.lock().await;
                            let now_text = chrono::Utc::now()
                                .format("%Y-%m-%dT%H:%M:%S")
                                .to_string();
                            let html = task.platform == "telegram";
                            match misis_rasp_core::database::cleanup_database(&db, 14, &now_text) {
                                Ok(cleaned) => (
                                    true,
                                    if html {
                                        format!("<b>Очистка базы завершена!</b>\n\nУдалено устаревших записей: <b>{cleaned}</b>.")
                                    } else {
                                        format!("Очистка базы завершена!\n\nУдалено устаревших записей: {cleaned}.")
                                    },
                                ),
                                Err(error) => (false, format!("Очистка не завершена: {error}")),
                            }
                        }
                        "counter_sync" => (
                            false,
                            "Ручной подсчёт пар ещё не перенесён в Rust.".to_string(),
                        ),
                        kind if kind.starts_with("counter_sync:") => {
                            let offset = if kind.ends_with(":yesterday") { -1 } else { 0 };
                            let target = worker_scheduler.local_time(now).date()
                                + chrono::Duration::days(offset);
                            let mut db = worker_db.lock().await;
                            let result = misis_rasp_core::lesson_counters::sync_for_date(
                                &worker_scheduler.settings.lesson_counters_path,
                                &mut db,
                                &worker_scheduler.parser,
                                target,
                                worker_scheduler.local_time(now),
                            )
                            .await;
                            let html = task.platform == "telegram";
                            (
                                true,
                                misis_rasp_core::lesson_counters::format_sync_report(
                                    &result, target, html,
                                ),
                            )
                        }
                        other => (false, format!("Неизвестная задача: {other}")),
                    };
                    let timestamp = chrono::Utc::now().timestamp() as f64;
                    let mut db = worker_db.lock().await;
                    if misis_rasp_core::admin_tasks::finish(
                        &db, task.id, success, &report, timestamp,
                    )
                    .is_err()
                    {
                        eprintln!("Не удалось сохранить результат административной задачи");
                    }
                    let payload = if task.platform == "vk" {
                        serde_json::json!({
                            "peer_id": task.chat_id,
                            "message": misis_rasp_core::format::html_to_plain(&report),
                            "random_id": task.id,
                        })
                    } else {
                        serde_json::json!({
                            "chat_id": task.chat_id,
                            "text": report,
                            "parse_mode": "HTML"
                        })
                    };
                    let method = if task.platform == "vk" {
                        "messages.send"
                    } else {
                        "sendMessage"
                    };
                    let started =
                        db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate);
                    if let Ok(tx) = started {
                        let metadata = serde_json::json!({"campaign_type": "admin_task"});
                        let delivery = misis_rasp_core::outbox::Delivery {
                            id: &format!("admin-task:{}", task.id),
                            platform: &task.platform,
                            peer: &task.chat_id,
                            method,
                            payload: &payload,
                            metadata: &metadata,
                            ttl: 86400.0,
                        };
                        if misis_rasp_core::outbox::enqueue_in_transaction(
                            &tx,
                            &[delivery],
                            timestamp,
                        )
                        .is_ok()
                        {
                            let _ = tx.commit();
                        }
                    }
                }
            });
        });
    }

    // 6. Автоподсчёт пар: 23:20 и 23:50 за текущий день, 01:00 и 05:00 за
    // вчера, только при включённых счётчиках — как в Python.
    if settings_arc.lesson_counters_enabled {
        let counter_db = db_mutex.clone();
        let counter_settings = settings_arc.clone();
        let counter_parser = parser.clone();
        let counter_shutdown = shutdown_rx.clone();
        std::thread::spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    eprintln!("Не удалось запустить runtime счётчиков пар: {error}");
                    return;
                }
            };
            runtime.block_on(async move {
                const CRONS: [(&str, i64); 4] = [
                    ("20 23 * * *", 0),
                    ("50 23 * * *", 0),
                    ("0 1 * * *", -1),
                    ("0 5 * * *", -1),
                ];
                let tz: chrono_tz::Tz = match counter_settings.app_timezone.parse() {
                    Ok(tz) => tz,
                    Err(_) => return,
                };
                let patterns: Vec<(cron_parser::Schedule, i64)> = CRONS
                    .iter()
                    .filter_map(|(pattern, offset)| {
                        cron_parser::Schedule::parse(pattern)
                            .ok()
                            .map(|p| (p, *offset))
                    })
                    .collect();
                let mut shutdown = counter_shutdown;
                loop {
                    let local = chrono::Utc::now().with_timezone(&tz);
                    let next = patterns
                        .iter()
                        .filter_map(|(pattern, offset)| {
                            pattern
                                .next_after(&local)
                                .map(|time| (time.with_timezone(&chrono::Utc), *offset))
                        })
                        .min_by_key(|(time, _)| *time);
                    let Some((when, offset)) = next else { break };
                    let delay = (when - chrono::Utc::now())
                        .to_std()
                        .unwrap_or(std::time::Duration::ZERO);
                    tokio::select! {
                        changed = shutdown.changed() => {
                            if changed.is_err() || *shutdown.borrow() { break; }
                        }
                        _ = tokio::time::sleep(delay) => {}
                    }
                    let now_local = chrono::Utc::now().with_timezone(&tz).naive_local();
                    let target = now_local.date() + chrono::Duration::days(offset);
                    let mut db = counter_db.lock().await;
                    let result = misis_rasp_core::lesson_counters::sync_for_date(
                        &counter_settings.lesson_counters_path,
                        &mut db,
                        &counter_parser,
                        target,
                        now_local,
                    )
                    .await;
                    println!(
                        "Автоподсчёт пар за {}: учтено {}, пропущено {}, ошибок {}",
                        target,
                        result.processed.len(),
                        result.skipped_already_done.len(),
                        result.failed.len()
                    );
                }
            });
        });
    }

    // 7. Живой прогресс массовой рассылки: редактирует сообщение админа,
    // пока воркер отправляет очередь.
    {
        let progress_transport = transport.clone();
        let progress_db = db_mutex.clone();
        let progress_shutdown = shutdown_rx.clone();
        let progress_settings = settings_arc.clone();
        tokio::spawn(async move {
            misis_rasp_core::broadcast_progress::run_monitor(
                progress_settings,
                progress_transport,
                progress_db,
                progress_shutdown,
            )
            .await;
        });
    }

    // 8. Мониторинг служб: раз в пять минут проверяет сайт, базу и живость
    // приёмников, при смене состояния один раз пишет администраторам.
    {
        let monitor_settings = settings_arc.clone();
        let monitor_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            misis_rasp_core::health::run_monitor(monitor_settings, monitor_shutdown).await;
        });
    }

    // 9. Автоматическая выгрузка базы администратору раз в два дня.
    if let Some(admin_id) = settings_arc.admin_telegram_ids.first().copied() {
        let backup_db = db_mutex.clone();
        let mut backup_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            let period = Duration::from_secs(2 * 24 * 60 * 60);
            let mut interval =
                tokio::time::interval_at(tokio::time::Instant::now() + period, period);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    changed = backup_shutdown.changed() => {
                        if changed.is_err() || *backup_shutdown.borrow() { break; }
                    }
                    _ = interval.tick() => {}
                }
                let mut db = backup_db.lock().await;
                let now = chrono::Utc::now().timestamp() as f64;
                let started =
                    db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate);
                if let Ok(tx) = started {
                    if misis_rasp_core::admin_tasks::enqueue(
                        &tx,
                        "download_db",
                        "telegram",
                        &admin_id.to_string(),
                        now,
                    )
                    .is_ok()
                    {
                        let _ = tx.commit();
                    }
                }
            }
        });
    }

    // 10. Веб-сервер axum (порт 8000 или из PORT)
    let port = std::env::var("PORT")
        .unwrap_or_else(|_| "8000".into())
        .parse::<u16>()
        .unwrap_or(8000);
    let app_state = AppState {
        db: db_mutex.clone(),
        settings: settings_arc.clone(),
    };
    let router = create_router(app_state);
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    println!("Веб-сервер запущен на http://{addr}");

    let listener = tokio::net::TcpListener::bind(addr).await?;
    if std::env::var_os("RAILWAY_PUBLIC_DOMAIN").is_some() {
        let public = tokio::net::TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], 8081))).await?;
        let health = misis_rasp_core::web_server::public_health_router(&settings_arc);
        tokio::spawn(async move {
            if let Err(error) = axum::serve(public, health).await {
                eprintln!("Ошибка публичной проверки состояния: {error}");
            }
        });
    }
    let shutdown_notify = shutdown_tx.clone();
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            tokio::signal::ctrl_c().await.ok();
            println!("Получен сигнал завершения. Остановка сервиса...");
            let _ = shutdown_notify.send(true);
        })
        .await?;

    // Даём приёмникам завершить текущий запрос и не подтвердить незавершённое.
    tokio::time::sleep(Duration::from_secs(1)).await;
    Ok(())
}
