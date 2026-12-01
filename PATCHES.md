# 当前补丁

基线：`upstream/main` @ `51f4ce239`（v0.10.6）
版本：`0.10.6+custom.55`
补丁数：**25**

只列当前实际保留的补丁。每条的原理、改动文件和验证记录在对应提交里；删除/合并历史查 `git log`。

| # | 类型 | 摘要 | 当前提交 |
| --- | --- | --- | --- |
| 2 | fix | 内核忙时等待更久（5s → 30s） | `d0f706b20` |
| 4 | fix | 分离进程不再弹出控制台窗口 | `2f2311b4c` |
| 5 | feat | 每个被接纳的 turn 前运行 turnHook | `f8852f32a` |
| 6 | feat | 运行结束后通过 stopHook 写回（含原 #7 的 spawn 时序修复） | `20197e1a8` |
| 8 | feat | 用 updateGuard 拦截自更新 | `4a2ba9024` |
| 11 | feat | 新增 clean-kernel-state 命令 | `3ced92f23` |
| 12 | fix | 流空闲超时：chunk 120s 无数据记为超时连接的失败（空回复自动重试已交还上游 #3968） | `15888c69b` |
| 13 | fix | 子代理对被注入的消息沉默时通知父代理重新派活 | `22733b510` |
| 14 | fix | 停滞通知只发给父代理一次 | `5a1c08034` |
| 15 | fix | 收养无 bootstrap 记录的 kernel venv | `6d95b0b2f` |
| 17 | fix | 推理档位一路带到线上 | `14110074d` |
| 19 | feat | 新增 session clean 清理空会话 | `34e84ad1c` |
| 20 | fix | refine 的 passthrough 头改为合并而非整表覆盖 | `e4bf4a5d8` |
| 26 | fix | RPC 的 lease 探测移出 tokio 运行时（含原 #27 的心跳与阈值压缩） | `501387386` |
| 28 | fix | daemon 把 provider 头贴到 `Model` 上给直连接缝用 | `420faff70` |
| 29 | fix | refine 请求保持机器可解析，失败时透出 provider 原话 | `56a8048ae` |
| 30 | fix | refine 的空回复在解析错误里点名 | `2e6f89048` |
| 31 | fix | provider 报错不再被当成空回复重试；refine 不再压低输出预算 | `160a69ee9` |
| 33 | feat | ACP：Python cell 按代码首行命名，并上报上下文用量 | `87fd5c9f9` |
| 37 | feat | MCP 调用默认超时：全局设置 `mcpCallTimeoutMs`，server 自带的 `callTimeoutMs` 优先 | `10e0da5f8` |
| 38 | feat | MCP stdio 的 `env` 支持字面值（`{"value": ...}` 与 `--env-value CHILD=VALUE`） | `cffcd4703` |
| 39 | fix | `python_repl` 的 per-call 超时上限跟随会话的 `pythonCellTimeoutMs` | `3c92530db` |
| 40 | feat | 恢复 Hindsight 记忆（隐藏 hook，见 `docs/hindsight-hook.md`） | `5b963f51f` |
| 43 | feat | Hindsight 冷启动：后台 bank/页面/Git seed 与结构 survey | `47db1f8db` |
| 44 | fix | Hindsight 冷启动：既有会话按 trigger version 补跑一次 | `95104aaa3` |
