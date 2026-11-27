# TypeInput

[![CI](https://github.com/yoyoset/typeinput/actions/workflows/ci.yml/badge.svg)](https://github.com/yoyoset/typeinput/actions/workflows/ci.yml)
[![Platform](https://img.shields.io/badge/platform-Windows%2010%2F11%20x64-0078D6)](#快速开始)
[![Rust](https://img.shields.io/badge/rust-2021-orange)](#开发与测试)
[![License: MIT](https://img.shields.io/badge/license-MIT-green)](LICENSE)

**面向 AI 时代的本地 Windows 中文输入法：自有 Rust TSF 前端 + 可替换的 Rime 引擎 + 旁路本地 AI 架构。**

> *English summary: **TypeInput** is a local-only Windows 10/11 (x64) Chinese IME built as a thin Rust TSF text service (`tip.dll`) talking over per-user named pipes to a resident Rust server (`typeinput-server.exe`) driving `librime` behind a clean `Engine` trait. It preserves full Rime data compatibility, adds gradual habit-based candidate reranking, async typo correction, a native Win11 DWM rounded candidate window, a native settings app, and verified UILess support in games (e.g., Diablo II: Resurrected).*

---

## 核心特性

- **分层解耦，长期兼容**：遵守寿命排序 `Rime 数据格式 > 引擎（Engine trait） > AI 模型 > 前端实现`。方案、词库、语法模型与同步格式完全兼容 Rime 生态；引擎藏在 Rust `Engine` trait 后，未来可平滑切换至 Yune 等纯 Rust 引擎。
- **确定性快路径，全部本地不联网**：按键路径不碰网络、不放同步慢操作；日志全异步写盘，习惯数据后台防抖落盘；即使引擎重启或后台同步词库，按键也会安全退回直通输入，绝不卡死宿主应用。
- **渐进式习惯排序（不因单次误选跳顶）**：纯 Rust 服务端实现的带时间衰减习惯重排器（30 天半衰期 + 起步门槛 `1.8` + 对数平滑增益），**选 1 次不动排名，连选 2~5 次自然靠前，长期不用自动退回**，彻底解决静态词库常用词靠后（如 `sm` 总先出「审美」而非「什么」）与激进调频乱跳的两难。
- **异步错打纠正**：后台独立线程结合词频表与键位邻近模型，在不拖慢打字的前提下找回按键错位/颠倒/多按/少按（实测错打找回率从 9% 提升至 ~85%，正确输入误扰仅 3%）。
- **原生轻量体验**：
  - **候选窗**：Win11 原生 DWM 抗锯齿圆角与阴影（Win10 自动降级）、跟随系统深浅色、高 DPI 坐标物理像素校正、翻页指示（`▲`/`▼`）、鼠标悬停高亮、滚轮翻页与鼠标点选；
  - **设置窗口与托盘菜单**：标准 Win32 原生界面（`typeinput-settings.exe`），DPI 自适应，支持热加载方案/标点策略/字体/字号/主题，一键同步词库、编辑习惯词表、查看日志与重启服务；
  - **智能标点**：默认 `auto` 模式下中文用全角标点，Shift 切英文用半角，**数字后的 `. , :` 自动保持半角**（打 IP、小数、时间无需切换中英文）。
- **多账户安全隔离 & 游戏 UILess 兼容**：每个 Windows 账户独立运行自己的 `server` 与 SID 命名管道（DACL 仅允许当前用户 + SYSTEM + 低完整性写入，绝不放开 `Everyone`）；完整支持 `ITfCandidateListUIElement` 与内联预编辑，已在《暗黑破坏神 2 重制版》（D2R）多账户场景实测可用。

---

## 系统架构

```text
应用进程（Notepad / 浏览器 / 游戏）
  └── typeinput_tip.dll（薄 Rust TSF DLL，静态 CRT，COM 全覆盖 catch_unwind）
        │  每用户独立命名管道（\\.\pipe\typeinput-<SID>-v1，带超时重叠 IO）
        ▼
typeinput-server.exe（每账户常驻 Rust 服务端）
  ├── Core（会话管理 / 标点策略 / 全局状态持久化）
  ├── Ranker（渐进式习惯重排器，30 天半衰期，异步防抖落盘 rank.tsv）
  ├── Corrector（后台异步错打纠正线程，按 KEY_SEQ 主动让路）
  ├── Engine trait ──► librime（动态加载 rime.dll，未来可换 Yune）
  ├── Candidate UI（独立线程，Win11 DWM 原生圆角 / 深浅色 / 悬停 / 滚轮 / 点选）
  └── Async Logger（有界队列异步写盘 + 2 MB 运行期轮转）
```

### 实测性能基线（Windows 11 x64，Release + 万象拼音）

| 指标 | 实测数值 | 说明 |
|---|---|---|
| 管道状态往返（`GetStatus`） | **0.069 ms** | 本机命名管道 |
| 字母按下 / 抬起 | **3.10 ms**（P99 7.9 ms）/ **0.100 ms** | 万象 20 个精简 Lua |
| 服务端冷启动（引擎就绪） | **~8 ms** | 已编译用户目录 |
| 新建会话（已有热词典） | **~0.5 ms** | 首次加载万象方案一次性 ~693 ms |
| 习惯重排冷路径开销 | **0 ms** | 无达标习惯的输入直接跳过跨页拉取 |

更多架构取舍与实测详情见 [docs/architecture.md](docs/architecture.md) 与 [docs/p1-frontend.md](docs/p1-frontend.md)。

---

## 快速开始

### 前置条件

- Windows 10 / 11（x64）
- Rust MSVC 工具链（`cargo` / `rustc`）
- 已安装 [小狼毫 Weasel](https://rime.im/)（TypeInput 动态加载其自带的 `rime.dll` 与共享数据，默认自动探测安装目录，不随本仓库分发）

### 1. 构建与部署

```powershell
# 克隆并编译优化版（GUI 子系统，无黑窗）
cd ime
cargo build --release
cd ..

# 管理员 PowerShell 下部署（自动递增 tip_r*.dll 版本号、注册 TSF 并清理闲置旧 DLL）
powershell -ExecutionPolicy Bypass -File ime\tools\install_tip.ps1 -Build release -Autostart
```

完成后，在 **Windows 设置 → 时间和语言 → 语言和区域 → 中文(简体) → 键盘** 中即可看到 **TypeInput**，使用 `Win + 空格` 切换。

> [!NOTE]
> 这会将未签名的本地 DLL 注册为系统 TSF 输入法并注入到切换至它的应用中，请仅在你了解并信任的机器上部署。

### 2. 卸载

在管理员 PowerShell 中运行：

```powershell
& "C:\Program Files\TypeInput\tsfctl.exe" uninstall --machine --tip=main
Remove-ItemProperty -Path 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Run' -Name 'TypeInputServer' -ErrorAction SilentlyContinue
```

### 3. 接入万象拼音与自定义词库层（可选）

如果你本机已有配置好的万象 Rime 用户目录（`%APPDATA%\Rime`），可复制一份专供 TypeInput 使用（**请勿与小狼毫共用同一目录**，LevelDB 同一时间仅允许单进程写入）：

```powershell
robocopy "%APPDATA%\Rime" "%APPDATA%\TypeInput\rime_wanxiang" /E /XD "*.userdb" sync log
python -I tools\rime_layer.py "%APPDATA%\TypeInput\rime_wanxiang"
```

然后在任务栏右键 TypeInput 图标 → **设置…**（或直接编辑 `%APPDATA%\TypeInput\config.txt`）选择 `wanxiang` 方案并保存即可热生效。

---

## 配置项速查

配置文件默认位于 `%APPDATA%\TypeInput\config.txt`（`key = value` 格式，`#` 开头为注释，支持展开 `%APPDATA%` 等环境变量，大多数选项可在**设置窗口**直接修改并热加载）：

| 配置项 | 默认值 | 说明 |
|---|---|---|
| `schema` | `luna_pinyin_simp` | 输入方案 ID（如 `wanxiang`） |
| `rime_user_dir` | `%APPDATA%\TypeInput\rime` | 本账户独立的 Rime 用户目录 |
| `rime_shared_dir` | 自动探测小狼毫 `data` | Rime 共享数据目录 |
| `punct` | `auto` | `auto`（中文全角，数字后 `. , :` 半角，随 Shift 切换）/ `ascii` / `chinese` |
| `cand_font` | `Microsoft YaHei UI` | 候选窗字体名 |
| `cand_size` | `18` | 候选窗字号（96 DPI 逻辑像素，范围 `10`~`40`） |
| `cand_theme` | `auto` | `auto`（跟随系统深浅色）/ `light` / `dark` |
| `state_file` | `%APPDATA%\TypeInput\state.txt` | 全局中/英与简/繁状态持久化路径 |
| `rank_file` | `%APPDATA%\TypeInput\rank.tsv` | 渐进式习惯排序表持久化路径 |
| `log_dir` | `%LOCALAPPDATA%\TypeInput\log` | 异步日志目录（超过 2 MB 自动轮转为 `server.log.1`） |

### 跨账户词库同步

右键托盘图标点击 **同步词库**（或设置窗口内点击同步）会在后台合并本账户学习结果与同步目录，不阻塞打字。同步目录遵循 Rime 原生规则（优先读取 `installation.yaml` 的 `sync_dir`，否则使用 `<rime_user_dir>\sync`）：

```powershell
# 方式 A（推荐）：在各账户的 installation.yaml 中设置同一个 sync_dir（本地/NAS/同步盘）
# 方式 B：用目录联接将各账户 sync 目录指向同一位置
mklink /J "%APPDATA%\TypeInput\rime_wanxiang\sync" "D:\TypeInputSync"
```

---

## 开发与测试

```powershell
# 1. Rust 零警告门禁 + 全量单测（缺万象环境时依赖真引擎的 e2e 自动跳过）
cd ime
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cd ..

# 2. Python 词库与工具单测
python -m unittest discover -s tools -p "test_*.py" -v

# 3. 本地真 TSF 链路一键回归（需已安装 tip 且存在万象用户目录，自动开启 TYPEINPUT_REQUIRE_E2E=1）
powershell -ExecutionPolicy Bypass -File tools\regress.ps1
```

---

## 仓库结构

| 路径 | 说明 |
|---|---|
| `ime/crates/proto` | 零依赖手写小端长度前缀二进制协议（版本兼容，未知消息返回 `Unknown`） |
| `ime/crates/ipc` | 每用户 SID 命名管道、低完整性 SDDL、带超时的重叠 IO 客户端 |
| `ime/crates/engine` | `Engine` trait、动态 `rime.dll` 绑定、键位映射、配置解析与错打变体算法 |
| `ime/crates/server` | 常驻服务端 `typeinput-server.exe` 与原生设置窗口 `typeinput-settings.exe` |
| `ime/crates/tip` | 注入应用的薄 TSF DLL（`typeinput_tip.dll`），含语言栏托盘与后台重连 |
| `ime/crates/{probe_tip,tsfctl,tsfhost,dbgview}` | P0 探针、TSF 注册工具、自动化回归宿主、跨账户日志收集器 |
| `ime/tools/` | 开发部署脚本 `install_tip.ps1`、`install_dev.ps1` |
| `data/rime/` | 叠在万象之上的可审阅纯文本词库层（`d2r.tsv`、`typo.tsv`） |
| `tools/` | Python 测评、词库叠层、无弹窗部署/同步脚本及回归脚本 `regress.ps1` |
| `docs/` | 完整设计、实测、路线图与踩坑记录文档 |

---

## 项目进度与已知限制

| 阶段 | 状态 | 文档 |
|---|---|---|
| **P0 探针**：量出 TSF 与游戏 UILess 真实行为 | ✅ 完成 | [docs/p0-probe.md](docs/p0-probe.md) |
| **P1 能打字**：`tip.dll` + `server.exe` + `librime` + 候选窗 | ✅ 完成 | [docs/p1-frontend.md](docs/p1-frontend.md) |
| **P1.5 日常打磨**：万象词库层、错打纠正、习惯排序、词库同步、候选窗与设置窗口 | 🔄 接近收尾 | [docs/roadmap.md](docs/roadmap.md) |
| **P2~P4 本地 AI**：离线评测、上下文异步重排、整句回改 | ⏳ 规划中 | [docs/architecture.md](docs/architecture.md) |
| **P5 转正**：x86 DLL、正式安装/卸载器、代码签名 | ⏳ 规划中 | [docs/roadmap.md](docs/roadmap.md) |

**当前已知限制**（显式列出，详述见 [docs/p1-frontend.md](docs/p1-frontend.md) 第 6 节）：
- 仅提供 **x64** 构建（32 位应用待 P5 补齐 x86 DLL），尚无正式安装包与代码签名；
- 提权运行的窗口中 Windows UIPI 会拦截合成按键，候选窗的鼠标点选与滚轮翻页在提权窗口内不生效（键盘数字键与翻页键照常可用）；
- 候选窗当前基于 GDI 绘制，彩色 Emoji 渲染待迁移至 Direct2D/DirectWrite。

---

## 文档导航

- **设计架构**：[docs/architecture.md](docs/architecture.md) · [docs/p1-frontend.md](docs/p1-frontend.md) · [docs/typo-correction.md](docs/typo-correction.md)
- **实测与经验**：[docs/p0-probe.md](docs/p0-probe.md) · [docs/lessons.md](docs/lessons.md) · [docs/research.md](docs/research.md)
- **规划与变更**：[docs/roadmap.md](docs/roadmap.md) · [CHANGELOG.md](CHANGELOG.md) · [CONTRIBUTING.md](CONTRIBUTING.md)

## 致谢与协议

- 感谢 [Rime / librime](https://rime.im/)（BSD-3-Clause）提供输入法引擎，以及 [万象拼音](https://github.com/amzxyz/rime-wanxiang) 提供词库方案与语法模型思路。
- 调研参考过 [windows-chewing-tsf](https://github.com/chewing/windows-chewing-tsf)、[msime-windows](https://github.com/metasequoiaime/msime-windows) 与小狼毫的 TSF 交互约定，**未复制任何第三方 GPL 代码**。
- 本项目基于 [MIT License](LICENSE) 开源。
