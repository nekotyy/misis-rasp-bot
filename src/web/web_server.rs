use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, Request, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, patch, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::Mutex;
use tower_http::cors::{Any, CorsLayer};

use crate::account::{
    add_subscription, confirm_link, create_link_request, get_or_create_account,
    remove_subscription, unlink_identity, update_preferences, update_subscription,
    AccountSubscription, Preferences,
};
use crate::config::Settings;
use crate::miniapp_auth::{
    authenticate_session, create_session, revoke_session, verify_telegram_init_data,
    verify_vk_launch_params,
};
use crate::web_security::verify_password;

#[derive(Clone)]
pub struct AppState {
    pub db: Arc<Mutex<rusqlite::Connection>>,
    pub settings: Arc<Settings>,
}

// The Rust admin does not yet implement the Python admin's authentication,
// session, CSRF and audit protections. Keep every admin handler inaccessible
// until those protections are implemented and verified together.
async fn admin_unavailable(_request: Request<axum::body::Body>, _next: Next) -> StatusCode {
    StatusCode::SERVICE_UNAVAILABLE
}

pub fn public_health_router(settings: &Settings) -> Router {
    let telegram = !settings.telegram_bot_token.is_empty();
    let vk = !settings.vk_bot_token.is_empty();
    Router::new().route(
        "/health",
        get(move || async move {
            let telegram_ok =
                !telegram || crate::health::telegram_age_seconds().is_some_and(|age| age <= 120);
            let vk_ok = !vk || crate::health::vk_age_seconds().is_some_and(|age| age <= 120);
            if (telegram || vk) && telegram_ok && vk_ok {
                StatusCode::OK
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            }
        }),
    )
}

pub fn create_router(state: AppState) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    let admin = Router::new()
        .route("/", get(admin_index))
        .route("/login", get(admin_login_page).post(admin_login_post))
        .route("/logout", post(admin_logout_post))
        .route("/api/metrics", get(admin_metrics))
        .route("/control", get(admin_control_page))
        .route("/control/broadcast", post(admin_control_broadcast))
        .route(
            "/api/admin/schedule/import-json",
            post(admin_import_schedule_json),
        )
        .route_layer(middleware::from_fn(admin_unavailable));

    Router::new()
        // Health check
        .route("/health", get(health_check))
        .route("/api/health", get(health_check))
        // Mini App Auth
        .route("/api/miniapp/v1/auth/telegram", post(auth_telegram))
        .route("/api/miniapp/v1/auth/vk", post(auth_vk))
        .route("/api/miniapp/v1/auth/logout", post(auth_logout))
        // Mini App Profile & Subscriptions
        .route("/api/miniapp/v1/me", get(get_profile))
        .route("/api/miniapp/v1/me/preferences", patch(patch_preferences))
        .route("/api/miniapp/v1/groups", get(list_groups))
        .route("/api/miniapp/v1/me/subscriptions", post(post_subscription))
        .route(
            "/api/miniapp/v1/me/subscriptions/:sub_id",
            patch(patch_subscription).delete(del_subscription),
        )
        .route("/api/miniapp/v1/account-links", post(create_account_link))
        .route(
            "/api/miniapp/v1/account-links/confirm",
            post(confirm_account_link),
        )
        .route(
            "/api/miniapp/v1/me/identities/:platform",
            axum::routing::delete(unlink_identity_handler),
        )
        .route(
            "/api/miniapp/v1/avatar/:platform/:user_id",
            get(get_user_avatar),
        )
        // Mini App Schedule & History
        .route("/api/miniapp/v1/schedule", get(get_schedule))
        .route("/api/miniapp/v1/history", get(get_history))
        // Mini App Telemetry
        .route("/api/miniapp/v1/telemetry/session", post(telemetry_session))
        .route("/api/miniapp/v1/telemetry/ping", post(telemetry_ping))
        .route("/api/miniapp/v1/telemetry/event", post(telemetry_event))
        .merge(admin)
        .layer(cors)
        .with_state(state)
}

// ----------------- Handlers -----------------

async fn health_check() -> impl IntoResponse {
    Json(json!({"status": "ok", "version": env!("CARGO_PKG_VERSION")}))
}

#[derive(Deserialize)]
pub struct AuthTelegramPayload {
    pub init_data: String,
}

async fn auth_telegram(
    State(state): State<AppState>,
    Json(payload): Json<AuthTelegramPayload>,
) -> Response {
    let now = chrono::Utc::now();
    let verified = verify_telegram_init_data(
        &payload.init_data,
        &state.settings.telegram_bot_token,
        86400,
        now.timestamp(),
    );

    let Some(user) = verified else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Invalid initData"})),
        )
            .into_response();
    };

    let mut db = state.db.lock().await;
    let now_str = now.format("%Y-%m-%dT%H:%M:%S").to_string();

    let account_id = match db.transaction() {
        Ok(tx) => {
            let id = get_or_create_account(
                &tx,
                "telegram",
                user.user_id,
                user.username.as_deref(),
                user.first_name.as_deref(),
                &now_str,
            );
            match id {
                Ok(account_id) if tx.commit().is_ok() => account_id,
                _ => return (StatusCode::INTERNAL_SERVER_ERROR, "Database error").into_response(),
            }
        }
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "Database error").into_response(),
    };

    let token = match create_session(&db, &account_id, "telegram", user.user_id, 86400 * 30, now) {
        Ok(t) => t,
        Err(_) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, "Session creation failed").into_response()
        }
    };

    Json(json!({
        "token": token,
        "account_id": account_id,
        "platform": "telegram",
        "user_id": user.user_id,
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct AuthVkPayload {
    pub launch_params: String,
}

async fn auth_vk(State(state): State<AppState>, Json(payload): Json<AuthVkPayload>) -> Response {
    let verified =
        verify_vk_launch_params(&payload.launch_params, &state.settings.vk_miniapp_secret);

    let Some(user) = verified else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Invalid launch_params"})),
        )
            .into_response();
    };

    let now = chrono::Utc::now();
    let mut db = state.db.lock().await;
    let now_str = now.format("%Y-%m-%dT%H:%M:%S").to_string();

    let account_id = match db.transaction() {
        Ok(tx) => {
            let id = get_or_create_account(&tx, "vk", user.user_id, None, None, &now_str);
            match id {
                Ok(account_id) if tx.commit().is_ok() => account_id,
                _ => return (StatusCode::INTERNAL_SERVER_ERROR, "Database error").into_response(),
            }
        }
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "Database error").into_response(),
    };

    let token = match create_session(&db, &account_id, "vk", user.user_id, 86400 * 30, now) {
        Ok(t) => t,
        Err(_) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, "Session creation failed").into_response()
        }
    };

    Json(json!({
        "token": token,
        "account_id": account_id,
        "platform": "vk",
        "user_id": user.user_id,
    }))
    .into_response()
}

fn extract_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("Authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|h| {
            h.strip_prefix("Bearer ")
                .or_else(|| h.strip_prefix("bearer "))
        })
        .map(str::trim)
}

async fn auth_logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(token) = extract_token(&headers) else {
        return (StatusCode::UNAUTHORIZED, "Missing token").into_response();
    };

    let db = state.db.lock().await;
    let now_str = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string();
    let _ = revoke_session(&db, token, &now_str);

    Json(json!({"status": "ok"})).into_response()
}

async fn get_profile(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(token) = extract_token(&headers) else {
        return (StatusCode::UNAUTHORIZED, "Missing token").into_response();
    };

    let db = state.db.lock().await;
    let now_str = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string();

    let auth = match authenticate_session(&db, token, &now_str) {
        Ok(Some(a)) => a,
        _ => return (StatusCode::UNAUTHORIZED, "Invalid session").into_response(),
    };

    let (account_id, platform, user_id) = auth;

    // Считываем настройки аккаунта
    let account_row = db.query_row(
        "SELECT theme, accent, density, reduced_motion, notifications_enabled FROM accounts WHERE id = ?",
        [&account_id],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, bool>(3)?,
                r.get::<_, bool>(4)?,
            ))
        },
    );

    let (theme, accent, density, reduced_motion, notifications_enabled) = match account_row {
        Ok(t) => t,
        Err(_) => return (StatusCode::NOT_FOUND, "Account not found").into_response(),
    };

    // Считываем подписки
    let mut stmt = match db.prepare(
        "SELECT id, subscription_type, subscription_key, subscription_title, subscription_url, group_name, schedule_id, university_subgroup, is_primary, notifications_enabled FROM account_subscriptions WHERE account_id = ? ORDER BY id ASC",
    ) {
        Ok(s) => s,
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "Database error").into_response(),
    };

    let sub_rows = stmt.query_map([&account_id], |r| {
        Ok(json!({
            "id": r.get::<_, i64>(0)?,
            "subscription_type": r.get::<_, String>(1)?,
            "subscription_key": r.get::<_, String>(2)?,
            "subscription_title": r.get::<_, Option<String>>(3)?,
            "subscription_url": r.get::<_, Option<String>>(4)?,
            "group_name": r.get::<_, Option<String>>(5)?,
            "schedule_id": r.get::<_, Option<i64>>(6)?,
            "university_subgroup": r.get::<_, i64>(7)?,
            "is_primary": r.get::<_, bool>(8)?,
            "notifications_enabled": r.get::<_, bool>(9)?,
        }))
    });

    let subscriptions: Vec<Value> = sub_rows
        .ok()
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default();

    Json(json!({
        "account": {
            "id": account_id,
            "theme": theme,
            "accent": accent,
            "density": density,
            "reduced_motion": reduced_motion,
            "notifications_enabled": notifications_enabled,
        },
        "identity": {
            "platform": platform,
            "user_id": user_id,
        },
        "subscriptions": subscriptions,
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct PatchPreferencesPayload {
    pub theme: Option<String>,
    pub accent: Option<String>,
    pub density: Option<String>,
    pub reduced_motion: Option<bool>,
    pub notifications_enabled: Option<bool>,
}

async fn patch_preferences(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<PatchPreferencesPayload>,
) -> Response {
    let Some(token) = extract_token(&headers) else {
        return (StatusCode::UNAUTHORIZED, "Missing token").into_response();
    };

    let mut db = state.db.lock().await;
    let now_str = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string();

    let auth = match authenticate_session(&db, token, &now_str) {
        Ok(Some(a)) => a,
        _ => return (StatusCode::UNAUTHORIZED, "Invalid session").into_response(),
    };

    let (account_id, _, _) = auth;

    let prefs = Preferences {
        theme: payload.theme.as_deref(),
        accent: payload.accent.as_deref(),
        density: payload.density.as_deref(),
        reduced_motion: payload.reduced_motion,
        notifications_enabled: payload.notifications_enabled,
    };

    let updated = match db.transaction() {
        Ok(tx) => {
            let res = update_preferences(&tx, &account_id, &prefs, &now_str);
            res.is_ok() && tx.commit().is_ok()
        }
        Err(_) => false,
    };

    if !updated {
        return (StatusCode::BAD_REQUEST, "Update preferences failed").into_response();
    }

    Json(json!({"status": "ok"})).into_response()
}

#[derive(Deserialize)]
struct GroupQuery {
    #[serde(default)]
    query: String,
}

async fn list_groups(State(state): State<AppState>, Query(params): Query<GroupQuery>) -> Response {
    let db = state.db.lock().await;
    let query = crate::subscription::normalize_group(&params.query);
    let mut stmt =
        match db.prepare("SELECT group_name, schedule_id FROM groups ORDER BY group_name ASC") {
            Ok(s) => s,
            Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "Database error").into_response(),
        };

    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?))
    });
    let Ok(rows) = rows else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Database error").into_response();
    };
    let mut groups = Vec::new();
    for row in rows {
        let Ok((name, id)) = row else {
            return (StatusCode::INTERNAL_SERVER_ERROR, "Database error").into_response();
        };
        if query.is_empty() || crate::subscription::normalize_group(&name).contains(&query) {
            let group = crate::subscription::group_subscription(&name, id);
            groups.push(json!({
                "group_name": name,
                "schedule_id": id,
                "source_key": group.subscription_key,
            }));
        }
    }
    Json(groups).into_response()
}

#[derive(Deserialize)]
pub struct AddSubscriptionPayload {
    #[serde(default)]
    pub subscription_type: String,
    #[serde(default)]
    pub subscription_key: String,
    pub subscription_title: Option<String>,
    pub subscription_url: Option<String>,
    pub group_name: Option<String>,
    pub schedule_id: Option<i64>,
    pub university_subgroup: Option<i64>,
    pub is_primary: Option<bool>,
    pub notifications_enabled: Option<bool>,
}

async fn post_subscription(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<AddSubscriptionPayload>,
) -> Response {
    let Some(token) = extract_token(&headers) else {
        return (StatusCode::UNAUTHORIZED, "Missing token").into_response();
    };

    let mut db = state.db.lock().await;
    let now_str = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string();

    let auth = match authenticate_session(&db, token, &now_str) {
        Ok(Some(a)) => a,
        _ => return (StatusCode::UNAUTHORIZED, "Invalid session").into_response(),
    };

    let (account_id, _, _) = auth;

    let mut payload = payload;
    if payload.subscription_type.is_empty() || payload.subscription_key.is_empty() {
        let Some(name) = payload
            .group_name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
        else {
            return (StatusCode::BAD_REQUEST, "Missing group name").into_response();
        };
        if !matches!(payload.subscription_type.as_str(), "" | "group") {
            return (StatusCode::BAD_REQUEST, "Missing subscription key").into_response();
        }
        let group = crate::subscription::group_subscription(name, payload.schedule_id);
        if !payload.subscription_key.is_empty()
            && payload.subscription_key != group.subscription_key
        {
            return (StatusCode::BAD_REQUEST, "Group key mismatch").into_response();
        }
        payload.subscription_type = group.subscription_type;
        payload.subscription_key = group.subscription_key;
    }
    let sub = AccountSubscription {
        subscription_type: &payload.subscription_type,
        key: &payload.subscription_key,
        title: payload.subscription_title.as_deref(),
        url: payload.subscription_url.as_deref(),
        group_name: payload.group_name.as_deref(),
        schedule_id: payload.schedule_id,
        subgroup: payload.university_subgroup.unwrap_or(0),
        primary: payload.is_primary.unwrap_or(false),
        notifications: payload.notifications_enabled.unwrap_or(true),
    };

    let sub_id = match db.transaction() {
        Ok(tx) => {
            let res = add_subscription(&tx, &account_id, &sub, &now_str);
            if let Ok(id) = res {
                if tx.commit().is_ok() {
                    Some(id)
                } else {
                    None
                }
            } else {
                None
            }
        }
        Err(_) => None,
    };

    match sub_id {
        Some(id) => Json(json!({"id": id, "status": "created"})).into_response(),
        None => (StatusCode::BAD_REQUEST, "Failed to add subscription").into_response(),
    }
}

#[derive(Deserialize)]
pub struct PatchSubscriptionPayload {
    pub is_primary: Option<bool>,
    pub university_subgroup: Option<i64>,
    pub notifications_enabled: Option<bool>,
}

async fn patch_subscription(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(sub_id): Path<i64>,
    Json(payload): Json<PatchSubscriptionPayload>,
) -> Response {
    let Some(token) = extract_token(&headers) else {
        return (StatusCode::UNAUTHORIZED, "Missing token").into_response();
    };

    let mut db = state.db.lock().await;
    let now_str = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string();

    let auth = match authenticate_session(&db, token, &now_str) {
        Ok(Some(a)) => a,
        _ => return (StatusCode::UNAUTHORIZED, "Invalid session").into_response(),
    };

    let (account_id, _, _) = auth;

    let updated = match db.transaction() {
        Ok(tx) => {
            let res = update_subscription(
                &tx,
                &account_id,
                sub_id,
                payload.is_primary,
                payload.university_subgroup,
                payload.notifications_enabled,
                &now_str,
            );
            res.unwrap_or(false) && tx.commit().is_ok()
        }
        Err(_) => false,
    };

    if updated {
        Json(json!({"status": "updated"})).into_response()
    } else {
        (StatusCode::NOT_FOUND, "Subscription not found").into_response()
    }
}

async fn del_subscription(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(sub_id): Path<i64>,
) -> Response {
    let Some(token) = extract_token(&headers) else {
        return (StatusCode::UNAUTHORIZED, "Missing token").into_response();
    };

    let mut db = state.db.lock().await;
    let now_str = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string();

    let auth = match authenticate_session(&db, token, &now_str) {
        Ok(Some(a)) => a,
        _ => return (StatusCode::UNAUTHORIZED, "Invalid session").into_response(),
    };

    let (account_id, _, _) = auth;

    let removed = match db.transaction() {
        Ok(tx) => {
            let res = remove_subscription(&tx, &account_id, sub_id);
            res.unwrap_or(false) && tx.commit().is_ok()
        }
        Err(_) => false,
    };

    if removed {
        Json(json!({"status": "deleted"})).into_response()
    } else {
        (StatusCode::NOT_FOUND, "Subscription not found").into_response()
    }
}

#[derive(Deserialize)]
pub struct ConfirmLinkPayload {
    pub token: String,
    #[serde(default)]
    pub primary_choice: Option<String>,
}

async fn create_account_link(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(token) = extract_token(&headers) else {
        return (StatusCode::UNAUTHORIZED, "Missing token").into_response();
    };
    let mut db = state.db.lock().await;
    let now_str = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string();
    let auth = match authenticate_session(&db, token, &now_str) {
        Ok(Some(a)) => a,
        _ => return (StatusCode::UNAUTHORIZED, "Invalid session").into_response(),
    };
    let (account_id, platform, user_id) = auth;
    let created = match db.transaction() {
        Ok(tx) => match create_link_request(
            &tx,
            &account_id,
            &platform,
            user_id,
            300,
            chrono::Utc::now(),
        ) {
            Ok((raw_token, expires_at)) if tx.commit().is_ok() => Some((raw_token, expires_at)),
            _ => None,
        },
        Err(_) => None,
    };
    match created {
        Some((token, expires_at)) => {
            Json(json!({"token": token, "expires_at": expires_at})).into_response()
        }
        None => (StatusCode::INTERNAL_SERVER_ERROR, "Link request failed").into_response(),
    }
}

async fn confirm_account_link(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<ConfirmLinkPayload>,
) -> Response {
    let Some(token) = extract_token(&headers) else {
        return (StatusCode::UNAUTHORIZED, "Missing token").into_response();
    };
    let mut db = state.db.lock().await;
    let now_str = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string();
    let auth = match authenticate_session(&db, token, &now_str) {
        Ok(Some(a)) => a,
        _ => return (StatusCode::UNAUTHORIZED, "Invalid session").into_response(),
    };
    let (_, platform, user_id) = auth;
    let choice = payload.primary_choice.as_deref().unwrap_or("initiator");
    let confirmed = match db.transaction() {
        Ok(tx) => {
            confirm_link(
                &tx,
                &payload.token,
                &platform,
                user_id,
                choice,
                chrono::Utc::now(),
            )
            .unwrap_or(false)
                && tx.commit().is_ok()
        }
        Err(_) => false,
    };
    if confirmed {
        Json(json!({"success": true})).into_response()
    } else {
        (
            StatusCode::BAD_REQUEST,
            "Не удалось связать аккаунты (код истёк, неверен или аккаунты совпадают)",
        )
            .into_response()
    }
}

async fn unlink_identity_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(platform): Path<String>,
) -> Response {
    let Some(token) = extract_token(&headers) else {
        return (StatusCode::UNAUTHORIZED, "Missing token").into_response();
    };
    let mut db = state.db.lock().await;
    let now_str = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string();
    let auth = match authenticate_session(&db, token, &now_str) {
        Ok(Some(a)) => a,
        _ => return (StatusCode::UNAUTHORIZED, "Invalid session").into_response(),
    };
    let (account_id, _, _) = auth;
    let result = match db.transaction() {
        Ok(tx) => {
            let outcome = unlink_identity(&tx, &account_id, &platform, chrono::Utc::now());
            match outcome {
                Ok(new_account_id) if tx.commit().is_ok() => Ok(new_account_id),
                Ok(_) => Err("Не удалось сохранить отвязку".to_string()),
                Err(error) => Err(error.to_string()),
            }
        }
        Err(error) => Err(error.to_string()),
    };
    match result {
        Ok(new_account_id) => {
            Json(json!({"success": true, "new_account_id": new_account_id})).into_response()
        }
        Err(error) => (StatusCode::BAD_REQUEST, error).into_response(),
    }
}

#[derive(serde::Deserialize)]
pub struct AvatarQuery {
    #[serde(default)]
    pub v: Option<String>,
}

#[derive(Clone)]
struct AvatarEntry {
    at: f64,
    unique_id: String,
    bytes: Vec<u8>,
    content_type: String,
}

fn avatar_cache() -> &'static std::sync::Mutex<std::collections::HashMap<String, AvatarEntry>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, AvatarEntry>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn avatar_response(headers: &HeaderMap, entry: &AvatarEntry, now: f64) -> Response {
    let etag = format!("\"{}\"", entry.unique_id);
    let not_modified = headers
        .get("if-none-match")
        .and_then(|value| value.to_str().ok())
        == Some(etag.as_str());
    let cache_control = "no-cache, must-revalidate";
    if not_modified {
        return (
            StatusCode::NOT_MODIFIED,
            [("Cache-Control", cache_control), ("ETag", etag.as_str())],
        )
            .into_response();
    }
    let body = axum::body::Body::from(entry.bytes.clone());
    let mut response = Response::new(body);
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        entry
            .content_type
            .parse()
            .unwrap_or(axum::http::HeaderValue::from_static("image/jpeg")),
    );
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static(cache_control),
    );
    if let Ok(value) = etag.parse() {
        response
            .headers_mut()
            .insert(axum::http::header::ETAG, value);
    }
    let _ = now;
    response
}

async fn get_user_avatar(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((platform, user_id)): Path<(String, i64)>,
    axum::extract::Query(_query): axum::extract::Query<AvatarQuery>,
) -> Response {
    let cache_key = format!("{platform}:{user_id}");
    let now = chrono::Utc::now().timestamp() as f64;
    if let Ok(cache) = avatar_cache().lock() {
        if let Some(entry) = cache.get(&cache_key) {
            if now - entry.at < 20.0 {
                let entry = entry.clone();
                return avatar_response(&headers, &entry, now);
            }
        }
    }
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(4))
        .build()
    {
        Ok(client) => client,
        Err(_) => return (StatusCode::NOT_FOUND, "Avatar unavailable").into_response(),
    };
    let fetched = if platform == "telegram" && !state.settings.telegram_bot_token.is_empty() {
        fetch_telegram_avatar(&client, &state.settings.telegram_bot_token, user_id).await
    } else if platform == "vk" && !state.settings.vk_bot_token.is_empty() {
        fetch_vk_avatar(&client, &state.settings.vk_bot_token, user_id).await
    } else {
        None
    };
    match fetched {
        Some((unique_id, bytes, content_type)) => {
            let entry = AvatarEntry {
                at: now,
                unique_id,
                bytes,
                content_type,
            };
            if let Ok(mut cache) = avatar_cache().lock() {
                if cache.len() > 500 {
                    cache.clear();
                }
                cache.insert(cache_key, entry.clone());
            }
            avatar_response(&headers, &entry, now)
        }
        None => (StatusCode::NOT_FOUND, "Avatar not found").into_response(),
    }
}

async fn fetch_telegram_avatar(
    client: &reqwest::Client,
    token: &str,
    user_id: i64,
) -> Option<(String, Vec<u8>, String)> {
    let photos: Value = client
        .get(format!(
            "https://api.telegram.org/bot{token}/getUserProfilePhotos"
        ))
        .query(&[("user_id", user_id.to_string()), ("limit", "1".to_string())])
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    let photo = photos
        .pointer("/result/photos/0")?
        .as_array()?
        .last()?
        .clone();
    let file_id = photo.get("file_id")?.as_str()?;
    let unique_id = photo
        .get("file_unique_id")
        .and_then(Value::as_str)
        .unwrap_or(file_id)
        .to_string();
    let file: Value = client
        .get(format!("https://api.telegram.org/bot{token}/getFile"))
        .query(&[("file_id", file_id)])
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    let path = file.pointer("/result/file_path")?.as_str()?;
    let response = client
        .get(format!("https://api.telegram.org/file/bot{token}/{path}"))
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("image/jpeg")
        .to_string();
    let bytes = response.bytes().await.ok()?.to_vec();
    Some((unique_id, bytes, content_type))
}

async fn fetch_vk_avatar(
    client: &reqwest::Client,
    token: &str,
    user_id: i64,
) -> Option<(String, Vec<u8>, String)> {
    let value: Value = client
        .get("https://api.vk.com/method/users.get")
        .query(&[
            ("user_ids", user_id.to_string()),
            (
                "fields",
                "photo_200,photo_100,photo_max_orig,has_photo".into(),
            ),
            ("access_token", token.to_string()),
            ("v", "5.199".to_string()),
        ])
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    let user = value.get("response")?.as_array()?.first()?.clone();
    let has_photo = user.get("has_photo").and_then(Value::as_i64).unwrap_or(1);
    let url = ["photo_200", "photo_max_orig", "photo_100"]
        .iter()
        .find_map(|key| user.get(*key).and_then(Value::as_str))?;
    if has_photo == 0 || url.contains("camera_") || url.is_empty() {
        return None;
    }
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(url.as_bytes());
    let unique_id: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    let response = client.get(url).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("image/jpeg")
        .to_string();
    let bytes = response.bytes().await.ok()?.to_vec();
    Some((unique_id, bytes, content_type))
}

async fn get_schedule(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(token) = extract_token(&headers) else {
        return (StatusCode::UNAUTHORIZED, "Missing token").into_response();
    };

    let db = state.db.lock().await;
    let now_str = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string();

    let auth = match authenticate_session(&db, token, &now_str) {
        Ok(Some(a)) => a,
        _ => return (StatusCode::UNAUTHORIZED, "Invalid session").into_response(),
    };

    let (account_id, _, _) = auth;

    // Находим основную подписку
    let primary: Option<(Option<i64>, Option<String>)> = db
        .query_row(
            "SELECT schedule_id, subscription_key FROM account_subscriptions WHERE account_id = ? AND is_primary = 1 LIMIT 1",
            [&account_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();

    let (schedule_id, subscription_key) = match primary {
        Some((sid, skey)) => (sid, skey),
        None => (None, None),
    };

    let snapshot =
        crate::database::latest_snapshot(&db, "current", schedule_id, subscription_key.as_deref());

    match snapshot {
        Ok(Some(stored)) => Json(json!({
            "group_name": stored.group_name,
            "fetched_at": stored.fetched_at,
            "days": stored.content.days,
        }))
        .into_response(),
        _ => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Schedule not found"})),
        )
            .into_response(),
    }
}

async fn get_history(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(token) = extract_token(&headers) else {
        return (StatusCode::UNAUTHORIZED, "Missing token").into_response();
    };

    let db = state.db.lock().await;
    let now_str = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string();

    let auth = match authenticate_session(&db, token, &now_str) {
        Ok(Some(a)) => a,
        _ => return (StatusCode::UNAUTHORIZED, "Invalid session").into_response(),
    };

    let (account_id, _, _) = auth;

    let sub_key: Option<String> = db
        .query_row(
            "SELECT subscription_key FROM account_subscriptions WHERE account_id = ? AND is_primary = 1 LIMIT 1",
            [&account_id],
            |r| r.get(0),
        )
        .ok();

    let Some(key) = sub_key else {
        return Json(json!({"events": []})).into_response();
    };

    let mut stmt = match db.prepare(
        "SELECT id, message, changed_dates_json, created_at FROM change_events WHERE source_key = ? ORDER BY id DESC LIMIT 50",
    ) {
        Ok(s) => s,
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "Database error").into_response(),
    };

    let rows = stmt.query_map([&key], |r| {
        Ok(json!({
            "id": r.get::<_, i64>(0)?,
            "message": r.get::<_, String>(1)?,
            "changed_dates": serde_json::from_str::<Value>(&r.get::<_, String>(2)?).unwrap_or(json!([])),
            "created_at": r.get::<_, String>(3)?,
        }))
    });

    let events: Vec<Value> = rows
        .ok()
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default();
    Json(json!({"events": events})).into_response()
}

// Telemetry handlers
#[derive(Deserialize)]
pub struct TelemetrySessionPayload {
    pub session_id: String,
    #[serde(default = "default_platform")]
    pub platform: String,
    pub user_id: Option<i64>,
    pub account_id: Option<String>,
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default = "default_scale")]
    pub scale: i64,
    pub active_group: Option<String>,
    pub initial_page: Option<String>,
    pub last_page: Option<String>,
}

fn default_platform() -> String {
    "unknown".into()
}
fn default_theme() -> String {
    "system".into()
}
fn default_scale() -> i64 {
    100
}

#[derive(Deserialize)]
pub struct TelemetryPingPayload {
    pub session_id: String,
    #[serde(default)]
    pub duration_seconds: i64,
    pub active_group: Option<String>,
    pub current_page: Option<String>,
}

#[derive(Deserialize)]
pub struct TelemetryEventPayload {
    pub session_id: String,
    pub event_type: String,
    #[serde(default)]
    pub event_data: Value,
    #[serde(default = "default_platform")]
    pub platform: String,
    #[serde(default)]
    pub user_id: i64,
    pub account_id: Option<String>,
}

pub fn record_telemetry_session(
    db: &rusqlite::Connection,
    payload: &TelemetrySessionPayload,
    now: &str,
) -> rusqlite::Result<()> {
    let last_page = payload
        .last_page
        .clone()
        .or_else(|| payload.initial_page.clone())
        .unwrap_or_else(|| "/schedule".into());
    let event_data = json!({"page": last_page, "group": payload.active_group});
    let user_id = payload.user_id.unwrap_or(0);
    db.execute(
        "INSERT INTO miniapp_telemetry_sessions (id,account_id,platform,user_id,theme,scale,start_time,last_ping_time,duration_seconds,active_group,last_page,created_at) VALUES (?,?,?,?,?,?,?,?,0,?,?,?) ON CONFLICT(id) DO UPDATE SET last_ping_time=excluded.last_ping_time, theme=excluded.theme, scale=excluded.scale, active_group=COALESCE(excluded.active_group,active_group), last_page=COALESCE(excluded.last_page,last_page)",
        rusqlite::params![
            payload.session_id,
            payload.account_id,
            payload.platform,
            user_id,
            payload.theme,
            payload.scale,
            now,
            now,
            payload.active_group,
            last_page,
            now
        ],
    )?;
    db.execute(
        "INSERT INTO miniapp_telemetry_events (session_id,account_id,platform,user_id,event_type,event_data,created_at) VALUES (?,?,?,?, 'open', ?, ?)",
        rusqlite::params![
            payload.session_id,
            payload.account_id,
            payload.platform,
            user_id,
            event_data.to_string(),
            now
        ],
    )?;
    Ok(())
}

pub fn record_telemetry_ping(
    db: &rusqlite::Connection,
    payload: &TelemetryPingPayload,
    now: &str,
) -> rusqlite::Result<()> {
    db.execute(
        "UPDATE miniapp_telemetry_sessions SET last_ping_time=?, duration_seconds=MAX(duration_seconds,?), active_group=COALESCE(?,active_group), last_page=COALESCE(?,last_page) WHERE id=?",
        rusqlite::params![
            now,
            payload.duration_seconds.max(0),
            payload.active_group,
            payload.current_page,
            payload.session_id
        ],
    )?;
    Ok(())
}

pub fn record_telemetry_event(
    db: &rusqlite::Connection,
    payload: &TelemetryEventPayload,
    now: &str,
) -> rusqlite::Result<()> {
    let event_data = if payload.event_data.is_null() {
        json!({})
    } else {
        payload.event_data.clone()
    };
    db.execute(
        "INSERT INTO miniapp_telemetry_events (session_id,account_id,platform,user_id,event_type,event_data,created_at) VALUES (?,?,?,?,?,?,?)",
        rusqlite::params![
            payload.session_id,
            payload.account_id,
            payload.platform,
            payload.user_id,
            payload.event_type,
            event_data.to_string(),
            now
        ],
    )?;
    Ok(())
}

async fn telemetry_session(
    State(state): State<AppState>,
    Json(payload): Json<TelemetrySessionPayload>,
) -> Response {
    let db = state.db.lock().await;
    let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string();
    match record_telemetry_session(&db, &payload, &now) {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Database error").into_response(),
    }
}

async fn telemetry_ping(
    State(state): State<AppState>,
    Json(payload): Json<TelemetryPingPayload>,
) -> Response {
    let db = state.db.lock().await;
    let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string();
    match record_telemetry_ping(&db, &payload, &now) {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Database error").into_response(),
    }
}

async fn telemetry_event(
    State(state): State<AppState>,
    Json(payload): Json<TelemetryEventPayload>,
) -> Response {
    let db = state.db.lock().await;
    let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string();
    match record_telemetry_event(&db, &payload, &now) {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Database error").into_response(),
    }
}

// ----------------- Web Admin Handlers -----------------

async fn admin_index() -> impl IntoResponse {
    Html("<!DOCTYPE html><html><head><title>MISIS Bot Admin</title></head><body><h1>Панель управления MISIS Rasp Bot</h1><p><a href='/login'>Вход</a> | <a href='/control'>Управление</a> | <a href='/api/metrics'>Метрики</a></p></body></html>")
}

async fn admin_login_page() -> impl IntoResponse {
    Html("<!DOCTYPE html><html><head><title>Вход в панель</title></head><body><h2>Авторизация</h2><form method='post' action='/login'><label>Логин: <input name='username'></label><br><label>Пароль: <input type='password' name='password'></label><br><button type='submit'>Войти</button></form></body></html>")
}

#[derive(Deserialize)]
pub struct AdminLoginPayload {
    pub username: String,
    pub password: String,
}

async fn admin_login_post(
    State(state): State<AppState>,
    Json(payload): Json<AdminLoginPayload>,
) -> Response {
    let db = state.db.lock().await;
    let password_hash: Option<String> = db
        .query_row(
            "SELECT password_hash FROM web_users WHERE login = ?",
            [&payload.username],
            |r| r.get(0),
        )
        .ok();

    let Some(hash) = password_hash else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Invalid username or password"})),
        )
            .into_response();
    };

    if !verify_password(&payload.password, &hash) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Invalid username or password"})),
        )
            .into_response();
    }

    // Успешный вход
    Json(json!({"status": "ok", "user": payload.username})).into_response()
}

async fn admin_logout_post() -> impl IntoResponse {
    Json(json!({"status": "logged_out"}))
}

async fn admin_metrics(State(state): State<AppState>) -> Response {
    let db = state.db.lock().await;
    let stats = crate::database::collect_admin_status(&db);
    match stats {
        Ok(s) => Json(json!({
            "total_users": s.total_users,
            "telegram_users": s.telegram_users,
            "vk_users": s.vk_users,
            "outbox_pending": s.outbox_pending,
            "outbox_sent": s.outbox_sent,
            "outbox_failed": s.outbox_failed,
        }))
        .into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Database error").into_response(),
    }
}

async fn admin_control_page() -> impl IntoResponse {
    Html("<!DOCTYPE html><html><head><title>Управление ботом</title></head><body><h2>Управление ботом</h2><form method='post' action='/control/broadcast'><textarea name='text' placeholder='Текст рассылки'></textarea><button type='submit'>Разослать</button></form></body></html>")
}

#[derive(Deserialize)]
pub struct AdminBroadcastPayload {
    pub text: String,
}

async fn admin_control_broadcast(
    State(state): State<AppState>,
    Json(payload): Json<AdminBroadcastPayload>,
) -> Response {
    if payload.text.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, "Message text is empty").into_response();
    }

    let mut db = state.db.lock().await;
    let now = chrono::Utc::now().timestamp() as f64;
    let event_id = format!("broadcast:{}", chrono::Utc::now().timestamp());

    let broadcast = crate::notification::Broadcast {
        event_id: &event_id,
        plain: &payload.text,
        telegram: None,
        vk: None,
        campaign: "admin_broadcast",
        target_platform: "all",
        audience: "all",
        schedule_id: None,
        subscription_key: None,
        subgroup: None,
    };

    let queued = crate::notification::enqueue_broadcast(&mut db, &broadcast, now);
    match queued {
        Ok(count) => Json(json!({"status": "queued", "count": count})).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("Failed: {e}")).into_response(),
    }
}

#[derive(Deserialize)]
pub struct ImportScheduleJsonPayload {
    pub group_name: String,
    pub schedule_id: Option<i64>,
    pub source_type: Option<String>,
    pub source_key: Option<String>,
    pub source_url: Option<String>,
    pub days: Vec<crate::DaySchedule>,
    pub notify: Option<bool>,
}

async fn admin_import_schedule_json(
    State(state): State<AppState>,
    Json(payload): Json<ImportScheduleJsonPayload>,
) -> Response {
    if payload.group_name.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, "group_name is required").into_response();
    }

    let now_dt = chrono::Local::now().naive_local();
    let now_ts = chrono::Utc::now().timestamp() as f64;

    let snapshot = crate::ScheduleSnapshot {
        group_name: payload.group_name.clone(),
        fetched_at: now_dt.format("%Y-%m-%dT%H:%M:%S").to_string(),
        days: payload.days,
    };

    let hash = crate::parser::compute_snapshot_hash(&snapshot);
    let source_type = payload.source_type.unwrap_or_else(|| "group".into());
    let source_key = payload.source_key.unwrap_or_else(|| {
        if let Some(id) = payload.schedule_id {
            format!("group:{id}")
        } else {
            format!("group:{}", payload.group_name)
        }
    });
    let source_title = payload.group_name.clone();
    let source_url = payload.source_url.unwrap_or_default();

    let sync_source = crate::sync::Source {
        source_type: &source_type,
        source_key: &source_key,
        source_title: &source_title,
        source_url: &source_url,
        group_name: Some(&payload.group_name),
        schedule_id: payload.schedule_id,
    };

    let options = crate::sync::ApplyOptions {
        notify: payload.notify.unwrap_or(true),
        trust_empty: true,
        manual_origin: "manual_json_import",
        observed_dates: None,
        timezone: chrono_tz::Europe::Moscow,
        now: now_dt,
    };

    let platforms = crate::sync::DeliveryPlatforms {
        telegram: !state.settings.telegram_bot_token.is_empty(),
        vk: !state.settings.vk_bot_token.is_empty(),
    };

    let mut db = state.db.lock().await;
    match crate::sync::apply_and_enqueue(
        &mut db,
        &sync_source,
        &snapshot,
        &hash,
        &options,
        &platforms,
        now_ts,
    ) {
        Ok(outcome) => {
            let result_str = match outcome {
                crate::sync::AtomicApplyResult::RejectedEmpty => "rejected_empty",
                crate::sync::AtomicApplyResult::FirstBaseline => "first_baseline",
                crate::sync::AtomicApplyResult::Unchanged => "unchanged",
                crate::sync::AtomicApplyResult::Changed { queued, .. } => {
                    return Json(json!({
                        "status": "changed",
                        "hash": hash,
                        "queued_notifications": queued,
                    }))
                    .into_response();
                }
            };
            Json(json!({"status": result_str, "hash": hash})).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Sync error: {e}"),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use tower::util::ServiceExt;

    fn test_app_state() -> AppState {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();

        let mut env = std::collections::HashMap::new();
        env.insert("TELEGRAM_BOT_TOKEN".into(), "123:token".into());
        let settings = Settings::from_map(&env).unwrap();

        AppState {
            db: Arc::new(Mutex::new(db)),
            settings: Arc::new(settings),
        }
    }

    #[tokio::test]
    async fn public_health_checks_polling_and_exposes_only_health() {
        let state = test_app_state();
        let app = public_health_router(&state.settings);
        let check = |path| {
            app.clone().oneshot(
                Request::builder()
                    .uri(path)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
        };
        assert_eq!(
            check("/health").await.unwrap().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        crate::health::mark_telegram_ok();
        assert_eq!(check("/health").await.unwrap().status(), StatusCode::OK);
        assert_eq!(
            check("/api/miniapp/v1/groups").await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            check("/api/metrics").await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn health_endpoint_returns_ok() {
        let state = test_app_state();
        let app = create_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        let payload: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["version"], env!("CARGO_PKG_VERSION"));
    }

    #[tokio::test]
    async fn miniapp_searches_and_subscribes_using_the_bot_catalog() {
        let state = test_app_state();
        state
            .db
            .lock()
            .await
            .execute(
                "INSERT INTO groups(group_name, schedule_id, updated_at) VALUES
             ('ТЭОР-26-1', 631, 'now'), ('ИСП-25-1', 123, 'now')",
                [],
            )
            .unwrap();
        let app = create_router(state.clone());
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/miniapp/v1/groups?query=%D1%82%D1%8D%D0%BE%D1%80")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let groups: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            groups,
            json!([{"group_name": "ТЭОР-26-1", "schedule_id": 631, "source_key": "group:631"}])
        );

        let now = chrono::Utc::now();
        let token = {
            let mut db = state.db.lock().await;
            let tx = db.transaction().unwrap();
            let account =
                get_or_create_account(&tx, "telegram", 42, None, None, &now.to_rfc3339()).unwrap();
            tx.commit().unwrap();
            create_session(&db, &account, "telegram", 42, 3600, now).unwrap()
        };
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/miniapp/v1/me/subscriptions")
                    .header("Authorization", format!("Bearer {token}"))
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(
                        json!({
                            "group_name": groups[0]["group_name"],
                            "schedule_id": groups[0]["schedule_id"],
                            "subscription_key": groups[0]["source_key"],
                            "is_primary": true
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let db = state.db.lock().await;
        let key: String = db.query_row(
            "SELECT subscription_key FROM account_subscriptions WHERE is_primary=1 AND subscription_type='group'",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(key, "group:631");
    }

    #[tokio::test]
    async fn unauthorized_access_to_profile_is_rejected() {
        let state = test_app_state();
        let app = create_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/miniapp/v1/me")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn authenticated_profile_and_preferences_flow() {
        let state = test_app_state();
        let now = chrono::Utc::now();
        let now_str = now.format("%Y-%m-%dT%H:%M:%S").to_string();

        let token = {
            let mut db = state.db.lock().await;
            let tx = db.transaction().unwrap();
            let account_id = get_or_create_account(
                &tx,
                "telegram",
                123,
                Some("tg_user"),
                Some("Test User"),
                &now_str,
            )
            .unwrap();
            tx.commit().unwrap();
            create_session(&db, &account_id, "telegram", 123, 3600, now).unwrap()
        };

        let app = create_router(state.clone());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/miniapp/v1/me")
                    .header("Authorization", format!("Bearer {token}"))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        // Обновим тему на dark
        let app2 = create_router(state.clone());
        let payload = json!({"theme": "dark", "density": "compact"});
        let response2 = app2
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/miniapp/v1/me/preferences")
                    .header("Authorization", format!("Bearer {token}"))
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response2.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn admin_login_is_disabled_even_with_valid_credentials() {
        let state = test_app_state();
        {
            let db = state.db.lock().await;
            let hash = crate::web_security::hash_password("admin_secret").unwrap();
            db.execute(
                "INSERT INTO web_users (login, password_hash, permissions_json, created_at, updated_at) VALUES ('admin', ?, '[\"manage_web_users\"]', 100, 100)",
                [&hash],
            )
            .unwrap();
        }

        let app = create_router(state.clone());
        let payload = json!({"username": "admin", "password": "admin_secret"});
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/login")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

        // Неверный пароль
        let app2 = create_router(state.clone());
        let bad_payload = json!({"username": "admin", "password": "wrong_password"});
        let response2 = app2
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/login")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(bad_payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response2.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn admin_import_is_disabled_without_session_protection() {
        let state = test_app_state();
        let app = create_router(state.clone());

        let payload = json!({
            "group_name": "ИСП-25-1",
            "schedule_id": 100,
            "days": [
                {
                    "date_iso": "2026-11-10",
                    "date_label": "10 ноября",
                    "lessons": [
                        {
                            "number": 1,
                            "subject": "Математика",
                            "teacher": "Сидоров",
                            "classroom": "303"
                        }
                    ]
                }
            ],
            "notify": false
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/schedule/import-json")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn telemetry_session_ping_and_event_are_persisted() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();
        let session = TelemetrySessionPayload {
            session_id: "s-1".into(),
            platform: "telegram".into(),
            user_id: Some(42),
            account_id: Some("acc_1".into()),
            theme: "dark".into(),
            scale: 120,
            active_group: Some("ИСП-25-1".into()),
            initial_page: None,
            last_page: Some("/history".into()),
        };
        record_telemetry_session(&db, &session, "2026-12-11T10:00:00").unwrap();
        record_telemetry_session(&db, &session, "2026-12-11T10:01:00").unwrap();
        let (theme, scale, page): (String, i64, String) = db
            .query_row(
                "SELECT theme,scale,last_page FROM miniapp_telemetry_sessions WHERE id='s-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            (theme.as_str(), scale, page.as_str()),
            ("dark", 120, "/history")
        );
        record_telemetry_ping(
            &db,
            &TelemetryPingPayload {
                session_id: "s-1".into(),
                duration_seconds: 90,
                active_group: None,
                current_page: Some("/schedule".into()),
            },
            "2026-12-11T10:02:00",
        )
        .unwrap();
        let (duration, page): (i64, String) = db
            .query_row(
                "SELECT duration_seconds,last_page FROM miniapp_telemetry_sessions WHERE id='s-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((duration, page.as_str()), (90, "/schedule"));
        record_telemetry_event(
            &db,
            &TelemetryEventPayload {
                session_id: "s-1".into(),
                event_type: "select_group".into(),
                event_data: json!({"group": "ИСП-25-1"}),
                platform: "telegram".into(),
                user_id: 42,
                account_id: Some("acc_1".into()),
            },
            "2026-12-11T10:03:00",
        )
        .unwrap();
        let (open_events, custom_events): (i64, i64) = db
            .query_row(
                "SELECT (SELECT count(*) FROM miniapp_telemetry_events WHERE event_type='open'), (SELECT count(*) FROM miniapp_telemetry_events WHERE event_type='select_group')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(open_events, 2);
        assert_eq!(custom_events, 1);
    }
}
