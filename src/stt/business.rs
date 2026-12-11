//! Telegram Business / Chat Automation Persian ASR handler powered by Pardis Studio (`shenava`).

use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use frankenstein::{
    AsyncTelegramApi, ParseMode,
    client_reqwest::Bot,
    methods::{
        DeleteBusinessMessagesParams, EditMessageTextParams, GetBusinessConnectionParams,
        SendMessageParams,
    },
    types::{BusinessConnection, Message, ReplyParameters},
};

use crate::bot::download_telegram_file;
use crate::common::dir::TempDirGuard;
use crate::common::ffmpeg::probe_duration;
use crate::common::job::JobRegistry;
use crate::config;
use crate::database::postgresql::PostgresDatabase;
use crate::i18n::{LANG, apply_premium_to_md, md_escape, t, tf};
use crate::log::next_trace_id;
use crate::rank::quota::{QuotaKind, get_usage, refund_usage, reserve_usage};
use crate::stt::guest::{GuestAudioMedia, truncate_for_telegram_md};
use crate::stt::pardis;

const BUSINESS_QUOTA_WINDOW_SECS: i64 = 365 * 86_400;

#[derive(Debug, Clone)]
pub struct BusinessConnInfo {
    pub owner_user_id: i64,
    pub owner_chat_id: i64,
    pub can_reply: bool,
    pub can_delete_all: bool,
    pub is_enabled: bool,
}

static BUSINESS_CONNECTIONS: LazyLock<DashMap<String, BusinessConnInfo>> =
    LazyLock::new(DashMap::new);
static ACTIVE_BUSINESS_ASR_JOBS: LazyLock<JobRegistry<i64>> = LazyLock::new(JobRegistry::new);

/// Cancel an active business ASR job for `owner_user_id`.
#[allow(dead_code)]
pub fn cancel_business_job(owner_user_id: i64) -> bool {
    ACTIVE_BUSINESS_ASR_JOBS.cancel(&owner_user_id)
}

/// Extract voice, video_note, audio, or audio document directly from a message.
pub fn extract_message_audio(msg: &Message) -> Option<GuestAudioMedia> {
    if let Some(voice) = &msg.voice {
        return Some(GuestAudioMedia {
            file_id: voice.file_id.clone(),
            duration_secs: Some(voice.duration),
            file_ext: "ogg".to_string(),
        });
    }
    if let Some(vn) = &msg.video_note {
        return Some(GuestAudioMedia {
            file_id: vn.file_id.clone(),
            duration_secs: Some(vn.duration),
            file_ext: "mp4".to_string(),
        });
    }
    if let Some(audio) = &msg.audio {
        let ext = audio
            .file_name
            .as_deref()
            .and_then(|n| std::path::Path::new(n).extension())
            .and_then(|e| e.to_str())
            .filter(|e| !e.is_empty() && e.len() <= 8)
            .unwrap_or("mp3")
            .to_string();
        return Some(GuestAudioMedia {
            file_id: audio.file_id.clone(),
            duration_secs: Some(audio.duration),
            file_ext: ext,
        });
    }
    if let Some(doc) = &msg.document {
        if doc
            .mime_type
            .as_deref()
            .map(|m| m.starts_with("audio/"))
            .unwrap_or(false)
        {
            let ext = doc
                .file_name
                .as_deref()
                .and_then(|n| std::path::Path::new(n).extension())
                .and_then(|e| e.to_str())
                .filter(|e| !e.is_empty() && e.len() <= 8)
                .unwrap_or("ogg")
                .to_string();
            return Some(GuestAudioMedia {
                file_id: doc.file_id.clone(),
                duration_secs: None,
                file_ext: ext,
            });
        }
    }
    None
}

/// Returns true when the owner's reply text is a manual transcription trigger.
pub fn is_business_reply_trigger(text: Option<&str>, bot_username: &str) -> bool {
    let raw = text.unwrap_or("").trim();
    if raw.is_empty() {
        return false;
    }
    let lower = raw.to_lowercase();
    if matches!(lower.as_str(), "." | "/asr" | "asr" | "متن" | "تبدیل") {
        return true;
    }
    if !bot_username.is_empty() {
        let mention = format!("@{}", bot_username.trim_start_matches('@')).to_lowercase();
        if lower == mention {
            return true;
        }
    }
    false
}

fn info_from_conn(conn: &BusinessConnection) -> BusinessConnInfo {
    let can_reply = conn
        .rights
        .as_ref()
        .and_then(|r| r.can_reply)
        .unwrap_or(false);
    let can_delete_all = conn
        .rights
        .as_ref()
        .and_then(|r| r.can_delete_all_messages)
        .unwrap_or(false);
    BusinessConnInfo {
        owner_user_id: conn.user.id as i64,
        owner_chat_id: conn.user_chat_id as i64,
        can_reply,
        can_delete_all,
        is_enabled: conn.is_enabled,
    }
}

async fn resolve_connection(api: &Bot, conn_id: &str) -> Option<BusinessConnInfo> {
    if let Some(entry) = BUSINESS_CONNECTIONS.get(conn_id) {
        return Some(entry.clone());
    }
    let params = GetBusinessConnectionParams::builder()
        .business_connection_id(conn_id.to_string())
        .build();
    let resp = api.get_business_connection(&params).await.ok()?;
    let info = info_from_conn(&resp.result);
    BUSINESS_CONNECTIONS.insert(conn_id.to_string(), info.clone());
    Some(info)
}

/// Handle `UpdateContent::BusinessConnection` (connect / update / disconnect).
pub async fn handle_business_connection(api: &Bot, conn: BusinessConnection) {
    let trace_id = next_trace_id();
    log_actor!(
        "business_asr",
        trace_id,
        &conn.user,
        "event" => "business_connection",
        "enabled" => conn.is_enabled
    );

    let info = info_from_conn(&conn);
    if conn.is_enabled {
        BUSINESS_CONNECTIONS.insert(conn.id.clone(), info.clone());
        let text = apply_premium_to_md(&t("business_asr.connected"));
        let params = SendMessageParams::builder()
            .chat_id(info.owner_chat_id)
            .text(text)
            .parse_mode(ParseMode::MarkdownV2)
            .build();
        let _ = api.send_message(&params).await;
    } else {
        BUSINESS_CONNECTIONS.remove(&conn.id);
    }
}

/// Handle `UpdateContent::BusinessMessage`:
/// - Incoming voice/video_note/audio from another user -> auto-transcribe immediately.
/// - Outgoing reply by the business owner with `.` / `/asr` / `@bot` on a voice/video_note/audio -> transcribe on demand.
pub async fn handle_business_message(
    api: Bot,
    msg: Message,
    database: Option<PostgresDatabase>,
) -> anyhow::Result<()> {
    let trace_id = next_trace_id();
    let Some(conn_id) = msg.business_connection_id.clone() else {
        log_ev!("business_asr", trace_id, "missing_conn_id", "=>" => "ignored");
        return Ok(());
    };

    let Some(conn_info) = resolve_connection(&api, &conn_id).await else {
        log_ev!("business_asr", trace_id, "resolve_conn_fail", "=>" => "ignored");
        return Ok(());
    };
    if !conn_info.is_enabled {
        log_ev!("business_asr", trace_id, "conn_disabled", "=>" => "ignored");
        return Ok(());
    }

    let sender = msg.from.as_deref();
    let sender_id = sender.map(|u| u.id as i64).unwrap_or(0);
    let is_owner = sender_id == conn_info.owner_user_id;

    // Determine whether this message triggers transcription.
    let (media, reply_target_msg_id, trigger_kind, owner_trigger_msg_id) = if !is_owner {
        // Incoming message from the other party in a connected private chat.
        let Some(media) = extract_message_audio(&msg) else {
            return Ok(());
        };
        (media, msg.message_id, "auto_incoming", None)
    } else {
        // Outgoing message from the business owner: check for manual reply trigger.
        let bot_username = config::bot_username();
        if !is_business_reply_trigger(msg.text.as_deref(), bot_username) {
            return Ok(());
        }
        let Some(replied) = msg.reply_to_message.as_deref() else {
            return Ok(());
        };
        let Some(media) = extract_message_audio(replied) else {
            return Ok(());
        };
        (media, replied.message_id, "owner_reply", Some(msg.message_id))
    };

    if let Some(u) = sender {
        log_actor!("business_asr", trace_id, u, "trigger" => trigger_kind);
    } else {
        log_actor_id!("business_asr", trace_id, conn_info.owner_user_id, "trigger" => trigger_kind);
    }

    let Some((cancel_flag, job_guard)) = ACTIVE_BUSINESS_ASR_JOBS.try_register(conn_info.owner_user_id)
    else {
        log_ev!("business_asr", trace_id, "busy_guard", "owner" => conn_info.owner_user_id, "=>" => "blocked");
        return Ok(());
    };

    // If owner sent a short trigger like `.` and bot can delete messages, clean it up.
    if let (Some(trigger_msg_id), true) = (owner_trigger_msg_id, conn_info.can_delete_all) {
        let del = DeleteBusinessMessagesParams::builder()
            .business_connection_id(conn_id.clone())
            .message_ids(vec![trigger_msg_id])
            .build();
        let _ = api.delete_business_messages(&del).await;
    }

    // Decide delivery target: reply directly in the business chat if `can_reply`,
    // otherwise deliver privately to the owner's DM with the bot.
    let reply_in_business_chat = conn_info.can_reply;
    let target_chat_id = if reply_in_business_chat {
        msg.chat.id
    } else {
        conn_info.owner_chat_id
    };
    let delivery_conn_id = if reply_in_business_chat {
        Some(conn_id.clone())
    } else {
        None
    };
    let reply_params = if reply_in_business_chat {
        Some(
            ReplyParameters::builder()
                .message_id(reply_target_msg_id)
                .allow_sending_without_reply(true)
                .build(),
        )
    } else {
        None
    };

    log_ev!(
        "business_asr",
        trace_id,
        "send_initial",
        "in_chat" => reply_in_business_chat,
        "ext" => media.file_ext.as_str()
    );

    let initial_text = apply_premium_to_md(&t("guest_asr.stage_downloading"));
    let send_params = SendMessageParams::builder()
        .maybe_business_connection_id(delivery_conn_id.clone())
        .chat_id(target_chat_id)
        .text(initial_text)
        .parse_mode(ParseMode::MarkdownV2)
        .maybe_reply_parameters(reply_params)
        .build();

    let status_msg_id = match api.send_message(&send_params).await {
        Ok(resp) => resp.result.message_id,
        Err(e) => {
            log_ev!("business_asr", trace_id, "send_initial_fail", "err" => e.to_string());
            crate::stats::record_error_global("business_asr", format!("sendMessage failed: {e}"))
                .await;
            drop(job_guard);
            return Err(e.into());
        }
    };

    let lang = LANG.try_with(|l| l.clone()).unwrap_or_else(|_| "fa".to_string());

    crate::app::spawn_user_task(async move {
        let _guard = job_guard;
        LANG.scope(lang, async move {
            run_business_asr_pipeline(
                api,
                delivery_conn_id,
                target_chat_id,
                status_msg_id,
                conn_info.owner_user_id,
                media,
                database,
                cancel_flag,
                trace_id,
            )
            .await;
        })
        .await;
    });

    Ok(())
}

async fn edit_business_md(
    api: &Bot,
    conn_id: &Option<String>,
    chat_id: i64,
    message_id: i32,
    md_text: &str,
) -> bool {
    let rendered = apply_premium_to_md(md_text);
    let params = EditMessageTextParams::builder()
        .maybe_business_connection_id(conn_id.clone())
        .chat_id(chat_id)
        .message_id(message_id)
        .text(rendered)
        .parse_mode(ParseMode::MarkdownV2)
        .build();
    api.edit_message_text(&params).await.is_ok()
}

fn format_free_time(secs: i64) -> String {
    let secs = secs.max(0);
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    if hours > 0 && mins > 0 {
        tf(
            "rank.duration_hours_minutes",
            &[("hours", &hours.to_string()), ("mins", &mins.to_string())],
        )
    } else if hours > 0 {
        tf("rank.duration_hours", &[("hours", &hours.to_string())])
    } else {
        tf("rank.duration_minutes", &[("mins", &mins.max(1).to_string())])
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_business_asr_pipeline(
    api: Bot,
    conn_id: Option<String>,
    chat_id: i64,
    status_msg_id: i32,
    owner_user_id: i64,
    media: GuestAudioMedia,
    database: Option<PostgresDatabase>,
    cancel_flag: std::sync::Arc<AtomicBool>,
    trace_id: u64,
) {
    let overall_start = Instant::now();

    let dir_guard = match TempDirGuard::create("business_asr", trace_id) {
        Ok(g) => g,
        Err(e) => {
            log_ev!("business_asr", trace_id, "temp_dir_fail", "err" => e.to_string());
            crate::stats::record_error_global("business_asr", format!("temp dir failed: {e}"))
                .await;
            edit_business_md(&api, &conn_id, chat_id, status_msg_id, &t("guest_asr.failed")).await;
            return;
        }
    };
    let input_path = dir_guard.path().join(format!("input.{}", media.file_ext));
    let Some(input_str) = input_path.to_str() else {
        edit_business_md(&api, &conn_id, chat_id, status_msg_id, &t("guest_asr.failed")).await;
        return;
    };

    log_ev!(
        "business_asr",
        trace_id,
        "download_start",
        "file_id" => crate::log::trunc(&media.file_id)
    );
    let dl = match download_telegram_file(&api, &media.file_id, input_str).await {
        Ok(res) => res,
        Err(e) => {
            log_ev!("business_asr", trace_id, "download_fail", "err" => e.to_string());
            crate::stats::record_event_user(owner_user_id, "business_asr", "shenava", "fail", 0)
                .await;
            crate::stats::record_error_global("business_asr", format!("download failed: {e}"))
                .await;
            edit_business_md(
                &api,
                &conn_id,
                chat_id,
                status_msg_id,
                &t("guest_asr.download_failed"),
            )
            .await;
            return;
        }
    };
    log_ev!("business_asr", trace_id, "download_ok", "bytes" => dl.bytes);

    let duration_secs: i64 = if let Some(d) = media.duration_secs.filter(|&d| d > 0) {
        d as i64
    } else {
        probe_duration(&input_path)
            .await
            .map(|d| d as i64)
            .unwrap_or(1)
            .max(1)
    };

    let free_limit = config::guest_asr_free_secs();
    let mut reserved = false;
    if let Some(db) = database.as_ref() {
        log_ev!("business_asr", trace_id, "quota_reserve_enter", "secs" => duration_secs, "limit" => free_limit);
        let reserve_res = match db.get().await {
            Ok(client) => {
                reserve_usage(
                    &client,
                    owner_user_id,
                    QuotaKind::GuestAsrFree,
                    duration_secs,
                    BUSINESS_QUOTA_WINDOW_SECS,
                    free_limit,
                )
                .await
            }
            Err(e) => {
                log_ev!("business_asr", trace_id, "quota_db_fail", "err" => e.to_string());
                crate::stats::record_error_global(
                    "business_asr",
                    format!("quota db checkout: {e}"),
                )
                .await;
                edit_business_md(&api, &conn_id, chat_id, status_msg_id, &t("guest_asr.failed"))
                    .await;
                return;
            }
        };

        match reserve_res {
            Ok(Some(used)) => {
                reserved = true;
                log_ev!("business_asr", trace_id, "quota_reserved", "used" => used, "limit" => free_limit);
            }
            Ok(None) => {
                let used = if let Ok(client) = db.get().await {
                    get_usage(
                        &client,
                        owner_user_id,
                        QuotaKind::GuestAsrFree,
                        BUSINESS_QUOTA_WINDOW_SECS,
                    )
                    .await
                    .unwrap_or(free_limit)
                } else {
                    free_limit
                };
                let remaining = (free_limit - used).max(0);
                log_ev!("business_asr", trace_id, "quota_exceeded", "used" => used, "limit" => free_limit);
                let msg = tf(
                    "guest_asr.quota_exceeded",
                    &[
                        ("limit", &md_escape(&format_free_time(free_limit))),
                        ("remaining", &md_escape(&format_free_time(remaining))),
                    ],
                );
                edit_business_md(&api, &conn_id, chat_id, status_msg_id, &msg).await;
                return;
            }
            Err(e) => {
                log_ev!("business_asr", trace_id, "quota_reserve_fail", "err" => e.to_string());
                crate::stats::record_error_global(
                    "business_asr",
                    format!("quota reserve failed: {e}"),
                )
                .await;
                edit_business_md(&api, &conn_id, chat_id, status_msg_id, &t("guest_asr.failed"))
                    .await;
                return;
            }
        }
    }

    macro_rules! refund_quota {
        ($why:expr) => {
            if reserved {
                if let Some(db) = database.as_ref() {
                    log_ev!("business_asr", trace_id, "quota_refund", "why" => $why);
                    if let Ok(client) = db.get().await {
                        let _ = refund_usage(
                            &client,
                            owner_user_id,
                            QuotaKind::GuestAsrFree,
                            duration_secs,
                            BUSINESS_QUOTA_WINDOW_SECS,
                        )
                        .await;
                    }
                }
            }
        };
    }

    // Live progress ticker while Pardis Studio transcribes.
    let ticker_stop = std::sync::Arc::new(AtomicBool::new(false));
    let ticker_stop_clone = ticker_stop.clone();
    let ticker_cancel = cancel_flag.clone();
    let ticker_api = api.clone();
    let ticker_conn = conn_id.clone();
    let ticker_lang = LANG.try_with(|l| l.clone()).unwrap_or_else(|_| "fa".to_string());
    let dur_str = pardis::format_ts(duration_secs as f64);

    let ticker_handle = crate::app::spawn_user_task(async move {
        LANG.scope(ticker_lang, async move {
            let started = Instant::now();
            let mut last_rendered = String::new();
            loop {
                if ticker_stop_clone.load(Ordering::SeqCst) || ticker_cancel.load(Ordering::SeqCst)
                {
                    break;
                }
                let elapsed = started.elapsed().as_secs();
                let md = tf(
                    "guest_asr.stage_transcribing",
                    &[
                        ("duration", &md_escape(&dur_str)),
                        ("elapsed", &elapsed.to_string()),
                    ],
                );
                if md != last_rendered {
                    let _ =
                        edit_business_md(&ticker_api, &ticker_conn, chat_id, status_msg_id, &md)
                            .await;
                    last_rendered = md;
                }
                for _ in 0..15 {
                    if ticker_stop_clone.load(Ordering::SeqCst)
                        || ticker_cancel.load(Ordering::SeqCst)
                    {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        })
        .await;
    });

    let denoise_model = crate::stt::asr_menu::get_user_denoise_choice(owner_user_id).model_id();
    log_ev!(
        "business_asr",
        trace_id,
        "pardis_call_start",
        "model" => config::pardis_studio_model(),
        "denoise" => denoise_model.unwrap_or("none")
    );
    let cancel_wait = async {
        while !cancel_flag.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };

    let outcome = tokio::select! {
        res = pardis::transcribe_file_with_denoise(&input_path, "fa", "verbose_json", denoise_model) => Some(res),
        _ = cancel_wait => None,
    };

    ticker_stop.store(true, Ordering::SeqCst);
    let _ = ticker_handle.await;

    let Some(result) = outcome else {
        log_ev!("business_asr", trace_id, "cancelled", "=>" => "ok");
        refund_quota!("cancelled");
        edit_business_md(&api, &conn_id, chat_id, status_msg_id, &t("guest_asr.cancelled")).await;
        return;
    };

    let transcript = match result {
        Ok(res) => res,
        Err(e) => {
            log_ev!("business_asr", trace_id, "pardis_call_fail", "err" => e.to_string());
            refund_quota!("pardis_call_fail");
            crate::stats::record_event_user(
                owner_user_id,
                "business_asr",
                "shenava",
                "fail",
                duration_secs,
            )
            .await;
            crate::stats::record_error_global("business_asr", format!("pardis failed: {e}")).await;
            edit_business_md(&api, &conn_id, chat_id, status_msg_id, &t("guest_asr.failed")).await;
            return;
        }
    };

    let formatted = pardis::format_timestamped_transcript(&transcript);
    let body = if formatted.trim().is_empty() {
        t("stt.no_speech_detected")
    } else {
        formatted
    };

    let elapsed_secs = format!("{:.1}", overall_start.elapsed().as_secs_f64());
    let dur_display = pardis::format_ts(transcript.duration.unwrap_or(duration_secs as f64));
    let header = tf(
        "guest_asr.result_header",
        &[
            ("duration", &md_escape(&dur_display)),
            ("elapsed", &md_escape(&elapsed_secs)),
        ],
    );
    let final_md = truncate_for_telegram_md(&header, &body, &t("guest_asr.truncated_notice"));

    let edited = edit_business_md(&api, &conn_id, chat_id, status_msg_id, &final_md).await;
    log_ev!(
        "business_asr",
        trace_id,
        "transcribe_done",
        "edited" => edited,
        "chars" => body.chars().count(),
        "segments" => transcript.segments.len()
    );
    crate::stats::record_event_user(
        owner_user_id,
        "business_asr",
        "shenava",
        "ok",
        duration_secs,
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_business_reply_trigger() {
        assert!(is_business_reply_trigger(Some("."), "Rostam_robot"));
        assert!(is_business_reply_trigger(Some(" /asr "), "Rostam_robot"));
        assert!(is_business_reply_trigger(Some("متن"), "Rostam_robot"));
        assert!(is_business_reply_trigger(Some("@rostam_robot"), "Rostam_robot"));
        assert!(!is_business_reply_trigger(Some("سلام چطوری"), "Rostam_robot"));
        assert!(!is_business_reply_trigger(None, "Rostam_robot"));
    }
}
