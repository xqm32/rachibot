# rachibot 使用指南

你的群聊 AI 助手与日常百宝箱。私聊可直接发命令；在 Telegram 群聊里，请在最前面加上 `/x`（例如 `/x/g 你好`、`/xtodo`、`/xhoyo`）。

---

## 第一部分：10 秒快速上手

直接照抄下面任意一条发送即可体验：

- `/g 你好，用一句话介绍自己` — 向默认 AI 提问（支持直接发图或回复消息提问）
- `/g> 刚才那句再精简一点` — 在模型后加 `>`，开启多轮上下文记忆
- `/g#vs:c Go 和 Rust 怎么选` — 让多个 AI 同台作答并对比
- `$NVDA $600519 $btc` — 一键查美股、A 股、港股与加密货币实时行情
- `天气 上海` — 查实时天气与预报
- `todo add 周五前提交周报` — 记录一条待办事项

> 提示：命令里的 `<...>` 表示必填内容，`[...]` 表示可选项。

---

## 第二部分：常用场景速查

### 1. 和 AI 对话与协作

- **提问与看图**：`/g <问题>`（直接附带图片，或回复某条消息再发 `/g 总结一下`）
- **多轮记忆**：`/g> <问题>` 默认记住最近 7 轮；`/g<10> <问题>` 调整为最近 10 轮（范围 0～42）
- **管理记忆**：`context` 查看当前记忆摘要；`clear` 清空记忆
- **多模型竞技**：
  - `/g#vs:c <问题>` — 多模型同题 PK（最多 4 个模型，可再加 `#judge:模型` 请裁判点评）
  - `/g#debate:c <议题>` — 双模型正反方辩论（可加 `#rounds:1..3` 设定轮数与 `#judge:模型`）
  - `/g#pipe:c <任务>` — 多模型接力优化上一棒输出
- **附带人设与网页**：`/g#<标签> <问题>` 套用预设提示词；`#links` 自动抓取消息或回复中的网页正文（可选 `#raw` / `#cheerio`）
- **画图调参**（使用生图模型时）：可加 `#ratio:16:9`、`#size:2K`（支持 `1K` / `2K` / `4K`）、`#bg:transparent`、`#task:svg`、`#search`

### 2. 待办与群组互动

- **智能待办**（`todo` / `td` / `待办`）：
  - 日常记录：`todo` 查看清单 · `todo add 买牛奶` 添加 · `todo done 1` 标记完成 · `todo rm 1` 删除
  - 精细管理：`undone` / `edit` / `prio` / `due` / `clear` / `all`；标签 `#group`（群共享）、`#global`（全局）、`#p1`～`#p3`（优先级）、`#due:<日期>`、`#preview`
  - AI 助手：`todo ai 帮我整理本周任务` · `todo extract`（从回复消息提取待办）· `todo split 1`（拆分步骤）· `todo plan`（排期）· `todo review`（复盘）· `todo ask <问题>` · `todo model [模型|reset]`
- **群投票**：`vote 晚饭吃啥|火锅|烧烤|日料` 发起投票；发数字序号投票；`vote close` 结束并统计
- **群语录**：回复消息发 `quote add` 收藏；发 `quote` 随机回顾，或 `quote <关键词>` 搜索
- **备忘与盯盘**：`memo <内容>`（或回复消息）存入备忘录，`m`（回复 Memo 链接配 `#now`）；`watch` / `w`（`add` / `rm` / `list` / `clear`）管理自选盯盘

### 3. 行情、天气与日常小工具

- **实时行情**：`$NVDA $600519 $00700 $btc`（支持美股、A 股、港股、指数与加密货币；直接写进 AI 提问也会自动注入行情）
- **汇率换算**：`100 usd` · `5000 jpy to cny` · `fx eur`
- **天气与时间**：`天气 上海` / `weather Tokyo` · `time 纽约` · `ts [时间戳|时间|now]`
- **随机与娱乐**：`jrrp` / `今日人品` · `roll 2d6+1` 掷骰子 · `pick 火锅 烧烤 寿司` 帮你选

### 4. 游戏、二次元与资讯

- **米哈游日历**：`hoyo` / `mhy` / `米哈游日历`，可筛选游戏（`ys` 原神 / `sr` 星铁 / `zzz` 绝区零 / `bh3` 崩坏 3 / `hyg` 星布谷地）与类型（`bp` / `banner` / `ver` / `event` / `Nd`），支持 `#all` `#bp` `#banner` `#days:N` `#raw`
- **七圣召唤**：Telegram 发 `/7s 刻晴`（中文）或 `/card Keqing`（英文）查卡牌；发 `来点儿牌组` / `牌组` / `decks` / `d` 看推荐牌组
- **游戏与电竞**：`free` / `喜加一`（Epic 本周免费）· `steam 博德之门3`（价格与史低）· `lol [筛选] [起止日期]`（`#gaming` `#last` `#news` `#detail`）· `lolm` / `csm` / `valm`（`#grade`）
- **二次元与百科**：`bv <BV号或链接>`（B 站视频卡片，可配 `/model` 深入分析）· `bgm 葬送的芙莉莲`（Bangumi 评分）· `wiki <词条>`（`#zh` / `#en`）
- **极客资讯**：`hacker news [提问]` · `v2ex [提问]` · `github trending` · `xkcd [编号]`（`#random` `#image`）

### 5. 开发者与效率工具

- **项目与论文**：`gh owner/repo`（GitHub 仓库速览）· `arxiv 2401.00001`（论文卡片 `#card`，配 `/model` + `#pdf` 读全文）· `tldr tar`（命令速查）
- **计算与网络**：`calc 2^10*3` · `cron 0 9 * * 1-5` · `cidr 10.0.0.0/24` · `tls example.com`（或 `cert`）· `.ip <地址>`（`#z`）· `.resolve <域名>`
- **编码与开发**：`compile <代码>`（`#compiler:<id>` `#args:<参数>` `#raw`）· `pkg <npm|pypi|crate|go> <包名>` · `jwt <token>` · `b64e` / `b64d` · `hash [sha256|sha384|sha512|crc32]` · `uuid [v4|v7] [1..10]` · 三位数字（如 `404`）查 HTTP 状态猫图

---

## 第三部分：进阶配置与完整参考

### 语法规则与模型写法

所有路由、标签和上下文都紧贴写在第一个空格前，空格之后全是正文内容；在开头加单独 `#`（如 `# ping` 或 `/g# ping`）可跳过内置命令匹配。

- `gemini/<model>[$variant]` — Google Gemini（文本模型自动开启搜索、网页读取与代码执行；`$variant` 支持 `minimal`～`xhigh`）
- `agent/<model>[@provider][$variant]` — OpenRouter 联网工具模式（`web_search` / `web_fetch` / `datetime`）
- `opencode/<provider>/<model>[$variant]` — OpenCode v2 远程代码会话
- `jev/<model>` — 决策评估模式（需用 `#tag` 指定 YAML 规则）
- `<model>[@provider][$variant]` — OpenRouter 标准对话模型

### 配置与运维命令

- **别名与标签**：`set /别名 模型` · `set #标签 提示词` · `get [键名]` · `get history [键名]`（均支持回复消息）
- **状态查询**：`list models [关键词]`（`#price` `#raw` `#gemini`）· `usage` · `credits` · `name` · `chain` · `tags` · `labels` · `snapshot` · `ping` · `echo <内容>`
- **功能开关与日志**：`enable <功能>` · `disable <功能>` · `features`（`#reset` `#raw`）· `logs <环境>`（`#all` `#when:<日期>`）· `log <序号>`
- **其他内置命令**：`ask`（回复提问）· `rooms` / `r` · `guyu` / `gy` · `ly` / `yy` / `💰💰`（阿里云余额）

---

## 帮助的 4 种打开方式

- `help` — 查看高清速查图（按内容哈希缓存至 S3，秒开）
- `help fresh` 或 `#fresh help` — 强制重画一张并更新缓存（也可加 `#ratio:16:9` `#size:4K` 或自定义主题如 `help 极简暗色`）
- `help text` 或 `#text help` — 直接输出本篇完整文字指南
- `/g help <你的问题>` — 让 AI 结合本指南直接回答某个具体用法
