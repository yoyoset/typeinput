# TypeInput 项目交接文档（HANDOFF）

> 更新日期：2026-11-26 ｜ 当前分支：`main`（HEAD `0587321`，领先 `origin/main` 4 个提交，工作区干净）

## 1. 当前进度总览

| 阶段 | 状态 | 说明 |
|---|---|---|
| **P0 探针** | ✅ 完成 | 查明 D2R 根因（多账户未部署 Rime）与 UILess 行为，见 [docs/p0-probe.md](docs/p0-probe.md) |
| **P1 能打字** | ✅ 完成 | `tip.dll` + `server.exe` + `librime` + GDI 候选窗，记事本与 D2R 实测可用，见 [docs/p1-frontend.md](docs/p1-frontend.md) |
| **P1.5 日常完善** | 🔄 接近收尾 | 已完成：万象词库层 + D2R 术语提取、错打纠正、全局中英/简繁持久化 + 托盘菜单、Rime 词库同步、候选窗点选/主题/DPI、原生设置窗口 + 热加载、首键断线重试、日志轮转与 CI |
| **P2~P4 本地 AI** | ⏳ 未开始 | 离线评测 → 异步旁路重排 → 整句回改 |
| **P5 转正** | ⏳ 未开始 | x86 DLL、正式安装/卸载器、代码签名、主力切换 |

近期 4 个尚未推送的提交：
- `7c2376b` 工程化审查整改（COM `com_guard!` 全覆盖、防假绿 `TYPEINPUT_REQUIRE_E2E`、日志运行期轮转、CI、模块拆分）
- `5e88008` 全局中英/简繁持久化 + 托盘菜单 + Rime 词库同步
- `08b3340` 候选窗鼠标点选、字体/字号/主题、圆角与 DPI 修正
- `0587321` 原生设置窗口（`typeinput-settings.exe`）与首键断线重试

## 2. 实测验证基线（2026-11-26）

| 检查项 | 命令 | 结果 |
|---|---|---|
| Rust Clippy | `cd ime; cargo clippy --workspace --all-targets -- -D warnings` | ✅ 0 警告通过 |
| Rust 单测 + 集成 | `cd ime; cargo test --workspace` | ✅ 86 单测 + `rime_it`（21.4s）+ `ui_window` 全通过（未设 `TYPEINPUT_E2E_WANXIANG_DIR` 时 5 个万象 e2e 跳过） |
| Python 工具单测 | `python -m unittest discover -s tools -p "test_*.py" -v` | ✅ 19/19 通过（0.05s） |

## 3. 仓库结构与关键路径

- `ime/crates/proto`：手写小端长度前缀二进制协议（v1，未知类型返回 `Unknown`）
- `ime/crates/ipc`：每用户 SID 命名管道 + 低完整性 SDDL + 重叠 IO 超时客户端
- `ime/crates/engine`：`Engine` trait、动态加载 `rime.dll`、`config.rs`、`keymap.rs`、`typo.rs`
- `ime/crates/server`：常驻服务端 `typeinput-server.exe`（`core`/`policy`/`corrector`/`ui`/`state`/`log`/`shutdown`）+ 设置窗口 `typeinput-settings.exe`（`settings.rs`）
- `ime/crates/tip`：薄 TSF DLL（`lib.rs` / `link.rs` / `langbar.rs`），COM 入口全套 `com_guard!`
- `ime/crates/{probe_tip,tsfctl,tsfhost,dbgview}`：探针、注册工具、回归宿主、跨账户日志收集器
- `data/rime/`：`d2r.tsv`、`typo.tsv`（可审阅纯文本词库层）
- `tools/`：Python 词库/测评/部署/同步脚本 + `regress.ps1`；`ime/tools/install_tip.ps1` 为管理员开发部署脚本
- 运行时配置：`%APPDATA%\TypeInput\config.txt`、`%APPDATA%\TypeInput\state.txt`、`%LOCALAPPDATA%\TypeInput\log\server.log`

## 4. 本轮已完成优化与新能力（2026-11-26 ~ 11-27）

1. **渐进式候选习惯重排器**（[ranker.rs](ime/crates/server/src/ranker.rs) + [core.rs](ime/crates/server/src/core.rs) + [rime.rs](ime/crates/engine/src/rime.rs)）：
   - 纯 Rust 服务端实现（不写 Lua），通过 `Engine::candidates`（跨页拉取前 24 个候选）和 `Engine::select_candidate`（按全局序号选词）完成第 0 页重排与空格/数字/点选/标点上屏映射；冷路径（无达标习惯的输入）零额外开销。
   - **算法**：30 天半衰期指数衰减 + 起步门槛 `MIN_EFFECTIVE_SCORE = 1.8`（只选 1 次 `score = 1.0` 完全不动排名）+ 对数增益 `0.45 * ln(1 + (s_now - 1))` 与引擎先验 `1 / (1 + 0.35 * r)` 混合打分。
   - **后台防抖落盘**：`rank.tsv`（支持 `rank_file` / `TYPEINPUT_RANK_FILE`）在内存更新后由独立线程每 3 秒锁外原子写盘，优雅退出时强制刷盘。
2. **性能加固**：
   - [log.rs](ime/crates/server/src/log.rs)：改为有界队列（256）+ 后台写线程；release 默认只写文件（设 `TYPEINPUT_ODS=1` 再开 `OutputDebugStringW`），彻底消除 Windows 调试缓冲挂起导致的 10 秒卡顿。
   - [tip/src/lib.rs](ime/crates/tip/src/lib.rs)：缓存上次上报的 `Pos` 坐标，同位置不重复发管道请求。
3. **候选窗与设置窗口升级**：
   - [ui.rs](ime/crates/server/src/ui.rs)：Win11 动态启用 DWM 原生抗锯齿圆角阴影（Win10 降级为尺寸变化时才重建的 `HRGN`）、`WM_SETTINGCHANGE` 缓存系统深浅色、预编辑行右侧翻页指示（`▲`/`▼`）、鼠标悬停高亮、鼠标滚轮翻页（`-`/`=`）。
   - [settings.rs](ime/crates/server/src/settings.rs)：全控件按 `GetDpiForWindow` 缩放、中文可读下拉标签、常用字体可点选/手输、新增「编辑习惯词表 / 打开日志目录 / 重启输入法服务」按钮、`persist()` 剥离 UTF-8 BOM、支持 `IsDialogMessageW`（Tab/Enter）。
4. **脚本、CI 与文档同步**：
   - [ime/tools/install_tip.ps1](ime/tools/install_tip.ps1)（保持 UTF-8 BOM）：`-Name` 改为可选自动递增（如 `tip_r15.dll`），部署后自动清理未被占用的历史旧 DLL。
   - [tools/regress.ps1](tools/regress.ps1) 恢复纯 ASCII；[.github/workflows/ci.yml](.github/workflows/ci.yml) 纳入 Python 19 项单测；同步 [README.md](README.md)、[docs/p1-frontend.md](docs/p1-frontend.md)、[docs/architecture.md](docs/architecture.md)。
5. **远期备忘**：
   - [ime/crates/engine/src/rime.rs](ime/crates/engine/src/rime.rs#L182-L188) 的 `RimeApi` 偏移硬编码了 64 位步长，P5 做 x86 DLL 时需改为按 `size_of::<usize>()` 对齐计算。

## 5. 下一步建议（按路线图）

1. 先清理上述审查待修项（`regress.ps1` 编码、文档同步、`settings.rs` BOM/DPI/Tab 细节、CI 加 Python 单测），并决定是否推送本地 4 个提交到 `origin/main`。
2. 继续 P1.5 剩余核心项（见 [docs/roadmap.md](docs/roadmap.md)）：
   - **按应用选方案**（`app.<exe> = <schema>`，解决 D2R 词库全局压过常用词如「过图 > 国土」）；
   - **共享预编译万象目录**（验证 `prebuilt_data_dir`，消除新账户首次 19s 部署和 587 MB 重复占用）；
   - **兼容性矩阵补测**：Chrome / Edge / VS Code / Windows Terminal / 微信 / UWP / 管理员窗口；
   - **UILess 定时 `Poll`**：让 D2R 里也能看到异步纠错候选；
   - **候选窗 DirectWrite/Direct2D 重绘**（彩色 emoji 与清晰度）。

## 6. 关键环境与历史背景（沉淀自历史记忆）

- 用户本机 68 键键盘无 `` ` `` 键；小狼毫部署统一用无弹窗脚本 `tools/rime_deploy.py`。
- 词库同步到局域网 13 主机 `/media/RimeSync`（设备 id `pc-win`，脚本 `tools/rime_sync.py`）。
- D2R 多开使用独立 Windows 账户（如 `dec2026`），是有意设计，因此 server 与词库必须按用户 SID 隔离。
- 万象已启用 `lean_all` 精简 Lua（中位延迟 19ms → 4ms，首选不变，简繁/英文/表情均正常）。
