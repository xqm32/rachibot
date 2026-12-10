# rachibot Quick Guide

> In Telegram groups, prefix commands with `/x` (e.g. `/xhelp`, `/x/g hello`, `/xlang en`). In Telegram DMs you can send `/...` or commands directly; on QQ send commands directly.

---

## 5 Commands in 10 Seconds

```
/g summarize today's news            Ask a specific model (default route omits /g)
/g> continue from earlier            Prefix body with > to attach memory context
/g#vs:c compare these two designs    Run models side-by-side (add #judge:model to score)
todo add buy milk                    Add a personal todo (supports #p1/#due:YYYY-MM-DD)
weather Tokyo                        Live weather and 3-day forecast
```

> Send `help` for a visual cheat-sheet image (`help fresh` to regenerate), `help text` for the full text manual, or `/g help <question>` to ask AI how a feature works.

---

## 1. AI Chat & DSL Grammar

Format: `[/model][#tag][>] [body]` (no whitespace inside header; everything after the first whitespace is the message body).

### 1.1 Routing, Fallbacks & Context

| Syntax | Meaning | Example |
| :--- | :--- | :--- |
| `<body>` | Chat using the default alias (`/`) | `Explain Go interfaces` |
| `/alias <body>` | Route to a saved model alias | `/c Write a lock-free ring buffer` |
| `/provider/model` | Call a provider and model ID directly | `/gemini/gemini-2.5-pro Review this` |
| `/a/b <body>` | Try `a` first, fall back to `b` | `/c/g Debug this stack trace` |
| `>12 <body>` | Attach the last N turns (`0–42`, default `7`) | `/g>15 Continue` |
| `#tag <body>` | Apply saved system prompt or tag route | `/g#en Summarize this article` |
| `#vs:model` | Parallel comparison across models (optional `#judge:model`) | `/g#vs:c#judge:o Rust vs Go` |
| `#memo` | Archive the response to Memos once generated | `/g#memo Pack list for Japan` |

> Prefix a message with `\` (e.g. `\clear`) to escape built-in short-circuits and forward it verbatim to AI.

### 1.2 Images, Links & Research

* **Image generation**: target an image model (`/nb draw a red panda`) or tune with `#search`, `#ratio:16:9`, `#size:2K`, `#bg:transparent`.
* **Link extraction**: send or reply to URLs with `enable cheerio` or `#cheerio` to feed page content into AI.
* **Hybrid Lookup / AI Synthesis**:
  * `arxiv <id|query>` / `bv <BV-id>` / `wiki <title>` return direct summaries/metadata; add `/model` (e.g. `/g arxiv ...`, `/g bv ...`) to let AI analyze the full abstract/transcript/article.

### 1.3 Context & Language Preferences

| Command | Description | Example |
| :--- | :--- | :--- |
| `clear` | Clear conversation memory in the current chat | `/xclear` |
| `context` | Show current conversation memory summary (`#raw` for JSON) | `/xcontext` |
| `lang [zh\|en\|reset]` | Show or switch session language (`zh` default); `#en` / `#zh` overrides once | `lang en` |
| `enable` / `disable` | Toggle `context` (auto-memory) or `cheerio` (URL reader) | `enable context` |
| `features` | Inspect active preferences (`#reset` to clear) | `features` |

---

## 2. Todos & Group Collaboration

| Command | Description | Example |
| :--- | :--- | :--- |
| `todo` / `td` | Manage personal todos; add `group` for shared group boards | `todo add pay internet bill` |
| `todo done` / `todo rm` | Complete or delete by ID; bare `todo done` shows completed items | `todo done 1 2` |
| `todo prio` / `todo due` | Update priority (`p1`/`p2`/`p3`/`none`) or due date (`YYYY-MM-DD`/`clear`) | `todo prio 1 high` |
| `todo ai` / `plan` / `split` / `extract` / `review` | AI-assisted task planning, splitting, extraction, and review | `todo ai plan sprint tasks` |
| `vote` | Create a poll or cast a vote by option index; `vote close` to finish | `vote Dinner \| Ramen \| Pizza` |
| `quote` | Group quote wall: random quote, `quote add <text>` (or reply), `quote list` / `rm` | `quote add Ship early` |
| `memo` | Create a standalone Memos note or poll an existing Memos URL | `memo Upgrade dependencies` |

---

## 3. Markets, Feeds & Utilities

| Command | Description | Example |
| :--- | :--- | :--- |
| `$TICKER` | Live US/HK/CN equities and crypto prices (up to 12 per call) | `$NVDA $00700 $600519 $btc` |
| `watch` | Group watchlist: `watch`, `watch add/rm/list` | `watch add NVDA BTC` |
| `<amount> <cur> [to <cur>]` | Live currency & crypto FX conversion | `100 usd to jpy` |
| `weather <city>` | Live conditions, feels-like temp, and 3-day forecast | `weather Tokyo` |
| `time [city\|epoch\|RFC3339]` | World clocks, local city timezones, and epoch conversions | `time London` |
| `news [v2ex\|hn\|gh] [prompt]` | V2EX / Hacker News / GitHub trending; add `/model` + prompt for AI digest | `news hn`, `/g news hn focus AI` |
| `gh <owner/repo>` | GitHub repository stats, primary language, and license | `gh golang/go` |
| `calc <expr>` | Arbitrary math expressions (`sqrt`, `pow`, trig, constants) | `calc (2^10 + 15) / 3` |
| `pick <items>` / `roll <NdM>` / `jrrp` | Pick one item, roll RPG dice, daily luck score | `pick ramen sushi tacos`, `roll 2d20` |

---

## 4. Gaming, Anime & Administration

| Command | Description | Example |
| :--- | :--- | :--- |
| `hoyo` / `mhy` | HoYoverse event calendar | `hoyo` |
| `/7s [card]` | Genius Invokation TCG card fuzzy search & image card | `/7s Keqing` |
| `decks` | Featured Genius Invokation TCG deck codes | `decks` |
| `rooms` | Active room monitor from configured `$urls` | `rooms` |
| `free` | Weekly Epic Games Store freebies | `free` |
| `steam <appid>` | Current Steam Store price and discount | `steam 730` |
| `bgm` | Today's anime broadcast schedule (`#next` or filter query) | `bgm` |
| `match [lol\|cs\|val] [date\|team]` | Esports schedules, or LOL match analysis when routed with `/model` | `match lol`, `/g match T1` |
| `set` / `get` / `get history` | Read/write aliases (`set /g ...`), prompt tags (`set #tag ...`), and history | `set /c openai/gpt-4o` |
| `list models` / `usage` / `credits` / `ly` | List available models (`#price`/`#gemini`), session usage, balances | `list models`, `usage` |
| `logs [N]` / `log <id>` | Read-only request audit logs and detailed entry inspection | `logs 10` |
| `migrate [dry\|cleanup]` | Inspect or execute Redis v1 → v2 migration (keeps v1 backup by default) | `migrate dry` |
