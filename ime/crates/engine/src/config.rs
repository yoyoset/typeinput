//! 服务端配置:一个 `key = value` 文本文件(`#` 开头为注释)。纯函数解析,可单元测试。
//!
//! 为什么自己解析而不是 toml/yaml 库:只有三五个键,不值得给 server 多一个依赖;
//! 格式是 toml 的子集,以后换 toml 不用改文件。
//!
//! 配置层的约定(全局原则里的"配置管理"):
//!   1. 内置默认值 → 2. 配置文件覆盖 → 3. 环境变量 TYPEINPUT_* 覆盖(用于测试/排查)。
//!   路径里的 `%APPDATA%` / `%LOCALAPPDATA%` / `%PROGRAMFILES%` 等在读取时展开。

use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Rime 共享数据目录(只读):方案、词库、预编译结果。
    pub shared_dir: PathBuf,
    /// Rime 用户目录(可写):用户词库、自定义 yaml、本账户的编译结果。
    pub user_dir: PathBuf,
    /// 启动时选用的方案 id。
    pub schema: String,
    /// 日志目录。
    pub log_dir: PathBuf,
}

pub fn parse_kv(text: &str) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim_start_matches('\u{feff}').trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let v = v.trim();
            let v = v.strip_prefix('"').and_then(|x| x.strip_suffix('"')).unwrap_or(v);
            m.insert(k.trim().to_string(), v.to_string());
        }
    }
    m
}

/// 展开 `%NAME%`;`lookup` 返回 None 的名字原样保留(便于在日志里看出没展开)。
pub fn expand_vars(s: &str, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('%') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        match after.find('%') {
            Some(j) => {
                let name = &after[..j];
                match lookup(name) {
                    Some(v) if !name.is_empty() => out.push_str(&v),
                    _ => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[j + 1..];
            }
            None => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

impl Config {
    pub fn defaults(lookup: &dyn Fn(&str) -> Option<String>) -> Config {
        let e = |s: &str| PathBuf::from(expand_vars(s, lookup));
        Config {
            shared_dir: e(r"%PROGRAMFILES%\Rime\weasel-0.17.4\data"),
            user_dir: e(r"%APPDATA%\TypeInput\rime"),
            schema: "luna_pinyin_simp".into(),
            log_dir: e(r"%LOCALAPPDATA%\TypeInput\log"),
        }
    }

    /// 在 self 上应用 key=value 覆盖。未知键返回在 Err 里,让调用方写日志(配置写错要看得见)。
    pub fn apply(mut self, kv: &BTreeMap<String, String>, lookup: &dyn Fn(&str) -> Option<String>) -> (Config, Vec<String>) {
        let mut unknown = Vec::new();
        for (k, v) in kv {
            let p = || PathBuf::from(expand_vars(v, lookup));
            match k.as_str() {
                "rime_shared_dir" => self.shared_dir = p(),
                "rime_user_dir" => self.user_dir = p(),
                "schema" => self.schema = v.clone(),
                "log_dir" => self.log_dir = p(),
                _ => unknown.push(k.clone()),
            }
        }
        (self, unknown)
    }
}

/// 要不要重新部署:没有部署标记,或者有任何源文件(用户目录里的 yaml)比标记新。
///
/// 为什么看时间而不是只看标记存在:词库层工具改了 yaml 之后,正在运行的应用里的 tip 会在 1 秒内把被杀掉的 server
/// 重新拉起,新 server 可能抢在工具写完之前启动——只看"标记存在"就会漏掉这次更新(实测遇到过,
/// 表现是新词库没生效、server 日志里 deploy=false)。
pub fn needs_deploy(marker: Option<std::time::SystemTime>, sources: impl IntoIterator<Item = std::time::SystemTime>) -> bool {
    match marker {
        None => true,
        Some(m) => sources.into_iter().any(|s| s > m),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn t(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn deploy_decision() {
        assert!(needs_deploy(None, [t(1)]), "没有标记 → 部署");
        assert!(needs_deploy(None, []), "没有标记、也没有源文件 → 仍然部署(全新目录)");
        assert!(!needs_deploy(Some(t(10)), [t(1), t(10)]), "标记不比源文件旧 → 不部署");
        assert!(needs_deploy(Some(t(10)), [t(1), t(11)]), "有源文件比标记新 → 重新部署");
        assert!(!needs_deploy(Some(t(10)), []));
    }

    fn lk(n: &str) -> Option<String> {
        match n {
            "APPDATA" => Some(r"C:\Users\u\AppData\Roaming".into()),
            "LOCALAPPDATA" => Some(r"C:\Users\u\AppData\Local".into()),
            "PROGRAMFILES" => Some(r"C:\Program Files".into()),
            _ => None,
        }
    }

    #[test]
    fn parses_comments_quotes_and_bom() {
        let m = parse_kv("\u{feff}# c\nschema = wanxiang\n\nrime_user_dir=\"D:\\r r\"\nbad line\n");
        assert_eq!(m["schema"], "wanxiang");
        assert_eq!(m["rime_user_dir"], r"D:\r r");
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn expands_known_vars_and_keeps_unknown() {
        assert_eq!(expand_vars(r"%APPDATA%\x\%NOPE%\y", &lk), r"C:\Users\u\AppData\Roaming\x\%NOPE%\y");
        assert_eq!(expand_vars("100%", &lk), "100%");
        assert_eq!(expand_vars("%%", &lk), "%%");
    }

    #[test]
    fn defaults_then_override_and_report_unknown() {
        let d = Config::defaults(&lk);
        assert_eq!(d.schema, "luna_pinyin_simp");
        assert_eq!(d.user_dir, PathBuf::from(r"C:\Users\u\AppData\Roaming\TypeInput\rime"));
        let kv = parse_kv("schema = wanxiang\nrime_user_dir = %LOCALAPPDATA%\\rime\ntypo_key = 1");
        let (c, unknown) = d.apply(&kv, &lk);
        assert_eq!(c.schema, "wanxiang");
        assert_eq!(c.user_dir, PathBuf::from(r"C:\Users\u\AppData\Local\rime"));
        assert_eq!(unknown, vec!["typo_key".to_string()]);
    }
}
