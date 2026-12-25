# 参与 CodeNess 开发

本文面向从开发 checkout 构建和验证 CLI 的开发者。当前支持范围以 Windows x64 / MSVC 为主；不要把本机结果扩展为其他平台或真实模型服务已验证。

## 准备环境

- Windows 与 Visual Studio Build Tools，包含“使用 C++ 的桌面开发”和 Windows SDK。
- Git、`rustup` 和 `rust-toolchain.toml` 固定的 Rust 工具链；`Cargo.toml` 的 `rust-version` 是最低版本声明，不等于每次 CI 都验证了 MSRV。
- Python 3（完整回归使用），以及加入 `PATH` 的 `rg.exe`。检索功能需要 ripgrep；Bash 工具另需可用的 Bash 环境。仅编译 CLI 不需要 Node.js 或 npm。

在仓库根目录使用 PowerShell：

```powershell
git rev-parse HEAD
git status --short
rustup show active-toolchain
cargo --version
python --version
rg --version
```

保留修改前的状态记录。不要在包含他人改动的 checkout 中使用 `git reset --hard`、`git clean` 或批量回滚来“准备测试”。

## 本机存储

默认托管存储根为 `E:\codeness\test`。可换成本地磁盘上的另一个命名目录；不能使用驱动器根目录、UNC 路径或 reparse point 绕过边界检查。

```powershell
$storageRoot = 'E:\codeness\test'
.\scripts\disk.ps1 -StorageRoot $storageRoot -Initialize -CheckOnly -MinFreeGB 20
```

此命令为当前进程设置 Cargo home、target、构建目录、编译缓存和临时目录。`-PersistEnvironment` 才会为用户后续进程持久化其中支持的环境设置。不要为运行脚本降低 PowerShell 执行策略。

`scripts/disk.ps1 -RunCargo` 在 Cargo 命令前检查空间并取得存储 lease；`-MinFreeGB` 默认要求 20 GiB。空间不足时停止，不自动换盘、不清空缓存。清理只处理带项目所有权标记的过期临时目录，不能用宽泛的递归删除替代。

## 修改与聚焦验证

1. 阅读适用的 `AGENTS.md`，先找到生产调用点，再选择最小修改范围。
2. 先运行覆盖变更行为的聚焦测试。已有测试目录的回归应注册进统一 runner，或明确记录为 opt-in/deferred。
3. 完成后再扩大到根检查和完整 runner。构建或 `-CheckInputsOnly` 成功不是行为测试通过。

使用与 runner 相同的缓存时，推荐存储包装器：

```powershell
.\scripts\disk.ps1 -StorageRoot $storageRoot -RunCargo @('fmt', '--all', '--', '--check') -Confirm:$false
.\scripts\disk.ps1 -StorageRoot $storageRoot -RunCargo @('check', '--locked', '--offline', '--all-features', '--lib', '--bins') -Confirm:$false
.\scripts\disk.ps1 -StorageRoot $storageRoot -RunCargo @('test', '--locked', '--offline', '--bin', 'codeness', 'tty::busy_command_tests') -Confirm:$false
```

将最后一个过滤器换成你修改的模块。`--offline` 需要锁定的依赖已在缓存；首次准备依赖时去掉它。格式检查不需要测试通过，但应如实记录失败。

TUI 布局或按键变更除了单元测试，还应使用 `rust/pty.rs` 的真实 ConPTY 探针验证最终构建。普通输入、忙碌输入、联想、弹窗、Enter、Esc 和终端尺寸都要按改动范围覆盖；ANSI 截图是辅助证据，不能代替行为断言。该探针默认不运行：只有设置 `CODENESS_TUI_PROBE_EXE` 并显式传入 `-RunTuiProbe` 才执行，使用本机配置且可能发送真实模型请求，单命令超时为 90 秒。详见 [tests/README.md](tests/README.md)。

## 完整回归

```powershell
.\tests\run-regressions.ps1 -CheckInputsOnly -StorageRoot $storageRoot
.\tests\run-regressions.ps1 -Offline -StorageRoot $storageRoot -MinFreeGB 20
```

第一步只检查输入和注册关系。第二步执行已注册的 Rust suites、根二进制聚焦过滤器和发现的 Python 测试；`-SkipRootCheck` 仅省略 all-features 检查，不省略根测试。

- 每个原生命令默认有 1800 秒超时，可用 `-CommandTimeoutSeconds` 调整。超时终止进程树、保留部分日志并失败关闭。
- 日志位于 `<StorageRoot>\logs\regressions\<唯一运行目录>`。以 `summary.json` 和编号 `.log` 为准，检查执行数非零、跳过项和排除项均有解释。
- 默认 runner 不修改交互剪贴板。原生剪贴板等 opt-in 测试只按需单独运行，并记录其副作用。
- Windows runner orchestration probes 需要 `CODENESS_RUNNER_TESTS=1` 才在 Python suite 中启用；批准跳过和测试数量由 runner 合约决定。
- 并发构建会争用共享 target 和存储 lease。并行的只读分析可以独立进行，涉及同一文件的编辑或最终全量验证应协调。

套件、根过滤器、CI 和日志字段的权威列表见 [tests/README.md](tests/README.md)。不要在这里复制一份容易过期的过滤器清单。

## 凭据与外部服务

测试使用合成凭据、临时配置目录和 loopback fixture。不要读取、打印或提交真实 API key、OAuth 文件和未脱敏会话；不要以回归测试名义覆盖用户配置。损坏配置、注销、备份轮换等测试应证明不破坏无关设置。

provider 测试优先模拟请求、SSE、工具调用、取消、错误和重试。外部服务验证需单独安排，并记录协议、模型、时间和范围；本机一次真实服务成功不能覆盖其他 provider。

## 源码导出与发布证据

`scripts/export-source.py` 是审阅过的 allowlist，不递归复制工作树。生产源码、公开文档或 CI 文件变更时，审查 `ROOT_INPUTS`、`RUNTIME_RS`、`PUBLISHED_SCRIPTS`、`PUBLICATION_INPUTS` 是否需要同步；`tests/`、开发缓存和本地审计文件默认不进入 source payload。

导出到一个**尚不存在**、位于存储根之下且不与开发 checkout 重叠的目录：

```powershell
$exportDir = Join-Path $storageRoot ('exports\source-' + (Get-Date -Format 'yyyyMMdd-HHmmss'))
python .\scripts\export-source.py $exportDir --storage-root $storageRoot
```

导出不会覆盖已有目录，并会重写源发布用的 Cargo metadata、锁文件和 `SOURCE-MANIFEST.json`。应在导出目录重复 payload/清单核对，再独立构建和运行 CLI smoke；详细验证以 `.github/workflows/source.yml` 为准。不要直接把工作树的旧 manifest 当作新源码收据。

发布记录至少包含：完整提交、工作树/输入哈希、工具链、Windows target、构建命令、测试范围、日志路径、manifest 校验结果和二进制 SHA-256。`--build-info` 帮助识别构建，但 dirty checkout 的 HEAD 不能唯一标识源码。

## 文档与许可

行为或支持边界变更时同步 README、CLI help、架构说明和能力矩阵。历史 SHA 的验证结果只能标为历史记录。架构导航见 [docs/developer-architecture.md](docs/developer-architecture.md)，能力声明见 [docs/product-capabilities.md](docs/product-capabilities.md)。

标准许可证尚未由权利人选择。不要自行替换 `LICENSE`、添加 SPDX 声明或修改包元数据来暗示已选许可；待决事项见 [docs/licensing-options.md](docs/licensing-options.md)。
