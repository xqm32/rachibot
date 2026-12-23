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
• 流式推送 — curl 请求携带 Accept: text/event-stream 时实时输出 SSE 事件流；Telegram / Discord 会流式渐进编辑消息

3. 上下文与偏好切换
• /x clear — 清空当前会话记忆
• /x context [on|off|<N>|clear] — 查看当前记忆（#raw 看 JSON），或开启/关闭默认上下文、设置轮数（0~42）、清空记忆
• /x lang [zh|en|reset] — 切换会话默认语言（默认 zh，Discord 默认 en）；单次消息可用 /x#en / /x#zh 覆盖
• /x pref [context|cheerio|length|lang|reset] [值] — 查看或修改当前生效偏好（/x pref reset 重置，/x#raw pref 看 JSON）
