//! Telegram Bot API 10.0 Guest Mode handler for Persian voice/audio ASR via Pardis Studio (`shenava`).

use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use frankenstein::{
    AsyncTelegramApi, ParseMode,
    client_reqwest::Bot,
    inline_mode::{InlineQueryResult, InlineQueryResultArticle, InputTextMessageContent},
    methods::{AnswerCallbackQueryParams, AnswerGuestQueryParams, EditMessageTextParams},
    types::{CallbackQuery, InlineKeyboardMarkup, Message},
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
use crate::stt::pardis;

pub const CB_GUEST_JOB_CANCEL_PREFIX: &str = "guest:jobcancel:";
const GUEST_QUOTA_WINDOW_SECS: i64 = 365 * 86_400;
const TELEGRAM_MAX_UTF16_LEN: usize = 4096;

static ACTIVE_GUEST_ASR_JOBS: LazyLock<JobRegistry<i64>> = LazyLock::new(JobRegistry::new);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestAudioMedia {
    pub file_id: String,
    pub duration_secs: Option<u32>,
    pub file_ext: String,
}

/// Cancel an active guest ASR job for `user_id`.
pub fn cancel_guest_job(user_id: i64) -> bool {
    ACTIVE_GUEST_ASR_JOBS.cancel(&user_id)
}

/// Returns true when the guest message text is empty after stripping `@bot_username`.
pub fn is_empty_guest_mention(text: Option<&str>, bot_username: &str) -> bool {
    let raw = text.unwrap_or("").trim();
    if raw.is_empty() {
        return true;
    }
    if bot_username.is_empty() {
        return raw.starts_with('@') && !raw.contains(char::is_whitespace);
    }
    let mention = format!("@{}", bot_username.trim_start_matches('@'));
    let lower_raw = raw.to_lowercase();
    let lower_mention = mention.to_lowercase();
    if lower_raw == lower_mention {
        return true;
    }
    if let Some(rest) = lower_raw.strip_prefix(&lower_mention) {
        return rest.trim().is_empty();
    }
    false
}

/// Extract voice, audio, video_note, or audio document from a replied-to message.
pub fn extract_reply_audio(msg: &Message) -> Option<GuestAudioMedia> {
    let reply = msg.reply_to_message.as_deref()?;

    if let Some(voice) = &reply.voice {
        return Some(GuestAudioMedia {
            file_id: voice.file_id.clone(),
            duration_secs: Some(voice.duration),
            file_ext: "ogg".to_string(),
        });
    }
    if let Some(audio) = &reply.audio {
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
    if let Some(vn) = &reply.video_note {
        return Some(GuestAudioMedia {
            file_id: vn.file_id.clone(),
            duration_secs: Some(vn.duration),
            file_ext: "mp4".to_string(),
        });
    }
    if let Some(doc) = &reply.document {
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

fn guest_cancel_keyboard(user_id: i64) -> InlineKeyboardMarkup {
    let cb = format!("{CB_GUEST_JOB_CANCEL_PREFIX}{user_id}");
    crate::common::job_cancel_keyboard(&t("stt.cancel_button"), &cb, "cancel")
}

async fn answer_guest_md(
    api: &Bot,
    guest_query_id: &str,
    title: &str,
    md_text: &str,
    keyboard: Option<InlineKeyboardMarkup>,
) -> anyhow::Result<String> {
    let rendered = apply_premium_to_md(md_text);
    let content = InputTextMessageContent::builder()
        .message_text(rendered)
        .parse_mode(ParseMode::MarkdownV2)
        .build();

    let article = InlineQueryResultArticle::builder()
        .id(format!("guest_asr_{guest_query_id}"))
        .title(title.to_string())
        .input_message_content(content)
        .maybe_reply_markup(keyboard)
        .build();

    let params = AnswerGuestQueryParams::builder()
        .guest_query_id(guest_query_id.to_string())
        .result(InlineQueryResult::Article(article))
        .build();

    let resp = api.answer_guest_query(&params).await?;
    Ok(resp.result.inline_message_id)
}

async fn edit_guest_md(
    api: &Bot,
    inline_message_id: &str,
    md_text: &str,
    keyboard: Option<InlineKeyboardMarkup>,
) -> bool {
    let rendered = apply_premium_to_md(md_text);
    let params = EditMessageTextParams::builder()
        .inline_message_id(inline_message_id.to_string())
        .text(rendered)
        .parse_mode(ParseMode::MarkdownV2)
        .maybe_reply_markup(keyboard)
        .build();
    api.edit_message_text(&params).await.is_ok()
}

/// Truncate plain text so that `prefix + md_escape(body) + suffix` fits in Telegram's 4096 UTF-16 limit.
pub fn truncate_for_telegram_md(
    header_md: &str,
    raw_transcript: &str,
    truncated_notice_md: &str,
) -> String {
    let full_escaped = md_escape(raw_transcript);
    let full = format!("{header_md}{full_escaped}");
    if full.encode_utf16().count() <= TELEGRAM_MAX_UTF16_LEN {
        return full;
    }

    let overhead = header_md.encode_utf16().count() + truncated_notice_md.encode_utf16().count();
    let budget = TELEGRAM_MAX_UTF16_LEN.saturating_sub(overhead);

    let mut out = String::new();
    let mut used_utf16 = 0usize;
    for ch in raw_transcript.chars() {
        let escaped = md_escape(&ch.to_string());
        let units = escaped.encode_utf16().count();
        if used_utf16 + units > budget {
            break;
        }
        out.push_str(&escaped);
        used_utf16 += units;
    }
    format!("{header_md}{out}{truncated_notice_md}")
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

/// Entry point for `UpdateContent::GuestMessage`.
pub async fn handle_guest_message(
    api: Bot,
    msg: Message,
    database: Option<PostgresDatabase>,
) -> anyhow::Result<()> {
    let trace_id = next_trace_id();
    let Some(guest_query_id) = msg.guest_query_id.clone() else {
        log_ev!("guest_asr", trace_id, "missing_query_id", "=>" => "ignored");
        return Ok(());
    };

    let caller = msg.guest_bot_caller_user.as_deref().or(msg.from.as_deref());
    let Some(user) = caller else {
        log_ev!("guest_asr", trace_id, "missing_caller", "=>" => "ignored");
        return Ok(());
    };
    let user_id = user.id as i64;

    log_actor!("guest_asr", trace_id, user, "clicked" => "guest_message");

    let bot_username = config::bot_username();
    if !is_empty_guest_mention(msg.text.as_deref(), bot_username) {
        log_ev!("guest_asr", trace_id, "non_empty_mention", "=>" => "hint");
        let _ = answer_guest_md(
            &api,
            &guest_query_id,
            "ASR",
            &t("guest_asr.reply_audio_hint"),
            None,
        )
        .await;
        return Ok(());
    }

    let Some(media) = extract_reply_audio(&msg) else {
        log_ev!("guest_asr", trace_id, "no_reply_audio", "=>" => "hint");
        let _ = answer_guest_md(
            &api,
            &guest_query_id,
            "ASR",
            &t("guest_asr.reply_audio_hint"),
            None,
        )
        .await;
        return Ok(());
    };

    let Some((cancel_flag, job_guard)) = ACTIVE_GUEST_ASR_JOBS.try_register(user_id) else {
        log_ev!("guest_asr", trace_id, "busy_guard", "user_id" => user_id, "outcome" => "blocked");
        let _ = answer_guest_md(
            &api,
            &guest_query_id,
            "ASR",
            &t("active_job_running"),
            None,
        )
        .await;
        return Ok(());
    };

    log_ev!("guest_asr", trace_id, "answer_initial", "ext" => media.file_ext.as_str());
    let inline_message_id = match answer_guest_md(
        &api,
        &guest_query_id,
        "ASR",
        &t("guest_asr.stage_downloading"),
        Some(guest_cancel_keyboard(user_id)),
    )
    .await
    {
        Ok(id) => id,
        Err(e) => {
            log_ev!("guest_asr", trace_id, "answer_initial_fail", "err" => e.to_string());
            crate::stats::record_error_global("guest_asr", format!("answerGuestQuery failed: {e}"))
                .await;
            drop(job_guard);
            return Err(e);
        }
    };

    let lang = LANG.try_with(|l| l.clone()).unwrap_or_else(|_| "fa".to_string());

    crate::app::spawn_user_task(async move {
        let _guard = job_guard;
        LANG.scope(lang, async move {
            run_guest_asr_pipeline(
                api,
                inline_message_id,
                user_id,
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

/// Handle `guest:jobcancel:{owner_user_id}` callback from the inline cancel button.
pub async fn handle_guest_cancel_callback(api: &Bot, cq: &CallbackQuery) {
    let trace_id = next_trace_id();
    let clicker_id = cq.from.id as i64;
    let data = cq.data.as_deref().unwrap_or("");
    log_actor!("guest_asr", trace_id, &cq.from, "clicked" => data);

    let owner_id = data
        .strip_prefix(CB_GUEST_JOB_CANCEL_PREFIX)
        .and_then(|s| s.parse::<i64>().ok());

    if owner_id != Some(clicker_id) {
        let _ = api
            .answer_callback_query(
                &AnswerCallbackQueryParams::builder()
                    .callback_query_id(cq.id.clone())
                    .text(t("guest_asr.cancel_not_owner"))
                    .show_alert(true)
                    .build(),
            )
            .await;
        return;
    }

    let cancelled = cancel_guest_job(clicker_id);
    log_ev!("guest_asr", trace_id, "cancel_requested", "cancelled" => cancelled);

    let _ = api
        .answer_callback_query(
            &AnswerCallbackQueryParams::builder()
                .callback_query_id(cq.id.clone())
                .text(t("stt.job_cancelled"))
                .build(),
        )
        .await;

    if let Some(inline_id) = cq.inline_message_id.as_deref() {
        let _ = edit_guest_md(api, inline_id, &t("guest_asr.cancelled"), None).await;
    }
}

async fn run_guest_asr_pipeline(
    api: Bot,
    inline_message_id: String,
    user_id: i64,
    media: GuestAudioMedia,
    database: Option<PostgresDatabase>,
    cancel_flag: std::sync::Arc<AtomicBool>,
    trace_id: u64,
) {
    let overall_start = Instant::now();

    let dir_guard = match TempDirGuard::create("guest_asr", trace_id) {
        Ok(g) => g,
        Err(e) => {
            log_ev!("guest_asr", trace_id, "temp_dir_fail", "err" => e.to_string());
            crate::stats::record_error_global("guest_asr", format!("temp dir failed: {e}")).await;
            edit_guest_md(&api, &inline_message_id, &t("guest_asr.failed"), None).await;
            return;
        }
    };
    let input_path = dir_guard.path().join(format!("input.{}", media.file_ext));
    let Some(input_str) = input_path.to_str() else {
        edit_guest_md(&api, &inline_message_id, &t("guest_asr.failed"), None).await;
        return;
    };

    // Stage 1: Download audio from Telegram.
    log_ev!("guest_asr", trace_id, "download_start", "file_id" => crate::log::trunc(&media.file_id));
    let dl = match download_telegram_file(&api, &media.file_id, input_str).await {
        Ok(res) => res,
        Err(e) => {
            log_ev!("guest_asr", trace_id, "download_fail", "err" => e.to_string());
            crate::stats::record_event_user(user_id, "guest_asr", "shenava", "fail", 0).await;
            crate::stats::record_error_global("guest_asr", format!("download failed: {e}")).await;
            edit_guest_md(
                &api,
                &inline_message_id,
                &t("guest_asr.download_failed"),
                None,
            )
            .await;
            return;
        }
    };
    log_ev!("guest_asr", trace_id, "download_ok", "bytes" => dl.bytes);

    if cancel_flag.load(Ordering::SeqCst) {
        log_ev!("guest_asr", trace_id, "cancelled_after_download", "=>" => "ok");
        edit_guest_md(&api, &inline_message_id, &t("guest_asr.cancelled"), None).await;
        return;
    }

    // Determine duration for the 3-hour free quota.
    let duration_secs: i64 = if let Some(d) = media.duration_secs.filter(|&d| d > 0) {
        d as i64
    } else {
        probe_duration(&input_path)
            .await
            .map(|d| d as i64)
            .unwrap_or(1)
            .max(1)
    };

    // Reserve free quota (default 3 hours per user for testing).
    let free_limit = config::guest_asr_free_secs();
    let mut reserved = false;
    if let Some(db) = database.as_ref() {
        log_ev!("guest_asr", trace_id, "quota_reserve_enter", "secs" => duration_secs, "limit" => free_limit);
        let reserve_res = match db.get().await {
            Ok(client) => {
                reserve_usage(
                    &client,
                    user_id,
                    QuotaKind::GuestAsrFree,
                    duration_secs,
                    GUEST_QUOTA_WINDOW_SECS,
                    free_limit,
                )
                .await
            }
            Err(e) => {
                log_ev!("guest_asr", trace_id, "quota_db_fail", "err" => e.to_string());
                crate::stats::record_error_global("guest_asr", format!("quota db checkout: {e}"))
                    .await;
                edit_guest_md(&api, &inline_message_id, &t("guest_asr.failed"), None).await;
                return;
            }
        };

        match reserve_res {
            Ok(Some(used)) => {
                reserved = true;
                log_ev!("guest_asr", trace_id, "quota_reserved", "used" => used, "limit" => free_limit);
            }
            Ok(None) => {
                let used = if let Ok(client) = db.get().await {
                    get_usage(&client, user_id, QuotaKind::GuestAsrFree, GUEST_QUOTA_WINDOW_SECS)
                        .await
                        .unwrap_or(free_limit)
                } else {
                    free_limit
                };
                let remaining = (free_limit - used).max(0);
                log_ev!("guest_asr", trace_id, "quota_exceeded", "used" => used, "limit" => free_limit);
                let msg = tf(
                    "guest_asr.quota_exceeded",
                    &[
                        ("limit", &md_escape(&format_free_time(free_limit))),
                        ("remaining", &md_escape(&format_free_time(remaining))),
                    ],
                );
                edit_guest_md(&api, &inline_message_id, &msg, None).await;
                return;
            }
            Err(e) => {
                log_ev!("guest_asr", trace_id, "quota_reserve_fail", "err" => e.to_string());
                crate::stats::record_error_global("guest_asr", format!("quota reserve failed: {e}"))
                    .await;
                edit_guest_md(&api, &inline_message_id, &t("guest_asr.failed"), None).await;
                return;
            }
        }
    }

    macro_rules! refund_quota {
        ($why:expr) => {
            if reserved {
                if let Some(db) = database.as_ref() {
                    log_ev!("guest_asr", trace_id, "quota_refund", "why" => $why);
                    if let Ok(client) = db.get().await {
                        if let Err(e) = refund_usage(
                            &client,
                            user_id,
                            QuotaKind::GuestAsrFree,
                            duration_secs,
                            GUEST_QUOTA_WINDOW_SECS,
                        )
                        .await
                        {
                            log_ev!("guest_asr", trace_id, "quota_refund_fail", "err" => e.to_string());
                            crate::stats::record_error_global("guest_asr", "guest_asr_refund_fail")
                                .await;
                        }
                    }
                }
            }
        };
    }

    // Stage 2: Transcribe with Pardis Studio (`shenava`, `verbose_json`) + live inline ticker.
    let ticker_stop = std::sync::Arc::new(AtomicBool::new(false));
    let ticker_stop_clone = ticker_stop.clone();
    let ticker_cancel = cancel_flag.clone();
    let ticker_api = api.clone();
    let ticker_inline_id = inline_message_id.clone();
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
                    let _ = edit_guest_md(
                        &ticker_api,
                        &ticker_inline_id,
                        &md,
                        Some(guest_cancel_keyboard(user_id)),
                    )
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

    let denoise_model = crate::stt::asr_menu::get_user_denoise_choice(user_id).model_id();
    log_ev!(
        "guest_asr",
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

    let transcribe_outcome = tokio::select! {
        res = pardis::transcribe_file_with_denoise(&input_path, "fa", "verbose_json", denoise_model) => Some(res),
        _ = cancel_wait => None,
    };

    // Always stop and await ticker before final edit.
    ticker_stop.store(true, Ordering::SeqCst);
    let _ = ticker_handle.await;

    let Some(result) = transcribe_outcome else {
        log_ev!("guest_asr", trace_id, "cancelled_during_transcribe", "=>" => "ok");
        refund_quota!("cancelled_during_transcribe");
        edit_guest_md(&api, &inline_message_id, &t("guest_asr.cancelled"), None).await;
        return;
    };

    let transcript = match result {
        Ok(res) => res,
        Err(e) => {
            log_ev!("guest_asr", trace_id, "pardis_call_fail", "err" => e.to_string());
            refund_quota!("pardis_call_fail");
            crate::stats::record_event_user(user_id, "guest_asr", "shenava", "fail", duration_secs)
                .await;
            crate::stats::record_error_global("guest_asr", format!("pardis failed: {e}")).await;
            edit_guest_md(&api, &inline_message_id, &t("guest_asr.failed"), None).await;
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

    let edited = edit_guest_md(&api, &inline_message_id, &final_md, None).await;
    log_ev!(
        "guest_asr",
        trace_id,
        "transcribe_done",
        "edited" => edited,
        "chars" => body.chars().count(),
        "segments" => transcript.segments.len()
    );

    crate::stats::record_event_user(user_id, "guest_asr", "shenava", "ok", duration_secs).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_empty_guest_mention() {
        assert!(is_empty_guest_mention(Some("@rostam_bot"), "rostam_bot"));
        assert!(is_empty_guest_mention(Some("  @Rostam_Bot  "), "rostam_bot"));
        assert!(is_empty_guest_mention(None, "rostam_bot"));
        assert!(is_empty_guest_mention(Some("   "), "rostam_bot"));
        assert!(!is_empty_guest_mention(
            Some("@rostam_bot summarize"),
            "rostam_bot"
        ));
        assert!(!is_empty_guest_mention(Some("hello"), "rostam_bot"));
    }

    #[test]
    fn test_truncate_for_telegram_md_respects_utf16_limit() {
        let header = "🎙 *متن صوتی*\n\n";
        let notice = "\n\n_\\.\\.\\. متن کوتاه شد_";
        let long_text = "سلام دنیا. ".repeat(600);
        let out = truncate_for_telegram_md(header, &long_text, notice);
        assert!(out.encode_utf16().count() <= TELEGRAM_MAX_UTF16_LEN);
        assert!(out.ends_with(notice));
    }

    #[test]
    fn test_guest_cancel_lifecycle() {
        let uid = 999_777_001;
        let (flag, guard) = ACTIVE_GUEST_ASR_JOBS.register_with_guard(uid);
        assert!(ACTIVE_GUEST_ASR_JOBS.is_active(&uid));
        assert!(cancel_guest_job(uid));
        assert!(flag.load(Ordering::SeqCst));
        drop(guard);
        assert!(!ACTIVE_GUEST_ASR_JOBS.is_active(&uid));
    }
}
