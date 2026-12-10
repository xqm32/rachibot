📖 rachibot 使用指南

所有命令均以 /x 开头，下文示例直接复制就能用。

【10 秒上手 5 个最常用写法】
• /x/g 帮我总结今天的新闻 — 问指定模型（默认路由可用 /x 正文）
• /x/g> 接着上一句继续聊 — 带 > 自动接上对话记忆
• /x/g#vs:c 对比这两种架构 — #vs:模型 同题 PK（可加 #judge:模型 评审）
• /x#p1#due:2026-12-20 todo add 交房租 — 添加高优待办并设截止日（普通待办用 /x todo add 买牛奶）
• /x 天气 上海 — 查实时天气与未来 3 天预报

💡 发 /x help 查看本指南 · 发 /x help <问题> 或 /x/g help <问题> 直接让 AI 解答用法

【一、AI 对话与消息语法】
消息结构：/x[/模型名][#标签][<N>|>] 正文（Header 内不能有空格，第一个空白字符后全是正文）

1. 模型路由与多模型
• /x 正文内容 — 使用默认模型（/）对话，例如：/x 今天天气怎么样
• /x/别名 正文 — 指定模型别名，例如：/x/c 用 Go 写一个并发队列
• /x/提供商/模型 正文 — 直连指定模型，例如：/x/gemini/gemini-2.5-pro 解释这段代码
• 别名链与检查 — 别名可链式跳转（如 /x set /a /b，最多 42 层），发 /x/a chain 可查看解析链
• /x<12> 正文 — 携带最近 N 轮记忆（0~42，默认 7），例如：/x/g<15> 接着讨论
• /x#标签 正文 — 挂载预设提示词或标签路由，例如：/x/g#concise 总结下文
• /x#vs:模型 — 多模型同题并发作答（加 #judge:模型 自动裁判），例如：/x/g#vs:c#judge:o 比较 Rust 和 Go
• /x#memo — 生成成功后自动归档到 Memos，例如：/x/g#memo 整理旅行清单
• /x# 内容 — 井号加空格转义，跳过内置命令直接发给 AI（例：/x# clear、/x/g# clear）

2. 识图、生图、PDF 与联网解析
• 生图与参数 — 指定图像模型（/x/nb 画只橘猫），支持 #search、#ratio:16:9、#size:2K、#bg:transparent
• 网页抓正文 — 消息或引用带链接时加 #links 自动抓取网页/PDF（如 /x/g#links），搭配 #cheerio 或 /x enable cheerio 提取纯净正文
• 学术论文 / B站 / Wiki 混合直达 — /x arxiv <ID|链接>（可用 /x#pdf arxiv <ID> 附带 PDF）、/x bv <BV号|链接>、/x wiki <词条> 直接查摘要与信息；加 /模型 前缀（如 /x/g arxiv ...）由 AI 结合详情解析
• 漫画识图 — /x xkcd [编号] [提问]（或 /x#random xkcd [提问]）抓取漫画交由 AI 解读（/x#image xkcd 直接返回原图链接）

3. 上下文与语言切换
• /x clear — 清空当前会话记忆
• /x context — 查看当前会话记忆摘要（/x#raw context 看 JSON）
• /x lang [zh|en|reset] — 切换会话默认语言（默认 zh）；单次消息可用 /x#en / /x#zh 覆盖
• /x enable / /x disable <context|cheerio> — 开关自动上下文或链接抓取
• /x features — 查看当前生效偏好（/x#reset features 重置，/x#raw features 看 JSON）

【二、待办与群组协作】
• /x todo / /x td / /x 待办 — 查看或管理个人待办；前面加 group 或用 /x#group todo 切为群共同待办
• /x todo add <内容> — 新增待办（前缀标签：/x#p1#due:2026-12-20 todo add <内容>，支持 #p1/#p2/#p3）
• /x todo done / undone / rm / clear [all] — 完成、重开、删除或清理已完成；单发 /x todo done 看已完成，/x todo all 看全部
• /x todo edit / prio / due — 修改标题（edit <编号> <新内容>）、优先级（high/med/low/none）或截止日（YYYY-MM-DD/clear）
• /x todo ai / plan / split / extract / review / ask — AI 规划、拆解、提取、复盘与问答（可用 /x set /todo 配专用模型，未设回退 /）
• /x vote <主题> | <选项1> | <选项2> — 发起投票；发 /x vote <序号> 投票，/x vote close 结束
• /x quote — 群语录库：/x quote / /x quote random 随机一条 · /x quote add <文本>（或回复消息）· /x quote list / rm <编号>
• /x memo <内容> · /xm — 创建 Memos 笔记；回复 Memos 链接发 /xm（或 /x#now m 立即拉取）追踪后台进度

【三、行情、资讯、网络与日常工具】
• /x$代码 — 查美股/港股/A股或主流加密货币行情（例：/x$NVDA $00700 $600519 $btc，每次最多 12 个）
• /x watch [add|rm|list|clear]（或 /xw）— 个人自选看盘
• /x <金额> <币种> [to <目标>] — 实时汇率换算（例：/x 100 usd to jpy）
• /x 天气 <城市> / /x weather <city> — 实时天气、体感与未来 3 天预报
• /x time [城市|时区|时间戳|RFC3339] — 世界时钟、当地时区与时间戳互转
• /x ip <IP> / /x resolve <域名|URL> — 查 IP 归属地（/x#z ip <IP> 用国内库）与 DNS 解析（/x#raw resolve <域名> 看 JSON）
• /x news [v2ex|hn|gh] [提示词] — 热门榜单；附提示词并带 /模型 可由 AI 提炼看点（例：/x news hn、/x/g news v2ex 关注 AI）
• /x gh <owner/repo> — GitHub 仓库星标、语言、协议与最近更新
• /x calc <表达式> · /x cidr <网段> · /x cron <表达式> — 数学计算、子网划分与 Cron 未来 5 次触发
• /x jwt / /x b64e / /x b64d / /x hash / /x uuid — JWT 解码、Base64 编解码、摘要（#sha256/#sha512/#crc32）与 UUID（v4/v7）
• /x tls <域名> / /x pkg <npm|pypi|crate|go> <包> / /x tldr <命令> / /x 404 — TLS 证书、包版本、命令速查与 HTTP 猫图
• /x pick / /x roll / /x jrrp — 随机抽签（/x pick 火锅 烧烤）、掷骰子（/x roll 2d20）、今日人品
• /x ping / /x echo <内容> — 连通性测试（返回 pong）与原文回显（支持 /x#ref echo、/x#image echo）
• /x tags / /x labels / /x snapshot — 调试查看当前消息解析出的标签键名、标签键值与请求快照 JSON

【四、游戏、二次元与开发配置】
• /x hoyo / /x mhy / /x 米游日历 — 原神/星铁/绝区零等近期活动倒计时
• /7s [卡牌] / /card [card] — 原神七圣召唤卡牌模糊搜索与高清卡图
• /x decks（/xd、/x 牌组）· /x rooms（/xr）· /x guyu（/x gy）— 七圣召唤推荐牌组码 · 预设在线房间 · 谷雨最新 PR
• /x free / /x 喜加一 · /x steam <游戏|AppID> · /x bgm <关键词> — Epic 本周免费、Steam 实时折扣与玩家数、Bangumi 条目搜索
• /x match [lol|cs|val] [日期|队名]（或 lolm/csm/valm）— 赛程查询；带 /模型 + 队名（/x/g match BLG 或 /x/g lol BLG）触发 LOL AI 战报复盘
• /x set / /x get / /x get history — 读写别名（/x set /g ...）、提示词标签（/x set #tag ...）与历史版本
• /x list models / /x usage / /x credits / /x ly（或 /x yy、/x 💰💰）— 查看可用模型（/x#price list models、/x#gemini list models）、Token 统计与余额
• /x logs <环境名> / /x log <序号> — 查看近两日对局日志列表（如 /x#all logs <环境名>、/x#when:<日期> logs <环境名>）并获取下载链接
