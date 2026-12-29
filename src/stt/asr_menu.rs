//! `/asr` settings menu allowing each user to pick a Pardis Studio denoise model.

use std::sync::LazyLock;

use dashmap::DashMap;
use frankenstein::{
    AsyncTelegramApi, ParseMode,
    client_reqwest::Bot,
    methods::{AnswerCallbackQueryParams, EditMessageTextParams, SendMessageParams},
    types::{CallbackQuery, InlineKeyboardMarkup, MaybeInaccessibleMessage, ReplyMarkup},
};

use crate::bot::edit_to_start_menu;
use crate::emoji::panel::{btn_icon, btn_icon_danger, btn_icon_success};
use crate::i18n::{apply_premium_to_md, md_escape, t, tf};
use crate::log::next_trace_id;

pub const CB_ASR_DN_PREFIX: &str = "asr:dn:";
pub const CB_ASR_MAIN_MENU: &str = "asr:main_menu";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DenoiseChoice {
    #[default]
    None,
    Dfn3,
    Dfn3Ll,
    Dpdfnet4,
    Dpdfnet2Hr,
    InworldRealtime,
    InworldOffline,
}

impl DenoiseChoice {
    pub fn as_key(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Dfn3 => "dfn3",
            Self::Dfn3Ll => "dfn3-ll",
            Self::Dpdfnet4 => "dpdfnet4",
            Self::Dpdfnet2Hr => "dpdfnet2-48khz-hr",
            Self::InworldRealtime => "inworld-realtime",
            Self::InworldOffline => "inworld-offline",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "none" => Some(Self::None),
            "dfn3" => Some(Self::Dfn3),
            "dfn3-ll" => Some(Self::Dfn3Ll),
            "dpdfnet4" => Some(Self::Dpdfnet4),
            "dpdfnet2-48khz-hr" => Some(Self::Dpdfnet2Hr),
            "inworld-realtime" => Some(Self::InworldRealtime),
            "inworld-offline" => Some(Self::InworldOffline),
            _ => None,
        }
    }

    /// Model ID to pass to Pardis Studio (`denoise_model`), or `None` when disabled.
    pub fn model_id(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            other => Some(other.as_key()),
        }
    }

    pub fn label(self) -> String {
        match self {
            Self::None => t("asr_menu.model_none"),
            Self::Dfn3 => t("asr_menu.model_dfn3"),
            Self::Dfn3Ll => t("asr_menu.model_dfn3_ll"),
            Self::Dpdfnet4 => t("asr_menu.model_dpdfnet4"),
            Self::Dpdfnet2Hr => t("asr_menu.model_dpdfnet2_hr"),
            Self::InworldRealtime => t("asr_menu.model_inworld_rt"),
            Self::InworldOffline => t("asr_menu.model_inworld_off"),
        }
    }
}

static USER_DENOISE_PREFS: LazyLock<DashMap<i64, DenoiseChoice>> = LazyLock::new(DashMap::new);

pub fn get_user_denoise_choice(user_id: i64) -> DenoiseChoice {
    USER_DENOISE_PREFS
        .get(&user_id)
        .map(|v| *v)
        .unwrap_or_default()
}

pub fn set_user_denoise_choice(user_id: i64, choice: DenoiseChoice) {
    USER_DENOISE_PREFS.insert(user_id, choice);
}

fn toggle_btn(
    choice: DenoiseChoice,
    selected: DenoiseChoice,
) -> frankenstein::types::InlineKeyboardButton {
    let label = choice.label();
    let cb = format!("{CB_ASR_DN_PREFIX}{}", choice.as_key());
    if choice == selected {
        btn_icon_success(&label, &cb, "check")
    } else {
        btn_icon_danger(&label, &cb, "cancel")
    }
}

/// Build the `/asr` denoise model picker keyboard (selected = green, others = red).
pub fn asr_settings_keyboard(selected: DenoiseChoice) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::builder()
        .inline_keyboard(vec![
            vec![toggle_btn(DenoiseChoice::None, selected)],
            vec![
                toggle_btn(DenoiseChoice::Dfn3, selected),
                toggle_btn(DenoiseChoice::Dfn3Ll, selected),
            ],
            vec![
                toggle_btn(DenoiseChoice::Dpdfnet4, selected),
                toggle_btn(DenoiseChoice::Dpdfnet2Hr, selected),
            ],
            vec![
                toggle_btn(DenoiseChoice::InworldRealtime, selected),
                toggle_btn(DenoiseChoice::InworldOffline, selected),
            ],
            vec![btn_icon(&t("start.main_menu"), CB_ASR_MAIN_MENU, "panel")],
        ])
        .build()
}

pub fn render_asr_menu_text(selected: DenoiseChoice) -> String {
    let current = md_escape(&selected.label());
    apply_premium_to_md(&tf("asr_menu.title", &[("current", &current)]))
}

/// Send the `/asr` settings menu to the user.
pub async fn send_asr_menu(api: &Bot, chat_id: i64, user_id: i64) {
    let trace_id = next_trace_id();
    log_actor_id!("asr_menu", trace_id, user_id, "clicked" => "/asr");

    let selected = get_user_denoise_choice(user_id);
    let text = render_asr_menu_text(selected);
    let params = SendMessageParams::builder()
        .chat_id(chat_id)
        .text(text)
        .parse_mode(ParseMode::MarkdownV2)
        .reply_markup(ReplyMarkup::InlineKeyboardMarkup(asr_settings_keyboard(
            selected,
        )))
        .build();
    let ok = api.send_message(&params).await.is_ok();
    log_ev!("asr_menu", trace_id, "menu_sent", "selected" => selected.as_key(), "ok" => ok);
}

/// Handle `asr:*` callbacks from the `/asr` settings menu.
pub async fn handle_asr_callback(api: &Bot, cq: &CallbackQuery) {
    let trace_id = next_trace_id();
    let user_id = cq.from.id as i64;
    let data = cq.data.as_deref().unwrap_or("");
    log_actor!("asr_menu", trace_id, &cq.from, "clicked" => data);

    let msg_ref = match cq.message.as_ref() {
        Some(MaybeInaccessibleMessage::Message(m)) => Some((m.chat.id, m.message_id)),
        _ => None,
    };

    if data == CB_ASR_MAIN_MENU {
        let _ = api
            .answer_callback_query(
                &AnswerCallbackQueryParams::builder()
                    .callback_query_id(cq.id.clone())
                    .build(),
            )
            .await;
        if let Some((chat_id, msg_id)) = msg_ref {
            let _ = edit_to_start_menu(api, chat_id, msg_id).await;
        }
        return;
    }

    if let Some(key) = data.strip_prefix(CB_ASR_DN_PREFIX) {
        let Some(choice) = DenoiseChoice::from_key(key) else {
            let _ = api
                .answer_callback_query(
                    &AnswerCallbackQueryParams::builder()
                        .callback_query_id(cq.id.clone())
                        .build(),
                )
                .await;
            return;
        };

        let prev = get_user_denoise_choice(user_id);
        set_user_denoise_choice(user_id, choice);
        log_ev!(
            "asr_menu",
            trace_id,
            "denoise_selected",
            "prev" => prev.as_key(),
            "new" => choice.as_key()
        );
        crate::stats::record_event_user(user_id, "asr_menu", choice.as_key(), "ok", 0).await;

        let _ = api
            .answer_callback_query(
                &AnswerCallbackQueryParams::builder()
                    .callback_query_id(cq.id.clone())
                    .text(choice.label())
                    .build(),
            )
            .await;

        if prev != choice {
            if let Some((chat_id, msg_id)) = msg_ref {
                let text = render_asr_menu_text(choice);
                let params = EditMessageTextParams::builder()
                    .chat_id(chat_id)
                    .message_id(msg_id)
                    .text(text)
                    .parse_mode(ParseMode::MarkdownV2)
                    .reply_markup(asr_settings_keyboard(choice))
                    .build();
                let _ = api.edit_message_text(&params).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_denoise_choice_roundtrip() {
        for choice in [
            DenoiseChoice::None,
            DenoiseChoice::Dfn3,
            DenoiseChoice::Dfn3Ll,
            DenoiseChoice::Dpdfnet4,
            DenoiseChoice::Dpdfnet2Hr,
            DenoiseChoice::InworldRealtime,
            DenoiseChoice::InworldOffline,
        ] {
            assert_eq!(DenoiseChoice::from_key(choice.as_key()), Some(choice));
        }
        assert_eq!(DenoiseChoice::None.model_id(), None);
        assert_eq!(DenoiseChoice::Dfn3.model_id(), Some("dfn3"));
        assert_eq!(DenoiseChoice::Dfn3Ll.model_id(), Some("dfn3-ll"));
        assert_eq!(DenoiseChoice::Dpdfnet4.model_id(), Some("dpdfnet4"));
    }

    #[test]
    fn test_user_denoise_pref_store() {
        let uid = 999_888_123;
        assert_eq!(get_user_denoise_choice(uid), DenoiseChoice::None);
        set_user_denoise_choice(uid, DenoiseChoice::Dpdfnet4);
        assert_eq!(get_user_denoise_choice(uid), DenoiseChoice::Dpdfnet4);
        set_user_denoise_choice(uid, DenoiseChoice::None);
        assert_eq!(get_user_denoise_choice(uid), DenoiseChoice::None);
    }
}
