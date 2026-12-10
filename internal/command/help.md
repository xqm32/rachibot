# rachibot Command & Syntax Reference

## Syntax
> Front-end Telegram / chat bot triggers strip a leading `/x` prefix (e.g. `/xhoyo`, `/xset ...`, `/x/g 你好`).
- `/<name|provider/model>[#<tag>[:<val>]...][> | <N>] [msg]` — single whitespace-free header before the first space; everything after is the message verbatim:
  - `gemini/<model>[$variant]` — Google AI Studio (search, URL context, code execution enabled)
  - `opencode/<provider>/<model>[$variant]` — OpenCode v2 server session (legacy `/<variant>` also supported)
  - `agent/<model>[@provider][$variant]` — OpenRouter with server tools (`web_search`, `web_fetch`, `datetime`)
  - `jev/<model>` — OpenRouter Alpha Decisions (requires `#tag` YAML questions)
  - `<model>[@provider][$variant]` — OpenRouter chat completions
- `#<tag>` / `#<key>:<val>` — attach system instruction (`key:#<tag>`) or label options (`#k:v` is options-only); bare `#` (or `/g#`) escapes command matching
- `>` / `<N>` (at header tail, e.g. `> msg`, `/g> msg`, `/g<12> msg`) — enable context (`0..42`, default `7`); `<N>` persists the new default length

## Built-in Commands
- `ping`, `snapshot`, `tags`, `labels`, `name`, `chain`, `usage`, `credits`
- `set <key> [value]` (or reply), `get [key]` (or reply), `get history [key]` (or reply), `echo <msg>`
- `enable <feature>`, `disable <feature>`, `features` (`#reset`, `#raw`)
- `context`, `clear`
- `logs <env>` (`#all`, `#when:<date>`), `log <index>`
- `memo [msg]` (or reply), `m` (`#now` on memo URL)
- `compile <source>` (`#compiler:<id>`, `#args:<arg>`, `#raw`)
- `rooms` / `r`, `guyu` / `gy`, `3-digit` HTTP cat, `.ip <addr>` (`#z`), `.resolve <host>`
- `list models [filter]` (`#price`, `#raw`, `#gemini`)
- `lol [filter] [start] [end]` (`#gaming`, `#last`, `#news`, `#detail`), `lolm|csm|valm [start] [end]` (`#grade`)
- `来点儿牌组` / `来点牌组` / `牌组` / `decks` / `d`
- `💰💰` / `ly` / `yy` (Alibaba Cloud balance)
- `$<ticker>...` (US / A-share / HK / index / crypto quotes, e.g. `$NVDA $600519 $00700 $btc`; also enriches `/model` prompts)
- `[fx] [amount] <from> [to <cur>]` (currency conversion, e.g. `100 usd`, `5000 jpy to cny`, `fx eur`)
- `weather <city>` / `天气 <city>`, `ts [epoch|datetime|now]`, `time [city|tz]`, `roll [NdM+K]`, `pick <items|key>`
- `gh <owner/repo>`, `arxiv <id|url>` (`#card`, `#pdf` with `/model`), `tldr <cmd>`
- `steam <game|appid>`, `jrrp` / `今日人品`, `jwt <token>` (local decode)
- `bv <BV...|url>` (Bilibili card, or enricher with `/model`), `free` / `喜加一` (Epic free games), `hoyo|mhy|米哈游日历 [ys|sr|zzz|hyg|bh3] [bp|banner|ver|event] [Nd]` (`#all`, `#bp`, `#banner`, `#days:N`, `#raw`), `bgm <keyword>` (Bangumi ACG ratings), `wiki <title>` (`#zh`/`#en`, card or enricher with `/model`)
- `watch` / `w` (`add|rm|list|clear`), `vote` (`<topic>|<opt1>|<opt2>` / `<num>` / `close`), `quote` (`add|list|<keyword>`)
- `todo` / `td` / `待办` (`[add|done|undone|edit|prio|due|rm|clear|all]` / `ai|extract|split|plan|review|ask` / `model [<alias|provider/model>|reset]`, tags: `#group`, `#preview`, `#global`, `#p1..#p3`, `#due:<date>`)
- `tls|cert <domain>`, `pkg <npm|pypi|crate|go> <name>`, `calc <expr>`, `cidr|subnet <ip/mask>`, `cron <5-field>`, `b64e`/`b64d`, `hash [sha256|sha384|sha512|crc32]`, `uuid [v4|v7] [1..10]`
- `#vs:<alias>`, `#debate:<alias>` (`#rounds:1..3`), `#pipe:<alias>`, (`#judge:<alias>`) with `/model` — multi-model PK arena, debate, and sequential pipeline
- `hacker news [prompt]`, `v2ex [prompt]`, `github trending`, `xkcd [comic]` (`#random`, `#image`), `ask` (reply), `help [style|topic]` (default Nano Banana 3 visual card; `help text` / `help raw` / `#text` for plain text; supports `#ratio:` / `#size:`)
- `#links` (`#raw`, `#cheerio`) — fetch and attach URLs from message/reply
