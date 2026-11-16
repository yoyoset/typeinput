//! TSF 测试宿主:在自己的进程里激活某个输入法(只对本进程生效,不改系统当前输入法),
//! 往自己窗口里的编辑框 PostMessage 按键,再读回编辑框文字和探针日志。
//! 不使用 SendInput,所以不会把按键打进用户正在用的其它窗口。
//!
//! 用法: tsfhost [--mode inline|noinline] [--keys nihao] [--then space|enter|esc|none]
//!   --class edit|richedit   用哪种文本控件(默认 edit)
//! 这个宿主是 P1 以后的回归测试基线:同样的按键序列,换成真输入法后结果应当一致。

use std::time::{Duration, Instant};

use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::UpdateWindow;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, LoadLibraryW};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::TextServices::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const PROBE_IDS: (GUID, GUID) = (
    GUID::from_u128(0x7b1f4c2a_5d3e_4a8b_9c61_2e0f8a3d5b17),
    GUID::from_u128(0xa4c8e1d0_3b72_4f59_8e26_91d7c05b6a38),
);
const MAIN_IDS: (GUID, GUID) = (
    GUID::from_u128(0x5e2a9c41_7d38_4f0b_a6c5_1b84d93e07f2),
    GUID::from_u128(0xc93f1a6e_2b57_4d84_9e10_f3a7b5d82c46),
);

unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match m {
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(h, m, w, l),
    }
}

fn pump(ms: u64) {
    let end = Instant::now() + Duration::from_millis(ms);
    unsafe {
        while Instant::now() < end {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

fn post_key(target: HWND, vk: u32) {
    unsafe {
        let sc = MapVirtualKeyW(vk, MAPVK_VK_TO_VSC) & 0xFF;
        let down = (sc << 16) | 1;
        let up = (sc << 16) | 1 | (1 << 30) | (1 << 31);
        let _ = PostMessageW(Some(target), WM_KEYDOWN, WPARAM(vk as usize), LPARAM(down as isize));
        pump(60);
        let _ = PostMessageW(Some(target), WM_KEYUP, WPARAM(vk as usize), LPARAM(up as isize));
        pump(60);
    }
}

/// 真实输入路径:SendInput 会进系统输入队列,只有前台窗口是本宿主时才发,否则放弃。
fn send_key(top: HWND, vk: u32) -> bool {
    unsafe {
        if GetForegroundWindow() != top {
            return false;
        }
        let sc = MapVirtualKeyW(vk, MAPVK_VK_TO_VSC) as u16;
        let mk = |flags: KEYBD_EVENT_FLAGS| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT { wVk: VIRTUAL_KEY(vk as u16), wScan: sc, dwFlags: flags, time: 0, dwExtraInfo: 0 },
            },
        };
        SendInput(&[mk(KEYBD_EVENT_FLAGS(0))], std::mem::size_of::<INPUT>() as i32);
        pump(60);
        SendInput(&[mk(KEYEVENTF_KEYUP)], std::mem::size_of::<INPUT>() as i32);
        pump(60);
        true
    }
}

fn edit_text(h: HWND) -> String {
    unsafe {
        let n = GetWindowTextLengthW(h) as usize;
        let mut buf = vec![0u16; n + 1];
        let got = GetWindowTextW(h, &mut buf) as usize;
        String::from_utf16_lossy(&buf[..got])
    }
}

fn arg(name: &str, default: &str) -> String {
    let a: Vec<String> = std::env::args().collect();
    a.iter().position(|x| x == name).and_then(|i| a.get(i + 1)).cloned().unwrap_or(default.into())
}

fn main() -> Result<()> {
    let mode = arg("--mode", "inline");
    let keys = arg("--keys", "nihao");
    let then = arg("--then", "space");
    let class = arg("--class", "edit");
    let dir = std::path::PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join("typeinput");
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(dir.join("probe.mode"), &mode);
    let pid = std::process::id();

    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let inst = GetModuleHandleW(None)?;
        let cls = w!("TypeInputTsfHost");
        RegisterClassExW(&WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            lpszClassName: cls,
            ..Default::default()
        });
        let top = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            cls,
            w!("tsfhost"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            200,
            200,
            560,
            220,
            None,
            None,
            Some(inst.into()),
            None,
        )?;
        let edit_class: PCWSTR = if class == "richedit" {
            let _ = LoadLibraryW(w!("Msftedit.dll"));
            w!("RICHEDIT50W")
        } else {
            w!("EDIT")
        };
        let edit = CreateWindowExW(
            WS_EX_CLIENTEDGE,
            edit_class,
            w!(""),
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(ES_MULTILINE as u32),
            10,
            10,
            520,
            150,
            Some(top),
            None,
            Some(inst.into()),
            None,
        )?;
        let _ = ShowWindow(top, SW_SHOW);
        let _ = UpdateWindow(top);
        // 前台窗口属于别的进程时 SetForegroundWindow 会被系统拒绝(焦点窃取保护);
        // 临时把输入队列挂到当前前台线程上再设置,这是标准做法,不会往别的窗口发任何输入
        {
            use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
            let fg = GetForegroundWindow();
            let fg_tid = GetWindowThreadProcessId(fg, None);
            let me = GetCurrentThreadId();
            let attached = fg_tid != 0 && fg_tid != me && AttachThreadInput(me, fg_tid, true).as_bool();
            let _ = SetForegroundWindow(top);
            if attached {
                let _ = AttachThreadInput(me, fg_tid, false);
            }
        }
        let _ = SetFocus(Some(edit));
        pump(800);
        println!(
            "窗口就绪: foreground={} focus_is_edit={} class={class}",
            GetForegroundWindow() == top,
            GetFocus() == edit
        );

        let pm: ITfInputProcessorProfileMgr =
            CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)?;
        let (clsid, profile) = if arg("--tip", "probe") == "main" { MAIN_IDS } else { PROBE_IDS };
        let r = pm.ActivateProfile(
            TF_PROFILETYPE_INPUTPROCESSOR,
            0x0804,
            &clsid,
            &profile,
            HKL(std::ptr::null_mut()),
            TF_IPPMF_FORPROCESS,
        );
        println!("ActivateProfile(仅本进程): {:?}", r);
        r?;
        pump(800);
        // 激活后挪走焦点再切回,让 TSF 为编辑框重新绑定文档
        let _ = SetFocus(Some(top));
        pump(200);
        let _ = SetFocus(Some(edit));
        pump(400);
        let use_send = arg("--input", "send") == "send";
        for ch in keys.chars() {
            if use_send {
                if !send_key(top, ch.to_ascii_uppercase() as u32) {
                    println!("前台窗口不是本宿主,中止发送(避免打进别的窗口)");
                    break;
                }
            } else {
                post_key(edit, ch.to_ascii_uppercase() as u32);
            }
        }
        println!("输入 {keys:?} 后,编辑框内容: {:?}", edit_text(edit));
        let tvk = match then.as_str() {
            "space" => Some(VK_SPACE.0 as u32),
            "enter" => Some(VK_RETURN.0 as u32),
            "esc" => Some(VK_ESCAPE.0 as u32),
            _ => None,
        };
        if let Some(vk) = tvk {
            if use_send {
                send_key(top, vk);
            } else {
                post_key(edit, vk);
            }
        }
        pump(300);
        println!("按 {then} 后,编辑框内容: {:?}", edit_text(edit));

        let _ = DestroyWindow(top);
        pump(100);
    }

    // 打印本进程在探针日志里的记录
    let log = std::fs::read_to_string(dir.join("probe.log")).unwrap_or_default();
    let tag = format!("pid={pid} ");
    println!("---- 探针日志(本进程) ----");
    for l in log.lines().filter(|l| l.contains(&tag)) {
        println!("{}", l.split_once(" | ").map(|x| x.1).unwrap_or(l));
    }
    Ok(())
}
