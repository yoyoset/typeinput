//! 管道传输层(Windows):命名管道的命名、服务端创建、客户端连接,以及一次"请求-应答"。
//!
//! 为什么这样设计(都是 P0 实测或多账户场景推出来的):
//!  - **每个用户一条管道**:名字里带当前用户的 SID。多开游戏用多个 Windows 账户,各自的 tip 只连自己
//!    账户的 server;不同账户的 server 互不抢用户词库的锁,也不会串话。
//!  - **DACL 只给当前用户 + SYSTEM**:不放 Everyone。P0 探针为了测通道放开过 Everyone,正式版不行,
//!    否则同机别的账户能往你的输入法里塞按键、读你的候选。
//!  - **客户端用 std::fs::File 打开管道**:P0 实测 D2R 进程里这条路能用(自检:管道 OK)。
//!    读写超时靠对端:server 一端断开,File 的读写会返回错误,tip 据此降级(不吃键)。

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::io::FromRawHandle;

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER};
use windows::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
use windows::Win32::System::Pipes::{CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// 当前进程所属用户的 SID 字符串,如 `S-1-5-21-...-1001`。
pub fn current_user_sid() -> io::Result<String> {
    unsafe {
        let mut tok = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok).map_err(io::Error::other)?;
        let res = (|| {
            let mut len = 0u32;
            let _ = GetTokenInformation(tok, TokenUser, None, 0, &mut len);
            let mut buf = vec![0u8; len as usize];
            GetTokenInformation(tok, TokenUser, Some(buf.as_mut_ptr() as *mut _), len, &mut len).map_err(io::Error::other)?;
            let user = &*(buf.as_ptr() as *const TOKEN_USER);
            let mut s = PWSTR::null();
            ConvertSidToStringSidW(user.User.Sid, &mut s).map_err(io::Error::other)?;
            let out = s.to_string().map_err(io::Error::other);
            let _ = LocalFree(Some(HLOCAL(s.0 as *mut _)));
            out
        })();
        let _ = CloseHandle(tok);
        res
    }
}

pub fn pipe_name_for(sid: &str) -> String {
    format!(r"\\.\pipe\typeinput-{sid}-v{}", proto::VERSION)
}

pub fn pipe_name() -> io::Result<String> {
    Ok(pipe_name_for(&current_user_sid()?))
}

/// 管道的安全描述符:当前用户和 SYSTEM 完全控制;低完整性级别的进程允许写入
/// (保护模式的浏览器、部分沙盒进程是低完整性,不放开它们连不上)。
pub fn pipe_sddl(sid: &str) -> String {
    format!("D:(A;;GA;;;{sid})(A;;GA;;;SY)S:(ML;;NW;;;LW)")
}

/// 创建一个管道实例并等待客户端连接(阻塞)。每接受一个客户端就应再调用一次以保持有实例可连。
pub fn accept(name: &str, sddl: &str) -> io::Result<File> {
    use windows::Win32::System::Pipes::ConnectNamedPipe;
    unsafe {
        let wsddl: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
        let mut sd = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(wsddl.as_ptr()), SDDL_REVISION_1, &mut sd, None)
            .map_err(io::Error::other)?;
        let sa = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd.0, bInheritHandle: false.into() };
        let wname: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let h = CreateNamedPipeW(
            PCWSTR(wname.as_ptr()),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            Some(&sa),
        );
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        if h.is_invalid() {
            return Err(io::Error::last_os_error());
        }
        // 客户端可能在我们调用 ConnectNamedPipe 之前就已连上,此时返回 ERROR_PIPE_CONNECTED,算成功
        if let Err(e) = ConnectNamedPipe(h, None) {
            const ERROR_PIPE_CONNECTED: i32 = 535;
            if e.code().0 as u32 & 0xFFFF != ERROR_PIPE_CONNECTED as u32 {
                let _ = CloseHandle(h);
                return Err(io::Error::other(e));
            }
        }
        Ok(File::from_raw_handle(h.0))
    }
}

/// 客户端连接。服务没起来时返回 NotFound。
pub fn connect(name: &str) -> io::Result<File> {
    OpenOptions::new().read(true).write(true).open(name)
}

/// 一次请求-应答。
pub fn call(pipe: &mut File, req: &proto::Request) -> io::Result<proto::Response> {
    proto::write_frame(pipe, &proto::encode_request(req))?;
    let buf = proto::read_frame(pipe)?;
    proto::decode_response(&buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.0))
}

/// 带超时的客户端(tip 用)。
///
/// 为什么不用 std::fs::File 直接读写:tip 的调用发生在**宿主应用的按键线程**上,如果 server 卡死而我们
/// 无限期阻塞,用户的整个应用就卡住了(输入法最忌讳的事)。所以用重叠 IO + 超时 + CancelIoEx:
/// 超时后这个连接视为损坏,调用方降级(不吃键)并稍后重连。
pub struct Client {
    h: HANDLE,
    ev: HANDLE,
}

// SAFETY: 句柄只在创建它的线程(应用的 TSF 套间线程)里使用;为了放进 Mutex 需要 Send。
unsafe impl Send for Client {}

fn os_err(e: windows::core::Error) -> io::Error {
    // HRESULT_FROM_WIN32 的低 16 位就是 Win32 错误码
    io::Error::from_raw_os_error((e.code().0 as u32 & 0xFFFF) as i32)
}

impl Client {
    pub fn connect(name: &str) -> io::Result<Client> {
        use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, ERROR_PIPE_BUSY};
        use windows::Win32::Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING, SECURITY_ANONYMOUS,
            SECURITY_SQOS_PRESENT,
        };
        use windows::Win32::System::Pipes::WaitNamedPipeW;
        use windows::Win32::System::Threading::CreateEventW;
        unsafe {
            let w: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            // 管道实例正好用完(server 刚接上一个客户端、下一个实例还没建好)时,CreateFileW 返回
            // ERROR_PIPE_BUSY。这不是"server 没起来",等下一个实例就好——否则 tip 会当成故障,
            // 白等一个重连周期(切换输入法后马上打字会丢键)。
            let mut h = None;
            for attempt in 0..20 {
                // SECURITY_ANONYMOUS:不让 server 模拟我们的身份(最小权限)
                match CreateFileW(
                    PCWSTR(w.as_ptr()),
                    (GENERIC_READ | GENERIC_WRITE).0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS,
                    None,
                ) {
                    Ok(x) => {
                        h = Some(x);
                        break;
                    }
                    Err(e) => {
                        let err = os_err(e);
                        if err.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) && attempt < 19 {
                            let _ = WaitNamedPipeW(PCWSTR(w.as_ptr()), 20);
                            continue;
                        }
                        return Err(err);
                    }
                }
            }
            let h = h.ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "管道一直忙"))?;
            let ev = CreateEventW(None, true, false, PCWSTR::null()).map_err(io::Error::other)?;
            Ok(Client { h, ev })
        }
    }

    fn wait(
        &self,
        ov: &mut windows::Win32::System::IO::OVERLAPPED,
        started: io::Result<()>,
        deadline: std::time::Instant,
    ) -> io::Result<usize> {
        use windows::Win32::Foundation::{ERROR_IO_PENDING, WAIT_OBJECT_0};
        use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult};
        use windows::Win32::System::Threading::WaitForSingleObject;
        unsafe {
            if let Err(e) = started {
                if e.raw_os_error() != Some(ERROR_IO_PENDING.0 as i32) {
                    return Err(e);
                }
                let left = deadline.saturating_duration_since(std::time::Instant::now()).as_millis() as u32;
                if WaitForSingleObject(self.ev, left) != WAIT_OBJECT_0 {
                    let _ = CancelIoEx(self.h, Some(ov));
                    // 等取消完成,缓冲区才能安全释放
                    let mut n = 0u32;
                    let _ = GetOverlappedResult(self.h, ov, &mut n, true);
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "管道读写超时"));
                }
            }
            let mut n = 0u32;
            GetOverlappedResult(self.h, ov, &mut n, false).map_err(os_err)?;
            Ok(n as usize)
        }
    }

    fn write_all(&self, mut buf: &[u8], deadline: std::time::Instant) -> io::Result<()> {
        use windows::Win32::Storage::FileSystem::WriteFile;
        use windows::Win32::System::IO::OVERLAPPED;
        while !buf.is_empty() {
            let mut ov = OVERLAPPED { hEvent: self.ev, ..Default::default() };
            let r = unsafe { WriteFile(self.h, Some(buf), None, Some(&mut ov)) }.map_err(os_err);
            let n = self.wait(&mut ov, r, deadline)?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            buf = &buf[n..];
        }
        Ok(())
    }

    fn read_exact(&self, buf: &mut [u8], deadline: std::time::Instant) -> io::Result<()> {
        use windows::Win32::Storage::FileSystem::ReadFile;
        use windows::Win32::System::IO::OVERLAPPED;
        let mut got = 0;
        while got < buf.len() {
            let mut ov = OVERLAPPED { hEvent: self.ev, ..Default::default() };
            let r = unsafe { ReadFile(self.h, Some(&mut buf[got..]), None, Some(&mut ov)) }.map_err(os_err);
            let n = self.wait(&mut ov, r, deadline)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            got += n;
        }
        Ok(())
    }

    /// 一次请求-应答,整体不超过 `timeout`。任何错误之后这个 Client 都不应再使用。
    pub fn call(&mut self, req: &proto::Request, timeout: std::time::Duration) -> io::Result<proto::Response> {
        let deadline = std::time::Instant::now() + timeout;
        let payload = proto::encode_request(req);
        let mut frame = Vec::with_capacity(4 + payload.len());
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(&payload);
        self.write_all(&frame, deadline)?;
        let mut len = [0u8; 4];
        self.read_exact(&mut len, deadline)?;
        let n = u32::from_le_bytes(len) as usize;
        if n > proto::MAX_FRAME {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "应答帧过大"));
        }
        let mut body = vec![0u8; n];
        self.read_exact(&mut body, deadline)?;
        proto::decode_response(&body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.0))
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.h);
            let _ = CloseHandle(self.ev);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 超时客户端:server 收到请求却不回应时,call 必须在期限内返回错误,而不是挂死。
    #[test]
    fn client_times_out_on_silent_server() {
        use proto::Request;
        let sid = current_user_sid().unwrap();
        let name = format!("{}-silent{}", pipe_name_for(&sid), std::process::id());
        let (n2, s2) = (name.clone(), pipe_sddl(&sid));
        let server = std::thread::spawn(move || {
            let mut p = accept(&n2, &s2).unwrap();
            let _ = proto::read_frame(&mut p); // 读了请求但故意不回
            std::thread::sleep(std::time::Duration::from_millis(600));
        });
        let mut c = loop {
            match Client::connect(&name) {
                Ok(c) => break c,
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        };
        let t = std::time::Instant::now();
        let r = c.call(&Request::Clear { session: 1 }, std::time::Duration::from_millis(150));
        assert_eq!(r.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(t.elapsed() < std::time::Duration::from_millis(400), "超时太慢: {:?}", t.elapsed());
        server.join().unwrap();
    }

    #[test]
    fn client_roundtrip_with_overlapped_io() {
        use proto::{Request, Response};
        let sid = current_user_sid().unwrap();
        let name = format!("{}-ovl{}", pipe_name_for(&sid), std::process::id());
        let (n2, s2) = (name.clone(), pipe_sddl(&sid));
        let server = std::thread::spawn(move || {
            let mut p = accept(&n2, &s2).unwrap();
            for _ in 0..3 {
                let req = proto::decode_request(&proto::read_frame(&mut p).unwrap()).unwrap();
                assert!(matches!(req, Request::Clear { .. }));
                proto::write_frame(&mut p, &proto::encode_response(&Response::Ok)).unwrap();
            }
        });
        let mut c = loop {
            match Client::connect(&name) {
                Ok(c) => break c,
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        };
        for _ in 0..3 {
            assert_eq!(c.call(&Request::Clear { session: 1 }, std::time::Duration::from_secs(2)).unwrap(), Response::Ok);
        }
        server.join().unwrap();
    }

    #[test]
    fn names_and_sddl() {
        assert_eq!(pipe_name_for("S-1-5-21-1"), r"\\.\pipe\typeinput-S-1-5-21-1-v1");
        let s = pipe_sddl("S-1-5-21-1");
        assert!(s.contains("(A;;GA;;;S-1-5-21-1)"));
        assert!(!s.contains(";;;WD"), "不能放开 Everyone");
    }

    #[test]
    fn sid_looks_like_a_sid() {
        let sid = current_user_sid().unwrap();
        assert!(sid.starts_with("S-1-5-"), "{sid}");
    }

    /// 真实管道上跑一次完整的 Hello / Key 往返:服务端线程 + 客户端。
    #[test]
    fn pipe_roundtrip() {
        use proto::{Request, Response};
        let sid = current_user_sid().unwrap();
        let name = format!("{}-test{}", pipe_name_for(&sid), std::process::id());
        let sddl = pipe_sddl(&sid);
        let (n2, s2) = (name.clone(), sddl.clone());
        let server = std::thread::spawn(move || {
            let mut p = accept(&n2, &s2).unwrap();
            let req = proto::decode_request(&proto::read_frame(&mut p).unwrap()).unwrap();
            assert!(matches!(req, Request::Hello { .. }));
            proto::write_frame(&mut p, &proto::encode_response(&Response::HelloAck { version: 1, session: 5 })).unwrap();
            let req = proto::decode_request(&proto::read_frame(&mut p).unwrap()).unwrap();
            assert!(matches!(req, Request::Key { session: 5, .. }));
            proto::write_frame(&mut p, &proto::encode_response(&Response::Key { eat: true, commit: None, ui: None })).unwrap();
        });
        // 等服务端创建好管道
        let mut c = loop {
            match connect(&name) {
                Ok(c) => break c,
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        };
        let r = call(&mut c, &Request::Hello { version: 1, pid: 1, exe: "t.exe".into() }).unwrap();
        assert_eq!(r, Response::HelloAck { version: 1, session: 5 });
        let r = call(&mut c, &Request::Key { session: 5, vk: 0x41, ch: 97, mods: 0 }).unwrap();
        assert_eq!(r, Response::Key { eat: true, commit: None, ui: None });
        server.join().unwrap();
    }
}
