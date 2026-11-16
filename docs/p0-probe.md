# P0 探针:实测记录

对应 [architecture.md](architecture.md) 的 P0。目的不是做输入法,而是**在真实应用里量出 TSF 的行为**,
尤其回答"为什么小狼毫在暗黑破坏神 2 重制版(D2R)里不能输入"。代码在 `ime/crates/probe_tip`(探针本体)、
`tsfctl`(登记)、`tsfhost`(测试宿主)、`dbgview`(日志收集)。

**一句话结论**:D2R 完全支持 TSF 输入法(内联预编辑、候选列表数据都能用);小狼毫在那里"不能输入"的根因
是**游戏账户没有部署过 Rime**,和 D2R 无关。得出这个结论之前走了三个弯路,见第 5 节——比结论本身更有用。

## 1. 组成

| crate | 作用 |
|---|---|
| `probe_tip` | 最小 TSF 文本服务(cdylib)。字母键进缓冲区并内联显示;空格上屏固定文字;回车原样上屏;Esc 取消;F2 切内联/非内联;F3 上屏状态码;F4 上屏 30 字长文本(测长度限制)。观测全走 `OutputDebugString` |
| `tsfctl` | 登记/撤销:`install <dll> --machine [--tip=main]` / `uninstall --machine` / `status` |
| `tsfhost` | 测试宿主:自己的窗口 + EDIT/RICHEDIT,只在本进程激活输入法(`TF_IPPMF_FORPROCESS`),用 `SendInput` 发键。这是回归测试基线 |
| `dbgview` | 日志收集器:`OutputDebugString`(跨账户可见)+ 命名管道 + 本地 TCP,用于在目标进程里做环境自检 |

## 2. 登记与部署的硬事实

- **TSF 输入法条目必须写 HKLM,需要管理员**:普通权限 `RegisterProfile` 返回 0x80004005。
- **DLL 放在所有账户都可读的目录**(`C:\Program Files\...`)。放用户目录时,以别的账户运行的进程读不到。
- 被加载过的 DLL 不会卸载(`DllCanUnloadNow` 恒返回 S_FALSE:注入进程里卸载 DLL 风险大于收益),
  更新 DLL 必须换文件名并重启目标应用。
- 登记后"切到该输入法"才会被应用加载;系统设置里能看到条目,`Win+空格` 切换。

## 3. 测试宿主里的结果(经典 Edit / RichEdit)

| 项目 | 结果 |
|---|---|
| 激活 flags | 0x0(非 UILess) |
| 按键到 OnTestKeyDown / OnKeyDown | 是,`pic` 非空 |
| `BeginUIElement` 的 pbShow | **true**(应用允许输入法自己画候选窗) |
| StartComposition + range.SetText | 成功;RichEdit 能读到预编辑,经典 Edit 的 `GetWindowText` 读不到(composition 不在其中) |
| 空格提交 / 非内联直接插入 / 回车 / Esc | 全部成功 |
| context 静态标志 | `TRANSITORY=true`(经典 Edit 走 CUAS/IMM32 桥,疑似,未验证) |

- 最初用 `PostMessage` 往编辑框发 `WM_KEYDOWN` 做自动测试,探针**完全收不到**键。msctf 的键盘拦截只对真实输入
  (`SendInput` / 键盘)生效,合成消息绕过它。**测试必须用 `SendInput`,且宿主必须是前台窗口**。
- 激活输入法之后,焦点必须离开再回来,TSF 才会给控件绑定文档。

## 4. D2R 里的结果

| 项目 | 结果 |
|---|---|
| 激活 flags | **0x4 = `UIELEMENTENABLEDONLY`**:输入线程声明为 UILess |
| `BeginUIElement` 的 pbShow | **false**:应用要自己画候选窗 |
| 内联预编辑 | **被游戏渲染**(输入框里能看到拼音和光标) |
| 候选窗 | **游戏自己画**,数据来自 TIP 提供的 `ITfCandidateListUIElement`(探针没有任何画窗口的代码) |
| 非内联模式 | 看不到拼音,只有候选窗 → UILess 下必须"内联预编辑 + 提供 UIElement" |
| 上屏 | 短文本正常;**超长文本被静默丢弃**:`InsertTextAtSelection` / `SetText` 返回 S_OK,输入框里什么都没有(13~15 字符正常,30、36 字符被丢) |
| Alt-Tab | 触发 `OnCompositionTerminated`;游戏本身不主动终结 composition |
| 进程令牌 | Medium 完整性,未提权,非 AppContainer,非受限令牌 |
| 注入模块的 IPC 能力 | 写文件、读系统文件、**命名管道(跨账户)**、命名事件、本地 TCP 全部可用 |

**对设计的硬要求**(已落在 P1 实现里):
1. UILess 应用要靠 `ITfCandidateListUIElement` 交出候选数据,并内联预编辑;
2. **上屏后必须读回校验**,TSF 的返回值不可信;
3. 失焦会终结 composition,tip 要通知 server 清空组词;
4. tip 与 server 之间用命名管道没有问题。

## 5. 走过的三个弯路(最初以为 A,实测发现是 B)

这三条结论都曾被写进文档,后来全部推翻。保留下来,因为它们是排查"某应用里不工作"类问题最有价值的线索。

**弯路 1:"D2R 只从受信目录加载 DLL"**
- 现象:探针放用户目录时 D2R 的模块列表里没有它,放 `C:\Program Files\` 就加载了。
- 当时的推断:D2R/反作弊有加载目录白名单。
- 实测发现:**D2R 是以另一个 Windows 账户运行的**(多开游戏用多个账户),读不了开发账户的用户目录。是 ACL,不是策略。

**弯路 2:"注入模块在 D2R 里写不出文件"**
- 现象:四个目录里都找不到 D2R 的日志。
- 当时的推断:被拦截。
- 实测发现:写成功了,写进了**游戏账户自己的**用户目录,开发账户读不到(Access denied)。
  副产物:跨账户调试只能靠 `OutputDebugString`,所以有了 `dbgview`。

**弯路 3:"小狼毫没有把候选数据交给游戏"**
- 当时的推断:探针能让 D2R 画候选窗,所以小狼毫是没通过 `ITfCandidateListUIElement` 交数据。
- 读了小狼毫 `CandidateList.cpp` 后推翻:它实现了完整的接口,`pbShow=FALSE` 时也照常 `UpdateUIElement`。
- 真正的根因:**游戏账户从未部署 Rime**。该账户下的记事本里小狼毫也是"有预编辑框、无候选、空格上屏原始字母",
  和 D2R 症状一模一样;在那个账户里点"重新部署"后,记事本和 D2R 里都立刻有了候选。
  最初"记事本里正常"的对照是在**另一个账户**下做的。

**教训**:排查"某应用里不工作"之前,先确认应用进程的**用户、会话、完整性级别**和对照组一致。
另一个小教训:我曾把用户说的"输入什么都是你好探针"理解成"上屏成功",实际那是候选窗里的假候选。
没有读回文本之前,不要说"上屏成功"。

## 6. 多账户是主场景,不是边角

D2R 多开靠多个 Windows 账户。所以:
- TSF 输入法的"启用"、Rime 用户目录(用户词库)、server 实例都是**每账户一份**;
- 小狼毫安装包只给安装时的账户做 Rime 部署,"安装给所有用户"并不会给其它账户部署;
- 全新账户首次部署 Rime(编译朙月拼音简化字)实测 **18.7 秒**,期间不能卡键。

这些是 [p1-frontend.md](p1-frontend.md) 里设计决定的来源。

## 7. 使用说明

构建:`cd ime && cargo build`。登记探针(管理员):`ime/tools/install_dev.ps1 -Name probe_tip_r4.dll`。
在目标应用里测:切到探针,打字母看预编辑和候选,空格上屏。日志用 `dbgview.exe typeinput <秒数>` 收集
(**收集器要先于目标应用启动**:自检只在探针第一次激活时跑一次)。

## 8. 没做的

- 其它应用的兼容表:Chrome、VS Code、Windows Terminal、微信。
- 有文字时的"读光标前文字"(只测了空文档)。
- x86 DLL;沙盒应用(AppContainer)、管理员窗口下的管道连接。
