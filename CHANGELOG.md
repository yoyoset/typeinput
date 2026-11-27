# 更新日志（CHANGELOG）

记录 TypeInput 的重要阶段性进展与架构演进。

## [Unreleased] - 2026-11-27

### 新增
- **渐进式候选习惯重排器**（`server/src/ranker.rs`）：纯 Rust 服务端实现，基于 30 天半衰期指数衰减 + 起步门槛（单次选择不动排名）+ 对数平滑增益；支持跨页拉取前 24 候选重排第 0 页，空格/数字/点选/标点自动映射回引擎全局序号，后台每 3 秒防抖原子落盘至 `rank.tsv`。
- **候选窗交互与视觉升级**（`server/src/ui.rs`）：Win11 动态启用 DWM 原生抗锯齿圆角与阴影（Win10 自动降级）、预编辑行右侧翻页指示（`▲`/`▼`）、鼠标悬停高亮、鼠标滚轮翻页（`-`/`=`）、`WM_SETTINGCHANGE` 深浅色缓存。
- **原生设置窗口完善**（`server/src/settings.rs`）：高 DPI 全控件缩放、中文可读下拉标签、常用字体可选可输、Tab/Enter 键盘导航、`persist()` 剥离首行 UTF-8 BOM 防重复键、新增「编辑习惯词表 / 打开日志目录 / 重启输入法服务」按钮。
- **异步日志系统**（`server/src/log.rs`）：有界队列（256）+ 独立后台写线程，release 默认不碰 `OutputDebugStringW`（按 `TYPEINPUT_ODS=1` 按需开启），彻底消除 Windows 调试缓冲挂起导致的 10 秒卡顿。
- **项目工程规范与周边文档**：新增 `AGENTS.md`、`HANDOFF.md`、`CHANGELOG.md`、`CONTRIBUTING.md`，全面更新 `README.md`。

### 改进与修复
- `tip/src/lib.rs`：缓存上次上报的光标 `Pos` 坐标，同位置不重复发管道请求。
- `ime/tools/install_tip.ps1`：`-Name` 改为可选自动递增版本名，部署后自动清理未被占用的历史旧 `tip_r*.dll`。
- `tools/regress.ps1`：清理混入的中文，恢复纯 ASCII 以避免 PowerShell 5.1 无 BOM 乱码。
- `.github/workflows/ci.yml`：将 Python 工具 19 项单测纳入 CI。
- `e2e.rs` / `ui_window.rs`：通过 `TYPEINPUT_STATE_FILE` / `TYPEINPUT_RANK_FILE` 隔离测试状态，避免受本机当前中英文模式影响。

---

## 2026-11-18

- **设置窗口与首键断线重试**（`0587321`）：新增原生 Win32 设置窗口 `typeinput-settings.exe` 与配置热加载；修复 server 重启/冷拉起时的首键丢字竞态（`NotReady` 与明确断管单次重试）。
- **候选窗打磨与 DPI 修正**（`08b3340`）：支持鼠标点选（合成数字键）、自定义字体/字号/深浅色主题、圆角边框、超长候选省略号截断，以及 `tip` 侧 `LogicalToPhysicalPointForPerMonitorDPI` 物理像素换算。
- **全局状态与词库同步**（`5e88008`）：中/英与简/繁改为全窗口全局状态并持久化至 `state.txt`；新增任务栏托盘语言栏按钮与右键菜单；接入后台线程 `RimeSyncUserData` 词库同步。
- **工程化审查整改**（`7c2376b`）：`tip.dll` 全部 COM 入口补齐 `com_guard!`；新增 `TYPEINPUT_REQUIRE_E2E=1` 防 e2e 假绿；日志增加运行期轮转；建立 GitHub Actions CI（clippy 零警告门禁）。

## 2026-11-17

- **错打纠正与稳定性修复**（`a1764be`）：实现异步错打纠正线程（`corrector.rs` + `engine/src/typo.rs`）、智能标点策略（`punct = auto`，数字后 `. , :` 保持半角）、全按键抬起转发与退格兜底、排除 `user.yaml` 避免重复部署。
- **词库数据层**（`74b11b5`）：新增 `tools/d2r_terms.py` 与 `tools/rime_layer.py`，支持从游戏字符串表提取术语并无侵入叠在万象拼音之上。

## 2026-11-16

- **首次提交：P0 探针 + P1 能打字的前端**（`a1e0a73`）：完成 P0 TSF 探针并查明 D2R 多账户根因；实现 `proto`、`ipc`、`engine`、`server`、`tip` 核心链路并在记事本与 D2R 中验证通过。
