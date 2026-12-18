//! Genius Invokation TCG utilities: `rooms` / `r`, `decks` / `d`, and `guyu` / `gy`.

use std::fmt::{self, Write as _};

use futures_util::stream::{self, StreamExt};
use rb_core::i18n::{self, LocaleTable};
use rb_core::{DomainError, ErrorKind, Result};
use rb_store::EntryKind;
use serde::Deserialize;
use serde::de::{MapAccess, Visitor};
use url::Url;

use crate::skills::{SkillContext, SkillOutcome};

const DECKS_API_URL: &str = "https://api-takumi.mihoyo.com/event/cardsquare/index";
const GUYU_PULLS_URL: &str = "https://api.github.com/repos/genius-invokation/genius-invokation/pulls?state=all&sort=updated&direction=desc&per_page=1";
const MAX_ROOM_BYTES: usize = 4 << 20;
const MAX_ROOM_SERVERS: usize = 16;

struct TcgText {
    rooms_not_configured: &'static str,
    rooms_empty: &'static str,
    decks_api_err: &'static str,
    decks_empty: &'static str,
    guyu_empty: &'static str,
}

static TCG_TEXT: LocaleTable<TcgText> = LocaleTable {
    zh: &TcgText {
        rooms_not_configured: "未配置房间数据源（请先用 /x set $urls 设置）",
        rooms_empty: "📭 当前暂无在线房间",
        decks_api_err: "牌组接口返回错误 (retcode {code})",
        decks_empty: "📭 暂无推荐牌组",
        guyu_empty: "暂无匹配的 Pull Request",
    },
    en: &TcgText {
        rooms_not_configured: "Rooms data source is not configured (run /x set $urls first)",
        rooms_empty: "📭 No active rooms right now",
        decks_api_err: "Decks API error (retcode {code})",
        decks_empty: "📭 No recommended decks available",
        guyu_empty: "No matching Pull Requests found",
    },
};

/// Ordered YAML key-value list preserving declaration order.
struct OrderedPairs(Vec<(String, String)>);

impl<'de> Deserialize<'de> for OrderedPairs {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct MapVisitor;
        impl<'de> Visitor<'de> for MapVisitor {
            type Value = OrderedPairs;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a YAML mapping of room label -> URL")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut pairs = Vec::with_capacity(map.size_hint().unwrap_or(0));
                while let Some((k, v)) = map.next_entry::<String, String>()? {
                    pairs.push((k, v));
                }
                Ok(OrderedPairs(pairs))
            }
        }
        deserializer.deserialize_map(MapVisitor)
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RoomItem {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    id: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    players: Vec<RoomPlayer>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RoomPlayer {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    name: String,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct RegSettings {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    registered_count: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    limit: i64,
}

pub(crate) async fn run_rooms(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    type RoomFetchResult = (
        usize,
        String,
        Vec<RoomItem>,
        Option<serde_json::Value>,
        bool,
    );
    if !ctx.arg().trim().is_empty() {
        return Ok(SkillOutcome::Pass);
    }
    let txt = ctx.text(&TCG_TEXT);
    let raw_urls = ctx
        .db()
        .read(|db| db.entries().get(EntryKind::Cfg, "urls"))
        .await?
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| DomainError::not_found(txt.rooms_not_configured))?;

    let OrderedPairs(mut entries) = serde_saphyr::from_str::<OrderedPairs>(&raw_urls)
        .map_err(|e| DomainError::bad_input(format!("invalid $urls YAML: {e}")))?;
    entries.truncate(MAX_ROOM_SERVERS);

    let raw_mode = ctx.has_tag("raw");
    let mut results: Vec<RoomFetchResult> = stream::iter(entries.into_iter().enumerate())
        .map(|(idx, (name, url))| async move {
            if raw_mode {
                return match ctx
                    .get_public_json_limited::<serde_json::Value>(&url, &[], MAX_ROOM_BYTES)
                    .await
                {
                    Ok(val) => (idx, name, Vec::new(), Some(val), false),
                    Err(e) => (
                        idx,
                        format!("{name} ({})", e.render(ctx.locale)),
                        Vec::new(),
                        Some(serde_json::json!([])),
                        true,
                    ),
                };
            }
            let fetch_settings = Url::parse(&url)
                .is_ok_and(|p| p.host_str() == Some("lianyu-s1.7shengzhaohuan.online"));
            if fetch_settings {
                let (rooms_res, settings_res) = tokio::join!(
                    ctx.get_public_json_limited::<Vec<RoomItem>>(&url, &[], MAX_ROOM_BYTES),
                    ctx.get_json::<RegSettings>(
                        "https://lianyu-s1.7shengzhaohuan.online/api/registration/settings",
                    ),
                );
                match rooms_res {
                    Ok(rooms) => {
                        let mut label = name;
                        if let Ok(settings) = settings_res {
                            let _ = write!(
                                label,
                                " ({}/{})",
                                settings.registered_count, settings.limit
                            );
                        }
                        (idx, label, rooms, None, false)
                    }
                    Err(e) => (
                        idx,
                        format!("{name} ({})", e.render(ctx.locale)),
                        Vec::new(),
                        None,
                        true,
                    ),
                }
            } else {
                match ctx
                    .get_public_json_limited::<Vec<RoomItem>>(&url, &[], MAX_ROOM_BYTES)
                    .await
                {
                    Ok(rooms) => (idx, name, rooms, None, false),
                    Err(e) => (
                        idx,
                        format!("{name} ({})", e.render(ctx.locale)),
                        Vec::new(),
                        None,
                        true,
                    ),
                }
            }
        })
        .buffer_unordered(8)
        .collect()
        .await;

    results.sort_by_key(|(idx, ..)| *idx);

    if raw_mode {
        let out: Vec<serde_json::Value> = results
            .into_iter()
            .map(|(_, label, _, raw_val, _)| {
                serde_json::Value::Array(vec![
                    serde_json::Value::String(label),
                    raw_val.unwrap_or_else(|| serde_json::json!([])),
                ])
            })
            .collect();
        return ctx.reply_json(serde_json::Value::Array(out));
    }

    let mut sections = Vec::new();
    if let Ok(Some(ann)) = ctx
        .db()
        .read(|db| db.entries().get(EntryKind::Prompt, "announcement"))
        .await
    {
        let trimmed = ann.trim();
        if !trimmed.is_empty() && trimmed != "🈚️" {
            sections.push(trimmed.to_string());
        }
    }

    let mut has_room_section = false;
    for (_, label, rooms, _, had_err) in results {
        if rooms.is_empty() && !had_err {
            continue;
        }
        has_room_section = true;
        let mut block = Vec::with_capacity(1 + rooms.len());
        block.push(format!("🎮 【{label}】"));
        for r in rooms {
            let sides: Vec<&str> = r.players.iter().map(|p| p.name.as_str()).collect();
            block.push(format!("{:04} 👉 {}", r.id, sides.join(" 🆚 ")));
        }
        sections.push(block.join("\n"));
    }
    if !has_room_section {
        sections.push(txt.rooms_empty.to_string());
    }
    ctx.reply(sections.join("\n\n"))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct DecksResp {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    retcode: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    message: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    data: DecksData,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct DecksData {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    list: Vec<DeckItem>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct DeckItem {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    nickname: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    title: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    tags: Vec<String>,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    card_code: String,
}

pub(crate) async fn run_decks(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if !ctx.arg().trim().is_empty() {
        return Ok(SkillOutcome::Pass);
    }
    let txt = ctx.text(&TCG_TEXT);
    let out: DecksResp = ctx.post_json::<(), _>(DECKS_API_URL, &[], None).await?;
    if out.retcode != 0 {
        let msg = if out.message.trim().is_empty() {
            let c_s = out.retcode.to_string();
            i18n::render(txt.decks_api_err, &[("code", &c_s)])
        } else {
            out.message.trim().to_string()
        };
        return Err(DomainError::new(ErrorKind::Unavailable, msg));
    }
    if out.data.list.is_empty() {
        return ctx.reply(txt.decks_empty);
    }
    let blocks: Vec<String> = out
        .data
        .list
        .into_iter()
        .map(|d| {
            format!(
                "🎴 {}\n🎮 {} 🏷️ {}\n🃏 {}",
                d.title,
                d.nickname,
                d.tags.join(", "),
                d.card_code
            )
        })
        .collect();
    ctx.reply(blocks.join("\n\n"))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PullReq {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    title: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    html_url: String,
}

pub(crate) async fn run_guyu(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if !ctx.arg().trim().is_empty() {
        return Ok(SkillOutcome::Pass);
    }
    let txt = ctx.text(&TCG_TEXT);
    let pulls: Vec<PullReq> = ctx.get_github_json(GUYU_PULLS_URL).await?;
    let Some(first) = pulls.into_iter().next() else {
        return Err(DomainError::not_found(txt.guyu_empty));
    };
    ctx.reply(format!("{}\n{}", first.title, first.html_url))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn yaml_ordered_pairs_preserve_source_order() {
        let raw = "S2:\n  https://b.example.com/rooms\nS1:\n  https://a.example.com/rooms\n";
        let OrderedPairs(pairs) = serde_saphyr::from_str(raw).unwrap();
        assert_eq!(
            pairs,
            vec![
                ("S2".to_string(), "https://b.example.com/rooms".to_string()),
                ("S1".to_string(), "https://a.example.com/rooms".to_string()),
            ]
        );

        let decks: DecksResp =
            serde_json::from_str(r#"{"retcode": -1, "message": null, "data": null}"#).unwrap();
        assert_eq!(decks.retcode, -1);
        assert_eq!(decks.message, "");
        assert!(decks.data.list.is_empty());

        let room: RoomItem = serde_json::from_str(r#"{"id": 42, "players": null}"#).unwrap();
        assert_eq!(room.id, 42);
        assert!(room.players.is_empty());
    }
}
