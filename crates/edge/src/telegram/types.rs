//! Telegram Bot API wire types and reply targets.

use rb_core::json_struct;
use serde::{Deserialize, Serialize};

/// Target chat / thread / message coordinates for replies and edits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReplyTarget {
    pub chat_id: i64,
    pub thread_id: i64,
    pub message_id: i64,
    pub is_private: bool,
}

impl ReplyTarget {
    /// Returns a chat-only target without replying to a specific message.
    pub const fn without_reply(self) -> Self {
        Self {
            chat_id: self.chat_id,
            thread_id: self.thread_id,
            message_id: 0,
            is_private: self.is_private,
        }
    }
}

fn deserialize_lenient_i64<'de, D>(deserializer: D) -> std::result::Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct LenientI64;

    impl serde::de::Visitor<'_> for LenientI64 {
        type Value = i64;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an integer or numeric string")
        }

        fn visit_i64<E>(self, v: i64) -> std::result::Result<i64, E> {
            Ok(v)
        }

        fn visit_u64<E>(self, v: u64) -> std::result::Result<i64, E>
        where
            E: serde::de::Error,
        {
            i64::try_from(v).map_err(|_| E::custom("draft_id overflows i64"))
        }

        fn visit_str<E>(self, v: &str) -> std::result::Result<i64, E>
        where
            E: serde::de::Error,
        {
            let trimmed = v.trim();
            if trimmed.is_empty() {
                return Ok(0);
            }
            trimmed
                .parse::<i64>()
                .map_err(|_| E::custom("invalid numeric draft_id string"))
        }

        fn visit_none<E>(self) -> std::result::Result<i64, E> {
            Ok(0)
        }

        fn visit_unit<E>(self) -> std::result::Result<i64, E> {
            Ok(0)
        }
    }

    deserializer.deserialize_any(LenientI64)
}

/// Telegram `stopped_message_generation` service payload (handles integer or string `draft_id`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct MessageGenerationStopped {
    pub chat: Option<TgChat>,
    #[serde(deserialize_with = "deserialize_lenient_i64")]
    pub draft_id: i64,
}

json_struct! {
    #[allow(
        clippy::struct_field_names,
        reason = "mirrors Telegram Bot API Update.update_id field name"
    )]
    #[derive(Debug, Clone)]
    pub struct Update {
        pub update_id: i64,
        pub message: Option<TgMessage>,
        pub callback_query: Option<CallbackQuery>,
        pub stopped_message_generation: Option<MessageGenerationStopped>,
    }
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct TgMessage {
        pub message_id: i64,
        pub message_thread_id: i64,
        pub is_topic_message: bool,
        pub from: Option<TgUser>,
        pub chat: TgChat,
        pub text: String,
        pub caption: String,
        pub reply_to_message: Option<Box<TgMessage>>,
        pub photo: Vec<PhotoSize>,
        pub document: Option<Document>,
        pub sticker: Option<Sticker>,
    }
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct TgChat {
        pub id: i64,
        #[serde(rename = "type")]
        pub kind: String,
        pub title: String,
        pub username: String,
    }
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct TgUser {
        pub id: i64,
        pub is_bot: bool,
        pub first_name: String,
        pub last_name: String,
        pub username: String,
    }
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct PhotoSize {
        pub file_id: String,
        pub width: i32,
        pub height: i32,
        pub file_size: i64,
    }
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct Document {
        pub file_id: String,
        pub file_name: String,
        pub mime_type: String,
        pub file_size: i64,
    }
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct Sticker {
        pub is_animated: bool,
        pub is_video: bool,
        pub thumbnail: Option<PhotoSize>,
    }
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct CallbackQuery {
        pub id: String,
        pub from: Option<TgUser>,
        pub message: Option<TgMessage>,
        pub data: String,
    }
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct ResponseParameters {
        pub retry_after: Option<u64>,
    }
}

/// Bot API JSON response envelope.
#[derive(Debug, Clone, Deserialize)]
pub struct ApiResponse<T> {
    pub ok: bool,
    #[serde(default)]
    pub error_code: i32,
    #[serde(default)]
    pub description: String,
    pub result: Option<T>,
    #[serde(default)]
    pub parameters: Option<ResponseParameters>,
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct BotMe {
        pub username: String,
    }
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct FileInfo {
        pub file_path: String,
        pub file_size: i64,
    }
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct SentMessage {
        pub message_id: i64,
    }
}

/// Serialized Telegram inline keyboard row entry.
#[derive(Debug, Clone, Serialize)]
pub struct InlineButton {
    pub text: String,
    pub callback_data: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<&'static str>,
}

/// Serialized Telegram `EphemeralMessageParameters` (Bot API 10.3+).
#[derive(Debug, Clone, Copy, Serialize)]
pub struct EphemeralMessageParameters {
    pub receiver_user_id: i64,
}

/// Serialized Telegram `InlineKeyboardMarkup`.
#[derive(Debug, Clone, Serialize)]
pub struct InlineKeyboardMarkup {
    pub inline_keyboard: Vec<Vec<InlineButton>>,
}

/// Serialized Telegram `LinkPreviewOptions`.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct LinkPreviewOptions {
    pub is_disabled: bool,
}
