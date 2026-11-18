//! 候选窗(GDI,独立 UI 线程)。只在"应用允许输入法自己画"(TSF 的 pbShow=true)时使用;
//! UILess 应用(游戏)由 tip 的 ITfCandidateListUIElement 把数据交给应用自己画。
//!
//! 当前是 P1 的最小实现:纵向列表 + 预编辑行 + 高亮,不抢焦点,不响应鼠标。
//! 已知限制(记在 docs/p1-frontend.md):①没做鼠标点选;②DPI:按显示器 DPI 缩放字体,但 tip 报告的光标坐标
//! 来自应用自己的 DPI 感知模式,DPI 不感知的应用在缩放显示器上位置可能偏;③没有阴影/圆角。

use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::core::UiCmd;

const WM_APP_UPDATE: u32 = WM_APP + 1;

#[derive(Clone)]
struct View {
    ui: proto::Ui,
    x: i32,
    y: i32,
    h: i32,
}

#[derive(Clone)]
pub struct UiHandle {
    hwnd: Arc<AtomicIsize>,
    state: Arc<Mutex<Option<View>>>,
}

impl UiHandle {
    pub fn send(&self, cmd: UiCmd) {
        {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            *g = match cmd {
                UiCmd::Show { ui, x, y, h } => Some(View { ui, x, y, h }),
                UiCmd::Hide => None,
            };
        }
        let h = self.hwnd.load(Ordering::SeqCst);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(h as *mut _)), WM_APP_UPDATE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

pub fn spawn() -> UiHandle {
    let handle = UiHandle { hwnd: Arc::new(AtomicIsize::new(0)), state: Arc::new(Mutex::new(None)) };
    let h2 = handle.clone();
    std::thread::Builder::new()
        .name("candidate-window".into())
        .spawn(move || unsafe { window_thread(h2) })
        .expect("启动候选窗线程");
    handle
}

static STATE: Mutex<Option<Arc<Mutex<Option<View>>>>> = Mutex::new(None);

fn current_view() -> Option<View> {
    let g = STATE.lock().ok()?;
    let st = g.as_ref()?;
    let v = st.lock().ok()?.clone();
    v
}

struct Metrics {
    font: HFONT,
    small: HFONT,
    line_h: i32,
    pad: i32,
}

thread_local! {
    /// 按 DPI 缓存字体。候选窗每次更新(每个键)都会走 apply/paint,而 CreateFontW/DeleteObject
    /// 一次是几十到几百微秒——原来每次画都建两个字体,属于白花的钱。这个线程只服务一个窗口,缓存到线程里最简单。
    static METRICS: std::cell::RefCell<Option<(u32, Metrics)>> = const { std::cell::RefCell::new(None) };
}

unsafe fn make_metrics(hwnd: HWND, hdc: HDC) -> Metrics {
    let dpi = GetDpiForWindow(hwnd).max(96) as i32;
    let mk = |px: i32| {
        CreateFontW(-(px * dpi / 96), 0, 0, 0, FW_NORMAL.0 as i32, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Microsoft YaHei UI"))
    };
    let font = mk(18);
    let small = mk(14);
    let old = SelectObject(hdc, font.into());
    let mut tm = TEXTMETRICW::default();
    let _ = GetTextMetricsW(hdc, &mut tm);
    SelectObject(hdc, old);
    Metrics { font, small, line_h: tm.tmHeight + 6 * dpi / 96, pad: 8 * dpi / 96 }
}

/// 用当前 DPI 的缓存字体执行 `f`;DPI 变了(拖到另一块屏)才重建,旧字体释放。
unsafe fn with_metrics<R>(hwnd: HWND, hdc: HDC, f: impl FnOnce(&Metrics) -> R) -> R {
    let dpi = GetDpiForWindow(hwnd).max(96);
    METRICS.with(|cell| {
        let mut g = cell.borrow_mut();
        if g.as_ref().map(|(d, _)| *d != dpi).unwrap_or(true) {
            if let Some((_, old)) = g.take() {
                let _ = DeleteObject(old.font.into());
                let _ = DeleteObject(old.small.into());
            }
            *g = Some((dpi, make_metrics(hwnd, hdc)));
        }
        f(&g.as_ref().unwrap().1)
    })
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

unsafe fn text_w(hdc: HDC, s: &str) -> i32 {
    let w = wide(s);
    let mut sz = SIZE::default();
    let _ = GetTextExtentPoint32W(hdc, &w, &mut sz);
    sz.cx
}

unsafe fn lines_of(v: &View) -> Vec<String> {
    v.ui
        .cands
        .iter()
        .enumerate()
        .map(|(i, c)| {
            if c.comment.is_empty() {
                format!("{}. {}", i + 1, c.text)
            } else {
                format!("{}. {}  {}", i + 1, c.text, c.comment)
            }
        })
        .collect()
}

unsafe fn apply(hwnd: HWND) {
    let Some(v) = current_view() else {
        let _ = ShowWindow(hwnd, SW_HIDE);
        return;
    };
    let hdc = GetDC(Some(hwnd));
    let (w, h) = with_metrics(hwnd, hdc, |m| {
        let old = SelectObject(hdc, m.font.into());
        let lines = lines_of(&v);
        let mut width = lines.iter().map(|l| text_w(hdc, l)).max().unwrap_or(0);
        SelectObject(hdc, m.small.into());
        width = width.max(text_w(hdc, &v.ui.preedit));
        SelectObject(hdc, old);
        (width + m.pad * 2, m.line_h * (lines.len() as i32 + 1) + m.pad * 2)
    });
    ReleaseDC(Some(hwnd), hdc);
    // 放在光标下方,超出工作区就翻到上方/左移
    let pt = POINT { x: v.x, y: v.y };
    let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    let _ = GetMonitorInfoW(mon, &mut mi);
    let r = mi.rcWork;
    let mut x = v.x;
    let mut y = v.y + v.h + 2;
    if y + h > r.bottom {
        y = (v.y - h - 2).max(r.top);
    }
    if x + w > r.right {
        x = (r.right - w).max(r.left);
    }
    let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
    let _ = InvalidateRect(Some(hwnd), None, true);
}

unsafe fn paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);
    if let Some(v) = current_view() {
        with_metrics(hwnd, hdc, |m| {
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let bg = CreateSolidBrush(COLORREF(0x00F8F8F8));
            FillRect(hdc, &rc, bg);
            let _ = DeleteObject(bg.into());
            let border = CreateSolidBrush(COLORREF(0x00B0B0B0));
            FrameRect(hdc, &rc, border);
            let _ = DeleteObject(border.into());
            SetBkMode(hdc, TRANSPARENT);
            let mut y = m.pad;
            let old = SelectObject(hdc, m.small.into());
            SetTextColor(hdc, COLORREF(0x00606060));
            let pre = wide(&v.ui.preedit);
            let _ = TextOutW(hdc, m.pad, y, &pre);
            y += m.line_h;
            SelectObject(hdc, m.font.into());
            for (i, line) in lines_of(&v).iter().enumerate() {
                let hi = i as u32 == v.ui.highlighted;
                if hi {
                    let r = RECT { left: 3, top: y, right: rc.right - 3, bottom: y + m.line_h };
                    let b = CreateSolidBrush(COLORREF(0x00E8B070)); // BGR:浅蓝
                    FillRect(hdc, &r, b);
                    let _ = DeleteObject(b.into());
                }
                SetTextColor(hdc, COLORREF(0x00202020));
                let _ = TextOutW(hdc, m.pad, y + 3, &wide(line));
                y += m.line_h;
            }
            SelectObject(hdc, old);
        });
    }
    let _ = EndPaint(hwnd, &ps);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_APP_UPDATE => {
            apply(hwnd);
            LRESULT(0)
        }
        WM_PAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        // 注销/关机:先让引擎 finalize(用户词典落盘)再走。这是无控制台进程唯一可靠的时机。
        WM_QUERYENDSESSION => LRESULT(1),
        WM_ENDSESSION => {
            if wp.0 != 0 {
                crate::shutdown::request("Windows 会话结束");
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe fn window_thread(handle: UiHandle) {
    *STATE.lock().unwrap() = Some(handle.state.clone());
    let inst = GetModuleHandleW(PCWSTR::null()).unwrap_or_default();
    let cls = w!("TypeInputCandidateWindow");
    RegisterClassExW(&WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wndproc),
        hInstance: inst.into(),
        lpszClassName: cls,
        ..Default::default()
    });
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
        cls,
        w!("TypeInput"),
        WS_POPUP,
        0,
        0,
        10,
        10,
        None,
        None,
        Some(inst.into()),
        None,
    );
    let Ok(hwnd) = hwnd else {
        crate::log::log("候选窗创建失败");
        return;
    };
    handle.hwnd.store(hwnd.0 as isize, Ordering::SeqCst);
    let mut msg = MSG::default();
    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
}
