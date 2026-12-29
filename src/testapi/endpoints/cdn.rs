use axum::Json;
use axum::response::IntoResponse;
use frankenstein::{
    client_reqwest::Bot,
    types::{Chat, ChatType, Document, Message, User},
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

use crate::bot::messaging::CAPTURED_EMOJIS;
use crate::cdn::{
    CdnEligibility, build_cdn_done_keyboard, build_cdn_url, check_cdn_eligibility, enter_cdn,
    handle_cdn_file, render_cdn_done_message, sanitize_cdn_filename, store,
};
use crate::emoji::{FlowManager, FlowState};
use crate::i18n::{RESOLVED_I18N_KEYS, apply_premium_to_md, t};
use crate::log::CAPTURED_TRACES;
use crate::rank::types::Rank;
use crate::stats::CAPTURED_STATS;
use crate::testapi::state::{clear_payloads, db};

async fn cleanup_test_user(client: &tokio_postgres::Client, user_id: i64) {
    let _ = client
        .execute("DELETE FROM user_ranks WHERE user_id = $1", &[&user_id])
        .await;
    let _ = client
        .execute("DELETE FROM user_quotas WHERE user_id = $1", &[&user_id])
        .await;
    let _ = client
        .execute("DELETE FROM cdn_links WHERE user_id = $1", &[&user_id])
        .await;
    let _ = client
        .execute("DELETE FROM stats_users WHERE user_id = $1", &[&user_id])
        .await;
}

fn mock_message(user_id: i64, with_doc: Option<(&str, i64)>) -> Message {
    let user = User::builder()
        .id(user_id as u64)
        .is_bot(false)
        .first_name("Test".to_string())
        .username("testcdn".to_string())
        .build();
    let chat = Chat::builder()
        .id(user_id)
        .type_field(ChatType::Private)
        .build();

    if let Some((filename, size)) = with_doc {
        let doc = Document::builder()
            .file_id("test_cdn_file_id_123".to_string())
            .file_unique_id("test_cdn_uniq_123".to_string())
            .file_name(filename.to_string())
            .file_size(size as u64)
            .build();
        Message::builder()
            .message_id(501)
            .date(1700000000)
            .chat(chat)
            .from(user)
            .document(doc)
            .build()
    } else {
        Message::builder()
            .message_id(501)
            .date(1700000000)
            .chat(chat)
            .from(user)
            .text("hello plain text".to_string())
            .build()
    }
}

pub async fn test_cdn_check(Json(payload): Json<Value>) -> axum::response::Response {
    clear_payloads();

    let scenario = payload
        .get("scenario")
        .and_then(Value::as_str)
        .unwrap_or("enter");
    let rank_str = payload
        .get("rank")
        .and_then(Value::as_str)
        .unwrap_or("dalavar");
    let rank = Rank::from_str(rank_str).unwrap_or(Rank::Dalavar);
    let filename = payload
        .get("filename")
        .and_then(Value::as_str)
        .unwrap_or("sample video (2026).mp4");
    let size_bytes = payload
        .get("size_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(10 * 1024 * 1024);

    let port = std::env::var("TESTAPI_PORT")
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(14379);
    let api = Bot::new_url(format!("http://127.0.0.1:{port}/bot"));
    let traces = Arc::new(Mutex::new(Vec::new()));
    let stats = Arc::new(Mutex::new(Vec::new()));
    let i18n_keys = Arc::new(Mutex::new(Vec::new()));
    let emojis = Arc::new(Mutex::new(Vec::new()));

    let extra;

    match scenario {
        "menu" => {
            let kb = crate::bot::tools_keyboard();
            let title = CAPTURED_TRACES
                .scope(
                    traces.clone(),
                    RESOLVED_I18N_KEYS.scope(
                        i18n_keys.clone(),
                        CAPTURED_EMOJIS.scope(emojis.clone(), async {
                            apply_premium_to_md(&t("start.tools_title"))
                        }),
                    ),
                )
                .await;
            let has_cdn_btn = kb
                .inline_keyboard
                .iter()
                .flatten()
                .any(|b| b.callback_data.as_deref() == Some(crate::bot::CB_TOOLS_CDN));
            return Json(json!({
                "ok": has_cdn_btn,
                "scenario": scenario,
                "has_cdn_button": has_cdn_btn,
                "message": {
                    "parse_mode": "MarkdownV2",
                    "rendered_text": title,
                    "resolved_i18n_keys": i18n_keys.lock().unwrap().clone(),
                    "custom_emoji_spans": emojis.lock().unwrap().clone(),
                },
                "inline_keyboard": serde_json::to_value(&kb.inline_keyboard).unwrap_or(json!([])),
                "trace": traces.lock().unwrap().clone(),
                "stats_events": stats.lock().unwrap().clone(),
            }))
            .into_response();
        }
        "enter" => {
            let fm = FlowManager::new();
            let user_id = -999_400i64;
            CAPTURED_TRACES
                .scope(
                    traces.clone(),
                    CAPTURED_STATS.scope(
                        stats.clone(),
                        RESOLVED_I18N_KEYS.scope(
                            i18n_keys.clone(),
                            CAPTURED_EMOJIS.scope(emojis.clone(), async {
                                enter_cdn(&api, user_id, 100, user_id, &fm).await;
                            }),
                        ),
                    ),
                )
                .await;
            extra = json!({
                "awaiting_cdn_file": matches!(fm.get(user_id), FlowState::AwaitingCdnFile),
            });
        }
        "non_media" => {
            let fm = FlowManager::new();
            let user_id = -999_401i64;
            fm.set(user_id, FlowState::AwaitingCdnFile);
            let msg = mock_message(user_id, None);
            let db_opt = db().await;
            CAPTURED_TRACES
                .scope(
                    traces.clone(),
                    CAPTURED_STATS.scope(
                        stats.clone(),
                        RESOLVED_I18N_KEYS.scope(
                            i18n_keys.clone(),
                            CAPTURED_EMOJIS.scope(emojis.clone(), async {
                                handle_cdn_file(&api, &msg, user_id, &fm, db_opt).await;
                            }),
                        ),
                    ),
                )
                .await;
            extra = json!({
                "still_awaiting_file": matches!(fm.get(user_id), FlowState::AwaitingCdnFile),
            });
        }
        "paywall" => {
            let user_id = match rank {
                Rank::Dalavar => -999_402,
                Rank::Sepahbod => -999_403,
                Rank::Sohrab => -999_404,
                _ => -999_405,
            };
            let db_opt = db().await;
            let Some(database) = db_opt.as_ref() else {
                return (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    "db unavailable",
                )
                    .into_response();
            };
            let Ok(client) = database.get().await else {
                return (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    "db checkout failed",
                )
                    .into_response();
            };
            cleanup_test_user(&client, user_id).await;
            if rank != Rank::Dalavar {
                let _ = crate::rank::store::set_user_rank(&**client, user_id, rank, None).await;
            }
            drop(client);

            let fm = FlowManager::new();
            fm.set(user_id, FlowState::AwaitingCdnFile);
            let msg = mock_message(user_id, Some((filename, size_bytes as i64)));
            CAPTURED_TRACES
                .scope(
                    traces.clone(),
                    CAPTURED_STATS.scope(
                        stats.clone(),
                        RESOLVED_I18N_KEYS.scope(
                            i18n_keys.clone(),
                            CAPTURED_EMOJIS.scope(emojis.clone(), async {
                                handle_cdn_file(&api, &msg, user_id, &fm, db_opt).await;
                            }),
                        ),
                    ),
                )
                .await;

            if let Ok(client) = database.get().await {
                cleanup_test_user(&client, user_id).await;
            }
            extra = json!({
                "rank": rank.as_str(),
                "flow_cleared": matches!(fm.get(user_id), FlowState::Idle),
            });
        }
        "quota_exhausted" => {
            let user_id = -999_406i64;
            let db_opt = db().await;
            let Some(database) = db_opt.as_ref() else {
                return (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    "db unavailable",
                )
                    .into_response();
            };
            let Ok(client) = database.get().await else {
                return (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    "db checkout failed",
                )
                    .into_response();
            };
            cleanup_test_user(&client, user_id).await;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let _ = client
                .execute(
                    "INSERT INTO stats_users (user_id, first_upload_at) VALUES ($1, $2)",
                    &[&user_id, &now],
                )
                .await;
            let _ = crate::rank::store::set_user_rank(&**client, user_id, rank, None).await;
            let daily_limit = rank.daily_traffic_bytes() as i64;
            let _ = crate::rank::quota::add_traffic(&client, user_id, daily_limit, now).await;
            drop(client);

            let fm = FlowManager::new();
            fm.set(user_id, FlowState::AwaitingCdnFile);
            let msg = mock_message(user_id, Some((filename, size_bytes as i64)));
            CAPTURED_TRACES
                .scope(
                    traces.clone(),
                    CAPTURED_STATS.scope(
                        stats.clone(),
                        RESOLVED_I18N_KEYS.scope(
                            i18n_keys.clone(),
                            CAPTURED_EMOJIS.scope(emojis.clone(), async {
                                handle_cdn_file(&api, &msg, user_id, &fm, db_opt).await;
                            }),
                        ),
                    ),
                )
                .await;

            if let Ok(client) = database.get().await {
                cleanup_test_user(&client, user_id).await;
            }
            extra = json!({
                "rank": rank.as_str(),
                "flow_cleared": matches!(fm.get(user_id), FlowState::Idle),
            });
        }
        "success" => {
            let user_id = -999_407i64;
            let db_opt = db().await;
            let Some(database) = db_opt.as_ref() else {
                return (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    "db unavailable",
                )
                    .into_response();
            };
            let Ok(client) = database.get().await else {
                return (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    "db checkout failed",
                )
                    .into_response();
            };
            cleanup_test_user(&client, user_id).await;
            let _ = crate::rank::store::set_user_rank(&**client, user_id, rank, None).await;

            let eligibility = check_cdn_eligibility(&client, user_id, size_bytes).await;
            let (allowed, ttl_secs) = match eligibility {
                CdnEligibility::Allowed { ttl_secs, .. } => (true, ttl_secs),
                _ => (false, 0),
            };

            let safe_name = sanitize_cdn_filename(filename);
            let token = "0123456789abcdef0123456789abcdef";
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let expires_at = now + ttl_secs as i64;
            let url = build_cdn_url(&crate::config::cdn_base_url(), token, &safe_name);

            let (rendered_md, kb) = RESOLVED_I18N_KEYS
                .scope(
                    i18n_keys.clone(),
                    CAPTURED_EMOJIS.scope(emojis.clone(), async {
                        let raw = render_cdn_done_message(
                            &safe_name, size_bytes, ttl_secs, expires_at, &url,
                        );
                        let md = apply_premium_to_md(&raw);
                        let kb = build_cdn_done_keyboard(&url);
                        (md, kb)
                    }),
                )
                .await;

            // Test DB insert + sweep round-trip cleanly.
            let fake_path = format!("/tmp/cdn_test_{token}/{safe_name}");
            let insert_ok = store::insert_link(
                &client,
                token,
                user_id,
                &safe_name,
                &fake_path,
                size_bytes as i64,
                now - 10,
                now - 1,
            )
            .await
            .is_ok();
            let swept = store::sweep_expired_rows(&client, now)
                .await
                .map(|r| r.len())
                .unwrap_or(0);
            cleanup_test_user(&client, user_id).await;

            return Json(json!({
                "ok": allowed && insert_ok && swept >= 1,
                "scenario": scenario,
                "rank": rank.as_str(),
                "allowed": allowed,
                "ttl_secs": ttl_secs,
                "cdn_url": url,
                "sanitized_filename": safe_name,
                "db_insert_ok": insert_ok,
                "swept_count": swept,
                "message": {
                    "parse_mode": "MarkdownV2",
                    "rendered_text": rendered_md,
                    "resolved_i18n_keys": i18n_keys.lock().unwrap().clone(),
                    "custom_emoji_spans": emojis.lock().unwrap().clone(),
                },
                "inline_keyboard": serde_json::to_value(&kb.inline_keyboard).unwrap_or(json!([])),
                "trace": traces.lock().unwrap().clone(),
                "stats_events": stats.lock().unwrap().clone(),
            }))
            .into_response();
        }
        other => {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                format!("unknown scenario: {other}"),
            )
                .into_response();
        }
    }

    let payloads = crate::testapi::state::CAPTURED_PAYLOADS
        .lock()
        .unwrap()
        .clone();
    let first_msg = payloads.iter().find(|p| {
        matches!(
            p.get("_method").and_then(Value::as_str),
            Some("sendMessage" | "editMessageText")
        )
    });
    let last_msg = payloads.iter().rev().find(|p| {
        matches!(
            p.get("_method").and_then(Value::as_str),
            Some("sendMessage" | "editMessageText")
        )
    });

    let message_payload = last_msg.map_or_else(
        || json!({}),
        |p| {
            json!({
                "parse_mode": p.get("parse_mode").unwrap_or(&Value::Null),
                "rendered_text": p.get("text").unwrap_or(&Value::Null),
                "resolved_i18n_keys": i18n_keys.lock().unwrap().clone(),
                "custom_emoji_spans": emojis.lock().unwrap().clone(),
            })
        },
    );
    let warning_payload = first_msg.map_or_else(
        || json!({}),
        |p| {
            json!({
                "parse_mode": p.get("parse_mode").unwrap_or(&Value::Null),
                "rendered_text": p.get("text").unwrap_or(&Value::Null),
            })
        },
    );
    let inline_keyboard = last_msg
        .and_then(|p| p.get("reply_markup"))
        .and_then(|m| m.get("inline_keyboard"))
        .cloned()
        .unwrap_or_else(|| json!([]));

    Json(json!({
        "ok": true,
        "scenario": scenario,
        "extra": extra,
        "warning_message": warning_payload,
        "message": message_payload,
        "inline_keyboard": inline_keyboard,
        "payloads": payloads,
        "trace": traces.lock().unwrap().clone(),
        "stats_events": stats.lock().unwrap().clone(),
    }))
    .into_response()
}
