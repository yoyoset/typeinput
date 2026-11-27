# P1:能打字的前端——实现说明

状态:已完成并在测试宿主(Edit / RichEdit)、记事本、D2R 里验证。设计背景见 [architecture.md](architecture.md),
P0 实测见 [p0-probe.md](p0-probe.md)。这份文档只记**为什么这样实现**和**已知限制**,不复述代码。

## 1. 代码布局(`ime/` Rust 工作区)

| crate | 角色 | 测试 |
|---|---|---|
| `proto` | tip ↔ server 的二进制协议(小端、长度前缀帧、版本号;不认识的消息返回 `Unknown`,不崩) | 6 个单测:往返、截断、非法 UTF-8、帧上限 |
| `engine` | `Engine` trait + librime 直接绑定(动态加载 `rime.dll`,不需要头文件)+ 按键映射 `keymap` + 配置解析 `config` | 25 个单测;1 个真 librime 集成测试(全新用户目录部署并打字) |
| `ipc` | 管道传输:名字带用户 SID、DACL 只给本用户 + SYSTEM、带超时的重叠 IO 客户端 | 5 个测试:真管道往返、server 不回应时超时返回 |
| `server` | 每账户一个常驻进程:会话核心(`core`)、标点策略(`policy`)、纠错线程(`corrector`)、GDI 候选窗(`ui`)、日志、管道循环 | 30 个单测(mock 引擎);6 个真引擎 e2e(端到端/标点/退格/Shift 状态/中英简繁/错打) |
| `tip` | 注入应用的薄 DLL:TSF 接口、按键转发、内联预编辑、上屏读回校验、`ITfCandidateListUIElement`、语言栏 | 8 个单测(按键分类/语言栏/文档);TSF 行为靠 `tsfhost` 回归 |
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
  同一个键的第二次 `OnTestKeyDown`(Word 2010 x64 会对一次按键连调多次)直接复用缓存,不会再问一遍。
  代价:应用若只调 TestKeyDown 不调 KeyDown,引擎状态会超前一步——目前没遇到。
- **字符由 tip 按当前键盘布局算**(`ToUnicodeEx`,flags=4 不改变死键状态),server 只看字符和虚拟键码,
  不依赖键盘布局知识。非 ASCII 字符不交给引擎(拿不准就放行,宁可漏吃也不误吞)。
- **每个键的抬起都送 server**(小狼毫的做法),抬起产生的上屏/预编辑变化照样写进应用。
  为什么:万象的"退格限制"用**任意键的抬起**复位内部状态,少送就会残留。实测抬起每次约 0.11 ms(见第 4 节),
  可以忽略;`server` 对抬起不推进纠错代数、不重画候选窗。
- **标点策略(`punct`,默认 `auto`)**:中文模式下普通文字后面的标点交给引擎,输出中文标点(`。，`);
  Shift 切到英文后标点原样上屏;**中文模式下数字后面的 `. , :` 保持半角**(IP、小数、时间、千分位),
  这样不用切模式就能打 IP。组词中按标点则先上屏候选、再接中文标点(`ni.` → `你。`)。
  `` ` ``(反查)和 `/`(万象符号菜单)始终交给引擎。写 `punct = ascii` 永远半角,`punct = chinese` 永远交给引擎。
- **输入为空时的退格一律交给应用**:引擎里没有输入时,退格没有任何属于输入法的工作可做,
  server 直接放行,不依赖方案自己的"退格限制"实现。
- **修饰键的释放要转发**:Rime 的"Shift 单击切中英文"靠 Shift 的 release 事件。
- **候选窗二选一**:`BeginUIElement` 返回 `pbShow=true`(普通应用)→ server 在光标处画窗口;`false`(游戏)→ 不画,
  候选数据通过 UIElement 交给应用。两种情况 tip 都会提供 UIElement。
- **点选靠合成的数字键**:候选窗在 server 进程里,而"把文字写进应用"只能由 tip 在应用进程里做。所以在窗口上
  点到第几个候选,就 `SendInput` 一个对应的数字键;它走用户按键的同一条路(tip → server → 引擎选候选 → 上屏),
  编号规则(页内序号,纠错候选接着往后数)也因此天然一致。代价是提权应用里 UIPI 会拦下合成输入,点选不生效。
- **光标矩形要换成物理像素**:候选窗是 server(per-monitor DPI aware)画的,而 TSF 给的文本外接矩形在**应用自己的**
  DPI 感知坐标系里。tip 先 `LogicalToPhysicalPointForPerMonitorDPI` 再上报,否则 DPI 不感知的应用在 150% 屏上
  候选窗会偏到 2/3 处(实测:窗口画在 (200,215) 而不是 (300,322))。
- **上屏后读回校验**:提交后读光标前同样长度的文字对比,不一致就记日志"很可能被应用静默丢弃"。
  **目前只记日志,没有补救**(分段重试是后续项)。

**连接在后台建立,但首键不会盲目放行**:tip 在 `Activate` 里起后台线程连接并 Hello;按键遇到正在连接时最多等 2 秒。
原因:万象会话创建要 0.5~0.9 秒;server 刚被杀掉时,旧管道的第一个请求还会遇到断管。
现在连接线程发现管道不存在会先拉起 server 并在后台持续重试;server/引擎暂未就绪时回 `NotReady`,tip 会重发这个
尚未处理的首键。旧管道明确断开或 `NoSession` 时也会重连并重发一次;**不重发超时**(server 可能已经处理了键,
防止重复输入)。正常已连接按键不受这 2 秒上限影响。
此前的修复仍保留:纠错每打一个字符就让出引擎锁(Hello 61→19 ms)、断线 100 ms 重试、`ERROR_PIPE_BUSY`
用 `WaitNamedPipe`;server 在 Hello 里建好引擎会话(不留给第一个键)。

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
| GetStatus 往返 / 字母按下 / 字母抬起 / 退格按下 | 79 µs / 2.8 ms / 112 µs / 0.7 ms | debug 构建 + 万象(20 个 Lua),本机沙盒 |
| **release**:GetStatus / 字母按下 / 字母抬起 | 0.069 ms / 3.10 ms(p99 7.9)/ 0.100 ms | release 构建 + 万象,本机 |
| 冷启动到第一个键可用 | **693 ms**(一次性加载 schema)/ 之后每个新会话 ~0.5 ms | release;引擎初始化本身 8 ms,其余是 librime 第一次加载 20 个 Lua + 词典 |
| Hello(切换输入法/切应用时建会话) | 0.3~0.8 ms;纠错占着引擎锁时 61 ms → 改后 19 ms | 同一台机器,debug 构建 |
| server 冷启动(引擎就绪) | 1070 ms → **8 ms** | 根因是 user.yaml 被当成配置源,每次启动都重新部署;排除后 deploy=false |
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

1. 候选窗**提权应用里不能点选**:Windows 的 UIPI 会拦下输入法的合成按键(数字键照常可用)。
2. **DPI**:候选窗按显示器 DPI 缩放;tip 上报光标矩形前用 `LogicalToPhysicalPointForPerMonitorDPI` 换成物理像素
   (DPI 不感知的应用在 150% 屏上给的是逻辑坐标,不换算窗口会偏)。Windows 10 1607 之前没有这个 API,那里仍会偏。
3. 候选窗有圆角、边框和深浅色主题,但**没有阴影和皮肤**;也没有鼠标悬停高亮、滚轮翻页。
4. 上屏被应用静默丢弃时(D2R 超长文本)只记日志,不补救。
5. 注销/关机会先 `RimeFinalize`(用户词典落盘);但 `Stop-Process`/任务管理器走 `TerminateProcess`,进程内没有代码能拦住,最近的词库写入可能丢。
6. 默认方案是朙月拼音简化字,可配置成万象;简繁/中英状态指示、原生设置窗口、Rime 词库同步与渐进式候选习惯重排已接(见 README 与 roadmap)。
7. 只做了 x64;32 位应用要等 x86 DLL。
8. server 没响应时 tip 最多阻塞 250 ms/次,之后断开连接并降级为"不吃键",1 秒后重连——不会卡死应用,但那 250 ms 是用户能感觉到的。
