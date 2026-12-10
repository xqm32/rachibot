📖 rachibot Quick Guide

Every command starts with /x — all examples below are ready to copy and paste.

[ 5 Commands in 10 Seconds ]
• /x/g summarize today's news — Ask a specific model (or /x <message> for the default route)
• /x/g> continue from earlier — Prefix body with > to attach memory context
• /x/g#vs:c compare these designs — Side-by-side model PK (add #judge:model to score)
• /x todo add buy milk — Add a personal todo (supports #p1/#due:YYYY-MM-DD)
• /x weather Tokyo — Live weather and 3-day forecast

💡 Send /x help for this guide, or /x help <question> / /x/g help <question> to ask AI how a feature works.

[ 1. AI Chat & Message Syntax ]
Header format: /x[/model][#tag][>] body (no whitespace inside header; everything after the first space is the message body)

1.1 Routing, Fallbacks & Multi-Model
• /x <body> — Chat using the default alias (/), e.g. /x Explain Go interfaces
• /x/alias <body> — Route to a saved alias, e.g. /x/c Write a lock-free ring buffer
• /x/provider/model <body> — Call a provider/model directly, e.g. /x/gemini/gemini-2.5-pro Review this
• /x/a/b <body> — Try a first, fall back to b on error, e.g. /x/c/g Debug this trace
• /x>12 <body> — Attach the last N turns (0-42, default 7), e.g. /x/g>15 Continue
• /x#tag <body> — Apply saved prompt or tag route, e.g. /x/g#en Summarize this article
• /x#vs:model — Run multiple models in parallel (optional #judge:model), e.g. /x/g#vs:c#judge:o Rust vs Go
• /x#memo — Archive the generated response to Memos, e.g. /x/g#memo Travel checklist
• /x\body — Backslash escape skips built-in commands and sends verbatim to AI (e.g. /x\clear)

1.2 Vision, Image Gen, PDF & Web Links
• Image generation — Target an image model (/x/nb draw a red panda), or tune with #search, #ratio:16:9, #size:2K, #bg:transparent
• Web link reader — Enable link extraction with /x enable cheerio or #cheerio when URLs appear
• Hybrid Lookup / AI Analysis — /x arxiv <id|query>, /x bv <BV-id>, and /x wiki <title> return quick summaries; prefix with /model (e.g. /x/g arxiv ...) to have AI analyze full content

1.3 Context & Language Preferences
• /x clear — Clear conversation memory in this chat
• /x context — Inspect conversation memory summary (#raw for JSON)
• /x lang [zh|en|reset] — Show or switch session language (default zh); override once via /x#en or /x#zh
• /x enable / /x disable <context|cheerio> — Toggle auto memory or web link fetching
• /x features — Inspect active session preferences (#reset to clear)

[ 2. Todos & Group Collaboration ]
• /x todo / /x td — Personal todos; prefix subcommand with group for shared group board (e.g. /x todo group)
• /x todo add <title> — Add an item (supports #p1/#p2/#p3 #due:YYYY-MM-DD)
• /x todo done / undone / rm <id...> — Complete, reopen, or delete; /x todo done lists completed items
• /x todo prio / due — Set priority (high/med/low/none) or due date (YYYY-MM-DD/clear)
• /x todo ai / plan / split / extract / review — AI-assisted task planning, splitting, extraction, and review
• /x vote <topic> | <opt1> | <opt2> — Start a poll; send /x vote <N> to vote, /x vote close to end
• /x quote — Group quote wall: /x quote random · /x quote add <text> (or reply) · /x quote list / rm <id>
• /x memo <text> — Create a standalone Memos note or reply to a Memos URL to track progress

[ 3. Markets, Feeds, Network & Daily Tools ]
• /x$TICKER — Live US/HK/CN equities and crypto prices (e.g. /x$NVDA /x$00700 /x$600519 /x$btc, max 12)
• /x watch [add|rm|list|clear] — Shared ticker watchlist
• /x <amount> <cur> [to <cur>] — Live FX & crypto conversion (e.g. /x 100 usd to jpy)
• /x weather <city> — Live conditions, feels-like temp, and 3-day forecast
• /x time [city|zone|epoch|RFC3339] — World clocks, local timezones, and epoch conversions
• /x ip <IP> / /x resolve <domain|URL> — IP geolocation (add #z for CN DB) and DNS lookup (add #raw for JSON)
• /x news [v2ex|hn|gh] [prompt] — Hot feeds; add /model + prompt for an AI digest (e.g. /x news hn, /x/g news hn focus AI)
• /x gh <owner/repo> — GitHub repository stars, primary language, license, and latest update
• /x calc <expr> — Arbitrary math expressions (e.g. /x calc (2^10 + 15) / 3)
• /x pick / /x roll / /x jrrp — Random choice (/x pick ramen pizza), RPG dice roller (/x roll 2d20), daily luck score

[ 4. Gaming, Anime & Maintenance ]
• /x hoyo / /x mhy — HoYoverse event countdown calendar
• /7s [card] / /card [card] — Genius Invokation TCG card fuzzy search & rendered image card
• /x decks · /x rooms — Featured Genius Invokation TCG deck codes · active room monitor
• /x free · /x steam <game|AppID> · /x bgm [query] — Weekly Epic freebies, Steam live discount & player count, anime schedule
• /x match [lol|cs|val] [date|team] — Esports schedules; add /model + team (e.g. /x/g match T1) for LOL AI analysis
• /x set / /x get / /x get history — Read/write aliases (/x set /g ...), prompts (/x set #tag ...), and audit history
• /x list models / /x usage / /x credits / /x ly — List available models (#price/#gemini), token stats, and balances
• /x logs [N] / /x log <id> — Inspect recent request audit logs and detailed entries
• /x migrate [dry|cleanup] — Inspect or execute Redis v1 to v2 migration
