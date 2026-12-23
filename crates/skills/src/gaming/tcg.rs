//! Genius Invokation TCG utilities: `rooms` / `r`, `decks` / `d`, and `guyu` / `gy`.

use std::fmt::{self, Write as _};

use futures_util::stream::{self, StreamExt};
use rb_core::i18n;
use rb_core::{DomainError, ErrorKind, Result, json_struct, locale_text};
use rb_store::EntryKind;
use serde::Deserialize;
use serde::de::{MapAccess, Visitor};
use url::Url;

use crate::gaming::tcg_deck::{self, RawDeck};
use crate::{SkillContext, SkillOutcome};

const DECKS_API_URL: &str = "https://api-takumi.mihoyo.com/event/cardsquare/index";
const GUYU_PULLS_URL: &str = "https://api.github.com/repos/genius-invokation/genius-invokation/pulls?state=all&sort=updated&direction=desc&per_page=1";
const MAX_ROOM_BYTES: usize = 4 << 20;
const MAX_ROOM_SERVERS: usize = 16;

locale_text!(TCG_TEXT => {
    rooms_not_configured: {
        zh: "未配置房间数据源（请先用 /x set $urls 设置）",
        en: "Rooms data source is not configured (run /x set $urls first)",
    },
    rooms_empty: { zh: "📭 当前暂无在线房间", en: "📭 No active rooms right now" },
    decks_api_err: {
        zh: "牌组接口返回错误 (retcode {code})",
        en: "Decks API error (retcode {code})",
    },
    decks_empty: { zh: "📭 暂无推荐牌组", en: "📭 No recommended decks available" },
    guyu_empty: { zh: "暂无匹配的 Pull Request", en: "No matching Pull Requests found" },
});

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

json_struct! {
    struct RoomItem {
        id: i64,
        players: Vec<RoomPlayer>,
    }
}

json_struct! {
    struct RoomPlayer {
        name: String,
        deck: Option<RawDeck>,
    }
}

json_struct! {
    #[serde(rename_all = "camelCase")]
    struct RegSettings {
        registered_count: i64,
        limit: i64,
    }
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

    let show_decks = tcg_deck::wants_decks(ctx);
    let has_non_empty_rooms = results.iter().any(|(_, _, rooms, _, _)| !rooms.is_empty());
    let catalog = if show_decks && has_non_empty_rooms {
        Some(tcg_deck::load_catalog(ctx).await)
    } else {
        None
    };

    let mut has_room_section = false;
    for (_, label, rooms, _, had_err) in results {
        if rooms.is_empty() && !had_err {
            continue;
        }
        has_room_section = true;
        let mut block = Vec::with_capacity(1 + rooms.len() * if catalog.is_some() { 5 } else { 1 });
        block.push(format!("🎮 【{label}】"));
        for r in rooms {
            let sides: Vec<&str> = r.players.iter().map(|p| p.name.as_str()).collect();
            block.push(format!("{:04} 👉 {}", r.id, sides.join(" 🆚 ")));
            if let Some(ref catalog) = catalog {
                let player_decks: Vec<(&str, Option<&RawDeck>)> = r
                    .players
                    .iter()
                    .map(|p| (p.name.as_str(), p.deck.as_ref()))
                    .collect();
                tcg_deck::append_player_decks(&mut block, &player_decks, catalog, ctx.locale);
            }
        }
        sections.push(block.join("\n"));
    }
    if !has_room_section {
        sections.push(txt.rooms_empty.to_string());
    }
    ctx.reply(sections.join("\n\n"))
}

json_struct! {
    struct DecksResp {
        retcode: i64,
        message: String,
        data: DecksData,
    }
}

json_struct! {
    struct DecksData {
        list: Vec<DeckItem>,
    }
}

json_struct! {
    struct DeckItem {
        nickname: String,
        title: String,
        tags: Vec<String>,
        card_code: String,
    }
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

json_struct! {
    struct PullReq {
        title: String,
        html_url: String,
    }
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

        let room_with_decks: RoomItem = serde_json::from_str(
            r#"{
                "id": 7,
                "players": [
                    {"name": "Alice", "deck": {"characters": [1101, 1203, 1102], "cards": [300001]}},
                    {"name": "Bob", "deck": null},
                    {"name": "Carol"}
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(room_with_decks.players.len(), 3);
        assert_eq!(
            room_with_decks.players[0].deck,
            Some(RawDeck {
                characters: vec![1101, 1203, 1102],
                cards: vec![300_001],
            })
        );
        assert_eq!(room_with_decks.players[1].deck, None);
        assert_eq!(room_with_decks.players[2].deck, None);
    }
}
