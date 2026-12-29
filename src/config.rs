use std::sync::OnceLock;
use std::{env, fs};

static BOT_USERNAME: OnceLock<String> = OnceLock::new();

pub fn set_bot_username(username: String) {
    let _ = BOT_USERNAME.set(username);
}

pub fn bot_username() -> &'static str {
    BOT_USERNAME.get().map(|s| s.as_str()).unwrap_or("")
}

pub fn bot_token() -> anyhow::Result<String> {
    config_value("BOT_TOKEN").ok_or_else(|| {
        anyhow::anyhow!("BOT_TOKEN is not set in .env, /etc/default/abc, or process env")
    })
}

pub fn admin_user_id() -> Option<i64> {
    config_value("ADMIN_USER_ID")?.parse().ok()
}

pub fn bot_api_base_url() -> Option<String> {
    config_value("BOT_API_BASE_URL")
}

pub fn bot_api_upload_progress_enabled() -> bool {
    config_value("BOT_API_UPLOAD_PROGRESS")
        .map(|v| matches!(v.to_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

#[allow(dead_code)]
pub fn database_url() -> Option<String> {
    config_value("DATABASE_URL")
}

pub fn database_pool_size() -> usize {
    config_value("DATABASE_POOL_SIZE")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or_else(|| if dev_mode() { 16 } else { 24 })
}

pub fn dev_mode() -> bool {
    config_value("DEV_MODE")
        .map(|v| matches!(v.to_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

pub fn cookie_refresh_enabled() -> bool {
    config_value("COOKIE_REFRESH_ENABLED")
        .map(|v| !matches!(v.to_lowercase().as_str(), "0" | "false" | "no"))
        .unwrap_or(true)
}

/// Redis connection URL (shared between dev and production so cookie freshness
/// keys are not duplicated). Defaults to local Redis.
pub fn redis_url() -> String {
    config_value("REDIS_URL").unwrap_or_else(|| "redis://127.0.0.1:6379".to_string())
}

/// How long a freshly-refreshed cookie is considered fresh (Redis TTL). Default 36h.
pub fn cookie_fresh_ttl_secs() -> u64 {
    config_value("COOKIE_FRESH_TTL_SECS")
        .and_then(|v| v.parse().ok())
        .unwrap_or(36 * 3600)
}

/// How often the cookie worker wakes up to look for stale profiles. Default 10 min.
pub fn cookie_worker_interval_secs() -> u64 {
    config_value("COOKIE_WORKER_INTERVAL_SECS")
        .and_then(|v| v.parse().ok())
        .unwrap_or(10 * 60)
}

/// Refresh lock TTL — held while a profile is being refreshed so dev and prod
/// never open the same Firefox profile at once. Also acts as the back-off window
/// after a failed refresh (lock is left to expire instead of being released).
/// Default 30 min (> the ~10 min Firefox warm-up).
pub fn cookie_refresh_lock_ttl_secs() -> u64 {
    config_value("COOKIE_REFRESH_LOCK_TTL_SECS")
        .and_then(|v| v.parse().ok())
        .unwrap_or(30 * 60)
}

/// Cooldown applied when yt-dlp reports a bad/broken cookie (bot challenge, 403).
/// Default: 2 hours (7200s), replacing legacy 30-day lockout.
pub fn cookie_bad_cooldown_secs() -> u64 {
    config_value("COOKIE_BAD_COOLDOWN_SECS")
        .and_then(|v| v.parse().ok())
        .unwrap_or(2 * 3600)
}

/// Short label identifying this deployment (used as the Redis refresh-lock owner
/// for diagnostics). Falls back to dev/prod based on DEV_MODE.
pub fn env_label() -> String {
    config_value("ENV_LABEL").unwrap_or_else(|| {
        if dev_mode() {
            "dev".into()
        } else {
            "prod".into()
        }
    })
}

/// Max accepted PDF size for the compression feature. Default 2GB.
pub fn pdf_compress_max_bytes() -> u64 {
    config_value("PDF_COMPRESS_MAX_MB")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(2048)
        * 1024
        * 1024
}

/// Hard timeout for the `gs` subprocess — killed cleanly past this. Default 30 min.
pub fn pdf_compress_timeout_secs() -> u64 {
    config_value("PDF_COMPRESS_TIMEOUT_SECS")
        .and_then(|v| v.parse().ok())
        .unwrap_or(30 * 60)
}

/// ipinfo.io API token — source omitted from the IP lookup card when unset.
pub fn ipinfo_token() -> Option<String> {
    config_value("IPINFO_TOKEN")
}

/// AbuseIPDB API key — source omitted from the IP lookup card when unset.
pub fn abuseipdb_key() -> Option<String> {
    config_value("ABUSEIPDB_KEY")
}

/// How often the IP lookup background task refreshes the cloud/Tor/Spamhaus
/// static lists. Default 6h.
pub fn ip_lists_refresh_secs() -> u64 {
    config_value("IP_LISTS_REFRESH_SECS")
        .and_then(|v| v.parse().ok())
        .unwrap_or(6 * 3600)
}

/// Where YouTube downloads are staged before upload. Defaults to a path relative
/// to the working directory so dev and prod never share a directory (each systemd
/// unit's WorkingDirectory differs) unless explicitly pointed at the same place.
pub fn youtube_download_root() -> String {
    config_value("YOUTUBE_DOWNLOAD_ROOT").unwrap_or_else(|| "downloads/yt".to_string())
}

/// Where Spotify downloads are staged before upload.
pub fn spotify_download_root() -> String {
    config_value("SPOTIFY_DOWNLOAD_ROOT").unwrap_or_else(|| "downloads/spotify".to_string())
}

/// Where SoundCloud downloads are staged before upload.
pub fn soundcloud_download_root() -> String {
    config_value("SOUNDCLOUD_DOWNLOAD_ROOT").unwrap_or_else(|| "downloads/soundcloud".to_string())
}

pub fn spotify_client_id() -> Option<String> {
    config_value("SPOTIFY_CLIENT_ID")
}

pub fn spotify_client_secret() -> Option<String> {
    config_value("SPOTIFY_CLIENT_SECRET")
}

/// Where the `surge` direct-link downloader tool stages files.
pub fn surge_downloads_root() -> String {
    config_value("SURGE_DOWNLOADS_ROOT").unwrap_or_else(|| "downloads/surge".to_string())
}

/// host:port of the running `surge server` daemon.
pub fn surge_host() -> String {
    config_value("SURGE_HOST").unwrap_or_else(|| "127.0.0.1:1700".to_string())
}

/// Optional auth token for the `surge server` daemon.
pub fn surge_token() -> Option<String> {
    config_value("SURGE_TOKEN")
}

/// Root directory where temporary CDN link files are stored for Nginx serving.
pub fn cdn_storage_dir() -> String {
    config_value("CDN_STORAGE_DIR").unwrap_or_else(|| "/srv/http/ros-cdn".to_string())
}

/// Public base URL used for generated CDN download links.
pub fn cdn_base_url() -> String {
    config_value("CDN_BASE_URL")
        .unwrap_or_else(|| "https://cdn.bluecraft.ir".to_string())
        .trim_end_matches('/')
        .to_string()
}

/// Max accepted file size for CDN link generation. Default 4GB (Telegram local Bot API ceiling).
pub fn cdn_max_file_bytes() -> u64 {
    config_value("CDN_MAX_FILE_MB")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(4096)
        * 1024
        * 1024
}

/// Root directory containing Firefox profiles used for cookie discovery
/// (`~/.mozilla/firefox` equivalent). Falls back to `$HOME/.mozilla/firefox`
/// when unset; if `$HOME` is also unset, cookie discovery finds no profiles.
pub fn firefox_profiles_root() -> Option<String> {
    config_value("FIREFOX_PROFILES_ROOT").or_else(|| {
        env::var("HOME")
            .ok()
            .map(|home| format!("{home}/.mozilla/firefox"))
    })
}

/// Path to the `deno` binary passed to yt-dlp's `--js-runtimes` flag. Defaults
/// to bare `deno`, letting yt-dlp resolve it via PATH.
pub fn deno_path() -> String {
    config_value("DENO_PATH").unwrap_or_else(|| "deno".to_string())
}

/// Path to ffmpeg binary (defaults to local `files/bin/ffmpeg` if present, else `ffmpeg`).
pub fn ffmpeg_path() -> std::path::PathBuf {
    if let Some(path) = config_value("FFMPEG_PATH") {
        return std::path::PathBuf::from(path);
    }
    let local = std::path::PathBuf::from("files/bin/ffmpeg");
    if local.exists() {
        local
    } else {
        std::path::PathBuf::from("ffmpeg")
    }
}

/// Path to ffprobe binary (defaults to local `files/bin/ffprobe` if present, else `ffprobe`).
pub fn ffprobe_path() -> std::path::PathBuf {
    if let Some(path) = config_value("FFPROBE_PATH") {
        return std::path::PathBuf::from(path);
    }
    let local = std::path::PathBuf::from("files/bin/ffprobe");
    if local.exists() {
        local
    } else {
        std::path::PathBuf::from("ffprobe")
    }
}

/// OS user the cookie-refresher spawns Firefox as (via `sudo -u <user>`). When
/// unset, Firefox is spawned directly as the bot's own user instead of via sudo.
pub fn cookie_refresh_os_user() -> Option<String> {
    config_value("COOKIE_REFRESH_OS_USER")
}

/// X display the cookie-refresher opens Firefox on. Default `:0`.
pub fn cookie_refresh_display() -> String {
    config_value("COOKIE_REFRESH_DISPLAY").unwrap_or_else(|| ":0".to_string())
}

/// `XDG_RUNTIME_DIR` passed to the spawned Firefox process. Left unset (and
/// omitted from the child's env) when not configured.
pub fn cookie_refresh_xdg_runtime_dir() -> Option<String> {
    config_value("COOKIE_REFRESH_XDG_RUNTIME_DIR")
}

/// Base URL of the local Pardis Studio server. Default: `http://127.0.0.1:11435`.
pub fn pardis_studio_url() -> String {
    config_value("PARDIS_STUDIO_URL")
        .unwrap_or_else(|| "http://127.0.0.1:11435".to_string())
        .trim_end_matches('/')
        .to_string()
}

/// Model ID used on Pardis Studio for ASR. Default: `shenava-rizeh-q8`.
pub fn pardis_studio_model() -> String {
    config_value("PARDIS_STUDIO_MODEL").unwrap_or_else(|| "shenava-rizeh-q8".to_string())
}

/// Request timeout in seconds for Pardis Studio transcription calls. Default: 300s.
pub fn pardis_studio_timeout_secs() -> u64 {
    config_value("PARDIS_STUDIO_TIMEOUT_SECS")
        .and_then(|v| v.parse().ok())
        .unwrap_or(300)
}

/// Keep-alive duration forwarded to Pardis Studio. Default: `5m`.
pub fn pardis_studio_keep_alive() -> String {
    config_value("PARDIS_STUDIO_KEEP_ALIVE").unwrap_or_else(|| "5m".to_string())
}

/// Free quota per user for Guest Mode ASR in seconds. Default: 10800 (3 hours).
pub fn guest_asr_free_secs() -> i64 {
    config_value("GUEST_ASR_FREE_SECS")
        .and_then(|v| v.parse().ok())
        .unwrap_or(3 * 3600)
}

pub fn config_value(key: &str) -> Option<String> {
    value_from_env_file(".env", key)
        .or_else(|| value_from_env_file("/etc/default/abc", key))
        // systemd's EnvironmentFile exports `KEY=` as an empty string, so an
        // intentionally-blank line must read as unset, not as "".
        .or_else(|| env::var(key).ok().filter(|v| !v.trim().is_empty()))
}

fn value_from_env_file(path: &str, target_key: &str) -> Option<String> {
    let contents = fs::read_to_string(path).ok()?;
    contents.lines().find_map(|line| {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            return None;
        }
        let (key, value) = line.split_once('=')?;
        if key.trim() != target_key {
            return None;
        }
        let token = unquote_env_value(value.trim());
        if token.is_empty() {
            None
        } else {
            Some(token.to_owned())
        }
    })
}

fn unquote_env_value(value: &str) -> &str {
    if value.len() >= 2 {
        let bytes = value.as_bytes();
        let first = bytes[0];
        let last = bytes[value.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return &value[1..value.len() - 1];
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_blank_env_var_reads_as_unset() {
        // `--skip-bot-api` writes `BOT_API_BASE_URL=` and systemd exports it as "".
        unsafe { env::set_var("ROSTAM_TEST_BLANK", "") };
        assert_eq!(config_value("ROSTAM_TEST_BLANK"), None);
        unsafe { env::set_var("ROSTAM_TEST_BLANK", "x") };
        assert_eq!(config_value("ROSTAM_TEST_BLANK"), Some("x".to_string()));
        unsafe { env::remove_var("ROSTAM_TEST_BLANK") };
    }

    #[test]
    fn test_unquote_env_value() {
        assert_eq!(unquote_env_value("\"hello\""), "hello");
        assert_eq!(unquote_env_value("'world'"), "world");
        assert_eq!(unquote_env_value("plain"), "plain");
        assert_eq!(unquote_env_value(""), "");
    }

    #[test]
    fn test_dev_mode_parsing() {
        assert!(!dev_mode());
    }

    #[test]
    fn test_redis_url_default() {
        let url = redis_url();
        assert!(!url.is_empty());
    }

    #[test]
    fn test_pdf_compress_max_bytes_default() {
        let bytes = pdf_compress_max_bytes();
        assert!(bytes > 0);
    }
}
