//! 优雅退出:关机 / 注销 / 关控制台时先 `RimeFinalize`(Drop),让 LevelDB 关库把最近的用户词典写入落盘。
//!
//! 两条路,因为 server 平时由 tip 拉起、没有控制台:
//!   1. 控制台事件(Ctrl+C、关控制台窗口、注销、关机)——进程自己有控制台时收到;
//!   2. 顶层候选窗收到 `WM_QUERYENDSESSION` / `WM_ENDSESSION` ——无控制台(独立进程)时的可靠路径。
//!
//! 挡不住的:任务管理器"结束任务"、`Stop-Process` 走的是 `TerminateProcess`,进程内任何代码都来不及跑。
//! 这是 Windows 的规则,不是本项目的疏漏(文档里明说)。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, TryLockError};
use std::time::{Duration, Instant};

use windows::core::BOOL;

use crate::{log, SharedCore};

static CORE: OnceLock<SharedCore> = OnceLock::new();
static DONE: AtomicBool = AtomicBool::new(false);

/// 记下 core(退出时要用它拿引擎),并注册控制台事件处理。
pub fn install(core: SharedCore) {
    let _ = CORE.set(core);
    unsafe {
        let _ = windows::Win32::System::Console::SetConsoleCtrlHandler(Some(on_console), true);
    }
}

extern "system" fn on_console(kind: u32) -> BOOL {
    request(&format!("控制台事件 {kind}"));
    BOOL(1) // 告诉系统"我已处理"
}

/// 落盘并退出。重复调用只有第一次生效(关机时会同时收到多个事件)。
pub fn request(reason: &str) {
    if DONE.swap(true, Ordering::SeqCst) {
        return;
    }
    log::log(&format!("准备退出:{reason}"));
    if let Some(core) = CORE.get() {
        // 引擎可能正在处理一个键:最多等 2 秒,不能把关机流程卡住
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match core.try_lock() {
                Ok(mut g) => {
                    let pending = g.take_ranker_flush();
                    drop(g.take_engine()); // RimeEngine 的 Drop 里 RimeFinalize
                    drop(g);
                    if let Some((path, content)) = pending {
                        let _ = crate::ranker::Ranker::write_atomic(&path, &content);
                    }
                    break;
                }
                Err(TryLockError::Poisoned(p)) => {
                    let mut g = p.into_inner();
                    let pending = g.take_ranker_flush();
                    drop(g.take_engine());
                    drop(g);
                    if let Some((path, content)) = pending {
                        let _ = crate::ranker::Ranker::write_atomic(&path, &content);
                    }
                    break;
                }
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
                Err(_) => {
                    log::log("等引擎锁超过 2 秒,直接退出(用户词典可能丢最近写入)");
                    break;
                }
            }
        }
    }
    log::log("已退出");
    unsafe { windows::Win32::System::Threading::ExitProcess(0) };
}
