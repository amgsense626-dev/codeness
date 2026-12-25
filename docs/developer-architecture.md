# CodeNess 架构概览

本文说明开发树中 CLI 的主要数据流和状态边界。它是定位实现的入口，不是端到端能力验收；功能成熟度与验证范围见[产品能力与成熟度](product-capabilities.md)。

## 启动与模式分流

`rust/main.rs` 的 `main` 完成进程初始化，`run_with_argv` 负责参数重写、兼容帮助、后台/远程等快速路径和子命令分派。预解析决策在 `rust/startup_dispatch.rs`，进程环境保护在 `rust/startup_environment.rs`。

普通会话在同一入口组装配置、模型运行时、API 客户端、工具注册表、权限、hooks 和会话存储。无提示词的交互模式进入 `rust/tty.rs`；`-p`、流式输入和 SDK transport 走各自的非交互循环。`rust/lib.rs` 只公开少量复用模块，主要 CLI 编排仍在二进制 crate 中。

## 一个对话回合

```text
TUI / headless input
        |
        v
slash dispatch -> Action, local UI operation, or model prompt
        |
        v
session messages + ApiClient::stream_rich
        |
        v
provider transport -> normalized stream events / tool calls
        |
        v
ToolRegistry -> hooks and permission decision -> approval -> execution
        |
        v
tool result appended to the turn; stop, continue, cancel, or report error
```

- `rust/api.rs` 持有 `ApiClient`、请求配置和流式响应处理；`rust/provider_types.rs` 区分协议家族。`stream_rich` 输出规范化增量事件。部分输出后出错不能当作成功回答提交。
- `rust/main.rs` 的 `ToolRegistry` 组合内置工具、MCP、hooks、工作区和会话运行时。`rust/tool_loop.rs` 负责权限决策后的工具分派；`rust/permissions.rs` 是规则与模式的核心，不把工具批准等同于操作系统隔离。
- `rust/session.rs`、`rust/session_jsonl.rs` 和 `SessionState` 管理会话身份、消息持久化、恢复和会话级统计。恢复会话时，运行中模型、会话 ID 与持久化记录必须保持一致。
- `rust/model_runtime.rs` 和 `rust/model_catalog.rs` 提供模型目录与选择；`rust/model_tiers.rs` 处理模型档位。选择模型后需要更新实际 API 客户端，而不只是界面标签。

## 交互宿主与线程边界

TUI 不直接拥有整个会话。它通过 `InteractiveRequest` 向 `InteractiveHost` 请求动作，并以 `HostTicket` / `InteractiveReply` 关联回复。`rust/async_host.rs` 提供 channel、回复槽和 worker 生命周期辅助；请求 ID 不是传输顺序或完成顺序的保证。

当前交互宿主还在统一线程模型。文档不将某次 `/model` 修复中的临时转发线程视为稳定接口。修改这里时应遵守以下不变量：

1. TUI 在模型回合期间仍能接收键盘输入；本地 slash 联想和适合忙碌期执行的命令不能被全局 busy 标志禁用。
2. 每个请求都有回复、错误、取消或宿主关闭的可观察终态。worker panic、channel 断开和关闭不能留下无限等待。
3. `commands::SlashRuntime` 与 MCP `ELICITATION_SURFACE` 是线程局部状态。主线程安装的值不会自动出现在 worker；需要的 session、model、权限、hooks 和 responder 必须显式传递或同步刷新。
4. MCP 无 UI surface 时采用明确的拒绝/取消策略。交互 worker 使用信任门控后的 hooks 和 TUI responder，不得意外退回 headless 默认行为。
5. 模型或 effort 的选择需要同一事实来源。忙碌期的界面可以先展示目录，但实际切换必须作用于后续回合使用的客户端，并避免在活跃流请求中并发改写配置。
6. 终端 raw mode、备用屏幕、鼠标和粘贴模式由生命周期 guard 恢复。正常退出、错误、取消和 panic 都应走清理路径。

## TUI 绘制

`rust/tty.rs` 协调输入状态机和宿主请求；`rust/tty/` 下的模块分别处理编辑器、命令候选、弹窗、转录、viewport 和 live band。

- `session_viewport.rs` 负责转录内容的可见区域与缩进。
- `live_band_layout.rs` 负责忙碌状态、上下文信息、输入框和状态栏所占行数。
- `submit.rs`、`composer_input.rs` 和 `ui.rs` 分别参与提交分类、按键处理和候选展示。

修改布局时，以完整终端高度和实际 ANSI 帧验证，不只测试一行字符串。忙碌输入、弹窗和状态区共用底部空间，修复多余空行不能把候选或错误提示裁掉。

## MCP 与扩展

`rust/mcp/legacy.rs` 仍包含 stdio、HTTP、SSE、WebSocket transport，以及 JSON-RPC、OAuth 和 elicitation 的较多实现；`rust/mcp/mod.rs` 是组合入口。配置中存在服务不代表已经批准使用，调用还要经过工作区信任、headers helper 和权限策略。

插件、skills、hooks 和自定义 agent 分别有自己的加载入口。新能力必须同时审查：CLI 入口、工具广告、权限 gate、实际 dispatch、持久化与测试。只有定义文件或参数解析不代表端到端已接线。

## 修改边界

- 启动与回合编排集中在 `rust/main.rs`，改动前先定位生产调用点，避免在兼容分支复制新逻辑。
- 不通过全局 busy、thread-local 或环境变量隐式替代请求上下文。必须保留的兼容槽要有明确安装、刷新和恢复生命周期。
- 为失败、取消和关闭增加测试时使用 channel 或屏障同步；不要依赖固定 sleep 证明调度顺序。
- 大型模块拆分应一次只移动一个子域，并保持序列化格式与公开行为不变。
- 测试收据必须绑定实际源码快照。工作树包含未提交改动时，单独的 HEAD SHA 不能完整标识被测输入。

开发命令、存储规则和导出边界见[贡献指南](../CONTRIBUTING.md)。开发 checkout 中的完整 runner 契约见 `tests/README.md`；该目录不在精简源码发布树中。
