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
const TELEGRAM_MAX_UTF16_LEN: usize = 4000;
const RICH_MESSAGE_MAX_CHARS: usize = 30_000;
const RICH_PARAGRAPH_MAX_CHARS: usize = 2_000;
pub const MAX_BUSINESS_VOICE_DURATION_SECS: u32 = 600;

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

/// Returns true when a voice message duration is within the 10-minute (600s) limit.
pub fn is_voice_within_duration_limit(duration_secs: u32) -> bool {
    duration_secs <= MAX_BUSINESS_VOICE_DURATION_SECS
}

/// Extract ONLY Telegram voice messages (`msg.voice`, Ogg/Opus `.oga`/`.ogg`)
/// and circular video notes (`msg.video_note`, `.mp4`) from a message.
/// Non-voice audio files (`msg.audio`) and documents are ignored.
pub fn extract_message_audio(msg: &Message) -> Option<GuestAudioMedia> {
    if let Some(voice) = msg.voice.as_ref() {
        if let Some(mime) = voice.mime_type.as_deref() {
            let lower = mime.to_ascii_lowercase();
            let allowed = lower.starts_with("audio/ogg")
                || lower.starts_with("audio/opus")
                || lower.starts_with("audio/oga");
            if !allowed {
                return None;
            }
        }
        return Some(GuestAudioMedia {
            file_id: voice.file_id.clone(),
            duration_secs: Some(voice.duration),
            file_ext: "oga".to_string(),
        });
    }
    if let Some(vn) = msg.video_note.as_ref() {
        return Some(GuestAudioMedia {
            file_id: vn.file_id.clone(),
            duration_secs: Some(vn.duration),
            file_ext: "mp4".to_string(),
        });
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
        (
            media,
            replied.message_id,
            "owner_reply",
            Some(msg.message_id),
        )
    };

    if let Some(u) = sender {
        log_actor!("business_asr", trace_id, u, "trigger" => trigger_kind);
    } else {
        log_actor_id!("business_asr", trace_id, conn_info.owner_user_id, "trigger" => trigger_kind);
    }

    // Enforce 10-minute (600s) voice limit before downloading.
    if let Some(dur) = media.duration_secs {
        if !is_voice_within_duration_limit(dur) {
            log_ev!(
                "business_asr",
                trace_id,
                "duration_limit_exceeded",
                "secs" => dur,
                "max" => MAX_BUSINESS_VOICE_DURATION_SECS,
                "=>" => "blocked"
            );
            if is_owner {
                let target_chat_id = if conn_info.can_reply {
                    msg.chat.id
                } else {
                    conn_info.owner_chat_id
                };
                let delivery_conn_id = if conn_info.can_reply {
                    Some(conn_id.clone())
                } else {
                    None
                };
                let reply_params = if conn_info.can_reply {
                    Some(
                        ReplyParameters::builder()
                            .message_id(reply_target_msg_id)
                            .allow_sending_without_reply(true)
                            .build(),
                    )
                } else {
                    None
                };
                let text = apply_premium_to_md(&t("business_asr.voice_too_long"));
                let params = SendMessageParams::builder()
                    .maybe_business_connection_id(delivery_conn_id)
                    .chat_id(target_chat_id)
                    .text(text)
                    .parse_mode(ParseMode::MarkdownV2)
                    .maybe_reply_parameters(reply_params)
                    .build();
                let _ = api.send_message(&params).await;
            }
            return Ok(());
        }
    }

    let Some((cancel_flag, job_guard)) =
        ACTIVE_BUSINESS_ASR_JOBS.try_register(conn_info.owner_user_id)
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

    let lang = LANG
        .try_with(|l| l.clone())
        .unwrap_or_else(|_| "fa".to_string());

    crate::app::spawn_user_task(async move {
        let _guard = job_guard;
        LANG.scope(lang, async move {
            run_business_asr_pipeline(
                api,
                delivery_conn_id,
                target_chat_id,
                conn_info.owner_chat_id,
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
        tf(
            "rank.duration_minutes",
            &[("mins", &mins.max(1).to_string())],
        )
    }
}

/// Returns true when `header_md + md_escape(raw_transcript)` exceeds Telegram's 4096 UTF-16 limit.
pub fn is_transcript_truncated(header_md: &str, raw_transcript: &str) -> bool {
    let full = format!("{header_md}{}", md_escape(raw_transcript));
    full.encode_utf16().count() > TELEGRAM_MAX_UTF16_LEN
}

/// Split an oversized line into slices of at most `max_chars` characters on whitespace when possible.
fn split_long_line(line: &str, max_chars: usize) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut current_len = 0usize;

    for word in line.split_whitespace() {
        let wlen = word.chars().count();
        if current_len == 0 {
            if wlen <= max_chars {
                current.push_str(word);
                current_len = wlen;
            } else {
                // Hard-split single huge token.
                let mut chunk = String::new();
                let mut clen = 0usize;
                for ch in word.chars() {
                    if clen >= max_chars {
                        parts.push(std::mem::take(&mut chunk));
                        clen = 0;
                    }
                    chunk.push(ch);
                    clen += 1;
                }
                if !chunk.is_empty() {
                    current = chunk;
                    current_len = clen;
                }
            }
        } else if current_len + 1 + wlen <= max_chars {
            current.push(' ');
            current.push_str(word);
            current_len += 1 + wlen;
        } else {
            parts.push(std::mem::take(&mut current));
            current.push_str(word);
            current_len = wlen;
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

/// Group plain transcript text into Bot API 10.3 `InputRichBlock` pages, each under `RICH_MESSAGE_MAX_CHARS`.
pub fn build_rich_transcript_pages<F>(
    single_title: &str,
    part_title_fn: F,
    body: &str,
) -> Vec<Vec<serde_json::Value>>
where
    F: Fn(usize, usize) -> String,
{
    let mut paragraphs: Vec<String> = Vec::new();
    let mut current_para = String::new();
    let mut current_len = 0usize;

    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let segments = if line.chars().count() > RICH_PARAGRAPH_MAX_CHARS {
            split_long_line(line, RICH_PARAGRAPH_MAX_CHARS)
        } else {
            vec![line.to_string()]
        };

        for seg in segments {
            let slen = seg.chars().count();
            if current_len == 0 {
                current_para.push_str(&seg);
                current_len = slen;
            } else if current_len + 1 + slen <= RICH_PARAGRAPH_MAX_CHARS {
                current_para.push('\n');
                current_para.push_str(&seg);
                current_len += 1 + slen;
            } else {
                paragraphs.push(std::mem::take(&mut current_para));
                current_para.push_str(&seg);
                current_len = slen;
            }
        }
    }
    if !current_para.is_empty() {
        paragraphs.push(current_para);
    }
    if paragraphs.is_empty() {
        paragraphs.push(body.to_string());
    }

    // Reserve headroom for the heading text on each page.
    let heading_budget = single_title.chars().count().max(128) + 32;
    let body_budget = RICH_MESSAGE_MAX_CHARS.saturating_sub(heading_budget);

    let mut page_paras: Vec<Vec<String>> = Vec::new();
    let mut cur_page: Vec<String> = Vec::new();
    let mut cur_chars = 0usize;

    for para in paragraphs {
        let plen = para.chars().count();
        if !cur_page.is_empty() && cur_chars + plen + 2 > body_budget {
            page_paras.push(std::mem::take(&mut cur_page));
            cur_chars = 0;
        }
        cur_chars += plen + 2;
        cur_page.push(para);
    }
    if !cur_page.is_empty() {
        page_paras.push(cur_page);
    }

    let total = page_paras.len();
    page_paras
        .into_iter()
        .enumerate()
        .map(|(idx, paras)| {
            let heading = if total == 1 {
                single_title.to_string()
            } else {
                part_title_fn(idx + 1, total)
            };
            let mut blocks = Vec::with_capacity(paras.len() + 1);
            blocks.push(serde_json::json!({
                "type": "heading",
                "size": 2,
                "text": heading,
            }));
            for p in paras {
                blocks.push(serde_json::json!({
                    "type": "paragraph",
                    "text": p,
                }));
            }
            blocks
        })
        .collect()
}

/// Send a Telegram Bot API 10.3 `sendRichMessage` directly via the shared HTTP client.
async fn send_rich_message_dm(chat_id: i64, blocks: Vec<serde_json::Value>) -> anyhow::Result<()> {
    let token = config::bot_token()?;
    let base = config::bot_api_base_url().unwrap_or_else(|| "https://api.telegram.org".to_string());
    let url = format!("{}/bot{token}/sendRichMessage", base.trim_end_matches('/'));
    let payload = serde_json::json!({
        "chat_id": chat_id,
        "rich_message": {
            "blocks": blocks,
        }
    });

    let resp = crate::http::client()
        .post(&url)
        .json(&payload)
        .timeout(Duration::from_secs(30))
        .send()
        .await?;
    let status = resp.status();
    let body_text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!("sendRichMessage HTTP {status}: {body_text}");
    }
    let parsed: serde_json::Value = serde_json::from_str(&body_text).unwrap_or_default();
    if parsed.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        anyhow::bail!("sendRichMessage not ok: {body_text}");
    }
    Ok(())
}

/// Send the full transcript to the owner's DM with the bot via `sendRichMessage`,
/// falling back to chunked standard MarkdownV2 messages if `sendRichMessage` fails.
async fn send_full_transcript_to_owner_dm(
    api: &Bot,
    owner_chat_id: i64,
    dur_display: &str,
    elapsed_secs: &str,
    body: &str,
    trace_id: u64,
) -> bool {
    let single_title = tf(
        "business_asr.rich_title",
        &[("duration", dur_display), ("elapsed", elapsed_secs)],
    );
    let pages = build_rich_transcript_pages(
        &single_title,
        |part, total| {
            tf(
                "business_asr.rich_part_title",
                &[
                    ("part", &part.to_string()),
                    ("total", &total.to_string()),
                    ("duration", dur_display),
                    ("elapsed", elapsed_secs),
                ],
            )
        },
        body,
    );

    log_ev!(
        "business_asr",
        trace_id,
        "rich_dm_start",
        "pages" => pages.len(),
        "chars" => body.chars().count()
    );

    let mut all_ok = true;
    for (idx, blocks) in pages.into_iter().enumerate() {
        if let Err(e) = send_rich_message_dm(owner_chat_id, blocks).await {
            log_ev!(
                "business_asr",
                trace_id,
                "rich_dm_fail",
                "page" => idx + 1,
                "err" => e.to_string()
            );
            all_ok = false;
            break;
        }
    }

    if all_ok {
        log_ev!("business_asr", trace_id, "rich_dm_done", "=>" => "ok");
        return true;
    }

    // Fallback: send chunked standard MarkdownV2 messages so the full text is never lost.
    log_ev!("business_asr", trace_id, "rich_dm_fallback_enter", "=>" => "start");
    let mut chunk = String::new();
    let mut chunk_utf16 = 0usize;
    let mut sent_any = false;
    let mut fallback_ok = true;

    for raw_line in body.lines() {
        let sub_lines = if raw_line.chars().count() > 1800 {
            split_long_line(raw_line, 1800)
        } else {
            vec![raw_line.to_string()]
        };
        for line in sub_lines {
            let escaped = md_escape(&line);
            let add_units = escaped.encode_utf16().count() + 1;
            if chunk_utf16 > 0 && chunk_utf16 + add_units > TELEGRAM_MAX_UTF16_LEN {
                let rendered = apply_premium_to_md(&chunk);
                let params = SendMessageParams::builder()
                    .chat_id(owner_chat_id)
                    .text(rendered)
                    .parse_mode(ParseMode::MarkdownV2)
                    .build();
                if api.send_message(&params).await.is_err() {
                    fallback_ok = false;
                    break;
                }
                sent_any = true;
                chunk.clear();
                chunk_utf16 = 0;
            }
            if !chunk.is_empty() {
                chunk.push('\n');
                chunk_utf16 += 1;
            }
            chunk.push_str(&escaped);
            chunk_utf16 += escaped.encode_utf16().count();
        }
        if !fallback_ok {
            break;
        }
    }
    if fallback_ok && !chunk.is_empty() {
        let rendered = apply_premium_to_md(&chunk);
        let params = SendMessageParams::builder()
            .chat_id(owner_chat_id)
            .text(rendered)
            .parse_mode(ParseMode::MarkdownV2)
            .build();
        if api.send_message(&params).await.is_ok() {
            sent_any = true;
        } else {
            fallback_ok = false;
        }
    }
    log_ev!(
        "business_asr",
        trace_id,
        "rich_dm_fallback_done",
        "ok" => (fallback_ok && sent_any)
    );
    fallback_ok && sent_any
}

#[allow(clippy::too_many_arguments)]
async fn run_business_asr_pipeline(
    api: Bot,
    conn_id: Option<String>,
    chat_id: i64,
    owner_chat_id: i64,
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
            edit_business_md(
                &api,
                &conn_id,
                chat_id,
                status_msg_id,
                &t("guest_asr.failed"),
            )
            .await;
            return;
        }
    };
    let input_path = dir_guard.path().join(format!("input.{}", media.file_ext));
    let Some(input_str) = input_path.to_str() else {
        edit_business_md(
            &api,
            &conn_id,
            chat_id,
            status_msg_id,
            &t("guest_asr.failed"),
        )
        .await;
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
    if duration_secs > MAX_BUSINESS_VOICE_DURATION_SECS as i64 {
        log_ev!(
            "business_asr",
            trace_id,
            "probed_duration_limit_exceeded",
            "secs" => duration_secs,
            "max" => MAX_BUSINESS_VOICE_DURATION_SECS,
            "=>" => "blocked"
        );
        edit_business_md(
            &api,
            &conn_id,
            chat_id,
            status_msg_id,
            &t("business_asr.voice_too_long"),
        )
        .await;
        return;
    }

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
                edit_business_md(
                    &api,
                    &conn_id,
                    chat_id,
                    status_msg_id,
                    &t("guest_asr.failed"),
                )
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
                edit_business_md(
                    &api,
                    &conn_id,
                    chat_id,
                    status_msg_id,
                    &t("guest_asr.failed"),
                )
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
    let ticker_lang = LANG
        .try_with(|l| l.clone())
        .unwrap_or_else(|_| "fa".to_string());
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
        edit_business_md(
            &api,
            &conn_id,
            chat_id,
            status_msg_id,
            &t("guest_asr.cancelled"),
        )
        .await;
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
            edit_business_md(
                &api,
                &conn_id,
                chat_id,
                status_msg_id,
                &t("guest_asr.failed"),
            )
            .await;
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
    let truncated = is_transcript_truncated(&header, &body);
    let dm_sent = if truncated {
        send_full_transcript_to_owner_dm(
            &api,
            owner_chat_id,
            &dur_display,
            &elapsed_secs,
            &body,
            trace_id,
        )
        .await
    } else {
        false
    };

    let notice_key = if dm_sent {
        "business_asr.sent_full_to_dm"
    } else {
        "guest_asr.truncated_notice"
    };
    let final_md = truncate_for_telegram_md(&header, &body, &t(notice_key));

    let edited = edit_business_md(&api, &conn_id, chat_id, status_msg_id, &final_md).await;
    log_ev!(
        "business_asr",
        trace_id,
        "transcribe_done",
        "edited" => edited,
        "truncated" => truncated,
        "dm_sent" => dm_sent,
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
    fn test_voice_only_and_10min_limit() {
        use frankenstein::types::{Audio, Chat, ChatType, Document, VideoNote, Voice};

        let chat = Chat::builder()
            .id(1i64)
            .type_field(ChatType::Private)
            .build();

        // Voice (audio/ogg) accepted with `.oga` extension.
        let voice_ok = Message::builder()
            .message_id(1)
            .date(0)
            .chat(chat.clone())
            .voice(
                Voice::builder()
                    .file_id("v1")
                    .file_unique_id("vu1")
                    .duration(120u32)
                    .mime_type("audio/ogg".to_string())
                    .build(),
            )
            .build();
        let extracted = extract_message_audio(&voice_ok).expect("voice should be accepted");
        assert_eq!(extracted.file_ext, "oga");
        assert_eq!(extracted.duration_secs, Some(120));

        // Non-ogg mime on voice rejected.
        let voice_bad_mime = Message::builder()
            .message_id(2)
            .date(0)
            .chat(chat.clone())
            .voice(
                Voice::builder()
                    .file_id("v2")
                    .file_unique_id("vu2")
                    .duration(30u32)
                    .mime_type("audio/mpeg".to_string())
                    .build(),
            )
            .build();
        assert!(extract_message_audio(&voice_bad_mime).is_none());

        // Audio (mp3/m4a), VideoNote, and Document rejected.
        let audio_msg = Message::builder()
            .message_id(3)
            .date(0)
            .chat(chat.clone())
            .audio(
                Audio::builder()
                    .file_id("a1")
                    .file_unique_id("au1")
                    .duration(60u32)
                    .build(),
            )
            .build();
        assert!(extract_message_audio(&audio_msg).is_none());

        let vn_msg = Message::builder()
            .message_id(4)
            .date(0)
            .chat(chat.clone())
            .video_note(
                VideoNote::builder()
                    .file_id("vn1")
                    .file_unique_id("vnu1")
                    .length(240u32)
                    .duration(15u32)
                    .build(),
            )
            .build();
        let vn_extracted = extract_message_audio(&vn_msg).expect("video_note should be accepted");
        assert_eq!(vn_extracted.file_id, "vn1");
        assert_eq!(vn_extracted.file_ext, "mp4");
        assert_eq!(vn_extracted.duration_secs, Some(15));

        let doc_msg = Message::builder()
            .message_id(5)
            .date(0)
            .chat(chat)
            .document(
                Document::builder()
                    .file_id("d1")
                    .file_unique_id("du1")
                    .mime_type("audio/ogg".to_string())
                    .build(),
            )
            .build();
        assert!(extract_message_audio(&doc_msg).is_none());

        // 10-minute (600s) limit boundary checks.
        assert!(is_voice_within_duration_limit(0));
        assert!(is_voice_within_duration_limit(599));
        assert!(is_voice_within_duration_limit(600));
        assert!(!is_voice_within_duration_limit(601));
        assert!(!is_voice_within_duration_limit(1602));
    }

    #[test]
    fn test_is_business_reply_trigger() {
        assert!(is_business_reply_trigger(Some("."), "Rostam_robot"));
        assert!(is_business_reply_trigger(Some(" /asr "), "Rostam_robot"));
        assert!(is_business_reply_trigger(Some("متن"), "Rostam_robot"));
        assert!(is_business_reply_trigger(
            Some("@rostam_robot"),
            "Rostam_robot"
        ));
        assert!(!is_business_reply_trigger(
            Some("سلام چطوری"),
            "Rostam_robot"
        ));
        assert!(!is_business_reply_trigger(None, "Rostam_robot"));
    }

    #[test]
    fn test_is_transcript_truncated() {
        let header = "🎙 *متن صوتی* \\(`01:00` \\| `1\\.0s`\\)\n\n";
        assert!(!is_transcript_truncated(header, "سلام دنیا"));
        let long = "[00:00] ".to_string() + &"کلمه ".repeat(1500);
        assert!(is_transcript_truncated(header, &long));
    }

    #[test]
    fn test_build_rich_transcript_pages_single_and_multi() {
        // ~26,743 chars (26:42 audio) should fit in a single Bot API 10.3 Rich Message (< 30,000 chars).
        let line = "[00:00 - 00:15] این یک متن نمونه برای تست پیام طولانی تلگرام است.\n";
        let body_26k = line.repeat(400);
        assert!(body_26k.chars().count() > 24_000 && body_26k.chars().count() < 28_000);
        let pages = build_rich_transcript_pages(
            "🎙 متن کامل صوت (26:42 | 211.2s)",
            |p, t| format!("بخش {p}/{t}"),
            &body_26k,
        );
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0][0]["type"], "heading");
        assert_eq!(pages[0][0]["size"], 2);
        assert_eq!(pages[0][1]["type"], "paragraph");
        let total_chars: usize = pages[0]
            .iter()
            .filter_map(|b| b["text"].as_str())
            .map(|s| s.chars().count())
            .sum();
        assert!(total_chars <= RICH_MESSAGE_MAX_CHARS);

        // ~65,000 chars should split cleanly across multiple Rich Messages, each <= 30,000 chars.
        let body_65k = line.repeat(1000);
        let multi =
            build_rich_transcript_pages("🎙 متن کامل صوت", |p, t| format!("بخش {p}/{t}"), &body_65k);
        assert!(multi.len() >= 3);
        for (i, page) in multi.iter().enumerate() {
            assert_eq!(page[0]["type"], "heading");
            assert_eq!(page[0]["size"], 2);
            assert!(page[0]["text"].as_str().unwrap().contains(&format!(
                "بخش {}/{}",
                i + 1,
                multi.len()
            )));
            let chars: usize = page
                .iter()
                .filter_map(|b| b["text"].as_str())
                .map(|s| s.chars().count())
                .sum();
            assert!(chars <= RICH_MESSAGE_MAX_CHARS);
        }
    }
}
