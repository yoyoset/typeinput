# TypeInput(工作名)

**AI 时代的本地中文输入法:自有 Rust 前端 + 可替换的 Rime 引擎 + 旁路的本地 AI 服务。**

*English summary: a Windows Chinese IME built as a thin Rust TSF text service (`tip.dll`) plus a per-user
server that drives librime over a named pipe. The data format stays Rime-compatible, the engine sits behind
a trait, and a local AI service is planned as a side channel that never sits in the key path. Early stage:
typing works in Notepad and in a game (Diablo II: Resurrected) that other open-source IMEs struggle with;
docs are in Chinese.*

## 为什么做

起因是一个具体的问题:小狼毫在暗黑破坏神 2 重制版(D2R)的聊天框里"不能输入"。查下来发现它其实是账户部署问题
(见 [docs/p0-probe.md](docs/p0-probe.md)),但这个过程暴露了更根本的事——想做的几件事全部卡在**前端层**:

- 按上下文重排候选、上屏后整句纠错,都需要读/改应用里的文字,只有前端能做;
- 候选异步刷新(模型算完再更新),librime 没有这种机制;
- 游戏等 UILess 应用的候选窗策略是前端行为。

所以决定自己掌握前端,引擎和数据继续用现成的(Rime 格式的寿命最长,Android/iOS/macOS/Linux 前端都读它)。

## 现状

| 阶段 | 状态 |
|---|---|
| P0 探针:量出 TSF 在真实应用(含 D2R)里的行为 | ✅ [p0-probe.md](docs/p0-probe.md) |
| P1 能打字:tip.dll + server.exe + librime + 候选窗 | ✅ 核心完成,记事本和 D2R 里验证过 [p1-frontend.md](docs/p1-frontend.md) |
| P1.5 完善:万象、词库积累与跨账户同步、简繁/中英、表情、候选窗打磨 | 进行中 [roadmap.md](docs/roadmap.md) |
| P2~P4 本地 AI:候选重排、整句纠错 | 未开始 |
| P5 安装包、签名、x86 | 未开始 |

**这是早期开发版本,还不能当成品使用**:没有安装程序(用开发脚本部署,要管理员权限)、没有代码签名、
候选窗没有鼠标点选、只做了 x64。已知限制全部显式列在 [p1-frontend.md](docs/p1-frontend.md) 第 6 节。

## 结构

```
应用进程 ── tip.dll(薄)── 命名管道(带版本号的协议,每个 Windows 账户一条)── server.exe ── librime(经 Engine trait)
                                                                           └── 候选窗(GDI)
                                                                           └── (规划)AI 客户端 ── 本地模型服务
```

- **数据层**:Rime 格式,不动。**引擎层**:librime C API 包在 `Engine` trait 后面,以后可换。
- **按键路径确定且快;AI 永远在旁路**,模型慢/崩/没启动,打字退回普通 Rime。
- **全部本地**,不联网。
- 设计细节和取舍:[docs/architecture.md](docs/architecture.md)。

## 构建与试用

前置:Windows 10/11 x64、Rust(MSVC 工具链)、**已安装的小狼毫**(本项目直接加载它自带的 `rime.dll`,
默认路径 `C:\Program Files\Rime\weasel-0.17.4`;不随仓库分发)。

```
cd ime
cargo test --workspace      # 没装小狼毫时,依赖 rime.dll 的测试自动跳过
cargo build

# 部署(管理员 PowerShell;会往 C:\Program Files\TypeInput 复制文件并登记输入法,每次换个 -Name):
#   -Build release 装优化构建(体积小、不弹控制台窗口);不加则用 target\debug
powershell -ExecutionPolicy Bypass -File tools\install_tip.ps1 -Name tip_r1.dll -Build release -Autostart
```

然后在"设置 → 时间和语言 → 语言和区域 → 中文(简体)→ 键盘"里能看到 **TypeInput**,`Win+空格` 切换。
首次使用时 server 由 tip 自动拉起,新账户第一次会在后台部署 Rime(约 19 秒),期间按键照常输入英文。

撤销:管理员运行 `"C:\Program Files\TypeInput\tsfctl.exe" uninstall --machine --tip=main`,并删除 HKLM `Run` 里的 `TypeInputServer`(如果用过 `-Autostart`)。

> ⚠️ 这会把一个**未签名的 DLL 注册为系统输入法**并被注入到你切换到它的应用里。只在你理解后果的机器上试。

**接入万象 + D2R 词库层**(可选,需要你已经部署过万象的 Rime 用户目录):

```
# 1. 复制一份万象用户目录给 TypeInput 专用(不要和小狼毫共用,用户词库同一时间只能有一个进程打开)
robocopy "%APPDATA%\Rime" "%APPDATA%\TypeInput\rime_wanxiang" /E /XD "*.userdb" sync log
# 2. 叠词库层(可加 --fuzzy z_zh,en_eng 开模糊音)
python -I tools\rime_layer.py "%APPDATA%\TypeInput\rime_wanxiang"
# 3. 写 %APPDATA%\TypeInput\config.txt:
#      schema = wanxiang
#      rime_user_dir = %APPDATA%\TypeInput\rime_wanxiang
#      punct = auto             # 标点策略(默认):中文模式用中文标点(。，);Shift 切英文后半角;
#                               # 中文模式下数字后面的 . , : 也保持半角(IP/小数/时间不用切模式)
#                               # 可选:ascii(永远半角) / chinese(永远交给引擎)
#      state_file = %APPDATA%\TypeInput\state.txt   # 中/英、简/繁 的持久化位置(一般不用改)
#      cand_font = Microsoft YaHei UI   # 候选窗字体(Windows 字体名;没有这个字体时自动用系统默认)
#      cand_size = 18                   # 候选窗字号(96 DPI 逻辑像素,10~40;高 DPI 屏上自动放大)
#      cand_theme = auto                # auto(跟随系统深浅色)/ light / dark
```

**候选窗**(普通应用里由输入法自己画,游戏里交给游戏画):
- **鼠标点选**:点哪个候选就上屏哪个(点在最上面的预编辑行不算);
- 圆角、细边框,超长候选/注释按窗口最大宽度截断(带省略号);
- 字体、字号、主题见上面的 `cand_*` 配置,改完重启 server 生效(杀 `typeinput-server.exe` 即可,tip 会拉起来)。
  提权运行的应用里 Windows 会拦下输入法合成的按键,这时点选不生效(日志有记录),用数字键或空格照常选。
- 缩放屏(125%/150%)上候选窗按显示器 DPI 放大,并修正了 DPI 不感知应用的光标坐标偏差。

**托盘菜单**(任务栏的"中/英"按钮,右键):中文/英文、简体/繁体、**同步词库**、**打开配置目录**。
中/英与简/繁是**全局**状态:切一次所有窗口都跟着变,重启后保持(写在 `state_file`)。
菜单里的**设置…**会打开原生设置窗口:选方案、标点策略、候选字体/字号/主题;保存后立即热加载,不用手改配置文件或重启输入法。窗口里也能同步词库、打开配置目录。

**词库同步**:菜单里点"同步词库"会把本账户学到的词合并进同步目录,同时读回那里已有的词(后台跑,不卡打字)。
同步目录就是 Rime 自己的规则:优先用用户目录 `installation.yaml` 里的 `sync_dir`,没写才用 `<rime_user_dir>\sync`。
所以跨账户互通有两种做法:

```
# 做法 A(Rime 原生,推荐):各账户的 installation.yaml 写同一个共享目录
#   sync_dir: '\\nas\RimeSync'          (UNC 或本地/同步盘都行)

# 做法 B:让 sync 目录指向同一处(管理员给每个账户建目录联接)
mklink /J "%APPDATA%\TypeInput\rime_wanxiang\sync" "D:\TypeInputSync"
```

然后各账户在托盘里点一次"同步词库"即可互相合并。同步期间按键照常交给应用,结束后自动恢复。

注意:接万象后新建会话要 0.5 秒左右,tip 在后台连接,所以**刚激活输入法的前半秒按键会放行**成原始字母。

回归测试:`ime/target/debug/tsfhost.exe --tip main --keys nihao --then space` 应得到"你好";
日志用 `dbgview.exe typeinput 600` 收集(先于被测应用启动)。
一键回归(单测 + 真链路 7 个用例,不需要管理员):

```
powershell -ExecutionPolicy Bypass -File tools\regress.ps1
```

## 仓库布局

| 路径 | 内容 |
|---|---|
| `ime/` | Rust 工作区:`proto` `engine` `ipc` `server` `tip`(正式)+ `probe_tip` `tsfctl` `tsfhost` `dbgview`(探针与工具) |
| `data/rime/` | 叠在万象之上的数据层:D2R 词库 `d2r.tsv`、常见错误输入 `typo.tsv`(可审阅的纯文本) |
| `tools/` | Python 脚本:直接驱动 `rime.dll` 做基线测评、延迟分析、无弹窗部署/同步;`rime_layer.py` 叠词库层、`rime_layer_check.py` 用真 librime 验证 |
| `docs/` | 架构、调研与基线实测、P0/P1 记录、路线图、[踩坑记录](docs/lessons.md) |

## 文档

- [架构](docs/architecture.md) · [P1 实现说明](docs/p1-frontend.md) · [路线图](docs/roadmap.md) · [错打纠正](docs/typo-correction.md)
- [P0 探针实测](docs/p0-probe.md) · [踩坑与更正记录](docs/lessons.md) · [调研与基线(历史)](docs/research.md)

## 致谢与关系

- [Rime / librime](https://rime.im)(BSD-3-Clause)提供引擎;[万象拼音](https://github.com/amzxyz/rime-wanxiang) 提供方案与语法模型思路。
- 读过小狼毫(Weasel)的候选列表实现来核对 TSF 行为,**没有复制它的代码**。新酷音 `windows-chewing-tsf`、水杉 `msime-windows`
  作为 Rust/TSF 先例被调研过(见 architecture.md 来源)。
- 本项目与上述项目没有隶属关系。

## 许可证

[MIT](LICENSE)。(发布前请确认:如果以后借鉴 GPL 项目的代码,分发时整个项目需要按 GPL 处理。)
