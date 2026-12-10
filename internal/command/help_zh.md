# rachibot 使用指南

> Telegram 群聊请在命令前加 `/x`（如 `/xhelp`、`/x/g 你好`、`#en` 切换英文）；Telegram 私聊可直接发送命令或 `/模型名`；QQ 直接发送命令即可。

---

## 10 秒上手 5 个最常用写法

```
/g 帮我总结今天的新闻                直接问指定模型（默认路由省略 /g）
/g> 接着上一句继续聊                  带 > 自动接上对话记忆
/g#vs:c 对比这两种架构                #vs:模型 多模型同题 PK（加 #judge:模型 评审）
todo add 买牛奶                      记一条个人待办（加 #p1/#due:2026-12-20 设优先级和截止日）
天气 上海                            查城市天气与未来 3 天预报
```

> 发 `help` 生成视觉速查图（支持 `help fresh` 强制重画），发 `help text` 查看完整文本指南，发 `/g help <问题>` 直接向 AI 提问用法。

---

## 一、AI 对话与消息语法

消息结构：`[/模型名][#标签][>] [正文]`（Header 内不能有空格，第一个空白字符后全部是正文）。

### 1. 模型路由与多模型接力

| 写法 | 说明 | 示例 |
| :--- | :--- | :--- |
| `<正文>` | 使用默认模型（`/`）对话 | `今天天气怎么样` |
| `/别名 <正文>` | 指定模型别名 | `/c 用 Go 写一个并发队列` |
| `/提供商/模型` | 直连指定提供商与模型 ID | `/gemini/gemini-2.5-pro 解释这段代码` |
| `/a/b <正文>` | `a` 失败自动回退到 `b` | `/c/g 帮我看下这个报错` |
| `>12 <正文>` | 携带最近 N 条对话记忆（`0~42`，默认 `7`） | `/g>15 接着讨论` |
| `#标签 <正文>` | 挂载预设提示词或标签路由 | `/g#zh 翻译这段话` |
| `#vs:模型` | 多模型同题并发作答（可叠加 `#judge:模型` 自动裁判） | `/g#vs:c#judge:o 比较 Rust 和 Go` |
| `#memo` | 生成成功后将结果归档到 Memos | `/g#memo 整理一份旅行清单` |

> 发送 `\` 开头（例如 `\clear`）可转义，将内容原封不动发给 AI。

### 2. 图片与网页直喂 AI

* **图片生成与生图参数**：指定图像模型（如 `/nb 画只橘猫`）或加 `#search` 联网生图、`#ratio:16:9`、`#size:2K`、`#bg:transparent`。
* **网页正文抓取**：消息或引用里带网页链接时，启用 `enable cheerio` 或加 `#cheerio` 标签，自动抓取正文送给 AI。
* **学术论文 / B站 / Wiki 混合直达**：
  * `arxiv <ID|关键词>` / `bv <BV号>` / `wiki <词条>` 直接查摘要与信息；带上 `/模型` 前缀（如 `/g arxiv ...`、`/g bv ...`）则抓取原文/字幕/详情并交给 AI 总结分析。

### 3. 上下文与语言偏好

| 命令 | 说明 | 示例 |
| :--- | :--- | :--- |
| `clear` | 清空当前会话上下文记忆 | `/xclear` |
| `context` | 查看当前会话上下文摘要（加 `#raw` 看 JSON） | `/xcontext` |
| `lang [zh\|en\|reset]` | 查看或切换会话输出语言（默认 `zh`），单次可用 `#en` / `#zh` | `lang en` |
| `enable` / `disable` | 开启或关闭 `context`（自动上下文）、`cheerio`（链接抓取） | `enable context` |
| `features` | 查看当前生效的偏好配置（加 `#reset` 重置） | `features` |

---

## 二、待办与群组协作

| 命令 | 说明 | 示例 |
| :--- | :--- | :--- |
| `todo` / `td` / `待办` | 查看或管理个人待办，加 `group` 切为群共同待办 | `todo add 交水电费` |
| `todo done` / `todo rm` | 完成或删除指定编号待办；不带编号发 `todo done` 看已完成列表 | `todo done 1 2` |
| `todo prio` / `todo due` | 修改优先级（`p1`/`p2`/`p3`/`none`）或截止日（`YYYY-MM-DD`/`clear`） | `todo prio 1 high` |
| `todo ai` / `plan` / `split` / `extract` / `review` | 用 AI 自动拆解、排期、从对话提取待办或复盘 | `todo ai 整理本周需求` |
| `vote` | 发起群投票，或回复序号投票；`vote close` 结束 | `vote 晚饭吃啥 \| 火锅 \| 烧烤` |
| `quote` | 群语录库：`quote` 随机一条，`quote add <文本>`（或回复消息），`quote list` / `rm` | `quote add 写代码使我快乐` |
| `memo` | 创建一条独立 Memos 笔记，或回复 Memos 链接追踪进度 | `memo 记得更新依赖` |

---

## 三、行情、信息与日常工具

| 命令 | 说明 | 示例 |
| :--- | :--- | :--- |
| `$代码` | 查美股/港股/A股或主流加密货币行情（每次最多 12 个） | `$NVDA $00700 $600519 $btc` |
| `watch` | 自选列表：`watch` 查全局看盘，`watch add/rm/list` | `watch add NVDA BTC` |
| `<金额> <币种> [to <目标>]` | 实时汇率换算（支持常见法币与加密货币） | `100 usd to jpy` |
| `天气 <城市>` / `weather <城市>` | 实时天气、体感温度与未来 3 天预报 | `天气 上海` |
| `time [城市\|时间戳\|RFC3339]` | 世界时钟、城市当地时间及时间戳互转 | `time Tokyo` |
| `news [v2ex\|hn\|gh] [提示]` | V2EX / Hacker News / GitHub 热门，附提示词由 AI 提炼总结 | `news hn`、`/g news v2ex 关注 AI` |
| `gh <owner/repo>` | GitHub 仓库概览、语言、开源协议与最近更新 | `gh golang/go` |
| `calc <表达式>` | 高精度数学四则、幂指对与常量计算 | `calc (2^10 + 15) / 3` |
| `pick <选项...>` / `roll <NdM>` / `jrrp` | 随机抽签（空格/逗号/竖线分隔）、掷骰子、今日人品 | `pick 火锅 烧烤 日料`、`roll 2d20` |

---

## 四、游戏、二次元与开发维护

| 命令 | 说明 | 示例 |
| :--- | :--- | :--- |
| `hoyo` / `mhy` / `米游日历` | 原神/星铁等近期版本活动日历（含筛选与详情标签） | `hoyo` |
| `/7s [角色或卡牌]` | 原神七圣召唤（Genius Invokation）卡牌模糊搜索与卡图 | `/7s 刻晴` |
| `decks` / `牌组` | 七圣召唤广场推荐牌组与卡组分享码 | `decks` |
| `rooms` | 查看预设对局/联机房间列表 | `rooms` |
| `free` / `喜加一` | 本周 Epic 免费领取游戏清单 | `free` |
| `steam <AppID>` | 查询 Steam 商店当前售价与折扣 | `steam 730` |
| `bgm` | 查询今日新番放送表，或加 `#next` / 搜索词 | `bgm` |
| `match [lol\|cs\|val] [日期\|队名]` | 查询电竞赛事日程或 LOL 对局战绩与 AI 复盘（加 `/g` 启用复盘） | `match lol`、`/g match BLG` |
| `set` / `get` / `get history` | 读写模型别名（`set /g ...`）、提示词标签（`set #tag ...`）与历史版本 | `set /c openai/gpt-4o` |
| `list models` / `usage` / `credits` / `ly` | 查看可用模型（加 `#price`/`#gemini`）、会话 Token 统计、余额 | `list models`、`usage` |
| `logs [数量]` / `log <ID>` | 查看近期请求审计日志与单条详情 | `logs 10` |
| `migrate [dry\|cleanup]` | 查看或执行 Redis v1 → v2 数据迁移（默认保留 v1 备份） | `migrate dry` |
