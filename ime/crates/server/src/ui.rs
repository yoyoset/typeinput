//! 候选窗(GDI,独立 UI 线程)。只在"应用允许输入法自己画"(TSF 的 pbShow=true)时使用;
//! UILess 应用(游戏)由 tip 的 `ITfCandidateListUIElement` 把数据交给应用自己画。
//!
//! 外观和交互:
//!   - 字体/字号/主题可配(`cand_font` / `cand_size` / `cand_theme`),主题默认跟随系统深浅色;
//!   - 圆角、细边框;超长候选按最大宽度截断(带省略号),不会把窗口拉成一条横线;
//!   - **鼠标点选**:点到某个候选就合成对应的数字键,走和用户按键完全相同的路径
//!     (引擎选候选 → 上屏),因为候选窗在 server 进程里、真正写进应用的只能是 tip。
//!     提权应用里 Windows 的 UIPI 会拦下合成输入,这时点击不生效(tip 日志有记录),不影响打字。
//!
//! 已知限制(记在 docs/p1-frontend.md):DPI 光标坐标依赖应用的 DPI 感知模式;没有鼠标悬停高亮。

use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};

use engine::config::{CandStyle, CandTheme};
use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::core::UiCmd;

const WM_APP_UPDATE: u32 = WM_APP + 1;
/// 候选窗最大宽度(96 DPI 逻辑像素)。万象的候选会带注释,不封顶时一条长注释能把窗口拉到屏幕外。
const MAX_WIDTH: i32 = 520;
/// 圆角半径(96 DPI 逻辑像素)。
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
/// 外观配置。启动时写一次,之后只读(改配置要重启 server,和 `punct` 一样)。
static STYLE: Mutex<Option<CandStyle>> = Mutex::new(None);
/// 上一次绘制时的行布局,鼠标点选按它换算点中的是第几行。
#[derive(Clone, Copy)]
struct Layout {
    pad: i32,
    line_h: i32,
    /// 候选行数(不含最上面的预编辑行)。
    rows: usize,
}
static LAYOUT: Mutex<Option<Layout>> = Mutex::new(None);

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
    border: u32,
}

fn colors(dark: bool) -> Colors {
    if dark {
        Colors { bg: 0x002A2A2A, text: 0x00E8E8E8, preedit: 0x00A0A0A0, highlight: 0x009A5A3A, border: 0x00454545 }
    } else {
        Colors { bg: 0x00F8F8F8, text: 0x00202020, preedit: 0x00606060, highlight: 0x00E8B070, border: 0x00B0B0B0 }
    }
}

/// 系统是不是深色模式(`设置 → 个性化 → 颜色 → 应用模式`)。读不到就当浅色。
unsafe fn system_is_dark() -> bool {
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

fn use_dark(theme: CandTheme) -> bool {
    match theme {
        CandTheme::Dark => true,
        CandTheme::Light => false,
        CandTheme::Auto => unsafe { system_is_dark() },
    }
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
    static METRICS: std::cell::RefCell<Option<(u32, String, i32, Metrics)>> = const { std::cell::RefCell::new(None) };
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
    // 小字用于预编辑行:比正文小 4 像素,但不小于 10
    let font = mk(st.size.max(10));
    let small = mk((st.size - 4).max(10));
    let old = SelectObject(hdc, font.into());
    let mut tm = TEXTMETRICW::default();
    let _ = GetTextMetricsW(hdc, &mut tm);
    SelectObject(hdc, old);
    Metrics { font, small, line_h: tm.tmHeight + 6 * dpi / 96, pad: 8 * dpi / 96 }
}

/// 用当前 DPI 的缓存字体执行 `f`;DPI 变了(拖到另一块屏)才重建,旧字体释放。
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
    // 圆角:窗口区域裁成圆角矩形(系统负责释放这个 region)
    let dpi = GetDpiForWindow(hwnd).max(96) as i32;
    let rad = RADIUS * dpi / 96;
    let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, rad, rad);
    if !rgn.is_invalid() {
        let _ = SetWindowRgn(hwnd, Some(rgn), true);
    }
    let _ = InvalidateRect(Some(hwnd), None, true);
}

unsafe fn paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);
    if let Some(v) = current_view() {
        let c = colors(use_dark(style().theme));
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
            let mut pre = wide(&v.ui.preedit);
            let mut r = RECT { left: m.pad, top: y, right: rc.right - m.pad, bottom: y + m.line_h };
            let _ = DrawTextW(hdc, &mut pre, &mut r, fmt);
            y += m.line_h;
            SelectObject(hdc, m.font.into());
            let lines = lines_of(&v);
            for (i, line) in lines.iter().enumerate() {
                let hi = i as u32 == v.ui.highlighted;
                if hi {
                    let r = RECT { left: 3, top: y, right: rc.right - 3, bottom: y + m.line_h };
                    let b = CreateSolidBrush(COLORREF(c.highlight));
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
            // 点选换算用这份布局:它和刚才画出来的行位置完全一致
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

/// 合成一个数字键(1..=9)。为什么不直接上屏:候选窗在 server 进程里,
/// 往应用里写文字只能由 tip 做;合成的数字键会走用户按键的同一条路(tip → server → 引擎选候选 → 上屏)。
unsafe fn send_digit(n: u32) -> bool {
    if !(1..=9).contains(&n) {
        return false;
    }
    let vk = VIRTUAL_KEY(0x31 + (n - 1) as u16); // VK_1 = 0x31
    let scan = MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC) as u16;
    let key = |flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    };
    let inputs = [key(KEYBD_EVENT_FLAGS(0)), key(KEYEVENTF_KEYUP)];
    SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) == inputs.len() as u32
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
        // 点选:按行号换算成候选序号,再合成数字键。窗口不抢焦点(NOACTIVATE),应用还是前台,
        // 所以这个键会送到应用里的 tip,和用户自己按数字是同一件事。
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
    *STATE.lock().unwrap() = Some(handle.state.clone());
    let inst = GetModuleHandleW(windows::core::PCWSTR::null()).unwrap_or_default();
    let cls = w!("TypeInputCandidateWindow");
    RegisterClassExW(&WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wndproc),
        hInstance: inst.into(),
        lpszClassName: cls,
        ..Default::default()
    });
    let title = wide(&format!("TypeInput {}", std::process::id()));
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
        cls,
        // 标题带上 server 的 pid:同一台机器上每个账户一个 server,窗口类名相同,
        // 用 pid 才能区分(测试/排查时不至于找到别人的候选窗)。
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
    handle.hwnd.store(hwnd.0 as isize, Ordering::SeqCst);
    crate::log::log(&format!("候选窗就绪 hwnd={:?} 标题=TypeInput {}", hwnd.0, std::process::id()));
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
        // 顶部边距、预编辑行(第一行)→ 不是候选
        assert_eq!(row_at(0, L), None);
        assert_eq!(row_at(8, L), None);
        assert_eq!(row_at(37, L), None, "预编辑行的下半部分也不该被当成候选");
        // 候选行:第 1 行 38..67,第 2 行 68..97,第 3 行 98..127
        assert_eq!(row_at(38, L), Some(0));
        assert_eq!(row_at(66, L), Some(0));
        assert_eq!(row_at(67, L), Some(0), "67 还是第 1 行(行的下半部分是底部内边)");
        assert_eq!(row_at(68, L), Some(1));
        assert_eq!(row_at(97, L), Some(1));
        assert_eq!(row_at(98, L), Some(2));
        assert_eq!(row_at(127, L), Some(2));
        // 超出候选数(窗口底边距)不选
        assert_eq!(row_at(128, L), None);
        assert_eq!(row_at(200, L), None);
        // 负数坐标(理论上不会出现)不 panic、不误选
        assert_eq!(row_at(-5, L), None);
    }

    #[test]
    fn only_first_nine_candidates_can_be_clicked() {
        // 每页 6 个是常态,但配置可以更大;数字键只有 1..=9,超出范围的点选应当被忽略而不是选错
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
        // 显式主题不看系统设置
        assert!(use_dark(CandTheme::Dark));
        assert!(!use_dark(CandTheme::Light));
    }
}
