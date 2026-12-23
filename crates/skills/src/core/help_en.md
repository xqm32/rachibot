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
• /x lang [zh|en|reset] — Show or switch session language (default zh; en on Discord); one-off override via /x#en or /x#zh
• /x pref [context|cheerio|length|lang|reset] [val] — View or update active preferences (/x pref reset to clear, /x#raw pref for JSON)
