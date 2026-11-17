# P1:能打字的前端——实现说明

状态:已完成并在测试宿主(Edit / RichEdit)、记事本、D2R 里验证。设计背景见 [architecture.md](architecture.md),
P0 实测见 [p0-probe.md](p0-probe.md)。这份文档只记**为什么这样实现**和**已知限制**,不复述代码。

## 1. 代码布局(`ime/` Rust 工作区)

| crate | 角色 | 测试 |
|---|---|---|
| `proto` | tip ↔ server 的二进制协议(小端、长度前缀帧、版本号;不认识的消息返回 `Unknown`,不崩) | 6 个单测:往返、截断、非法 UTF-8、帧上限 |
| `engine` | `Engine` trait + librime 直接绑定(动态加载 `rime.dll`,不需要头文件)+ 按键映射 `keymap` + 配置解析 `config` | 9 个单测;1 个真 librime 集成测试(全新用户目录部署并打字) |
| `ipc` | 管道传输:名字带用户 SID、DACL 只给本用户 + SYSTEM、带超时的重叠 IO 客户端 | 5 个测试:真管道往返、server 不回应时超时返回 |
| `server` | 每账户一个常驻进程:会话核心(`core`,引擎用 trait 注入)、GDI 候选窗(`ui`)、日志、管道循环 | 9 个单测(mock 引擎);1 个端到端(真实 server 进程 + 真管道 + 真 librime) |
| `tip` | 注入应用的薄 DLL:TSF 接口、按键转发、内联预编辑、上屏读回校验、`ITfCandidateListUIElement` | 3 个单测;其余靠 `tsfhost` 回归 |
| `probe_tip` `tsfctl` `tsfhost` `dbgview` | P0 探针、登记工具、测试宿主、日志收集器 | tsfhost 是 tip 的回归基线 |

## 2. 一次按键怎么走

```
应用线程                      tip.dll                           server.exe
  按键 ──► OnTestKeyDown ──► Key{vk, 按布局算出的字符, 修饰键} ──► 映射成 Rime keysym → process_key
                              ◄── Key{eat, commit?, ui?}  ◄──────  取 commit + 当前预编辑/候选页
          (缓存应答)
  按键 ──► OnKeyDown ───────► 复用缓存的应答(不再问 server)
                              ├ commit → 写进应用(composition 范围替换 + EndComposition),再读回校验
                              ├ ui     → 内联预编辑(SetText)+ 更新 UIElement 候选 + 报告光标矩形
                              └ 无 ui  → 取消 composition、结束 UIElement
                              Pos{可见?, 光标矩形} ──► server:应用允许输入法画窗口时才画候选窗
```

关键决定:

- **不做 TestKeyDown 试运行**:librime 没有 dry-run。tip 在 `OnTestKeyDown` 里真处理并缓存结果,`OnKeyDown`
  按"虚拟键码 + 扫描码"匹配后复用(两者的 `lparam` 只差重复计数位)。小狼毫也是这么做的。
  代价:应用若只调 TestKeyDown 不调 KeyDown,引擎状态会超前一步——目前没遇到。
- **字符由 tip 按当前键盘布局算**(`ToUnicodeEx`,flags=4 不改变死键状态),server 只看字符和虚拟键码,
  不依赖键盘布局知识。非 ASCII 字符不交给引擎(拿不准就放行,宁可漏吃也不误吞)。
- **修饰键的释放要转发**:Rime 的"Shift 单击切中英文"靠 Shift 的 release 事件。
- **候选窗二选一**:`BeginUIElement` 返回 `pbShow=true`(普通应用)→ server 在光标处画窗口;`false`(游戏)→ 不画,
  候选数据通过 UIElement 交给应用。两种情况 tip 都会提供 UIElement。
- **上屏后读回校验**:提交后读光标前同样长度的文字对比,不一致就记日志"很可能被应用静默丢弃"。
  **目前只记日志,没有补救**(分段重试是后续项)。

**连接在后台建立**(接万象后加的):tip 在 `Activate` 时就起一个后台线程连接并 Hello,按键线程的 `ensure()` 永远不阻塞,
只领走已连好的连接;连好之前的键一律放行。server 在 Hello 里就建好引擎会话(不留到第一个键),引擎晚于连接就绪时
对已连上的会话补建。原因:接万象后新建会话 530~600 ms,而按键路径超时只有 250 ms。

## 3. 多账户与安全

- 管道名 `\\.\pipe\typeinput-<用户SID>-v<协议版本>`;DACL = 本用户 + SYSTEM 完全控制,外加一个低完整性级别的写入许可
  (保护模式的浏览器等低完整性进程需要)。**不放 Everyone**——P0 探针为了测通道放开过,正式版不行。
- 客户端以 `SECURITY_ANONYMOUS` 打开管道,不让 server 模拟我们的身份。
- 单实例:server 用 `Local\typeinput-server-<SID>` 互斥量;重复启动立即退出。
- **server 的拉起**:登录自启项(`install_tip.ps1 -Autostart` 写 HKLM Run)为主;tip 在连不上时限频(10 s)拉起一次作兜底。
  默认不写自启项——这是持久化配置,装不装由用户决定。
- 每账户的 Rime 用户目录:`%APPDATA%\TypeInput\rime`;共享数据目录(方案、词库)默认指向小狼毫安装目录的 `data`。

## 4. 实测数据

| 项目 | 数值 | 条件 |
|---|---|---|
| 全新账户首次部署 Rime(编译朙月拼音简化字) | **18.7 s** | server 后台线程;期间所有键放行,不卡应用 |
| 管道每键往返 | ~0.2 ms | debug 构建,本机,e2e 测试里测得 |
| 新建引擎会话(朙月拼音) | 110~133 ms | 创建 Rime 会话 + 选方案 |
| 新建引擎会话(万象) | **530~600 ms** | 加载词典 + 20 个 Lua;现在发生在 Hello(tip 的后台线程),不在按键路径上;已部署并实测:整条链路 7 个用例全对 |

## 5. 自检清单 / 复现方法

```
cd ime
cargo test --workspace                       # 没装小狼毫时,依赖 rime.dll 的集成/端到端测试自动跳过
cargo build                                  # 产物在 target/debug
powershell -ExecutionPolicy Bypass -File tools/install_tip.ps1 -Name tip_r1.dll   # 管理员;每次换个 -Name
target/debug/tsfhost.exe --tip main --keys nihao --then space                      # 回归:应得到"你好"
target/debug/dbgview.exe typeinput 600 > log.txt                                   # 收集 tip/server 日志(先于被测应用启动)
```

## 6. 已知限制(显式列出,不让它们悄悄存在)

1. 候选窗**没有鼠标点选**。
2. **DPI**:server 按显示器 DPI 缩放字体,但 tip 报告的光标坐标来自应用自己的 DPI 感知模式,
   DPI 不感知的应用在缩放显示器上位置可能偏。
3. 候选窗是朴素的 GDI 列表(无阴影、圆角、皮肤)。
4. 上屏被应用静默丢弃时(D2R 超长文本)只记日志,不补救。
5. server 目前被 `Stop-Process`/任务管理器杀掉时**不会优雅退出**,最近的用户词库写入可能丢失——需要加退出处理(见 roadmap)。
6. 默认方案是朙月拼音简化字;万象、用户词库同步、简繁/中英状态指示都还没接(见 roadmap)。
7. 只做了 x64;32 位应用要等 x86 DLL。
8. server 没响应时 tip 最多阻塞 250 ms/次,之后断开连接并降级为"不吃键",1 秒后重连——不会卡死应用,但那 250 ms 是用户能感觉到的。
