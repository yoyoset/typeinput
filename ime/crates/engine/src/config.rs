//! 服务端配置:一个 `key = value` 文本文件(`#` 开头为注释)。纯函数解析,可单元测试。
//!
//! 为什么自己解析而不是 toml/yaml 库:只有三五个键,不值得给 server 多一个依赖;
//! 格式是 toml 的子集,以后换 toml 不用改文件。
//!
//! 配置层的约定(全局原则里的"配置管理"):
//!   1. 内置默认值 → 2. 配置文件覆盖 → 3. 环境变量 TYPEINPUT_* 覆盖(用于测试/排查)。
//!
//!   路径里的 `%APPDATA%` / `%LOCALAPPDATA%` / `%PROGRAMFILES%` 等在读取时展开。

use std::collections::BTreeMap;
use std::path::PathBuf;

/// 标点策略(配置项 `punct`)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PunctMode {
    /// 默认:跟着中/英模式走(Shift 切英文后标点变半角),另外**数字后面**的 `. , :` 保持半角,
    /// 这样 IP 地址、小数、版本号在中文模式下也能直接打。
    #[default]
    Auto,
    /// 永远半角(代码/地址优先)。
    Ascii,
    /// 永远交给引擎按方案转成中文标点(`。` `，`;万象的数字分隔符双按等行为也保持原样)。
    Chinese,
}

/// 候选窗主题(配置项 `cand_theme`)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CandTheme {
    /// 跟着系统的"应用模式"走(`HKCU\...\Themes\Personalize` 的 `AppsUseLightTheme`),
    /// 每次显示候选窗时现读——用户在 Windows 设置里切深浅色,下一次按键就跟上。
    #[default]
    Auto,
    Light,
    Dark,
}

/// 候选窗外观(配置项 `cand_font` / `cand_size` / `cand_theme`)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandStyle {
    /// 字体族名(Windows 的字体名,例如 `Microsoft YaHei UI`)。找不到时 GDI 会退到默认字体,不会失败。
    pub font: String,
    /// 字号,按 96 DPI 计的逻辑像素;实际绘制时按显示器 DPI 放大。
    pub size: i32,
    pub theme: CandTheme,
}

impl Default for CandStyle {
    fn default() -> Self {
        CandStyle { font: "Microsoft YaHei UI".into(), size: 18, theme: CandTheme::Auto }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Rime 共享数据目录(只读):方案、词库、预编译结果。
    pub shared_dir: PathBuf,
    /// Rime 用户目录(可写):用户词库、自定义 yaml、本账户的编译结果。
    pub user_dir: PathBuf,
    /// 启动时选用的方案 id。
    pub schema: String,
    /// 标点策略,见 [`PunctMode`]。
    pub punct: PunctMode,
    /// 输入状态(中/英、简/繁)的持久化文件。
    pub state_path: PathBuf,
    /// 候选习惯排序的持久化文件(`rank.tsv`)。
    pub rank_path: PathBuf,
    /// 候选窗外观。
    pub cand: CandStyle,
    /// 日志目录。
    pub log_dir: PathBuf,
}

pub fn parse_kv(text: &str) -> BTreeMap<String, String> {    let mut m = BTreeMap::new();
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

fn is_truthy(v: &str) -> bool {
    !matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no")
}

/// `punct = auto|ascii|chinese`;`1/0` 也认(兼容 `literal_punct = 1/0`)。
fn parse_punct(v: &str) -> PunctMode {
    match v.trim().to_ascii_lowercase().as_str() {
        "ascii" | "half" | "1" | "true" | "on" | "yes" => PunctMode::Ascii,
        "chinese" | "zh" | "0" | "false" | "off" | "no" => PunctMode::Chinese,
        _ => PunctMode::Auto,
    }
}

/// `cand_theme`:`auto|light|dark`。
fn parse_theme(v: &str) -> CandTheme {
    match v.trim().to_ascii_lowercase().as_str() {
        "light" | "day" => CandTheme::Light,
        "dark" | "night" => CandTheme::Dark,
        _ => CandTheme::Auto,
    }
}

/// 候选窗字号的合理范围:小于 10 看不清,大于 40 一行放不下几个候选。
const CAND_SIZE_RANGE: std::ops::RangeInclusive<i32> = 10..=40;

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
            shared_dir: default_shared_dir(lookup),
            user_dir: e(r"%APPDATA%\TypeInput\rime"),
            schema: "luna_pinyin_simp".into(),
            punct: PunctMode::Auto,
            state_path: e(r"%APPDATA%\TypeInput\state.txt"),
            rank_path: e(r"%APPDATA%\TypeInput\rank.tsv"),
            cand: CandStyle::default(),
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
                "punct" => self.punct = parse_punct(v),
                "literal_punct" => self.punct = if is_truthy(v) { PunctMode::Ascii } else { PunctMode::Chinese },
                "log_dir" => self.log_dir = p(),
                "state_file" => self.state_path = p(),
                "rank_file" => self.rank_path = p(),
                "cand_font" => {
                    // 空值忽略,别把字体名清空(那会让 GDI 落到很丑的系统字体)
                    if !v.trim().is_empty() {
                        self.cand.font = v.trim().to_string();
                    }
                }
                "cand_size" => {
                    if let Ok(n) = v.trim().parse::<i32>() {
                        self.cand.size = n.clamp(*CAND_SIZE_RANGE.start(), *CAND_SIZE_RANGE.end());
                    }
                }
                "cand_theme" => self.cand.theme = parse_theme(v),
                _ => unknown.push(k.clone()),
            }
        }
        (self, unknown)
    }
}

/// 默认的 Rime 共享数据目录。
///
/// 不写死版本号(以前写的是 `weasel-0.17.4`,升级小狼毫后默认值就失效)。顺序:
///   1. 小狼毫安装器写的注册表(`WeaselRoot`/`InstallDir`)——最准;
///   2. `%PROGRAMFILES%\Rime\weasel-*` 里最新的那个目录;
///   3. 旧的字面默认值(实在找不到时)。
fn default_shared_dir(lookup: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    if let Some(root) = weasel_root_from_registry() {
        let data = root.join("data");
        if data.is_dir() {
            return data;
        }
    }
    if let Some(pf) = lookup("PROGRAMFILES") {
        let base = PathBuf::from(pf).join("Rime");
        let mut best: Option<PathBuf> = None;
        if let Ok(entries) = std::fs::read_dir(&base) {
            for e in entries.flatten() {
                let p = e.path();
                let is_weasel = p.file_name().and_then(|n| n.to_str()).map(|n| n.starts_with("weasel-")).unwrap_or(false);
                if is_weasel && p.join("data").is_dir() && best.as_ref().map(|b| p > *b).unwrap_or(true) {
                    best = Some(p);
                }
            }
        }
        if let Some(b) = best {
            return b.join("data");
        }
    }
    PathBuf::from(expand_vars(r"%PROGRAMFILES%\Rime\weasel-0.17.4\data", lookup))
}

/// 从小狼毫的注册表项里取安装根目录(32 位安装器写在 WOW6432Node 下)。
fn weasel_root_from_registry() -> Option<PathBuf> {
    for key in [r"SOFTWARE\WOW6432Node\Rime\Weasel", r"SOFTWARE\Rime\Weasel"] {
        if let Ok(k) = windows_registry::LOCAL_MACHINE.open(key) {
            for name in ["WeaselRoot", "InstallDir"] {
                if let Ok(v) = k.get_string(name) {
                    let p = PathBuf::from(v);
                    if p.join("data").is_dir() {
                        return Some(p);
                    }
                }
            }
        }
    }
    None
}
///
/// 要不要重新部署:没有部署标记,或者有任何源文件(用户目录里的 yaml)比标记新。
///
/// 为什么看时间而不是只看标记存在:词库层工具改了 yaml 之后,正在运行的应用里的 tip 会在 1 秒内把被杀掉的 server
/// 重新拉起,新 server 可能抢在工具写完之前启动——只看"标记存在"就会漏掉这次更新(实测遇到过,
/// 表现是新词库没生效、server 日志里 deploy=false)。
///
/// 注意:哪些文件算"源"由 [`is_config_yaml`] 决定;librime 运行时自己写的状态文件(user.yaml 等)不算,
/// 否则每次启动都会误判成"配置变了"而白白重新部署。
pub fn needs_deploy(marker: Option<std::time::SystemTime>, sources: impl IntoIterator<Item = std::time::SystemTime>) -> bool {
    match marker {
        None => true,
        Some(m) => sources.into_iter().any(|s| s > m),
    }
}

/// 这个 yaml 是不是"配置源"(变了才需要重新部署)。
/// `user.yaml`、`installation.yaml` 是 librime 运行时自己写的状态文件,每次运行都会更新,
/// 不能当配置看——否则每次启动都重新部署(实测踩过,表现是 server 拉起总是慢 1 秒以上)。
pub fn is_config_yaml(path: &std::path::Path) -> bool {
    !matches!(
        path.file_name().and_then(|n| n.to_str()).unwrap_or_default(),
        "user.yaml" | "installation.yaml"
    )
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

    #[test]
    fn runtime_written_yaml_is_not_a_config_source() {
        // 回归:user.yaml 是 librime 每次运行都写的状态文件,拿它当配置源会造成"每次启动都重新部署"
        assert!(is_config_yaml(std::path::Path::new(r"rime\default.custom.yaml")));
        assert!(is_config_yaml(std::path::Path::new(r"rime\typeinput_user.dict.yaml")));
        assert!(!is_config_yaml(std::path::Path::new(r"rime\user.yaml")));
        assert!(!is_config_yaml(std::path::Path::new(r"rime\installation.yaml")));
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
        // 输入状态文件可以改位置(测试/便携用)
        let (c, _) = Config::defaults(&lk).apply(&parse_kv("state_file = D:\\ti\\state.txt"), &lk);
        assert_eq!(c.state_path, PathBuf::from(r"D:\ti\state.txt"));
    }

    #[test]
    fn punct_modes_and_legacy_key() {
        let d = Config::defaults(&lk);
        assert_eq!(d.punct, PunctMode::Auto, "默认:中文标点 + 数字后半角 + 跟 Shift 走");
        for (v, want) in [("auto", PunctMode::Auto), ("ascii", PunctMode::Ascii), ("chinese", PunctMode::Chinese), ("1", PunctMode::Ascii), ("0", PunctMode::Chinese)] {
            let (c, unknown) = Config::defaults(&lk).apply(&parse_kv(&format!("punct = {v}")), &lk);
            assert_eq!(c.punct, want, "{v}");
            assert!(unknown.is_empty(), "{v}");
        }
        // 旧的键也认
        let (c, _) = Config::defaults(&lk).apply(&parse_kv("literal_punct = 0"), &lk);
        assert_eq!(c.punct, PunctMode::Chinese);
    }

    #[test]
    fn candidate_style() {
        let d = Config::defaults(&lk);
        assert_eq!(d.cand, CandStyle::default(), "默认外观不改用户熟悉的样子");
        assert_eq!(d.cand.theme, CandTheme::Auto, "默认跟系统深浅色走");
        let kv = parse_kv("cand_font = SimSun\ncand_size = 24\ncand_theme = dark");
        let (c, unknown) = Config::defaults(&lk).apply(&kv, &lk);
        assert!(unknown.is_empty(), "{unknown:?}");
        assert_eq!(c.cand.font, "SimSun");
        assert_eq!(c.cand.size, 24);
        assert_eq!(c.cand.theme, CandTheme::Dark);
        for (v, want) in [("auto", CandTheme::Auto), ("light", CandTheme::Light), ("dark", CandTheme::Dark), ("DARK", CandTheme::Dark), ("乱写", CandTheme::Auto)] {
            let (c, _) = Config::defaults(&lk).apply(&parse_kv(&format!("cand_theme = {v}")), &lk);
            assert_eq!(c.cand.theme, want, "{v}");
        }
        // 字号越界要被夹住(手改配置写错不该让候选窗变得没法用),字体空值忽略
        let (c, _) = Config::defaults(&lk).apply(&parse_kv("cand_size = 999\ncand_font =   "), &lk);
        assert_eq!(c.cand.size, 40);
        assert_eq!(c.cand.font, CandStyle::default().font);
        let (c, _) = Config::defaults(&lk).apply(&parse_kv("cand_size = 1"), &lk);
        assert_eq!(c.cand.size, 10);
        let (c, _) = Config::defaults(&lk).apply(&parse_kv("cand_size = 不是数字"), &lk);
        assert_eq!(c.cand.size, CandStyle::default().size, "写错就保持默认,不炸");
    }
}
