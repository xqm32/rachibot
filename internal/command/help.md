# rachibot Command & Syntax Reference

## Syntax
- `/<name|provider/model>` — route to a Redis alias or provider model:
  - `gemini/<model>[$variant]` — Google AI Studio (search, URL context, code execution enabled)
  - `opencode/<provider>/<model>[/<variant>]` — OpenCode v2 server session
  - `agent/<model>[@provider][$variant]` — OpenRouter with server tools (`web_search`, `web_fetch`, `datetime`)
  - `jev/<model>` — OpenRouter Alpha Decisions (requires `#tag` YAML questions)
  - `<model>[@provider][$variant]` — OpenRouter chat completions
- `#<tag>` / `#<key>:<val>` — attach system instruction (`key:#<tag>`) or label options; bare `#` escapes command matching
- `> [msg]` — enable context with default/saved length (`feature:length`, default 7)
- `<N> [msg]` — enable context with length `N` (0..42)

## Built-in Commands
- `ping`, `snapshot`, `tags`, `labels`, `name`, `chain`, `usage`, `credits`
- `set <key> <value>` (or reply), `get <key>`, `get history <key>`, `echo <msg>`
- `enable <feature>`, `disable <feature>`, `features` (`#reset`, `#raw`)
- `context`, `clear`
- `logs <env>` (`#all`, `#when:<date>`), `log <index>`
- `memo <msg>`, `m` (`#now` on memo URL)
- `compile <source>` (`#compiler:<id>`, `#args:<arg>`, `#raw`)
- `rooms` / `r`, `guyu` / `gy`, `3-digit` HTTP cat, `.ip <addr>` (`#z`), `.resolve <host>`
- `list models [filter]` (`#price`, `#raw`, `#gemini`)
- `lol [filter] [start] [end]` (`#gaming`, `#last`, `#news`, `#detail`), `lolm|csm|valm [start] [end]` (`#grade`)
- `来点儿牌组` / `来点牌组` / `牌组` / `decks` / `d`
- `💰💰` / `ly` / `yy` (Alibaba Cloud balance)
- `hacker news [prompt]`, `github trending`, `xkcd [comic]` (`#random`, `#image`), `ask` (reply), `help [prompt]`
- `#links` (`#raw`, `#cheerio`) — fetch and attach URLs from message/reply
