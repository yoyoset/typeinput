//! 端到端:真实 server 进程 + 真实管道 + 真实 librime(沿用 engine 集成测试部署好的用户目录)。
//! 没装小狼毫时跳过。首次运行要部署(~19s),之后复用。

use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use proto::{Request, Response};

const WEASEL: &str = r"C:\Program Files\Rime\weasel-0.17.4";

struct Guard(Child);
impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

fn key(session: u32, ch: char) -> Request {
    let vk = if ch == ' ' { 0x20 } else { ch.to_ascii_uppercase() as u32 };
    Request::Key { session, vk, ch: ch as u32, mods: 0 }
}

#[test]
fn type_nihao_through_real_server() {
    if !PathBuf::from(WEASEL).join("rime.dll").exists() {
        if std::env::var_os("TYPEINPUT_REQUIRE_E2E").is_some() {
            panic!("TYPEINPUT_REQUIRE_E2E=1 but Weasel is not installed");
        }
        eprintln!("skip: Weasel not installed");
        return;
    }
    let user = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("rime_user_e2e");
    let state = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("state_e2e_{}.txt", std::process::id()));
    let rank = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("rank_e2e_{}.tsv", std::process::id()));
    let _ = std::fs::remove_file(&state);
    let _ = std::fs::remove_file(&rank);
    let instance = format!("-e2e{}", std::process::id());
    let child = Command::new(env!("CARGO_BIN_EXE_typeinput-server"))
        .env("TYPEINPUT_INSTANCE", &instance)
        .env("TYPEINPUT_USER_DIR", &user)
        .env("TYPEINPUT_SCHEMA", "luna_pinyin_simp")
        .env("TYPEINPUT_STATE_FILE", &state)
        .env("TYPEINPUT_RANK_FILE", &rank)
        .spawn()
        .expect("启动 server");
    let _g = Guard(child);

    let sid = ipc::current_user_sid().unwrap();
    let name = ipc::pipe_name_for(&format!("{sid}{instance}"));
    let t0 = Instant::now();
    let mut pipe = loop {
        match ipc::connect(&name) {
            Ok(p) => break p,
            Err(_) if t0.elapsed() < Duration::from_secs(10) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => panic!("连不上 server 管道 {name}: {e}"),
        }
    };
    let session = match ipc::call(&mut pipe, &Request::Hello { version: proto::VERSION, pid: std::process::id(), exe: "e2e.exe".into() }).unwrap() {
        Response::HelloAck { session, version } => {
            assert_eq!(version, proto::VERSION);
            session
        }
        r => panic!("{r:?}"),
    };

    // 引擎在后台部署:没就绪时键应放行(eat=false)。等到它第一次吃键为止(首次部署最多 ~30s)。
    let t1 = Instant::now();
    let mut passed_through = 0;
    loop {
        match ipc::call(&mut pipe, &key(session, 'n')).unwrap() {
            Response::Key { eat: true, .. } => break,
            Response::Key { eat: false, .. } => passed_through += 1,
            Response::NotReady => std::thread::sleep(Duration::from_millis(20)),
            r => panic!("{r:?}"),
        }
        assert!(t1.elapsed() < Duration::from_secs(90), "引擎 90s 内没就绪");
        std::thread::sleep(Duration::from_millis(200));
    }
    eprintln!("引擎就绪用时 {:?},期间放行了 {passed_through} 个键", t1.elapsed());

    // 已经输入了一个 n;继续 ihao
    let mut last = None;
    for ch in "ihao".chars() {
        let t = Instant::now();
        last = Some(ipc::call(&mut pipe, &key(session, ch)).unwrap());
        eprintln!("键 {ch} 往返 {:?}", t.elapsed());
    }
    let Some(Response::Key { eat: true, commit: None, ui: Some(ui) }) = last else { panic!("{last:?}") };
    assert_eq!(ui.cands[0].text, "你好");
    assert!(ui.preedit.contains("ni hao"), "{:?}", ui.preedit);

    // 空格上屏
    let r = ipc::call(&mut pipe, &key(session, ' ')).unwrap();
    assert_eq!(r, Response::Key { eat: true, commit: Some("你好".into()), ui: None });
    // 空格在没有组词时放行
    let r = ipc::call(&mut pipe, &key(session, ' ')).unwrap();
    assert_eq!(r, Response::Key { eat: false, commit: None, ui: None });
    // 未知请求类型:服务端回 Unknown,连接保持可用
    proto::write_frame(&mut pipe, &[222, 1, 2]).unwrap();
    let resp = proto::decode_response(&proto::read_frame(&mut pipe).unwrap()).unwrap();
    assert_eq!(resp, Response::Unknown(222));
    assert_eq!(ipc::call(&mut pipe, &Request::Bye { session }).unwrap(), Response::Ok);
}
