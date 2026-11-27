//! 异步日志:有界队列 + 后台写线程,按键与请求路径绝不做文件 IO 或阻塞在调试缓冲上。
//!
//! 实测教训:Windows 下若存在挂起未消费的调试监听器,`OutputDebugStringW` 会同步阻塞整整 10 秒。
//! 因此:
//!   - 所有写盘和 `OutputDebugStringW` 都在后台 `log-writer` 线程执行,队列满(256 条)时丢弃新日志而不卡键;
//!   - release 构建默认只写日志文件,排查跨账户问题时设 `TYPEINPUT_ODS=1` 再开启 `OutputDebugStringW`
//!     (debug 构建默认开启)。
//!   - 运行期轮转:每写 200 行检查一次大小,超过 2 MB 轮转为 `server.log.1`(只保留一份)。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, SyncSender};
use std::sync::OnceLock;

const MAX_BYTES: u64 = 2 << 20;
const CHECK_EVERY: u64 = 200;
const QUEUE_CAP: usize = 256;

static TX: OnceLock<SyncSender<String>> = OnceLock::new();

fn open_append(path: &Path) -> Option<std::fs::File> {
    std::fs::OpenOptions::new().create(true).append(true).open(path).ok()
}

fn ods_enabled() -> bool {
    if cfg!(debug_assertions) {
        return true;
    }
    std::env::var("TYPEINPUT_ODS").map(|v| !matches!(v.as_str(), "" | "0" | "false" | "off")).unwrap_or(false)
}

fn emit_ods(msg: &str) {
    use windows::core::PCWSTR;
    use windows::Win32::System::Diagnostics::Debug::OutputDebugStringW;
    let line = format!("typeinput-server: {msg}");
    let w: Vec<u16> = line.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe { OutputDebugStringW(PCWSTR(w.as_ptr())) };
}

pub fn init(dir: &Path) {
    let _ = std::fs::create_dir_all(dir);
    let path = dir.join("server.log");
    if std::fs::metadata(&path).map(|m| m.len() > MAX_BYTES).unwrap_or(false) {
        rotate_file(&path);
    }
    let (tx, rx) = mpsc::sync_channel::<String>(QUEUE_CAP);
    if TX.set(tx).is_err() {
        return;
    }
    let ods = ods_enabled();
    let _ = std::thread::Builder::new().name("log-writer".into()).spawn(move || {
        writer_loop(path, rx, ods);
    });
}

fn writer_loop(path: PathBuf, rx: mpsc::Receiver<String>, ods: bool) {
    let mut file = open_append(&path);
    let mut lines: u64 = 0;
    while let Ok(msg) = rx.recv() {
        if ods {
            emit_ods(&msg);
        }
        let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        if let Some(f) = file.as_mut() {
            let _ = writeln!(f, "{ms} {msg}");
        }
        lines += 1;
        if lines.is_multiple_of(CHECK_EVERY) {
            let too_big = file.as_ref().and_then(|f| f.metadata().ok()).map(|m| m.len() > MAX_BYTES).unwrap_or(false);
            if too_big {
                drop(file.take());
                rotate_file(&path);
                file = open_append(&path);
            }
        }
    }
}

pub fn log(msg: &str) {
    if let Some(tx) = TX.get() {
        // 队列满直接丢弃,绝不阻塞按键路径
        let _ = tx.try_send(msg.to_string());
    } else if ods_enabled() {
        emit_ods(msg);
    }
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
        std::fs::write(&path, b"second").unwrap();
        rotate_file(&path);
        assert_eq!(std::fs::read(dir.join("server.log.1")).unwrap(), b"second");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn writer_loop_flushes_messages_asynchronously() {
        let dir = std::env::temp_dir().join(format!("typeinput-log-async-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("server.log");
        let (tx, rx) = mpsc::sync_channel(8);
        let p2 = path.clone();
        let h = std::thread::spawn(move || writer_loop(p2, rx, false));
        tx.send("hello async log".into()).unwrap();
        drop(tx);
        h.join().unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("hello async log"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
