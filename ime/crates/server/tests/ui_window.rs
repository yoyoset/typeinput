//! 候选窗的真窗口测试:起一个真 server,组词并让它画候选窗,然后从外面看窗口
//! (存在、可见、位置在光标下方、上屏后消失)。目的是覆盖 `ui.rs` 的窗口生命周期:
//! 建窗口线程、SetWindowPos/ShowWindow、圆角 region、隐藏。
//!
//! 这里**不点鼠标**:点选会合成按键,按键会送到当前前台窗口——测试不该往别的程序里打字。
//! 命中换算(`row_at` / `digit_for`)在 `ui.rs` 的单测里覆盖。
//!
//! 没有小狼毫时跳过(和其他 e2e 一样);`TYPEINPUT_REQUIRE_E2E=1` 时缺环境直接失败。

use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use proto::{Request, Response};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsWindowVisible};

const WEASEL: &str = r"C:\Program Files\Rime\weasel-0.17.4";

struct Guard(Child);
impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

fn key(session: u32, ch: char) -> Request {
    let vk = if ch == ' ' { 0x20 } else { ch.to_ascii_uppercase() as u32 };
    Request::Key { session, vk, ch: ch as u32, mods: 0 }
}

fn window(pid: u32) -> Option<HWND> {
    use windows::Win32::Foundation::LPARAM;
    use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowThreadProcessId};
    static WANT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    static GOT: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
    unsafe extern "system" fn cb(h: HWND, _l: LPARAM) -> windows::core::BOOL {
        let mut found_pid = 0u32;
        let _ = GetWindowThreadProcessId(h, Some(&mut found_pid));
        if found_pid == WANT.load(std::sync::atomic::Ordering::SeqCst) {
            GOT.store(h.0 as isize, std::sync::atomic::Ordering::SeqCst);
            return false.into(); // 找到一个就够了
        }
        true.into()
    }
    WANT.store(pid, std::sync::atomic::Ordering::SeqCst);
    GOT.store(0, std::sync::atomic::Ordering::SeqCst);
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(0));
    }
    let h = GOT.load(std::sync::atomic::Ordering::SeqCst);
    (h != 0).then_some(HWND(h as *mut _))
}

#[test]
fn candidate_window_shows_at_caret_and_hides_after_commit() {
    // 本测试冒充 tip 上报光标矩形,量和断言都用物理像素:自己也要 DPI aware,
    // 否则 GetWindowRect 在 150% 缩放的屏上会返回虚拟化坐标(实测差 1.5 倍)。
    unsafe {
        use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    if !PathBuf::from(WEASEL).join("rime.dll").exists() {
        if std::env::var_os("TYPEINPUT_REQUIRE_E2E").is_some() {
            panic!("TYPEINPUT_REQUIRE_E2E=1 but Weasel is not installed");
        }
        eprintln!("skip: Weasel not installed");
        return;
    }
    let user = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("rime_user_e2e");
    let state = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("state_ui_{}.txt", std::process::id()));
    let rank = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("rank_ui_{}.tsv", std::process::id()));
    let _ = std::fs::remove_file(&state);
    let _ = std::fs::remove_file(&rank);
    let instance = format!("-ui{}", std::process::id());
    let child = Command::new(env!("CARGO_BIN_EXE_typeinput-server"))
        .env("TYPEINPUT_INSTANCE", &instance)
        .env("TYPEINPUT_USER_DIR", &user)
        .env("TYPEINPUT_SCHEMA", "luna_pinyin_simp")
        .env("TYPEINPUT_STATE_FILE", &state)
        .env("TYPEINPUT_RANK_FILE", &rank)
        .spawn()
        .expect("启动 server");
    let server_pid = child.id();
    let _g = Guard(child);

    let sid = ipc::current_user_sid().unwrap();
    let name = ipc::pipe_name_for(&format!("{sid}{instance}"));
    let t0 = Instant::now();
    let mut pipe = loop {
        match ipc::connect(&name) {
            Ok(p) => break p,
            Err(_) if t0.elapsed() < Duration::from_secs(10) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => panic!("连不上 server 管道 {name}: {e}"),
        }
    };
    let session = match ipc::call(&mut pipe, &Request::Hello { version: proto::VERSION, pid: std::process::id(), exe: "ui_window.exe".into() }).unwrap() {
        Response::HelloAck { session, .. } => session,
        r => panic!("{r:?}"),
    };

    // 等引擎就绪
    let t1 = Instant::now();
    loop {
        match ipc::call(&mut pipe, &key(session, 'n')).unwrap() {
            Response::Key { eat: true, .. } => break,
            Response::Key { eat: false, .. } => {}
            Response::NotReady => std::thread::sleep(Duration::from_millis(20)),
            r => panic!("{r:?}"),
        }
        assert!(t1.elapsed() < Duration::from_secs(90), "引擎 90s 内没就绪");
        std::thread::sleep(Duration::from_millis(200));
    }
    for ch in "ihao".chars() {
        ipc::call(&mut pipe, &key(session, ch)).unwrap();
    }

    // tip 每次组词都会报告光标矩形;visible=true 时 server 自己画候选窗
    ipc::call(&mut pipe, &Request::Pos { session, visible: true, x: 300, y: 300, h: 20 }).unwrap();
    let hwnd = {
        let t = Instant::now();
        loop {
            // 窗口在 server 启动时就建好了(隐藏),所以不能只看 FindWindow 成功
            if let Some(h) = window(server_pid).filter(|h| unsafe { IsWindowVisible(*h).as_bool() }) {
                break h;
            }
            assert!(t.elapsed() < Duration::from_secs(3), "候选窗 3s 内没显示出来");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    unsafe {
        assert!(IsWindowVisible(hwnd).as_bool(), "窗口应当可见");
        let mut r = RECT::default();
        GetWindowRect(hwnd, &mut r).expect("取窗口矩形");
        eprintln!("候选窗 rect=({}, {}) {}x{}", r.left, r.top, r.right - r.left, r.bottom - r.top);
        assert!(r.right > r.left && r.bottom > r.top, "窗口应当有大小");
        // 在光标下方(光标 y=300、高 20 → 窗口顶边 322)
        assert!((r.top - 322).abs() <= 2, "窗口应当在光标下方,实际 top={}", r.top);
        assert!((r.left - 300).abs() <= 2, "窗口应当对齐光标左侧,实际 left={}", r.left);
    }

    // 截屏/人工看效果时用(CI 不设这个变量,正常跑不会停)
    if std::env::var_os("TYPEINPUT_UI_PAUSE").is_some() {
        std::thread::sleep(Duration::from_secs(4));
    }

    // 空格上屏 → 候选窗收起
    let r = ipc::call(&mut pipe, &key(session, ' ')).unwrap();
    assert!(matches!(r, Response::Key { eat: true, commit: Some(_), ui: None }), "{r:?}");
    let t = Instant::now();
    loop {
        let visible = window(server_pid).map(|h| unsafe { IsWindowVisible(h).as_bool() }).unwrap_or(false);
        if !visible {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(2), "上屏后候选窗应当收起");
        std::thread::sleep(Duration::from_millis(20));
    }

    assert_eq!(ipc::call(&mut pipe, &Request::Bye { session }).unwrap(), Response::Ok);
}
