//! Shared Genius Invokation TCG deck DTOs, lazy card catalog, share-code encoding,
//! S3 match-log DAG deck extraction, and multi-player deck formatting.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use rb_core::i18n::Locale;
use rb_core::{json_struct, locale_text};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::SkillContext;

const CATALOG_BASE_URL: &str = "https://static-data.piovium.org/api/v5";
const CATALOG_TTL: Duration = Duration::from_secs(3600);
const CATALOG_FAILURE_COOLDOWN: Duration = Duration::from_secs(60);
const MAX_CATALOG_BYTES: usize = 8 << 20;
const MAX_REF_HOPS: usize = 8;

static BLOCK_WORDS: LazyLock<Vec<String>> = LazyLock::new(|| {
    include_str!("tcg_block_words.txt")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
});

fn contains_block_word(code: &str) -> bool {
    let lower = code.to_ascii_lowercase();
    BLOCK_WORDS.iter().any(|w| lower.contains(w.as_str()))
}

locale_text!(DECK_TEXT => {
    no_deck: { zh: "（无卡组数据）", en: "(no deck data)" },
    colon: { zh: "：", en: ": " },
});

/// Returns `true` when the invocation requests deck details via `#deck` or `#d`.
pub(crate) fn wants_decks(ctx: SkillContext<'_>) -> bool {
    ctx.has_tag("deck") || ctx.has_tag("d")
}

json_struct! {
    /// Raw character and action card IDs for a player's deck.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct RawDeck {
        pub(crate) characters: Vec<i64>,
        pub(crate) cards: Vec<i64>,
    }
}

impl RawDeck {
    /// Reports whether both character and action card lists are empty.
    pub(crate) fn is_empty(&self) -> bool {
        self.characters.is_empty() && self.cards.is_empty()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct CharacterMeta {
    pub(crate) share_id: Option<u16>,
    pub(crate) name_zh: String,
    pub(crate) name_en: String,
}

json_struct! {
    struct CatalogResp {
        data: Vec<CatalogItem>,
    }
}

json_struct! {
    #[serde(rename_all = "camelCase")]
    struct CatalogItem {
        id: Option<i64>,
        share_id: Option<u16>,
        name: String,
        english_name: String,
    }
}

/// Compact in-memory lookup table mapping GI-TCG card IDs to names and share IDs.
#[derive(Debug, Clone, Default)]
pub(crate) struct CardCatalog {
    characters: HashMap<i64, CharacterMeta>,
    action_share_ids: HashMap<i64, u16>,
}

impl CardCatalog {
    fn from_items(chars: Vec<CatalogItem>, entities: Vec<CatalogItem>) -> Self {
        let mut characters = HashMap::with_capacity(chars.len());
        for item in chars {
            if let Some(id) = item.id {
                characters.insert(
                    id,
                    CharacterMeta {
                        share_id: item.share_id,
                        name_zh: item.name,
                        name_en: item.english_name,
                    },
                );
            }
        }
        let mut action_share_ids = HashMap::with_capacity(entities.len() / 2);
        for item in entities {
            if let (Some(id), Some(share_id)) = (item.id, item.share_id) {
                action_share_ids.insert(id, share_id);
            }
        }
        Self {
            characters,
            action_share_ids,
        }
    }

    /// Returns the localized character name, falling back to the alternate locale or `#<id>`.
    pub(crate) fn character_name(&self, id: i64, locale: Locale) -> String {
        if let Some(meta) = self.characters.get(&id) {
            let (primary, fallback) = match locale {
                Locale::Zh => (meta.name_zh.trim(), meta.name_en.trim()),
                Locale::En => (meta.name_en.trim(), meta.name_zh.trim()),
            };
            if !primary.is_empty() {
                return primary.to_string();
            }
            if !fallback.is_empty() {
                return fallback.to_string();
            }
        }
        format!("#{id}")
    }

    /// Encodes a standard 3-character / 30-action-card deck into a 68-character GI-TCG share code.
    ///
    /// Preserves character slot order and sorts action card share IDs so shuffled match-log piles
    /// yield canonical share codes, picking the first seed avoiding block-listed substrings.
    pub(crate) fn encode_deck_share_code(&self, deck: &RawDeck) -> Option<String> {
        if deck.characters.len() != 3 || deck.cards.len() != 30 {
            return None;
        }
        let mut share_ids = [0u16; 33];
        for (slot, id) in share_ids.iter_mut().take(3).zip(&deck.characters) {
            *slot = self.characters.get(id)?.share_id?;
        }
        let mut action_ids = [0u16; 30];
        for (slot, id) in action_ids.iter_mut().zip(&deck.cards) {
            *slot = *self.action_share_ids.get(id)?;
        }
        action_ids.sort_unstable();
        share_ids[3..].copy_from_slice(&action_ids);
        for seed in 0u8..=255 {
            if let Some(code) = encode_share_ids_to_code(&share_ids, seed)
                && !contains_block_word(&code)
            {
                return Some(code);
            }
        }
        encode_share_ids_to_code(&share_ids, 0)
    }
}

#[derive(Default)]
struct CatalogCacheState {
    catalog: Option<(Arc<CardCatalog>, Instant)>,
    retry_after: Option<Instant>,
}

static CATALOG_CACHE: LazyLock<Mutex<CatalogCacheState>> =
    LazyLock::new(|| Mutex::new(CatalogCacheState::default()));

/// Lazily loads and caches the compact GI-TCG card catalog for 1 hour.
///
/// Falls back to stale cached data or an empty catalog on upstream failure or empty payloads
/// with a 60-second failure cooldown so callers degrade gracefully to `#<id>` display.
pub(crate) async fn load_catalog(ctx: SkillContext<'_>) -> Arc<CardCatalog> {
    let mut guard = CATALOG_CACHE.lock().await;
    if let Some((cat, at)) = guard.catalog.as_ref()
        && at.elapsed() < CATALOG_TTL
    {
        return Arc::clone(cat);
    }
    if guard.retry_after.is_some_and(|t| Instant::now() < t) {
        return guard
            .catalog
            .as_ref()
            .map_or_else(|| Arc::new(CardCatalog::default()), |(c, _)| Arc::clone(c));
    }

    let chars_url = format!("{CATALOG_BASE_URL}/data/beta/CHS/characters");
    let entities_url = format!("{CATALOG_BASE_URL}/data/beta/CHS/entities");
    let fetched = tokio::try_join!(
        ctx.get_public_json_limited::<CatalogResp>(&chars_url, &[], MAX_CATALOG_BYTES),
        ctx.get_public_json_limited::<CatalogResp>(&entities_url, &[], MAX_CATALOG_BYTES),
    );
    match fetched {
        Ok((chars, entities)) => {
            let cat = Arc::new(CardCatalog::from_items(chars.data, entities.data));
            if cat.characters.is_empty() || cat.action_share_ids.is_empty() {
                tracing::warn!(
                    characters = cat.characters.len(),
                    action_share_ids = cat.action_share_ids.len(),
                    "fetched empty GI-TCG card catalog; backing off for 60s"
                );
                guard.retry_after = Some(Instant::now() + CATALOG_FAILURE_COOLDOWN);
                return guard
                    .catalog
                    .as_ref()
                    .map_or_else(|| Arc::new(CardCatalog::default()), |(c, _)| Arc::clone(c));
            }
            guard.catalog = Some((Arc::clone(&cat), Instant::now()));
            guard.retry_after = None;
            cat
        }
        Err(err) => {
            tracing::warn!(error = %err, "failed to fetch GI-TCG card catalog");
            guard.retry_after = Some(Instant::now() + CATALOG_FAILURE_COOLDOWN);
            guard
                .catalog
                .as_ref()
                .map_or_else(|| Arc::new(CardCatalog::default()), |(c, _)| Arc::clone(c))
        }
    }
}

/// Packs 33 12-bit GI-TCG share IDs into the official 68-character Base64 deck share code.
pub(crate) fn encode_share_ids_to_code(share_ids: &[u16], seed: u8) -> Option<String> {
    if share_ids.len() != 33 {
        return None;
    }
    let mut padded = [0u16; 34];
    for (dst, &val) in padded.iter_mut().zip(share_ids) {
        if val > 0x0FFF {
            return None;
        }
        *dst = val;
    }

    let mut reordered = [0u8; 51];
    for i in 0..17 {
        let left = padded[i * 2];
        let right = padded[i * 2 + 1];
        reordered[i * 3] = u8::try_from(left >> 4).ok()?;
        reordered[i * 3 + 1] = u8::try_from(((left & 0x0F) << 4) | (right >> 8)).ok()?;
        #[allow(
            clippy::cast_possible_truncation,
            reason = "masked with & 0xFF before narrowing to u8"
        )]
        {
            reordered[i * 3 + 2] = (right & 0xFF) as u8;
        }
    }

    let mut out = [0u8; 51];
    for i in 0..25 {
        out[i * 2] = reordered[i].wrapping_add(seed);
        out[i * 2 + 1] = reordered[i + 25].wrapping_add(seed);
    }
    out[50] = seed;
    Some(BASE64_STANDARD.encode(out))
}

fn resolve_ref<'a>(store: &'a [Value], mut val: &'a Value) -> Option<&'a Value> {
    for _ in 0..MAX_REF_HOPS {
        let Some(idx) = val
            .as_object()
            .and_then(|obj| obj.get("$"))
            .and_then(Value::as_u64)
        else {
            return Some(val);
        };
        let slot = usize::try_from(idx).ok()?;
        val = store.get(slot)?;
    }
    None
}

fn extract_entity_def_ids(store: &[Value], field: Option<&Value>, out: &mut Vec<i64>) {
    let Some(arr) = field
        .and_then(|v| resolve_ref(store, v))
        .and_then(Value::as_array)
    else {
        return;
    };
    for entry in arr {
        let Some(id) = resolve_ref(store, entry)
            .and_then(|entity| entity.get("definition"))
            .and_then(|def| resolve_ref(store, def))
            .and_then(|def| def.get("id"))
            .and_then(Value::as_i64)
        else {
            continue;
        };
        out.push(id);
    }
}

/// Extracts `(who, RawDeck)` entries from the first serialized state of a GI-TCG S3 match log.
pub(crate) fn extract_log_decks(
    store: &[Value],
    first_state: &Value,
) -> Vec<(Option<u64>, RawDeck)> {
    let Some(players_arr) = resolve_ref(store, first_state)
        .and_then(|state| state.get("players"))
        .and_then(|players| resolve_ref(store, players))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };

    let mut result = Vec::with_capacity(players_arr.len());
    for p_entry in players_arr {
        let Some(p) = resolve_ref(store, p_entry) else {
            continue;
        };
        let who = p.get("who").and_then(Value::as_u64);

        let mut characters = Vec::with_capacity(3);
        extract_entity_def_ids(store, p.get("characters"), &mut characters);

        let mut cards = Vec::with_capacity(30);
        if let Some(pile_arr) = p
            .get("initialPile")
            .and_then(|v| resolve_ref(store, v))
            .and_then(Value::as_array)
        {
            for entry in pile_arr {
                if let Some(id) = resolve_ref(store, entry)
                    .and_then(|def| def.get("id"))
                    .and_then(Value::as_i64)
                {
                    cards.push(id);
                }
            }
        }
        if cards.is_empty() {
            extract_entity_def_ids(store, p.get("hands"), &mut cards);
            extract_entity_def_ids(store, p.get("pile"), &mut cards);
        }

        result.push((who, RawDeck { characters, cards }));
    }
    result
}

/// Appends formatted deck lines (character lineup + optional share code) for each player.
pub(crate) fn append_player_decks(
    lines: &mut Vec<String>,
    players: &[(&str, Option<&RawDeck>)],
    catalog: &CardCatalog,
    locale: Locale,
) {
    let txt = DECK_TEXT.get(locale);
    for (idx, (name, deck_opt)) in players.iter().enumerate() {
        let is_last = idx + 1 == players.len();
        let branch = if is_last { "└" } else { "├" };
        let cont = if is_last { " " } else { "│" };
        if let Some(deck) = deck_opt
            && !deck.is_empty()
        {
            let chars_str = if deck.characters.is_empty() {
                txt.no_deck.to_string()
            } else {
                deck.characters
                    .iter()
                    .map(|&id| catalog.character_name(id, locale))
                    .collect::<Vec<_>>()
                    .join(" / ")
            };
            lines.push(format!("{branch} {name}{}{chars_str}", txt.colon));
            if let Some(code) = catalog.encode_deck_share_code(deck) {
                lines.push(format!("{cont} 🃏 {code}"));
            }
        } else {
            lines.push(format!("{branch} {name}{}{}", txt.colon, txt.no_deck));
        }
    }
}

#[cfg(test)]
mod tests {
    use rb_core::Request;
    use rb_core::dsl::parse;
    use serde_json::json;

    use super::*;

    fn decode_share_code_for_test(code: &str) -> (Vec<u16>, u8) {
        let payload = BASE64_STANDARD.decode(code.trim()).unwrap();
        assert_eq!(payload.len(), 51);
        let seed = payload[50];
        let mut reordered = [0u8; 51];
        for i in 0..25 {
            reordered[i] = payload[i * 2].wrapping_sub(seed);
            reordered[i + 25] = payload[i * 2 + 1].wrapping_sub(seed);
        }
        let mut share_ids = Vec::with_capacity(33);
        for i in 0..16 {
            let a = u16::from(reordered[i * 3]);
            let b = u16::from(reordered[i * 3 + 1]);
            let c = u16::from(reordered[i * 3 + 2]);
            share_ids.push((a << 4) + (b >> 4));
            share_ids.push(((b & 0x0F) << 8) + c);
        }
        let a = u16::from(reordered[48]);
        let b = u16::from(reordered[49]);
        share_ids.push((a << 4) + (b >> 4));
        (share_ids, seed)
    }

    fn sample_catalog() -> CardCatalog {
        let chars = vec![
            CatalogItem {
                id: Some(1101),
                share_id: Some(1),
                name: "甘雨".to_string(),
                english_name: "Ganyu".to_string(),
            },
            CatalogItem {
                id: Some(1203),
                share_id: Some(2),
                name: "莫娜".to_string(),
                english_name: "Mona".to_string(),
            },
            CatalogItem {
                id: Some(1102),
                share_id: Some(3),
                name: "迪奥娜".to_string(),
                english_name: "Diona".to_string(),
            },
            CatalogItem {
                id: Some(1301),
                share_id: None,
                name: "刻晴".to_string(),
                english_name: "Keqing".to_string(),
            },
        ];
        let entities = (0..30)
            .map(|i| CatalogItem {
                id: Some(300_000 + i),
                share_id: Some(u16::try_from(100 + i).unwrap()),
                name: String::new(),
                english_name: String::new(),
            })
            .collect();
        CardCatalog::from_items(chars, entities)
    }

    #[test]
    fn share_code_encoding_matches_gi_tcg_format() {
        let share_ids: Vec<u16> = (1..=33).collect();
        let code = encode_share_ids_to_code(&share_ids, 0).unwrap();
        assert_eq!(code.len(), 68);
        let (decoded, seed) = decode_share_code_for_test(&code);
        assert_eq!(seed, 0);
        assert_eq!(decoded, share_ids);

        let seeded = encode_share_ids_to_code(&share_ids, 37).unwrap();
        let (decoded_seeded, seed_out) = decode_share_code_for_test(&seeded);
        assert_eq!(seed_out, 37);
        assert_eq!(decoded_seeded, share_ids);

        assert!(encode_share_ids_to_code(&share_ids[..32], 0).is_none());
        let mut overflow = share_ids;
        overflow[0] = 0x1000;
        assert!(encode_share_ids_to_code(&overflow, 0).is_none());
    }

    #[test]
    fn canonical_action_card_sorting() {
        let cat = sample_catalog();
        let asc: Vec<i64> = (300_000..300_030).collect();
        let mut desc = asc.clone();
        desc.reverse();

        let d1 = RawDeck {
            characters: vec![1101, 1203, 1102],
            cards: asc,
        };
        let d2 = RawDeck {
            characters: vec![1101, 1203, 1102],
            cards: desc,
        };
        let d_reordered_chars = RawDeck {
            characters: vec![1203, 1101, 1102],
            cards: d2.cards.clone(),
        };

        let c1 = cat.encode_deck_share_code(&d1).unwrap();
        let c2 = cat.encode_deck_share_code(&d2).unwrap();
        let c3 = cat.encode_deck_share_code(&d_reordered_chars).unwrap();
        assert_eq!(c1, c2);
        assert_ne!(c1, c3);
        assert!(!contains_block_word(&c1));
        assert!(!contains_block_word(&c3));
        assert!(!BLOCK_WORDS.is_empty());
        let (decoded, _) = decode_share_code_for_test(&c1);
        assert_eq!(&decoded[..3], &[1, 2, 3]);
        assert_eq!(&decoded[3..], &(100u16..130).collect::<Vec<_>>()[..]);
    }

    #[test]
    fn extract_log_decks_resolves_dag_store_and_fallbacks() {
        let store = vec![
            json!({"players": [{"$": 1}, {"$": 2}]}),
            json!({
                "who": 0,
                "characters": [{"$": 3}, {"$": 4}],
                "initialPile": [{"$": 5}, {"$": 6}]
            }),
            json!({
                "who": 1,
                "characters": [{"definition": {"$": 7}}],
                "hands": [{"definition": {"id": 300_010}}],
                "pile": [{"$": 8}]
            }),
            json!({"definition": {"$": 7}}),
            json!({"definition": {"id": 1203}}),
            json!({"id": 300_001}),
            json!({"id": 300_002}),
            json!({"id": 1101}),
            json!({"definition": {"id": 300_011}}),
        ];
        let decks = extract_log_decks(&store, &json!({"$": 0}));
        assert_eq!(decks.len(), 2);
        assert_eq!(decks[0].0, Some(0));
        assert_eq!(decks[0].1.characters, vec![1101, 1203]);
        assert_eq!(decks[0].1.cards, vec![300_001, 300_002]);
        assert_eq!(decks[1].0, Some(1));
        assert_eq!(decks[1].1.characters, vec![1101]);
        assert_eq!(decks[1].1.cards, vec![300_010, 300_011]);

        let cyclic_store = vec![json!({"$": 0})];
        assert_eq!(
            extract_log_decks(&cyclic_store, &json!({"$": 0})),
            Vec::<(Option<u64>, RawDeck)>::new()
        );
    }

    #[test]
    fn format_player_decks_zh_and_en_and_missing_fallback() {
        let cat = sample_catalog();
        let full = RawDeck {
            characters: vec![1101, 1203, 1102],
            cards: (300_000..300_030).collect(),
        };
        let no_share = RawDeck {
            characters: vec![1301, 9999],
            cards: Vec::new(),
        };

        let mut zh_lines = Vec::new();
        append_player_decks(
            &mut zh_lines,
            &[("Alice", Some(&full)), ("Bob", Some(&no_share))],
            &cat,
            Locale::Zh,
        );
        assert_eq!(zh_lines.len(), 3);
        assert_eq!(zh_lines[0], "├ Alice：甘雨 / 莫娜 / 迪奥娜");
        assert!(zh_lines[1].starts_with("│ 🃏 "));
        assert_eq!(zh_lines[2], "└ Bob：刻晴 / #9999");

        let mut en_lines = Vec::new();
        append_player_decks(
            &mut en_lines,
            &[("Alice", Some(&full)), ("Bob", None)],
            &cat,
            Locale::En,
        );
        assert_eq!(en_lines[0], "├ Alice: Ganyu / Mona / Diona");
        assert!(en_lines[1].starts_with("│ 🃏 "));
        assert_eq!(en_lines[2], "└ Bob: (no deck data)");
    }

    #[test]
    fn wants_decks_accepts_deck_and_d_tags() {
        let rt = crate::context::test_rt();
        for (msg, expected) in [
            ("#deck r", true),
            ("#DECK r", true),
            ("#d r", true),
            ("#D logs prod", true),
            ("#raw r", false),
            ("r", false),
        ] {
            let inv = parse(Request {
                msg: msg.to_string(),
                ..Default::default()
            })
            .unwrap();
            let ctx = SkillContext::for_test(&rt, &inv, "r", "", Locale::En, 1_700_000_000);
            assert_eq!(wants_decks(ctx), expected, "msg={msg}");
        }
    }
}
