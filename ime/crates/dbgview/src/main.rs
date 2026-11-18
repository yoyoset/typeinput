//! 最小调试收集器:
//!  - OutputDebugString(DebugView 的替代):读 DBWIN_BUFFER,只打印含过滤词的行
//!  - 命名管道服务端 \\.\pipe\typeinput_probe(权限放开到 Everyone + Low 完整性)
//!  - 本地 TCP 127.0.0.1:47123
//!
//! 用途:D2R 里文件写入全部失败,探针用这几条通道上报,同时实测它们在 D2R 里能不能用。
//! 用法: dbgview [过滤词,默认 typeinput] [秒数,默认一直运行]

use std::io::Read;

use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Globalization::{MultiByteToWideChar, CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS};
use windows::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{ReadFile, PIPE_ACCESS_INBOUND};
use windows::Win32::System::Memory::*;
use windows::Win32::System::Pipes::*;
use windows::Win32::System::Threading::*;

fn pipe_server(start: std::time::Instant) {
    unsafe {
        let mut psd = PSECURITY_DESCRIPTOR::default();
        // Everyone 全权限 + Low 完整性标签:真实输入法服务端也得这样,否则低权限/沙盒应用连不上
        let _ = ConvertStringSecurityDescriptorToSecurityDescriptorW(
            w!("D:(A;;GA;;;WD)S:(ML;;NW;;;LW)"),
            SDDL_REVISION_1,
            &mut psd,
            None,
        );
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: psd.0,
            bInheritHandle: false.into(),
        };
        loop {
            let h = CreateNamedPipeW(
                w!(r"\\.\pipe\typeinput_probe"),
                PIPE_ACCESS_INBOUND,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                PIPE_UNLIMITED_INSTANCES,
                4096,
                4096,
                0,
                Some(&sa),
            );
            if h.is_invalid() {
                eprintln!("CreateNamedPipeW 失败: {:?}", Error::from_thread());
                return;
            }
            let _ = ConnectNamedPipe(h, None); // 客户端先到时返回 ERROR_PIPE_CONNECTED,同样当作已连接
            let mut buf = [0u8; 2048];
            let mut n = 0u32;
            while ReadFile(h, Some(&mut buf), Some(&mut n), None).is_ok() && n > 0 {
                println!(
                    "[{:>9.3}s] [PIPE] {}",
                    start.elapsed().as_secs_f64(),
                    String::from_utf8_lossy(&buf[..n as usize]).trim_end()
                );
            }
            let _ = DisconnectNamedPipe(h);
            let _ = CloseHandle(h);
        }
    }
}

fn tcp_server(start: std::time::Instant) {
    let Ok(l) = std::net::TcpListener::bind("127.0.0.1:47123") else {
        eprintln!("TCP 47123 绑定失败");
        return;
    };
    for s in l.incoming().flatten() {
        let mut s = s;
        let mut buf = [0u8; 2048];
        if let Ok(n) = s.read(&mut buf) {
            println!(
                "[{:>9.3}s] [TCP ] {}",
                start.elapsed().as_secs_f64(),
                String::from_utf8_lossy(&buf[..n]).trim_end()
            );
        }
    }
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let filter = args.get(1).cloned().unwrap_or_else(|| "typeinput".into());
    let secs: Option<u64> = args.get(2).and_then(|s| s.parse().ok());
    let started = std::time::Instant::now();
    std::thread::spawn(move || pipe_server(started));
    std::thread::spawn(move || tcp_server(started));
    unsafe {
        let buf_ready = CreateEventW(None, false, false, w!("DBWIN_BUFFER_READY"))?;
        let data_ready = CreateEventW(None, false, false, w!("DBWIN_DATA_READY"))?;
        let map = CreateFileMappingW(INVALID_HANDLE_VALUE, None, PAGE_READWRITE, 0, 4096, w!("DBWIN_BUFFER"))?;
        let view = MapViewOfFile(map, FILE_MAP_READ, 0, 0, 4096);
        if view.Value.is_null() {
            return Err(Error::from_thread());
        }
        let base = view.Value as *const u8;
        eprintln!("dbgview 已就绪,过滤词={filter:?};同时监听管道与 TCP 47123");
        loop {
            if let Some(s) = secs {
                if started.elapsed().as_secs() >= s {
                    break;
                }
            }
            let _ = SetEvent(buf_ready);
            if WaitForSingleObject(data_ready, 500) != WAIT_OBJECT_0 {
                continue;
            }
            let pid = *(base as *const u32);
            let bytes = std::slice::from_raw_parts(base.add(4), 4092);
            let n = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
            let mut wide = vec![0u16; n + 1];
            let m = MultiByteToWideChar(CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), &bytes[..n], Some(&mut wide)) as usize;
            let text = String::from_utf16_lossy(&wide[..m]);
            if text.contains(&filter) {
                println!("[{:>9.3}s] (来源pid {pid}) {}", started.elapsed().as_secs_f64(), text.trim_end());
            }
        }
    }
    Ok(())
}
