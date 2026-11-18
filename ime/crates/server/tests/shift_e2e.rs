//! 回归:Shift 单击切中/英的**引擎契约**。
//!
//! 实测(librime 1.13.1 + 万象,ascii_composer 的 Shift_L/R: commit_code):
//!   - 模式在 Shift 的**抬起**事件里切换(按下不动模式);
//!   - 引擎切了模式,却**不"吃"**这个抬起(process_key 返回 false,两个方向都是)。
//!
//! 所以 tip 不能靠"引擎吃了这个键"来决定要不要刷新语言栏——否则图标永远停在旧模式
//! (用户实测:"实际切换了,显示还是英")。tip 的 OnTestKeyUp 对修饰键无条件 refresh_status,
//! 本测试钉住它依赖的这两个事实。
//!
//! 需要环境变量 TYPEINPUT_E2E_WANXIANG_DIR(同 typo_e2e);没设置就跳过。

use std::process::{Child, Command};
use std::time::{Duration, Instant};

mod common;

use proto::{Request, Response, MOD_RELEASE, MOD_SHIFT};

struct Guard(Child);
impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

fn call(p: &mut ipc::Client, r: &Request) -> Response {
    p.call(r, Duration::from_secs(5)).unwrap()
}

fn key(p: &mut ipc::Client, s: u32, vk: u32, ch: u32, mods: u8) -> Response {
    call(p, &Request::Key { session: s, vk, ch, mods })
}

fn ascii_mode(p: &mut ipc::Client, s: u32) -> Option<bool> {
    match call(p, &Request::GetStatus { session: s }) {
        Response::Status(st) => Some(st.ascii),
        r => panic!("{r:?}"),
    }
}

fn assert_mode_flips_on_shift_release(p: &mut ipc::Client, s: u32, from: bool) {
    assert_eq!(ascii_mode(p, s), Some(from), "起点");
    // 按下:不动模式
    let down = key(p, s, 0xA0, 0, MOD_SHIFT);
    assert!(!matches!(down, Response::Key { eat: true, .. }), "按下不该被吃");
    assert_eq!(ascii_mode(p, s), Some(from), "按下不动模式");
    // 抬起:模式切换,但引擎不吃这个键 —— tip 必须自己记得刷新语言栏
    let up = key(p, s, 0xA0, 0, MOD_SHIFT | MOD_RELEASE);
    assert!(!matches!(up, Response::Key { eat: true, .. }), "契约:抬起不被吃(eat=false)");
    assert_eq!(ascii_mode(p, s), Some(!from), "抬起切换模式");
    // 行为跟着变:切到英文后字母放行(eat=false),切回中文后字母组词(eat=true)
    let n = key(p, s, 0x4E, 'n' as u32, 0);
    assert_eq!(matches!(n, Response::Key { eat: true, .. }), from, "打字行为要和新模式一致: {n:?}");
    call(p, &Request::Clear { session: s });
}

#[test]
fn shift_click_toggles_mode_without_eating_the_release() {
    let Some(dir) = common::wanxiang_dir() else { return };
    let instance = format!("-sh{}", std::process::id());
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
    let mut p = loop {
        match ipc::Client::connect(&name) {
            Ok(p) => break p,
            Err(_) if t0.elapsed() < Duration::from_secs(60) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => panic!("连不上 server: {e}"),
        }
    };
    let s = match p.call(&Request::Hello { version: proto::VERSION, pid: 1, exe: "sh_e2e.exe".into() }, Duration::from_secs(60)).unwrap() {
        Response::HelloAck { session, .. } => session,
        r => panic!("{r:?}"),
    };
    let t1 = Instant::now();
    while !matches!(key(&mut p, s, 0x4E, 'n' as u32, 0), Response::Key { eat: true, .. }) {
        assert!(t1.elapsed() < Duration::from_secs(120), "引擎没就绪");
        std::thread::sleep(Duration::from_millis(200));
    }
    call(&mut p, &Request::Clear { session: s });

    // 中 → 英 → 中 → 英,每个方向都成立
    let mut mode = ascii_mode(&mut p, s).expect("GetStatus");
    for round in 0..4 {
        assert_mode_flips_on_shift_release(&mut p, s, mode);
        mode = !mode;
        eprintln!("轮 {round}: Shift 切换后模式 = {}", if mode { "英" } else { "中" });
    }

    // 对照:协议里的 Toggle(语言栏菜单点"英文/中文"走这条路)也要一致
    call(&mut p, &Request::Toggle { session: s, what: proto::TOGGLE_ASCII });
    assert_eq!(ascii_mode(&mut p, s), Some(!mode));
    call(&mut p, &Request::Toggle { session: s, what: proto::TOGGLE_ASCII });
    assert_eq!(ascii_mode(&mut p, s), Some(mode));
}
