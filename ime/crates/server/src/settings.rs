//! TypeInput 设置窗口。标准 Win32 控件,不依赖 WebView/管理员权限。
//! 修改的项目保存到 `%APPDATA%\TypeInput\config.txt` 后通过管道通知 server 热加载。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use engine::config::{parse_kv, CandTheme, Config, PunctMode};
use proto::{Request, Response};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::{
    CreateFontW, DeleteObject, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, FW_NORMAL, HFONT, OUT_DEFAULT_PRECIS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::WindowsAndMessaging::*;

const ID_SCHEMA: usize = 101;
const ID_PUNCT: usize = 102;
const ID_FONT: usize = 103;
const ID_SIZE: usize = 104;
const ID_THEME: usize = 105;
const ID_APPLY: usize = 106;
const ID_SYNC: usize = 107;
const ID_OPEN: usize = 108;
const ID_STATUS: usize = 109;
const ID_RANK: usize = 110;
const ID_LOG: usize = 111;
const ID_RESTART: usize = 112;

const WIN_W_96: i32 = 540;
const WIN_H_96: i32 = 520;

const FONT_PRESETS: [&str; 6] = [
    "Microsoft YaHei UI",
    "Segoe UI",
    "SimSun",
    "SimHei",
    "KaiTi",
    "FangSong",
];

static SCHEMA_HWND: AtomicIsize = AtomicIsize::new(0);
static PUNCT_HWND: AtomicIsize = AtomicIsize::new(0);
static FONT_HWND: AtomicIsize = AtomicIsize::new(0);
static SIZE_HWND: AtomicIsize = AtomicIsize::new(0);
static THEME_HWND: AtomicIsize = AtomicIsize::new(0);
static STATUS_HWND: AtomicIsize = AtomicIsize::new(0);
static UI_FONT: AtomicIsize = AtomicIsize::new(0);
static STATE: Mutex<Option<SettingsState>> = Mutex::new(None);

#[derive(Clone)]
struct SettingsState {
    path: PathBuf,
    config: Config,
    schemas: Vec<String>,
}

fn env_lookup(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|s| !s.is_empty())
}

fn config_path() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("TypeInput")
        .join("config.txt")
}

fn schema_names(config: &Config) -> Vec<String> {
    let mut names = BTreeSet::new();
    for dir in [&config.shared_dir, &config.user_dir] {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|s| s.to_str()) else { continue };
                let Some(schema) = name.strip_suffix(".schema.yaml") else { continue };
                if !schema.is_empty() {
                    names.insert(schema.to_string());
                }
            }
        }
    }
    names.insert("luna_pinyin_simp".to_string());
    names.insert(config.schema.clone());
    names.into_iter().collect()
}

fn load_state() -> SettingsState {
    let path = config_path();
    let defaults = Config::defaults(&env_lookup);
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let config = defaults.apply(&parse_kv(&text), &env_lookup).0;
    let schemas = schema_names(&config);
    SettingsState { path, config, schemas }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn scale(px: i32, dpi: i32) -> i32 {
    (px * dpi + 48) / 96
}

#[allow(clippy::too_many_arguments)] // Win32 CreateWindowExW 本身就是一组窗口参数,抽象 struct 反而更绕。
unsafe fn child(parent: HWND, class: PCWSTR, text: &str, style: WINDOW_STYLE, x: i32, y: i32, w: i32, h: i32, id: usize, dpi: i32) -> HWND {
    let text = wide(text);
    let ctrl = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        class,
        PCWSTR(text.as_ptr()),
        WS_CHILD | WS_VISIBLE | style,
        scale(x, dpi),
        scale(y, dpi),
        scale(w, dpi),
        scale(h, dpi),
        Some(parent),
        Some(HMENU(id as *mut _)),
        None,
        None,
    )
    .unwrap_or_default();
    if !ctrl.is_invalid() {
        let f = UI_FONT.load(Ordering::Relaxed);
        if f != 0 {
            SendMessageW(ctrl, WM_SETFONT, Some(WPARAM(f as usize)), Some(LPARAM(0)));
        }
    }
    ctrl
}

unsafe fn combo_list(parent: HWND, id: usize, y: i32, choices: &[String], selected_idx: usize, dpi: i32) -> HWND {
    let h = child(
        parent,
        w!("COMBOBOX"),
        "",
        WINDOW_STYLE(CBS_DROPDOWNLIST as u32) | WS_VSCROLL | WS_TABSTOP,
        190,
        y,
        300,
        220,
        id,
        dpi,
    );
    for item in choices {
        let text = wide(item);
        SendMessageW(h, CB_ADDSTRING, Some(WPARAM(0)), Some(LPARAM(text.as_ptr() as isize)));
    }
    SendMessageW(h, CB_SETCURSEL, Some(WPARAM(selected_idx.min(choices.len().saturating_sub(1)))), Some(LPARAM(0)));
    h
}

unsafe fn combo_editable(parent: HWND, id: usize, y: i32, presets: &[&str], current: &str, dpi: i32) -> HWND {
    let h = child(
        parent,
        w!("COMBOBOX"),
        "",
        WINDOW_STYLE(CBS_DROPDOWN as u32) | WS_VSCROLL | WS_TABSTOP,
        190,
        y,
        300,
        220,
        id,
        dpi,
    );
    let mut seen = BTreeSet::new();
    for item in std::iter::once(current).chain(presets.iter().copied()) {
        if !item.is_empty() && seen.insert(item.to_string()) {
            let text = wide(item);
            SendMessageW(h, CB_ADDSTRING, Some(WPARAM(0)), Some(LPARAM(text.as_ptr() as isize)));
        }
    }
    let cur = wide(current);
    let _ = SetWindowTextW(h, PCWSTR(cur.as_ptr()));
    h
}

unsafe fn set_status(text: &str) {
    let h = STATUS_HWND.load(Ordering::SeqCst);
    if h != 0 {
        let text = wide(text);
        let _ = SetWindowTextW(HWND(h as *mut _), PCWSTR(text.as_ptr()));
    }
}

unsafe fn control_text(id: usize) -> String {
    let raw = match id {
        ID_FONT => FONT_HWND.load(Ordering::SeqCst),
        ID_SIZE => SIZE_HWND.load(Ordering::SeqCst),
        _ => return String::new(),
    };
    if raw == 0 {
        return String::new();
    }
    let h = HWND(raw as *mut _);
    let n = GetWindowTextLengthW(h).max(0) as usize;
    let mut buf = vec![0u16; n + 1];
    let got = GetWindowTextW(h, &mut buf).max(0) as usize;
    String::from_utf16_lossy(&buf[..got])
}

unsafe fn combo_index(id: usize) -> usize {
    let raw = match id {
        ID_SCHEMA => SCHEMA_HWND.load(Ordering::SeqCst),
        ID_PUNCT => PUNCT_HWND.load(Ordering::SeqCst),
        ID_THEME => THEME_HWND.load(Ordering::SeqCst),
        _ => return 0,
    };
    if raw == 0 {
        0
    } else {
        SendMessageW(HWND(raw as *mut _), CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0.max(0) as usize
    }
}

fn persist(path: &std::path::Path, updates: &BTreeMap<&str, String>) -> std::io::Result<()> {
    let old = std::fs::read_to_string(path).unwrap_or_default();
    let mut seen = BTreeSet::new();
    let mut lines = Vec::new();
    for line in old.lines() {
        let clean = line.trim_start_matches('\u{feff}');
        if let Some((key, _)) = clean.split_once('=') {
            let key = key.trim();
            if let Some(value) = updates.get(key) {
                if seen.insert(key.to_string()) {
                    lines.push(format!("{key} = {value}"));
                }
                continue;
            }
        }
        lines.push(clean.to_string());
    }
    for (key, value) in updates {
        if !seen.contains(*key) {
            lines.push(format!("{key} = {value}"));
        }
    }
    let mut text = lines.join("\n");
    text.push('\n');
    let parent = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    std::fs::create_dir_all(parent)?;
    let temp = path.with_extension(format!("txt.{}.tmp", std::process::id()));
    std::fs::write(&temp, text)?;

    use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH};
    let from = wide(&temp.to_string_lossy());
    let to = wide(&path.to_string_lossy());
    unsafe {
        MoveFileExW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr()), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)
            .map_err(std::io::Error::other)?;
    }
    Ok(())
}

fn call_server(make: impl FnOnce(u32) -> Request) -> Result<Response, String> {
    let name = ipc::pipe_name().map_err(|e| e.to_string())?;
    let mut client = ipc::Client::connect(&name).map_err(|e| format!("连不上 TypeInput server: {e}"))?;
    let hello = Request::Hello { version: proto::VERSION, pid: std::process::id(), exe: "typeinput-settings.exe".into() };
    let session = match client.call(&hello, Duration::from_secs(3)).map_err(|e| e.to_string())? {
        Response::HelloAck { session, .. } => session,
        r => return Err(format!("Hello 失败: {r:?}")),
    };
    client.call(&make(session), Duration::from_secs(5)).map_err(|e| e.to_string())
}

unsafe fn save_settings() {
    let state = STATE.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let Some(state) = state else { return };
    let schema_idx = combo_index(ID_SCHEMA);
    let schema = state.schemas.get(schema_idx).cloned().unwrap_or_else(|| state.config.schema.clone());
    let punct = match combo_index(ID_PUNCT) {
        1 => "ascii",
        2 => "chinese",
        _ => "auto",
    };
    let theme = match combo_index(ID_THEME) {
        1 => "light",
        2 => "dark",
        _ => "auto",
    };
    let font = control_text(ID_FONT).trim().to_string();
    let size = control_text(ID_SIZE).trim().parse::<i32>().unwrap_or(state.config.cand.size).clamp(10, 40);
    if font.is_empty() {
        set_status("字体名不能为空。");
        return;
    }
    let updates = BTreeMap::from([
        ("schema", schema.clone()),
        ("punct", punct.to_string()),
        ("cand_font", font),
        ("cand_size", size.to_string()),
        ("cand_theme", theme.to_string()),
    ]);
    if let Err(e) = persist(&state.path, &updates) {
        set_status(&format!("保存失败: {e}"));
        return;
    }
    match call_server(|session| Request::ReloadSettings { session }) {
        Ok(Response::Ok) => set_status("已保存并立即生效。"),
        Ok(r) => set_status(&format!("已保存;server 未能热加载: {r:?}。下次启动会读取新设置。")),
        Err(e) => set_status(&format!("已保存;当前 server 未连接({e})。下次启动会读取新设置。")),
    }
}

unsafe fn sync_dictionary() {
    match call_server(|session| Request::Sync { session }) {
        Ok(Response::Ok) => set_status("已请求同步词库;后台同步中,按键不受影响。"),
        Ok(r) => set_status(&format!("同步请求失败: {r:?}")),
        Err(e) => set_status(&format!("同步请求失败: {e}")),
    }
}

unsafe fn open_config() {
    let path = config_path();
    let dir = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let _ = std::fs::create_dir_all(dir);
    let _ = std::process::Command::new("explorer.exe").arg(dir).spawn();
}

unsafe fn open_rank_file() {
    let state = STATE.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let Some(state) = state else { return };
    let path = state.config.rank_path;
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if !path.exists() {
        let _ = std::fs::write(&path, "# TypeInput 候选习惯表(input\\ttext\\tscore\\tlast_ts\\tcount)\n");
    }
    let _ = std::process::Command::new("notepad.exe").arg(&path).spawn();
    set_status("已用记事本打开习惯词表;手改后重启服务生效。");
}

unsafe fn open_log_dir() {
    let state = STATE.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let Some(state) = state else { return };
    let _ = std::fs::create_dir_all(&state.config.log_dir);
    let _ = std::process::Command::new("explorer.exe").arg(&state.config.log_dir).spawn();
}

unsafe fn restart_server() {
    // 仅结束当前用户的 typeinput-server.exe,下次打字或几百毫秒内 tip 会自动重新拉起
    let user = std::env::var("USERNAME").unwrap_or_default();
    let mut cmd = std::process::Command::new("taskkill.exe");
    cmd.args(["/F", "/IM", "typeinput-server.exe"]);
    if !user.is_empty() {
        cmd.args(["/FI", &format!("USERNAME eq {user}")]);
    }
    match cmd.status() {
        Ok(_) => set_status("已结束输入法服务;下次按键会自动拉起并加载最新配置。"),
        Err(e) => set_status(&format!("重启服务失败: {e}")),
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, _lp: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            let dpi = GetDpiForWindow(hwnd).max(96) as i32;
            let font = CreateFontW(
                -scale(15, dpi),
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
                w!("Microsoft YaHei UI"),
            );
            UI_FONT.store(font.0 as isize, Ordering::Relaxed);

            let state = STATE.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap();
            let labels = [
                ("输入方案", 28),
                ("标点策略", 78),
                ("候选字体", 128),
                ("候选字号 (10–40)", 178),
                ("候选窗主题", 228),
            ];
            for (label, y) in labels {
                child(hwnd, w!("STATIC"), label, WINDOW_STYLE(0), 28, y, 155, 24, 0, dpi);
            }
            let schema_idx = state.schemas.iter().position(|s| s == &state.config.schema).unwrap_or(0);
            let sh = combo_list(hwnd, ID_SCHEMA, 24, &state.schemas, schema_idx, dpi);
            SCHEMA_HWND.store(sh.0 as isize, Ordering::SeqCst);

            let puncts = [
                "智能（中文标点，数字后半角）".to_string(),
                "始终半角（代码/地址优先）".to_string(),
                "始终中文（交由 Rime 方案）".to_string(),
            ];
            let punct_idx = match state.config.punct {
                PunctMode::Auto => 0,
                PunctMode::Ascii => 1,
                PunctMode::Chinese => 2,
            };
            let ph = combo_list(hwnd, ID_PUNCT, 74, &puncts, punct_idx, dpi);
            PUNCT_HWND.store(ph.0 as isize, Ordering::SeqCst);

            let fh = combo_editable(hwnd, ID_FONT, 124, &FONT_PRESETS, &state.config.cand.font, dpi);
            FONT_HWND.store(fh.0 as isize, Ordering::SeqCst);

            let edit_style = WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32);
            let zh = child(hwnd, w!("EDIT"), &state.config.cand.size.to_string(), edit_style, 190, 174, 90, 26, ID_SIZE, dpi);
            SIZE_HWND.store(zh.0 as isize, Ordering::SeqCst);

            let themes = ["跟随系统深浅色".to_string(), "浅色主题".to_string(), "深色主题".to_string()];
            let theme_idx = match state.config.cand.theme {
                CandTheme::Auto => 0,
                CandTheme::Light => 1,
                CandTheme::Dark => 2,
            };
            let th = combo_list(hwnd, ID_THEME, 224, &themes, theme_idx, dpi);
            THEME_HWND.store(th.0 as isize, Ordering::SeqCst);

            child(hwnd, w!("BUTTON"), "保存并立即应用", WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32), 28, 282, 165, 34, ID_APPLY, dpi);
            child(hwnd, w!("BUTTON"), "同步词库", WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32), 205, 282, 130, 34, ID_SYNC, dpi);
            child(hwnd, w!("BUTTON"), "打开配置目录", WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32), 347, 282, 143, 34, ID_OPEN, dpi);

            child(hwnd, w!("BUTTON"), "编辑习惯词表", WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32), 28, 328, 165, 32, ID_RANK, dpi);
            child(hwnd, w!("BUTTON"), "打开日志目录", WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32), 205, 328, 130, 32, ID_LOG, dpi);
            child(hwnd, w!("BUTTON"), "重启输入法服务", WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32), 347, 328, 143, 32, ID_RESTART, dpi);

            let help = "习惯排序保存在 rank.tsv（选 1 次不动，多次自然靠前，30 天半衰期）。";
            child(hwnd, w!("STATIC"), help, WINDOW_STYLE(0), 28, 378, 470, 24, 0, dpi);
            let status = child(hwnd, w!("STATIC"), "修改后点击“保存并立即应用”。", WINDOW_STYLE(0), 28, 408, 470, 44, ID_STATUS, dpi);
            STATUS_HWND.store(status.0 as isize, Ordering::SeqCst);
            LRESULT(0)
        }
        WM_COMMAND => {
            match wp.0 & 0xffff {
                ID_APPLY => save_settings(),
                ID_SYNC => sync_dictionary(),
                ID_OPEN => open_config(),
                ID_RANK => open_rank_file(),
                ID_LOG => open_log_dir(),
                ID_RESTART => restart_server(),
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            let f = UI_FONT.swap(0, Ordering::Relaxed);
            if f != 0 {
                let _ = DeleteObject(HFONT(f as *mut _).into());
            }
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, _lp),
    }
}

fn main() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        *STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(load_state());
        let instance = GetModuleHandleW(PCWSTR::null()).unwrap_or_default();
        let class = w!("TypeInputSettingsWindow");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: class,
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 {
            eprintln!("RegisterClassExW failed: {:?}", GetLastError());
            return;
        }
        // 按主屏 DPI 计算初始窗口尺寸
        let sys_dpi = windows::Win32::UI::HiDpi::GetDpiForSystem().max(96) as i32;
        let title = wide("TypeInput 设置");
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            scale(WIN_W_96, sys_dpi),
            scale(WIN_H_96, sys_dpi),
            None,
            None,
            Some(instance.into()),
            None,
        );
        let Ok(hwnd) = hwnd else {
            eprintln!("CreateWindowExW failed: {hwnd:?}, last_error={:?}", GetLastError());
            return;
        };
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if !IsDialogMessageW(hwnd, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persist_updates_managed_keys_and_keeps_user_lines() {
        let path = std::env::temp_dir().join(format!("typeinput-settings-{}.txt", std::process::id()));
        std::fs::write(&path, "# keep this comment\nschema = old\nmy_custom_key = keep\ncand_size = 18\n").unwrap();
        let updates = BTreeMap::from([
            ("schema", "wanxiang".to_string()),
            ("cand_size", "22".to_string()),
            ("punct", "ascii".to_string()),
        ]);
        persist(&path, &updates).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep this comment"));
        assert!(text.contains("my_custom_key = keep"));
        assert!(text.contains("schema = wanxiang"));
        assert!(text.contains("cand_size = 22"));
        assert!(text.contains("punct = ascii"));
        assert_eq!(text.matches("schema =").count(), 1);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn persist_strips_bom_on_first_line_without_duplicating_key() {
        let path = std::env::temp_dir().join(format!("typeinput-settings-bom-{}.txt", std::process::id()));
        std::fs::write(&path, "\u{feff}schema = old\ncand_size = 18\n").unwrap();
        let updates = BTreeMap::from([("schema", "wanxiang".to_string())]);
        persist(&path, &updates).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches("schema =").count(), 1);
        assert!(text.starts_with("schema = wanxiang\n"));
        let _ = std::fs::remove_file(path);
    }
}
