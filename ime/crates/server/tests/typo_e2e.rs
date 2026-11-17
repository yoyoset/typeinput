//! 端到端:错打纠正(真实 server 进程 + 真实管道 + 真实 librime + 万象)。
//!
//! 需要一个"已叠词库层的万象用户目录"(含 typeinput_words.tsv),通过环境变量指定;没设置就跳过:
//!   TYPEINPUT_E2E_WANXIANG_DIR=<目录>   (用 tools/rime_layer.py 处理过的万象用户目录的**副本**)
//! 只打字不上屏(除了验证数字键上屏纠错的那一步),所以不会让 Rime 学到东西。
//! 不能指向正在被别的 server 使用的目录(用户词库有进程锁)。

use std::process::{Child, Command};
use std::time::{Duration, Instant};

use proto::{Request, Response, Ui};

struct Guard(Child);
impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

fn key(session: u32, ch: char) -> Request {
    Request::Key { session, vk: ch.to_ascii_uppercase() as u32, ch: ch as u32, mods: 0 }
}

fn poll(pipe: &mut ipc::Client, session: u32) -> Option<Ui> {
    match pipe.call(&Request::Poll { session }, Duration::from_secs(5)).unwrap() {
        Response::Key { ui, .. } => ui,
        r => panic!("{r:?}"),
    }
}

fn corrections(ui: &Option<Ui>) -> Vec<String> {
    ui.as_ref().map(|u| u.cands.iter().filter(|c| c.comment == "纠错").map(|c| c.text.clone()).collect()).unwrap_or_default()
}

/// 打完 `text`,等纠错算完(最多 6 s),返回此时的 Ui。
fn type_and_wait(pipe: &mut ipc::Client, session: u32, text: &str, want_any: bool) -> Option<Ui> {
    pipe.call(&Request::Clear { session }, Duration::from_secs(5)).unwrap();
    for ch in text.chars() {
        let t = Instant::now();
        pipe.call(&key(session, ch), Duration::from_secs(5)).unwrap();
        assert!(t.elapsed() < Duration::from_millis(250), "键 {ch} 往返 {:?} 超过 tip 的超时", t.elapsed());
    }
    let t0 = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(100));
        let ui = poll(pipe, session);
        if !corrections(&ui).is_empty() || !want_any && t0.elapsed() > Duration::from_millis(1500) || t0.elapsed() > Duration::from_secs(6) {
            eprintln!("  {text}: 等了 {:?},纠错 {:?},候选 {:?}", t0.elapsed(), corrections(&ui), ui.as_ref().map(|u| u.cands.iter().map(|c| format!("{}[{}]", c.text, c.comment)).collect::<Vec<_>>()));
            return ui;
        }
    }
}

#[test]
fn typo_correction_on_real_wanxiang() {
    let Ok(dir) = std::env::var("TYPEINPUT_E2E_WANXIANG_DIR") else {
        eprintln!("跳过:没有设置 TYPEINPUT_E2E_WANXIANG_DIR");
        return;
    };
    assert!(std::path::Path::new(&dir).join("typeinput_words.tsv").exists(), "目录里没有 typeinput_words.tsv:先运行 tools/rime_layer.py");
    let instance = format!("-typo{}", std::process::id());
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
    let session = match pipe.call(&Request::Hello { version: proto::VERSION, pid: 1, exe: "typo_e2e.exe".into() }, Duration::from_secs(60)).unwrap() {
        Response::HelloAck { session, .. } => session,
        r => panic!("{r:?}"),
    };
    // 等引擎和词频表就绪:引擎晚于连接就绪时键会被放行(eat=false)
    let t1 = Instant::now();
    loop {
        match pipe.call(&key(session, 'n'), Duration::from_secs(5)).unwrap() {
            Response::Key { eat: true, .. } => break,
            _ => assert!(t1.elapsed() < Duration::from_secs(120), "引擎 120 s 内没就绪"),
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    std::thread::sleep(Duration::from_millis(500)); // 词频表在引擎就绪之后才加载
    pipe.call(&Request::Clear { session }, Duration::from_secs(5)).unwrap();

    // 1. 各类错打都应该出现正确词的纠错候选。
    // 注意:不能用 typo.tsv 里已有的错误输入(nihap、zhognguo、diannap、shurtufa……)——它们被查表直接解决了,
    // 首选已经是对的,算法不会、也不该触发;这里要测的是**没见过**的错打。
    // 万象自带的规则能直接解决一部分(尤其是颠倒),那时首选已经是对的,也算成功;其余靠我们的纠错候选。
    for (typo, want) in [("pegnyou", "朋友"), ("womem", "我们"), ("xuexiiao", "学校"), ("tongxe", "同学")] {
        let ui = type_and_wait(&mut pipe, session, typo, true);
        let first = ui.as_ref().and_then(|u| u.cands.first()).map(|c| c.text.clone());
        let c = corrections(&ui);
        eprintln!("  {typo}: 引擎首选 {first:?},纠错 {c:?}");
        // 目标词已经在当前页里(排得靠后)时,纠错候选会去重、不再追加——用户本来就能选到它
        let in_page = ui.as_ref().map(|u| u.cands.iter().any(|x| x.text == want)).unwrap_or(false);
        assert!(first.as_deref() == Some(want) || in_page || c.iter().any(|t| t == want), "{typo} 应该由引擎、当前页或纠错给出 {want}");
    }

    // 2. 正确输入不应该出现纠错
    for ok in ["nihao", "zhongguo", "jintian"] {
        let ui = type_and_wait(&mut pipe, session, ok, false);
        assert!(corrections(&ui).is_empty(), "{ok} 是正确输入,不该出现纠错: {:?}", corrections(&ui));
    }

    // 3. 按数字键选纠错候选 → 上屏该词,组词清空。挑一个确实产生了纠错候选的错打(不同词库下哪个会产生并不固定)
    let mut chosen = None;
    for (typo, want) in [("womem", "我们"), ("xuexiiao", "学校"), ("tongxe", "同学"), ("pegnyou", "朋友"), ("nihoo", "你好"), ("zhongguu", "中国")] {
        let ui = type_and_wait(&mut pipe, session, typo, true);
        if let Some(ui) = ui {
            if let Some(idx) = ui.cands.iter().position(|c| c.comment == "纠错") {
                chosen = Some((want_of(&ui, idx), idx, ui));
                break;
            }
        }
        let _ = want;
    }
    let (text, idx, ui) = chosen.expect("六个错打里至少应有一个产生纠错候选");
    let page_len = ui.cands.iter().filter(|c| c.comment != "纠错").count();
    assert_eq!(idx, page_len, "纠错候选紧接在当前页之后");
    let digit = char::from_digit((idx + 1) as u32, 10).unwrap();
    match pipe.call(&key(session, digit), Duration::from_secs(5)).unwrap() {
        Response::Key { eat: true, commit: Some(t), ui: None } => assert_eq!(t, text),
        r => panic!("选纠错候选应上屏 {text},实际 {r:?}"),
    }
    assert!(poll(&mut pipe, session).is_none(), "上屏后组词应已清空");
}

fn want_of(ui: &Ui, idx: usize) -> String {
    ui.cands[idx].text.clone()
}
