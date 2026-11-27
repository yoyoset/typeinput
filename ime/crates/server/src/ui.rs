//! 候选窗(GDI,独立 UI 线程)。只在"应用允许输入法自己画"(TSF 的 pbShow=true)时使用;
//! UILess 应用(游戏)由 tip 的 `ITfCandidateListUIElement` 把数据交给应用自己画。
//!
//! 外观和交互:
//!   - 字体/字号/主题可配(`cand_font` / `cand_size` / `cand_theme`),主题默认跟随系统深浅色(通过 WM_SETTINGCHANGE 缓存);
//!   - Win11 使用 DWM 原生抗锯齿圆角与阴影,Win10 自动降级为圆角裁剪区域;
//!   - 预编辑行右侧显示翻页状态(`▲`/`▼`),支持鼠标悬停高亮、鼠标滚轮翻页(`-`/`=`)、鼠标点选(合成数字键);
//!   - 提权应用里 Windows 的 UIPI 会拦下合成输入,这时点击/滚轮不生效(日志有记录),不影响键盘打字。

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};

use engine::config::{CandStyle, CandTheme};
use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::core::UiCmd;

const WM_APP_UPDATE: u32 = WM_APP + 1;
const WM_MOUSELEAVE_MSG: u32 = 0x02A3;
/// 候选窗最大宽度(96 DPI 逻辑像素)。万象的候选会带注释,不封顶时一条长注释能把窗口拉到屏幕外。
const MAX_WIDTH: i32 = 520;
/// Win10 降级圆角半径(96 DPI 逻辑像素)。
const RADIUS: i32 = 8;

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
    pub fn set_style(&self, style: CandStyle) {
        *STYLE.lock().unwrap_or_else(|e| e.into_inner()) = Some(style);
        let h = self.hwnd.load(Ordering::SeqCst);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(h as *mut _)), WM_APP_UPDATE, WPARAM(0), LPARAM(0));
            }
        }
    }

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

pub fn spawn(style: CandStyle) -> UiHandle {
    *STYLE.lock().unwrap_or_else(|e| e.into_inner()) = Some(style);
    let handle = UiHandle { hwnd: Arc::new(AtomicIsize::new(0)), state: Arc::new(Mutex::new(None)) };
    let h2 = handle.clone();
    std::thread::Builder::new()
        .name("candidate-window".into())
        .spawn(move || unsafe { window_thread(h2) })
        .expect("启动候选窗线程");
    handle
}

static STATE: Mutex<Option<Arc<Mutex<Option<View>>>>> = Mutex::new(None);
/// 外观配置。启动时写入,设置窗口保存后可通过 `UiHandle::set_style` 热加载。
static STYLE: Mutex<Option<CandStyle>> = Mutex::new(None);
/// 缓存的系统深浅色状态(启动时读取,收到 WM_SETTINGCHANGE 时刷新,避免每帧读注册表)。
static SYSTEM_DARK: AtomicBool = AtomicBool::new(false);
/// Win11 DWM 原生圆角阴影是否成功启用。
static HAS_DWM_ROUND: AtomicBool = AtomicBool::new(false);

/// 上一次绘制时的行布局,鼠标点选和悬停按它换算第几行。
#[derive(Clone, Copy)]
struct Layout {
    pad: i32,
    line_h: i32,
    /// 候选行数(不含最上面的预编辑行)。
    rows: usize,
}
static LAYOUT: Mutex<Option<Layout>> = Mutex::new(None);

thread_local! {
    /// 按 DPI/字体缓存字体度量。
    static METRICS: std::cell::RefCell<Option<(u32, String, i32, Metrics)>> = const { std::cell::RefCell::new(None) };
    /// 上一次窗口尺寸(Win10 降级圆角时,尺寸未变不重建 HRGN)。
    static LAST_SIZE: std::cell::Cell<(i32, i32)> = const { std::cell::Cell::new((0, 0)) };
    /// 当前鼠标悬停的候选行(0 基)。
    static HOVER_ROW: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    /// 是否已注册鼠标离开追踪。
    static TRACKING_LEAVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn style() -> CandStyle {
    STYLE.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default()
}

fn current_view() -> Option<View> {
    let g = STATE.lock().ok()?;
    let st = g.as_ref()?;
    let v = st.lock().ok()?.clone();
    v
}

/// 候选窗配色(COLORREF 是 0x00BBGGRR,不是 RGB 顺序)。
#[derive(Clone, Copy)]
struct Colors {
    bg: u32,
    text: u32,
    preedit: u32,
    highlight: u32,
    hover: u32,
    border: u32,
}

fn colors(dark: bool) -> Colors {
    if dark {
        Colors {
            bg: 0x00262626,
            text: 0x00ECECEC,
            preedit: 0x00A0A0A0,
            highlight: 0x009A5A3A,
            hover: 0x00383838,
            border: 0x00454545,
        }
    } else {
        Colors {
            bg: 0x00FAFAFA,
            text: 0x00202020,
            preedit: 0x00666666,
            highlight: 0x00E8B880,
            hover: 0x00ECECEC,
            border: 0x00C0C0C0,
        }
    }
}

/// 系统是不是深色模式(`设置 → 个性化 → 颜色 → 应用模式`)。读不到就当浅色。
unsafe fn query_system_dark() -> bool {
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let mut light: u32 = 1;
    let mut cb = std::mem::size_of::<u32>() as u32;
    let r = RegGetValueW(
        HKEY_CURRENT_USER,
        w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
        w!("AppsUseLightTheme"),
        RRF_RT_REG_DWORD,
        None,
        Some(&mut light as *mut u32 as *mut std::ffi::c_void),
        Some(&mut cb),
    );
    r.is_ok() && light == 0
}

fn refresh_system_dark() {
    let dark = unsafe { query_system_dark() };
    SYSTEM_DARK.store(dark, Ordering::Relaxed);
}

fn use_dark(theme: CandTheme) -> bool {
    match theme {
        CandTheme::Dark => true,
        CandTheme::Light => false,
        CandTheme::Auto => SYSTEM_DARK.load(Ordering::Relaxed),
    }
}

/// 尝试开启 Windows 11 DWM 原生圆角与阴影(`DWMWA_WINDOW_CORNER_PREFERENCE = 33`, `DWMWCP_ROUND = 2`)。
/// 动态加载 `dwmapi.dll`,在 Win10 或精简系统上失败会静默退回 `SetWindowRgn`。
unsafe fn try_enable_dwm_round(hwnd: HWND) -> bool {
    type DwmSetWindowAttributeFn = unsafe extern "system" fn(HWND, u32, *const std::ffi::c_void, u32) -> windows::core::HRESULT;
    let Ok(dll) = LoadLibraryW(w!("dwmapi.dll")) else { return false };
    let Some(proc) = GetProcAddress(dll, windows::core::s!("DwmSetWindowAttribute")) else { return false };
    let f: DwmSetWindowAttributeFn = std::mem::transmute(proc);
    let pref: u32 = 2; // DWMWCP_ROUND
    f(hwnd, 33, &pref as *const u32 as *const std::ffi::c_void, std::mem::size_of::<u32>() as u32).is_ok()
}

struct Metrics {
    font: HFONT,
    small: HFONT,
    line_h: i32,
    pad: i32,
}

unsafe fn make_metrics(hwnd: HWND, hdc: HDC, st: &CandStyle) -> Metrics {
    let dpi = GetDpiForWindow(hwnd).max(96) as i32;
    let mk = |px: i32| {
        let name: Vec<u16> = st.font.encode_utf16().chain(std::iter::once(0)).collect();
        CreateFontW(
            -(px * dpi / 96),
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            windows::core::PCWSTR(name.as_ptr()),
        )
    };
    let font = mk(st.size.max(10));
    let small = mk((st.size - 4).max(10));
    let old = SelectObject(hdc, font.into());
    let mut tm = TEXTMETRICW::default();
    let _ = GetTextMetricsW(hdc, &mut tm);
    SelectObject(hdc, old);
    Metrics { font, small, line_h: tm.tmHeight + 6 * dpi / 96, pad: 8 * dpi / 96 }
}

unsafe fn with_metrics<R>(hwnd: HWND, hdc: HDC, f: impl FnOnce(&Metrics) -> R) -> R {
    let dpi = GetDpiForWindow(hwnd).max(96);
    let st = style();
    METRICS.with(|cell| {
        let mut g = cell.borrow_mut();
        let changed = g.as_ref().map(|(d, font, size, _)| *d != dpi || font != &st.font || *size != st.size).unwrap_or(true);
        if changed {
            if let Some((_, _, _, old)) = g.take() {
                let _ = DeleteObject(old.font.into());
                let _ = DeleteObject(old.small.into());
            }
            *g = Some((dpi, st.font.clone(), st.size, make_metrics(hwnd, hdc, &st)));
        }
        f(&g.as_ref().unwrap().3)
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

/// 翻页状态指示文本(放在预编辑行右侧)。纯函数。
fn page_indicator(page: u32, last_page: bool) -> &'static str {
    match (page > 0, !last_page) {
        (true, true) => "▲ ▼",
        (true, false) => "▲",
        (false, true) => "▼",
        (false, false) => "",
    }
}

fn lines_of(v: &View) -> Vec<String> {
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
        HOVER_ROW.with(|h| h.set(None));
        let _ = ShowWindow(hwnd, SW_HIDE);
        return;
    };
    let hdc = GetDC(Some(hwnd));
    let (w, h) = with_metrics(hwnd, hdc, |m| {
        let old = SelectObject(hdc, m.font.into());
        let lines = lines_of(&v);
        let mut width = lines.iter().map(|l| text_w(hdc, l)).max().unwrap_or(0);
        SelectObject(hdc, m.small.into());
        let pager = page_indicator(v.ui.page, v.ui.last_page);
        let pre_w = text_w(hdc, &v.ui.preedit) + if pager.is_empty() { 0 } else { text_w(hdc, pager) + m.pad * 2 };
        width = width.max(pre_w);
        SelectObject(hdc, old);
        let dpi = GetDpiForWindow(hwnd).max(96) as i32;
        let max_w = MAX_WIDTH * dpi / 96;
        ((width + m.pad * 2).min(max_w), m.line_h * (lines.len() as i32 + 1) + m.pad * 2)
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
    // Win10 降级圆角:仅在未启用 DWM 原生圆角且窗口尺寸变化时才重建 HRGN
    if !HAS_DWM_ROUND.load(Ordering::Relaxed) {
        let prev = LAST_SIZE.with(|s| s.get());
        if prev != (w, h) {
            LAST_SIZE.with(|s| s.set((w, h)));
            let dpi = GetDpiForWindow(hwnd).max(96) as i32;
            let rad = RADIUS * dpi / 96;
            let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, rad, rad);
            if !rgn.is_invalid() {
                let _ = SetWindowRgn(hwnd, Some(rgn), true);
            }
        }
    }
    let _ = InvalidateRect(Some(hwnd), None, true);
}

unsafe fn paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);
    if let Some(v) = current_view() {
        let c = colors(use_dark(style().theme));
        let hover = HOVER_ROW.with(|h| h.get());
        with_metrics(hwnd, hdc, |m| {
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let bg = CreateSolidBrush(COLORREF(c.bg));
            FillRect(hdc, &rc, bg);
            let _ = DeleteObject(bg.into());
            let border = CreateSolidBrush(COLORREF(c.border));
            FrameRect(hdc, &rc, border);
            let _ = DeleteObject(border.into());
            SetBkMode(hdc, TRANSPARENT);
            let fmt = DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX;
            let mut y = m.pad;
            let old = SelectObject(hdc, m.small.into());
            SetTextColor(hdc, COLORREF(c.preedit));
            let pager = page_indicator(v.ui.page, v.ui.last_page);
            let pager_w = if pager.is_empty() { 0 } else { text_w(hdc, pager) + m.pad };
            let mut pre = wide(&v.ui.preedit);
            let mut r = RECT { left: m.pad, top: y, right: (rc.right - m.pad - pager_w).max(m.pad), bottom: y + m.line_h };
            let _ = DrawTextW(hdc, &mut pre, &mut r, fmt);
            if !pager.is_empty() {
                let mut pg = wide(pager);
                let mut pr = RECT { left: rc.right - m.pad - pager_w, top: y, right: rc.right - m.pad, bottom: y + m.line_h };
                let _ = DrawTextW(hdc, &mut pg, &mut pr, DT_SINGLELINE | DT_VCENTER | DT_RIGHT | DT_NOPREFIX);
            }
            y += m.line_h;
            SelectObject(hdc, m.font.into());
            let lines = lines_of(&v);
            for (i, line) in lines.iter().enumerate() {
                let hi = i as u32 == v.ui.highlighted;
                let hov = !hi && hover == Some(i);
                if hi || hov {
                    let r = RECT { left: 3, top: y, right: rc.right - 3, bottom: y + m.line_h };
                    let b = CreateSolidBrush(COLORREF(if hi { c.highlight } else { c.hover }));
                    FillRect(hdc, &r, b);
                    let _ = DeleteObject(b.into());
                }
                SetTextColor(hdc, COLORREF(c.text));
                let mut t = wide(line);
                let mut r = RECT { left: m.pad, top: y, right: rc.right - m.pad, bottom: y + m.line_h };
                let _ = DrawTextW(hdc, &mut t, &mut r, fmt);
                y += m.line_h;
            }
            SelectObject(hdc, old);
            *LAYOUT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Layout { pad: m.pad, line_h: m.line_h, rows: v.ui.cands.len() });
        });
    }
    let _ = EndPaint(hwnd, &ps);
}

/// 点中的是第几个候选(0 基);点到边距或最上面的预编辑行返回 None。
fn row_at(y: i32, layout: Layout) -> Option<usize> {
    if layout.line_h <= 0 {
        return None;
    }
    let row = (y - layout.pad).div_euclid(layout.line_h);
    // 第 0 行是预编辑,候选从第 1 行开始
    let idx = row.checked_sub(1)?;
    (idx >= 0 && (idx as usize) < layout.rows).then_some(idx as usize)
}

/// 候选序号(0 基)→ 要合成的数字键。超过 9 的候选没有对应的单键(每页 6 个时不会遇到)。
fn digit_for(idx: usize) -> Option<u32> {
    let n = idx as u32 + 1;
    (1..=9).contains(&n).then_some(n)
}

/// 合成单个虚拟键的按下+抬起。
unsafe fn send_vk(vk: VIRTUAL_KEY) -> bool {
    let scan = MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC) as u16;
    let key = |flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    };
    let inputs = [key(KEYBD_EVENT_FLAGS(0)), key(KEYEVENTF_KEYUP)];
    SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) == inputs.len() as u32
}

/// 合成一个数字键(1..=9)。
unsafe fn send_digit(n: u32) -> bool {
    if !(1..=9).contains(&n) {
        return false;
    }
    send_vk(VIRTUAL_KEY(0x31 + (n - 1) as u16))
}

/// 滚轮增量 → 翻页键(`-` 上一页 / `=` 下一页)。纯函数。
fn wheel_page_vk(delta: i16) -> Option<VIRTUAL_KEY> {
    if delta < 0 {
        Some(VK_OEM_PLUS) // 向下滚 → 下一页(=)
    } else if delta > 0 {
        Some(VK_OEM_MINUS) // 向上滚 → 上一页(-)
    } else {
        None
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_APP_UPDATE => {
            apply(hwnd);
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            refresh_system_dark();
            let _ = InvalidateRect(Some(hwnd), None, true);
            LRESULT(0)
        }
        WM_PAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE => {
            if !TRACKING_LEAVE.with(|t| t.get()) {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                if TrackMouseEvent(&mut tme).is_ok() {
                    TRACKING_LEAVE.with(|t| t.set(true));
                }
            }
            let y = ((lp.0 as i32) >> 16) as i16 as i32;
            let layout = *LAYOUT.lock().unwrap_or_else(|e| e.into_inner());
            let next = layout.and_then(|l| row_at(y, l));
            let prev = HOVER_ROW.with(|h| h.replace(next));
            if prev != next {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE_MSG => {
            TRACKING_LEAVE.with(|t| t.set(false));
            if HOVER_ROW.with(|h| h.replace(None)).is_some() {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wp.0 >> 16) & 0xffff) as u16 as i16;
            if let Some(vk) = wheel_page_vk(delta) {
                if !send_vk(vk) {
                    crate::log::log("候选窗滚轮翻页:合成按键被系统拦下(提权应用?)");
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let y = ((lp.0 as i32) >> 16) as i16 as i32; // GET_Y_LPARAM
            let layout = *LAYOUT.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(idx) = layout.and_then(|l| row_at(y, l)) {
                match digit_for(idx) {
                    Some(n) if send_digit(n) => {}
                    Some(_) => crate::log::log("候选窗点选:合成按键被系统拦下(提权应用?),本次点击无效"),
                    None => {}
                }
            }
            LRESULT(0)
        }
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
    refresh_system_dark();
    *STATE.lock().unwrap() = Some(handle.state.clone());
    let inst = GetModuleHandleW(windows::core::PCWSTR::null()).unwrap_or_default();
    let cls = w!("TypeInputCandidateWindow");
    RegisterClassExW(&WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wndproc),
        hInstance: inst.into(),
        hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
        lpszClassName: cls,
        ..Default::default()
    });
    let title = wide(&format!("TypeInput {}", std::process::id()));
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
        cls,
        windows::core::PCWSTR(title.as_ptr()),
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
    if try_enable_dwm_round(hwnd) {
        HAS_DWM_ROUND.store(true, Ordering::Relaxed);
    }
    handle.hwnd.store(hwnd.0 as isize, Ordering::SeqCst);
    crate::log::log(&format!(
        "候选窗就绪 hwnd={:?} 标题=TypeInput {} dwm_round={}",
        hwnd.0,
        std::process::id(),
        HAS_DWM_ROUND.load(Ordering::Relaxed)
    ));
    let mut msg = MSG::default();
    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const L: Layout = Layout { pad: 8, line_h: 30, rows: 3 };

    #[test]
    fn click_maps_to_candidate_rows_only() {
        assert_eq!(row_at(0, L), None);
        assert_eq!(row_at(8, L), None);
        assert_eq!(row_at(37, L), None, "预编辑行的下半部分也不该被当成候选");
        assert_eq!(row_at(38, L), Some(0));
        assert_eq!(row_at(66, L), Some(0));
        assert_eq!(row_at(67, L), Some(0));
        assert_eq!(row_at(68, L), Some(1));
        assert_eq!(row_at(97, L), Some(1));
        assert_eq!(row_at(98, L), Some(2));
        assert_eq!(row_at(127, L), Some(2));
        assert_eq!(row_at(128, L), None);
        assert_eq!(row_at(200, L), None);
        assert_eq!(row_at(-5, L), None);
    }

    #[test]
    fn only_first_nine_candidates_can_be_clicked() {
        let l = Layout { pad: 8, line_h: 30, rows: 12 };
        assert_eq!(row_at(38 + 30 * 8, l), Some(8), "第 9 个候选");
        assert_eq!(digit_for(0), Some(1));
        assert_eq!(digit_for(8), Some(9));
        assert_eq!(digit_for(9), None, "第 10 个候选没有数字键可合成");
    }

    #[test]
    fn theme_colors_differ_and_follow_mode() {
        let light = colors(false);
        let dark = colors(true);
        assert_ne!(light.bg, dark.bg);
        assert_ne!(light.text, dark.text);
        assert!(use_dark(CandTheme::Dark));
        assert!(!use_dark(CandTheme::Light));
    }

    #[test]
    fn page_indicator_and_wheel_mapping() {
        assert_eq!(page_indicator(0, true), "");
        assert_eq!(page_indicator(0, false), "▼");
        assert_eq!(page_indicator(1, false), "▲ ▼");
        assert_eq!(page_indicator(2, true), "▲");
        assert_eq!(wheel_page_vk(-120), Some(VK_OEM_PLUS));
        assert_eq!(wheel_page_vk(120), Some(VK_OEM_MINUS));
        assert_eq!(wheel_page_vk(0), None);
    }
}
