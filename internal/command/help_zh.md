📖 rachibot 使用指南

Telegram 群聊请在命令前加 /x（如 /xhelp、/x/g 你好、#en 切换英文）；Telegram 私聊可直接发送命令或 /模型名；QQ 直接发送命令即可。

【10 秒上手 5 个最常用写法】
• /g 帮我总结今天的新闻 — 问指定模型（默认路由可省略 /g）
• /g> 接着上一句继续聊 — 带 > 自动接上对话记忆
• /g#vs:c 对比这两种架构 — #vs:模型 同题 PK（可加 #judge:模型 评审）
• todo add 买牛奶 — 添加个人待办（支持 #p1/#due:2026-12-20）
• 天气 上海 — 查实时天气与未来 3 天预报

💡 help 生成视觉速查图（help fresh 强制重画）· help text 看文字版 · /g help <问题> 直接问 AI 用法

【一、AI 对话与消息语法】
消息结构：[/模型名][#标签][>] 正文（Header 内不能有空格，第一个空白字符后全是正文）

1. 模型路由与多模型
• 正文内容 — 使用默认模型（/）对话，例如：今天天气怎么样
• /别名 正文 — 指定模型别名，例如：/c 用 Go 写一个并发队列
• /提供商/模型 正文 — 直连指定模型，例如：/gemini/gemini-2.5-pro 解释这段代码
• /a/b 正文 — a 失败自动回退到 b，例如：/c/g 帮我看下这个报错
• >12 正文 — 携带最近 N 条记忆（0~42，默认 7），例如：/g>15 接着讨论
• #标签 正文 — 挂载预设提示词或标签路由，例如：/g#concise 总结下文
• #vs:模型 — 多模型同题并发作答（加 #judge:模型 自动裁判），例如：/g#vs:c#judge:o 比较 Rust 和 Go
• #memo — 生成成功后自动归档到 Memos，例如：/g#memo 整理旅行清单
• \内容 — 反斜杠转义，原封不动发给 AI（例：\clear）

2. 识图、生图、PDF 与联网解析
• 生图与参数 — 指定图像模型（/nb 画只橘猫），支持 #search、#ratio:16:9、#size:2K、#bg:transparent
• 网页抓正文 — 消息或引用带链接时开启 enable cheerio 或加 #cheerio 自动抓取正文
• 学术论文 / B站 / Wiki 混合直达 — arxiv <ID|词>、bv <BV号>、wiki <词条> 直接查摘要；加 /模型 前缀（如 /g arxiv ...）由 AI 深度解析全文/字幕

3. 上下文与语言切换
• clear — 清空当前会话记忆
• context — 查看当前会话记忆摘要（加 #raw 看 JSON）
• lang [zh|en|reset] — 切换会话默认语言（默认 zh）；单次消息可用 #en / #zh 覆盖
• enable / disable <context|cheerio> — 开关自动上下文或链接抓取
• features — 查看当前生效偏好（加 #reset 重置）

【二、待办与群组协作】
• todo / td / 待办 — 查看或管理个人待办；前面加 group 切为群共同待办（如 todo group）
• todo add <内容> — 新增待办（可用 #p1/#p2/#p3 #due:YYYY-MM-DD）
• todo done / undone / rm <编号...> — 标为完成、重开或删除；单发 todo done 看已完成列表
• todo prio / due — 改优先级（high/med/low/none）或截止日（YYYY-MM-DD/clear）
• todo ai / plan / split / extract / review — AI 自动规划、拆解、从对话提取待办与复盘
• vote <主题> | <选项1> | <选项2> — 发起投票；发 vote <序号> 或点按钮投票，vote close 结束
• quote — 群语录库：quote 随机一条 · quote add <文本>（或回复消息）· quote list / rm <编号>
• memo <内容> — 创建 Memos 笔记，或回复 Memos 链接追踪后台进度

【三、行情、资讯与日常工具】
• $代码 — 查美股/港股/A股或主流加密货币行情（例：$NVDA $00700 $600519 $btc，每次最多 12 个）
• watch [add|rm|list|clear] — 群自选看盘
• <金额> <币种> [to <目标>] — 实时汇率换算（例：100 usd to jpy）
• 天气 <城市> / weather <city> — 实时天气、体感与未来 3 天预报
• time [城市|时区|时间戳|RFC3339] — 世界时钟、当地时区与时间戳互转
• news [v2ex|hn|gh] [提示词] — 热门榜单；附提示词并带 /模型 可由 AI 提炼看点（例：news hn、/g news v2ex 关注 AI）
• gh <owner/repo> — GitHub 仓库星标、语言、协议与最近更新
• calc <表达式> — 高精度数学表达式计算（例：calc (2^10 + 15) / 3）
• pick / roll / jrrp — 随机抽签（pick 火锅 烧烤）、掷骰子（roll 2d20）、今日人品

【四、游戏、二次元与开发配置】
• hoyo / mhy / 米游日历 — 原神/星铁/绝区零等近期活动倒计时
• /7s [卡牌] / card [card] — 原神七圣召唤卡牌模糊搜索与高清卡图
• decks / 牌组 · rooms — 七圣召唤推荐牌组码 · 查看预设在线房间
• free / 喜加一 · steam <游戏|AppID> · bgm [关键词] — Epic 本周免费、Steam 实时折扣与玩家数、新番日历
• match [lol|cs|val] [日期|队名] — 赛程查询；带 /模型 + 队名（如 /g match BLG）触发 LOL AI 战报复盘
• set / get / get history — 读写别名（set /g ...）、提示词标签（set #tag ...）与历史版本
• list models / usage / credits / ly — 查看可用模型（#price/#gemini）、Token 统计与余额
• logs [数量] / log <序号> — 查看近期请求审计日志与详情
• migrate [dry|cleanup] — Redis v1 → v2 数据迁移工具
