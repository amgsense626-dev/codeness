# CodeNess

**在终端里读代码、改代码、运行命令的 Rust 原生 AI 编程助手。**

[![Source CI](https://github.com/amgsense626-dev/codeness/actions/workflows/source.yml/badge.svg?branch=main)](https://github.com/amgsense626-dev/codeness/actions/workflows/source.yml)

CodeNess 把模型对话和本地开发工具放在同一个工作流中。你描述任务，它可以查找文件、阅读实现、编辑代码，并调用命令行工具完成构建与测试；你可以在过程中继续补充要求、审查改动，或将不同子任务交给子代理处理。

它既提供交互式终端界面，也提供面向脚本的非交互模式。通过 Anthropic Messages、OpenAI Chat Completions 或 OpenAI Responses 协议，你可以选择模型服务，而不把开发流程绑定在某一家模型上。

> **项目状态：持续开发中，当前面向 Windows。** 本仓库发布 Rust CLI 源码及构建必需文件，需要自行编译；不是 Anthropic 或 OpenAI 的官方产品。模型服务、API 凭据及相应费用由使用者自行配置和承担。

[快速开始](#快速开始) · [使用示例](#使用示例) · [模型接入](#模型接入) · [权限与数据](#权限与数据) · [开发与构建](#开发与构建) · [源码升级与回滚](#源码升级与回滚)

## 能做什么

| 能力 | 用途 |
| --- | --- |
| 仓库阅读与检索 | 按文件名或内容查找代码，梳理模块关系，定位问题涉及的实现。 |
| 文件编辑与命令执行 | 读取、创建和修改文件，调用 PowerShell / Bash，以及项目已有的构建、测试工具。 |
| 子代理协作 | 把代码探索、分析等子任务交给独立子代理，汇总结果继续工作。 |
| 会话与上下文管理 | 继续或恢复已有会话；对长对话进行上下文压缩。 |
| 项目规则与技能 | 加载项目指令和技能，为不同仓库提供专门的工作方式。 |
| MCP 扩展 | 接入 MCP 服务，在已配置的权限范围内使用外部工具。 |
| 自动化输出 | 使用 `-p` 单次执行，选择文本、JSON 或流式 JSON 输出。 |

上表是功能入口概览，不表示这些能力都已达到稳定成熟度。本次只将实际构建与 CLI smoke 覆盖的窄范围行为标为 `stable`；模型、TUI、工具、MCP 等端到端能力仍需按目标环境验证。详见[产品能力与成熟度](docs/product-capabilities.md)。

陌生仓库的自动化运行可显式使用 `-p --strict-automation`，或设置 `CODENESS_STRICT_AUTOMATION=1`。严格 headless 对未受信任工作区限制项目 hooks、项目/local headers helper 和未批准 MCP，并按 `CODENESS_SUBPROCESS_ENV_ALLOWLIST` 过滤 MCP、hooks、shell 与 LSP 子进程继承的敏感环境变量；allowlist 可用逗号、分号或空白分隔变量名。兼容模式下，MCP、hooks 和 LSP 子进程会清理继承凭据，prompt/plugin shell expansion 默认清理；交互式 Bash/PowerShell 只有设置 `CLAUDE_CODE_SUBPROCESS_ENV_SCRUB=1` 才清理。按工具显式配置给子进程的环境变量仍可能重新加入。权限和子进程策略不等同于操作系统沙箱。

结构化文件工具会解析工作区路径并检查符号链接，但这是应用层的路径约束：检查和文件操作不是原子步骤，同一用户下的并发文件系统改动仍可能形成竞态，也不构成操作系统隔离。文件检索需要 [ripgrep](https://github.com/BurntSushi/ripgrep)，可加入 `PATH` 或用 `CODENESS_RIPGREP_PATH` 指定 `rg.exe`；Bash 命令需要可用的 Bash 环境。工具能否使用还取决于会话设置、权限和模型端的工具调用能力。

## 快速开始

以下命令使用 **PowerShell**。

### 1. 准备环境并编译

- Windows，当前 CI 验证 Windows x64 / MSVC 构建。
- [Rust](https://rustup.rs/)：仓库通过 `rust-toolchain.toml` 固定 Rust **1.100.1**。
- Visual Studio Build Tools：安装「使用 C++ 的桌面开发」及 Windows SDK。
- Git，以及已加入 `PATH` 的 `rg.exe`。

```powershell
git clone https://github.com/amgsense626-dev/codeness.git
cd codeness

# 将 Cargo 缓存、target 和临时文件统一路由到指定存储目录。
. .\scripts\disk.ps1 -StorageRoot E:\codeness\test -Initialize -CheckOnly
git rev-parse HEAD
cargo build --locked --release --bin codeness

$targetDir = (cargo metadata --locked --no-deps --format-version 1 | ConvertFrom-Json).target_directory
$cliPath = Join-Path $targetDir 'release\codeness.exe'
& $cliPath --version
& $cliPath --build-info
& $cliPath --help
$env:Path = "$(Join-Path $targetDir 'release');$env:Path"
```

上面的命令直接检查 Cargo target 目录下的 `release\codeness.exe`，最后一行只为当前终端设置 `PATH`。`--version` 显示 `CodeNess Legacy` 是[兼容行为](#版本与帮助)。构建 CLI 不需要 Node.js 或 npm。首次 release 编译可能较久，开发时可先使用下文的快速检查命令。

**可选：安装到用户目录。** 首次安装运行 `& $cliPath install`，将当前程序复制到 `%USERPROFILE%\.local\bin\codeness.exe`。可在安装前用 `$env:CODENESS_INSTALL_DIR = 'D:\tools\codeness'` 指定其他目录。将安装目录加入用户 `PATH`，新开 PowerShell，用 `Get-Command codeness -All` 确认优先运行的是安装副本。

若希望助手使用 PowerShell 执行命令，在启动前启用该工具（默认不开放）：

```powershell
$env:CLAUDE_CODE_USE_POWERSHELL_TOOL = '1'
```

启用工具不会自动批准命令执行，仍受会话权限控制。

### 2. 连接模型

先选择一种协议，设置服务地址、凭据和模型 ID。下面是 Anthropic Messages 的配置示例；尖括号内的值需要替换，不要原样执行。

```powershell
$env:CODENESS_API_KEY = '<你的 API Key>'
$env:CODENESS_PROVIDER = 'anthropic'
$env:CODENESS_API_FORMAT = 'anthropic'
$env:CODENESS_BASE_URL = 'https://api.anthropic.com'
$env:CODENESS_MODEL = '<该服务可用的 Claude 模型 ID>'
```

这些设置对当前终端及其启动的程序有效，不会自动保存为系统设置。已有 provider profile 可能另行绑定服务地址和凭据；需要明确指定协议、地址和模型时，使用[命令行参数或配置文件](#模型接入)。

### 3. 在项目里开始工作

进入你要处理的项目目录，再启动 CodeNess：

```powershell
cd E:\path\to\your-project
codeness
```

例如，输入：

> 先阅读项目结构，解释入口和主要模块，不修改文件。

或者：

> 定位这个错误的原因，先给出修复方案，经我确认后修改，并运行相关测试。

## 使用示例

下面的示例使用当前终端已配置的模型服务。

### 单次提问与脚本调用

```powershell
# 输出回答后退出
codeness -p '解释当前项目的启动流程，列出关键文件。'

# 将默认内置工具范围缩减为读取与检索，适合先了解陌生项目
codeness -p '梳理配置加载流程，不修改文件。' --tools=Read,Glob,Grep

# 输出机器可处理的结果
codeness -p '概括当前项目的主要模块。' --output-format json

# 输出流式事件；stream-json 需要同时启用 verbose
codeness -p '解释当前目录的代码结构。' --output-format stream-json --verbose
```

`--tools` 控制会话可用的内置工具，不等同于操作系统沙箱，也不用于排除已配置的 MCP 工具。`--allowed-tools` 是预授权，不是排他白名单。脚本运行没有交互式审批界面时，不能假定所有工具都会获准执行；只在可信目录中使用 `-p`。

### 继续之前的工作

```powershell
# 继续当前目录最近的会话
codeness -c

# 按会话 ID 恢复
codeness --resume '<会话 ID>'
```

需要选择会话时，在交互界面中输入 `/resume`。

### 扩展工具与工作方式

可以使用项目指令文件（如 `CLAUDE.md`）、规则和技能提供仓库约定，也可以配置 MCP 服务扩展工具。先查看相关入口：

```powershell
codeness agents --help
codeness mcp --help
```

MCP 服务可能运行本地进程或访问远端系统，只接入可信服务，并检查其配置、凭据和权限。
`codeness mcp list <config.json>` 会启动文件中配置的 stdio 服务以执行健康检查；对只读查看，请用 `codeness mcp get <config.json> <服务名>`。

项目级自定义 agent 可放在 `.codeness/agents/`，技能文件采用 `.codeness/skills/<技能名>/SKILL.md` 结构。MCP 也可以从文件显式加载，配置顶层使用 `mcpServers`：

```powershell
codeness --strict-mcp-config --mcp-config .\mcp.json
```

`--strict-mcp-config` 排除其他自动发现的 MCP 配置，不绕过企业策略或工具权限。
Provider 请求取消后，调用方可先返回，但 Windows 上的底层阻塞网络操作可能继续占用最多 32 个有界 transport worker，直到 socket I/O 结束或请求 timeout；worker 满载时新请求会失败并提示 capacity exceeded。

## 模型接入

三种常用 API 协议通过 `--api-format` 选择；`--model` 填服务实际接受的模型或部署 ID。下面的命令同时指定 `--provider`，避免沿用其他协议家族的设置；它的值是协议家族名，不是已保存的 profile ID。

| 协议 | `--api-format` | 常见用途 |
| --- | --- | --- |
| Anthropic Messages | `anthropic` | Anthropic API 或实现相同协议的服务。 |
| OpenAI Chat Completions | `openai` | OpenAI 或提供 Chat Completions 接口的兼容服务。 |
| OpenAI Responses | `openai-responses` | 提供 Responses 接口的服务。 |

例如，使用 OpenAI Chat Completions：

```powershell
$env:CODENESS_API_KEY = '<该服务的 API Key>'
codeness --provider openai --api-format openai --base-url 'https://api.openai.com/v1' --model '<可用模型 ID>'
```

使用 Responses 时，将协议切换为 `openai-responses`：

```powershell
codeness --provider openai-responses --api-format openai-responses --base-url 'https://api.openai.com/v1' --model '<支持 Responses 的模型 ID>'
```

第三方兼容服务可以替换 `--base-url`，地址应使用该服务说明的 API 根路径，而不是直接填 `/chat/completions` 或 `/responses`。远端服务须使用 HTTPS，localhost 可用 HTTP。不同服务的工具调用、推理参数、流式响应和上下文限制可能不同；接口兼容不代表所有能力完全一致。

> 模型 ID、推理能力和上下文窗口由服务端决定。源码中的其他适配器也不意味着所有平台都经过完整集成验证。

### 将服务配置与凭据来源绑定

长期使用时，可以把配置写入默认的 `%USERPROFILE%\.codeness\config.json`，或另存为文件并通过 `--settings .\provider.json` 加载。以下是 OpenAI 配置示例，**文件中只记录环境变量名，不保存密钥本身**：

```json
{
  "current_provider_id": "my-openai",
  "providers": [
    {
      "id": "my-openai",
      "provider": "openai",
      "api_format": "openai",
      "base_url": "https://api.openai.com/v1",
      "model": "<可用模型 ID>",
      "api_key_env": "OPENAI_API_KEY"
    }
  ]
}
```

在同一终端设置 `OPENAI_API_KEY` 后启动即可。不要直接覆盖已有配置；有现存 profile、存储凭据或企业策略时，通用环境变量不一定覆盖它们。改用 Responses 时，将 JSON 中的 `provider` 和 `api_format` 均改为 `openai_responses`；这与命令行的 `--api-format openai-responses` 拼写不同。

## 权限与数据

- **先读后改。** 对陌生项目，先用读取工具了解代码，再逐步开放编辑和命令执行能力；不要把关闭权限检查当成日常用法。
- **操作会影响真实文件。** 建议在 Git 管理的项目中工作，执行前检查命令，执行后检查差异。模型生成的修改仍需要审查与测试。
- **本地运行不等于数据不出本机。** 对话和选入上下文的代码、工具结果会发送至你配置的模型服务；外部工具另有各自的数据流向。
- **保护密钥与会话。** 不要把真实凭据写进 README、项目指令或 Git 提交；会话记录也可能包含源码和工具输出。可用 `--no-session-persistence` 禁止非交互会话落盘，但它不会阻止向模型发送请求。

## 开发与构建

开发者入口：[架构概览](docs/developer-architecture.md)和[贡献指南](CONTRIBUTING.md)。完整开发 checkout 中的 `tests/README.md` 记录统一回归入口、测试范围和日志契约。

日常修改可先做类型检查，不必每次都执行 release 优化。先初始化本机存储路由，让之后的 Cargo 缓存、target 和临时文件都使用 E:\codeness\test：

```powershell
. .\scripts\disk.ps1 -StorageRoot E:\codeness\test -Initialize -CheckOnly
```

然后运行开发构建：

```powershell
cargo check --locked --all-features --lib --bins

# 需要实际运行调试程序时
cargo build --locked --bin codeness
```

调试程序在 Cargo target 目录的 `debug\codeness.exe`；发布构建使用 `cargo build --locked --release --all-features --bins`。

<details>
<summary>构建缓存、临时文件和空间保护</summary>

`scripts/disk.ps1` 提供本机存储管理，默认将 Cargo home、target、编译缓存目录和临时目录统一到 `E:\codeness\test`，并启用 Cargo 增量编译。在本机脚本执行策略允许时使用：

```powershell
.\scripts\disk.ps1 -Initialize -PersistEnvironment -CheckOnly
.\scripts\disk.ps1 -RunCargo @('check', '--locked', '--offline', '--bin', 'codeness')
.\scripts\disk.ps1 -SchedulePrune -RetentionDays 7
```

受保护的构建会在启动前检查可用空间，默认保留至少 20 GiB。定期清理仅处理过期、带 CodeNess 所有权标记的临时目录，不自动清空 Cargo target 或依赖缓存。不要为执行脚本而降低系统安全策略。

</details>

### 版本与帮助

- 当前 `Cargo.toml` 的包版本和 `package.json` 的 `version` 均为 `0.2.0`。单独执行 `codeness --version` 输出 `0.2.0 (CodeNess Legacy)`；协议字段、指纹和 User-Agent 继续使用 `package.json` 中独立的 `legacyVersion`（当前为 `0.1.0-legacy`）。
- 与其他参数混合的兼容路径可输出 `0.2.0 (Claude Code)`，产品版本号保持一致。脚本应单独调用 `--version` 获取稳定的产品标签。要定位实际构建，运行 `codeness --build-info`，同时记录包版本、完整源码提交、构建时工作树状态、Rust target 和协议兼容版本；相同版本号不能区分不同提交。支持报告还应附上二进制的 SHA-256。
- 构建元数据在**编译时**固定。Git checkout 自动读取 `HEAD` 和工作树状态；`Working tree at build: false` 只表示构建时 Git 状态检查无输出（忽略规则之外的未跟踪文件也计入）。CI 可用 `CODENESS_SOURCE_REVISION` 指定审查提交，未提供时依次尝试 `GITHUB_SHA` 和 Git。target 来自 Cargo 的构建 target，不是运行时猜测。
- 从不含 `.git` 的 source archive 构建时，发布者应从审查记录显式设置 `CODENESS_SOURCE_REVISION`，并按实际输入设置 `CODENESS_SOURCE_DIRTY=true|false`；只有确认输入与审查记录的 source payload 完全一致时才使用 `false`。缺少这些信息的构建显示 `unknown`，不能把 `unknown` 当成干净树或提交证明。例如：

  ```powershell
  $env:CODENESS_SOURCE_REVISION = '<审查记录中的完整提交 SHA>'
  $env:CODENESS_SOURCE_DIRTY = 'false'
  cargo build --locked --release --bin codeness
  Remove-Item Env:CODENESS_SOURCE_REVISION, Env:CODENESS_SOURCE_DIRTY -ErrorAction SilentlyContinue
  ```

- `codeness --help` 是兼容旧版的顶层帮助，列出 `-c`、`--resume` 等常用选项。用 `codeness -p --help` 查看非交互模式的输出选项，用 `codeness --help-all` 查看 `--provider`、`--api-format`、`--base-url` 等 Rust 扩展参数。功能入口与成熟度的区别见[产品能力与成熟度](docs/product-capabilities.md)。

### 源码升级与回滚

旧版帮助仍提到在线更新，但源码版的 `codeness update`（包括单独使用 `--update` 或 `--upgrade`）会以退出码 `1` 结束，不会下载安装包。`codeness up`（别名 `rollback`）也只是未实现的占位命令；回滚请按下方步骤手动还原备份。`install` 会复制正在运行的程序，不支持指定远端版本；已有目标需要显式加 `--force` 才会替换。

1. **先备份。** 关闭正在运行的 CodeNess。用 `Get-Command codeness -All` 确认要升级的程序路径。直接使用构建产物时，重新编译就可能覆盖它，因此也要先备份。以下示例假设 `PATH` 中首个 `codeness.exe` 就是目标：

   ```powershell
   $oldExe = (Get-Command codeness.exe -CommandType Application -ErrorAction Stop).Source
   $backup = Join-Path $env:USERPROFILE "codeness-$(Get-Date -Format yyyyMMdd-HHmmss).exe"
   Copy-Item -LiteralPath $oldExe -Destination $backup -ErrorAction Stop
   $backup
   ```

2. **更新并检查。** 回到 CodeNess 源码目录，确认在 `main` 分支且 `git status --short` 无输出，再运行 `git pull --ff-only`。审查变更后，重做[快速开始](#快速开始)中从 `git rev-parse HEAD` 到 `& $cliPath --help` 的步骤。逐条执行，失败即停，避免误用上次构建的文件。
3. **切换程序。** 直接使用构建产物时无需安装。若使用安装副本，令安装目录指向 `$oldExe` 所在目录，再由**新构建**执行 `& $cliPath install --force`：

   ```powershell
   $env:CODENESS_INSTALL_DIR = Split-Path -Parent $oldExe
   & $cliPath install --force
   Get-FileHash -LiteralPath $cliPath, $oldExe | Select-Object Path, Hash
   ```

   确认两个文件的 SHA-256 一致，再运行 `& $oldExe --version` 和 `& $oldExe --build-info`。升级应使用干净、已审查的源码：`Source revision` 应等于刚才记录的提交，`Working tree at build` 应为 `false`，`Target` 应符合预期平台；若为 `unknown`，先回到构建记录确认来源，不要把安装成功当作出处验证。
4. **失败时恢复。** 如果旧程序已被替换或丢失，关闭新程序，在同一终端运行 `Copy-Item -LiteralPath $backup -Destination $oldExe -Force -ErrorAction Stop`，再用 `& $oldExe --help` 检查。此操作只恢复可执行文件，不回退源码、配置或会话；这些数据的备份和跨版本兼容性需要单独审查。

### 源码发布与测试范围

导出的 CLI 源码 payload 不包含开发测试夹具、基准材料、构建缓存或二进制制品；当前 Git checkout 仍包含开发测试。`SOURCE-MANIFEST.json` 记录发布 payload 成员和 SHA-256；导出脚本保留当前 README，不使用另一份内置模板覆盖它。

当前被 Git 跟踪的 GitHub Actions workflow 验证文件清单和哈希，在隔离目录中检查、编译源码，并运行 CLI 冒烟检查。完整行为测试由开发回归 runner 执行；此源码导出配置关闭了库、二进制和自动测试目标，**不能把这里的零测试成功当成回归测试通过**。

### 当前需要注意

- Remote Control 的 `--spawn=same-dir` 和 `--spawn=session` 已有实现；其 worktree 模式尚未接通，不应与其他 worktree 功能混淆。

## 反馈与许可

遇到问题可在 [Issues](https://github.com/amgsense626-dev/codeness/issues) 提供脱敏后的复现步骤、模型协议、系统环境和错误信息；不要提交 API Key 或未经处理的私有会话记录。

许可条款见 [LICENSE](LICENSE)。标准许可证尚未由项目所有者选定；候选方案、影响和待决事项见[许可证选项](docs/licensing-options.md)。在这些事项决定前，不把现有单句文本声明为 WTFPL、MIT、Apache-2.0 或其他标准许可证。
