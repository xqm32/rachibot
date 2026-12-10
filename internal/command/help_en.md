📖 rachibot Quick Guide

Every command starts with /x — all examples below are ready to copy and paste.

[ 5 Commands in 10 Seconds ]
• /x/g summarize today's news — Ask a specific model (or /x <message> for the default route)
• /x/g> continue from earlier — Prefix body with > to attach memory context
• /x/g#vs:c compare these designs — Side-by-side model PK (add #judge:model to score)
• /x#p1#due:2026-12-20 todo add pay rent — Add a high-priority todo with a due date (or /x todo add buy milk)
• /x weather Tokyo — Live weather and 3-day forecast

💡 Send /x help for this guide, or /x help <question> / /x/g help <question> to ask AI how a feature works.

[ 1. AI Chat & Message Syntax ]
Header format: /x[/model][#tag][<N>|>] body (no whitespace inside header; everything after the first space is the message body)

1.1 Routing, Fallbacks & Multi-Model
• /x <body> — Chat using the default alias (/), e.g. /x Explain Go interfaces
• /x/alias <body> — Route to a saved alias, e.g. /x/c Write a lock-free ring buffer
• /x/provider/model <body> — Call a provider/model directly, e.g. /x/gemini/gemini-2.5-pro Review this
• Alias chains & inspect — Aliases can chain (e.g. /x set /a /b, up to 42 hops); send /x/a chain to inspect the resolution path
• /x<12> <body> — Attach the last N turns (0-42, default 7), e.g. /x/g<15> Continue
• /x#tag <body> — Apply saved prompt or tag route, e.g. /x/g#en Summarize this article
• /x#vs:model — Run multiple models in parallel (optional #judge:model), e.g. /x/g#vs:c#judge:o Rust vs Go
• /x#memo — Archive the generated response to Memos, e.g. /x/g#memo Travel checklist
• /x# <body> — Bare # + space escape skips built-in commands and sends verbatim to AI (e.g. /x# clear, /x/g# clear)

1.2 Vision, Image Gen, PDF & Web Links
• Image generation — Target an image model (/x/nb draw a red panda), or tune with #search, #ratio:16:9, #size:2K, #bg:transparent
• Web link reader — Add #links (e.g. /x/g#links) to fetch URLs/PDFs in the message or reply; pair with #cheerio or /x enable cheerio for clean text extraction
• Hybrid Lookup / AI Analysis — /x arxiv <ID|URL> (use /x#pdf arxiv <ID> to attach PDF), /x bv <BV-id|URL>, and /x wiki <title> return summaries & metadata; prefix with /model (e.g. /x/g arxiv ...) for AI analysis
• XKCD Comics — /x xkcd [id] [question] (or /x#random xkcd [question]) attaches the comic image for AI explanation (/x#image xkcd returns raw URL)

1.3 Context & Language Preferences
• /x clear — Clear conversation memory in this chat
• /x context — Inspect conversation memory summary (/x#raw context for JSON)
• /x lang [zh|en|reset] — Show or switch session language (default zh); override once via /x#en or /x#zh
• /x enable / /x disable <context|cheerio> — Toggle auto memory or web link fetching
• /x features — Inspect active session preferences (/x#reset features to clear, /x#raw features for JSON)

[ 2. Todos & Group Collaboration ]
• /x todo / /x td — Personal todos; use /x todo group or /x#group todo for shared group board
• /x todo add <title> — Add an item (header tags: /x#p1#due:2026-12-20 todo add <title>; supports #p1/#p2/#p3)
• /x todo done / undone / rm / clear [all] — Complete, reopen, delete, or clear done items; /x todo done or /x todo all lists items
• /x todo edit / prio / due — Edit title (edit <id> <text>), priority (high/med/low/none), or due date (YYYY-MM-DD/clear)
• /x todo ai / plan / split / extract / review / ask — AI planning, splitting, extraction, review & Q&A (configure via /x set /todo; falls back to /)
• /x vote <topic> | <opt1> | <opt2> — Start a poll; send /x vote <N> to vote, /x vote close to end
• /x quote — Group quote wall: /x quote / /x quote random · /x quote add <text> (or reply) · /x quote list / rm <id>
• /x memo <text> · /xm — Create a Memos note; reply to a Memos link with /xm (or /x#now m to fetch now) to track progress

[ 3. Markets, Feeds, Network & Daily Tools ]
• /x$TICKER — Live US/HK/CN equities and crypto prices (e.g. /x$NVDA $00700 $600519 $btc, max 12)
• /x watch [add|rm|list|clear] (or /xw) — Personal ticker watchlist
• /x <amount> <cur> [to <cur>] — Live FX conversion (e.g. /x 100 usd to jpy)
• /x weather <city> — Live conditions, feels-like temp, and 3-day forecast
• /x time [city|zone|epoch|RFC3339] — World clocks, local timezones, and epoch conversions
• /x ip <IP> / /x resolve <domain|URL> — IP geolocation (/x#z ip <IP> for CN DB) and DNS lookup (/x#raw resolve <domain> for JSON)
• /x news [v2ex|hn|gh] [prompt] — Hot feeds; add /model + prompt for an AI digest (e.g. /x news hn, /x/g news hn focus AI)
• /x gh <owner/repo> — GitHub repository stars, primary language, license, and latest update
• /x calc <expr> · /x cidr <prefix> · /x cron <expr> — Math evaluator, CIDR subnet calculator & next 5 cron runs
• /x jwt / /x b64e / /x b64d / /x hash / /x uuid — JWT inspector, Base64, digests (#sha256/#sha512/#crc32) & UUID v4/v7
• /x tls <host> / /x pkg <npm|pypi|crate|go> <name> / /x tldr <cmd> / /x 404 — TLS cert, package metadata, tldr & http.cat
• /x pick / /x roll / /x jrrp — Random choice (/x pick ramen pizza), RPG dice roller (/x roll 2d20), daily luck score
• /x ping / /x echo <text> — Connectivity check (pong) and echo (supports /x#ref echo, /x#image echo)
• /x tags / /x labels / /x snapshot — Inspect parsed tag keys, tag values, and request snapshot JSON

[ 4. Gaming, Anime & Maintenance ]
• /x hoyo / /x mhy — HoYoverse event countdown calendar
• /7s [card] / /card [card] — Genius Invokation TCG card fuzzy search & rendered image card
• /x decks (/xd) · /x rooms (/xr) · /x guyu (/x gy) — Featured Genius Invokation TCG deck codes · active room monitor · latest Guyu PR
• /x free · /x steam <game|AppID> · /x bgm <query> — Weekly Epic freebies, Steam live discount & player count, Bangumi search
• /x match [lol|cs|val] [date|team] (or lolm/csm/valm) — Esports schedules; add /model + team (/x/g match T1 or /x/g lol T1) for LOL AI analysis
• /x set / /x get / /x get history — Read/write aliases (/x set /g ...), prompts (/x set #tag ...), and audit history
• /x list models / /x usage / /x credits / /x ly (or /x yy / /x 💰💰) — List available models (/x#price list models, /x#gemini list models), token stats, and balances
• /x logs <env> / /x log <id> — List recent match logs (e.g. /x#all logs <env>, /x#when:<date> logs <env>) and get a download link
