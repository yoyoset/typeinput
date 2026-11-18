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
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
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

const WIN_W: i32 = 520;
const WIN_H: i32 = 470;

static SCHEMA_HWND: AtomicIsize = AtomicIsize::new(0);
static PUNCT_HWND: AtomicIsize = AtomicIsize::new(0);
static FONT_HWND: AtomicIsize = AtomicIsize::new(0);
static SIZE_HWND: AtomicIsize = AtomicIsize::new(0);
static THEME_HWND: AtomicIsize = AtomicIsize::new(0);
static STATUS_HWND: AtomicIsize = AtomicIsize::new(0);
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

#[allow(clippy::too_many_arguments)] // Win32 CreateWindowExW 本身就是一组窗口参数,抽象 struct 反而更绕。
unsafe fn child(parent: HWND, class: PCWSTR, text: &str, style: WINDOW_STYLE, x: i32, y: i32, w: i32, h: i32, id: usize) -> HWND {
    let text = wide(text);
    CreateWindowExW(
        WINDOW_EX_STYLE(0),
        class,
        PCWSTR(text.as_ptr()),
        WS_CHILD | WS_VISIBLE | style,
        x,
        y,
        w,
        h,
        Some(parent),
        Some(HMENU(id as *mut _)),
        None,
        None,
    )
    .unwrap_or_default()
}

unsafe fn combo(parent: HWND, id: usize, y: i32, choices: &[String], selected: &str) -> HWND {
    let h = child(
        parent,
        w!("COMBOBOX"),
        "",
        WINDOW_STYLE(CBS_DROPDOWNLIST as u32) | WS_VSCROLL | WS_TABSTOP,
        190,
        y,
        280,
        180,
        id,
    );
    let mut selected_idx = 0usize;
    for (i, item) in choices.iter().enumerate() {
        let text = wide(item);
        SendMessageW(h, CB_ADDSTRING, Some(WPARAM(0)), Some(LPARAM(text.as_ptr() as isize)));
        if item == selected {
            selected_idx = i;
        }
    }
    SendMessageW(h, CB_SETCURSEL, Some(WPARAM(selected_idx)), Some(LPARAM(0)));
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
        if let Some((key, _)) = line.split_once('=') {
            let key = key.trim();
            if let Some(value) = updates.get(key) {
                if seen.insert(key.to_string()) {
                    lines.push(format!("{key} = {value}"));
                }
                continue;
            }
        }
        lines.push(line.to_string());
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

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, _lp: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            let state = STATE.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap();
            let labels = [
                ("输入方案", 28),
                ("标点策略", 82),
                ("候选字体", 136),
                ("候选字号 (10–40)", 190),
                ("候选窗主题", 244),
            ];
            for (label, y) in labels {
                child(hwnd, w!("STATIC"), label, WINDOW_STYLE(0), 28, y, 155, 24, 0);
            }
            let sh = combo(hwnd, ID_SCHEMA, 24, &state.schemas, &state.config.schema);
            SCHEMA_HWND.store(sh.0 as isize, Ordering::SeqCst);
            let puncts = ["auto", "ascii", "chinese"].map(str::to_string);
            let punct_value = match state.config.punct {
                PunctMode::Auto => "auto",
                PunctMode::Ascii => "ascii",
                PunctMode::Chinese => "chinese",
            };
            let ph = combo(hwnd, ID_PUNCT, 78, &puncts, punct_value);
            PUNCT_HWND.store(ph.0 as isize, Ordering::SeqCst);
            let edit_style = WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32);
            let fh = child(hwnd, w!("EDIT"), &state.config.cand.font, edit_style, 190, 132, 280, 26, ID_FONT);
            FONT_HWND.store(fh.0 as isize, Ordering::SeqCst);
            let zh = child(hwnd, w!("EDIT"), &state.config.cand.size.to_string(), edit_style, 190, 186, 90, 26, ID_SIZE);
            SIZE_HWND.store(zh.0 as isize, Ordering::SeqCst);
            let themes = ["auto", "light", "dark"].map(str::to_string);
            let theme_value = match state.config.cand.theme {
                CandTheme::Auto => "auto",
                CandTheme::Light => "light",
                CandTheme::Dark => "dark",
            };
            let th = combo(hwnd, ID_THEME, 240, &themes, theme_value);
            THEME_HWND.store(th.0 as isize, Ordering::SeqCst);

            child(hwnd, w!("BUTTON"), "保存并立即应用", WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32), 28, 300, 170, 34, ID_APPLY);
            child(hwnd, w!("BUTTON"), "同步词库", WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32), 212, 300, 112, 34, ID_SYNC);
            child(hwnd, w!("BUTTON"), "打开配置目录", WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32), 338, 300, 132, 34, ID_OPEN);
            let help = "主题 auto 跟随 Windows;方案切换会应用到现有窗口。配置文件仍可手动编辑。";
            child(hwnd, w!("STATIC"), help, WINDOW_STYLE(0), 28, 350, 450, 26, 0);
            let status = child(hwnd, w!("STATIC"), "修改后点击“保存并立即应用”。", WINDOW_STYLE(0), 28, 378, 450, 26, ID_STATUS);
            STATUS_HWND.store(status.0 as isize, Ordering::SeqCst);
            LRESULT(0)
        }
        WM_COMMAND => {
            match wp.0 & 0xffff {
                ID_APPLY => save_settings(),
                ID_SYNC => sync_dictionary(),
                ID_OPEN => open_config(),
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, _lp),
    }
}

fn main() {
    unsafe {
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
        let title = wide("TypeInput 设置");
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            WIN_W,
            WIN_H,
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
        // 从语言栏菜单启动时用户刚做了明确点击,尽力把新窗口带到前台。
        let _ = SetForegroundWindow(hwnd);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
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
}
