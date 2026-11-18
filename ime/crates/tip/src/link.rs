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
/// 后台连接还在建立时,按键最多等它这么久(见 [`Link::ensure_key`])。切换输入法后马上打字时,
/// 连接线程通常只需要几毫秒;这点等待比"丢掉第一个字母"划算,又不会像同步连接那样卡住应用。
const FIRST_KEY_WAIT: Duration = Duration::from_millis(60);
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
            match ipc::Client::connect(name) {
                Ok(mut c) => {
                    let hello = Request::Hello { version: proto::VERSION, pid: std::process::id(), exe: exe_name().to_string() };
                    // Hello 的应答要等 server 建好引擎会话:引擎就绪后只要零点几毫秒,
                    // 但 server 刚启动、引擎还在初始化时要等到建好(最多 5 秒)。这里在后台线程,等得起。
                    match c.call(&hello, Duration::from_secs(5)) {
                        Ok(Response::HelloAck { session, version }) => {
                            ods(&format!("已连接 server session={session} 协议 v{version}"));
                            *pending.lock().unwrap_or_else(|e| e.into_inner()) = Some((c, session));
                        }
                        other => ods(&format!("Hello 失败: {other:?}")),
                    }
                }
                Err(e) => {
                    // 只有"管道不存在"才是 server 没起来。管道忙(PIPE_BUSY)已经在 ipc::Client::connect
                    // 里等过下一个实例了;访问被拒等也不该反复拉起一个新 server。
                    if e.raw_os_error() == Some(2) {
                        // ERROR_FILE_NOT_FOUND:限频拉起一次(正常情况由登录自启项启动,这里只是兜底)
                        let mut g = LAST_SPAWN.lock().unwrap_or_else(|e| e.into_inner());
                        if g.map(|t| t.elapsed() > SPAWN_EVERY).unwrap_or(true) {
                            *g = Some(Instant::now());
                            drop(g);
                            spawn_server();
                        }
                    } else {
                        ods(&format!("连接 server 失败: {e}"));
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
        let req = make(self.session);
        match self.client.as_mut()?.call(&req, timeout) {
            Ok(Response::Unknown(t)) => {
                ods(&format!("server 不认识请求类型 {t}(版本不一致?)"));
                None
            }
            Ok(Response::NoSession) => {
                // server 那边这个会话已经不存在(重启过/被清理)。必须重连换新会话,
                // 否则之后每个键都会拿不到应答、静默放行(用户看到的是"输入法突然不工作")。
                ods("server 说会话已失效,断开重连");
                self.drop_conn("会话已失效");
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
                self.drop_conn(&e.to_string());
                None
            }
        }
    }
}
