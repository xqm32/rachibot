//! Pure zero-I/O parser turning Telegram [`Update`]s into [`BotCommand`] ADTs.

use std::borrow::Cow;

use rb_core::i18n::Locale;
use rb_core::{Request, Surface};

use crate::telegram::types::{ReplyTarget, TgChat, TgMessage, Update};

/// Parsed Telegram update command ADT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BotCommand {
    Start {
        target: ReplyTarget,
        from_user_id: i64,
        group: String,
    },
    Card {
        target: ReplyTarget,
        from_user_id: i64,
        is_chs: bool,
        query: String,
        locale: Locale,
    },
    X {
        target: ReplyTarget,
        req: Request,
        file_id: Option<String>,
        file_mime: Option<String>,
    },
    Callback {
        query_id: String,
        target: ReplyTarget,
        chat_type: String,
        from_user_id: i64,
        from_user_name: String,
        data: String,
    },
}

/// Parses `upd` for `bot_username`. When `strict_group_mention` is true and `bot_username`
/// is empty, `/cmd@otherbot` group mentions are dropped conservatively.
pub fn parse_update(
    upd: &Update,
    bot_username: &str,
    strict_group_mention: bool,
) -> Option<BotCommand> {
    if let Some(cq) = &upd.callback_query
        && let Some(msg) = &cq.message
        && !cq.data.trim().is_empty()
    {
        return Some(BotCommand::Callback {
            query_id: cq.id.clone(),
            target: ReplyTarget {
                chat_id: msg.chat.id,
                thread_id: if msg.is_topic_message {
                    msg.message_thread_id
                } else {
                    0
                },
                message_id: msg.message_id,
                is_private: msg.chat.kind == "private",
            },
            chat_type: msg.chat.kind.clone(),
            from_user_id: cq.from.as_ref().map_or(0, |u| u.id),
            from_user_name: sender_name(cq.from.as_ref()),
            data: cq.data.clone(),
        });
    }

    let msg = upd.message.as_ref()?;
    let target = ReplyTarget {
        chat_id: msg.chat.id,
        thread_id: if msg.is_topic_message {
            msg.message_thread_id
        } else {
            0
        },
        message_id: msg.message_id,
        is_private: msg.chat.kind == "private",
    };
    let raw_text = message_text(msg);

    if let Some(rest) = raw_text.strip_prefix('/') {
        let (raw_cmd, tail) = match rest.find(char::is_whitespace) {
            Some(idx) => (
                rest.get(..idx).unwrap_or(""),
                rest.get(idx..).unwrap_or("").trim_start(),
            ),
            None => (rest, ""),
        };
        let cmd_resolved = resolve_cmd_target(
            raw_cmd,
            bot_username,
            strict_group_mention,
            is_group_chat(&msg.chat),
        )?;
        let cmd = cmd_resolved.as_ref();

        if is_compact_dsl_prefix(cmd) {
            let forwarded = crate::common::lower_x_slash_command(cmd, tail)?;
            return Some(build_x_command(msg, target, forwarded, false));
        }

        if let Some((is_chs, locale, query)) = crate::common::parse_card_slash_command(cmd, tail) {
            return Some(BotCommand::Card {
                target,
                from_user_id: msg.from.as_ref().map_or(msg.chat.id, |u| u.id),
                is_chs,
                query,
                locale,
            });
        }
        if cmd == "start" {
            return Some(BotCommand::Start {
                target,
                from_user_id: msg.from.as_ref().map_or(0, |u| u.id),
                group: chat_group(&msg.chat),
            });
        }
        if let Some(forwarded) = crate::common::lower_x_slash_command(cmd, tail)
            .or_else(|| crate::common::rewrite_known_command_token(cmd, tail))
        {
            return Some(build_x_command(msg, target, forwarded, false));
        }
        if msg.chat.kind == "private" {
            let mut forwarded = format!("/{cmd}");
            if !tail.is_empty() {
                forwarded.push(' ');
                forwarded.push_str(tail);
            }
            return Some(build_x_command(msg, target, forwarded, false));
        }
        return None;
    }

    if msg.chat.kind == "private" {
        let (fid, _) = pick_attachment(msg);
        if !raw_text.trim().is_empty() || !fid.is_empty() {
            let conversational = !raw_text.trim_start().starts_with(['#', '>', '<']);
            return Some(build_x_command(
                msg,
                target,
                raw_text.to_string(),
                conversational,
            ));
        }
    }
    None
}

/// Reports whether a Telegram message contains an explicit `/cmd@mention` header.
pub fn message_has_at_mention(msg: &TgMessage) -> bool {
    let txt = message_text(msg);
    let Some(rest) = txt.strip_prefix('/') else {
        return false;
    };
    let first_word = rest.split_whitespace().next().unwrap_or("");
    first_word.split('#').next().unwrap_or("").contains('@')
}

pub(crate) fn chat_group(chat: &TgChat) -> String {
    if is_group_chat(chat) {
        format!("tg_{}", chat.id)
    } else {
        String::new()
    }
}

fn is_group_chat(chat: &TgChat) -> bool {
    chat.kind == "group" || chat.kind == "supergroup"
}

fn is_compact_dsl_prefix(raw_cmd: &str) -> bool {
    raw_cmd.len() >= 2
        && matches!(raw_cmd.as_bytes()[0], b'x' | b'X')
        && matches!(
            raw_cmd.as_bytes()[1],
            b'/' | b'#' | b'>' | b'<' | b'$' | b'\\'
        )
}

fn is_tg_bot_username(s: &str) -> bool {
    s.len() > 3
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && s.get(s.len() - 3..)
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case("bot"))
}

fn resolve_cmd_target<'a>(
    raw_cmd: &'a str,
    bot_username: &str,
    strict_group_mention: bool,
    in_group: bool,
) -> Option<Cow<'a, str>> {
    let (mention_zone, tag_suffix) = match raw_cmd.find('#') {
        Some(idx) => (
            raw_cmd.get(..idx).unwrap_or(""),
            raw_cmd.get(idx..).unwrap_or(""),
        ),
        None => (raw_cmd, ""),
    };
    for (at_pos, _) in mention_zone.rmatch_indices('@') {
        let after = mention_zone.get(at_pos + 1..).unwrap_or("");
        let mention_end = after
            .find(['/', '#', '>', '<', '$', '\\'])
            .unwrap_or(after.len());
        let mention = after.get(..mention_end).unwrap_or("");
        let trailing_mods = after.get(mention_end..).unwrap_or("");
        if mention.is_empty() {
            return None;
        }
        if !bot_username.is_empty() && mention.eq_ignore_ascii_case(bot_username) {
            let head = mention_zone.get(..at_pos).unwrap_or("");
            return Some(Cow::Owned(format!("{head}{trailing_mods}{tag_suffix}")));
        }
        if mention_zone.contains('/') && !is_tg_bot_username(mention) {
            continue;
        }
        if !bot_username.is_empty() || (strict_group_mention && in_group) {
            return None;
        }
        let head = mention_zone.get(..at_pos).unwrap_or("");
        return Some(Cow::Owned(format!("{head}{trailing_mods}{tag_suffix}")));
    }
    Some(Cow::Borrowed(raw_cmd))
}

fn message_text(msg: &TgMessage) -> &str {
    if msg.text.is_empty() {
        &msg.caption
    } else {
        &msg.text
    }
}

fn sender_name(user: Option<&crate::telegram::types::TgUser>) -> String {
    let Some(u) = user else {
        return String::new();
    };
    if !u.first_name.is_empty() || !u.last_name.is_empty() {
        return format!("{} {}", u.first_name, u.last_name)
            .trim()
            .to_string();
    }
    if !u.username.is_empty() {
        return u.username.clone();
    }
    u.id.to_string()
}

fn pick_attachment(msg: &TgMessage) -> (String, String) {
    let inspect = |m: &TgMessage| -> Option<(String, String)> {
        if let Some(best) = m.photo.last()
            && !best.file_id.is_empty()
        {
            return Some((best.file_id.clone(), "image/jpeg".to_string()));
        }
        if let Some(doc) = &m.document
            && !doc.file_id.is_empty()
        {
            let mime = doc.mime_type.to_ascii_lowercase();
            if mime.starts_with("image/") || mime == "application/pdf" {
                return Some((doc.file_id.clone(), mime));
            }
        }
        if let Some(sticker) = &m.sticker
            && !sticker.is_animated
            && !sticker.is_video
            && let Some(thumb) = &sticker.thumbnail
            && !thumb.file_id.is_empty()
        {
            return Some((thumb.file_id.clone(), "image/webp".to_string()));
        }
        None
    };

    if let Some(found) = inspect(msg) {
        return found;
    }
    if let Some(reply) = &msg.reply_to_message
        && let Some(found) = inspect(reply)
    {
        return found;
    }
    (String::new(), String::new())
}

fn build_x_command(
    msg: &TgMessage,
    target: ReplyTarget,
    forwarded: String,
    conversational: bool,
) -> BotCommand {
    let qq = msg
        .from
        .as_ref()
        .map_or_else(|| msg.chat.id.to_string(), |u| u.id.to_string());
    let (file_id, file_mime) = pick_attachment(msg);
    let (ref_text, ref_author) = match &msg.reply_to_message {
        Some(reply) => (
            message_text(reply).to_string(),
            sender_name(reply.from.as_ref()),
        ),
        None => (String::new(), String::new()),
    };

    BotCommand::X {
        target,
        req: Request {
            qq,
            user_name: sender_name(msg.from.as_ref()),
            group: chat_group(&msg.chat),
            surface: Surface::Telegram,
            msg: forwarded,
            ref_text,
            ref_author,
            conversational,
            ..Default::default()
        },
        file_id: (!file_id.is_empty()).then_some(file_id),
        file_mime: (!file_mime.is_empty()).then_some(file_mime),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::types::{TgUser, Update};

    fn group_msg(text: &str) -> Update {
        Update {
            update_id: 1,
            message: Some(TgMessage {
                message_id: 10,
                chat: TgChat {
                    id: -100,
                    kind: "supergroup".to_string(),
                    ..Default::default()
                },
                from: Some(TgUser {
                    id: 42,
                    first_name: "Alice".to_string(),
                    ..Default::default()
                }),
                text: text.to_string(),
                ..Default::default()
            }),
            callback_query: None,
            stopped_message_generation: None,
        }
    }

    #[test]
    fn parse_compact_dsl_mentions_cards_and_private_messages() {
        match parse_update(&group_msg("/x/g@my_bot#en<5> hello"), "my_bot", true).unwrap() {
            BotCommand::X { req, .. } => {
                assert_eq!(req.qq, "42");
                assert_eq!(req.group, "tg_-100");
                assert_eq!(req.msg, "/g#en<5> hello");
            }
            other => panic!("unexpected {other:?}"),
        }

        // Mentioning a different bot in a group is ignored
        assert!(parse_update(&group_msg("/help@other_bot"), "my_bot", true).is_none());

        // Compact shortcut `/xm`
        match parse_update(&group_msg("/xm check"), "my_bot", true).unwrap() {
            BotCommand::X { req, .. } => assert_eq!(req.msg, "m check"),
            other => panic!("unexpected {other:?}"),
        }

        // /7s and /card
        match parse_update(&group_msg("/7s 可莉"), "my_bot", true).unwrap() {
            BotCommand::Card { is_chs, query, .. } => {
                assert!(is_chs);
                assert_eq!(query, "可莉");
            }
            other => panic!("unexpected {other:?}"),
        }

        // Private plain message forwards directly
        let pm = Update {
            update_id: 2,
            message: Some(TgMessage {
                message_id: 11,
                chat: TgChat {
                    id: 99,
                    kind: "private".to_string(),
                    ..Default::default()
                },
                from: Some(TgUser {
                    id: 99,
                    first_name: "Bob".to_string(),
                    ..Default::default()
                }),
                text: "summarize rust ownership".to_string(),
                ..Default::default()
            }),
            callback_query: None,
            stopped_message_generation: None,
        };
        match parse_update(&pm, "my_bot", true).unwrap() {
            BotCommand::X { req, .. } => {
                assert_eq!(req.group, "");
                assert_eq!(req.msg, "summarize rust ownership");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn tg_bot_username_and_non_ascii_mentions_do_not_panic() {
        assert!(!is_tg_bot_username("你a"));
        assert!(!is_tg_bot_username("你好"));
        assert!(!is_tg_bot_username("a你bot"));
        assert!(is_tg_bot_username("my_Bot"));
        assert!(parse_update(&group_msg("/help@你a"), "my_bot", true).is_none());
    }

    #[test]
    fn provider_suffixes_dm_mentions_and_modified_commands_parse_correctly() {
        match parse_update(
            &group_msg("/x#vs:deepseek/deepseek-r1@together hi"),
            "my_bot",
            true,
        )
        .unwrap()
        {
            BotCommand::X { req, .. } => {
                assert_eq!(req.msg, "#vs:deepseek/deepseek-r1@together hi");
            }
            other => panic!("unexpected {other:?}"),
        }

        match parse_update(
            &group_msg("/x/deepseek/deepseek-r1@together hi"),
            "my_bot",
            true,
        )
        .unwrap()
        {
            BotCommand::X { req, .. } => {
                assert_eq!(req.msg, "/deepseek/deepseek-r1@together hi");
            }
            other => panic!("unexpected {other:?}"),
        }

        match parse_update(&group_msg("/help#en"), "my_bot", true).unwrap() {
            BotCommand::X { req, .. } => assert_eq!(req.msg, "#en help"),
            other => panic!("unexpected {other:?}"),
        }

        match parse_update(&group_msg("/xm#now https://example.com"), "my_bot", true).unwrap() {
            BotCommand::X { req, .. } => assert_eq!(req.msg, "#now m https://example.com"),
            other => panic!("unexpected {other:?}"),
        }

        match parse_update(&group_msg("/models#gemini"), "my_bot", true).unwrap() {
            BotCommand::X { req, .. } => assert_eq!(req.msg, "#gemini models"),
            other => panic!("unexpected {other:?}"),
        }

        let pm = |text: &str| Update {
            update_id: 3,
            message: Some(TgMessage {
                message_id: 12,
                chat: TgChat {
                    id: 99,
                    kind: "private".to_string(),
                    ..Default::default()
                },
                from: Some(TgUser {
                    id: 99,
                    first_name: "Bob".to_string(),
                    ..Default::default()
                }),
                text: text.to_string(),
                ..Default::default()
            }),
            callback_query: None,
            stopped_message_generation: None,
        };

        match parse_update(&pm("/deepseek/deepseek-r1@together hi"), "my_bot", true).unwrap() {
            BotCommand::X { req, .. } => {
                assert_eq!(req.msg, "/deepseek/deepseek-r1@together hi");
            }
            other => panic!("unexpected {other:?}"),
        }
        match parse_update(&pm("/g@my_bot hi"), "my_bot", true).unwrap() {
            BotCommand::X { req, .. } => assert_eq!(req.msg, "/g hi"),
            other => panic!("unexpected {other:?}"),
        }
        match parse_update(&pm("/help#en"), "my_bot", true).unwrap() {
            BotCommand::X { req, .. } => assert_eq!(req.msg, "#en help"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn card_locale_stripping_and_slash_target_resolution_work() {
        match parse_update(&group_msg("/7s #en 可莉"), "my_bot", true).unwrap() {
            BotCommand::Card {
                is_chs,
                locale,
                query,
                ..
            } => {
                assert!(is_chs);
                assert_eq!(locale, Locale::En);
                assert_eq!(query, "可莉");
            }
            other => panic!("unexpected {other:?}"),
        }

        match parse_update(&group_msg("/card#zh Klee"), "my_bot", true).unwrap() {
            BotCommand::Card {
                is_chs,
                locale,
                query,
                ..
            } => {
                assert!(!is_chs);
                assert_eq!(locale, Locale::Zh);
                assert_eq!(query, "Klee");
            }
            other => panic!("unexpected {other:?}"),
        }

        match parse_update(&group_msg("/x@my_bot/g hi"), "my_bot", true).unwrap() {
            BotCommand::X { req, .. } => assert_eq!(req.msg, "/g hi"),
            other => panic!("unexpected {other:?}"),
        }

        assert!(parse_update(&group_msg("/x@other_bot/g hi"), "my_bot", true).is_none());

        match parse_update(
            &group_msg("/x@my_bot/deepseek/deepseek-r1@together hi"),
            "my_bot",
            true,
        )
        .unwrap()
        {
            BotCommand::X { req, .. } => {
                assert_eq!(req.msg, "/deepseek/deepseek-r1@together hi");
            }
            other => panic!("unexpected {other:?}"),
        }

        let dm_email = Update {
            update_id: 3,
            message: Some(TgMessage {
                message_id: 12,
                chat: TgChat {
                    id: 99,
                    kind: "private".to_string(),
                    ..Default::default()
                },
                from: Some(TgUser {
                    id: 99,
                    first_name: "Bob".to_string(),
                    ..Default::default()
                }),
                text: "/x#email:alice@example.com hello".to_string(),
                ..Default::default()
            }),
            callback_query: None,
            stopped_message_generation: None,
        };
        for bot in ["", "my_bot"] {
            match parse_update(&dm_email, bot, true).unwrap() {
                BotCommand::X { req, .. } => {
                    assert_eq!(req.msg, "#email:alice@example.com hello");
                }
                other => panic!("unexpected dm {other:?}"),
            }
            match parse_update(&group_msg("/x#email:alice@example.com hello"), bot, true).unwrap() {
                BotCommand::X { req, .. } => {
                    assert_eq!(req.msg, "#email:alice@example.com hello");
                }
                other => panic!("unexpected group {other:?}"),
            }
        }

        match parse_update(
            &group_msg("/x@my_bot#email:alice@example.com hello"),
            "my_bot",
            true,
        )
        .unwrap()
        {
            BotCommand::X { req, .. } => {
                assert_eq!(req.msg, "#email:alice@example.com hello");
            }
            other => panic!("unexpected {other:?}"),
        }

        match parse_update(
            &group_msg("/x/g#url:https://user@chatbot/path hello"),
            "my_bot",
            true,
        )
        .unwrap()
        {
            BotCommand::X { req, .. } => {
                assert_eq!(req.msg, "/g#url:https://user@chatbot/path hello");
            }
            other => panic!("unexpected {other:?}"),
        }

        assert!(
            parse_update(
                &group_msg("/help@other_user#url:https://example.com"),
                "my_bot",
                true,
            )
            .is_none()
        );
    }

    #[test]
    fn parse_stopped_generation_lenient_draft_id_and_is_private() {
        let upd_int: Update = serde_json::from_str(
            r#"{"update_id":1,"stopped_message_generation":{"chat":{"id":7,"type":"private"},"draft_id":42}}"#,
        )
        .unwrap();
        let stopped_int = upd_int.stopped_message_generation.as_ref().unwrap();
        assert_eq!(stopped_int.draft_id, 42);
        assert_eq!(stopped_int.chat.as_ref().map(|c| c.id), Some(7));
        assert_eq!(parse_update(&upd_int, "my_bot", true), None);

        let upd_str: Update = serde_json::from_str(
            r#"{"update_id":2,"stopped_message_generation":{"draft_id":"9001"}}"#,
        )
        .unwrap();
        assert_eq!(
            upd_str
                .stopped_message_generation
                .as_ref()
                .unwrap()
                .draft_id,
            9001
        );
        assert_eq!(parse_update(&upd_str, "my_bot", true), None);

        let upd_empty: Update = serde_json::from_str(
            r#"{"update_id":3,"stopped_message_generation":{"draft_id":"  "}}"#,
        )
        .unwrap();
        assert_eq!(
            upd_empty
                .stopped_message_generation
                .as_ref()
                .unwrap()
                .draft_id,
            0
        );

        let upd_zero: Update =
            serde_json::from_str(r#"{"update_id":4,"stopped_message_generation":{"draft_id":0}}"#)
                .unwrap();
        assert_eq!(
            upd_zero
                .stopped_message_generation
                .as_ref()
                .unwrap()
                .draft_id,
            0
        );
        assert_eq!(parse_update(&upd_zero, "my_bot", true), None);

        let dm: Update = serde_json::from_str(
            r#"{"update_id":5,"message":{"message_id":7,"chat":{"id":10,"type":"private"},"from":{"id":10},"text":"hi"}}"#,
        )
        .unwrap();
        match parse_update(&dm, "my_bot", true).unwrap() {
            BotCommand::X { target, .. } => assert!(target.is_private),
            other => panic!("unexpected {other:?}"),
        }

        let grp = group_msg("/x@my_bot hi");
        match parse_update(&grp, "my_bot", true).unwrap() {
            BotCommand::X { target, .. } => assert!(!target.is_private),
            other => panic!("unexpected {other:?}"),
        }
    }
}
