📖 rachibot Guide

Prefix every command with /x; every example below is copy-paste ready.

[ 10-Second Quick Start ]
• /x/g summarize today's news — Ask a named model (/x <text> uses default /)
• /x/g> continue on that point — Trailing > includes recent conversation memory
• /x/g#vs:c compare these designs — Side-by-side #vs:model PK (add #judge:model to score)
• /x#links https://example.com summarize — Fetch web page / PDF content before AI reply

💡 Send /x help for categories · /x help <category|cmd> for details · /x help full for the full manual · /x help <question> to ask AI

[ 1. AI Chat & DSL Header ]
Message shape: /x[/model][#tag][<N>|>] body (header has zero spaces; body starts after first whitespace)

1.1 Routing & Multi-Model
• /x <body> — Chat with default model (/), e.g. /x how is the weather?
• /x/alias <body> — Use a saved alias, e.g. /x/c write a lock-free queue in Rust
• /x/provider/model <body> — Call an upstream model directly, e.g. /x/gemini/gemini-2.5-pro or /x/deepseek/deepseek-flash explain this
• /x<12> <body> — Load recent N turns (0–42, default 7), e.g. /x/g<15> continue
• /x#tag <body> — Attach a saved prompt or tag route, e.g. /x/g#concise summarize below
• /x#vs:model — Concurrent model showdown (add #judge:model for verdict), e.g. /x/g#vs:c#judge:o compare Rust and Go
• /x#memo — Archive completed output into Memos automatically
• /x# <body> — Bare # + space escape skips built-in commands (e.g. /x# clear)

1.2 Links & Streaming
• Web link reader — Add #links (e.g. /x/g#links) to fetch URLs/PDFs from the message or reply; pair with #cheerio or /x pref cheerio on for clean HTML5 text extraction
• Streaming output — Send Accept: text/event-stream with curl for live SSE events; Telegram and Discord edit messages progressively

1.3 Context & Preferences
• /x clear — Clear conversation memory in this chat
• /x context [on|off|<N>|clear] — Inspect conversation memory (#raw for JSON), toggle auto-context, set turn limit (0–42), or clear memory
• /x lang [zh|en|reset] — Show or switch session language (default zh); one-off override via /x#en or /x#zh
• /x pref [context|cheerio|length|lang|reset] [val] — View or update active preferences (/x pref reset to clear, /x#raw pref for JSON)

[ 2. Config, Ops & Memos ]
• /x set <key> <val> — Set aliases (/g), preset prompts (#tag), or config ($cfg); supports reply-to-message
• /x get <key> / /x history [key] [ver|rollback <ver>] / /x ls [/|#|$|kv] (#all) — Read values, inspect audit history or roll back versions, and browse stored entries ($ values redacted)
• /x del <key> — Delete a stored entry
• /x memo <text> · /xm — Create a Memos note; reply to a Memos link with /x memo or /xm to inspect status/content
• /x links [url] — Extract or preview fetched web links (#raw / #cheerio)
• /x status / /x models / /x usage / /x credits / /x ly — Runtime & SQLite status, models (#gemini / #deepseek / #price / #raw), token stats, and balances (credits supports #deepseek)
• /x logs <env> (#all / #when:<date>) · /x log <index> — Browse S3 match logs and generate presigned download links
• /x ping / /x echo <text> / /x labels / /x tags / /x snapshot — Health check, echo, and request debug JSON

[ 3. Collaboration (Todo · Vote · Quote) ]
• /x todo [#group] [natural language prompt] — Instant board view when empty (#all / #done / #raw); any text, reply, or image goes straight to the LLM assistant to add/complete/edit/split/plan (#preview for dry run; alias: /x td)
• /x vote <topic> | <opt1> | <opt2>... (or multiline) · /x vote <idx> (0 unvote) · /x vote close — Start, vote on, and close polls (#anon, #multi, #force)
• /x quote [add|rm|list|keyword] — Group quote bank (reply with /x quote to save, random draw, search)

[ 4. Market, Weather & Geek Feeds ]
• /x $TICKER / /x watch [add|rm|list|clear] — Live US/CN/HK stocks, indices & crypto ($NVDA, $00700, $600519, $btc) + watchlist (/x w)
• /x fx [amount] <from> [to] <target> — Live currency conversion (e.g. /x 100 usd to jpy)
• /x weather <city> — Current weather & 3-day forecast
• /x news [v2ex|hn|gh] [question] — V2EX / Hacker News / GitHub trending digests or AI synthesis
• /x arxiv <id|url> [question] (#pdf / #card) — arXiv paper summary card or AI paper breakdown
• /x bv <bvid|url> [question] · /x wiki <topic> [| question] · /x xkcd [num] (#random / #image) — Bilibili / Wikipedia / xkcd

[ 5. Developer Utilities ]
• /x calc <expr> · /x cidr <ip/prefix> · /x cron <5-field> — Safe math evaluator (0x/0b/GiB), IPv4/IPv6 CIDR subnetting, and Cron next runs
• /x jwt <token> · /x b64 <e|d> <text> (or b64e / b64d) · /x hash [sha256|sha384|sha512|crc32] · /x uuid [v4|v7] [n] — Encoders & digests
• /x time [city|tz|epoch|now] · /x ip <ip> (#z) · /x resolve <domain> · /x tls <host[:port]> — World clock, IP geo, DNS, and TLS cert checks
• /x gh <owner/repo> · /x pkg <npm|pypi|crate|go> <name> · /x tldr [platform] <cmd> · /x pick / /x roll [XdY+Z] / /x jrrp · 3-digit HTTP codes for http.cat

[ 6. Gaming, Esports & ACG ]
• /x hoyo [game] [category] [days] (#bp / #banner / #all / #raw) — HoYoverse event, BP, and banner countdowns (/x mhy)
• /7s <card> / /card <card> · /x decks (/xd) · /x rooms (/xr) · /x guyu (/x gy) · /x pv [force|info] — Genius Invokation TCG card render, decks, rooms, latest PR, and PioVision assets
• /x steam <game|AppID|url> · /x free · /x bgm <keyword> — Steam pricing/reviews/players, Epic free games, and Bangumi lookup
• /x match [lol|cs|val] [date] · /x lol [filter] [date] (#gaming/#last/#news/#detail) · /x lolm / /x csm / /x valm — Esports schedules & AI match breakdown
