//! Telegram Bot API wire types and reply targets.

use serde::{Deserialize, Serialize};

/// Target chat / thread / message coordinates for replies and edits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReplyTarget {
    pub chat_id: i64,
    pub thread_id: i64,
    pub message_id: i64,
}

impl ReplyTarget {
    /// Returns a chat-only target without replying to a specific message.
    pub const fn without_reply(self) -> Self {
        Self {
            chat_id: self.chat_id,
            thread_id: self.thread_id,
            message_id: 0,
        }
    }
}

/// Telegram webhook or `getUpdates` Update envelope.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Update {
    pub update_id: i64,
    pub message: Option<TgMessage>,
    pub callback_query: Option<CallbackQuery>,
}

/// Telegram Message payload.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct TgMessage {
    pub message_id: i64,
    pub message_thread_id: i64,
    pub from: Option<TgUser>,
    pub chat: TgChat,
    pub text: String,
    pub caption: String,
    pub reply_to_message: Option<Box<TgMessage>>,
    pub photo: Vec<PhotoSize>,
    pub document: Option<Document>,
    pub sticker: Option<Sticker>,
}

/// Telegram Chat descriptor.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct TgChat {
    pub id: i64,
    #[serde(rename = "type")]
    pub kind: String,
    pub title: String,
    pub username: String,
}

/// Telegram User descriptor.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct TgUser {
    pub id: i64,
    pub is_bot: bool,
    pub first_name: String,
    pub last_name: String,
    pub username: String,
}

/// Telegram compressed photo variant.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct PhotoSize {
    pub file_id: String,
    pub width: i32,
    pub height: i32,
    pub file_size: i64,
}

/// Telegram document / image / PDF attachment.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Document {
    pub file_id: String,
    pub file_name: String,
    pub mime_type: String,
    pub file_size: i64,
}

/// Telegram sticker attachment.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Sticker {
    pub is_animated: bool,
    pub is_video: bool,
    pub thumbnail: Option<PhotoSize>,
}

/// Telegram inline keyboard callback event.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct CallbackQuery {
    pub id: String,
    pub from: Option<TgUser>,
    pub message: Option<TgMessage>,
    pub data: String,
}

/// Telegram Bot API response error parameters.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ResponseParameters {
    pub retry_after: Option<u64>,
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

/// Result of `getMe`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct BotMe {
    pub username: String,
}

/// Result of `getFile`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct FileInfo {
    pub file_path: String,
    #[serde(default)]
    pub file_size: i64,
}

/// Result of `sendMessage`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct SentMessage {
    pub message_id: i64,
}

/// Serialized Telegram inline keyboard row entry.
#[derive(Debug, Clone, Serialize)]
pub struct InlineButton {
    pub text: String,
    pub callback_data: String,
}

/// Serialized Telegram `InlineKeyboardMarkup`.
#[derive(Debug, Clone, Serialize)]
pub struct InlineKeyboardMarkup {
    pub inline_keyboard: Vec<Vec<InlineButton>>,
}
