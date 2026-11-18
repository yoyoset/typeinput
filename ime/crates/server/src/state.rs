//! 输入状态的持久化(中/英、简/繁)。
//!
//! 为什么需要:引擎的 `ascii_mode` / 简繁是**每个会话**的选项,而 TSF 是每个线程一个会话。
//! 以前切换后一换窗口/一重启就回到方案默认值(用户实测:"切了繁体,新窗口又变简体")。
//! 现在 server 持有一份全局状态,新会话创建时应用、切换时写盘,重启后恢复。
//!
//! 格式就是 `key = value` 文本(和 config.txt 同一套解析,便于人工查看/手改):
//!   ascii = 1
//!   traditional = 0

use std::path::Path;

use engine::config::parse_kv;
use proto::Status;

pub fn load(path: &Path) -> Option<Status> {
    let text = std::fs::read_to_string(path).ok()?;
    let kv = parse_kv(&text);
    let truthy = |k: &str| kv.get(k).map(|v| !matches!(v.as_str(), "0" | "false" | "off" | "no")).unwrap_or(false);
    Some(Status { ascii: truthy("ascii"), traditional: truthy("traditional") })
}

pub fn save(path: &Path, st: Status) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text = format!("ascii = {}\ntraditional = {}\n", st.ascii as u8, st.traditional as u8);
    std::fs::write(path, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_defaults() {
        let dir = std::env::temp_dir().join(format!("typeinput-state-{}", std::process::id()));
        let path = dir.join("state.txt");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(load(&path), None, "文件不存在 → 没有状态(用默认值)");
        let st = Status { ascii: true, traditional: true };
        save(&path, st).unwrap();
        assert_eq!(load(&path), Some(st));
        save(&path, Status { ascii: false, traditional: true }).unwrap();
        assert_eq!(load(&path), Some(Status { ascii: false, traditional: true }));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
