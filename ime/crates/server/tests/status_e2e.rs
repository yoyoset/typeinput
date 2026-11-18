//! 端到端:中/英、简/繁状态的读取和切换(真实 server + 真实 librime + 万象)。
//! 需要 TYPEINPUT_E2E_WANXIANG_DIR(同 typo_e2e);没设置就跳过。
//!
//! 验证的是语言栏图标依赖的契约:Toggle 之后 Status 变了,而且引擎的实际行为也跟着变
//! (繁体开关后候选变成繁体字;英文模式下字母键不被吃掉)。

use std::process::{Child, Command};
use std::time::{Duration, Instant};

mod common;

use proto::{Request, Response, Status, TOGGLE_ASCII, TOGGLE_TRADITIONAL};

struct Guard(Child);
impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

fn call(p: &mut ipc::Client, r: &Request) -> Response {
    p.call(r, Duration::from_secs(5)).unwrap()
}

fn key(session: u32, ch: char) -> Request {
    Request::Key { session, vk: ch.to_ascii_uppercase() as u32, ch: ch as u32, mods: 0 }
}

fn status(p: &mut ipc::Client, session: u32) -> Status {
    match call(p, &Request::GetStatus { session }) {
        Response::Status(s) => s,
        r => panic!("{r:?}"),
    }
}

fn toggle(p: &mut ipc::Client, session: u32, what: u8) -> Status {
    match call(p, &Request::Toggle { session, what }) {
        Response::Status(s) => s,
        r => panic!("{r:?}"),
    }
}

/// 打一串字母,返回首选候选(没有组词返回 None),并清空。
fn first_candidate(p: &mut ipc::Client, session: u32, text: &str) -> Option<String> {
    call(p, &Request::Clear { session });
    let mut last = None;
    for ch in text.chars() {
        last = Some(call(p, &key(session, ch)));
    }
    let top = match last {
        Some(Response::Key { ui: Some(u), .. }) => u.cands.first().map(|c| c.text.clone()),
        _ => None,
    };
    call(p, &Request::Clear { session });
    top
}

#[test]
fn status_and_toggles_on_real_wanxiang() {
    let Some(dir) = common::wanxiang_dir() else { return };
    let instance = format!("-st{}", std::process::id());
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
    let session = match pipe.call(&Request::Hello { version: proto::VERSION, pid: 1, exe: "st_e2e.exe".into() }, Duration::from_secs(60)).unwrap() {
        Response::HelloAck { session, .. } => session,
        r => panic!("{r:?}"),
    };
    let t1 = Instant::now();
    loop {
        if let Response::Key { eat: true, .. } = call(&mut pipe, &key(session, 'n')) {
            break;
        }
        assert!(t1.elapsed() < Duration::from_secs(120), "引擎没就绪");
        std::thread::sleep(Duration::from_millis(200));
    }
    call(&mut pipe, &Request::Clear { session });

    // 默认:中文、简体
    let st0 = status(&mut pipe, session);
    eprintln!("  初始状态 {st0:?}");
    assert_eq!(st0, Status { ascii: false, traditional: false });
    assert_eq!(first_candidate(&mut pipe, session, "guojia").as_deref(), Some("国家"));

    // 繁体:状态变了,候选也真的变成繁体字
    let st = toggle(&mut pipe, session, TOGGLE_TRADITIONAL);
    assert_eq!(st, Status { ascii: false, traditional: true });
    assert_eq!(first_candidate(&mut pipe, session, "guojia").as_deref(), Some("國家"), "开了繁体,候选应是繁体字");
    // 回到简体
    assert_eq!(toggle(&mut pipe, session, TOGGLE_TRADITIONAL), Status { ascii: false, traditional: false });
    assert_eq!(first_candidate(&mut pipe, session, "guojia").as_deref(), Some("国家"));

    // 英文模式:字母键不被引擎吃掉(交还给应用直接输入)
    assert_eq!(toggle(&mut pipe, session, TOGGLE_ASCII), Status { ascii: true, traditional: false });
    match call(&mut pipe, &key(session, 'a')) {
        Response::Key { eat, ui, .. } => assert!(!eat && ui.is_none(), "英文模式下字母键不该被吃掉"),
        r => panic!("{r:?}"),
    }
    assert_eq!(toggle(&mut pipe, session, TOGGLE_ASCII), Status { ascii: false, traditional: false });
    assert!(first_candidate(&mut pipe, session, "nihao").is_some(), "切回中文后又能组词");
}
