📖 rachibot 使用指南

所有命令均以 /x 开头，下文示例直接复制就能用。

【10 秒上手 5 个最常用写法】
• /x/g 帮我总结今天的新闻 — 问指定模型（默认路由可用 /x 正文）
• /x/g> 接着上一句继续聊 — 带 > 自动接上对话记忆
• /x/g#vs:c 对比这两种架构 — #vs:模型 同题 PK（可加 #judge:模型 评审）
• /x todo add 买牛奶 — 添加个人待办（支持 #p1/#due:2026-12-20）
• /x 天气 上海 — 查实时天气与未来 3 天预报

💡 发 /x help 查看本指南 · 发 /x help <问题> 或 /x/g help <问题> 直接让 AI 解答用法

【一、AI 对话与消息语法】
消息结构：/x[/模型名][#标签][>] 正文（Header 内不能有空格，第一个空白字符后全是正文）

1. 模型路由与多模型
• /x 正文内容 — 使用默认模型（/）对话，例如：/x 今天天气怎么样
• /x/别名 正文 — 指定模型别名，例如：/x/c 用 Go 写一个并发队列
• /x/提供商/模型 正文 — 直连指定模型，例如：/x/gemini/gemini-2.5-pro 解释这段代码
• /x/a/b 正文 — a 失败自动回退到 b，例如：/x/c/g 帮我看下这个报错
• /x>12 正文 — 携带最近 N 条记忆（0~42，默认 7），例如：/x/g>15 接着讨论
• /x#标签 正文 — 挂载预设提示词或标签路由，例如：/x/g#concise 总结下文
• /x#vs:模型 — 多模型同题并发作答（加 #judge:模型 自动裁判），例如：/x/g#vs:c#judge:o 比较 Rust 和 Go
• /x#memo — 生成成功后自动归档到 Memos，例如：/x/g#memo 整理旅行清单
• /x\内容 — 反斜杠转义，原封不动发给 AI（例：/x\clear）

2. 识图、生图、PDF 与联网解析
• 生图与参数 — 指定图像模型（/x/nb 画只橘猫），支持 #search、#ratio:16:9、#size:2K、#bg:transparent
• 网页抓正文 — 消息或引用带链接时开启 /x enable cheerio 或加 #cheerio 自动抓取正文
• 学术论文 / B站 / Wiki 混合直达 — /x arxiv <ID|词>、/x bv <BV号>、/x wiki <词条> 直接查摘要；加 /模型 前缀（如 /x/g arxiv ...）由 AI 深度解析全文/字幕

3. 上下文与语言切换
• /x clear — 清空当前会话记忆
• /x context — 查看当前会话记忆摘要（加 #raw 看 JSON）
• /x lang [zh|en|reset] — 切换会话默认语言（默认 zh）；单次消息可用 /x#en / /x#zh 覆盖
• /x enable / /x disable <context|cheerio> — 开关自动上下文或链接抓取
• /x features — 查看当前生效偏好（加 #reset 重置）

【二、待办与群组协作】
• /x todo / /x td / /x 待办 — 查看或管理个人待办；前面加 group 切为群共同待办（如 /x todo group）
• /x todo add <内容> — 新增待办（可用 #p1/#p2/#p3 #due:YYYY-MM-DD）
• /x todo done / undone / rm <编号...> — 标为完成、重开或删除；单发 /x todo done 看已完成列表
• /x todo prio / due — 改优先级（high/med/low/none）或截止日（YYYY-MM-DD/clear）
• /x todo ai / plan / split / extract / review — AI 自动规划、拆解、从对话提取待办与复盘
• /x vote <主题> | <选项1> | <选项2> — 发起投票；发 /x vote <序号> 投票，/x vote close 结束
• /x quote — 群语录库：/x quote 随机一条 · /x quote add <文本>（或回复消息）· /x quote list / rm <编号>
• /x memo <内容> — 创建 Memos 笔记，或回复 Memos 链接追踪后台进度

【三、行情、资讯、网络与日常工具】
• /x$代码 — 查美股/港股/A股或主流加密货币行情（例：/x$NVDA /x$00700 /x$600519 /x$btc，每次最多 12 个）
• /x watch [add|rm|list|clear] — 群自选看盘
• /x <金额> <币种> [to <目标>] — 实时汇率换算（例：/x 100 usd to jpy）
• /x 天气 <城市> / /x weather <city> — 实时天气、体感与未来 3 天预报
• /x time [城市|时区|时间戳|RFC3339] — 世界时钟、当地时区与时间戳互转
• /x ip <IP> / /x resolve <域名|URL> — 查 IP 归属地（加 #z 用国内库）与 DNS 解析（加 #raw 看 JSON）
• /x news [v2ex|hn|gh] [提示词] — 热门榜单；附提示词并带 /模型 可由 AI 提炼看点（例：/x news hn、/x/g news v2ex 关注 AI）
• /x gh <owner/repo> — GitHub 仓库星标、语言、协议与最近更新
• /x calc <表达式> — 高精度数学表达式计算（例：/x calc (2^10 + 15) / 3）
• /x pick / /x roll / /x jrrp — 随机抽签（/x pick 火锅 烧烤）、掷骰子（/x roll 2d20）、今日人品

【四、游戏、二次元与开发配置】
• /x hoyo / /x mhy / /x 米游日历 — 原神/星铁/绝区零等近期活动倒计时
• /7s [卡牌] / /card [card] — 原神七圣召唤卡牌模糊搜索与高清卡图
• /x decks / /x 牌组 · /x rooms — 七圣召唤推荐牌组码 · 查看预设在线房间
• /x free / /x 喜加一 · /x steam <游戏|AppID> · /x bgm [关键词] — Epic 本周免费、Steam 实时折扣与玩家数、新番日历
• /x match [lol|cs|val] [日期|队名] — 赛程查询；带 /模型 + 队名（如 /x/g match BLG）触发 LOL AI 战报复盘
• /x set / /x get / /x get history — 读写别名（/x set /g ...）、提示词标签（/x set #tag ...）与历史版本
• /x list models / /x usage / /x credits / /x ly — 查看可用模型（#price/#gemini）、Token 统计与余额
• /x logs [数量] / /x log <序号> — 查看近期请求审计日志与详情
• /x migrate [dry|cleanup] — Redis v1 → v2 数据迁移工具
