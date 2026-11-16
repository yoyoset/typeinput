# 踩坑与更正记录

按"最初以为 A,实测发现是 B"的格式。这类记录是排查同类问题最有价值的线索,所以连被推翻的推断也留着。
更细的来龙去脉在各自的文档里,这里只列结论。

## 排查方法

- **对照组要和实验组条件一致。**"记事本里小狼毫正常、D2R 里不行"的对照是在不同 Windows 账户下做的,
  导致查了三轮错误方向(目录白名单、文件写入被拦、没交出候选数据)。查"某应用里不工作"之前,先确认进程的
  用户、会话、完整性级别一致。→ [p0-probe.md](p0-probe.md) 第 5 节
- **"成功"要读回确认。** D2R 输入框对超长上屏返回 S_OK 却什么都不显示;"候选窗里出现的字"不等于"上屏成功"。
- **看不到日志先怀疑"写到别处了"**,再怀疑"被拦"。跨账户调试日志要走 `OutputDebugString`。
- **日志收集器必须先于目标进程启动**:一次性自检(只在第一次激活时跑)的输出,晚到的收集器接不到。

## TSF / Windows

- **TSF 输入法条目必须写 HKLM(需管理员)**,普通权限 `RegisterProfile` 失败。
- **`PostMessage` 的 `WM_KEYDOWN` 到不了 TSF 键盘钩子**,只有 `SendInput` 的真实输入才会触发 `OnKeyDown`;
  测试宿主必须是前台窗口。设置前台窗口被系统拒绝时,临时 `AttachThreadInput` 到当前前台线程再设置。
- 激活输入法后,焦点要离开再回来,TSF 才给控件绑定文档。
- `OnTestKeyDown` 和 `OnKeyDown` 的 `lparam` 只差重复计数位;缓存结果按"虚拟键码 + 扫描码"匹配。
- **经典 Edit 控件读不到 composition 文本**(`GetWindowText` 不含),RichEdit 能读到。测试时别被这个骗了。
- `UILess` 线程(`ActivateEx` 标志 0x4)里,应用会拒绝输入法自己画窗口(`pbShow=false`),
  必须内联预编辑 + 提供 `ITfCandidateListUIElement`,否则用户什么都看不到。
- 失焦(Alt-Tab)会终结 composition,要在 `OnCompositionTerminated` 里通知后端清空组词。
- 被注入的 DLL:`DllMain` 里只存模块句柄;所有 COM 入口 `catch_unwind`(panic 不能穿过 FFI 边界,
  所以 workspace **不能**设 `panic = "abort"`);永不卸载;不能依赖 VC 运行库(用静态 CRT)。
- 管道客户端**必须带超时**:调用发生在宿主应用的按键线程上,server 卡死而无限期阻塞会冻住整个应用。
- `std::fs::File` 打开命名管道可以用,但没有超时;带超时要用重叠 IO + `CancelIoEx`。

## Rime / librime

- `enable_correction`(librime 的拼音纠错)会把**正确**的输入改错且更慢,真实配置里关掉。→ [research.md](research.md) 第 7 节
- 20 个 Lua 组件每个 1~2 ms,是累加出来的,没有单个大头;只测"连续按键"会低估真实延迟(真人节奏下慢约 60%)。
- 同一个用户目录同一时间只能有一个进程打开(LevelDB 锁);两个前端同时用会冲突。
- 全新用户目录首次部署(编译朙月拼音简化字)要 **18.7 s**,必须放后台线程,期间放行所有键。
- 判断"部署完成"不能看 `build/default.yaml`——部署中途被杀时它已经存在而编译结果不完整;用自己写的标记文件。
- 新建 Rime 会话 + 选方案要 ~110 ms,不要放在第一个键的路径上(预热备用会话)。
- `RimeApi` 结构体的成员顺序一变全错:按名字表查下标,加载时校验 `data_size`。
- 小狼毫安装包只给安装时的账户部署 Rime;"安装给所有用户"不会给其它账户部署。其它账户要在托盘里"重新部署"一次。

## 构建与工程

- Windows PowerShell 5.1 把**无 BOM 的 UTF-8 脚本**当 ANSI 读,中文注释变乱码导致解析失败(且提权后的脚本一开始就失败、
  没有任何输出)。含中文的 `.ps1` 要存成带 BOM 的 UTF-8。
- 提权脚本的输出要重定向到文件;提权进程的 stdout 回不到调用方。
- 重叠 IO 取消后要等 `GetOverlappedResult(wait=true)`,缓冲区才能安全释放。
- 被加载过的 DLL 覆盖同名文件会失败:部署脚本每次换文件名。
