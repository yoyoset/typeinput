//! TypeInput 文本服务(tip.dll):被注入到每个应用进程里的**薄**前端。
//!
//! 它只做三件事,其余都在 server.exe 里(v2 §3):
//!   1. 接管按键:把按键(vk + 按布局算出的字符 + 修饰键)发给 server,按应答决定吃不吃;
//!   2. 按应答写文本:预编辑用 composition 内联显示,上屏用 composition 范围替换,上屏后读回校验;
//!   3. 呈现候选:同时提供 ITfCandidateListUIElement(UILess 应用如 D2R 自己画),
//!      并在应用允许输入法自己画(pbShow=TRUE)时通知 server 在光标处画候选窗。
//!
//! 由 P0 实测得出的约束:
//!   - D2R 里 flags=0x4(UILess)、pbShow=false:必须内联预编辑 + 提供 UIElement,否则看不到拼音和候选。
//!   - D2R 输入框会静默丢弃超长上屏(返回 S_OK 但没文字)→ 上屏后读回校验,失败要留下日志(不能假装成功)。
//!   - Alt-Tab 会终结 composition → 在 OnCompositionTerminated 里通知 server 清掉组词。
//!   - 被注入进程里不能崩:所有 COM 入口都用 catch_unwind 兜住,panic 不能穿过 FFI 边界。
//!   - server 卡死不能卡住应用:管道调用都有超时,超时后降级为"不吃键"并稍后重连。

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use proto::{Request, Response, Ui};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::TextServices::*;

pub const CLSID_TIP: GUID = GUID::from_u128(0x5e2a9c41_7d38_4f0b_a6c5_1b84d93e07f2);
pub const PROFILE_TIP: GUID = GUID::from_u128(0xc93f1a6e_2b57_4d84_9e10_f3a7b5d82c46);
const GUID_UIELEMENT: GUID = GUID::from_u128(0x8d41b7f3_52c9_4e60_a1d8_09b3e7c5f264);

const KEY_TIMEOUT: Duration = Duration::from_millis(250);

// ---------------------------------------------------------------- 基础设施
static MODULE: AtomicIsize = AtomicIsize::new(0);

pub(crate) fn exe_name() -> &'static str {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| {
        let mut buf = [0u16; 520];
        let n = unsafe { GetModuleFileNameW(None, &mut buf) } as usize;
        String::from_utf16_lossy(&buf[..n.min(buf.len())]).rsplit('\\').next().unwrap_or("?").to_string()
    })
}

pub(crate) fn module_dir() -> Option<std::path::PathBuf> {
    let h = MODULE.load(Ordering::Relaxed);
    if h == 0 {
        return None;
    }
    let mut buf = [0u16; 520];
    let n = unsafe { GetModuleFileNameW(Some(HMODULE(h as *mut _)), &mut buf) } as usize;
    let p = std::path::PathBuf::from(String::from_utf16_lossy(&buf[..n.min(buf.len())]));
    p.parent().map(|p| p.to_path_buf())
}

/// 日志只走 OutputDebugString:P0 教训——写文件的人和读文件的人不是同一个账户(多开游戏用别的账户)时读不到。
pub(crate) fn ods(msg: &str) {
    use windows::Win32::System::Diagnostics::Debug::OutputDebugStringW;
    let line = format!("typeinput: pid={} {} | tip | {msg}", std::process::id(), exe_name());
    let w: Vec<u16> = line.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe { OutputDebugStringW(PCWSTR(w.as_ptr())) };
}

/// panic 不能穿过 FFI 边界(会让宿主应用崩溃)。
fn guard<T>(default: T, what: &str, f: impl FnOnce() -> T) -> T {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => v,
        Err(_) => {
            ods(&format!("PANIC 在 {what} 里被拦截"));
            default
        }
    }
}


// ---------------------------------------------------------------- 候选 UIElement
#[derive(Default, Clone)]
struct CandData {
    items: Vec<String>,
    sel: u32,
}

// ---------------------------------------------------------------- COM 入口兜底
/// panic 绝不能穿过 FFI 边界(会让宿主应用崩溃)。**每个** COM 入口都套这一层——包括
/// 应用可以直接调的 `ITfUIElement` / `ITfCandidateListUIElement` / `ITfLangBarItem*` / `ITfEditSession`。
/// 用法:`com_guard!("方法名", 出错时的默认值, { ...原函数体... })`。
macro_rules! com_guard {
    ($what:literal, $default:expr, $body:block) => {
        crate::guard($default, $what, || $body)
    };
}

// 子模块要在宏定义之后声明,才能看到 `com_guard!`(macro_rules 是文本作用域)
mod langbar;
mod link;

use link::Link;

#[implement(ITfCandidateListUIElement)]
struct CandElement {
    data: Arc<Mutex<CandData>>,
    shown: Mutex<bool>,
}

impl ITfUIElement_Impl for CandElement_Impl {
    fn GetDescription(&self) -> Result<BSTR> {
        com_guard!("GetDescription", Err(E_FAIL.into()), { Ok(BSTR::from("TypeInput candidates")) })
    }
    fn GetGUID(&self) -> Result<GUID> {
        com_guard!("GetGUID", Err(E_FAIL.into()), { Ok(GUID_UIELEMENT) })
    }
    fn Show(&self, bshow: BOOL) -> Result<()> {
        com_guard!("UIElement::Show", Err(E_FAIL.into()), {
            if let Ok(mut g) = self.shown.lock() {
                *g = bshow.as_bool();
            }
            Ok(())
        })
    }
    fn IsShown(&self) -> Result<BOOL> {
        com_guard!("IsShown", Err(E_FAIL.into()), {
            Ok(BOOL::from(self.shown.lock().map(|g| *g).unwrap_or(false)))
        })
    }
}

impl ITfCandidateListUIElement_Impl for CandElement_Impl {
    fn GetUpdatedFlags(&self) -> Result<u32> {
        com_guard!("GetUpdatedFlags", Err(E_FAIL.into()), {
            Ok(TF_CLUIE_DOCUMENTMGR | TF_CLUIE_COUNT | TF_CLUIE_SELECTION | TF_CLUIE_STRING | TF_CLUIE_CURRENTPAGE)
        })
    }
    fn GetDocumentMgr(&self) -> Result<ITfDocumentMgr> {
        com_guard!("GetDocumentMgr", Err(E_FAIL.into()), { Err(E_NOTIMPL.into()) })
    }
    fn GetCount(&self) -> Result<u32> {
        com_guard!("GetCount", Err(E_FAIL.into()), { Ok(self.data.lock().map(|d| d.items.len() as u32).unwrap_or(0)) })
    }
    fn GetSelection(&self) -> Result<u32> {
        com_guard!("GetSelection", Err(E_FAIL.into()), { Ok(self.data.lock().map(|d| d.sel).unwrap_or(0)) })
    }
    fn GetString(&self, uindex: u32) -> Result<BSTR> {
        com_guard!("GetString", Err(E_FAIL.into()), {
            let d = self.data.lock().map_err(|_| Error::from(E_FAIL))?;
            d.items.get(uindex as usize).map(|s| BSTR::from(s.as_str())).ok_or_else(|| E_INVALIDARG.into())
        })
    }
    // 服务端每次只给当前页,所以对应用来说永远是"一页"
    fn GetPageIndex(&self, pindex: *mut u32, usize_: u32, pupagecnt: *mut u32) -> Result<()> {
        com_guard!("GetPageIndex", Err(E_FAIL.into()), {
            unsafe {
                if !pupagecnt.is_null() {
                    *pupagecnt = 1;
                }
                if !pindex.is_null() && usize_ >= 1 {
                    *pindex = 0;
                }
            }
            Ok(())
        })
    }
    fn SetPageIndex(&self, _pindex: *const u32, _upagecnt: u32) -> Result<()> {
        com_guard!("SetPageIndex", Err(E_FAIL.into()), { Ok(()) })
    }
    fn GetCurrentPage(&self) -> Result<u32> {
        com_guard!("GetCurrentPage", Err(E_FAIL.into()), { Ok(0) })
    }
}

// ---------------------------------------------------------------- 编辑会话
#[implement(ITfEditSession)]
struct Session {
    f: Box<dyn Fn(u32) -> Result<()>>,
}

impl ITfEditSession_Impl for Session_Impl {
    fn DoEditSession(&self, ec: u32) -> Result<()> {
        // 会话体是我们自己的闭包(会碰 TSF 文档),同样不能把 panic 漏给宿主
        com_guard!("DoEditSession", Err(E_FAIL.into()), { (self.f)(ec) })
    }
}

fn run_session(ctx: &ITfContext, tid: u32, what: &str, f: impl Fn(u32) -> Result<()> + 'static) -> bool {
    let s: ITfEditSession = Session { f: Box::new(f) }.into();
    match unsafe { ctx.RequestEditSession(tid, &s, TF_ES_SYNC | TF_ES_READWRITE) } {
        Ok(hr) if hr.0 >= 0 => true,
        Ok(hr) => {
            ods(&format!("edit-session[{what}] 会话 hr={:#010x}", hr.0 as u32));
            false
        }
        Err(e) => {
            ods(&format!("edit-session[{what}] 请求失败 {:#010x}", e.code().0 as u32));
            false
        }
    }
}

/// 读光标前最多 n 个 UTF-16 单元。用于上屏后的读回校验。
fn read_before_caret(pic: &ITfContext, ec: u32, n: i32) -> Result<Vec<u16>> {
    unsafe {
        let mut sel = [TF_SELECTION::default()];
        let mut fetched = 0u32;
        pic.GetSelection(ec, TF_DEFAULT_SELECTION, &mut sel, &mut fetched)?;
        let range = sel[0].range.as_ref().ok_or_else(|| Error::from(E_FAIL))?.Clone()?;
        range.Collapse(ec, TF_ANCHOR_START)?;
        let mut shifted = 0i32;
        range.ShiftStart(ec, -n, &mut shifted, std::ptr::null())?;
        let mut buf = vec![0u16; n as usize + 1];
        let mut got = 0u32;
        range.GetText(ec, 0, &mut buf, &mut got)?;
        buf.truncate(got as usize);
        Ok(buf)
    }
}

/// `haystack` 是否以 `needle` 结尾(UTF-16 单元)。纯函数,单元测试覆盖。
pub fn ends_with_units(haystack: &[u16], needle: &[u16]) -> bool {
    haystack.len() >= needle.len() && haystack[haystack.len() - needle.len()..] == *needle
}

// ---------------------------------------------------------------- 键盘输入
fn key_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { (GetKeyState(vk.0 as i32) as u16 & 0x8000) != 0 }
}

fn current_mods() -> u8 {
    let mut m = 0;
    if key_down(VK_SHIFT) {
        m |= proto::MOD_SHIFT;
    }
    if key_down(VK_CONTROL) {
        m |= proto::MOD_CTRL;
    }
    if key_down(VK_MENU) {
        m |= proto::MOD_ALT;
    }
    if unsafe { GetKeyState(VK_CAPITAL.0 as i32) } & 1 != 0 {
        m |= proto::MOD_CAPS;
    }
    m
}

/// 按当前键盘布局和修饰键算出这个键产生的字符。flags=4 表示不改变死键状态(Win10 1607+)。
fn produce_char(vk: u32, lparam: isize) -> u32 {
    unsafe {
        let mut state = [0u8; 256];
        if GetKeyboardState(&mut state).is_err() {
            return 0;
        }
        let scan = ((lparam >> 16) & 0xFF) as u32;
        let mut buf = [0u16; 8];
        let n = ToUnicodeEx(vk, scan, &state, &mut buf, 4, Some(GetKeyboardLayout(0)));
        if n == 1 {
            buf[0] as u32
        } else {
            0
        }
    }
}

fn is_modifier(vk: u32) -> bool {
    matches!(vk, 0x10 | 0x11 | 0x12 | 0x14 | 0xA0..=0xA5)
}

/// 哪些键的**抬起**事件要送给引擎:除了"已被输入法处理"的占位键,全都送。
///
/// 这是小狼毫(Weasel)的做法:它的 `OnTestKeyUp` 不筛键,每个抬起都转给引擎。
/// 万象的"退格限制"靠**任意一个键的抬起**复位(super_processor.lua 的 handle_backspace);
/// 少送抬起,那个状态就会一直留着,表现为"有时候退格删不掉已上屏的字"。
/// 代价是每个键多一次管道往返(~0.2 ms),换来的是引擎状态和真实键盘一致。
fn release_relevant(vk: u32) -> bool {
    vk != 0xE5 // VK_PROCESSKEY:已经被输入法自己处理过的占位键,没有键码可送
}

fn scan_of(lparam: isize) -> u32 {
    ((lparam >> 16) & 0xFF) as u32
}

// ---------------------------------------------------------------- 文本服务本体
struct State {
    tm: Option<ITfThreadMgr>,
    tid: u32,
    flags: u32,
    cookie: u32,
    comp: Option<ITfComposition>,
    last_ui: Option<Ui>,
    ui_id: Option<u32>,
    cand: Option<ITfCandidateListUIElement>,
    cand_data: Arc<Mutex<CandData>>,
    pb_show: bool,
    /// 上一次向 server 上报的光标矩形与可见状态(同一轮组词坐标不变时不重复发 Pos IPC)。
    last_pos: Option<(bool, i32, i32, i32)>,
    /// OnTestKeyDown 里已经向 server 问过的结果,OnKeyDown 复用(librime 没有 dry-run)。
    cache: Option<(u32, u32, Response)>,
    /// OnTestKeyUp 里已经问过 server 的结果(同 `cache`,但是抬起事件)。
    up_cache: Option<(u32, u32, Response)>,
    link: Link,
    /// 语言栏按钮(任务栏"中/英"指示)和它的状态句柄。
    langbar: langbar::Handle,
    lb_item: Option<ITfLangBarItemButton>,
}

struct Shared(Mutex<State>);
// 所有回调都在同一个套间线程上,Mutex 只为满足 Sync。
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

#[implement(ITfTextInputProcessorEx, ITfKeyEventSink, ITfThreadMgrEventSink, ITfCompositionSink)]
struct Tip {
    st: Arc<Shared>,
}

impl Tip {
    fn new() -> Self {
        Tip {
            st: Arc::new(Shared(Mutex::new(State {
                tm: None,
                tid: 0,
                flags: 0,
                cookie: 0,
                comp: None,
                last_ui: None,
                ui_id: None,
                cand: None,
                cand_data: Arc::new(Mutex::new(CandData::default())),
                pb_show: true,
                last_pos: None,
                cache: None,
                up_cache: None,
                link: Link::new(),
                langbar: langbar::Handle::new(),
                lb_item: None,
            }))),
        }
    }
}

fn lock<'a>(m: &'a Mutex<State>) -> std::sync::MutexGuard<'a, State> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn do_activate(this: &Tip_Impl, ptim: Ref<ITfThreadMgr>, tid: u32, flags: u32) -> Result<()> {
    let tm: ITfThreadMgr = ptim.ok()?.clone();
    unsafe {
        let ks: ITfKeystrokeMgr = tm.cast()?;
        let sink: ITfKeyEventSink = this.to_interface();
        ks.AdviseKeyEventSink(tid, &sink, true)?;
        let src: ITfSource = tm.cast()?;
        let tsink: ITfThreadMgrEventSink = this.to_interface();
        let unk: IUnknown = tsink.cast()?;
        let cookie = src.AdviseSink(&ThreadMgrEventSinkIid(), &unk).unwrap_or(0);
        let mut st = lock(&this.st.0);
        st.cookie = cookie;
        st.tm = Some(tm.clone());
        st.tid = tid;
        st.flags = flags;
        // 激活时就把连接建好(最多等 FIRST_KEY_WAIT)。切换输入法/切应用后用户往往马上就打字,
        // 后台连接如果晚几毫秒,第一个字母就会被放行成英文(用户实测过)。
        st.link.ensure_key();
        let handle = st.langbar.clone();
        drop(st);
        install_langbar(this, &tm, handle);
    }
    ods(&format!("Activate tid={tid} flags={flags:#x} UILess={}", flags & TF_TMAE_UIELEMENTENABLEDONLY != 0));
    Ok(())
}

/// 在语言栏(任务栏托盘)里加"中/英"按钮。失败只记日志,不影响打字。
fn install_langbar(this: &Tip_Impl, tm: &ITfThreadMgr, handle: langbar::Handle) {
    use langbar::Action;
    let st = this.st.clone();
    // 把"菜单选的目标值"变成"需要时才发 Toggle":server 的状态是全局的,已经一致就不打扰它
    let toggle = {
        let st = st.clone();
        move |what: u8, target: bool| {
            let cur = lock(&st.0).langbar.status();
            let same = if what == proto::TOGGLE_ASCII { target == cur.ascii } else { target == cur.traditional };
            if same {
                return;
            }
            let resp = lock(&st.0).link.call(|sess| Request::Toggle { session: sess, what }, KEY_TIMEOUT);
            if let Some(Response::Status(s)) = resp {
                let h = lock(&st.0).langbar.clone();
                h.set_status(s); // 不持有状态锁:set_status 会回调进 TSF
            }
        }
    };
    let handler: langbar::Handler = Arc::new(move |a: Action| match a {
        Action::SetAscii(v) => toggle(proto::TOGGLE_ASCII, v),
        Action::SetTraditional(v) => toggle(proto::TOGGLE_TRADITIONAL, v),
        Action::Sync => {
            // server 立刻应答,真正的同步在它的后台线程里做(可能几秒,不卡这里)
            let r = lock(&st.0).link.call(|sess| Request::Sync { session: sess }, KEY_TIMEOUT);
            ods(&format!("请求同步词库: {r:?}"));
        }
        Action::OpenConfig => open_config_dir(),
        Action::OpenSettings => open_settings(),
    });
    let item = langbar::LangBarButton::create(handle, handler);
    unsafe {
        match tm.cast::<ITfLangBarItemMgr>().and_then(|mgr| {
            let base: ITfLangBarItem = item.cast()?;
            mgr.AddItem(&base)
        }) {
            Ok(()) => {
                lock(&this.st.0).lb_item = Some(item);
                ods("语言栏按钮已添加");
            }
            Err(e) => ods(&format!("添加语言栏按钮失败 {:#010x}", e.code().0 as u32)),
        }
    }
}

/// 打开 `%APPDATA%\TypeInput`(config.txt / state.txt 所在目录)。失败只记日志。
fn open_config_dir() {
    let Some(appdata) = std::env::var_os("APPDATA") else {
        ods("打开配置目录:拿不到 APPDATA");
        return;
    };
    let dir = std::path::PathBuf::from(appdata).join("TypeInput");
    let _ = std::fs::create_dir_all(&dir);
    let w: Vec<u16> = dir.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let r = ShellExecuteW(None, w!("open"), PCWSTR(w.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
        if r.0 as isize <= 32 {
            ods(&format!("打开配置目录失败(ShellExecute 返回 {})", r.0 as isize));
        }
    }
}

/// 打开安装目录里的原生设置窗口。没有安装伴随 exe 时退回打开配置目录。
fn open_settings() {
    let Some(dir) = module_dir() else {
        ods("打开设置失败:取不到 DLL 所在目录");
        return;
    };
    let exe = dir.join("typeinput-settings.exe");
    if !exe.exists() {
        ods(&format!("找不到设置窗口: {}", exe.display()));
        open_config_dir();
        return;
    }
    match std::process::Command::new(&exe).spawn() {
        Ok(_) => ods("已打开设置窗口"),
        Err(e) => ods(&format!("打开设置窗口失败: {e}")),
    }
}

/// 向 server 要最新的输入状态并刷新语言栏图标。只在已连接时才问(不为这个去触发连接)。
fn refresh_status(this: &Tip_Impl) {
    let (resp, handle) = {
        let mut g = lock(&this.st.0);
        if !g.link.is_connected() {
            return;
        }
        (g.link.call(|sess| Request::GetStatus { session: sess }, KEY_TIMEOUT), g.langbar.clone())
    };
    if let Some(Response::Status(s)) = resp {
        handle.set_status(s);
    }
}

#[allow(non_snake_case)]
fn ThreadMgrEventSinkIid() -> GUID {
    ITfThreadMgrEventSink::IID
}

impl ITfTextInputProcessor_Impl for Tip_Impl {
    fn Activate(&self, ptim: Ref<ITfThreadMgr>, tid: u32) -> Result<()> {
        guard(Err(E_FAIL.into()), "Activate", || do_activate(self, ptim, tid, 0))
    }
    fn Deactivate(&self) -> Result<()> {
        guard(Ok(()), "Deactivate", || {
            ods("Deactivate");
            self.end_ui_element();
            let (tm, item) = {
                let mut st = lock(&self.st.0);
                (st.tm.clone(), st.lb_item.take())
            };
            if let (Some(tm), Some(item)) = (tm, item) {
                unsafe {
                    if let (Ok(mgr), Ok(base)) = (tm.cast::<ITfLangBarItemMgr>(), item.cast::<ITfLangBarItem>()) {
                        let _ = mgr.RemoveItem(&base);
                    }
                }
            }
            let mut st = lock(&self.st.0);
            st.link.call(|s| Request::Bye { session: s }, Duration::from_millis(100));
            st.link = Link::new();
            if let Some(tm) = st.tm.take() {
                unsafe {
                    if let Ok(ks) = tm.cast::<ITfKeystrokeMgr>() {
                        let _ = ks.UnadviseKeyEventSink(st.tid);
                    }
                    if let Ok(src) = tm.cast::<ITfSource>() {
                        let _ = src.UnadviseSink(st.cookie);
                    }
                }
            }
            st.comp = None;
            st.last_ui = None;
            st.last_pos = None;
            st.cache = None;
            Ok(())
        })
    }
}

impl ITfTextInputProcessorEx_Impl for Tip_Impl {
    fn ActivateEx(&self, ptim: Ref<ITfThreadMgr>, tid: u32, dwflags: u32) -> Result<()> {
        guard(Err(E_FAIL.into()), "ActivateEx", || do_activate(self, ptim, tid, dwflags))
    }
}

impl ITfThreadMgrEventSink_Impl for Tip_Impl {
    fn OnInitDocumentMgr(&self, _p: Ref<ITfDocumentMgr>) -> Result<()> {
        Ok(())
    }
    fn OnUninitDocumentMgr(&self, _p: Ref<ITfDocumentMgr>) -> Result<()> {
        Ok(())
    }
    fn OnSetFocus(&self, pdimfocus: Ref<ITfDocumentMgr>, _prev: Ref<ITfDocumentMgr>) -> Result<()> {
        guard(Ok(()), "OnSetFocus", || {
            let gained = pdimfocus.is_some();
            let mut st = lock(&self.st.0);
            if st.link.is_connected() {
                st.link.call(|s| Request::Focus { session: s, gained }, KEY_TIMEOUT);
            }
            if !gained {
                st.cache = None;
                st.last_pos = None;
            }
            drop(st);
            if gained {
                refresh_status(self); // 切到这个应用时,任务栏图标要显示它自己的模式
            }
            Ok(())
        })
    }
    fn OnPushContext(&self, _p: Ref<ITfContext>) -> Result<()> {
        Ok(())
    }
    fn OnPopContext(&self, _p: Ref<ITfContext>) -> Result<()> {
        Ok(())
    }
}

impl ITfCompositionSink_Impl for Tip_Impl {
    fn OnCompositionTerminated(&self, _ecwrite: u32, _pcomposition: Ref<ITfComposition>) -> Result<()> {
        guard(Ok(()), "OnCompositionTerminated", || {
            ods("composition 被应用/系统终结(失焦或应用自己结束),通知 server 清空");
            {
                let mut st = lock(&self.st.0);
                st.comp = None;
                st.last_ui = None;
                st.last_pos = None;
                st.cache = None;
                st.link.call(|s| Request::Clear { session: s }, KEY_TIMEOUT);
            }
            self.end_ui_element();
            Ok(())
        })
    }
}

impl Tip_Impl {
    fn tid(&self) -> u32 {
        lock(&self.st.0).tid
    }

    fn begin_or_update_ui_element(&self, items: Vec<String>, sel: u32) {
        let (tm, existing, data) = {
            let st = lock(&self.st.0);
            (st.tm.clone(), st.ui_id, st.cand_data.clone())
        };
        let Some(tm) = tm else { return };
        if let Ok(mut d) = data.lock() {
            d.items = items;
            d.sel = sel;
        }
        unsafe {
            let Ok(mgr) = tm.cast::<ITfUIElementMgr>() else { return };
            if let Some(id) = existing {
                let _ = mgr.UpdateUIElement(id);
                return;
            }
            let elem: ITfCandidateListUIElement = CandElement { data, shown: Mutex::new(false) }.into();
            let mut show = BOOL(0);
            let mut id = 0u32;
            match mgr.BeginUIElement(&elem, &mut show, &mut id) {
                Ok(()) => {
                    let mut st = lock(&self.st.0);
                    st.ui_id = Some(id);
                    st.cand = Some(elem);
                    st.pb_show = show.as_bool();
                    ods(&format!("BeginUIElement pbShow={}", show.as_bool()));
                    drop(st);
                    // 部分应用要求在 Begin 之后再 Update 一次才读数据
                    let _ = mgr.UpdateUIElement(id);
                }
                Err(e) => ods(&format!("BeginUIElement 失败 {:#010x}", e.code().0 as u32)),
            }
        }
    }

    fn end_ui_element(&self) {
        let (tm, id) = {
            let mut st = lock(&self.st.0);
            st.cand = None;
            (st.tm.clone(), st.ui_id.take())
        };
        if let (Some(tm), Some(id)) = (tm, id) {
            unsafe {
                if let Ok(mgr) = tm.cast::<ITfUIElementMgr>() {
                    let _ = mgr.EndUIElement(id);
                }
            }
        }
    }

    /// 写预编辑,返回光标矩形(屏幕坐标)。
    fn write_preedit(&self, pic: &ITfContext, text: &str) -> Option<RECT> {
        let tid = self.tid();
        let existing = lock(&self.st.0).comp.clone();
        let sink: ITfCompositionSink = self.to_interface();
        let wide: Vec<u16> = text.encode_utf16().collect();
        let out: std::rc::Rc<std::cell::RefCell<(Option<ITfComposition>, Option<RECT>)>> = Default::default();
        let out2 = out.clone();
        let pic2 = pic.clone();
        let ok = run_session(pic, tid, "preedit", move |ec| unsafe {
            let comp = match &existing {
                Some(c) => c.clone(),
                None => {
                    let mut sel = [TF_SELECTION::default()];
                    let mut fetched = 0u32;
                    pic2.GetSelection(ec, TF_DEFAULT_SELECTION, &mut sel, &mut fetched)?;
                    let range = sel[0].range.as_ref().ok_or_else(|| Error::from(E_FAIL))?;
                    let cc: ITfContextComposition = pic2.cast()?;
                    cc.StartComposition(ec, range, &sink)?
                }
            };
            out2.borrow_mut().0 = Some(comp.clone());
            let range = comp.GetRange()?;
            range.SetText(ec, 0, &wide)?;
            let end = range.Clone()?;
            end.Collapse(ec, TF_ANCHOR_END)?;
            let sel = [TF_SELECTION { range: std::mem::ManuallyDrop::new(Some(end)), style: TF_SELECTIONSTYLE { ase: TF_AE_NONE, fInterimChar: BOOL(0) } }];
            let _ = pic2.SetSelection(ec, &sel);
            // 光标矩形:用预编辑范围的外接矩形(它在光标位置)
            if let Ok(view) = pic2.GetActiveView() {
                let mut rc = RECT::default();
                let mut clipped = BOOL(0);
                if view.GetTextExt(ec, &range, &mut rc, &mut clipped).is_ok() {
                    out2.borrow_mut().1 = Some(rc);
                }
            }
            Ok(())
        });
        let (comp, rect) = {
            let o = out.borrow();
            (o.0.clone(), o.1)
        };
        if let Some(c) = comp {
            lock(&self.st.0).comp = Some(c);
        }
        if !ok {
            ods("写预编辑失败");
        }
        rect
    }

    /// 上屏。有 composition 就替换它的范围并结束;没有就在光标处插入。随后读回校验。
    fn commit_text(&self, pic: &ITfContext, text: &str) {
        let tid = self.tid();
        let comp = {
            let mut st = lock(&self.st.0);
            st.last_ui = None;
            st.comp.take()
        };
        let wide: Vec<u16> = text.encode_utf16().collect();
        let verify: std::rc::Rc<std::cell::Cell<i8>> = std::rc::Rc::new(std::cell::Cell::new(-1)); // -1 无法校验 0 不一致 1 一致
        let v2 = verify.clone();
        let (pic2, wide2) = (pic.clone(), wide.clone());
        let ok = run_session(pic, tid, "commit", move |ec| unsafe {
            match &comp {
                Some(c) => {
                    let range = c.GetRange()?;
                    range.SetText(ec, 0, &wide2)?;
                    // 光标放到上屏文字之后
                    let end = range.Clone()?;
                    end.Collapse(ec, TF_ANCHOR_END)?;
                    let sel = [TF_SELECTION { range: std::mem::ManuallyDrop::new(Some(end)), style: TF_SELECTIONSTYLE { ase: TF_AE_NONE, fInterimChar: BOOL(0) } }];
                    let _ = pic2.SetSelection(ec, &sel);
                    c.EndComposition(ec)?;
                }
                None => {
                    let ins: ITfInsertAtSelection = pic2.cast()?;
                    ins.InsertTextAtSelection(ec, INSERT_TEXT_AT_SELECTION_FLAGS(0), &wide2)?;
                }
            }
            // 读回校验:D2R 的输入框会静默丢弃超长文本,TSF 却返回成功
            match read_before_caret(&pic2, ec, wide2.len() as i32) {
                Ok(got) => v2.set(ends_with_units(&got, &wide2) as i8),
                Err(_) => v2.set(-1),
            }
            Ok(())
        });
        match (ok, verify.get()) {
            (false, _) => ods(&format!("上屏失败 {:?}", text)),
            (true, 0) => ods(&format!("上屏校验失败:应用里没有出现 {:?}({} 个 UTF-16 单元),很可能被应用静默丢弃", text, wide.len())),
            (true, -1) => {} // 应用不支持读回,无从校验
            _ => {}
        }
    }

    /// 取消预编辑(Esc、退格到空):清掉 composition 文本并结束。
    fn cancel_composition(&self, pic: &ITfContext) {
        let tid = self.tid();
        let comp = lock(&self.st.0).comp.take();
        if let Some(c) = comp {
            run_session(pic, tid, "cancel", move |ec| unsafe {
                if let Ok(range) = c.GetRange() {
                    let _ = range.SetText(ec, 0, &[]);
                }
                let _ = c.EndComposition(ec);
                Ok(())
            });
        }
    }

    /// 把 server 的应答落到应用里。
    fn apply(&self, pic: &ITfContext, commit: Option<String>, ui: Option<Ui>) {
        if let Some(t) = commit {
            self.commit_text(pic, &t);
        }
        match ui {
            Some(u) => {
                if lock(&self.st.0).last_ui.as_ref() == Some(&u) {
                    return;
                }
                let rect = self.write_preedit(pic, &u.preedit);
                let items: Vec<String> = u.cands.iter().map(|c| c.text.clone()).collect();
                self.begin_or_update_ui_element(items, u.highlighted);
                let pb_show = lock(&self.st.0).pb_show;
                // 位置:优先预编辑范围的外接矩形;取不到时退回线程的插入符矩形
                let rc = rect.or_else(caret_rect_fallback);
                let msg = match rc {
                    // 统一换成物理像素再给 server(它按 DPI 画窗口,不认逻辑坐标)
                    Some(r) => {
                        let p = to_physical(r);
                        Request::Pos { session: 0, visible: pb_show, x: p.left, y: p.top, h: (p.bottom - p.top).max(0) }
                    }
                    None => Request::Pos { session: 0, visible: false, x: 0, y: 0, h: 0 },
                };
                let mut st = lock(&self.st.0);
                st.last_ui = Some(u);
                if let Request::Pos { visible, x, y, h, .. } = msg {
                    let pos_key = (visible, x, y, h);
                    if st.last_pos != Some(pos_key) {
                        st.last_pos = Some(pos_key);
                        st.link.call(|s| Request::Pos { session: s, visible, x, y, h }, KEY_TIMEOUT);
                    }
                }
            }
            None => {
                let had = lock(&self.st.0).comp.is_some();
                if had {
                    self.cancel_composition(pic);
                }
                let mut st = lock(&self.st.0);
                st.last_ui = None;
                st.last_pos = None;
                drop(st);
                self.end_ui_element();
            }
        }
    }

    /// 向 server 问这个键;返回应答。
    fn ask(&self, vk: u32, lparam: isize, release: bool) -> Option<Response> {
        let mut mods = current_mods();
        if release {
            mods |= proto::MOD_RELEASE;
        }
        // 抬起也带上字符(小狼毫 ConvertKeyEvent 对按下/抬起走同一条路径):引擎才认得出这是哪个键的抬起。
        let ch = produce_char(vk, lparam);
        let mut st = lock(&self.st.0);
        st.link.call_for_key(|s| Request::Key { session: s, vk, ch, mods }, KEY_TIMEOUT)
    }
}

/// 把应用坐标系里的屏幕矩形换成物理像素。
///
/// 为什么需要:候选窗在 server 进程里画,server 是 per-monitor DPI aware,只认物理像素;
/// 而 TSF 给的文本外接矩形、`GUITHREADINFO.rcCaret` 都在**应用自己的** DPI 感知坐标系里。
/// DPI 不感知的应用在 150% 缩放的屏幕上给的是 96 DPI 逻辑坐标,直接当物理像素用,候选窗会偏到 2/3 处。
/// `LogicalToPhysicalPointForPerMonitorDPI` 会按调用方(app)的感知模式换算,正好是这件事。
fn to_physical(r: RECT) -> RECT {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::HiDpi::LogicalToPhysicalPointForPerMonitorDPI;
    let mut a = POINT { x: r.left, y: r.top };
    let mut b = POINT { x: r.right, y: r.bottom };
    unsafe {
        let _ = LogicalToPhysicalPointForPerMonitorDPI(None, &mut a);
        let _ = LogicalToPhysicalPointForPerMonitorDPI(None, &mut b);
    }
    RECT { left: a.x, top: a.y, right: b.x, bottom: b.y }
}

/// 应用没给出文本范围外接矩形时的退路:前台线程的插入符。
fn caret_rect_fallback() -> Option<RECT> {
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::UI::WindowsAndMessaging::{GetGUIThreadInfo, GUITHREADINFO};
    unsafe {
        let mut gi = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        GetGUIThreadInfo(0, &mut gi).ok()?;
        if gi.hwndCaret.is_invalid() {
            return None;
        }
        let mut tl = POINT { x: gi.rcCaret.left, y: gi.rcCaret.top };
        let mut br = POINT { x: gi.rcCaret.right, y: gi.rcCaret.bottom };
        if !ClientToScreen(gi.hwndCaret, &mut tl).as_bool() || !ClientToScreen(gi.hwndCaret, &mut br).as_bool() {
            return None;
        }
        Some(RECT { left: tl.x, top: tl.y, right: br.x, bottom: br.y })
    }
}

impl ITfKeyEventSink_Impl for Tip_Impl {
    fn OnSetFocus(&self, _fforeground: BOOL) -> Result<()> {
        Ok(())
    }

    fn OnTestKeyDown(&self, _pic: Ref<ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        guard(Ok(BOOL(0)), "OnTestKeyDown", || {
            let vk = wparam.0 as u32;
            let scan = scan_of(lparam.0);
            // 有的应用(Word 2010 x64)对一次按键连调多次 OnTestKeyDown:同一个键只问 server 一次,
            // 否则引擎会把同一个键处理两遍(小狼毫用 pending 标记做同一件事)。
            {
                let st = lock(&self.st.0);
                if let Some((v, s, r)) = &st.cache {
                    if *v == vk && *s == scan {
                        return Ok(BOOL::from(matches!(r, Response::Key { eat: true, .. })));
                    }
                }
            }
            let resp = self.ask(vk, lparam.0, false);
            let eat = matches!(resp, Some(Response::Key { eat: true, .. }));
            lock(&self.st.0).cache = resp.map(|r| (vk, scan, r));
            Ok(BOOL::from(eat))
        })
    }

    fn OnKeyDown(&self, pic: Ref<ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        guard(Ok(BOOL(0)), "OnKeyDown", || {
            let vk = wparam.0 as u32;
            let scan = scan_of(lparam.0);
            let cached = {
                let mut st = lock(&self.st.0);
                match st.cache.take() {
                    Some((v, s, r)) if v == vk && s == scan => Some(r),
                    _ => None,
                }
            };
            let resp = cached.or_else(|| self.ask(vk, lparam.0, false));
            let Some(Response::Key { eat, commit, ui }) = resp else { return Ok(BOOL(0)) };
            // 被引擎处理、却没有产生上屏/预编辑的键(如 F4 方案选单里选了一项)可能改了模式:刷新图标
            let mode_may_change = (eat && commit.is_none() && ui.is_none()) || (0x70..=0x7B).contains(&vk) || vk == 0x14;
            if let Some(pic) = pic.as_ref() {
                self.apply(pic, commit, ui);
            } else if commit.is_some() || ui.is_some() {
                ods("OnKeyDown 没有 context,无法写入文本");
            }
            if mode_may_change {
                refresh_status(self);
            }
            Ok(BOOL::from(eat))
        })
    }

    // 抬起事件。TSF 的约定:OnTestKeyUp 返回 TRUE 才会接着调用 OnKeyUp。所以这里和按下一样"先问后用缓存":
    // OnTestKeyUp 里问 server;只有引擎处理了这个键、或者产生了要写进应用的内容(上屏/预编辑变化)才返回 TRUE。
    fn OnTestKeyUp(&self, _pic: Ref<ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        guard(Ok(BOOL(0)), "OnTestKeyUp", || {
            let vk = wparam.0 as u32;
            if !release_relevant(vk) {
                return Ok(BOOL(0));
            }
            let resp = self.ask(vk, lparam.0, true);
            let want = {
                let mut st = lock(&self.st.0);
                let want = match &resp {
                    Some(Response::Key { eat, commit, ui }) => *eat || commit.is_some() || *ui != st.last_ui,
                    _ => false,
                };
                st.up_cache = if want { resp.map(|r| (vk, scan_of(lparam.0), r)) } else { None };
                want
            };
            // Shift 单击切中英文:librime 在抬起时切了模式,却**不"吃"**这个键(eat=false),上面的 want
            // 不成立、OnKeyUp 不会被调——语言栏必须在这里刷新,否则图标一直停在旧模式(用户实测)。
            if is_modifier(vk) {
                refresh_status(self);
            }
            Ok(BOOL::from(want))
        })
    }

    fn OnKeyUp(&self, pic: Ref<ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        guard(Ok(BOOL(0)), "OnKeyUp", || {
            let vk = wparam.0 as u32;
            if !release_relevant(vk) {
                return Ok(BOOL(0));
            }
            let scan = scan_of(lparam.0);
            let cached = {
                let mut st = lock(&self.st.0);
                match st.up_cache.take() {
                    Some((v, s, r)) if v == vk && s == scan => Some(r),
                    _ => None,
                }
            };
            let resp = cached.or_else(|| self.ask(vk, lparam.0, true));
            let Some(Response::Key { eat, commit, ui }) = resp else { return Ok(BOOL(0)) };
            if let Some(pic) = pic.as_ref() {
                // 抬起也可能让引擎上屏或改预编辑(例如 Shift 单击切到英文模式时把预编辑上屏)
                self.apply(pic, commit, ui);
            }
            if is_modifier(vk) || vk == 0x14 || (0x70..=0x7B).contains(&vk) {
                refresh_status(self); // Shift 单击切中英文就是在抬起时发生的
            }
            Ok(BOOL::from(eat))
        })
    }

    fn OnPreservedKey(&self, _pic: Ref<ITfContext>, _rguid: *const GUID) -> Result<BOOL> {
        Ok(BOOL(0))
    }
}

// ---------------------------------------------------------------- COM 类工厂与 DLL 导出
#[implement(IClassFactory)]
struct Factory;

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(&self, punkouter: Ref<IUnknown>, riid: *const GUID, ppvobject: *mut *mut c_void) -> Result<()> {
        guard(Err(E_FAIL.into()), "CreateInstance", || {
            if punkouter.is_some() {
                return Err(CLASS_E_NOAGGREGATION.into());
            }
            let tip: ITfTextInputProcessorEx = Tip::new().into();
            unsafe { tip.query(riid, ppvobject).ok() }
        })
    }
    fn LockServer(&self, _flock: BOOL) -> Result<()> {
        Ok(())
    }
}

/// COM 类工厂入口:由 COM 加载器(TSF)调用。
///
/// # Safety
/// `rclsid` / `riid` / `ppv` 必须是调用方提供的有效指针(COM 加载器的约定);本函数会解引用它们。
#[no_mangle]
pub unsafe extern "system" fn DllGetClassObject(rclsid: *const GUID, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT {
    guard(E_FAIL, "DllGetClassObject", || unsafe {
        if rclsid.is_null() || riid.is_null() || ppv.is_null() {
            return E_INVALIDARG;
        }
        if *rclsid != CLSID_TIP {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        let f: IClassFactory = Factory.into();
        f.query(riid, ppv)
    })
}

/// DllMain 里只存模块句柄:加载器锁下不能做别的(不能调 COM、不能起线程、不能连管道)。
#[no_mangle]
pub extern "system" fn DllMain(hinst: HINSTANCE, reason: u32, _reserved: *mut c_void) -> BOOL {
    use windows::Win32::System::SystemServices::DLL_PROCESS_ATTACH;
    if reason == DLL_PROCESS_ATTACH {
        MODULE.store(hinst.0 as isize, Ordering::Relaxed);
    }
    BOOL(1)
}

/// 永不卸载:被注入的进程里卸载 DLL 风险大于收益(P0 同样如此)。
#[no_mangle]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    S_FALSE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ends_with_units_cases() {
        let a: Vec<u16> = "你好世界".encode_utf16().collect();
        let b: Vec<u16> = "世界".encode_utf16().collect();
        assert!(ends_with_units(&a, &b));
        assert!(!ends_with_units(&b, &a));
        assert!(ends_with_units(&a, &[]));
        let c: Vec<u16> = "世界吗".encode_utf16().collect();
        assert!(!ends_with_units(&a, &c));
        // 代理对:emoji 占 2 个 UTF-16 单元
        let e: Vec<u16> = "a😀".encode_utf16().collect();
        let t: Vec<u16> = "😀".encode_utf16().collect();
        assert!(ends_with_units(&e, &t));
    }

    #[test]
    fn which_releases_reach_the_engine() {
        // 小狼毫的做法:每个键的抬起都送给引擎(万象用"任意键的抬起"复位退格限制等状态)
        for vk in [0x08, 0x0D, 0x20, 0x1B, 0x25, 0x28, 0x2E, 0x70, 0x7B, 0x10, 0xA0, 0x11, 0x12, 0x14, 0x41, 0x5A, 0x30, 0xBC, 0xBE] {
            assert!(release_relevant(vk), "{vk:#x} 的抬起要送给引擎");
        }
        // 只有"已被输入法处理"的占位键没有键码可送
        assert!(!release_relevant(0xE5));
    }

    #[test]
    fn modifier_classification() {
        assert!(is_modifier(0x10) && is_modifier(0xA1) && is_modifier(0x14));
        assert!(!is_modifier(0x41) && !is_modifier(0x20));
    }

    #[test]
    fn scan_extraction() {
        assert_eq!(scan_of(0x001f_0001), 0x1f);
        assert_eq!(scan_of(0x001f_0000), 0x1f); // TestKeyDown 与 KeyDown 只差重复计数,扫描码相同
    }
}
