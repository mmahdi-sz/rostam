use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use frankenstein::{
    AsyncTelegramApi, ParseMode,
    client_reqwest::Bot,
    methods::{EditMessageTextParams, SendMessageParams},
    types::{InlineKeyboardMarkup, Message, ReplyMarkup, ReplyParameters},
};
use tokio_postgres::Client;

use crate::bot::constants::{CB_CDN_CANCEL, CB_CDN_JOBCANCEL, CB_TOOLS_CDN};
use crate::bot::transfer::{Stage, TransferProgress};
use crate::bot::{
    download_telegram_file_metered, edit_text_md, edit_to_tools, send_text_md,
    send_text_md_with_keyboard,
};
use crate::common::dir::TempDirGuard;
use crate::common::format::{fmt_bytes, fmt_traffic, format_clock};
use crate::common::job::{JobGuard, JobRegistry};
use crate::common::keyboard::job_cancel_keyboard as shared_job_cancel_keyboard;
use crate::common::ticker::ProgressTicker;
use crate::config;
use crate::database::postgresql::PostgresDatabase;
use crate::emoji::panel::{btn_icon, btn_icon_url_success};
use crate::emoji::{FlowManager, FlowState};
use crate::i18n::{apply_premium_to_md, md_escape, t, tf};
use crate::log::next_trace_id;
use crate::rank::{self, types::Rank};
use crate::stats;
use crate::surge_dl::available_disk_space;

use super::store;

pub static ACTIVE_CDN_JOBS: LazyLock<JobRegistry<i64>> = LazyLock::new(JobRegistry::new);

pub fn cancel_cdn_job(user_id: i64) -> bool {
    ACTIVE_CDN_JOBS.cancel(&user_id)
}

#[derive(Debug, Clone)]
pub struct CdnIncomingFile {
    pub file_id: String,
    pub raw_filename: String,
    pub reported_size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CdnEligibility {
    Allowed {
        rank: Rank,
        ttl_secs: u64,
    },
    PaywallFeature {
        rank: Rank,
    },
    QuotaBlocked {
        label: String,
        next_rank: Option<Rank>,
    },
}

fn now_epoch() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn cancel_keyboard() -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::builder()
        .inline_keyboard(vec![vec![btn_icon(
            &t("start.back"),
            CB_CDN_CANCEL,
            "back",
        )]])
        .build()
}

fn job_cancel_keyboard() -> InlineKeyboardMarkup {
    shared_job_cancel_keyboard(&t("cdn.cancel_btn"), CB_CDN_JOBCANCEL, "cancel")
}

pub fn build_cdn_done_keyboard(cdn_url: &str) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::builder()
        .inline_keyboard(vec![vec![btn_icon_url_success(
            &t("cdn.open_link_btn"),
            cdn_url,
            "link",
        )]])
        .build()
}

pub fn extract_cdn_file(message: &Message) -> Option<CdnIncomingFile> {
    if let Some(doc) = &message.document {
        let name = doc
            .file_name
            .clone()
            .unwrap_or_else(|| "uploaded_file.bin".to_string());
        return Some(CdnIncomingFile {
            file_id: doc.file_id.clone(),
            raw_filename: name,
            reported_size: doc.file_size.unwrap_or(0) as u64,
        });
    }
    if let Some(vid) = &message.video {
        let name = vid
            .file_name
            .clone()
            .unwrap_or_else(|| "uploaded_video.mp4".to_string());
        return Some(CdnIncomingFile {
            file_id: vid.file_id.clone(),
            raw_filename: name,
            reported_size: vid.file_size.unwrap_or(0) as u64,
        });
    }
    if let Some(aud) = &message.audio {
        let name = aud
            .file_name
            .clone()
            .unwrap_or_else(|| "uploaded_audio.mp3".to_string());
        return Some(CdnIncomingFile {
            file_id: aud.file_id.clone(),
            raw_filename: name,
            reported_size: aud.file_size.unwrap_or(0) as u64,
        });
    }
    if let Some(photos) = &message.photo
        && let Some(p) = photos.last()
    {
        return Some(CdnIncomingFile {
            file_id: p.file_id.clone(),
            raw_filename: "uploaded_photo.jpg".to_string(),
            reported_size: p.file_size.unwrap_or(0) as u64,
        });
    }
    if let Some(v) = &message.voice {
        return Some(CdnIncomingFile {
            file_id: v.file_id.clone(),
            raw_filename: "uploaded_voice.ogg".to_string(),
            reported_size: v.file_size.unwrap_or(0) as u64,
        });
    }
    if let Some(vn) = &message.video_note {
        return Some(CdnIncomingFile {
            file_id: vn.file_id.clone(),
            raw_filename: "uploaded_videonote.mp4".to_string(),
            reported_size: vn.file_size.unwrap_or(0) as u64,
        });
    }
    if let Some(anim) = &message.animation {
        let name = anim
            .file_name
            .clone()
            .unwrap_or_else(|| "uploaded_gif.mp4".to_string());
        return Some(CdnIncomingFile {
            file_id: anim.file_id.clone(),
            raw_filename: name,
            reported_size: anim.file_size.unwrap_or(0) as u64,
        });
    }
    None
}

/// Sanitizes an untrusted filename into a safe single path segment while preserving its extension.
pub fn sanitize_cdn_filename(raw: &str) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(raw)
        .trim();

    let mut clean = String::with_capacity(base.len());
    let mut prev_underscore = false;
    for ch in base.chars() {
        let mapped = if ch.is_whitespace() {
            '_'
        } else if ch.is_alphanumeric() || matches!(ch, '.' | '-' | '_') {
            ch
        } else {
            continue;
        };
        if mapped == '_' {
            if !prev_underscore {
                clean.push('_');
            }
            prev_underscore = true;
        } else {
            prev_underscore = false;
            clean.push(mapped);
        }
    }

    while clean.contains("..") {
        clean = clean.replace("..", ".");
    }
    let clean = clean.trim_matches(|c| c == '.' || c == '_' || c == '-');
    if clean.is_empty() {
        return "file_upload.bin".to_string();
    }

    // Bound UTF-8 byte length to <= 160 while preserving extension when short.
    const MAX_BYTES: usize = 160;
    if clean.len() <= MAX_BYTES {
        return clean.to_string();
    }
    if let Some((stem, ext)) = clean.rsplit_once('.')
        && !ext.is_empty()
        && ext.len() <= 20
    {
        let budget = MAX_BYTES.saturating_sub(ext.len() + 1);
        let mut end = 0;
        for (idx, ch) in stem.char_indices() {
            if idx + ch.len_utf8() > budget {
                break;
            }
            end = idx + ch.len_utf8();
        }
        let stem_cut = stem[..end].trim_end_matches(['_', '-', '.']);
        if !stem_cut.is_empty() {
            return format!("{stem_cut}.{ext}");
        }
    }
    let mut end = 0;
    for (idx, ch) in clean.char_indices() {
        if idx + ch.len_utf8() > MAX_BYTES {
            break;
        }
        end = idx + ch.len_utf8();
    }
    clean[..end].to_string()
}

pub fn url_encode_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn build_cdn_url(base_url: &str, token: &str, safe_filename: &str) -> String {
    let base = base_url.trim_end_matches('/');
    format!("{base}/f/{token}/{}", url_encode_segment(safe_filename))
}

fn format_tehran_expiry(expires_at: i64) -> String {
    let Ok(dt) = crate::youtube::jalali::tehran_datetime(expires_at) else {
        return "—".to_string();
    };
    let (y, m, d) = crate::youtube::jalali::gregorian_to_jalali(
        dt.year() as i32,
        dt.month() as i32,
        dt.day() as i32,
    );
    format!("{y}/{m:02}/{d:02} {:02}:{:02}", dt.hour(), dt.minute())
}

pub fn render_cdn_done_message(
    safe_filename: &str,
    size_bytes: u64,
    ttl_secs: u64,
    expires_at: i64,
    cdn_url: &str,
) -> String {
    let ttl_label = if ttl_secs >= 24 * 3600 {
        t("cdn.ttl_24h")
    } else {
        t("cdn.ttl_6h")
    };
    let expiry_str = format_tehran_expiry(expires_at);
    let url_code = cdn_url.replace('\\', "\\\\").replace('`', "\\`");
    tf(
        "cdn.done",
        &[
            ("name", &md_escape(safe_filename)),
            ("size", &md_escape(&fmt_bytes(size_bytes))),
            ("ttl", &md_escape(&ttl_label)),
            ("expires", &md_escape(&expiry_str)),
            ("url", &url_code),
        ],
    )
}

/// Evaluates user rank (Esfandyar/Rostam only) and remaining daily/monthly traffic quota.
pub async fn check_cdn_eligibility(
    client: &Client,
    user_id: i64,
    file_size: u64,
) -> CdnEligibility {
    let user_rank = rank::effective_rank(client, user_id).await;
    let Some(ttl_secs) = user_rank.cdn_link_ttl_secs() else {
        return CdnEligibility::PaywallFeature { rank: user_rank };
    };

    let daily_limit = user_rank.daily_traffic_bytes();
    let monthly_limit = user_rank.monthly_traffic_bytes();
    let first_upload_at = rank::quota::get_first_upload_at(client, user_id)
        .await
        .unwrap_or_else(now_epoch);
    let daily_used = rank::quota::get_daily_traffic(client, user_id)
        .await
        .unwrap_or(0)
        .max(0) as u64;
    let monthly_used = rank::quota::get_monthly_traffic(client, user_id, first_upload_at)
        .await
        .unwrap_or(0)
        .max(0) as u64;

    let daily_remaining = daily_limit.saturating_sub(daily_used);
    let monthly_remaining = monthly_limit.saturating_sub(monthly_used);

    if daily_remaining == 0 {
        return CdnEligibility::QuotaBlocked {
            label: tf(
                "youtube.traffic_daily_limit",
                &[("limit", &fmt_traffic(daily_limit))],
            ),
            next_rank: user_rank.traffic_daily_next_rank(),
        };
    }
    if monthly_remaining == 0 {
        return CdnEligibility::QuotaBlocked {
            label: tf(
                "youtube.traffic_monthly_limit",
                &[("limit", &fmt_traffic(monthly_limit))],
            ),
            next_rank: user_rank.traffic_monthly_next_rank(),
        };
    }
    if file_size > 0 && (file_size > daily_remaining || file_size > monthly_remaining) {
        let remaining = daily_remaining.min(monthly_remaining);
        let next_rank = if daily_remaining <= monthly_remaining {
            user_rank.traffic_daily_next_rank()
        } else {
            user_rank.traffic_monthly_next_rank()
        };
        return CdnEligibility::QuotaBlocked {
            label: tf(
                "youtube.traffic_file_too_big",
                &[
                    ("size", &fmt_traffic(file_size)),
                    ("remaining", &fmt_traffic(remaining)),
                ],
            ),
            next_rank,
        };
    }

    CdnEligibility::Allowed {
        rank: user_rank,
        ttl_secs,
    }
}

// ── Menu & Cancel Handlers ───────────────────────────────────────────────────

pub async fn enter_cdn(
    api: &Bot,
    chat_id: i64,
    message_id: i32,
    user_id: i64,
    flow_manager: &FlowManager,
) {
    let trace_id = next_trace_id();
    log_actor_id!("cdn", trace_id, user_id, "clicked" => CB_TOOLS_CDN);
    flow_manager.set(user_id, FlowState::AwaitingCdnFile);

    let text = apply_premium_to_md(&t("cdn.prompt"));
    let params = EditMessageTextParams::builder()
        .chat_id(chat_id)
        .message_id(message_id)
        .text(&text)
        .parse_mode(ParseMode::MarkdownV2)
        .reply_markup(cancel_keyboard())
        .build();
    let r = api.edit_message_text(&params).await;
    log_ev!("cdn", trace_id, "prompt_shown", "=>" => if r.is_ok() { "ok" } else { "fail" });
}

pub async fn send_cdn_prompt(api: &Bot, chat_id: i64, user_id: i64, flow_manager: &FlowManager) {
    let trace_id = next_trace_id();
    log_actor_id!("cdn", trace_id, user_id, "rearm" => "cdn_prompt");
    flow_manager.set(user_id, FlowState::AwaitingCdnFile);

    let text = apply_premium_to_md(&t("cdn.prompt"));
    let params = SendMessageParams::builder()
        .chat_id(chat_id)
        .text(&text)
        .parse_mode(ParseMode::MarkdownV2)
        .reply_markup(ReplyMarkup::InlineKeyboardMarkup(cancel_keyboard()))
        .build();
    let _ = api.send_message(&params).await;
}

pub async fn handle_cdn_cancel(
    api: &Bot,
    chat_id: i64,
    message_id: i32,
    user_id: i64,
    flow_manager: &FlowManager,
) {
    let trace_id = next_trace_id();
    log_ev!("cdn", trace_id, "cancel", "user_id" => user_id);
    flow_manager.clear(user_id);
    let _ = edit_to_tools(api, chat_id, message_id).await;
}

pub async fn handle_cdn_jobcancel(user_id: i64) {
    let trace_id = next_trace_id();
    let cancelled = cancel_cdn_job(user_id);
    log_ev!("cdn", trace_id, "job_cancel_clicked", "user_id" => user_id, "had_active" => cancelled);
}

// ── File Intake & Worker ─────────────────────────────────────────────────────

async fn send_quota_blocked(api: &Bot, chat_id: i64, label: &str, next_rank: Option<Rank>) {
    if let Some(min_rank) = next_rank {
        rank::paywall::block_limit(api, chat_id, label, min_rank).await;
    } else {
        let msg = tf(
            "cdn.error.quota_exhausted",
            &[("detail", &md_escape(label))],
        );
        let _ = send_text_md(api, chat_id, &msg).await;
    }
}

pub async fn handle_cdn_file(
    api: &Bot,
    message: &Message,
    user_id: i64,
    flow_manager: &FlowManager,
    database: &Option<PostgresDatabase>,
) {
    let trace_id = next_trace_id();
    let chat_id = message.chat.id;
    log_actor_id!("cdn", trace_id, user_id, "clicked" => "send_file");

    let Some(incoming) = extract_cdn_file(message) else {
        log_ev!("cdn", trace_id, "non_media_input", "=>" => "reject");
        let _ = send_text_md(api, chat_id, &t("cdn.need_file")).await;
        return;
    };
    let safe_filename = sanitize_cdn_filename(&incoming.raw_filename);
    log_ev!(
        "cdn",
        trace_id,
        "file_received",
        "filename" => &safe_filename,
        "size" => incoming.reported_size
    );

    if ACTIVE_CDN_JOBS.is_active(&user_id) {
        log_ev!("cdn", trace_id, "job_busy", "=>" => "blocked");
        let _ = send_text_md(api, chat_id, &t("active_job_running")).await;
        return;
    }

    // Fail closed: rank and traffic quota require PostgreSQL before fetching the file.
    let Some(db) = database else {
        log_ev!("cdn", trace_id, "db_missing", "=>" => "blocked");
        stats::record_error_global("cdn", "rank check unavailable: no database").await;
        flow_manager.clear(user_id);
        let _ = send_text_md(api, chat_id, &t("cdn.error.unavailable")).await;
        return;
    };

    let eligibility = {
        let Ok(client) = db.get().await else {
            log_ev!("cdn", trace_id, "db_checkout_failed", "=>" => "blocked");
            stats::record_error_global("cdn", "db checkout failed").await;
            flow_manager.clear(user_id);
            let _ = send_text_md(api, chat_id, &t("cdn.error.unavailable")).await;
            return;
        };
        check_cdn_eligibility(&client, user_id, incoming.reported_size).await
    };

    let _ttl_secs = match eligibility {
        CdnEligibility::PaywallFeature { rank } => {
            log_ev!("cdn", trace_id, "paywall_blocked", "rank" => rank.as_str());
            stats::record_event_user(user_id, "cdn", "paywall", "blocked", 1).await;
            stats::record_event_global("cdn", "paywall", "blocked", 1).await;
            flow_manager.clear(user_id);
            rank::paywall::block_feature(api, chat_id, &t("cdn.feature_name"), Rank::Esfandyar)
                .await;
            return;
        }
        CdnEligibility::QuotaBlocked { label, next_rank } => {
            log_ev!("cdn", trace_id, "traffic_paywall", "=>" => "blocked");
            stats::record_event_user(user_id, "cdn", "quota", "blocked", 1).await;
            flow_manager.clear(user_id);
            send_quota_blocked(api, chat_id, &label, next_rank).await;
            return;
        }
        CdnEligibility::Allowed { rank, ttl_secs } => {
            log_ev!(
                "cdn",
                trace_id,
                "eligibility_ok",
                "rank" => rank.as_str(),
                "ttl_secs" => ttl_secs
            );
            ttl_secs
        }
    };

    let max_bytes = config::cdn_max_file_bytes();
    if incoming.reported_size > 0 && incoming.reported_size > max_bytes {
        log_ev!(
            "cdn",
            trace_id,
            "file_too_large",
            "size" => incoming.reported_size,
            "max" => max_bytes
        );
        let msg = tf(
            "cdn.error.too_large",
            &[("max", &md_escape(&fmt_bytes(max_bytes)))],
        );
        let _ = send_text_md(api, chat_id, &msg).await;
        send_cdn_prompt(api, chat_id, user_id, flow_manager).await;
        return;
    }

    let storage_dir = config::cdn_storage_dir();
    if let Err(e) = tokio::fs::create_dir_all(&storage_dir).await {
        log_ev!("cdn", trace_id, "storage_mkdir_failed", "err" => format!("{e}"));
        stats::record_error_global("cdn", &format!("storage mkdir failed: {e}")).await;
        let _ = send_text_md(api, chat_id, &t("cdn.error.failed")).await;
        send_cdn_prompt(api, chat_id, user_id, flow_manager).await;
        return;
    }

    if let Ok(free_bytes) = available_disk_space(&storage_dir) {
        let max_allowed = (free_bytes as f64 * 0.8) as u64;
        if incoming.reported_size > max_allowed {
            log_ev!(
                "cdn",
                trace_id,
                "disk_space_exceeded",
                "file_size" => incoming.reported_size,
                "max_allowed" => max_allowed
            );
            let msg = tf(
                "cdn.error.no_disk_space",
                &[("max", &md_escape(&fmt_bytes(max_allowed)))],
            );
            let _ = send_text_md(api, chat_id, &msg).await;
            send_cdn_prompt(api, chat_id, user_id, flow_manager).await;
            return;
        }
    }

    let cancel_flag = Arc::new(AtomicBool::new(false));
    let Some(job_guard) = ACTIVE_CDN_JOBS.try_register_custom(user_id, cancel_flag.clone()) else {
        let _ = send_text_md(api, chat_id, &t("active_job_running")).await;
        return;
    };

    flow_manager.clear(user_id);

    let initial_text = apply_premium_to_md(&tf(
        "cdn.stage_fetching",
        &[("elapsed", &md_escape("00:00"))],
    ));
    let status_params = SendMessageParams::builder()
        .chat_id(chat_id)
        .reply_parameters(
            ReplyParameters::builder()
                .message_id(message.message_id)
                .build(),
        )
        .text(&initial_text)
        .parse_mode(ParseMode::MarkdownV2)
        .reply_markup(ReplyMarkup::InlineKeyboardMarkup(job_cancel_keyboard()))
        .build();

    let status_msg_id = match api.send_message(&status_params).await {
        Ok(resp) => resp.result.message_id,
        Err(e) => {
            log_ev!("cdn", trace_id, "status_send_failed", "err" => format!("{e}"));
            drop(job_guard);
            send_cdn_prompt(api, chat_id, user_id, flow_manager).await;
            return;
        }
    };

    let api_w = api.clone();
    let db_w = db.clone();
    let fm_w = flow_manager.clone();
    crate::app::spawn_user_task(async move {
        run_cdn_worker(
            api_w,
            chat_id,
            status_msg_id,
            user_id,
            incoming,
            safe_filename,
            storage_dir,
            trace_id,
            db_w,
            fm_w,
            cancel_flag,
            job_guard,
        )
        .await;
    });
}

async fn wait_for_cancel(cancel: &Arc<AtomicBool>) {
    loop {
        if cancel.load(Ordering::SeqCst) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

fn set_nginx_readable_perms(token_dir: &Path, file_path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(token_dir, std::fs::Permissions::from_mode(0o755));
        let _ = std::fs::set_permissions(file_path, std::fs::Permissions::from_mode(0o644));
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_cdn_worker(
    api: Bot,
    chat_id: i64,
    status_msg_id: i32,
    user_id: i64,
    incoming: CdnIncomingFile,
    safe_filename: String,
    storage_dir: String,
    trace_id: u64,
    database: PostgresDatabase,
    flow_manager: FlowManager,
    cancel_flag: Arc<AtomicBool>,
    _job_guard: JobGuard<i64>,
) {
    let token = format!("{:032x}", rand::random::<u128>());
    let token_dir = PathBuf::from(&storage_dir).join(&token);
    if let Err(e) = tokio::fs::create_dir_all(&token_dir).await {
        log_ev!("cdn", trace_id, "token_mkdir_failed", "err" => format!("{e}"));
        stats::record_error_global("cdn", &format!("token mkdir failed: {e}")).await;
        let _ = edit_text_md(&api, chat_id, status_msg_id, &t("cdn.error.failed"), None).await;
        send_cdn_prompt(&api, chat_id, user_id, &flow_manager).await;
        return;
    }
    let mut dir_guard = TempDirGuard::from_path(token_dir.clone());
    let dest_path = token_dir.join(&safe_filename);

    let progress = TransferProgress::new(incoming.reported_size);
    let progress_for_ticker = progress.clone();
    let mut ticker = ProgressTicker::new(&api, chat_id, status_msg_id)
        .interval(Duration::from_secs(3))
        .with_cancel_flag(cancel_flag.clone())
        .with_keyboard(job_cancel_keyboard())
        .spawn(move |elapsed| {
            let elapsed_str = md_escape(&format_clock(elapsed.as_secs()));
            let stage = progress_for_ticker.stage();
            let snap = progress_for_ticker.snapshot();
            let text = match stage {
                Stage::Fetching => tf("cdn.stage_fetching", &[("elapsed", &elapsed_str)]),
                Stage::Copying | Stage::Streaming => tf(
                    "cdn.stage_saving",
                    &[
                        ("done", &md_escape(&snap.done)),
                        ("total", &md_escape(&snap.total)),
                        ("pct", &md_escape(&snap.percent)),
                        ("speed", &md_escape(&snap.speed)),
                        ("eta", &md_escape(&snap.eta)),
                        ("elapsed", &elapsed_str),
                    ],
                ),
                Stage::Finalizing | Stage::Done => {
                    tf("cdn.stage_finalizing", &[("elapsed", &elapsed_str)])
                }
            };
            Some(text)
        });

    let stats_job_id = stats::record_download_start(user_id, "cdn").await;

    let dl_result = tokio::select! {
        biased;
        _ = wait_for_cancel(&cancel_flag) => Err("cancelled".into()),
        res = download_telegram_file_metered(
            &api,
            &incoming.file_id,
            &dest_path,
            Some(&progress),
            Some(cancel_flag.clone()),
        ) => res,
    };

    ticker.stop_and_wait().await;

    if cancel_flag.load(Ordering::SeqCst) {
        log_ev!("cdn", trace_id, "job_cancelled", "=>" => "cancelled");
        drop(dir_guard);
        let _ = edit_text_md(&api, chat_id, status_msg_id, &t("cdn.cancelled"), None).await;
        send_cdn_prompt(&api, chat_id, user_id, &flow_manager).await;
        return;
    }

    let dl_res = match dl_result {
        Ok(r) => r,
        Err(e) => {
            log_ev!("cdn", trace_id, "download_failed", "err" => format!("{e}"));
            stats::record_error_global("cdn", &format!("download failed: {e}")).await;
            stats::record_event_user(user_id, "cdn", "create", "fail", 0).await;
            drop(dir_guard);
            let _ = edit_text_md(
                &api,
                chat_id,
                status_msg_id,
                &t("cdn.error.download_failed"),
                None,
            )
            .await;
            send_cdn_prompt(&api, chat_id, user_id, &flow_manager).await;
            return;
        }
    };

    let actual_bytes = tokio::fs::metadata(&dest_path)
        .await
        .map(|m| m.len())
        .unwrap_or(dl_res.bytes);

    if actual_bytes > config::cdn_max_file_bytes() {
        log_ev!("cdn", trace_id, "actual_too_large", "bytes" => actual_bytes);
        drop(dir_guard);
        let msg = tf(
            "cdn.error.too_large",
            &[("max", &md_escape(&fmt_bytes(config::cdn_max_file_bytes())))],
        );
        let _ = edit_text_md(&api, chat_id, status_msg_id, &msg, None).await;
        send_cdn_prompt(&api, chat_id, user_id, &flow_manager).await;
        return;
    }

    // Re-verify eligibility and remaining traffic quota against actual downloaded bytes.
    let recheck = {
        let Ok(client) = database.get().await else {
            stats::record_error_global("cdn", "db checkout failed after download").await;
            drop(dir_guard);
            let _ = edit_text_md(&api, chat_id, status_msg_id, &t("cdn.error.failed"), None).await;
            send_cdn_prompt(&api, chat_id, user_id, &flow_manager).await;
            return;
        };
        check_cdn_eligibility(&client, user_id, actual_bytes).await
    };

    let effective_ttl = match recheck {
        CdnEligibility::PaywallFeature { .. } => {
            drop(dir_guard);
            let _ = edit_text_md(&api, chat_id, status_msg_id, &t("cdn.cancelled"), None).await;
            rank::paywall::block_feature(&api, chat_id, &t("cdn.feature_name"), Rank::Esfandyar)
                .await;
            return;
        }
        CdnEligibility::QuotaBlocked { label, next_rank } => {
            log_ev!("cdn", trace_id, "actual_quota_blocked", "bytes" => actual_bytes);
            stats::record_event_user(user_id, "cdn", "quota", "blocked", 1).await;
            drop(dir_guard);
            let _ = edit_text_md(&api, chat_id, status_msg_id, &t("cdn.cancelled"), None).await;
            send_quota_blocked(&api, chat_id, &label, next_rank).await;
            return;
        }
        CdnEligibility::Allowed { ttl_secs, .. } => ttl_secs,
    };

    if cancel_flag.load(Ordering::SeqCst) {
        drop(dir_guard);
        let _ = edit_text_md(&api, chat_id, status_msg_id, &t("cdn.cancelled"), None).await;
        send_cdn_prompt(&api, chat_id, user_id, &flow_manager).await;
        return;
    }

    set_nginx_readable_perms(&token_dir, &dest_path);

    let created_at = now_epoch();
    let expires_at = created_at + effective_ttl as i64;
    let file_path_str = dest_path.to_string_lossy().into_owned();

    let db_insert_res = {
        let Ok(client) = database.get().await else {
            stats::record_error_global("cdn", "db checkout failed for insert").await;
            drop(dir_guard);
            let _ = edit_text_md(&api, chat_id, status_msg_id, &t("cdn.error.failed"), None).await;
            send_cdn_prompt(&api, chat_id, user_id, &flow_manager).await;
            return;
        };
        store::insert_link(
            &client,
            &token,
            user_id,
            &safe_filename,
            &file_path_str,
            actual_bytes as i64,
            created_at,
            expires_at,
        )
        .await
    };

    if let Err(e) = db_insert_res {
        log_ev!("cdn", trace_id, "db_insert_failed", "err" => format!("{e}"));
        stats::record_error_global("cdn", &format!("db insert failed: {e}")).await;
        stats::record_event_user(user_id, "cdn", "create", "fail", 0).await;
        drop(dir_guard);
        let _ = edit_text_md(&api, chat_id, status_msg_id, &t("cdn.error.failed"), None).await;
        send_cdn_prompt(&api, chat_id, user_id, &flow_manager).await;
        return;
    }

    // Only disarm TempDirGuard after the link row is durably committed to PostgreSQL.
    dir_guard.persist();

    let speed_bps = dl_res.speed_bps() as i64;
    if let Some(jid) = stats_job_id {
        stats::record_download_done(jid, actual_bytes as i64, None, None, Some(speed_bps)).await;
        stats::record_upload_done(jid, user_id, actual_bytes as i64, Some(speed_bps), Some(1))
            .await;
    } else if let Ok(client) = database.get().await {
        let first_up = rank::quota::get_first_upload_at(&client, user_id)
            .await
            .unwrap_or(created_at);
        let _ = rank::quota::add_traffic(&client, user_id, actual_bytes as i64, first_up).await;
    }

    stats::record_event_user(user_id, "cdn", "create", "ok", actual_bytes as i64).await;
    log_ev!(
        "cdn",
        trace_id,
        "link_created",
        "token" => &token[..6],
        "bytes" => actual_bytes,
        "ttl_secs" => effective_ttl
    );

    let cdn_url = build_cdn_url(&config::cdn_base_url(), &token, &safe_filename);
    let done_text = render_cdn_done_message(
        &safe_filename,
        actual_bytes,
        effective_ttl,
        expires_at,
        &cdn_url,
    );
    let done_kb = build_cdn_done_keyboard(&cdn_url);

    if edit_text_md(
        &api,
        chat_id,
        status_msg_id,
        &done_text,
        Some(done_kb.clone()),
    )
    .await
    .is_err()
    {
        let _ = send_text_md_with_keyboard(&api, chat_id, &done_text, done_kb).await;
    }

    send_cdn_prompt(&api, chat_id, user_id, &flow_manager).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize_cdn_filename() {
        assert_eq!(
            sanitize_cdn_filename("hello world (1).mp4"),
            "hello_world_1.mp4"
        );
        assert_eq!(sanitize_cdn_filename("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_cdn_filename("...___..."), "file_upload.bin");
        assert_eq!(sanitize_cdn_filename("گزارش پروژه.pdf"), "گزارش_پروژه.pdf");

        let long_name = format!("{}.mkv", "a".repeat(220));
        let sanitized = sanitize_cdn_filename(&long_name);
        assert!(sanitized.len() <= 160);
        assert!(sanitized.ends_with(".mkv"));
    }

    #[test]
    fn test_build_cdn_url() {
        let token = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            build_cdn_url("https://cdn.bluecraft.ir/", token, "video_1.mp4"),
            format!("https://cdn.bluecraft.ir/f/{token}/video_1.mp4")
        );
        let fa_url = build_cdn_url("https://cdn.bluecraft.ir", token, "فایل.pdf");
        assert!(fa_url.starts_with(&format!("https://cdn.bluecraft.ir/f/{token}/%")));
        assert!(fa_url.ends_with(".pdf"));
    }
}
