//! 回归:退格必须永远能删掉已上屏的字。
//!
//! 现象(用户实测):快速打字时,把预编辑退格删光之后,再按退格想删已经上屏的字,删不掉,而且一直删不掉;
//! 标点更容易触发(数字后面按 `.` 会开一个只有 `.` 的组词段,见 punct_e2e.rs)。
//! 根因有两层:
//!   1. 万象 super_processor.lua 的 handle_backspace 在"前一次退格时输入长度为 1、这一次为 0"时吞掉退格,
//!      并靠退格的**抬起**事件复位;抬起事件一丢,之后每个退格都被吞。
//!   2. 旧 tip 从不送抬起事件(OnTestKeyUp 恒返回 FALSE),所以 OnKeyUp 从没被调用过。
//!
//! 现在的两层保证:
//!   - tip 送退格的抬起事件(下面 B 段);
//!   - server 在"引擎里没有输入"时根本不把退格交给引擎,直接放行给应用(下面 A 段)。
//!     输入为空时退格本来就没有属于输入法的工作,不依赖引擎的内部状态最稳。
//!
//! 需要环境变量 TYPEINPUT_E2E_WANXIANG_DIR(同 typo_e2e);没设置就跳过。

use std::process::{Child, Command};
use std::time::{Duration, Instant};

mod common;

use proto::{Request, Response, MOD_RELEASE};

struct Guard(Child);
impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

fn call(p: &mut ipc::Client, r: &Request) -> Response {
    p.call(r, Duration::from_secs(5)).unwrap()
}

fn letter(session: u32, ch: char) -> Request {
    Request::Key { session, vk: ch.to_ascii_uppercase() as u32, ch: ch as u32, mods: 0 }
}

fn bs(session: u32, release: bool) -> Request {
    Request::Key { session, vk: 0x08, ch: 8, mods: if release { MOD_RELEASE } else { 0 } }
}

fn eat_of(r: &Response) -> bool {
    match r {
        Response::Key { eat, .. } => *eat,
        r => panic!("{r:?}"),
    }
}

#[test]
fn backspace_release_resets_the_backspace_limit() {
    let Some(dir) = common::wanxiang_dir() else { return };
    let instance = format!("-bs{}", std::process::id());
    let child = Command::new(env!("CARGO_BIN_EXE_typeinput-server"))
        .env("TYPEINPUT_INSTANCE", &instance)
        .env("TYPEINPUT_USER_DIR", &dir)
        .env("TYPEINPUT_SCHEMA", "wanxiang")
        .spawn()
        .expect("启动 server");
    let _g = Guard(child);
    let sid = ipc::current_user_sid().unwrap();
    let name = ipc::pipe_name_for(&format!("{sid}{instance}"));
    let t0 = Instant::now();
    let mut pipe = loop {
        match ipc::Client::connect(&name) {
            Ok(p) => break p,
            Err(_) if t0.elapsed() < Duration::from_secs(60) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => panic!("连不上 server: {e}"),
        }
    };
    let session = match pipe.call(&Request::Hello { version: proto::VERSION, pid: 1, exe: "bs_e2e.exe".into() }, Duration::from_secs(60)).unwrap() {
        Response::HelloAck { session, .. } => session,
        r => panic!("{r:?}"),
    };
    let t1 = Instant::now();
    while !eat_of(&call(&mut pipe, &letter(session, 'n'))) {
        assert!(t1.elapsed() < Duration::from_secs(120), "引擎没就绪");
        std::thread::sleep(Duration::from_millis(200));
    }
    call(&mut pipe, &Request::Clear { session });

    // A. 不送抬起:server 自己保证"输入为空时的退格"不被吞(不依赖引擎的退格限制状态,
    //    也不要求抬起事件一定送到——个别应用/远程桌面里会丢)。
    call(&mut pipe, &letter(session, 'a'));
    assert!(eat_of(&call(&mut pipe, &bs(session, false))), "预编辑里有字母时退格应被引擎处理");
    let swallowed = eat_of(&call(&mut pipe, &bs(session, false)));
    eprintln!("  不送抬起: 输入为空时的第二个退格 eat={swallowed}");
    assert!(!swallowed, "没有抬起事件时,输入为空后的退格仍被吞了——已上屏的字会删不掉");
    call(&mut pipe, &Request::Clear { session });

    // B. 送抬起(新 tip 的行为):输入为空时的退格必须不被吃掉
    for round in 0..5 {
        call(&mut pipe, &letter(session, 'a'));
        assert!(eat_of(&call(&mut pipe, &bs(session, false))), "第 {round} 轮:预编辑里有字母时退格应被引擎处理");
        call(&mut pipe, &bs(session, true)); // 抬起
        let eaten = eat_of(&call(&mut pipe, &bs(session, false)));
        assert!(!eaten, "第 {round} 轮:送了退格抬起之后,输入为空时的退格仍被吞了——已上屏的字会删不掉");
        call(&mut pipe, &bs(session, true));
    }
}
