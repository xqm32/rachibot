# rachibot 命令速查

## 核心语法
> Telegram 触发可省去或前缀 `/x`（如 `/xhoyo`、`/xset ...`、`/x/g 你好`）。
- `/<模型或别名>[#<tag>[:<val>]...][> | <N>] [消息]` — 首个空白前为 Header，之后皆为正文：
  - `gemini/<model>[$variant]` — Google AI Studio（默认开启搜索/URL/代码执行）
  - `opencode/<provider>/<model>[$variant]` — OpenCode v2 会话（兼容 `/<variant>`）
  - `agent/<model>[@provider][$variant]` — OpenRouter 服务端工具（`web_search`/`web_fetch`/`datetime`）
  - `jev/<model>` — Alpha Decisions（需 `#tag` 指定 YAML 规则）
  - `<model>[@provider][$variant]` — OpenRouter 对话模型
- `#<tag>` / `#<key>:<val>` — 附加系统提示词（`key:#<tag>`）或参数；单独 `#` 或 `/g#` 转义命令匹配
- `>` / `<N>` — 启用上下文（`0..42`，默认 `7`）；`<N>` 会持久化默认长度

## AI 对话与多模型
- `ping` · `snapshot` · `tags` · `labels` · `name` · `chain` · `usage` · `credits`
- `set <key> [value]` / `get [key]` / `get history [key]`（支持回复消息）· `echo <msg>`
- `enable <feature>` · `disable <feature>` · `features`（`#reset` `#raw`）· `list models [filter]`（`#price` `#raw` `#gemini`）
- `context` · `clear` · `logs <env>`（`#all` `#when:<date>`）· `log <index>`
- `memo [msg]`（可回复）· `m`（回复 Memo 链接配 `#now`）· `ask`（回复提问）· `#links`（`#raw` `#cheerio`）
- `#vs:<alias>` · `#debate:<alias>`（`#rounds:1..3`）· `#pipe:<alias>` · `#judge:<alias>`（配合 `/model`）

## 智能待办与群工具
- `todo` / `td` / `待办`：`add|done|undone|edit|prio|due|rm|clear|all` · `ai|extract|split|plan|review|ask` · `model [<模型>|reset]`（标签 `#group` `#preview` `#global` `#p1..#p3` `#due:<date>`）
- `watch` / `w`（`add|rm|list|clear`）· `vote`（`<主题>|<选项1>|<选项2>` / `<序号>` / `close`）· `quote`（`add|list|<关键词>`）

## 行情与日常查询
- `$<ticker>...` — 美股 / A 股 / 港股 / 指数 / 加密货币（如 `$NVDA $600519 $00700 $btc`，亦可自动增强 `/model`）
- `[fx] [amount] <from> [to <cur>]`（如 `100 usd`、`5000 jpy to cny`、`fx eur`）· `💰💰` / `ly` / `yy`（阿里云余额）
- `weather <city>` / `天气 <city>` · `ts [epoch|datetime|now]` · `time [city|tz]` · `roll [NdM+K]` · `pick <items|key>` · `jrrp` / `今日人品`

## 游戏与 ACG
- `hoyo` / `mhy` / `米哈游日历 [ys|sr|zzz|hyg|bh3] [bp|banner|ver|event] [Nd]`（`#all` `#bp` `#banner` `#days:N` `#raw`）
- `/7s <卡牌>` · `/card <card>` · `来点儿牌组` / `牌组` / `decks` / `d`
- `free` / `喜加一`（Epic）· `steam <game|appid>` · `bgm <keyword>` · `bv <BV...|url>` · `wiki <title>`（`#zh`/`#en`）
- `lol [filter] [start] [end]`（`#gaming` `#last` `#news` `#detail`）· `lolm|csm|valm [start] [end]`（`#grade`）· `rooms`/`r` · `guyu`/`gy` · `xkcd [comic]`（`#random` `#image`）· `hacker news` · `v2ex` · `github trending`

## 极客与开发工具
- `gh <owner/repo>` · `arxiv <id|url>`（`#card` `#pdf`）· `tldr <cmd>` · `compile <source>`（`#compiler:<id>` `#args:<arg>` `#raw`）
- `pkg <npm|pypi|crate|go> <name>` · `tls|cert <domain>` · `calc <expr>` · `cidr|subnet <ip/mask>` · `cron <5-field>`
- `jwt <token>` · `b64e` / `b64d` · `hash [sha256|sha384|sha512|crc32]` · `uuid [v4|v7] [1..10]` · `.ip <addr>`（`#z`）· `.resolve <host>` · 三位 HTTP 状态猫图

## 帮助模式
- `help [风格/主题]`（默认 Nano Banana 3 速查图，可配 `#ratio:16:9` `#size:4K`）· `help text` / `#text help`（直出文字版）· `/<模型> help <问题>`（文字问答）
