# 补丁清单（实时）

本文件只描述 **当前 `custom` 分支相对上游基线的补丁**，以 HEAD 为准。补丁被移除
或合并进上游后，对应条目直接删除，不保留历史（历史见 `git log upstream/main..custom`）。

每条的原理、改动文件与验证记录都在提交正文里（`git log -1 <hash>`），这里只留
一行说清它做了什么。

- 基线：`upstream/main` @ `f0b185074`（2026-11-30；上一个同步点是 `546aacfa3`）。
  本轮带入 3 个上游提交：Remove scoped models (#4316)、session model prompt rebuild
  (#4317)、TUI python-card diff toggle (#4318)；仍无新稳定版。
- 2026-11-30 瘦身：日常同步线移除全部 TUI 补丁和 `#35/#36`。上游 #4316 删除了 scoped
  models；本分支不再保留 `visibleModels` / `thinkingLevels`，settings 里的旧键会被忽略。
  完整历史保留在 tag `custom-full-20261130`（`1bd8cb544`），不参与日常同步。
- 编号保持历史值；空号是已删除或合并项，便于旧记录交叉引用。
- 当前保留 Hindsight hooks、updateGuard、MCP/python 超时、daemon/RPC 可靠性等核心补丁。

| # | 提交 | 类型 | 摘要 |
| --- | --- | --- | --- |
| 2 | `c9d907c9f` | fix | 内核忙时等待更久（5s → 30s） |
| 4 | `0add3bba3` | fix | 分离进程不再弹出控制台窗口 |
| 5 | `9b970bd23` | feat | 每个被接纳的 turn 前运行 turnHook |
| 6 | `5c6e1a1d1` | feat | 运行结束后通过 stopHook 写回（含原 #7 的 spawn 时序修复） |
| 8 | `b79ca85c8` | feat | 用 updateGuard 拦截自更新 |
| 11 | `cb5a4efa5` | feat | 新增 clean-kernel-state 命令 |
| 12 | `e5aba4912` | fix | 流空闲超时：chunk 120s 无数据记为超时连接的失败（空回复自动重试已交还上游 #3968） |
| 13 | `a351b129f` | fix | 子代理对被注入的消息沉默时通知父代理重新派活 |
| 14 | `90aa0f31f` | fix | 停滞通知只发给父代理一次 |
| 15 | `a32854473` | fix | 收养无 bootstrap 记录的 kernel venv |
| 17 | `e18ba2710` | fix | 推理档位一路带到线上 |
| 19 | `2b7796350` | feat | 新增 session clean 清理空会话 |
| 20 | `63a298ccd` | fix | refine 的 passthrough 头改为合并而非整表覆盖 |
| 26 | `e59f732c6` | fix | RPC 的 lease 探测移出 tokio 运行时（含原 #27 的心跳与阈值压缩） |
| 28 | `f77d164f5` | fix | daemon 把 provider 头贴到 `Model` 上给直连接缝用 |
| 29 | `7636380ba` | fix | refine 请求保持机器可解析，失败时透出 provider 原话 |
| 30 | `23831c2bc` | fix | refine 的空回复在解析错误里点名 |
| 31 | `052a8e85d` | fix | provider 报错不再被当成空回复重试；refine 不再压低输出预算 |
| 33 | `f01fb6025` | feat | ACP：Python cell 按代码首行命名，并上报上下文用量 |
| 37 | `d3a483da6` | feat | MCP 调用默认超时：全局设置 `mcpCallTimeoutMs`，server 自带的 `callTimeoutMs` 优先 |
| 38 | `76e5db293` | feat | MCP stdio 的 `env` 支持字面值（`{"value": ...}` 与 `--env-value CHILD=VALUE`） |
| 39 | `91f760c8b` | fix | `python_repl` 的 per-call 超时上限跟随会话的 `pythonCellTimeoutMs` |
| 40 | `eff81f736` | feat | 恢复 Hindsight 记忆（隐藏 hook，见 `docs/hindsight-hook.md`） |

## 已删除/不再维护

- **全部 TUI 补丁**：`#1 #3 #9 #10 #16 #18 #21 #22 #23 #25 #32 #34 #41 #42 #43 #44 #45 #46 #47 #48 #49 #50`。
  日常同步线使用上游原生 TUI；需要旧界面时 checkout `custom-full-20261130`。
- **`#35/#36`**：`visibleModels` / `thinkingLevels`。上游 #4316 已删除 scoped models，
  本分支选择放弃这层过滤；settings 中的旧键保留无害，但不再生效。
- **旧 `#7/#27/#36`**：分别并入 `#6/#26/#35`；`#24` 为上一轮删除的纯格式化/CI 噪声。

## 版本号

| 版本 | 说明 |
| --- | --- |
| `custom.53` | 同步上游到 `546aacfa3`（15 个提交），重放全部本地补丁并修正测试字段。 |
| `custom.54` | 瘦身线：基线 `f0b185074`（3 个上游提交），删除全部 TUI 与 `#35/#36`，保留 Hindsight/updateGuard/MCP/daemon 补丁。 |

## 维护提示

- rebase 前先把完整历史打成 tag 并推送；本轮的 `custom-full-20261130` 就是回退点。
- 表里的 hash 会被 rebase 重写。按英文提交标题重新定位，不要用中文摘要 grep。
- 只保留“外部客户端会消费”的 core/daemon 补丁；TUI 变更默认不进主干。
- Windows 已知基线：A2A 两个 child-agent 测试会挂，纯上游也挂；不要把它当同步回归。
- 上游 `f0b185074` 在 Windows debug 下跑 `-p` / `eval_composition_e2e` 会栈溢出；纯上游同二进制已复现，release 构建正常。
