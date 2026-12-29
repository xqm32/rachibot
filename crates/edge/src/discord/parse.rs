//! Pure zero-I/O parser turning Discord messages and interactions into [`DiscordCommand`] ADTs.

use rb_core::i18n::Locale;
use rb_core::{Request, Surface};

use crate::discord::types::{DcAttachment, DcInteraction, DcMember, DcMessage, DcUser};

/// Message Context Menu action invoked via right-click on Discord.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextMenuAction {
    AskRachibot,
    AddToTodo,
}

/// Parsed Discord gateway event command ADT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscordCommand {
    MessageX {
        channel_id: String,
        message_id: String,
        req: Request,
        attachment: Option<(String, Option<String>, u64)>,
    },
    MessageCard {
        channel_id: String,
        message_id: String,
        qq: String,
        is_chs: bool,
        query: String,
        locale: Locale,
    },
    SlashX {
        interaction_id: String,
        token: String,
        channel_id: String,
        req: Request,
        attachment: Option<(String, Option<String>, u64)>,
    },
    ContextMenu {
        interaction_id: String,
        token: String,
        channel_id: String,
        action: ContextMenuAction,
        req: Request,
        attachment: Option<(String, Option<String>, u64)>,
    },
    SlashCard {
        interaction_id: String,
        token: String,
        qq: String,
        is_chs: bool,
        query: String,
        locale: Locale,
    },
    Button {
        interaction_id: String,
        token: String,
        group: String,
        user_id: String,
        user_name: String,
        custom_id: String,
    },
    Autocomplete {
        interaction_id: String,
        token: String,
        command: String,
        option: String,
        focused_value: String,
        qq: String,
        group: String,
    },
}

fn display_name(user: &DcUser, member: Option<&DcMember>) -> String {
    if let Some(nick) = member
        .and_then(|m| m.nick.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return nick.to_string();
    }
    if let Some(g) = user
        .global_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return g.to_string();
    }
    if !user.username.trim().is_empty() {
        return user.username.trim().to_string();
    }
    user.id.clone()
}

pub(crate) fn interaction_group(
    guild_id: Option<&str>,
    context: Option<u8>,
    channel_id: &str,
) -> String {
    if (guild_id.is_some() || context == Some(2)) && !channel_id.is_empty() {
        format!("dc_{channel_id}")
    } else {
        String::new()
    }
}

pub(crate) fn channel_group(guild_id: Option<&str>, channel_id: &str) -> String {
    interaction_group(guild_id, None, channel_id)
}

pub(crate) fn user_qq(user_id: &str) -> String {
    format!("dc_{user_id}")
}

fn is_supported_attachment(att: &DcAttachment) -> Option<(String, Option<String>, u64)> {
    if att.url.trim().is_empty() {
        return None;
    }
    let mime = att.content_type.as_deref().map(|s| {
        s.split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
    });
    let by_mime = mime
        .as_deref()
        .is_some_and(|m| m.starts_with("image/") || m == "application/pdf");
    let by_ext = std::path::Path::new(&att.filename)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "gif" | "pdf"
            )
        });
    (by_mime || by_ext).then(|| (att.url.clone(), mime, att.size))
}

fn pick_attachment(msg: &DcMessage) -> Option<(String, Option<String>, u64)> {
    if let Some(found) = msg.attachments.iter().find_map(is_supported_attachment) {
        return Some(found);
    }
    msg.referenced_message
        .as_deref()
        .and_then(|r| r.attachments.iter().find_map(is_supported_attachment))
}

fn strip_bot_mention<'a>(raw: &'a str, bot_user_id: &str) -> Option<&'a str> {
    if bot_user_id.is_empty() {
        return None;
    }
    let trimmed = raw.trim_start();
    let prefix_plain = format!("<@{bot_user_id}>");
    let prefix_nick = format!("<@!{bot_user_id}>");
    let rest = trimmed
        .strip_prefix(&prefix_nick)
        .or_else(|| trimmed.strip_prefix(&prefix_plain))?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    Some(rest.trim_start())
}

fn parse_slash_command_text(raw: &str) -> Option<String> {
    let rest = raw.strip_prefix('/')?;
    let (cmd, tail) = match rest.find(char::is_whitespace) {
        Some(idx) => (
            rest.get(..idx).unwrap_or(""),
            rest.get(idx..).unwrap_or("").trim_start(),
        ),
        None => (rest, ""),
    };
    crate::common::lower_x_slash_command(cmd, tail)
        .or_else(|| crate::common::rewrite_known_command_token(cmd, tail))
}

fn normalize_slash_x_input(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some(rest) = trimmed.strip_prefix('/') else {
        return trimmed.to_string();
    };
    let (cmd, tail) = match rest.find(char::is_whitespace) {
        Some(idx) => (
            rest.get(..idx).unwrap_or(""),
            rest.get(idx..).unwrap_or("").trim_start(),
        ),
        None => (rest, ""),
    };
    let is_pasted_x = cmd.eq_ignore_ascii_case("x")
        || cmd
            .strip_prefix(['x', 'X'])
            .is_some_and(|after| after.starts_with(['/', '#', '>', '<', '$', '\\']));
    if is_pasted_x && let Some(lowered) = crate::common::lower_x_slash_command(cmd, tail) {
        return lowered;
    }
    trimmed.to_string()
}

fn parse_card_message(msg: &DcMessage, raw: &str) -> Option<DiscordCommand> {
    let after_slash = raw.trim().strip_prefix('/')?;
    let (cmd, tail) = match after_slash.find(char::is_whitespace) {
        Some(idx) => (
            after_slash.get(..idx).unwrap_or(""),
            after_slash.get(idx..).unwrap_or("").trim_start(),
        ),
        None => (after_slash, ""),
    };
    let (is_chs, locale, query) = crate::common::parse_card_slash_command(cmd, tail)?;
    Some(DiscordCommand::MessageCard {
        channel_id: msg.channel_id.clone(),
        message_id: msg.id.clone(),
        qq: user_qq(&msg.author.id),
        is_chs,
        query,
        locale,
    })
}

#[derive(Clone, Copy)]
enum SlashPrefixMode {
    TagsOnly,
    RouteIfArgs,
    All,
}

fn is_dsl_header_token(tok: &str) -> bool {
    tok.starts_with(['/', '#']) || crate::common::is_valid_context_header(tok)
}

fn is_hoistable_hash_token(tok: &str) -> bool {
    let Some(after) = tok.strip_prefix('#') else {
        return false;
    };
    let first_seg = after.split('#').next().unwrap_or("");
    first_seg
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic())
}

fn split_first_word(s: &str) -> (&str, &str) {
    match s.find(char::is_whitespace) {
        Some(idx) => (
            s.get(..idx).unwrap_or(""),
            s.get(idx..).unwrap_or("").trim_start(),
        ),
        None => (s, ""),
    }
}

fn combine_slash_cmd_and_input(cmd: &str, input: &str, mode: SlashPrefixMode) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return cmd.to_string();
    }
    let mut hoisted_tags = String::new();
    let mut rest = trimmed;
    loop {
        let (first, tail) = split_first_word(rest);
        if is_hoistable_hash_token(first) {
            hoisted_tags.push_str(first);
            rest = tail;
            continue;
        }
        break;
    }
    if !hoisted_tags.is_empty() {
        return if rest.is_empty() {
            format!("{hoisted_tags} {cmd}")
        } else {
            format!("{hoisted_tags} {cmd} {rest}")
        };
    }

    let (first, rest) = split_first_word(trimmed);
    let should_hoist = !first.starts_with('#')
        && is_dsl_header_token(first)
        && match mode {
            SlashPrefixMode::TagsOnly => false,
            SlashPrefixMode::RouteIfArgs => !rest.is_empty(),
            SlashPrefixMode::All => true,
        };
    if should_hoist {
        if rest.is_empty() {
            format!("{first} {cmd}")
        } else {
            format!("{first} {cmd} {rest}")
        }
    } else {
        format!("{cmd} {trimmed}")
    }
}

fn build_msg_x(msg: &DcMessage, forwarded: String, conversational: bool) -> DiscordCommand {
    let attachment = pick_attachment(msg);
    let (ref_text, ref_author) = match &msg.referenced_message {
        Some(r) => (
            r.content.clone(),
            display_name(&r.author, r.member.as_ref()),
        ),
        None => (String::new(), String::new()),
    };
    DiscordCommand::MessageX {
        channel_id: msg.channel_id.clone(),
        message_id: msg.id.clone(),
        req: Request {
            qq: user_qq(&msg.author.id),
            user_name: display_name(&msg.author, msg.member.as_ref()),
            group: channel_group(msg.guild_id.as_deref(), &msg.channel_id),
            surface: Surface::Discord,
            msg: forwarded,
            ref_text,
            ref_author,
            conversational,
            ..Default::default()
        },
        attachment,
    }
}

fn bare_forward_and_flag(text: &str) -> (String, bool) {
    match parse_slash_command_text(text) {
        Some(forwarded) => (forwarded, false),
        None => (text.to_string(), !text.starts_with(['/', '#', '>', '<'])),
    }
}

/// Parses a `MESSAGE_CREATE` payload into a [`DiscordCommand`], if targeted at this bot.
pub fn parse_message(msg: &DcMessage, bot_user_id: &str) -> Option<DiscordCommand> {
    if msg.author.bot || (!bot_user_id.is_empty() && msg.author.id == bot_user_id) {
        return None;
    }

    let trimmed = msg.content.trim();
    if trimmed.starts_with('/') {
        if let Some(card) = parse_card_message(msg, trimmed) {
            return Some(card);
        }
        if let Some(forwarded) = parse_slash_command_text(trimmed) {
            return Some(build_msg_x(msg, forwarded, false));
        }
    }

    if let Some(after_mention) = strip_bot_mention(trimmed, bot_user_id) {
        if let Some(card) = parse_card_message(msg, after_mention) {
            return Some(card);
        }
        let (forwarded, conversational) = bare_forward_and_flag(after_mention);
        return Some(build_msg_x(msg, forwarded, conversational));
    }

    let is_reply_to_bot = !bot_user_id.is_empty()
        && msg
            .referenced_message
            .as_deref()
            .is_some_and(|r| r.author.id == bot_user_id)
        && msg.mentions.iter().any(|u| u.id == bot_user_id);
    if is_reply_to_bot && (!trimmed.is_empty() || pick_attachment(msg).is_some()) {
        if let Some(card) = parse_card_message(msg, trimmed) {
            return Some(card);
        }
        let (forwarded, conversational) = bare_forward_and_flag(trimmed);
        return Some(build_msg_x(msg, forwarded, conversational));
    }

    if msg.guild_id.is_none() && (!trimmed.is_empty() || pick_attachment(msg).is_some()) {
        let (forwarded, conversational) = bare_forward_and_flag(trimmed);
        return Some(build_msg_x(msg, forwarded, conversational));
    }

    None
}

fn option_string(inter: &DcInteraction, name: &str) -> String {
    inter
        .data
        .as_ref()
        .and_then(|d| {
            d.options.iter().find_map(|opt| {
                (opt.name == name)
                    .then(|| opt.value.as_ref().and_then(|v| v.as_str()))
                    .flatten()
            })
        })
        .unwrap_or("")
        .trim()
        .to_string()
}

fn option_attachment(inter: &DcInteraction, name: &str) -> Option<(String, Option<String>, u64)> {
    let data = inter.data.as_ref()?;
    let id = data.options.iter().find_map(|opt| {
        (opt.name == name)
            .then(|| opt.value.as_ref().and_then(|v| v.as_str()))
            .flatten()
    })?;
    let att = data.resolved.as_ref()?.attachments.get(id)?;
    is_supported_attachment(att)
}

/// Parses an `INTERACTION_CREATE` payload into a [`DiscordCommand`].
pub fn parse_interaction(inter: &DcInteraction) -> Option<DiscordCommand> {
    let actor = inter
        .member
        .as_ref()
        .and_then(|m| m.user.as_ref())
        .or(inter.user.as_ref())?;
    let actor_name = display_name(actor, inter.member.as_ref());
    let channel_id = inter.channel_id.as_deref().unwrap_or("");
    let data = inter.data.as_ref()?;

    match inter.kind {
        // Application Command (Slash Command or Message Context Menu)
        2 => {
            let group = interaction_group(inter.guild_id.as_deref(), inter.context, channel_id);
            if data.cmd_type == 3 {
                let target_id = data.target_id.as_deref()?;
                let target_msg = data.resolved.as_ref()?.messages.get(target_id)?;
                let action = match data.name.as_str() {
                    "Ask Rachibot" => ContextMenuAction::AskRachibot,
                    "Add to Todo" => ContextMenuAction::AddToTodo,
                    _ => return None,
                };
                return Some(DiscordCommand::ContextMenu {
                    interaction_id: inter.id.clone(),
                    token: inter.token.clone(),
                    channel_id: channel_id.to_string(),
                    action,
                    req: Request {
                        qq: user_qq(&actor.id),
                        user_name: actor_name,
                        group,
                        surface: Surface::Discord,
                        msg: String::new(),
                        ref_text: target_msg.content.clone(),
                        ref_author: display_name(&target_msg.author, target_msg.member.as_ref()),
                        ..Default::default()
                    },
                    attachment: pick_attachment(target_msg),
                });
            }
            let cmd = data.name.to_ascii_lowercase();
            if cmd == "7s" || cmd == "card" {
                let raw_query = option_string(inter, "query");
                let default_loc = if cmd == "7s" { Locale::Zh } else { Locale::En };
                let (locale, query) =
                    crate::common::parse_card_query_locale(&raw_query, default_loc);
                return Some(DiscordCommand::SlashCard {
                    interaction_id: inter.id.clone(),
                    token: inter.token.clone(),
                    qq: user_qq(&actor.id),
                    is_chs: cmd == "7s",
                    query,
                    locale,
                });
            }
            let attachment = if cmd == "x" || cmd == "todo" {
                option_attachment(inter, "file")
            } else {
                None
            };
            let arg = match cmd.as_str() {
                "x" => normalize_slash_x_input(&option_string(inter, "input")),
                "help" => combine_slash_cmd_and_input(
                    "help",
                    &option_string(inter, "topic"),
                    SlashPrefixMode::RouteIfArgs,
                ),
                "vote" => combine_slash_cmd_and_input(
                    "vote",
                    &option_string(inter, "input"),
                    SlashPrefixMode::TagsOnly,
                ),
                other => combine_slash_cmd_and_input(
                    other,
                    &option_string(inter, "input"),
                    SlashPrefixMode::All,
                ),
            };
            Some(DiscordCommand::SlashX {
                interaction_id: inter.id.clone(),
                token: inter.token.clone(),
                channel_id: channel_id.to_string(),
                req: Request {
                    qq: user_qq(&actor.id),
                    user_name: actor_name,
                    group,
                    surface: Surface::Discord,
                    msg: arg,
                    ..Default::default()
                },
                attachment,
            })
        }
        // Message Component (Button)
        3 => {
            if data.custom_id.trim().is_empty() || channel_id.is_empty() {
                return None;
            }
            Some(DiscordCommand::Button {
                interaction_id: inter.id.clone(),
                token: inter.token.clone(),
                group: interaction_group(inter.guild_id.as_deref(), inter.context, channel_id),
                user_id: actor.id.clone(),
                user_name: actor_name,
                custom_id: data.custom_id.clone(),
            })
        }
        // Application Command Autocomplete
        4 => {
            let opt = data
                .options
                .iter()
                .find(|o| o.focused)
                .or_else(|| data.options.first());
            let (option, focused_value) = match opt {
                Some(o) => (
                    o.name.clone(),
                    o.value
                        .as_ref()
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                ),
                None => (String::new(), String::new()),
            };
            Some(DiscordCommand::Autocomplete {
                interaction_id: inter.id.clone(),
                token: inter.token.clone(),
                command: data.name.to_ascii_lowercase(),
                option,
                focused_value,
                qq: user_qq(&actor.id),
                group: interaction_group(inter.guild_id.as_deref(), inter.context, channel_id),
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discord::types::{DcCommandOption, DcInteractionData};

    fn channel_msg(content: &str) -> DcMessage {
        DcMessage {
            id: "m1".to_string(),
            channel_id: "ch1".to_string(),
            guild_id: Some("g1".to_string()),
            author: DcUser {
                id: "u1".to_string(),
                username: "alice".to_string(),
                global_name: Some("Alice".to_string()),
                bot: false,
            },
            content: content.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn parse_message_supports_compact_dsl_mentions_cards_replies_and_dms() {
        match parse_message(&channel_msg("/x/g#en hello"), "bot9").unwrap() {
            DiscordCommand::MessageX { req, .. } => {
                assert_eq!(req.qq, "dc_u1");
                assert_eq!(req.user_name, "Alice");
                assert_eq!(req.group, "dc_ch1");
                assert_eq!(req.surface, Surface::Discord);
                assert_eq!(req.msg, "/g#en hello");
            }
            other => panic!("unexpected {other:?}"),
        }

        match parse_message(&channel_msg("<@!bot9> /g#concise explain"), "bot9").unwrap() {
            DiscordCommand::MessageX { req, .. } => {
                assert_eq!(req.msg, "/g#concise explain");
            }
            other => panic!("unexpected {other:?}"),
        }

        match parse_message(&channel_msg("<@bot9> summarize this"), "bot9").unwrap() {
            DiscordCommand::MessageX { req, .. } => {
                assert_eq!(req.msg, "summarize this");
            }
            other => panic!("unexpected {other:?}"),
        }

        match parse_message(&channel_msg("/xm check"), "bot9").unwrap() {
            DiscordCommand::MessageX { req, .. } => assert_eq!(req.msg, "m check"),
            other => panic!("unexpected {other:?}"),
        }

        match parse_message(&channel_msg("/7s 可莉"), "bot9").unwrap() {
            DiscordCommand::MessageCard { is_chs, query, .. } => {
                assert!(is_chs);
                assert_eq!(query, "可莉");
            }
            other => panic!("unexpected {other:?}"),
        }

        // Bot messages & unrelated channel chatter are ignored.
        let mut bot_msg = channel_msg("/x ping");
        bot_msg.author.bot = true;
        assert!(parse_message(&bot_msg, "bot9").is_none());
        assert!(parse_message(&channel_msg("normal chat"), "bot9").is_none());

        // Reply attachment & quote propagation + DM plain text.
        let mut dm = channel_msg("look at this");
        dm.guild_id = None;
        dm.referenced_message = Some(Box::new(DcMessage {
            author: DcUser {
                id: "u2".to_string(),
                username: "bob".to_string(),
                ..Default::default()
            },
            content: "original text".to_string(),
            attachments: vec![DcAttachment {
                filename: "chart.png".to_string(),
                content_type: Some("image/png".to_string()),
                url: "https://cdn.discordapp.com/attachments/1/chart.png".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        }));
        match parse_message(&dm, "bot9").unwrap() {
            DiscordCommand::MessageX {
                req, attachment, ..
            } => {
                assert_eq!(req.group, "");
                assert_eq!(req.ref_text, "original text");
                assert_eq!(req.ref_author, "bob");
                assert_eq!(
                    attachment.as_ref().map(|a| a.0.as_str()),
                    Some("https://cdn.discordapp.com/attachments/1/chart.png")
                );
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn parse_interaction_handles_slash_commands_and_buttons() {
        let slash_todo = DcInteraction {
            id: "i1".to_string(),
            kind: 2,
            application_id: "app1".to_string(),
            token: "tok1".to_string(),
            channel_id: Some("ch1".to_string()),
            guild_id: Some("g1".to_string()),
            member: Some(DcMember {
                nick: Some("Chief".to_string()),
                user: Some(DcUser {
                    id: "u1".to_string(),
                    username: "alice".to_string(),
                    ..Default::default()
                }),
            }),
            data: Some(DcInteractionData {
                name: "todo".to_string(),
                options: vec![DcCommandOption {
                    name: "input".to_string(),
                    value: Some(serde_json::Value::String("add buy milk".to_string())),
                    focused: false,
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        match parse_interaction(&slash_todo).unwrap() {
            DiscordCommand::SlashX { req, .. } => {
                assert_eq!(req.qq, "dc_u1");
                assert_eq!(req.user_name, "Chief");
                assert_eq!(req.group, "dc_ch1");
                assert_eq!(req.surface, Surface::Discord);
                assert_eq!(req.msg, "todo add buy milk");
            }
            other => panic!("unexpected {other:?}"),
        }

        let btn = DcInteraction {
            id: "i2".to_string(),
            kind: 3,
            token: "tok2".to_string(),
            channel_id: Some("ch1".to_string()),
            guild_id: Some("g1".to_string()),
            user: Some(DcUser {
                id: "u2".to_string(),
                username: "bob".to_string(),
                ..Default::default()
            }),
            data: Some(DcInteractionData {
                custom_id: "v:1".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        match parse_interaction(&btn).unwrap() {
            DiscordCommand::Button {
                custom_id,
                user_name,
                ..
            } => {
                assert_eq!(custom_id, "v:1");
                assert_eq!(user_name, "bob");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn parse_message_and_interaction_rewrite_cards_known_commands_and_slash_tags() {
        match parse_message(&channel_msg("/7s #en 可莉"), "bot9").unwrap() {
            DiscordCommand::MessageCard {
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

        match parse_message(&channel_msg("<@bot9> /7s 可莉"), "bot9").unwrap() {
            DiscordCommand::MessageCard {
                is_chs,
                locale,
                query,
                ..
            } => {
                assert!(is_chs);
                assert_eq!(locale, Locale::Zh);
                assert_eq!(query, "可莉");
            }
            other => panic!("unexpected {other:?}"),
        }

        match parse_message(&channel_msg("/help#en"), "bot9").unwrap() {
            DiscordCommand::MessageX { req, .. } => assert_eq!(req.msg, "#en help"),
            other => panic!("unexpected {other:?}"),
        }

        match parse_message(&channel_msg("<@!bot9> /help#en"), "bot9").unwrap() {
            DiscordCommand::MessageX { req, .. } => assert_eq!(req.msg, "#en help"),
            other => panic!("unexpected {other:?}"),
        }

        let mut dm = channel_msg("/help#en");
        dm.guild_id = None;
        match parse_message(&dm, "bot9").unwrap() {
            DiscordCommand::MessageX { req, .. } => assert_eq!(req.msg, "#en help"),
            other => panic!("unexpected {other:?}"),
        }

        let slash = |name: &str, opt_name: &str, val: &str| DcInteraction {
            id: "i9".to_string(),
            kind: 2,
            application_id: "app1".to_string(),
            token: "tok9".to_string(),
            channel_id: Some("ch1".to_string()),
            guild_id: Some("g1".to_string()),
            user: Some(DcUser {
                id: "u1".to_string(),
                username: "alice".to_string(),
                ..Default::default()
            }),
            data: Some(DcInteractionData {
                name: name.to_string(),
                options: vec![DcCommandOption {
                    name: opt_name.to_string(),
                    value: Some(serde_json::Value::String(val.to_string())),
                    focused: false,
                }],
                ..Default::default()
            }),
            ..Default::default()
        };

        match parse_interaction(&slash("todo", "input", "#group list")).unwrap() {
            DiscordCommand::SlashX { req, .. } => assert_eq!(req.msg, "#group todo list"),
            other => panic!("unexpected {other:?}"),
        }
        match parse_interaction(&slash("help", "topic", "#en todo")).unwrap() {
            DiscordCommand::SlashX { req, .. } => assert_eq!(req.msg, "#en help todo"),
            other => panic!("unexpected {other:?}"),
        }
        match parse_interaction(&slash("vote", "input", "#en A | B")).unwrap() {
            DiscordCommand::SlashX { req, .. } => assert_eq!(req.msg, "#en vote A | B"),
            other => panic!("unexpected {other:?}"),
        }
        match parse_interaction(&slash("7s", "query", "#en 可莉")).unwrap() {
            DiscordCommand::SlashCard {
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

        match parse_interaction(&slash(
            "vote",
            "input",
            "/api/v1 vs /api/v2 | /api/v1 | /api/v2",
        ))
        .unwrap()
        {
            DiscordCommand::SlashX { req, .. } => {
                assert_eq!(req.msg, "vote /api/v1 vs /api/v2 | /api/v1 | /api/v2");
            }
            other => panic!("unexpected {other:?}"),
        }

        for (topic, expected) in [
            ("/todo", "help /todo"),
            ("/g how to use?", "/g help how to use?"),
            ("#full", "#full help"),
        ] {
            match parse_interaction(&slash("help", "topic", topic)).unwrap() {
                DiscordCommand::SlashX { req, .. } => assert_eq!(req.msg, expected),
                other => panic!("unexpected {other:?}"),
            }
        }

        // #digits must not be hoisted; consecutive alpha #flags join as #a#b.
        match parse_interaction(&slash("todo", "input", "#1 done")).unwrap() {
            DiscordCommand::SlashX { req, .. } => assert_eq!(req.msg, "todo #1 done"),
            other => panic!("unexpected {other:?}"),
        }
        match parse_interaction(&slash("todo", "input", "#en #group list")).unwrap() {
            DiscordCommand::SlashX { req, .. } => assert_eq!(req.msg, "#en#group todo list"),
            other => panic!("unexpected {other:?}"),
        }

        // /x input only strips pasted /x or /x/...; keeps /xkcd, /g, etc.
        match parse_interaction(&slash("x", "input", "/x ping")).unwrap() {
            DiscordCommand::SlashX { req, .. } => assert_eq!(req.msg, "ping"),
            other => panic!("unexpected {other:?}"),
        }
        match parse_interaction(&slash("x", "input", "/X/g hello")).unwrap() {
            DiscordCommand::SlashX { req, .. } => assert_eq!(req.msg, "/g hello"),
            other => panic!("unexpected {other:?}"),
        }
        match parse_interaction(&slash("x", "input", "/xkcd")).unwrap() {
            DiscordCommand::SlashX { req, .. } => assert_eq!(req.msg, "/xkcd"),
            other => panic!("unexpected {other:?}"),
        }
        match parse_interaction(&slash("x", "input", "/g hello")).unwrap() {
            DiscordCommand::SlashX { req, .. } => assert_eq!(req.msg, "/g hello"),
            other => panic!("unexpected {other:?}"),
        }

        // Slash attachment extracted from resolved.attachments.
        let mut att_map = std::collections::HashMap::new();
        att_map.insert(
            "att1".to_string(),
            DcAttachment {
                id: "att1".to_string(),
                filename: "note.png".to_string(),
                content_type: Some("image/png".to_string()),
                size: 123,
                url: "https://cdn.discordapp.com/attachments/1/note.png".to_string(),
            },
        );
        let slash_with_file = DcInteraction {
            id: "i10".to_string(),
            kind: 2,
            application_id: "app1".to_string(),
            token: "tok10".to_string(),
            channel_id: Some("ch1".to_string()),
            guild_id: Some("g1".to_string()),
            user: Some(DcUser {
                id: "u1".to_string(),
                username: "alice".to_string(),
                ..Default::default()
            }),
            data: Some(DcInteractionData {
                name: "x".to_string(),
                options: vec![
                    DcCommandOption {
                        name: "input".to_string(),
                        value: Some(serde_json::Value::String("describe".to_string())),
                        focused: false,
                    },
                    DcCommandOption {
                        name: "file".to_string(),
                        value: Some(serde_json::Value::String("att1".to_string())),
                        focused: false,
                    },
                ],
                resolved: Some(crate::discord::types::DcResolvedData {
                    attachments: att_map,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        match parse_interaction(&slash_with_file).unwrap() {
            DiscordCommand::SlashX {
                channel_id,
                attachment,
                ..
            } => {
                assert_eq!(channel_id, "ch1");
                assert_eq!(
                    attachment.as_ref().map(|a| a.0.as_str()),
                    Some("https://cdn.discordapp.com/attachments/1/note.png")
                );
            }
            other => panic!("unexpected {other:?}"),
        }

        // Reply-to-bot triggers only when bot is also in msg.mentions; sets conversational appropriately.
        let mut reply_ping = channel_msg("follow up");
        reply_ping.referenced_message = Some(Box::new(DcMessage {
            author: DcUser {
                id: "bot9".to_string(),
                bot: true,
                ..Default::default()
            },
            content: "previous answer".to_string(),
            ..Default::default()
        }));
        assert!(parse_message(&reply_ping, "bot9").is_none());
        reply_ping.mentions.push(DcUser {
            id: "bot9".to_string(),
            bot: true,
            ..Default::default()
        });
        match parse_message(&reply_ping, "bot9").unwrap() {
            DiscordCommand::MessageX { req, .. } => {
                assert!(req.conversational);
                assert_eq!(req.msg, "follow up");
            }
            other => panic!("unexpected {other:?}"),
        }

        let mut dm_tag = channel_msg("#en ping");
        dm_tag.guild_id = None;
        match parse_message(&dm_tag, "bot9").unwrap() {
            DiscordCommand::MessageX { req, .. } => assert!(!req.conversational),
            other => panic!("unexpected {other:?}"),
        }
        let mut dm_bare = channel_msg("hello there");
        dm_bare.guild_id = None;
        match parse_message(&dm_bare, "bot9").unwrap() {
            DiscordCommand::MessageX { req, .. } => assert!(req.conversational),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn parse_context_menus_and_autocomplete() {
        let mut messages = std::collections::HashMap::new();
        messages.insert(
            "m42".to_string(),
            DcMessage {
                id: "m42".to_string(),
                author: DcUser {
                    id: "u9".to_string(),
                    username: "bob".to_string(),
                    ..Default::default()
                },
                content: "buy coffee beans".to_string(),
                attachments: vec![DcAttachment {
                    id: "a1".to_string(),
                    filename: "shot.png".to_string(),
                    content_type: Some("image/png".to_string()),
                    size: 50,
                    url: "https://cdn.discordapp.com/attachments/1/shot.png".to_string(),
                }],
                ..Default::default()
            },
        );
        let ask = DcInteraction {
            id: "cm1".to_string(),
            kind: 2,
            token: "t1".to_string(),
            channel_id: Some("ch1".to_string()),
            user: Some(DcUser {
                id: "u1".to_string(),
                username: "alice".to_string(),
                ..Default::default()
            }),
            data: Some(DcInteractionData {
                name: "Ask Rachibot".to_string(),
                cmd_type: 3,
                target_id: Some("m42".to_string()),
                resolved: Some(crate::discord::types::DcResolvedData {
                    messages: messages.clone(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        match parse_interaction(&ask).unwrap() {
            DiscordCommand::ContextMenu {
                action,
                req,
                attachment,
                ..
            } => {
                assert_eq!(action, ContextMenuAction::AskRachibot);
                assert_eq!(req.ref_text, "buy coffee beans");
                assert_eq!(req.ref_author, "bob");
                assert_eq!(req.msg, "");
                assert!(attachment.is_some());
            }
            other => panic!("unexpected {other:?}"),
        }

        let todo = DcInteraction {
            id: "cm2".to_string(),
            data: Some(DcInteractionData {
                name: "Add to Todo".to_string(),
                cmd_type: 3,
                target_id: Some("m42".to_string()),
                resolved: Some(crate::discord::types::DcResolvedData {
                    messages,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..ask
        };
        match parse_interaction(&todo).unwrap() {
            DiscordCommand::ContextMenu { action, req, .. } => {
                assert_eq!(action, ContextMenuAction::AddToTodo);
                assert_eq!(req.ref_text, "buy coffee beans");
                assert_eq!(req.msg, "");
            }
            other => panic!("unexpected {other:?}"),
        }

        let ac = DcInteraction {
            id: "ac1".to_string(),
            kind: 4,
            token: "t2".to_string(),
            channel_id: Some("ch1".to_string()),
            guild_id: Some("g1".to_string()),
            user: Some(DcUser {
                id: "u1".to_string(),
                username: "alice".to_string(),
                ..Default::default()
            }),
            data: Some(DcInteractionData {
                name: "x".to_string(),
                options: vec![
                    DcCommandOption {
                        name: "file".to_string(),
                        value: None,
                        focused: false,
                    },
                    DcCommandOption {
                        name: "input".to_string(),
                        value: Some(serde_json::Value::String("/g".to_string())),
                        focused: true,
                    },
                ],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            parse_interaction(&ac),
            Some(DiscordCommand::Autocomplete {
                interaction_id: "ac1".to_string(),
                token: "t2".to_string(),
                command: "x".to_string(),
                option: "input".to_string(),
                focused_value: "/g".to_string(),
                qq: "dc_u1".to_string(),
                group: "dc_ch1".to_string(),
            })
        );

        // User-installed Group DM (context == Some(2), guild_id: None) isolates by channel_id.
        let group_dm_slash = DcInteraction {
            id: "gdm1".to_string(),
            kind: 2,
            token: "tg1".to_string(),
            channel_id: Some("gdm_ch9".to_string()),
            guild_id: None,
            context: Some(2),
            user: Some(DcUser {
                id: "u1".to_string(),
                username: "alice".to_string(),
                ..Default::default()
            }),
            data: Some(DcInteractionData {
                name: "x".to_string(),
                options: vec![DcCommandOption {
                    name: "input".to_string(),
                    value: Some(serde_json::Value::String("ping".to_string())),
                    focused: false,
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        match parse_interaction(&group_dm_slash).unwrap() {
            DiscordCommand::SlashX { req, .. } => assert_eq!(req.group, "dc_gdm_ch9"),
            other => panic!("unexpected {other:?}"),
        }

        let group_dm_btn = DcInteraction {
            id: "gdm2".to_string(),
            kind: 3,
            data: Some(DcInteractionData {
                custom_id: "v:1".to_string(),
                ..Default::default()
            }),
            ..group_dm_slash.clone()
        };
        match parse_interaction(&group_dm_btn).unwrap() {
            DiscordCommand::Button { group, .. } => assert_eq!(group, "dc_gdm_ch9"),
            other => panic!("unexpected {other:?}"),
        }

        let group_dm_ac = DcInteraction {
            id: "gdm3".to_string(),
            kind: 4,
            ..group_dm_slash
        };
        match parse_interaction(&group_dm_ac).unwrap() {
            DiscordCommand::Autocomplete { group, .. } => assert_eq!(group, "dc_gdm_ch9"),
            other => panic!("unexpected {other:?}"),
        }
    }
}
