//! e2e 测试的共用前置条件。
//!
//! 为什么需要 `TYPEINPUT_REQUIRE_E2E`：以前缺环境变量就静默 `return`，`cargo test` 永远绿——
//! CI 看起来通过，实际一条真引擎用例都没跑（假绿）。CI/发版前设 `TYPEINPUT_REQUIRE_E2E=1`，
//! 缺东西就失败，而不是悄悄跳过。

#![allow(dead_code)]

/// 万象用户目录（部署过、含 typeinput_words.tsv 的那份副本）。
pub fn wanxiang_dir() -> Option<String> {
    if let Some(d) = std::env::var("TYPEINPUT_E2E_WANXIANG_DIR").ok().filter(|s| !s.is_empty()) {
        return Some(d);
    }
    require_or_skip("没有设置 TYPEINPUT_E2E_WANXIANG_DIR");
    None
}

/// 条件不满足时：`TYPEINPUT_REQUIRE_E2E` 存在则 panic，否则打印一行并跳过。
pub fn require_or_skip(why: &str) {
    if std::env::var_os("TYPEINPUT_REQUIRE_E2E").is_some() {
        panic!("TYPEINPUT_REQUIRE_E2E=1 但{why}");
    }
    eprintln!("跳过:{why}");
}
