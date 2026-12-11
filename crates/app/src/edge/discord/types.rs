//! Minimal Discord Gateway v10 & REST API wire types.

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

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct GatewayBotResp {
    pub url: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct HelloData {
    pub heartbeat_interval: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ReadyData {
    pub user: ReadyUser,
    pub session_id: String,
    pub resume_gateway_url: String,
    pub application: ReadyApplication,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ReadyUser {
    pub id: String,
    pub username: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ReadyApplication {
    pub id: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct DcUser {
    pub id: String,
    pub username: String,
    pub global_name: Option<String>,
    pub bot: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct DcMember {
    pub nick: Option<String>,
    pub user: Option<DcUser>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct DcAttachment {
    pub id: String,
    pub filename: String,
    pub content_type: Option<String>,
    pub size: u64,
    pub url: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct DcMessage {
    pub id: String,
    pub channel_id: String,
    pub guild_id: Option<String>,
    pub author: DcUser,
    pub member: Option<DcMember>,
    pub content: String,
    pub attachments: Vec<DcAttachment>,
    pub referenced_message: Option<Box<DcMessage>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct DcSentMessage {
    pub id: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct DcInteraction {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: u8,
    pub application_id: String,
    pub token: String,
    pub channel_id: Option<String>,
    pub guild_id: Option<String>,
    pub member: Option<DcMember>,
    pub user: Option<DcUser>,
    pub data: Option<DcInteractionData>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct DcInteractionData {
    pub name: String,
    pub custom_id: String,
    pub options: Vec<DcCommandOption>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct DcCommandOption {
    pub name: String,
    pub value: Option<serde_json::Value>,
}
