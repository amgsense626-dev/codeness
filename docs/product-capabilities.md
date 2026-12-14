# CodeNess 产品能力与成熟度

本文描述所在源码提交的产品边界。构建身份以 `codeness --build-info` 中的包版本、完整 `Source revision`、`Working tree at build` 和 `Target` 为准；不要仅凭相同的 `--version` 标签推断两个二进制来自同一提交。

## 状态定义

| 状态 | 含义 | 晋级所需证据 |
| --- | --- | --- |
| `stable` | 表中列出的窄范围行为已在所在提交、所列平台和构建配置下实际验证。 | 可复核的真实构建或 CLI 行为检查通过；后续改动重新运行相应检查。 |
| `experimental` | 实现和入口已经存在，但所在提交缺少足以支持稳定承诺的目标环境端到端验证。源码审查、静态断言、历史结果或独立叶子测试不能单独使其晋级。 | 绑定提交的行为回归、目标平台验证及明确的服务/终端覆盖范围。 |
| `unsupported` | 当前产品明确拒绝、存在占位实现或不在支持范围内。调用失败不代表稳定能力回归。 | 需要单独的产品决策、实现和验证，不能仅删除拒绝分支后重新标记。 |
| `unwired` | 代码或独立测试可能存在，但生产路径没有调用方，用户不能把它当作已交付能力。 | 接入真实生产调用方，并验证从 CLI 到副作用的完整路径。 |

状态适用于所在提交。历史审计、旧 CI 记录和“测试目标编译成功”不是当前提交的动态验收结果。

## 证据快照与本地复现

下表的动态验证结论绑定 **`266bb8fd4b34d04d7f76d817c2b02f8419a68529`**。这些结果是在 Windows x64/MSVC 上本地逐步执行 [source workflow](../.github/workflows/source.yml) 及明确的补充检查所得，不代表 GitHub-hosted Actions 已运行。本文所在提交若不是该 SHA，这些结果只说明已验证提交的边界；后续提交必须按上述定义重新验证，不能把文档继承当作当前 SHA 验收。

| 绑定 `266bb8f` 的检查 | 结果与范围 |
| --- | --- |
| source workflow 的四道 Python 门禁 | 4/4 通过；在干净 detached checkout 执行，覆盖提交清单、可复现导出、文档清单和隔离 staging。 |
| Rust 1.100.1 source check / build | `cargo check --locked --all-features --lib --bins` 与 `cargo build --locked --all-features --bins` 通过；均为 Windows x64/MSVC debug 范围。 |
| CLI smoke 与产品元数据 | workflow 的完整 CLI smoke step 通过；开发树产品元数据测试使用该提交构建的真实 CLI 运行，15/15 通过。具体覆盖见下文验证入口。 |
| Rust 1.98.0 MSRV | `cargo +1.98.0 check --locked --all-features --lib --bins` 通过；这是源码编译检查，不是 MSRV 构建、运行或完整回归。 |
| 独立导出与 ZIP 回读 | 395 个 ZIP 成员逐项回读一致；该次 ZIP SHA-256 为 `38e61b04f6727e99c9f8c95ce53f2820f46a266e8445228c92db6f28a9dbb1cc`。 |

本地复现应从干净 detached `266bb8f` 原样执行 workflow 的四个 Python step，再在第四步创建的隔离 source 目录运行：

```powershell
cargo check --locked --all-features --lib --bins
$env:CODENESS_SOURCE_REVISION = '266bb8fd4b34d04d7f76d817c2b02f8419a68529'
$env:CODENESS_SOURCE_DIRTY = 'false'
cargo build --locked --all-features --bins
cargo +1.98.0 check --locked --all-features --lib --bins
```

随后原样执行 workflow 的 `Smoke-test the built source binary` step；ZIP 由 `scripts/archive-source.py` 对已验证导出树生成并回读。复现记录应保存完整源码 SHA、工作树状态、target 和二进制 SHA-256，不能只记录包版本。

同一提交的 quality run `20261213-161811-150` 还对专用 `rust/perf/cli-baseline/Cargo.toml` 的 debug/release 二进制，在 `--version`、`--build-info`、`--help` 三个工作负载各记录 5 次预热和 31 个正式样本。该入口不执行根 `build.rs`，编译身份由外部提供；结果只覆盖本机 CLI 整进程 fast-path 基线，不替代标准根包 release 验收，也不构成真实 provider 或 TUI 验收。开发树中的 `rust/perf/README.md` 给出复现命令。

## 能力矩阵（`266bb8f` 证据快照）

`stable` 只覆盖各行在上述快照中实际验证的窄范围行为。真实模型服务、交互终端和跨版本数据迁移未纳入这次稳定验证。

| 能力或边界 | 状态 | 当前依据与限制 |
| --- | --- | --- |
| Windows x64/MSVC 源码 debug check / build | `stable` | `266bb8f` 的 Rust 1.100.1 `cargo check --locked --all-features --lib --bins` 和 `cargo build --locked --all-features --bins` 实际完成；不覆盖 release 或其他 target。 |
| 单独 `--version`、混合参数版本查询、`--help` | `stable` | 该提交的真实 CLI 输出与包版本及内嵌帮助资产核对；兼容后缀保留。 |
| `--build-info` 构建身份 | `stable` | 核对该提交二进制的包版本、完整提交、构建时脏树状态、Rust target 和独立协议兼容版本。`unknown` 表示无法确定，不能解释为干净或来自某个提交。 |
| 本地 `install` / `install --force` 文件复制 | `stable` | 在隔离目录验证该提交二进制的首次复制、已有文件拒绝覆盖、显式强制替换和安装副本版本输出。只保证这些安装语义，不证明跨版本数据兼容。 |
| source-only 在线更新拒绝边界 | `stable` | 该提交二进制的 `update`、`--update`、`--upgrade` 均以退出码 1 拒绝且不写配置；在线更新能力本身为 `unsupported`。 |
| 交互式 TUI、ConPTY 与终端输入恢复 | `experimental` | 有实现和专项测试材料；`266bb8f` source 快照只覆盖非交互 CLI smoke，未做完整交互终端或 ConPTY 验收。 |
| `-p` 的 text / JSON / stream-json 会话 | `experimental` | 帮助和参数入口存在；该快照未调用真实模型完成端到端会话。 |
| `--strict-automation` / `CODENESS_STRICT_AUTOMATION` | `experimental` | 开发树有策略与合成进程回归，覆盖 workspace trust、项目及插件 hooks、MCP、headers helper、LSP、子进程环境、命令可调用性和 ConPTY；实际执行数、失败数和跳过原因以对应提交的 runner `summary.json` 为准。上述 source 快照不包含统一 runner 的通过结果；其他扩展来源与真实部署仍需对应验收。 |
| 文件读取、检索、编辑与 PowerShell/Bash 工具 | `experimental` | 生产实现存在，仍受权限、工作区信任、外部 `rg`/Bash 和模型工具调用能力影响；该快照未做完整代理任务验收。 |
| Anthropic Messages、OpenAI Chat Completions、OpenAI Responses | `experimental` | 三种协议入口已接通；该快照未对真实或模拟服务执行提供商兼容矩阵。其他源码适配器同样不能据此承诺稳定。 |
| 会话继续、恢复、压缩、项目规则、技能与 hooks | `experimental` | 入口存在；需要当前提交的持久化、恢复和扩展副作用验证。 |
| 项目级子代理、`agents` 配置与任务协作 | `experimental` | 与下方未接线的 `swarm` 模块是不同路径；不能把后者代码量作为协作能力成熟证据。 |
| MCP、插件、IDE 与外部扩展 | `experimental` | 配置和执行入口存在；服务端兼容性、凭据、权限及子进程环境需要在目标部署中复核。 |
| Remote Control `--spawn=same-dir` / `--spawn=session` | `experimental` | 主机构建与会话路径存在；该快照未连接实际 Remote Control 服务验收。 |
| 本地会话 `--worktree` | `experimental` | 与 Remote Control worktree 是不同功能；该快照没有端到端验收结果。 |
| 手动源码升级、备份与回滚流程 | `experimental` | 安装复制和更新拒绝已验证；每次升级仍需按版本审查配置、会话和依赖迁移，并实际验证备份恢复。 |
| 标准根包 release 构建 | `experimental` | `266bb8f` 的专用 perf release 构建及 fast-path 采样已完成，但未执行根 Cargo manifest 的 `cargo build --locked --release --all-features --bins`；专用测量不替代标准 release 验证。 |
| Windows ARM64、GNU target 和其他 target | `experimental` | 该快照只验证 `x86_64-pc-windows-msvc`，未交叉构建或运行其他 target。 |
| Rust 1.98.0 MSRV 源码 check | `stable` | `266bb8f` 的 `cargo +1.98.0 check --locked --all-features --lib --bins` 通过。该状态仅覆盖此编译检查，不断言 MSRV build、运行或完整回归。 |

## 明确不支持或仅占位

| 项目 | 状态 | 行为 |
| --- | --- | --- |
| macOS / Linux 构建 | `unsupported` | 源码有 Windows-only 编译门禁；`package.json` 也声明 `win32`。 |
| 自动在线更新、下载指定远端版本 | `unsupported` | source-only 构建没有配置 CodeNess 二进制发布传输；应从审查过的源码重新构建。 |
| `codeness up` / `rollback` 自动回滚 | `unsupported` | 当前是占位入口；回滚按 README 手工恢复备份，并单独处理源码、配置和会话兼容性。 |
| Remote Control `--spawn=worktree` | `unsupported` | 在启动子会话前明确拒绝，使用 `same-dir` 或 `session` 也只能按 `experimental` 对待。 |
| `--permission-mode auto` 常规审批流程 | `unsupported` | 当前缺少对应 approval engine；不能把参数可解析当成流程可用。 |
| 操作系统级沙箱 | `unsupported` | 工具列表、权限审批和工作区信任不构成 OS 隔离；需要隔离时使用适当的低权限账户、容器或虚拟机。 |

## 已存在但未接线的模块

| 模块或叶子能力 | 状态 | 边界 |
| --- | --- | --- |
| `swarm` 队友编排与队友轮次循环 | `unwired` | 主模块会编译它，但生产主循环和工具路径没有完成接线；不等于所有子代理功能都未接线。 |
| 独立 `ccr_client` 适配器 | `unwired` | 没有生产构造方；其他明确实现的 bridge/CCR 路径需分别评估。 |
| 启动时 `telemetry` / Perfetto 初始化 | `unwired` | 没有启动调用和安装结果消费者；这一结论不替代对其他诊断或分析路径的审查。 |
| `remote_settings_sync` 远端抓取与写入 | `unwired` | 本地缓存读取与远端 fetch 是不同路径，不能因缓存读取存在而宣称同步已接通。 |
| Async token-count response 限制叶子 | `unwired` | 独立响应测试存在，但生产模块没有声明或调用；保留开发候选和独立叶测试，当次发现及通过数量以开发树测试输出或 runner `summary.json` 为准，不纳入生产 source payload，也不证明计数主路径已采用该叶子。 |
| Files API POST-success metadata response 限制叶子 | `unwired` | 独立响应策略未接入生产 Files API 上传调用方，也不是二进制下载上限。 |

## 验证入口与升级规则

在完整开发 checkout 中，`tests/test_product_metadata.py` 提供两类检查：

- 默认检查元数据、文档合同，并在有 `rustc` 时直接编译和执行 `build.rs`，覆盖显式 source revision、无 Git archive、linked worktree、脏树与 target 注入。
- 设置 `CODENESS_TEST_BINARY` 后运行真实 CLI smoke。需要精确提交验收时，同时设置 `CODENESS_EXPECTED_SOURCE_REVISION`、`CODENESS_EXPECTED_SOURCE_DIRTY` 和 `CODENESS_EXPECTED_TARGET`。

source archive 按发布边界不包含 `tests/`，因此上述 Python 文件是开发树入口。归档收件人应直接运行已构建二进制的 `--version`、`--build-info`、`--help`、`install` 和更新拒绝路径，并按随附 manifest 与审查记录核对文件和提交；GitHub source workflow 会在隔离 staging 中自动执行这些 CLI smoke。

严格自动化的策略和真实进程回归同样属于开发树，由统一 runner 在构建当前提交的二进制后执行；测试数、失败数和跳过原因以该次运行的 `summary.json` 为准。插件进程测试覆盖 stdio/远程 MCP、headers helper、LSP 和 SessionStart hook 的信任门，并验证 trusted 与默认兼容模式能够执行这些合成扩展；另有 print／初始 prompt 的内建命令可调用性与兼容路由对照。

完整 TUI、提供商、权限、会话和扩展行为仍需独立开发树中的对应回归。源码发布树关闭 Rust 测试目标，不能把零测试成功或本文件的矩阵当作全产品回归证明。

能力状态变化必须与生产调用方、目标环境测试和本文件在同一提交更新。新增“已实现”描述时，也要区分实现存在、生产可达和当前提交验证通过这三个层次。
