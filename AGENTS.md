# TypeInput 项目规则（常驻约束）

> 接手与当前进度先读 [HANDOFF.md](HANDOFF.md)；设计架构见 [docs/architecture.md](docs/architecture.md)，踩坑记录见 [docs/lessons.md](docs/lessons.md)。

## 1. 架构与选型原则

- **长期兼容优先于眼前省事**：工作量只影响排序，不作为否决理由；但未验证风险必须显式标明。
- **寿命排序**：Rime 数据格式 > 引擎（`Engine` trait） > AI 模型 > 前端实现。层间只通过明确接口通信。
- **按键路径确定且快，AI 永远在旁路**：全部本地不联网；模型慢/崩/未启动时退回普通 Rime，绝不卡键。
- **新功能不写进 Lua**：万象现有 `lean_all` Lua 继续用，新能力一律做在 Rust 服务端/前端；**禁开 librime `enable_correction`**（实测会把正确输入改错）。
- **先探针/实测，再下结论**：TSF、DPI、librime、词库行为必须实测核对，发现与假设矛盾时记入 `docs/lessons.md`。

## 2. 硬工程红线

- **被注入 DLL（`tip`）安全**：
  - 所有 COM 入口必须套 `com_guard!`，绝不允许 panic 穿过 FFI 边界；workspace **禁止**设 `panic = "abort"`。
  - 保持静态 CRT（`ime/.cargo/config.toml` 的 `+crt-static`）；`DllMain` 只存模块句柄；DLL 永不卸载。
  - 按键线程绝不做同步慢操作，管道调用必须带超时（重叠 IO + `CancelIoEx`）。
- **多账户与安全边界**：
  - 每个 Windows 账户独立 server 与独立管道（名含 SID）；管道 SDDL 只放当前用户 + SYSTEM + 低完整性写权限，**严禁放开 `Everyone`**。
  - 同一 Rime 用户目录只能由单一进程打开（LevelDB 锁），不与小狼毫共用 `%APPDATA%\Rime`。
  - 协议向后兼容：旧 DLL 会长期驻留未退出进程，未知消息返回 `Unknown` 而非崩溃。
- **Windows / PowerShell 踩坑红线**：
  - 含中文的 `.ps1` **必须**保存为带 UTF-8 BOM，否则 PowerShell 5.1 会按 ANSI 误解析；纯 ASCII 脚本严禁混入中文。
  - 被加载过的 `tip.dll` 无法原地覆盖，部署脚本每次必须换新的 `-Name` 文件名。
  - 跨进程屏幕坐标（光标矩形）须由 `tip` 换算为物理像素再上报给 per-monitor DPI aware 的 `server`。
- **测试与防污染**：
  - 对照实验与自动测试一律在沙盒副本中跑，**严禁拿真实用户目录测试**（会污染 `*.userdb`）。
  - 跑完整回归时设 `TYPEINPUT_REQUIRE_E2E=1`，防止缺环境时 e2e 静默跳过形成「假绿」。
  - 词库术语一律从原始数据源脚本提取，仓库只保留可审阅纯文本（`data/rime/*.tsv`），不提交大段游戏资源。
  - 提交代码只按具体路径 `git add <path>`，禁止 `git add -A` / `git add .`。

## 3. 日常验证命令

```powershell
# Rust 零警告门禁 + 全量单测（缺万象环境时部分 e2e 自动跳过）
cd ime; cargo clippy --workspace --all-targets -- -D warnings; cargo test --workspace; cd ..

# Python 工具单测
python -m unittest discover -s tools -p "test_*.py" -v

# 本地真链路回归（需已安装 tip 且存在 %APPDATA%\TypeInput\rime_wanxiang，自动开启 TYPEINPUT_REQUIRE_E2E=1）
powershell -ExecutionPolicy Bypass -File tools\regress.ps1
```
