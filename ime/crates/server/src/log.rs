//! 日志:OutputDebugString(能被 dbgview 跨账户收到)+ 用户自己的日志文件。
//! P0 的教训:日志写进某个目录后,看日志的人和写日志的人不是同一个账户时就读不到——所以两路都留。
//!
//! 轮转:超过 2 MB 就换 `server.log.1`(只保留一份)。检查**发生在写入过程中**(每 200 行一次),
//! 不只是启动时——server 是常驻进程,只查启动大小等于没有轮转(踩过这个坑)。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

const MAX_BYTES: u64 = 2 << 20;
/// 每写这么多行检查一次文件大小(不每行 stat,避免系统调用拖慢按键路径上的日志)。
const CHECK_EVERY: u64 = 200;

static PATH: OnceLock<PathBuf> = OnceLock::new();
static FILE: Mutex<Option<std::fs::File>> = Mutex::new(None);
static LINES: AtomicU64 = AtomicU64::new(0);

fn open_append(path: &Path) -> Option<std::fs::File> {
    std::fs::OpenOptions::new().create(true).append(true).open(path).ok()
}

pub fn init(dir: &Path) {
    let _ = std::fs::create_dir_all(dir);
    let path = dir.join("server.log");
    // 启动时先做一次轮转判断(上次运行可能留下了大文件)
    let too_big = std::fs::metadata(&path).map(|m| m.len() > MAX_BYTES).unwrap_or(false);
    if too_big {
        let _ = std::fs::rename(&path, dir.join("server.log.1"));
    }
    *FILE.lock().unwrap_or_else(|p| p.into_inner()) = open_append(&path);
    let _ = PATH.set(path);
}

pub fn log(msg: &str) {
    use windows::core::PCWSTR;
    use windows::Win32::System::Diagnostics::Debug::OutputDebugStringW;
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let line = format!("typeinput-server: {msg}");
    let w: Vec<u16> = line.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe { OutputDebugStringW(PCWSTR(w.as_ptr())) };

    let mut g = FILE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(f) = g.as_mut() {
        let _ = writeln!(f, "{ms} {msg}");
    }
    if LINES.fetch_add(1, Ordering::Relaxed) % CHECK_EVERY != CHECK_EVERY - 1 {
        return;
    }
    // 运行期轮转:先关掉旧的、改名,再开新的(改名要求没有打开的写句柄)
    let Some(path) = PATH.get() else { return };
    let too_big = g.as_ref().and_then(|f| f.metadata().ok()).map(|m| m.len() > MAX_BYTES).unwrap_or(false);
    if !too_big {
        return;
    }
    *g = None;
    rotate_file(path);
    *g = open_append(path);
}

/// 把当前日志改名成 `server.log.1`(只保留一份)。调用前必须先关掉写句柄。
fn rotate_file(path: &Path) {
    let rotated = path.with_file_name("server.log.1");
    let _ = std::fs::remove_file(&rotated);
    let _ = std::fs::rename(path, &rotated);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotate_file_keeps_one_previous_log() {
        let dir = std::env::temp_dir().join(format!("typeinput-log-rotate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("server.log");
        std::fs::write(&path, b"first").unwrap();
        rotate_file(&path);
        assert!(!path.exists());
        assert_eq!(std::fs::read(dir.join("server.log.1")).unwrap(), b"first");
        // 再转一次:只保留最近一份
        std::fs::write(&path, b"second").unwrap();
        rotate_file(&path);
        assert_eq!(std::fs::read(dir.join("server.log.1")).unwrap(), b"second");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
