use std::{collections::HashMap, path::PathBuf};

// Секреты не реализуют Debug, чтобы случайно не попасть в журналы.
#[derive(Clone)]
pub struct Settings {
    pub schedule_url: String,
    pub university_schedule_url: String,
    pub database_path: PathBuf,
    pub app_timezone: String,
    pub new_year_2027_enabled: bool,
    pub schedule_request_delay_seconds: f64,
    pub schedule_request_jitter_seconds: f64,
    pub telegram_bot_token: String,
    pub telegram_proxy: String,
    pub vk_bot_token: String,
    pub vk_miniapp_secret: String,
    pub vk_disable_ssl_verify: bool,
    pub admin_telegram_ids: Vec<i64>,
    pub limited_admin_telegram_ids: Vec<i64>,
    pub admin_vk_id: Option<i64>,
    pub lesson_counters_enabled: bool,
    pub lesson_counters_path: PathBuf,
    pub group_catalog_refresh_days: i64,
    pub web_cookie_secure: bool,
    pub web_session_ttl_seconds: i64,
    pub miniapp_url: String,
}
impl Settings {
    pub fn from_env() -> Result<Self, String> {
        let _ = dotenvy::dotenv();
        Self::from_map(&std::env::vars().collect())
    }
    pub fn from_map(env: &HashMap<String, String>) -> Result<Self, String> {
        let get = |key: &str, default: &str| {
            env.get(key)
                .map(String::as_str)
                .unwrap_or(default)
                .to_string()
        };
        let trimmed = |key: &str, default: &str| get(key, default).trim().to_string();
        let integer = |key: &str, default: &str| {
            trimmed(key, default)
                .parse::<i64>()
                .map_err(|_| format!("Некорректное число: {key}"))
        };
        let number = |key: &str, default: &str| {
            trimmed(key, default)
                .parse::<f64>()
                .map_err(|_| format!("Некорректное число: {key}"))
        };
        let boolean = |key: &str, default: bool| {
            let raw = trimmed(key, "").to_lowercase();
            if raw.is_empty() {
                default
            } else {
                matches!(raw.as_str(), "1" | "true" | "yes" | "on" | "да" | "вкл")
            }
        };
        let list = |key: &str| {
            get(key, "")
                .split(',')
                .filter_map(|v| v.trim().parse().ok())
                .collect::<Vec<i64>>()
        };
        let path = |v: String| {
            let p = PathBuf::from(v);
            if p.is_absolute() {
                p
            } else {
                std::env::current_dir().unwrap_or_default().join(p)
            }
        };
        let admin_vk = trimmed("ADMIN_VK_ID", "");
        Ok(Self {
            schedule_url: get("SCHEDULE_URL", "http://asu.sf-misis.ru/rasp/600"),
            university_schedule_url: trimmed("UNIVERSITY_SCHEDULE_URL", "http://r.sf-misis.ru")
                .trim_end_matches('/')
                .into(),
            database_path: path(get("DATABASE_PATH", "bot.db")),
            app_timezone: get("APP_TIMEZONE", "Europe/Moscow"),
            new_year_2027_enabled: boolean("NEW_YEAR_2027_ENABLED", false),
            schedule_request_delay_seconds: number("SCHEDULE_REQUEST_DELAY_SECONDS", "8")?,
            schedule_request_jitter_seconds: number("SCHEDULE_REQUEST_JITTER_SECONDS", "4")?,
            telegram_bot_token: trimmed("TELEGRAM_BOT_TOKEN", ""),
            telegram_proxy: trimmed("TELEGRAM_PROXY", ""),
            vk_bot_token: trimmed("VK_BOT_TOKEN", ""),
            vk_miniapp_secret: ["VK_MINIAPP_SECRET", "VK_APP_SECRET", "VK_CLIENT_SECRET"]
                .iter()
                .map(|key| trimmed(key, ""))
                .find(|value| !value.is_empty())
                .unwrap_or_default(),
            vk_disable_ssl_verify: matches!(
                trimmed("VK_DISABLE_SSL_VERIFY", "").to_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            ),
            admin_telegram_ids: list("ADMIN_TELEGRAM_ID"),
            limited_admin_telegram_ids: list("LIMITED_ADMIN_TELEGRAM_IDS"),
            admin_vk_id: if admin_vk.is_empty() {
                None
            } else {
                Some(
                    admin_vk
                        .parse()
                        .map_err(|_| "Некорректное число: ADMIN_VK_ID")?,
                )
            },
            lesson_counters_enabled: boolean("LESSON_COUNTERS_ENABLED", false),
            lesson_counters_path: path(get("LESSON_COUNTERS_PATH", "storage/lesson_counters.json")),
            group_catalog_refresh_days: integer("GROUP_CATALOG_REFRESH_DAYS", "90")?.max(1),
            web_cookie_secure: boolean("WEB_COOKIE_SECURE", true),
            web_session_ttl_seconds: integer("WEB_SESSION_TTL_SECONDS", "43200")?.max(300),
            miniapp_url: trimmed("MINIAPP_URL", ""),
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn defaults_and_security_options_match_environment() {
        let mut env = HashMap::new();
        env.insert("ADMIN_TELEGRAM_ID".into(), "1, x, -2".into());
        env.insert("WEB_SESSION_TTL_SECONDS".into(), "20".into());
        let settings = Settings::from_map(&env).unwrap();
        assert_eq!(settings.admin_telegram_ids, vec![1, -2]);
        assert_eq!(settings.web_session_ttl_seconds, 300);
        assert!(settings.web_cookie_secure);
        assert!(settings.miniapp_url.is_empty());
        assert!(!settings.new_year_2027_enabled);
    }
}
