//! 渐进式候选习惯重排器(纯 Rust 服务端实现,不写进 Lua,不改 librime)。
//!
//! 解决的痛点:
//!   - 静态词库/简拼下,常用词长期排在后面(例如 `sm` 总是先出"审美"而不是"什么");
//!   - 但又不能像激进调频那样"选一次就立刻顶到第一位"(偶尔选一次生僻词会把常用词挤掉)。
//!
//! 算法(带时间衰减的门槛对数加权):
//!   1. **指数半衰期衰减**:按 `(raw_input, text)` 记录有效选择次数 `score` 和上次选中时间 `last_ts`,
//!      半衰期 30 天:`s_now = score * 2^(-dt / 30d)`。久不用的词自然退场。
//!   2. **起步门槛(不因单次选择跳动)**:`s_now < 1.8` 时增益为 0。只选 1 次(`s = 1.0`)完全不改变排序。
//!   3. **渐进式混合打分**:
//!      - 引擎原始排名先验:`base(r) = 1.0 / (1.0 + 0.35 * r)`
//!      - 用户习惯对数增益:`boost(s) = 0.42 * ln(1.0 + (s_now - 1.0))` (仅当 `s_now >= 1.8`)
//!      - 最终分:`base(r) + boost(s)`(同分保持引擎原始顺序)
//!
//!      效果示例(假设原第 1 名未被选过):
//!      - 选 1 次:排名不变;
//!      - 选 2 次:原第 2 升第 1;原第 3 升第 2;
//!      - 选 3 次:原第 3 升第 1;原第 5 升第 2;
//!      - 选 4~5 次:原第 5~8 稳步升至第 1。
//!   4. **零冷路径开销**:对没有记录过习惯的 `raw_input`,直接跳过跨页拉取和重排。

use std::collections::HashMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use proto::Cand;

/// 半衰期:30 天。
const HALF_LIFE_SECS: f64 = 30.0 * 86400.0;
/// 起步门槛:有效衰减分低于此值时增益为 0(选 1 次 = 1.0,不会引起排名变化)。
const MIN_EFFECTIVE_SCORE: f64 = 1.8;
/// 对数增益系数。
const BOOST_WEIGHT: f64 = 0.45;
/// 原始排名先验衰减斜率。
const PRIOR_SLOPE: f64 = 0.35;
/// 单次重排从引擎拉取的候选池上限。
pub const RERANK_POOL: usize = 24;
/// 最多保留的习惯条目数,避免无界增长。
const MAX_ENTRIES: usize = 5000;
/// 仅对长度在此范围内的原始按键串学习/重排(跳过单键和超长整句)。
const MIN_INPUT_LEN: usize = 2;
const MAX_INPUT_LEN: usize = 16;

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub score: f64,
    pub last_ts: u64,
    pub count: u32,
}

impl Entry {
    pub fn effective_score(&self, now: u64) -> f64 {
        let dt = now.saturating_sub(self.last_ts) as f64;
        if dt <= 0.0 {
            self.score
        } else {
            self.score * 0.5_f64.powf(dt / HALF_LIFE_SECS)
        }
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn eligible_input(input: &str) -> bool {
    let n = input.len();
    (MIN_INPUT_LEN..=MAX_INPUT_LEN).contains(&n) && input.bytes().all(|b| b.is_ascii_lowercase())
}

fn prior_score(rank: usize) -> f64 {
    1.0 / (1.0 + PRIOR_SLOPE * rank as f64)
}

fn habit_boost(effective_score: f64) -> f64 {
    if effective_score < MIN_EFFECTIVE_SCORE {
        0.0
    } else {
        BOOST_WEIGHT * (1.0 + (effective_score - 1.0)).ln()
    }
}

#[derive(Debug, Default)]
pub struct Ranker {
    /// raw_input -> (candidate_text -> Entry)
    by_input: HashMap<String, HashMap<String, Entry>>,
    dirty: bool,
}

impl Ranker {
    pub fn new() -> Self {
        Self::default()
    }

    /// 该输入串是否存在至少一条达到门槛(或已记录)的习惯。
    /// 没有记录时调用方完全不必跨页拉取候选,冷路径零开销。
    pub fn has_active_habit(&self, input: &str, now: u64) -> bool {
        if !eligible_input(input) {
            return false;
        }
        self.by_input
            .get(input)
            .is_some_and(|m| m.values().any(|e| e.effective_score(now) >= MIN_EFFECTIVE_SCORE))
    }

    /// 记录一次完整上屏选择。返回是否发生了有效记录。
    pub fn record(&mut self, input: &str, text: &str, now: u64) -> bool {
        if !eligible_input(input) || text.is_empty() || text.contains('\t') || text.contains('\n') {
            return false;
        }
        let map = self.by_input.entry(input.to_string()).or_default();
        match map.get_mut(text) {
            Some(e) => {
                e.score = e.effective_score(now) + 1.0;
                e.last_ts = now;
                e.count = e.count.saturating_add(1);
            }
            None => {
                map.insert(text.to_string(), Entry { score: 1.0, last_ts: now, count: 1 });
            }
        }
        self.dirty = true;
        self.prune_if_needed(now);
        true
    }

    /// 对候选列表重排,返回 `(新候选列表, 新位置 → 原引擎全局序号)`。
    /// 仅取前 `page_size` 个返回给第 0 页展示。
    pub fn rerank(&self, input: &str, pool: &[Cand], page_size: usize, now: u64) -> (Vec<Cand>, Vec<usize>) {
        if pool.is_empty() || page_size == 0 {
            return (Vec::new(), Vec::new());
        }
        let Some(habits) = self.by_input.get(input) else {
            let take = pool.len().min(page_size);
            return (pool[..take].to_vec(), (0..take).collect());
        };
        let mut scored: Vec<(usize, f64)> = pool
            .iter()
            .enumerate()
            .map(|(idx, c)| {
                let boost = habits.get(&c.text).map(|e| habit_boost(e.effective_score(now))).unwrap_or(0.0);
                (idx, prior_score(idx) + boost)
            })
            .collect();
        // 分数高者在前;同分(或接近同分)严格保持引擎原始顺序
        scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let take = scored.len().min(page_size);
        let mut cands = Vec::with_capacity(take);
        let mut mapping = Vec::with_capacity(take);
        for (orig_idx, _) in scored.into_iter().take(take) {
            cands.push(pool[orig_idx].clone());
            mapping.push(orig_idx);
        }
        (cands, mapping)
    }

    pub fn len(&self) -> usize {
        self.by_input.values().map(|m| m.len()).sum()
    }

    /// 若有未落盘的更新,序列化并返回文本同时清除 dirty 标记(让调用方在锁外写盘)。
    pub fn take_dirty_snapshot(&mut self) -> Option<String> {
        if !self.dirty {
            return None;
        }
        self.dirty = false;
        Some(self.render())
    }

    fn prune_if_needed(&mut self, now: u64) {
        let total = self.len();
        if total <= MAX_ENTRIES {
            return;
        }
        let mut all: Vec<(String, String, f64)> = Vec::with_capacity(total);
        for (inp, m) in &self.by_input {
            for (txt, e) in m {
                all.push((inp.clone(), txt.clone(), e.effective_score(now)));
            }
        }
        all.sort_by(|a, b| a.2.total_cmp(&b.2));
        let drop_n = total - MAX_ENTRIES;
        for (inp, txt, _) in all.into_iter().take(drop_n) {
            if let Some(m) = self.by_input.get_mut(&inp) {
                m.remove(&txt);
                if m.is_empty() {
                    self.by_input.remove(&inp);
                }
            }
        }
    }

    pub fn parse(text: &str) -> Self {
        let mut r = Ranker::new();
        for line in text.lines() {
            let line = line.trim_start_matches('\u{feff}').trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut cols = line.split('\t');
            let (Some(input), Some(word), Some(score), Some(ts), Some(cnt)) =
                (cols.next(), cols.next(), cols.next(), cols.next(), cols.next())
            else {
                continue;
            };
            if !eligible_input(input) || word.is_empty() {
                continue;
            }
            let (Ok(score), Ok(last_ts), Ok(count)) = (score.parse::<f64>(), ts.parse::<u64>(), cnt.parse::<u32>()) else {
                continue;
            };
            if !score.is_finite() || score <= 0.0 {
                continue;
            }
            r.by_input
                .entry(input.to_string())
                .or_default()
                .insert(word.to_string(), Entry { score, last_ts, count });
        }
        r
    }

    pub fn render(&self) -> String {
        let mut rows: Vec<(&str, &str, &Entry)> = Vec::new();
        for (inp, m) in &self.by_input {
            for (word, e) in m {
                rows.push((inp.as_str(), word.as_str(), e));
            }
        }
        rows.sort_by(|a, b| a.0.cmp(b.0).then_with(|| b.2.score.total_cmp(&a.2.score)).then_with(|| a.1.cmp(b.1)));
        let mut out = String::from("# TypeInput 候选习惯表(input\\ttext\\tscore\\tlast_ts\\tcount)\n");
        for (inp, word, e) in rows {
            out.push_str(&format!("{inp}\t{word}\t{:.4}\t{}\t{}\n", e.score, e.last_ts, e.count));
        }
        out
    }

    pub fn load(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(_) => Self::new(),
        }
    }

    pub fn write_atomic(path: &Path, content: &str) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let temp = path.with_extension(format!("tsv.{}.tmp", std::process::id()));
        std::fs::write(&temp, content)?;
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH};
        let from: Vec<u16> = temp.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
        let to: Vec<u16> = path.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            MoveFileExW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr()), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)
                .map_err(std::io::Error::other)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cands(words: &[&str]) -> Vec<Cand> {
        words.iter().map(|w| Cand { text: (*w).into(), comment: String::new() }).collect()
    }

    #[test]
    fn single_selection_does_not_jump_to_front() {
        let mut r = Ranker::new();
        let pool = cands(&["审美", "什么", "说明", "生命", "司马"]);
        let t0 = 1_700_000_000;
        r.record("sm", "什么", t0);
        // 只选 1 次:不激活重排,排名完全不动
        assert!(!r.has_active_habit("sm", t0));
        let (out, map) = r.rerank("sm", &pool, 5, t0);
        assert_eq!(out[0].text, "审美");
        assert_eq!(map, vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn repeated_selections_gradually_promote_candidate() {
        let mut r = Ranker::new();
        let pool = cands(&["审美", "说明", "什么", "生命", "司马"]);
        let t0 = 1_700_000_000;

        // 第 1 次选"什么"(原排第 3):不动
        r.record("sm", "什么", t0);
        let (out, _) = r.rerank("sm", &pool, 5, t0);
        assert_eq!(out[0].text, "审美");
        assert_eq!(out[2].text, "什么");

        // 第 2 次选"什么":升到第 2(先靠近,不一下跳顶)
        r.record("sm", "什么", t0 + 10);
        assert!(r.has_active_habit("sm", t0 + 10));
        let (out, map) = r.rerank("sm", &pool, 5, t0 + 10);
        assert_eq!(out[0].text, "审美");
        assert_eq!(out[1].text, "什么");
        assert_eq!(map[1], 2);

        // 第 3 次选"什么":升到第 1
        r.record("sm", "什么", t0 + 20);
        let (out, map) = r.rerank("sm", &pool, 5, t0 + 20);
        assert_eq!(out[0].text, "什么");
        assert_eq!(map[0], 2);
    }

    #[test]
    fn candidate_on_second_page_can_be_promoted_into_first_page() {
        let mut r = Ranker::new();
        let pool = cands(&["审美", "说明", "生命", "司马", "数码", "扫墓", "什么"]);
        let t0 = 1_700_000_000;
        for i in 0..5 {
            r.record("sm", "什么", t0 + i * 60);
        }
        let (out, map) = r.rerank("sm", &pool, 6, t0 + 300);
        assert_eq!(out.len(), 6);
        assert_eq!(out[0].text, "什么");
        assert_eq!(map[0], 6, "映射到引擎第 7 个(索引 6)");
    }

    #[test]
    fn old_habit_decays_over_time() {
        let mut r = Ranker::new();
        let pool = cands(&["审美", "什么"]);
        let t0 = 1_700_000_000;
        r.record("sm", "什么", t0);
        r.record("sm", "什么", t0 + 1);
        assert_eq!(r.rerank("sm", &pool, 2, t0 + 1).0[0].text, "什么");

        // 过 60 天不用:有效分 2.0 * 0.25 = 0.5 < 1.8,自然退回原顺序
        let later = t0 + 60 * 86400;
        assert!(!r.has_active_habit("sm", later));
        assert_eq!(r.rerank("sm", &pool, 2, later).0[0].text, "审美");
    }

    #[test]
    fn tsv_roundtrip_and_bom() {
        let mut r = Ranker::new();
        r.record("sm", "什么", 100);
        r.record("sm", "什么", 200);
        let text = format!("\u{feff}{}", r.render());
        let loaded = Ranker::parse(&text);
        assert_eq!(loaded.len(), 1);
        assert!(loaded.has_active_habit("sm", 200));
    }

    #[test]
    fn rejects_single_char_and_non_alpha_inputs() {
        let mut r = Ranker::new();
        assert!(!r.record("a", "啊", 100));
        assert!(!r.record("sm1", "什么", 100));
        assert!(!r.record("abcdefghijklmnopq", "长句", 100));
        assert_eq!(r.len(), 0);
    }
}
