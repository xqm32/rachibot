📖 rachibot Quick Guide

In Telegram groups, prefix commands with /x (e.g. /xhelp, /x/g hello, /xlang en). In Telegram DMs you can send /... or commands directly; on QQ send commands directly.

[ 5 Commands in 10 Seconds ]
• /g summarize today's news — Ask a specific model (default route omits /g)
• /g> continue from earlier — Prefix body with > to attach memory context
• /g#vs:c compare these designs — Side-by-side model PK (add #judge:model to score)
• todo add buy milk — Add a personal todo (supports #p1/#due:YYYY-MM-DD)
• weather Tokyo — Live weather and 3-day forecast

💡 Send help for a visual cheat-sheet image (help fresh to regenerate), help text for this manual, or /g help <question> to ask AI how a feature works.

[ 1. AI Chat & Message Syntax ]
Header format: [/model][#tag][>] body (no whitespace inside header; everything after the first space is the message body)

1.1 Routing, Fallbacks & Multi-Model
• <body> — Chat using the default alias (/), e.g. Explain Go interfaces
• /alias <body> — Route to a saved alias, e.g. /c Write a lock-free ring buffer
• /provider/model <body> — Call a provider/model directly, e.g. /gemini/gemini-2.5-pro Review this
• /a/b <body> — Try a first, fall back to b on error, e.g. /c/g Debug this trace
• >12 <body> — Attach the last N turns (0-42, default 7), e.g. /g>15 Continue
• #tag <body> — Apply saved prompt or tag route, e.g. /g#en Summarize this article
• #vs:model — Run multiple models in parallel (optional #judge:model), e.g. /g#vs:c#judge:o Rust vs Go
• #memo — Archive the generated response to Memos, e.g. /g#memo Travel checklist
• \body — Backslash escape skips built-in commands and sends verbatim to AI (e.g. \clear)

1.2 Vision, Image Gen, PDF & Web Links
• Image generation — Target an image model (/nb draw a red panda), or tune with #search, #ratio:16:9, #size:2K, #bg:transparent
• Web link reader — Enable link extraction with enable cheerio or #cheerio when URLs appear
• Hybrid Lookup / AI Analysis — arxiv <id|query>, bv <BV-id>, and wiki <title> return quick summaries; prefix with /model (e.g. /g arxiv ...) to have AI analyze full content

1.3 Context & Language Preferences
• clear — Clear conversation memory in this chat
• context — Inspect conversation memory summary (#raw for JSON)
• lang [zh|en|reset] — Show or switch session language (default zh); override once via #en or #zh
• enable / disable <context|cheerio> — Toggle auto memory or web link fetching
• features — Inspect active session preferences (#reset to clear)

[ 2. Todos & Group Collaboration ]
• todo / td — Personal todos; prefix subcommand with group for shared group board (e.g. todo group)
• todo add <title> — Add an item (supports #p1/#p2/#p3 #due:YYYY-MM-DD)
• todo done / undone / rm <id...> — Complete, reopen, or delete; bare todo done lists completed items
• todo prio / due — Set priority (high/med/low/none) or due date (YYYY-MM-DD/clear)
• todo ai / plan / split / extract / review — AI-assisted task planning, splitting, extraction, and review
• vote <topic> | <opt1> | <opt2> — Start a poll; reply vote <N> or tap buttons, vote close to end
• quote — Group quote wall: random quote, quote add <text> (or reply), quote list / rm <id>
• memo <text> — Create a standalone Memos note or reply to a Memos URL to track progress

[ 3. Markets, Feeds & Daily Tools ]
• $TICKER — Live US/HK/CN equities and crypto prices (e.g. $NVDA $00700 $600519 $btc, max 12)
• watch [add|rm|list|clear] — Shared ticker watchlist
• <amount> <cur> [to <cur>] — Live FX & crypto conversion (e.g. 100 usd to jpy)
• weather <city> — Live conditions, feels-like temp, and 3-day forecast
• time [city|zone|epoch|RFC3339] — World clocks, local timezones, and epoch conversions
• news [v2ex|hn|gh] [prompt] — Hot feeds; add /model + prompt for an AI digest (e.g. news hn, /g news hn focus AI)
• gh <owner/repo> — GitHub repository stars, primary language, license, and latest update
• calc <expr> — Arbitrary math expressions (e.g. calc (2^10 + 15) / 3)
• pick / roll / jrrp — Random choice, RPG dice roller (roll 2d20), daily luck score

[ 4. Gaming, Anime & Maintenance ]
• hoyo / mhy — HoYoverse event countdown calendar
• /7s [card] / card [card] — Genius Invokation TCG card fuzzy search & rendered image card
• decks · rooms — Featured Genius Invokation TCG deck codes · active room monitor
• free · steam <game|AppID> · bgm [query] — Weekly Epic freebies, Steam live discount & player count, anime schedule
• match [lol|cs|val] [date|team] — Esports schedules; add /model + team (e.g. /g match T1) for LOL AI analysis
• set / get / get history — Read/write aliases (set /g ...), prompts (set #tag ...), and audit history
• list models / usage / credits / ly — List available models (#price/#gemini), token stats, and balances
• logs [N] / log <id> — Inspect recent request audit logs and detailed entries
• migrate [dry|cleanup] — Inspect or execute Redis v1 to v2 migration
