//! 与 server.exe 的连接:后台建立、断线重试、按键时的短暂等待。
//!
//! 单独一个模块的原因:这一层是**传输可靠性**,和 TSF 接口、文本编辑、候选呈现无关。
//! 它的行为都能独立说明白:
//!   - 连接(含 Hello)在后台线程里做,按键线程绝不做慢操作;
//!   - 但"切换输入法/切应用后马上打字"时,后台连接晚几毫秒就会把第一个字母放行成英文(用户实测),
//!     所以 Activate 时等 `FIRST_KEY_WAIT`,按键时如果正在连接也等这么久(只在"正在连接"时等);
//!   - 断线 100ms 就重试(不是 1 秒);管道实例暂时用完由 `ipc::Client::connect` 里等下一个实例;
//!   - 只有"管道不存在"才拉起 server;server 没起来时按键照常放行,不会卡住应用。

use std::sync::atomic::Ordering::SeqCst;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use proto::{Request, Response};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::CloseHandle;

use crate::{exe_name, module_dir, ods};

/// 连接断开后多久再试。切换输入法/切应用很频繁,1 秒的退避会让切换后的头几个键都放行成原始字母。
const RECONNECT_EVERY: Duration = Duration::from_millis(100);
/// 首键最多等多久:连接可能需要拉起 server,而 Hello 还要创建万象会话(实测 0.5~0.9s)。
/// 只在正在连接/引擎明确未就绪时等待;平时已连接的按键不受影响。
const FIRST_KEY_WAIT: Duration = Duration::from_secs(2);
/// 进程内限频拉起 server(多个线程各有一份 Link,拉起次数要全进程共享)。
const SPAWN_EVERY: Duration = Duration::from_secs(10);
static LAST_SPAWN: Mutex<Option<Instant>> = Mutex::new(None);

pub struct Link {
    client: Option<ipc::Client>,
    session: u32,
    next_try: Instant,
    /// 后台线程连好后放在这里,按键线程下次 `ensure` 时领走。
    pending: Arc<Mutex<Option<(ipc::Client, u32)>>>,
    connecting: Arc<std::sync::atomic::AtomicBool>,
}

fn pipe_name() -> Option<&'static str> {
    static NAME: OnceLock<Option<String>> = OnceLock::new();
    NAME.get_or_init(|| ipc::pipe_name().ok()).as_deref()
}

fn spawn_server() {
    use windows::Win32::System::Threading::*;
    let Some(dir) = module_dir() else { return };
    let exe = dir.join("typeinput-server.exe");
    if !exe.exists() {
        ods(&format!("找不到 server: {}", exe.display()));
        return;
    }
    let wexe: Vec<u16> = exe.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
    let mut cmd: Vec<u16> = format!("\"{}\"", exe.display()).encode_utf16().chain(std::iter::once(0)).collect();
    let wdir: Vec<u16> = dir.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
    let si = STARTUPINFOW { cb: std::mem::size_of::<STARTUPINFOW>() as u32, ..Default::default() };
    let mut pi = PROCESS_INFORMATION::default();
    let r = unsafe {
        CreateProcessW(
            PCWSTR(wexe.as_ptr()),
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW | DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP,
            None,
            PCWSTR(wdir.as_ptr()),
            &si,
            &mut pi,
        )
    };
    match r {
        Ok(_) => unsafe {
            let _ = CloseHandle(pi.hProcess);
            let _ = CloseHandle(pi.hThread);
            ods("已尝试拉起 server");
        },
        Err(e) => ods(&format!("拉起 server 失败 {e}")),
    }
}

impl Link {
    pub fn new() -> Link {
        Link {
            client: None,
            session: 0,
            next_try: Instant::now(),
            pending: Arc::new(Mutex::new(None)),
            connecting: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    pub fn is_connected(&self) -> bool {
        self.client.is_some()
    }

    fn drop_conn(&mut self, why: &str) {
        if self.client.take().is_some() {
            ods(&format!("与 server 的连接断开: {why}"));
        }
        self.session = 0;
        self.next_try = Instant::now() + RECONNECT_EVERY;
    }

    /// 管道已经断开/会话不存在时,当前按键尚未被处理,可以安全重发;超时不在这里,
    /// 因为 server 可能已处理按键、只是应答晚到,重试会重复输入。
    fn retry_disconnected_key(&mut self, req: &mut Request, retried: &mut bool) -> bool {
        if *retried {
            return false;
        }
        *retried = true;
        if !self.ensure_key() {
            return false;
        }
        set_request_session(req, self.session);
        true
    }

    /// 连接可用返回 true;否则(必要时)在后台发起连接并返回 false,**绝不阻塞按键线程**。
    pub fn ensure(&mut self) -> bool {
        if self.client.is_some() {
            return true;
        }
        if let Some((c, s)) = self.pending.lock().unwrap_or_else(|e| e.into_inner()).take() {
            self.client = Some(c);
            self.session = s;
            return true;
        }
        if self.connecting.load(SeqCst) || Instant::now() < self.next_try {
            return false;
        }
        self.next_try = Instant::now() + RECONNECT_EVERY;
        let Some(name) = pipe_name() else { return false };
        self.connecting.store(true, SeqCst);
        let (pending, connecting) = (self.pending.clone(), self.connecting.clone());
        let r = std::thread::Builder::new().name("typeinput-connect".into()).spawn(move || {
            // 第一次没管道时会拉起 server。不能立刻把 connecting 清掉:否则当前首键放行,
            // 下一键才重试连接,正是"先漏一个 y,再出现候选"的竞态。
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut launched = false;
            loop {
                match ipc::Client::connect(name) {
                    Ok(mut c) => {
                        let hello = Request::Hello { version: proto::VERSION, pid: std::process::id(), exe: exe_name().to_string() };
                        // Hello 的应答要等 server 建好引擎会话;这里在后台线程,等待不会卡住应用。
                        match c.call(&hello, Duration::from_secs(5)) {
                            Ok(Response::HelloAck { session, version }) => {
                                ods(&format!("已连接 server session={session} 协议 v{version}"));
                                *pending.lock().unwrap_or_else(|e| e.into_inner()) = Some((c, session));
                            }
                            other => ods(&format!("Hello 失败: {other:?}")),
                        }
                        break;
                    }
                    Err(e) if e.raw_os_error() == Some(2) && Instant::now() < deadline => {
                        if !launched {
                            // 只有"管道不存在"才拉起;管道忙已在 Client::connect 内等过,
                            // 访问被拒等也不该反复拉起 server。
                            let mut g = LAST_SPAWN.lock().unwrap_or_else(|p| p.into_inner());
                            if g.map(|t| t.elapsed() > SPAWN_EVERY).unwrap_or(true) {
                                *g = Some(Instant::now());
                                drop(g);
                                spawn_server();
                            }
                            launched = true;
                        }
                        // server 建管道需要一点时间。保持 connecting=true,让首键等待期间持续重试。
                        std::thread::sleep(Duration::from_millis(40));
                    }
                    Err(e) => {
                        ods(&format!("连接 server 失败: {e}"));
                        break;
                    }
                }
            }
            connecting.store(false, SeqCst);
        });
        if r.is_err() {
            self.connecting.store(false, SeqCst);
        }
        false
    }

    /// 按键路径用:连接正在后台建立时,给这个键一个很短的等待窗口(最多 `FIRST_KEY_WAIT`)。
    ///
    /// 为什么需要:切换输入法/切应用后马上打字时,后台的 connect+Hello 通常只要几毫秒,但它一旦慢一点
    /// (server 正在初始化、纠错线程正占着引擎锁),这个键就会被放行成原始字母——用户看到的就是
    /// "切进来打的第一个字母是英文"。这里只等"正在连接"的情况;server 没起来(连接线程已经退出)时
    /// 立刻返回,不在按键上白等。
    pub fn ensure_key(&mut self) -> bool {
        if self.ensure() {
            return true;
        }
        if !self.connecting.load(SeqCst) {
            return false;
        }
        let deadline = Instant::now() + FIRST_KEY_WAIT;
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
            if self.ensure() {
                return true;
            }
            // 连接线程已明确失败(非"server 正在启动"的重试阶段):别让每次按键都白等 2 秒。
            if !self.connecting.load(SeqCst) {
                break;
            }
        }
        self.ensure()
    }

    /// 普通请求(状态刷新、位置上报等):连接没建好就放弃,不等。
    pub fn call(&mut self, make: impl FnOnce(u32) -> Request, timeout: Duration) -> Option<Response> {
        self.call_inner(make, timeout, false)
    }

    /// 按键用的 call:连接还没建立时短暂等它一下(见 [`Link::ensure_key`])。
    pub fn call_for_key(&mut self, make: impl FnOnce(u32) -> Request, timeout: Duration) -> Option<Response> {
        self.call_inner(make, timeout, true)
    }

    fn call_inner(&mut self, make: impl FnOnce(u32) -> Request, timeout: Duration, wait_connect: bool) -> Option<Response> {
        let ready = if wait_connect { self.ensure_key() } else { self.ensure() };
        if !ready {
            return None;
        }
        let mut req = make(self.session);
        let retry_deadline = wait_connect.then(|| Instant::now() + FIRST_KEY_WAIT);
        let mut retried_disconnect = false;
        loop {
            let response = self.client.as_mut()?.call(&req, timeout);
            if matches!(response, Ok(Response::NotReady)) {
                if retry_deadline.is_some_and(|d| Instant::now() < d) {
                    // server 明确说这个键还没交给引擎,可以安全重试同一个按键(不是重复处理)。
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                ods("server 引擎 2 秒内未就绪,首键放行");
                return None;
            }
            return match response {
                Ok(Response::Unknown(t)) => {
                    ods(&format!("server 不认识请求类型 {t}(版本不一致?)"));
                    None
                }
                Ok(Response::NoSession) => {
                    // server 那边这个会话已经不存在(重启过/被清理)。必须重连换新会话,
                    // 否则之后每个键都会拿不到应答、静默放行(用户看到的是"输入法突然不工作")。
                    ods("server 说会话已失效,断开重连");
                    self.drop_conn("会话已失效");
                    if wait_connect && self.retry_disconnected_key(&mut req, &mut retried_disconnect) {
                        continue;
                    }
                    None
                }
                Ok(Response::Err(msg)) => {
                    // 老版 server 没有 NoSession,只会回 Err("未知会话"):按同一件事处理。
                    ods(&format!("server 报错: {msg}"));
                    if msg.contains("未知会话") {
                        self.drop_conn("会话已失效(老协议)");
                    }
                    None
                }
                Ok(r) => Some(r),
                Err(e) => {
                    let retryable = wait_connect && is_disconnected(&e);
                    self.drop_conn(&e.to_string());
                    if retryable && self.retry_disconnected_key(&mut req, &mut retried_disconnect) {
                        continue;
                    }
                    None
                }
            }
        }
    }
}

fn set_request_session(req: &mut Request, session: u32) {
    match req {
        Request::Hello { .. } => {}
        Request::Key { session: s, .. }
        | Request::Focus { session: s, .. }
        | Request::Clear { session: s }
        | Request::Select { session: s, .. }
        | Request::Pos { session: s, .. }
        | Request::Bye { session: s }
        | Request::Poll { session: s }
        | Request::GetStatus { session: s }
        | Request::Toggle { session: s, .. }
        | Request::Sync { session: s }
        | Request::ReloadSettings { session: s } => *s = session,
    }
}

fn is_disconnected(e: &std::io::Error) -> bool {
    if matches!(
        e.kind(),
        std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::NotConnected
            | std::io::ErrorKind::NotFound
    ) {
        return true;
    }
    // Windows: ERROR_BROKEN_PIPE=109, ERROR_NO_DATA=232, ERROR_PIPE_NOT_CONNECTED=233.
    matches!(e.raw_os_error(), Some(109 | 232 | 233))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_retargets_the_unprocessed_key_to_new_session() {
        let mut req = Request::Key { session: 3, vk: 0x59, ch: 'y' as u32, mods: 0 };
        set_request_session(&mut req, 19);
        assert_eq!(req, Request::Key { session: 19, vk: 0x59, ch: 'y' as u32, mods: 0 });
    }

    #[test]
    fn retry_only_definite_disconnects_not_timeouts() {
        assert!(is_disconnected(&std::io::Error::from(std::io::ErrorKind::BrokenPipe)));
        assert!(is_disconnected(&std::io::Error::from(std::io::ErrorKind::UnexpectedEof)));
        assert!(!is_disconnected(&std::io::Error::from(std::io::ErrorKind::TimedOut)));
    }
}
