//! 语言栏按钮:任务栏托盘里的"中/英"输入模式指示(GUID_LBI_INPUTMODE),左键切换中英文,右键菜单切换简繁。
//!
//! 为什么是这个接口:Windows 10/11 任务栏的输入指示器显示的就是 TIP 注册的、带 TF_LBI_STYLE_SHOWNINTRAY 标志、
//! GUID 为 GUID_LBI_INPUTMODE 的语言栏按钮的图标(小狼毫、新酷音都这样做;安装时已登记 SYSTRAYSUPPORT 类别)。
//! 状态来自 server(中/英、简/繁),本模块只负责呈现和把点击翻译成动作,不持有任何引擎知识。

use std::sync::{Arc, Mutex};

use proto::Status;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::TextServices::*;
use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, HICON, ICONINFO};

use crate::CLSID_TIP;

/// 用户在语言栏上做的动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    SetAscii(bool),
    SetTraditional(bool),
    /// 同步用户词库(server 后台做)。
    Sync,
    /// 打开 `%APPDATA%\TypeInput`(config.txt / state.txt 所在目录)。
    OpenConfig,
    /// 打开原生设置窗口。
    OpenSettings,
}

pub type Handler = Arc<dyn Fn(Action) + Send + Sync>;

// ConnectionPoint 错误码(windows crate 里没有这两个)
const CONNECT_E_NOCONNECTION: HRESULT = HRESULT(0x8004_0200_u32 as i32);
const CONNECT_E_CANNOTCONNECT: HRESULT = HRESULT(0x8004_0202_u32 as i32);

/// 菜单项编号。
const MENU_CN: u32 = 1;
const MENU_EN: u32 = 2;
const MENU_SIMP: u32 = 3;
const MENU_TRAD: u32 = 4;
const MENU_SYNC: u32 = 5;
const MENU_CONFIG: u32 = 6;
const MENU_SETTINGS: u32 = 7;

/// 状态 → 图标上的字。纯函数。
pub fn glyph(s: Status) -> &'static str {
    if s.ascii {
        "英"
    } else {
        "中"
    }
}

/// 状态 → 提示文字。纯函数。
pub fn tooltip(s: Status) -> String {
    format!("TypeInput · {} · {}", if s.ascii { "英文" } else { "中文" }, if s.traditional { "繁体" } else { "简体" })
}

/// 点击/菜单动作 → 具体要设置的值。纯函数。
pub fn action_for_menu(id: u32) -> Option<Action> {
    match id {
        MENU_CN => Some(Action::SetAscii(false)),
        MENU_EN => Some(Action::SetAscii(true)),
        MENU_SIMP => Some(Action::SetTraditional(false)),
        MENU_TRAD => Some(Action::SetTraditional(true)),
        MENU_SYNC => Some(Action::Sync),
        MENU_CONFIG => Some(Action::OpenConfig),
        MENU_SETTINGS => Some(Action::OpenSettings),
        _ => None,
    }
}

/// Tip 和按钮共享的句柄:Tip 通过它更新状态并让系统刷新图标。
#[derive(Clone)]
pub struct Handle {
    status: Arc<Mutex<Status>>,
    sinks: Arc<Mutex<Vec<(u32, ITfLangBarItemSink)>>>,
    /// 创建这个按钮的线程。TSF 的 COM 对象有套间亲和性,`set_status` 必须在同一个线程上调
    /// (否则 `ITfLangBarItemSink::OnUpdate` 是跨套间裸调)。debug 下用断言把这条口头约定变成可检查的。
    thread: u32,
}

impl Handle {
    // 这里的 Arc 是给"同一个套间线程内的多个 COM 对象"共享用的,不跨线程;
    // 线程亲和性由 `set_status` 的 debug 断言守着。
    #[allow(clippy::arc_with_non_send_sync)]
    pub fn new() -> Handle {
        Handle {
            status: Arc::new(Mutex::new(Status::default())),
            sinks: Arc::new(Mutex::new(Vec::new())),
            thread: unsafe { windows::Win32::System::Threading::GetCurrentThreadId() },
        }
    }

    pub fn status(&self) -> Status {
        *self.status.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 状态变了才通知系统刷新(图标、文字、提示)。
    pub fn set_status(&self, s: Status) {
        debug_assert_eq!(
            self.thread,
            unsafe { windows::Win32::System::Threading::GetCurrentThreadId() },
            "语言栏状态必须在创建按钮的 TSF 套间线程上更新"
        );
        {
            let mut g = self.status.lock().unwrap_or_else(|e| e.into_inner());
            if *g == s {
                return;
            }
            *g = s;
        }
        let sinks: Vec<ITfLangBarItemSink> = self.sinks.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(_, s)| s.clone()).collect();
        for sink in sinks {
            unsafe {
                let _ = sink.OnUpdate(TF_LBI_ICON | TF_LBI_TEXT | TF_LBI_TOOLTIP);
            }
        }
    }
}

#[implement(ITfLangBarItemButton, ITfSource)]
pub struct LangBarButton {
    h: Handle,
    handler: Handler,
    next_cookie: Mutex<u32>,
}

impl LangBarButton {
    pub fn create(h: Handle, handler: Handler) -> ITfLangBarItemButton {
        LangBarButton { h, handler, next_cookie: Mutex::new(1) }.into()
    }
}

impl ITfLangBarItem_Impl for LangBarButton_Impl {
    fn GetInfo(&self, pinfo: *mut TF_LANGBARITEMINFO) -> Result<()> {
        com_guard!("LangBar::GetInfo", Err(E_INVALIDARG.into()), {
            if pinfo.is_null() {
                return Err(E_INVALIDARG.into());
            }
            let mut desc = [0u16; 32];
            for (i, c) in "TypeInput 输入模式".encode_utf16().take(31).enumerate() {
                desc[i] = c;
            }
            unsafe {
                *pinfo = TF_LANGBARITEMINFO {
                    clsidService: CLSID_TIP,
                    guidItem: GUID_LBI_INPUTMODE,
                    dwStyle: TF_LBI_STYLE_BTN_BUTTON | TF_LBI_STYLE_SHOWNINTRAY,
                    ulSort: 0,
                    szDescription: desc,
                };
            }
            Ok(())
        })
    }

    fn GetStatus(&self) -> Result<u32> {
        com_guard!("LangBar::GetStatus", Err(E_FAIL.into()), { Ok(0) })
    }

    fn Show(&self, _fshow: BOOL) -> Result<()> {
        com_guard!("LangBar::Show", Err(E_FAIL.into()), { Ok(()) })
    }

    fn GetTooltipString(&self) -> Result<BSTR> {
        com_guard!("LangBar::GetTooltipString", Err(E_FAIL.into()), { Ok(BSTR::from(tooltip(self.h.status()))) })
    }
}

impl ITfLangBarItemButton_Impl for LangBarButton_Impl {
    fn OnClick(&self, click: TfLBIClick, _pt: &POINT, _prcarea: *const RECT) -> Result<()> {
        com_guard!("LangBar::OnClick", Err(E_FAIL.into()), {
            // 左键:切换中/英。右键由系统调用 InitMenu 显示菜单。
            if click == TF_LBI_CLK_LEFT {
                let s = self.h.status();
                (self.handler)(Action::SetAscii(!s.ascii));
            }
            Ok(())
        })
    }

    fn InitMenu(&self, pmenu: Ref<ITfMenu>) -> Result<()> {
        com_guard!("LangBar::InitMenu", Err(E_FAIL.into()), {
            let Some(menu) = pmenu.as_ref() else { return Ok(()) };
            let s = self.h.status();
            let checked = |b: bool| if b { TF_LBMENUF_CHECKED } else { 0 };
            let items: [(u32, &str, u32); 10] = [
                (MENU_CN, "中文", checked(!s.ascii)),
                (MENU_EN, "英文", checked(s.ascii)),
                (0, "", TF_LBMENUF_SEPARATOR),
                (MENU_SIMP, "简体", checked(!s.traditional)),
                (MENU_TRAD, "繁体", checked(s.traditional)),
                (0, "", TF_LBMENUF_SEPARATOR),
                (MENU_SYNC, "同步词库", 0),
                (MENU_CONFIG, "打开配置目录", 0),
                (0, "", TF_LBMENUF_SEPARATOR),
                (MENU_SETTINGS, "设置…", 0),
            ];
            for (id, text, flags) in items {
                let w: Vec<u16> = text.encode_utf16().collect();
                unsafe {
                    let mut out: Option<ITfMenu> = None;
                    menu.AddMenuItem(id, flags, HBITMAP::default(), HBITMAP::default(), &w, &mut out)?;
                }
            }
            Ok(())
        })
    }

    fn OnMenuSelect(&self, wid: u32) -> Result<()> {
        com_guard!("LangBar::OnMenuSelect", Err(E_FAIL.into()), {
            if let Some(a) = action_for_menu(wid) {
                (self.handler)(a);
            }
            Ok(())
        })
    }

    fn GetIcon(&self) -> Result<HICON> {
        com_guard!("LangBar::GetIcon", Err(E_FAIL.into()), {
            make_icon(self.h.status()).ok_or_else(|| Error::from(E_FAIL))
        })
    }

    fn GetText(&self) -> Result<BSTR> {
        com_guard!("LangBar::GetText", Err(E_FAIL.into()), { Ok(BSTR::from(glyph(self.h.status()))) })
    }
}

impl ITfSource_Impl for LangBarButton_Impl {
    fn AdviseSink(&self, riid: *const GUID, punk: Ref<IUnknown>) -> Result<u32> {
        com_guard!("LangBar::AdviseSink", Err(CONNECT_E_CANNOTCONNECT.into()), {
            unsafe {
                if riid.is_null() || *riid != ITfLangBarItemSink::IID {
                    return Err(CONNECT_E_CANNOTCONNECT.into());
                }
            }
            let sink: ITfLangBarItemSink = punk.ok()?.cast()?;
            let mut c = self.next_cookie.lock().unwrap_or_else(|e| e.into_inner());
            let cookie = *c;
            *c += 1;
            self.h.sinks.lock().unwrap_or_else(|e| e.into_inner()).push((cookie, sink));
            Ok(cookie)
        })
    }

    fn UnadviseSink(&self, dwcookie: u32) -> Result<()> {
        com_guard!("LangBar::UnadviseSink", Err(CONNECT_E_NOCONNECTION.into()), {
            let mut g = self.h.sinks.lock().unwrap_or_else(|e| e.into_inner());
            let before = g.len();
            g.retain(|(c, _)| *c != dwcookie);
            if g.len() == before {
                Err(CONNECT_E_NOCONNECTION.into())
            } else {
                Ok(())
            }
        })
    }
}

/// 画 32×32 的图标:圆角方块 + 白色的字("中"/"英"),繁体时右下角加一个小圆点。
/// 用不透明色块而不是透明底的文字,是因为任务栏可能是深色也可能是浅色主题,色块在两种主题下都清楚。
fn make_icon(s: Status) -> Option<HICON> {
    const N: i32 = 32;
    unsafe {
        let hdc = GetDC(None);
        let mem = CreateCompatibleDC(Some(hdc));
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: N,
                biHeight: -N, // 自上而下
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0, // BI_RGB
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let color = CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        if bits.is_null() {
            return None;
        }
        let old = SelectObject(mem, color.into());
        // 底色:中文用蓝、英文用灰
        let bg = if s.ascii { COLORREF(0x00707070) } else { COLORREF(0x00B0662B) }; // BGR
        let brush = CreateSolidBrush(bg);
        let rc = RECT { left: 0, top: 0, right: N, bottom: N };
        FillRect(mem, &rc, brush);
        let _ = DeleteObject(brush.into());
        // 字
        let font = CreateFontW(-24, 0, 0, 0, 700, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Microsoft YaHei UI"));
        let oldf = SelectObject(mem, font.into());
        SetBkMode(mem, TRANSPARENT);
        SetTextColor(mem, COLORREF(0x00FFFFFF));
        let g: Vec<u16> = glyph(s).encode_utf16().collect();
        let mut sz = SIZE::default();
        let _ = GetTextExtentPoint32W(mem, &g, &mut sz);
        let _ = TextOutW(mem, (N - sz.cx) / 2, (N - sz.cy) / 2 - 1, &g);
        SelectObject(mem, oldf);
        let _ = DeleteObject(font.into());
        // 繁体:右下角一个白色小圆点
        if s.traditional {
            let wb = CreateSolidBrush(COLORREF(0x0000D7FF)); // 琥珀色
            let ob = SelectObject(mem, wb.into());
            let _ = Ellipse(mem, N - 12, N - 12, N - 2, N - 2);
            SelectObject(mem, ob);
            let _ = DeleteObject(wb.into());
        }
        let _ = GdiFlush();
        // GDI 绘制不写 alpha 通道;整块都是不透明的,把 alpha 全部置 255
        let px = std::slice::from_raw_parts_mut(bits as *mut u32, (N * N) as usize);
        for p in px.iter_mut() {
            *p |= 0xFF00_0000;
        }
        let mask = CreateBitmap(N, N, 1, 1, None);
        let info = ICONINFO { fIcon: TRUE, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
        let icon = CreateIconIndirect(&info).ok();
        SelectObject(mem, old);
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, hdc);
        icon
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glyph_and_tooltip() {
        assert_eq!(glyph(Status { ascii: false, traditional: false }), "中");
        assert_eq!(glyph(Status { ascii: true, traditional: true }), "英");
        assert_eq!(tooltip(Status { ascii: false, traditional: false }), "TypeInput · 中文 · 简体");
        assert_eq!(tooltip(Status { ascii: true, traditional: true }), "TypeInput · 英文 · 繁体");
    }

    #[test]
    fn menu_ids_map_to_explicit_values_not_toggles() {
        // 菜单选"繁体"就是设成繁体(而不是翻转):用户选的是目标状态,重复选同一项不应来回变
        assert_eq!(action_for_menu(MENU_CN), Some(Action::SetAscii(false)));
        assert_eq!(action_for_menu(MENU_EN), Some(Action::SetAscii(true)));
        assert_eq!(action_for_menu(MENU_SIMP), Some(Action::SetTraditional(false)));
        assert_eq!(action_for_menu(MENU_TRAD), Some(Action::SetTraditional(true)));
        assert_eq!(action_for_menu(MENU_SYNC), Some(Action::Sync));
        assert_eq!(action_for_menu(MENU_CONFIG), Some(Action::OpenConfig));
        assert_eq!(action_for_menu(MENU_SETTINGS), Some(Action::OpenSettings));
        assert_eq!(action_for_menu(0), None);
        assert_eq!(action_for_menu(99), None);
    }

    #[test]
    fn icon_can_be_created_for_every_state() {
        for ascii in [false, true] {
            for traditional in [false, true] {
                assert!(make_icon(Status { ascii, traditional }).is_some(), "ascii={ascii} traditional={traditional}");
            }
        }
    }

    #[test]
    fn handle_only_notifies_on_change() {
        let h = Handle::new();
        assert_eq!(h.status(), Status::default());
        h.set_status(Status { ascii: true, traditional: false });
        assert!(h.status().ascii);
        h.set_status(Status { ascii: true, traditional: false }); // 没变:不会 panic、不会重复通知(没有 sink 时无可观察效果)
    }
}
