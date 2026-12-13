//! Pure zero-I/O parser turning Discord messages and interactions into [`DiscordCommand`] ADTs.

use rb_core::dsl::peek_raw_header_locale;
use rb_core::i18n::Locale;
use rb_core::{Request, Surface};

use crate::edge::discord::types::{DcAttachment, DcInteraction, DcMember, DcMessage, DcUser};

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
        is_chs: bool,
        query: String,
        locale: Locale,
    },
    SlashX {
        interaction_id: String,
        token: String,
        req: Request,
    },
    SlashCard {
        interaction_id: String,
        token: String,
        is_chs: bool,
        query: String,
        locale: Locale,
    },
    Button {
        interaction_id: String,
        token: String,
        channel_id: String,
        guild_id: Option<String>,
        user_id: String,
        user_name: String,
        custom_id: String,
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

pub(crate) fn channel_group(guild_id: Option<&str>, channel_id: &str) -> String {
    if guild_id.is_some() {
        format!("dc_{channel_id}")
    } else {
        String::new()
    }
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
        Some(idx) => (&rest[..idx], rest[idx..].trim_start()),
        None => (rest, ""),
    };
    if cmd.is_empty() {
        return None;
    }
    if cmd.eq_ignore_ascii_case("x") {
        return Some(tail.to_string());
    }
    if cmd.len() >= 2
        && matches!(cmd.as_bytes()[0], b'x' | b'X')
        && matches!(cmd.as_bytes()[1], b'/' | b'#' | b'>' | b'<' | b'$' | b'\\')
    {
        let mut forwarded = cmd[1..].to_string();
        if !tail.is_empty() {
            forwarded.push(' ');
            forwarded.push_str(tail);
        }
        return Some(forwarded);
    }
    if cmd.len() > 1 && matches!(cmd.as_bytes()[0], b'x' | b'X') {
        let sub = &cmd[1..];
        if crate::skills::is_known_command(sub) {
            let mut forwarded = sub.to_ascii_lowercase();
            if !tail.is_empty() {
                forwarded.push(' ');
                forwarded.push_str(tail);
            }
            return Some(forwarded);
        }
    }
    None
}

fn build_msg_x(msg: &DcMessage, forwarded: String) -> DiscordCommand {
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
            ..Default::default()
        },
        attachment,
    }
}

/// Parses a `MESSAGE_CREATE` payload into a [`DiscordCommand`], if targeted at this bot.
pub fn parse_message(msg: &DcMessage, bot_user_id: &str) -> Option<DiscordCommand> {
    if msg.author.bot || (!bot_user_id.is_empty() && msg.author.id == bot_user_id) {
        return None;
    }

    let trimmed = msg.content.trim();
    if let Some(after_slash) = trimmed.strip_prefix('/') {
        let (cmd, tail) = match after_slash.find(char::is_whitespace) {
            Some(idx) => (&after_slash[..idx], after_slash[idx..].trim_start()),
            None => (after_slash, ""),
        };
        if cmd == "7s" || cmd.eq_ignore_ascii_case("card") {
            let query = tail.trim();
            let default_loc = if cmd == "7s" { Locale::Zh } else { Locale::En };
            let locale = peek_raw_header_locale(query).unwrap_or(default_loc);
            return Some(DiscordCommand::MessageCard {
                channel_id: msg.channel_id.clone(),
                message_id: msg.id.clone(),
                is_chs: cmd == "7s",
                query: query.to_string(),
                locale,
            });
        }
        if let Some(forwarded) = parse_slash_command_text(trimmed) {
            return Some(build_msg_x(msg, forwarded));
        }
    }

    if let Some(after_mention) = strip_bot_mention(trimmed, bot_user_id) {
        let forwarded =
            parse_slash_command_text(after_mention).unwrap_or_else(|| after_mention.to_string());
        return Some(build_msg_x(msg, forwarded));
    }

    if msg.guild_id.is_none() && (!trimmed.is_empty() || pick_attachment(msg).is_some()) {
        let forwarded = parse_slash_command_text(trimmed).unwrap_or_else(|| trimmed.to_string());
        return Some(build_msg_x(msg, forwarded));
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
        // Application Command (Slash Command)
        2 => {
            let cmd = data.name.to_ascii_lowercase();
            if cmd == "7s" || cmd == "card" {
                let query = option_string(inter, "query");
                let default_loc = if cmd == "7s" { Locale::Zh } else { Locale::En };
                let locale = peek_raw_header_locale(&query).unwrap_or(default_loc);
                return Some(DiscordCommand::SlashCard {
                    interaction_id: inter.id.clone(),
                    token: inter.token.clone(),
                    is_chs: cmd == "7s",
                    query,
                    locale,
                });
            }
            let arg = match cmd.as_str() {
                "x" => option_string(inter, "input"),
                "help" => {
                    let topic = option_string(inter, "topic");
                    if topic.is_empty() {
                        "help".to_string()
                    } else {
                        format!("help {topic}")
                    }
                }
                "todo" | "vote" => {
                    let input = option_string(inter, "input");
                    if input.is_empty() {
                        cmd
                    } else {
                        format!("{cmd} {input}")
                    }
                }
                other => {
                    let input = option_string(inter, "input");
                    if input.is_empty() {
                        other.to_string()
                    } else {
                        format!("{other} {input}")
                    }
                }
            };
            Some(DiscordCommand::SlashX {
                interaction_id: inter.id.clone(),
                token: inter.token.clone(),
                req: Request {
                    qq: user_qq(&actor.id),
                    user_name: actor_name,
                    group: channel_group(inter.guild_id.as_deref(), channel_id),
                    surface: Surface::Discord,
                    msg: arg,
                    ..Default::default()
                },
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
                channel_id: channel_id.to_string(),
                guild_id: inter.guild_id.clone(),
                user_id: actor.id.clone(),
                user_name: actor_name,
                custom_id: data.custom_id.clone(),
            })
        }
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::edge::discord::types::{DcCommandOption, DcInteractionData};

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
}
