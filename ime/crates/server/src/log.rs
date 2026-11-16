//! 日志:OutputDebugString(能被 dbgview 跨账户收到)+ 用户自己的日志文件。
//! P0 的教训:日志写进某个目录后,看日志的人和写日志的账户不是同一个就读不到——所以两路都留。

use std::io::Write;
use std::sync::Mutex;

static FILE: Mutex<Option<std::fs::File>> = Mutex::new(None);

pub fn init(dir: &std::path::Path) {
    let _ = std::fs::create_dir_all(dir);
    let path = dir.join("server.log");
    // 超过 2MB 就从头写,不做复杂轮转
    let too_big = std::fs::metadata(&path).map(|m| m.len() > 2 << 20).unwrap_or(false);
    let f = std::fs::OpenOptions::new().create(true).write(true).append(!too_big).truncate(too_big).open(&path);
    if let Ok(f) = f {
        *FILE.lock().unwrap() = Some(f);
    }
}

pub fn log(msg: &str) {
    use windows::core::PCWSTR;
    use windows::Win32::System::Diagnostics::Debug::OutputDebugStringW;
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let line = format!("typeinput-server: {msg}");
    let w: Vec<u16> = line.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe { OutputDebugStringW(PCWSTR(w.as_ptr())) };
    if let Ok(mut g) = FILE.lock() {
        if let Some(f) = g.as_mut() {
            let _ = writeln!(f, "{ms} {msg}");
        }
    }
}
