//! 回归:标点策略(`punct = auto`,默认)。
//!
//! 规则:
//!   - 中文模式、普通文字之后 → 交给引擎,输出中文标点(。，);
//!   - 英文模式(Shift 切换)→ 原样上屏(半角);
//!   - 中文模式下**数字后面**的 `. , :` → 原样上屏(IP、小数、版本号、时间都不用切模式);
//!   - 组词中按标点 → 引擎先把候选上屏再接中文标点(`ni.` → `你。`);
//!   - 例外:反查前缀 `` ` `` 和符号菜单前缀 `/` 始终交给引擎。
//!
//! 为什么需要"数字后面"这条:librime 的 punctuator 用**提交历史**判断"上一个字是数字"
//! (`is_after_number`:上一条提交以数字结尾、类型是 `thru`),万象又开了 `punctuator/digit_separators: ",.:"`,
//! 于是 `.` 会开一个只有 `.`、没有候选的 `punct_number` 组词段,再按一次才变半角。那个段在很多应用里看不见,
//! 退格会被引擎吃掉去删它——用户实测的"标点更容易触发退格失效"就是这么来的。
//! 现在数字后面的标点根本不进引擎,这个段不会出现;引擎万一自己又造出来(Auto 模式),server 也会把它撤掉。
//!
//! 需要环境变量 TYPEINPUT_E2E_WANXIANG_DIR(同 typo_e2e);没设置就跳过。

use std::process::{Child, Command};
use std::time::{Duration, Instant};

mod common;

use proto::{Request, Response, TOGGLE_ASCII};

struct Guard(Child);
impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

fn call(p: &mut ipc::Client, r: &Request) -> Response {
    p.call(r, Duration::from_secs(5)).unwrap()
}

fn key(p: &mut ipc::Client, session: u32, vk: u32, ch: char) -> Response {
    call(p, &Request::Key { session, vk, ch: ch as u32, mods: 0 })
}

fn letter(p: &mut ipc::Client, session: u32, c: char) -> Response {
    key(p, session, c.to_ascii_uppercase() as u32, c)
}

fn period(p: &mut ipc::Client, session: u32) -> Response {
    key(p, session, 0xBE, '.')
}

fn comma(p: &mut ipc::Client, session: u32) -> Response {
    key(p, session, 0xBC, ',')
}

fn eat_of(r: &Response) -> bool {
    match r {
        Response::Key { eat, .. } => *eat,
        r => panic!("{r:?}"),
    }
}

fn commit_of(r: &Response) -> Option<String> {
    match r {
        Response::Key { commit, .. } => commit.clone(),
        r => panic!("{r:?}"),
    }
}

fn ascii_mode(p: &mut ipc::Client, session: u32, on: bool) {
    let now = match call(p, &Request::GetStatus { session }) {
        Response::Status(s) => s.ascii,
        r => panic!("{r:?}"),
    };
    if now != on {
        call(p, &Request::Toggle { session, what: TOGGLE_ASCII });
    }
}

#[test]
fn punctuation_follows_the_mode_and_stays_half_width_after_numbers() {
    let Some(dir) = common::wanxiang_dir() else { return };
    let instance = format!("-pe{}", std::process::id());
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
    let s = match p.call(&Request::Hello { version: proto::VERSION, pid: 1, exe: "pe.exe".into() }, Duration::from_secs(60)).unwrap() {
        Response::HelloAck { session, .. } => session,
        r => panic!("{r:?}"),
    };
    let t1 = Instant::now();
    while !eat_of(&letter(&mut p, s, 'n')) {
        assert!(t1.elapsed() < Duration::from_secs(120), "引擎没就绪");
        std::thread::sleep(Duration::from_millis(200));
    }
    call(&mut p, &Request::Clear { session: s });
    ascii_mode(&mut p, s, false);

    // A. 中文模式:普通文字之后的标点交给引擎 → 中文标点
    let r = period(&mut p, s);
    assert!(eat_of(&r), "中文模式的标点要交给引擎: {r:?}");
    let c = commit_of(&r).unwrap_or_default();
    assert_eq!(c.chars().last(), Some('。'), "应当输出中文句号: {c:?}");
    // 逗号同理
    let r = comma(&mut p, s);
    assert_eq!(commit_of(&r).unwrap_or_default().chars().last(), Some('，'), "{r:?}");

    // B. 数字后面:`.` `,` `:` 原样交给应用,引擎完全不参与,也不会留下组词段
    for num in ["192", "3", "12"] {
        call(&mut p, &Request::Clear { session: s });
        for ch in num.chars() {
            assert!(!eat_of(&letter(&mut p, s, ch)), "数字本来就该交给应用");
        }
        let r = period(&mut p, s);
        assert_eq!((eat_of(&r), commit_of(&r)), (false, None), "{num}. 应当半角交给应用: {r:?}");
        let poll = call(&mut p, &Request::Poll { session: s });
        assert!(matches!(&poll, Response::Key { ui: None, .. }), "数字+点不该留下看不见的组词: {poll:?}");
    }
    // IP 地址整串:每个点都是半角,不产生任何组词
    call(&mut p, &Request::Clear { session: s });
    for (i, ch) in "192.168.1.1".chars().enumerate() {
        if ch == '.' {
            let r = period(&mut p, s);
            assert_eq!((eat_of(&r), commit_of(&r)), (false, None), "第 {i} 个点: {r:?}");
        } else {
            letter(&mut p, s, ch);
        }
    }
    let poll = call(&mut p, &Request::Poll { session: s });
    assert!(matches!(&poll, Response::Key { ui: None, .. }), "IP 地址不该留下组词: {poll:?}");

    // C. 组词中按标点:先上屏候选,再接中文标点(不再是"你 + 半角点")
    call(&mut p, &Request::Clear { session: s });
    for c in "ni".chars() {
        letter(&mut p, s, c);
    }
    let r = period(&mut p, s);
    assert!(eat_of(&r), "组词中的标点要吃掉(否则字符会插进组词里): {r:?}");
    let commit = commit_of(&r).unwrap_or_default();
    assert_eq!(commit.chars().count(), 2, "应当是 首选字 + 标点: {commit:?}");
    assert_eq!(commit.chars().last(), Some('。'), "中文模式应当是中文句号: {commit:?}");
    let poll = call(&mut p, &Request::Poll { session: s });
    assert!(matches!(&poll, Response::Key { ui: None, .. }), "上屏后不该残留组词: {poll:?}");

    // D. Shift 切英文之后:标点原样交给应用
    ascii_mode(&mut p, s, true);
    let r = period(&mut p, s);
    assert_eq!((eat_of(&r), commit_of(&r)), (false, None), "英文模式的标点要半角: {r:?}");
    ascii_mode(&mut p, s, false);

    // E. 例外:反查前缀 ` 和符号菜单前缀 / 仍交给引擎
    call(&mut p, &Request::Clear { session: s });
    assert!(eat_of(&key(&mut p, s, 0xC0, '`')), "` 是反查前缀,应由引擎处理");
    call(&mut p, &Request::Clear { session: s });
    assert!(eat_of(&key(&mut p, s, 0xBF, '/')), "/ 是符号菜单前缀,应由引擎处理");
}
