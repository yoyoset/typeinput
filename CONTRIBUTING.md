# 参与贡献（CONTRIBUTING）

欢迎提交 Issue 与 Pull Request。在动手修改代码前，请先阅读 [AGENTS.md](AGENTS.md) 与 [docs/architecture.md](docs/architecture.md) 了解项目的核心架构原则与硬红线。

## 1. 开发环境

- Windows 10 / 11（x64）
- Rust 稳定版（MSVC 工具链）及 `clippy` 组件
- Python 3.10+（用于 `tools/` 下的词库与验证脚本）
- 可选：已安装小狼毫（Weasel），用于运行依赖 `rime.dll` 的集成与端到端测试

## 2. 核心工程红线

1. **被注入 DLL（`ime/crates/tip`）安全**：
   - 每个 COM 接口方法都必须包裹在 `com_guard!` 中，绝不允许 Rust panic 穿过 FFI 边界导致宿主应用崩溃；
   - Workspace **禁止**设置 `panic = "abort"`；保持 `ime/.cargo/config.toml` 的静态 CRT（`+crt-static`）；
   - 按键线程禁止同步慢操作，所有管道调用必须带超时（重叠 IO + `CancelIoEx`）。
2. **多账户隔离与安全**：
   - 命名管道按当前用户 SID 隔离，SDDL 仅允许当前用户、SYSTEM 与低完整性写入，**严禁放开 `Everyone`**；
   - 协议变更须保持向后兼容（旧 DLL 可能长期驻留在未退出的进程中）。
3. **脚本与数据规范**：
   - 含中文的 `.ps1` 脚本必须保存为 **UTF-8 with BOM**（PowerShell 5.1 会将无 BOM UTF-8 误读为 ANSI）；纯 ASCII 脚本禁止混入中文；
   - 测试与对照实验一律使用隔离沙盒目录，严禁污染真实用户目录；
   - 不将游戏原始大段资源文件提交进仓库，词库数据仅保留可审阅纯文本（`data/rime/*.tsv`）。

## 3. 提交前验证清单

请确保以下检查全部通过再提交 PR：

```powershell
# Rust 零警告门禁 + 单测
cd ime
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release
cd ..

# Python 工具单测
python -m unittest discover -s tools -p "test_*.py" -v
```

如果本机已安装 TypeInput 与万象目录，建议再运行真链路回归脚本：

```powershell
powershell -ExecutionPolicy Bypass -File tools\regress.ps1
```

## 4. Commit 规范

- 请按具体文件路径暂存改动（`git add <path>`），避免误提交本地临时文件；
- Commit message 简明写清改动动机、核心实现与验证结果。
