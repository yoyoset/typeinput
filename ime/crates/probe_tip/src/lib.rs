//! P0 探针:最小 TSF 文本服务,只做观测,不做真正的输入法。
//!
//! 回答 docs/architecture.md 第 7 节 P0 的问题:
//!   - 应用(尤其是 D2R)是否以 UILess 标志激活我们(ActivateEx 的 flags)
//!   - 按键有没有到 OnTestKeyDown / OnKeyDown,pic 是否为空,文本存储是否只读
//!   - BeginUIElement 返回的 pbShow(应用允许不允许输入法自己画候选窗)
//!   - 内联预编辑(composition)能否开始、SetText 是否成功、是否被应用提前终结
//!   - 能否读到光标前的文字;提交文字能否出现在应用里
//!
//! 全部写入 %LOCALAPPDATA%\typeinput\probe.log,不联网。
//!
//! 行为(故意简单,便于对照):
//!   字母键 a-z   → 吃掉,追加到缓冲区;mode=inline 时同时写进 composition
//!   空格         → 提交固定文字 "你好(探针)"
//!   回车         → 原样提交缓冲区
//!   Esc / 退格   → 取消 / 删一个字母
//! 模式开关:文件 %LOCALAPPDATA%\typeinput\probe.mode,内容 inline(默认)或 noinline。
//! noinline 时不创建 composition,用来区分"预编辑不显示"与"按键根本没到"。

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::io::Write;
use std::sync::{Mutex, OnceLock};

use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::Threading::{CreateEventW, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::TextServices::*;

// ---- 标识(与 tsfctl 保持一致) ----
pub const CLSID_PROBE: GUID = GUID::from_u128(0x7b1f4c2a_5d3e_4a8b_9c61_2e0f8a3d5b17);
const GUID_UIELEMENT: GUID = GUID::from_u128(0x3c9d1e57_8a24_4b06_b7f3_6d5e0a91c284);

// ---- 日志 ----
fn exe_name() -> &'static str {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| {
        let mut buf = [0u16; 520];
        let n = unsafe { GetModuleFileNameW(None, &mut buf) } as usize;
        let full = String::from_utf16_lossy(&buf[..n.min(buf.len())]);
        full.rsplit('\\').next().unwrap_or("?").to_string()
    })
}

fn data_dir() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    Some(std::path::PathBuf::from(base).join("typeinput"))
}

/// 日志候选目录,依次尝试。D2R 里 LOCALAPPDATA 那条写不出去(原因未知),所以要有回退,
/// 并把每条失败原因写进日志,下次排查直接能看到。
fn log_dirs() -> Vec<std::path::PathBuf> {
    let mut v = Vec::new();
    if let Some(d) = data_dir() {
        v.push(d);
    }
    v.push(std::path::PathBuf::from(r"C:\Users\Public\typeinput"));
    if let Some(t) = std::env::var_os("TEMP") {
        v.push(std::path::PathBuf::from(t).join("typeinput"));
    }
    v.push(std::path::PathBuf::from(r"C:\ProgramData\typeinput"));
    v
}

fn ods(msg: &str) {
    use windows::Win32::System::Diagnostics::Debug::OutputDebugStringW;
    let line = format!("typeinput: pid={} {} | {msg}", std::process::id(), exe_name());
    let w: Vec<u16> = line.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe { OutputDebugStringW(PCWSTR(w.as_ptr())) };
}

fn io_err(e: &std::io::Error) -> String {
    format!("ERR {:?} os={:?} {e}", e.kind(), e.raw_os_error())
}

/// 进程内环境自检(每个进程只做一次),全部结果走 OutputDebugString。
/// 回答"这个进程里注入的模块能用哪些通道":这决定 P1 里 tip.dll 与 server 之间用什么通信。
fn selftest() {
    use std::io::{Read, Write};
    // 1) 各个目录创建+写文件
    for dir in log_dirs() {
        let r = std::fs::create_dir_all(&dir).and_then(|_| {
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("selftest.txt"))?;
            f.write_all(b"x")
        });
        ods(&format!("selftest 写文件 {}: {}", dir.display(), match &r { Ok(_) => "OK".into(), Err(e) => io_err(e) }));
    }
    // 2) 读系统文件
    let r = std::fs::File::open(r"C:\Windows\win.ini").and_then(|mut f| {
        let mut s = String::new();
        f.read_to_string(&mut s)
    });
    ods(&format!("selftest 读 C:\\Windows\\win.ini: {}", match &r { Ok(n) => format!("OK {n} 字节"), Err(e) => io_err(e) }));
    // 3) 命名管道客户端(P1 的 tip.dll→server 就是这条)
    let r = std::fs::OpenOptions::new().write(true).open(r"\\.\pipe\typeinput_probe").and_then(|mut f| {
        f.write_all(format!("hello from pid={} {}\n", std::process::id(), exe_name()).as_bytes())
    });
    ods(&format!("selftest 命名管道 \\\\.\\pipe\\typeinput_probe: {}", match &r { Ok(_) => "OK(已写入)".into(), Err(e) => io_err(e) }));
    // 4) 命名事件对象
    unsafe {
        let r = CreateEventW(None, false, false, w!("Local\\typeinput_probe_ev"));
        ods(&format!("selftest 命名事件: {}", match &r { Ok(_) => "OK".into(), Err(e) => format!("ERR {:#010x}", e.code().0 as u32) }));
    }
    // 5) 本地 TCP
    let addr: std::net::SocketAddr = "127.0.0.1:47123".parse().unwrap();
    let r = std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(800)).and_then(|mut s| {
        s.write_all(format!("hello tcp from pid={} {}\n", std::process::id(), exe_name()).as_bytes())
    });
    ods(&format!("selftest 本地 TCP 127.0.0.1:47123: {}", match &r { Ok(_) => "OK(已写入)".into(), Err(e) => io_err(e) }));
}

fn log(msg: &str) {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    // 不碰文件系统的通道:D2R 里所有文件写入都失败(原因未知),用 OutputDebugString + dbgview 收集
    ods(msg);
    let mut failures: Vec<String> = Vec::new();
    for dir in log_dirs() {
        let _ = std::fs::create_dir_all(&dir);
        match std::fs::OpenOptions::new().create(true).append(true).open(dir.join("probe.log")) {
            Ok(mut f) => {
                let note = if failures.is_empty() {
                    String::new()
                } else {
                    format!(" [前面路径写入失败: {}]", failures.join("; "))
                };
                let line = format!(
                    "{ms} pid={} tid={} {} | {msg}{note}\n",
                    std::process::id(),
                    unsafe { GetCurrentThreadId() },
                    exe_name()
                );
                let _ = f.write_all(line.as_bytes());
                return;
            }
            Err(e) => failures.push(format!("{}: {e}", dir.display())),
        }
    }
}

/// 进程内观测汇总(每个进程各有一份)。提交文字时直接带出来,不依赖日志能不能写。
struct Obs {
    pb_show: i8,    // BeginUIElement 的 pbShow:-1 未调用 / 0 false / 1 true
    start_comp: i8, // StartComposition:-1 未调用 / 0 失败 / 1 成功
    set_text: i8,   // composition range.SetText
    terminated: u32,
    keys: u32,
}
static OBS: Mutex<Obs> = Mutex::new(Obs { pb_show: -1, start_comp: -1, set_text: -1, terminated: 0, keys: 0 });

fn obs<R>(f: impl FnOnce(&mut Obs) -> R) -> Option<R> {
    OBS.lock().ok().map(|mut g| f(&mut g))
}

fn flag(v: i8) -> &'static str {
    match v {
        1 => "1",
        0 => "0",
        _ => "?",
    }
}

static MODE_INLINE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

fn inline_mode() -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let m = MODE_INLINE.load(Relaxed);
    if m >= 0 {
        return m == 1;
    }
    let v = data_dir()
        .and_then(|d| std::fs::read_to_string(d.join("probe.mode")).ok())
        .map(|s| s.trim() != "noinline")
        .unwrap_or(true);
    MODE_INLINE.store(v as i32, Relaxed);
    v
}

fn toggle_mode() -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let now = !inline_mode();
    MODE_INLINE.store(now as i32, Relaxed);
    now
}

fn err_str<T>(r: &Result<T>) -> String {
    match r {
        Ok(_) => "ok".into(),
        Err(e) => format!("ERR {:#010x}", e.code().0 as u32),
    }
}

// ---- 编辑会话:把闭包包成 ITfEditSession ----
#[implement(ITfEditSession)]
struct Session {
    f: Box<dyn Fn(u32) -> Result<()>>,
}

impl ITfEditSession_Impl for Session_Impl {
    fn DoEditSession(&self, ec: u32) -> Result<()> {
        (self.f)(ec)
    }
}

fn run_session(
    ctx: &ITfContext,
    tid: u32,
    what: &str,
    f: impl Fn(u32) -> Result<()> + 'static,
) {
    let s: ITfEditSession = Session { f: Box::new(f) }.into();
    let r = unsafe { ctx.RequestEditSession(tid, &s, TF_ES_SYNC | TF_ES_READWRITE) };
    match r {
        Ok(hr) => log(&format!("edit-session[{what}] request ok, session hr={:#010x}", hr.0 as u32)),
        Err(e) => log(&format!("edit-session[{what}] request ERR {:#010x}", e.code().0 as u32)),
    }
}

// ---- 候选窗 UIElement(只用来探测 pbShow) ----
const CANDS: [&str; 3] = ["你好", "泥壕", "拟好"];

#[implement(ITfCandidateListUIElement)]
struct CandElement {
    shown: Mutex<bool>,
}

impl ITfUIElement_Impl for CandElement_Impl {
    fn GetDescription(&self) -> Result<BSTR> {
        Ok(BSTR::from("TypeInput probe candidates"))
    }
    fn GetGUID(&self) -> Result<GUID> {
        Ok(GUID_UIELEMENT)
    }
    fn Show(&self, bshow: BOOL) -> Result<()> {
        log(&format!("UIElement.Show({}) 被应用调用", bshow.as_bool()));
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
        Ok(CANDS.len() as u32)
    }
    fn GetSelection(&self) -> Result<u32> {
        Ok(0)
    }
    fn GetString(&self, uindex: u32) -> Result<BSTR> {
        CANDS
            .get(uindex as usize)
            .map(|s| BSTR::from(*s))
            .ok_or_else(|| E_INVALIDARG.into())
    }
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

// ---- 文本服务本体 ----
#[derive(Default)]
struct State {
    tm: Option<ITfThreadMgr>,
    tid: u32,
    activate_flags: u32,
    thread_source_cookie: u32,
    composition: Option<ITfComposition>,
    buf: String,
    ui_id: Option<u32>,
    cand: Option<ITfCandidateListUIElement>,
}

// 所有回调都在同一个套间线程上,Mutex 只为满足 Sync。
struct Shared(Mutex<State>);
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

#[implement(ITfTextInputProcessorEx, ITfKeyEventSink, ITfThreadMgrEventSink, ITfCompositionSink)]
struct Tip {
    st: Shared,
}

impl Tip {
    fn new() -> Self {
        Tip { st: Shared(Mutex::new(State::default())) }
    }
}

fn do_activate(this: &Tip_Impl, ptim: Ref<ITfThreadMgr>, tid: u32, flags: u32) -> Result<()> {
    let tm: ITfThreadMgr = ptim.ok()?.clone();
    static SELFTEST: std::sync::Once = std::sync::Once::new();
    SELFTEST.call_once(selftest);
    log(&format!(
        "Activate tid={tid} flags={flags:#x} (UIELEMENTENABLEDONLY={} COMLESS={} CONSOLE={} IMMERSIVE={})",
        flags & TF_TMAE_UIELEMENTENABLEDONLY != 0,
        flags & TF_TMAE_COMLESS != 0,
        flags & TF_TMAE_CONSOLE != 0,
        flags & 0x1000 != 0,
    ));
    unsafe {
        let ks: ITfKeystrokeMgr = tm.cast()?;
        let sink: ITfKeyEventSink = this.to_interface();
        let r = ks.AdviseKeyEventSink(tid, &sink, true);
        log(&format!("AdviseKeyEventSink {}", err_str(&r)));
        r?;
        let src: ITfSource = tm.cast()?;
        let tsink: ITfThreadMgrEventSink = this.to_interface();
        let unk: IUnknown = tsink.cast()?;
        let cookie = src.AdviseSink(&ITfThreadMgrEventSink::IID, &unk);
        log(&format!("AdviseSink(ThreadMgrEventSink) {}", err_str(&cookie)));
        let mut st = this.st.0.lock().map_err(|_| Error::from(E_FAIL))?;
        st.thread_source_cookie = cookie.unwrap_or(0);
        st.tm = Some(tm.clone());
        st.tid = tid;
        st.activate_flags = flags;
    }
    Ok(())
}

impl ITfTextInputProcessor_Impl for Tip_Impl {
    fn Activate(&self, ptim: Ref<ITfThreadMgr>, tid: u32) -> Result<()> {
        do_activate(self, ptim, tid, 0)
    }
    fn Deactivate(&self) -> Result<()> {
        log("Deactivate");
        let mut st = self.st.0.lock().map_err(|_| Error::from(E_FAIL))?;
        if let Some(tm) = st.tm.take() {
            unsafe {
                if let Ok(ks) = tm.cast::<ITfKeystrokeMgr>() {
                    let _ = ks.UnadviseKeyEventSink(st.tid);
                }
                if let Ok(src) = tm.cast::<ITfSource>() {
                    let _ = src.UnadviseSink(st.thread_source_cookie);
                }
            }
        }
        st.composition = None;
        st.cand = None;
        st.ui_id = None;
        Ok(())
    }
}

impl ITfTextInputProcessorEx_Impl for Tip_Impl {
    fn ActivateEx(&self, ptim: Ref<ITfThreadMgr>, tid: u32, dwflags: u32) -> Result<()> {
        do_activate(self, ptim, tid, dwflags)
    }
}

impl ITfThreadMgrEventSink_Impl for Tip_Impl {
    fn OnInitDocumentMgr(&self, _p: Ref<ITfDocumentMgr>) -> Result<()> {
        Ok(())
    }
    fn OnUninitDocumentMgr(&self, _p: Ref<ITfDocumentMgr>) -> Result<()> {
        Ok(())
    }
    fn OnSetFocus(&self, pdimfocus: Ref<ITfDocumentMgr>, pdimprevfocus: Ref<ITfDocumentMgr>) -> Result<()> {
        log(&format!(
            "ThreadMgr.OnSetFocus new_focus={} prev_focus={}",
            if pdimfocus.is_some() { "doc" } else { "NONE" },
            if pdimprevfocus.is_some() { "doc" } else { "none" }
        ));
        Ok(())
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
        log("Composition.OnCompositionTerminated(应用/系统终结了 composition)");
        obs(|o| o.terminated += 1);
        if let Ok(mut st) = self.st.0.lock() {
            st.composition = None;
            st.buf.clear();
        }
        Ok(())
    }
}

fn letter_of(vk: u32) -> Option<char> {
    if (0x41..=0x5A).contains(&vk) {
        char::from_u32(vk + 0x20)
    } else {
        None
    }
}

fn mod_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { (GetKeyState(vk.0 as i32) as u16 & 0x8000) != 0 }
}

impl Tip_Impl {
    fn composing(&self) -> bool {
        self.st.0.lock().map(|s| !s.buf.is_empty()).unwrap_or(false)
    }

    /// 是否吃掉这个键。只在 TestKeyDown / KeyDown 里调用,保持一致。
    fn wants(&self, vk: u32) -> bool {
        if mod_down(VK_CONTROL) || mod_down(VK_MENU) {
            return false;
        }
        if letter_of(vk).is_some() || matches!(vk, 0x71..=0x73) {
            // F2 切换 inline/noinline;F3 上屏短状态码;F4 上屏 30 字长文本(测输入框长度限制)。任何时候都吃
            return true;
        }
        self.composing()
            && matches!(vk, 0x20 | 0x0D | 0x1B | 0x08) // 空格 回车 Esc 退格
    }

    fn log_ctx_status(&self, pic: &ITfContext) {
        unsafe {
            match pic.GetStatus() {
                Ok(s) => log(&format!(
                    "context status dynamic={:#x}(READONLY={} LOADING={}) static={:#x}(TRANSITORY={} DISJOINTSEL={})",
                    s.dwDynamicFlags,
                    s.dwDynamicFlags & TF_SD_READONLY != 0,
                    s.dwDynamicFlags & TF_SD_LOADING != 0,
                    s.dwStaticFlags,
                    s.dwStaticFlags & TF_SS_TRANSITORY != 0,
                    s.dwStaticFlags & TF_SS_DISJOINTSEL != 0,
                )),
                Err(e) => log(&format!("context GetStatus ERR {:#010x}", e.code().0 as u32)),
            }
        }
    }

    /// 读光标前最多 16 个字符(只读,不改文本)。
    fn read_before_cursor(&self, pic: &ITfContext, tid: u32) {
        let pic = pic.clone();
        run_session(&pic.clone(), tid, "read-before-cursor", move |ec| unsafe {
            let mut sel = [TF_SELECTION::default()];
            let mut fetched = 0u32;
            pic.GetSelection(ec, TF_DEFAULT_SELECTION, &mut sel, &mut fetched)?;
            let range = sel[0].range.as_ref().ok_or_else(|| Error::from(E_FAIL))?.Clone()?;
            range.Collapse(ec, TF_ANCHOR_START)?;
            let mut shifted = 0i32;
            range.ShiftStart(ec, -16, &mut shifted, std::ptr::null())?;
            let mut text = [0u16; 32];
            let mut n = 0u32;
            range.GetText(ec, 0, &mut text, &mut n)?;
            log(&format!(
                "光标前文字(最多16字,实际位移{shifted}): {:?}",
                String::from_utf16_lossy(&text[..n as usize])
            ));
            Ok(())
        });
    }

    fn show_candidates(&self) {
        let (tm, existing) = {
            let Ok(st) = self.st.0.lock() else { return };
            (st.tm.clone(), st.ui_id)
        };
        let Some(tm) = tm else { return };
        unsafe {
            let Ok(mgr) = tm.cast::<ITfUIElementMgr>() else {
                log("ITfUIElementMgr 不可用");
                return;
            };
            if let Some(id) = existing {
                let r = mgr.UpdateUIElement(id);
                log(&format!("UpdateUIElement({id}) {}", err_str(&r)));
                return;
            }
            let elem: ITfCandidateListUIElement = CandElement { shown: Mutex::new(false) }.into();
            let mut show = BOOL(0);
            let mut id = 0u32;
            let r = mgr.BeginUIElement(&elem, &mut show, &mut id);
            log(&format!(
                "BeginUIElement {} → pbShow={} (TRUE=应用允许输入法自己画候选窗;FALSE=应用要自己画) id={id}",
                err_str(&r),
                show.as_bool()
            ));
            if r.is_ok() {
                obs(|o| o.pb_show = show.as_bool() as i8);
                if let Ok(mut st) = self.st.0.lock() {
                    st.ui_id = Some(id);
                    st.cand = Some(elem);
                }
            }
        }
    }

    fn hide_candidates(&self) {
        let (tm, id) = {
            let Ok(mut st) = self.st.0.lock() else { return };
            st.cand = None;
            (st.tm.clone(), st.ui_id.take())
        };
        if let (Some(tm), Some(id)) = (tm, id) {
            unsafe {
                if let Ok(mgr) = tm.cast::<ITfUIElementMgr>() {
                    let r = mgr.EndUIElement(id);
                    log(&format!("EndUIElement({id}) {}", err_str(&r)));
                }
            }
        }
    }

    /// 把当前缓冲区写进 composition(内联预编辑)。
    fn update_preedit(&self, pic: &ITfContext, tid: u32, sink: ITfCompositionSink) {
        let (buf, existing) = {
            let Ok(st) = self.st.0.lock() else { return };
            (st.buf.clone(), st.composition.clone())
        };
        let me_state = self as *const Tip_Impl as usize;
        let pic2 = pic.clone();
        run_session(pic, tid, "preedit", move |ec| unsafe {
            let wide: Vec<u16> = buf.encode_utf16().collect();
            let comp = match &existing {
                Some(c) => c.clone(),
                None => {
                    let mut sel = [TF_SELECTION::default()];
                    let mut fetched = 0u32;
                    pic2.GetSelection(ec, TF_DEFAULT_SELECTION, &mut sel, &mut fetched)?;
                    let range = sel[0].range.as_ref().ok_or_else(|| Error::from(E_FAIL))?;
                    let cc: ITfContextComposition = pic2.cast()?;
                    let c = cc.StartComposition(ec, range, &sink);
                    log(&format!("StartComposition {}", err_str(&c)));
                    obs(|o| o.start_comp = c.is_ok() as i8);
                    let c = c?;
                    // 存回状态
                    let this = &*(me_state as *const Tip_Impl);
                    if let Ok(mut st) = this.st.0.lock() {
                        st.composition = Some(c.clone());
                    }
                    c
                }
            };
            let range = comp.GetRange()?;
            let r = range.SetText(ec, 0, &wide);
            log(&format!("composition range.SetText({:?}) {}", buf, err_str(&r)));
            obs(|o| o.set_text = r.is_ok() as i8);
            r?;
            // 光标放到预编辑末尾
            let end = range.Clone()?;
            end.Collapse(ec, TF_ANCHOR_END)?;
            let sel = [TF_SELECTION {
                range: std::mem::ManuallyDrop::new(Some(end)),
                style: TF_SELECTIONSTYLE { ase: TF_AE_NONE, fInterimChar: BOOL(0) },
            }];
            let r = pic2.SetSelection(ec, &sel);
            log(&format!("SetSelection {}", err_str(&r)));
            Ok(())
        });
    }

    /// 提交文字:inline 模式写进 composition 并结束;noinline 模式直接插入。
    fn commit(&self, pic: &ITfContext, tid: u32, text: String) {
        let comp = self.st.0.lock().ok().and_then(|s| s.composition.clone());
        let pic2 = pic.clone();
        let text2 = text.clone();
        run_session(pic, tid, "commit", move |ec| unsafe {
            let wide: Vec<u16> = text2.encode_utf16().collect();
            match &comp {
                Some(c) => {
                    let range = c.GetRange()?;
                    let r = range.SetText(ec, 0, &wide);
                    log(&format!("commit range.SetText({:?}) {}", text2, err_str(&r)));
                    r?;
                    let r = c.EndComposition(ec);
                    log(&format!("EndComposition {}", err_str(&r)));
                    r?;
                }
                None => {
                    let ins: ITfInsertAtSelection = pic2.cast()?;
                    let r = ins.InsertTextAtSelection(ec, INSERT_TEXT_AT_SELECTION_FLAGS(0), &wide);
                    log(&format!("InsertTextAtSelection({:?}) {}", text2, err_str(&r)));
                    r?;
                }
            }
            Ok(())
        });
        if let Ok(mut st) = self.st.0.lock() {
            st.composition = None;
            st.buf.clear();
        }
        self.hide_candidates();
    }

    fn cancel(&self, pic: &ITfContext, tid: u32) {
        let comp = self.st.0.lock().ok().and_then(|s| s.composition.clone());
        if let Some(c) = comp {
            run_session(pic, tid, "cancel", move |ec| unsafe {
                if let Ok(range) = c.GetRange() {
                    let _ = range.SetText(ec, 0, &[]);
                }
                let r = c.EndComposition(ec);
                log(&format!("cancel EndComposition {}", err_str(&r)));
                Ok(())
            });
        }
        if let Ok(mut st) = self.st.0.lock() {
            st.composition = None;
            st.buf.clear();
        }
        self.hide_candidates();
    }
}

impl ITfKeyEventSink_Impl for Tip_Impl {
    fn OnSetFocus(&self, fforeground: BOOL) -> Result<()> {
        log(&format!("KeyEventSink.OnSetFocus foreground={}", fforeground.as_bool()));
        Ok(())
    }

    fn OnTestKeyDown(&self, pic: Ref<ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        let vk = wparam.0 as u32;
        let eat = self.wants(vk);
        log(&format!(
            "OnTestKeyDown vk={vk:#04x} lparam={:#x} pic={} → eat={eat}",
            lparam.0,
            if pic.is_some() { "yes" } else { "NULL" }
        ));
        Ok(BOOL::from(eat))
    }

    fn OnTestKeyUp(&self, _pic: Ref<ITfContext>, _w: WPARAM, _l: LPARAM) -> Result<BOOL> {
        Ok(BOOL(0))
    }

    fn OnKeyDown(&self, pic: Ref<ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        let vk = wparam.0 as u32;
        let eat = self.wants(vk);
        log(&format!(
            "OnKeyDown vk={vk:#04x} lparam={:#x} pic={} → eat={eat}",
            lparam.0,
            if pic.is_some() { "yes" } else { "NULL" }
        ));
        if !eat {
            return Ok(BOOL(0));
        }
        let Some(pic) = pic.as_ref().cloned() else {
            return Ok(BOOL(1));
        };
        let tid = self.st.0.lock().map(|s| s.tid).unwrap_or(0);
        obs(|o| o.keys += 1);

        if vk == 0x71 {
            let now = toggle_mode();
            log(&format!("F2 切换模式 → {}", if now { "inline" } else { "noinline" }));
            self.commit(&pic, tid, format!("[模式={}]", if now { "inline" } else { "noinline" }));
            return Ok(BOOL(1));
        }
        if vk == 0x72 {
            // 短状态码(<=12 字符):i/n=模式 p=pbShow c=StartComposition s=SetText t=终结次数 k=键数
            let s = obs(|o| {
                format!(
                    "{}p{}c{}s{}t{}k{}",
                    if inline_mode() { "i" } else { "n" },
                    flag(o.pb_show),
                    flag(o.start_comp),
                    flag(o.set_text),
                    o.terminated,
                    o.keys
                )
            })
            .unwrap_or_default();
            log(&format!("F3 上屏状态码 {s}"));
            self.commit(&pic, tid, s);
            return Ok(BOOL(1));
        }
        if vk == 0x73 {
            log("F4 上屏 30 字长文本");
            self.commit(&pic, tid, "一二三四五六七八九十一二三四五六七八九十一二三四五六七八九十".to_string());
            return Ok(BOOL(1));
        }
        let inline = inline_mode();

        if let Some(ch) = letter_of(vk) {
            let first = {
                let Ok(mut st) = self.st.0.lock() else { return Ok(BOOL(1)) };
                let first = st.buf.is_empty();
                st.buf.push(ch);
                first
            };
            if first {
                self.log_ctx_status(&pic);
                self.read_before_cursor(&pic, tid);
            }
            if inline {
                let sink: ITfCompositionSink = self.to_interface();
                self.update_preedit(&pic, tid, sink);
            }
            self.show_candidates();
        } else {
            match vk {
                // 空格:上屏固定短文字。上一版带 36 字状态串,在 D2R 里空格毫无反应,怀疑输入框有长度限制
                0x20 => self.commit(&pic, tid, "你好".to_string()),
                0x0D => {
                    let raw = self.st.0.lock().map(|s| s.buf.clone()).unwrap_or_default();
                    self.commit(&pic, tid, raw);
                }
                0x1B => self.cancel(&pic, tid),
                0x08 => {
                    let empty = {
                        let Ok(mut st) = self.st.0.lock() else { return Ok(BOOL(1)) };
                        st.buf.pop();
                        st.buf.is_empty()
                    };
                    if empty {
                        self.cancel(&pic, tid);
                    } else {
                        if inline {
                            let sink: ITfCompositionSink = self.to_interface();
                            self.update_preedit(&pic, tid, sink);
                        }
                        self.show_candidates();
                    }
                }
                _ => {}
            }
        }
        Ok(BOOL(1))
    }

    fn OnKeyUp(&self, _pic: Ref<ITfContext>, _w: WPARAM, _l: LPARAM) -> Result<BOOL> {
        Ok(BOOL(0))
    }

    fn OnPreservedKey(&self, _pic: Ref<ITfContext>, _rguid: *const GUID) -> Result<BOOL> {
        Ok(BOOL(0))
    }
}

// ---- COM 类工厂与 DLL 导出 ----
#[implement(IClassFactory)]
struct Factory;

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(&self, punkouter: Ref<IUnknown>, riid: *const GUID, ppvobject: *mut *mut c_void) -> Result<()> {
        if punkouter.is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        log("Factory.CreateInstance");
        let tip: ITfTextInputProcessorEx = Tip::new().into();
        unsafe { tip.query(riid, ppvobject).ok() }
    }
    fn LockServer(&self, _flock: BOOL) -> Result<()> {
        Ok(())
    }
}

/// COM 类工厂入口(P0 探针)。由 COM 加载器调用。
///
/// # Safety
/// `rclsid` / `riid` / `ppv` 必须是调用方提供的有效指针;本函数会解引用它们。
#[no_mangle]
pub unsafe extern "system" fn DllGetClassObject(rclsid: *const GUID, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT {
    unsafe {
        if rclsid.is_null() || riid.is_null() || ppv.is_null() {
            return E_INVALIDARG;
        }
        if *rclsid != CLSID_PROBE {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        let f: IClassFactory = Factory.into();
        f.query(riid, ppv)
    }
}

/// DLL 一被某进程加载就记一行。D2R 排查需要区分"根本没加载"和"加载了但没工作"。
#[no_mangle]
pub extern "system" fn DllMain(hinst: HINSTANCE, reason: u32, _reserved: *mut c_void) -> BOOL {
    use windows::Win32::System::SystemServices::{DLL_PROCESS_ATTACH, DLL_PROCESS_DETACH};
    if reason == DLL_PROCESS_ATTACH || reason == DLL_PROCESS_DETACH {
        let mut buf = [0u16; 520];
        let n = unsafe { GetModuleFileNameW(Some(hinst.into()), &mut buf) } as usize;
        let path = String::from_utf16_lossy(&buf[..n.min(buf.len())]);
        log(&format!(
            "DllMain {} 自 {path}",
            if reason == DLL_PROCESS_ATTACH { "ATTACH(被加载)" } else { "DETACH(被卸载)" }
        ));
    }
    BOOL(1)
}

/// 探针永不卸载:被注入的进程里卸载 DLL 风险大于收益。
#[no_mangle]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    S_FALSE
}
