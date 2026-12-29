//! Minimal Discord Gateway v10 & REST API wire types.

use rb_core::json_struct;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GatewayPayload {
    pub op: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub d: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub s: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub t: Option<String>,
}

/// Outbound Gateway OP 1 heartbeat payload (`d` must serialize as `null` before first dispatch).
#[derive(Debug, Clone, Copy, Serialize)]
pub struct HeartbeatPayload {
    pub op: u8,
    pub d: Option<u64>,
}

/// Lightweight Gateway envelope header used to inspect `op`, `s`, and `t` without buffering full `d`.
#[derive(Debug, Clone, Deserialize)]
pub struct GatewayHeader {
    pub op: u8,
    #[serde(default)]
    pub s: Option<u64>,
    #[serde(default)]
    pub t: Option<String>,
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct SessionStartLimit {
        pub total: u32,
        pub remaining: u32,
        pub reset_after: u64,
        pub max_concurrency: u32,
    }
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct GatewayBotResp {
        pub url: String,
        pub session_start_limit: Option<SessionStartLimit>,
    }
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct HelloData {
        pub heartbeat_interval: u64,
    }
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct ReadyData {
        pub user: ReadyUser,
        pub session_id: String,
        pub resume_gateway_url: String,
        pub application: ReadyApplication,
    }
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct ReadyUser {
        pub id: String,
        pub username: String,
    }
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct ReadyApplication {
        pub id: String,
    }
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct DcUser {
        pub id: String,
        pub username: String,
        pub global_name: Option<String>,
        pub bot: bool,
    }
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct DcMember {
        pub nick: Option<String>,
        pub user: Option<DcUser>,
    }
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct DcAttachment {
        pub id: String,
        pub filename: String,
        pub content_type: Option<String>,
        pub size: u64,
        pub url: String,
    }
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct DcMessage {
        pub id: String,
        pub channel_id: String,
        pub guild_id: Option<String>,
        pub author: DcUser,
        pub member: Option<DcMember>,
        pub content: String,
        pub mentions: Vec<DcUser>,
        pub attachments: Vec<DcAttachment>,
        pub referenced_message: Option<Box<DcMessage>>,
    }
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct DcSentMessage {
        pub id: String,
    }
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct DcInteraction {
        pub id: String,
        #[serde(rename = "type")]
        pub kind: u8,
        pub application_id: String,
        pub token: String,
        pub channel_id: Option<String>,
        pub guild_id: Option<String>,
        pub context: Option<u8>,
        pub member: Option<DcMember>,
        pub user: Option<DcUser>,
        pub data: Option<DcInteractionData>,
    }
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct DcResolvedData {
        pub attachments: std::collections::HashMap<String, DcAttachment>,
        pub messages: std::collections::HashMap<String, DcMessage>,
    }
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct DcInteractionData {
        pub name: String,
        #[serde(rename = "type")]
        pub cmd_type: u8,
        pub target_id: Option<String>,
        pub custom_id: String,
        pub options: Vec<DcCommandOption>,
        pub resolved: Option<DcResolvedData>,
    }
}

json_struct! {
    #[derive(Debug, Clone)]
    pub struct DcCommandOption {
        pub name: String,
        pub value: Option<serde_json::Value>,
        pub focused: bool,
    }
}
