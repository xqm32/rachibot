📖 rachibot 使用指南

所有命令均以 /x 开头，下文示例直接复制就能用。

【10 秒上手 4 个最常用写法】
• /x/g 帮我总结今天的新闻 — 问指定模型（默认路由可用 /x 正文）
• /x/g> 接着上一句继续聊 — 带 > 自动接上对话记忆
• /x/g#vs:c 对比这两种架构 — #vs:模型 同题 PK（可加 #judge:模型 评审）
• /x#links https://example.com 总结正文 — 抓取链接正文再交由 AI 总结

💡 发 /x help 查看分类速览 · /x help <分类|命令> 查明细 · /x help full 看完整手册 · /x help <问题> 问 AI

【一、AI 对话与消息语法】
消息结构：/x[/模型名][#标签][<N>|>] 正文（Header 内不能有空格，第一个空白字符后全是正文）

1. 模型路由与多模型
• /x 正文内容 — 使用默认模型（/）对话，例如：/x 今天天气怎么样
• /x/别名 正文 — 指定模型别名，例如：/x/c 用 Rust 写一个并发队列
• /x/提供商/模型 正文 — 直连指定模型，例如：/x/gemini/gemini-2.5-pro 或 /x/deepseek/deepseek-flash 解释这段代码
• /x<12> 正文 — 携带最近 N 轮记忆（0~42，默认 7），例如：/x/g<15> 接着讨论
• /x#标签 正文 — 挂载预设提示词或标签路由，例如：/x/g#concise 总结下文
• /x#vs:模型 — 多模型同题并发作答（加 #judge:模型 自动裁判），例如：/x/g#vs:c#judge:o 比较 Rust 和 Go
• /x#memo — 生成成功后自动归档到 Memos，例如：/x/g#memo 整理旅行清单
• /x# 内容 — 井号加空格转义，跳过内置命令直接发给 AI（例：/x# clear、/x/g# clear）

2. 链接抓取与流式输出
• 网页抓正文 — 消息或引用带链接时加 #links 自动抓取网页/PDF（如 /x/g#links），搭配 #cheerio 或 /x pref cheerio on 提取纯净正文
• 流式推送 — `curl` 请求携带 Accept: text/event-stream 时实时输出 SSE 事件流；Telegram / Discord 会流式渐进编辑消息

3. 上下文与偏好切换
• /x clear — 清空当前会话记忆
• /x context [on|off|<N>|clear] — 查看当前记忆（#raw 看 JSON），或开启/关闭默认上下文、设置轮数（0~42）、清空记忆
• /x lang [zh|en|reset] — 切换会话默认语言（默认 zh）；单次消息可用 /x#en / /x#zh 覆盖
• /x pref [context|cheerio|length|lang|reset] [值] — 查看或修改当前生效偏好（/x pref reset 重置，/x#raw pref 看 JSON）

【二、配置、运维与 Memos】
• /x set <键名> <内容> — 设置别名（/g）、预设标签（#tag）或配置（$cfg），支持回复消息写入
• /x get <键名> / /x history [键名] [序号|rollback <序号>] / /x ls [/|#|$|kv]（支持 #all）— 读取配置、全库最近变更/单键版本与回滚、按类别浏览已存条目（$ 值自动脱敏）
• /x del <键名> — 删除指定键值配置
• /x memo <内容> · /xm — 创建 Memos 笔记；回复 Memos 链接发 /x memo 或 /xm 查询内容与后台状态
• /x links [链接] — 查看提取到的链接或抓取预览（支持 #raw / #cheerio）
• /x status / /x models / /x usage / /x credits / /x ly — 运行时长与 SQLite 状态、可用模型（#gemini / #deepseek / #price / #raw）、用量与账户余额（credits 支持 #deepseek）
• /x logs <环境>（#all / #when:<日期>）· /x log <序号> — 检索 S3 对局日志并生成预签名下载链接
• /x ping / /x echo <文本> / /x labels / /x tags / /x snapshot — 连通性、回显与请求调试

【三、协作效率（待办 · 投票 · 语录）】
• /x todo [群待办加 #group] [自然语言指令] — 不带文字直接查看待办清单（0 延迟，支持 #all / #done / #raw）；附带自然语言、回复消息或图片时直接交给 LLM 智能增删改查/拆解/规划（加 #preview 预览变更，快捷：/x td、/x 待办）
• /x vote <主题> | <选项1> | <选项2>...（或换行分条）· /x vote <序号>（0 撤票）· /x vote close — 发起/参与/结束群投票（#anon 匿名，#multi 多选，#force 强制）
• /x quote [add|rm|list|关键词] — 群语录库随机抽签、回复发 /x quote 直接收录与检索

【四、行情、天气与极客资讯】
• /x $代码 / /x watch [add|rm|list|clear] — 实时美/A/港股、指数与加密行情（$NVDA、$00700、$600519、$btc）及自选列表（/x w）
• /x fx [金额] <源币种> [to] <目标币种> — 实时外汇换算（如 /x 100 usd to jpy）
• /x weather <城市>（或 /x 天气 <城市>）— 实时气温与未来 3 天预报
• /x news [v2ex|hn|gh] [提问] — V2EX / Hacker News / GitHub 热榜速览或 AI 摘要（/x 热榜）
• /x arxiv <论文ID/URL> [提问]（#pdf / #card）— arXiv 论文摘要卡或 AI 精读（/x paper、/x 论文）
• /x bv <BV号/B站链接> [提问] · /x wiki <词条> [| 提问] · /x xkcd [期号]（#random / #image）— B 站视频 / 维基百科 / xkcd 漫画

【五、开发者工具】
• /x calc <数学表达式> · /x cidr <IP/前缀> · /x cron <5段式> — 安全表达式计算（支持 0x/0b/GiB）、子网划分与 Cron 触发预览
• /x jwt <Token> · /x b64 <e|d> <内容>（或 b64e / b64d）· /x hash [sha256|sha384|sha512|crc32] · /x uuid [v4|v7] [数量] — 编解码与摘要工具
• /x time [城市|时区|时间戳|now] · /x ip <IP>（#z）· /x resolve <域名> · /x tls <域名[:端口]> — 全球时钟、IP 归属、DNS 与 TLS 证书检测
• /x gh <owner/repo> · /x pkg <npm|pypi|crate|go> <包名> · /x tldr [平台] <命令> · /x pick / /x roll [XdY+Z] / /x jrrp · HTTP 状态码 3 位数字看 http.cat

【六、游戏、赛事与 ACG】
• /x hoyo [游戏] [分类] [天数]（#bp / #banner / #all / #raw）— 米哈游全系游戏活动/大月卡/卡池倒计时日历（/x mhy）
• /7s <卡牌> / /card <card> · /x decks（/xd）· /x rooms（/xr）· /x guyu（/x gy）· /x pv [force|info] — 原神七圣召唤查卡渲染、推荐牌组、在线房间、谷雨 PR 与 PioVision 资源刷新
• /x steam <游戏/AppID/链接> · /x free（/x 喜加一）· /x bgm <关键词> — Steam 价格评分在线数、Epic 免费游戏与 Bangumi 条目
• /x match [lol|cs|val] [日期] · /x lol [筛选] [日期]（#gaming/#last/#news/#detail）· /x lolm / /x csm / /x valm — 赛事赛程与 AI 战报复盘
