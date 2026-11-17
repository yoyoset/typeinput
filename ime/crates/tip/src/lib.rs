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
use std::time::{Duration, Instant};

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
const RECONNECT_EVERY: Duration = Duration::from_secs(1);
const SPAWN_EVERY: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------- 基础设施
static MODULE: AtomicIsize = AtomicIsize::new(0);

fn exe_name() -> &'static str {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| {
        let mut buf = [0u16; 520];
        let n = unsafe { GetModuleFileNameW(None, &mut buf) } as usize;
        String::from_utf16_lossy(&buf[..n.min(buf.len())]).rsplit('\\').next().unwrap_or("?").to_string()
    })
}

fn module_dir() -> Option<std::path::PathBuf> {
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
fn ods(msg: &str) {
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

fn err_str<T>(r: &Result<T>) -> String {
    match r {
        Ok(_) => "ok".into(),
        Err(e) => format!("ERR {:#010x}", e.code().0 as u32),
    }
}

// ---------------------------------------------------------------- 与 server 的连接
/// 与 server 的连接。
///
/// 连接(含 Hello)在**后台线程**里做:接万象后实测新建引擎会话要 530~600 ms(加载词典和 20 个 Lua),
/// 而按键路径的超时只有 250 ms。如果在按键线程里同步连接,第一个键必超时,连接被当成故障断开,键被放行成原始字母。
/// 连接完成之前的按键一律放行给应用;完成后下一个键起正常工作。
struct Link {
    client: Option<ipc::Client>,
    session: u32,
    next_try: Instant,
    /// 后台线程连好后放在这里,按键线程下次 ensure 时领走。
    pending: Arc<Mutex<Option<(ipc::Client, u32)>>>,
    connecting: Arc<std::sync::atomic::AtomicBool>,
}

/// 进程内限频拉起 server(多个线程各有一份 Link,拉起次数要全进程共享)。
static LAST_SPAWN: Mutex<Option<Instant>> = Mutex::new(None);

fn pipe_name() -> Option<&'static str> {
    static NAME: OnceLock<Option<String>> = OnceLock::new();
    NAME.get_or_init(|| ipc::pipe_name().ok()).as_deref()
}

fn spawn_server() {
    use windows::Win32::System::Threading::*;
    let Some(dir) = module_dir() else { return };
    let exe = dir.join("typeinput-server.exe");
    if !exe.exists() {
        ods(&format!("找不到 server: {}", exe.display()));
        return;
    }
    let wexe: Vec<u16> = exe.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
    let mut cmd: Vec<u16> = format!("\"{}\"", exe.display()).encode_utf16().chain(std::iter::once(0)).collect();
    let wdir: Vec<u16> = dir.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
    let si = STARTUPINFOW { cb: std::mem::size_of::<STARTUPINFOW>() as u32, ..Default::default() };
    let mut pi = PROCESS_INFORMATION::default();
    let r = unsafe {
        CreateProcessW(
            PCWSTR(wexe.as_ptr()),
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW | DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP,
            None,
            PCWSTR(wdir.as_ptr()),
            &si,
            &mut pi,
        )
    };
    match r {
        Ok(_) => unsafe {
            let _ = CloseHandle(pi.hProcess);
            let _ = CloseHandle(pi.hThread);
            ods("已尝试拉起 server");
        },
        Err(e) => ods(&format!("拉起 server 失败 {e}")),
    }
}

impl Link {
    fn new() -> Link {
        Link {
            client: None,
            session: 0,
            next_try: Instant::now(),
            pending: Arc::new(Mutex::new(None)),
            connecting: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    fn drop_conn(&mut self, why: &str) {
        if self.client.take().is_some() {
            ods(&format!("与 server 的连接断开: {why}"));
        }
        self.session = 0;
        self.next_try = Instant::now() + RECONNECT_EVERY;
    }

    /// 连接可用返回 true;否则(必要时)在后台发起连接并返回 false,**绝不阻塞按键线程**。
    fn ensure(&mut self) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        if self.client.is_some() {
            return true;
        }
        if let Some((c, s)) = self.pending.lock().unwrap_or_else(|e| e.into_inner()).take() {
            self.client = Some(c);
            self.session = s;
            return true;
        }
        if self.connecting.load(SeqCst) || Instant::now() < self.next_try {
            return false;
        }
        self.next_try = Instant::now() + RECONNECT_EVERY;
        let Some(name) = pipe_name() else { return false };
        self.connecting.store(true, SeqCst);
        let (pending, connecting) = (self.pending.clone(), self.connecting.clone());
        let r = std::thread::Builder::new().name("typeinput-connect".into()).spawn(move || {
            match ipc::Client::connect(name) {
                Ok(mut c) => {
                    let hello = Request::Hello { version: proto::VERSION, pid: std::process::id(), exe: exe_name().to_string() };
                    // Hello 的应答要等 server 建好引擎会话,实测 ~600 ms;这里在后台所以可以等得久一点
                    match c.call(&hello, Duration::from_secs(5)) {
                        Ok(Response::HelloAck { session, version }) => {
                            ods(&format!("已连接 server session={session} 协议 v{version}"));
                            *pending.lock().unwrap_or_else(|e| e.into_inner()) = Some((c, session));
                        }
                        other => ods(&format!("Hello 失败: {other:?}")),
                    }
                }
                Err(_) => {
                    // server 没起来:限频拉起一次(正常情况由登录自启项启动,这里只是兜底)
                    let mut g = LAST_SPAWN.lock().unwrap_or_else(|e| e.into_inner());
                    if g.map(|t| t.elapsed() > SPAWN_EVERY).unwrap_or(true) {
                        *g = Some(Instant::now());
                        drop(g);
                        spawn_server();
                    }
                }
            }
            connecting.store(false, SeqCst);
        });
        if r.is_err() {
            self.connecting.store(false, SeqCst);
        }
        false
    }

    fn call(&mut self, make: impl FnOnce(u32) -> Request, timeout: Duration) -> Option<Response> {
        if !self.ensure() {
            return None;
        }
        let req = make(self.session);
        match self.client.as_mut()?.call(&req, timeout) {
            Ok(Response::Unknown(t)) => {
                ods(&format!("server 不认识请求类型 {t}(版本不一致?)"));
                None
            }
            Ok(r) => Some(r),
            Err(e) => {
                self.drop_conn(&e.to_string());
                None
            }
        }
    }
}

// ---------------------------------------------------------------- 候选 UIElement
#[derive(Default, Clone)]
struct CandData {
    items: Vec<String>,
    sel: u32,
}

#[implement(ITfCandidateListUIElement)]
struct CandElement {
    data: Arc<Mutex<CandData>>,
    shown: Mutex<bool>,
}

impl ITfUIElement_Impl for CandElement_Impl {
    fn GetDescription(&self) -> Result<BSTR> {
        Ok(BSTR::from("TypeInput candidates"))
    }
    fn GetGUID(&self) -> Result<GUID> {
        Ok(GUID_UIELEMENT)
    }
    fn Show(&self, bshow: BOOL) -> Result<()> {
        if let Ok(mut g) = self.shown.lock() {
            *g = bshow.as_bool();
        }
        Ok(())
    }
    fn IsShown(&self) -> Result<BOOL> {
        Ok(BOOL::from(self.shown.lock().map(|g| *g).unwrap_or(false)))
    }
}

impl ITfCandidateListUIElement_Impl for CandElement_Impl {
    fn GetUpdatedFlags(&self) -> Result<u32> {
        Ok(TF_CLUIE_DOCUMENTMGR | TF_CLUIE_COUNT | TF_CLUIE_SELECTION | TF_CLUIE_STRING | TF_CLUIE_CURRENTPAGE)
    }
    fn GetDocumentMgr(&self) -> Result<ITfDocumentMgr> {
        Err(E_NOTIMPL.into())
    }
    fn GetCount(&self) -> Result<u32> {
        Ok(self.data.lock().map(|d| d.items.len() as u32).unwrap_or(0))
    }
    fn GetSelection(&self) -> Result<u32> {
        Ok(self.data.lock().map(|d| d.sel).unwrap_or(0))
    }
    fn GetString(&self, uindex: u32) -> Result<BSTR> {
        let d = self.data.lock().map_err(|_| Error::from(E_FAIL))?;
        d.items.get(uindex as usize).map(|s| BSTR::from(s.as_str())).ok_or_else(|| E_INVALIDARG.into())
    }
    // 服务端每次只给当前页,所以对应用来说永远是"一页"
    fn GetPageIndex(&self, pindex: *mut u32, usize_: u32, pupagecnt: *mut u32) -> Result<()> {
        unsafe {
            if !pupagecnt.is_null() {
                *pupagecnt = 1;
            }
            if !pindex.is_null() && usize_ >= 1 {
                *pindex = 0;
            }
        }
        Ok(())
    }
    fn SetPageIndex(&self, _pindex: *const u32, _upagecnt: u32) -> Result<()> {
        Ok(())
    }
    fn GetCurrentPage(&self) -> Result<u32> {
        Ok(0)
    }
}

// ---------------------------------------------------------------- 编辑会话
#[implement(ITfEditSession)]
struct Session {
    f: Box<dyn Fn(u32) -> Result<()>>,
}

impl ITfEditSession_Impl for Session_Impl {
    fn DoEditSession(&self, ec: u32) -> Result<()> {
        (self.f)(ec)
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
    /// OnTestKeyDown 里已经向 server 问过的结果,OnKeyDown 复用(librime 没有 dry-run)。
    cache: Option<(u32, u32, Response)>,
    link: Link,
}

struct Shared(Mutex<State>);
// 所有回调都在同一个套间线程上,Mutex 只为满足 Sync。
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

#[implement(ITfTextInputProcessorEx, ITfKeyEventSink, ITfThreadMgrEventSink, ITfCompositionSink)]
struct Tip {
    st: Shared,
}

impl Tip {
    fn new() -> Self {
        Tip {
            st: Shared(Mutex::new(State {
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
                cache: None,
                link: Link::new(),
            })),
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
        // 激活时就在后台开始连接,用户第一次按键时通常已经连好
        st.link.ensure();
    }
    ods(&format!("Activate tid={tid} flags={flags:#x} UILess={}", flags & TF_TMAE_UIELEMENTENABLEDONLY != 0));
    Ok(())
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
            if st.link.client.is_some() {
                st.link.call(|s| Request::Focus { session: s, gained }, KEY_TIMEOUT);
            }
            if !gained {
                st.cache = None;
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
                    Some(r) => Request::Pos { session: 0, visible: pb_show, x: r.left, y: r.top, h: (r.bottom - r.top).max(0) },
                    None => Request::Pos { session: 0, visible: false, x: 0, y: 0, h: 0 },
                };
                let mut st = lock(&self.st.0);
                st.last_ui = Some(u);
                if let Request::Pos { visible, x, y, h, .. } = msg {
                    st.link.call(|s| Request::Pos { session: s, visible, x, y, h }, KEY_TIMEOUT);
                }
            }
            None => {
                let had = lock(&self.st.0).comp.is_some();
                if had {
                    self.cancel_composition(pic);
                }
                lock(&self.st.0).last_ui = None;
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
        let ch = if release { 0 } else { produce_char(vk, lparam) };
        let mut st = lock(&self.st.0);
        st.link.call(|s| Request::Key { session: s, vk, ch, mods }, KEY_TIMEOUT)
    }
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
            let resp = self.ask(vk, lparam.0, false);
            let eat = matches!(resp, Some(Response::Key { eat: true, .. }));
            lock(&self.st.0).cache = resp.map(|r| (vk, scan_of(lparam.0), r));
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
            if let Some(pic) = pic.as_ref() {
                self.apply(pic, commit, ui);
            } else if commit.is_some() || ui.is_some() {
                ods("OnKeyDown 没有 context,无法写入文本");
            }
            Ok(BOOL::from(eat))
        })
    }

    // 修饰键的释放要转发(Rime 的 Shift 单击切中英文靠它);其它键释放不关心
    fn OnTestKeyUp(&self, _pic: Ref<ITfContext>, _w: WPARAM, _l: LPARAM) -> Result<BOOL> {
        Ok(BOOL(0))
    }

    fn OnKeyUp(&self, _pic: Ref<ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        guard(Ok(BOOL(0)), "OnKeyUp", || {
            let vk = wparam.0 as u32;
            if is_modifier(vk) {
                let _ = self.ask(vk, lparam.0, true);
            }
            Ok(BOOL(0))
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

#[no_mangle]
pub extern "system" fn DllGetClassObject(rclsid: *const GUID, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT {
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
