//! 集成测试:真实 rime.dll + 全新用户目录(模拟"游戏账户第一次启动,没部署过 Rime")。
//! 没装小狼毫时跳过(不算失败)。首次运行要部署(编译 luna_pinyin_simp),几秒到几十秒。

use std::path::PathBuf;

use engine::keymap::map_key;
use engine::rime::{InitOptions, RimeEngine};
use engine::Engine;

const WEASEL: &str = r"C:\Program Files\Rime\weasel-0.17.4";

fn type_str(e: &mut RimeEngine, sid: usize, s: &str) {
    for ch in s.chars() {
        let (k, m) = map_key(ch.to_ascii_uppercase() as u32, ch as u32, 0).unwrap();
        e.process_key(sid, k, m);
    }
}

#[test]
fn fresh_user_dir_deploys_and_types_nihao() {
    let dll = PathBuf::from(WEASEL).join("rime.dll");
    if !dll.exists() {
        if std::env::var_os("TYPEINPUT_REQUIRE_E2E").is_some() {
            panic!("TYPEINPUT_REQUIRE_E2E=1 but {} is missing", dll.display());
        }
        eprintln!("skip: {} is missing", dll.display());
        return;
    }
    let user = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("rime_user_fresh");
    let _ = std::fs::remove_dir_all(&user);
    let t0 = std::time::Instant::now();
    let mut e = RimeEngine::new(&InitOptions {
        rime_dll: &dll,
        shared_dir: &PathBuf::from(WEASEL).join("data"),
        user_dir: &user,
        log_dir: &user.join("log"),
        deploy: true,
    })
    .expect("引擎初始化");
    eprintln!("librime {} 初始化+部署 {:?}", e.version, t0.elapsed());
    let sid = e.create_session().expect("create_session");
    assert!(e.select_schema(sid, "luna_pinyin_simp"), "select_schema");

    // 没有组词时 snapshot 为 None
    assert!(e.snapshot(sid).is_none());

    type_str(&mut e, sid, "nihao");
    let snap = e.snapshot(sid).expect("应该在组词");
    eprintln!("preedit={:?} cands={:?}", snap.preedit, snap.cands.iter().map(|c| &c.text).collect::<Vec<_>>());
    assert!(snap.preedit.contains("ni"), "预编辑 {:?}", snap.preedit);
    assert_eq!(snap.cands.first().map(|c| c.text.as_str()), Some("你好"));

    // 空格选首选并上屏
    let (k, m) = map_key(0x20, 0x20, 0).unwrap();
    assert!(e.process_key(sid, k, m));
    assert_eq!(e.take_commit(sid).as_deref(), Some("你好"));
    assert!(e.take_commit(sid).is_none(), "commit 只能取一次");
    assert!(e.snapshot(sid).is_none(), "上屏后不应还在组词");

    // 数字键选第 2 个候选
    type_str(&mut e, sid, "nihao");
    let second = e.snapshot(sid).unwrap().cands[1].text.clone();
    let (k, m) = map_key(0x32, '2' as u32, 0).unwrap();
    assert!(e.process_key(sid, k, m));
    assert_eq!(e.take_commit(sid), Some(second));

    // 回车上屏原始字母,Esc 取消
    type_str(&mut e, sid, "abc");
    let (k, m) = map_key(0x0D, 13, 0).unwrap();
    e.process_key(sid, k, m);
    assert_eq!(e.take_commit(sid).as_deref(), Some("abc"));
    type_str(&mut e, sid, "abc");
    let (k, m) = map_key(0x1B, 27, 0).unwrap();
    assert!(e.process_key(sid, k, m));
    assert!(e.snapshot(sid).is_none());

    // 没在组词时,空格不应被引擎处理(应交还给应用)
    let (k, m) = map_key(0x20, 0x20, 0).unwrap();
    assert!(!e.process_key(sid, k, m));

    e.destroy_session(sid);
}
