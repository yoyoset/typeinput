//! 错打纠正(纯函数部分):变体生成、音节剪枝、提议打分。不碰引擎,可以脱离 Windows 单元测试。
//!
//! 问题:`nihap`(相邻键)、`zhognguo`(颠倒)、`shurtufa`(多按)、`nihoa`(少按)。
//! 做法(数字来自 tools/typo_explore.py + typo_policy.py,240 条合成错打 + 240 条正确输入,真实 librime):
//!   1. 对输入做**一次编辑**:相邻颠倒、替换成键盘相邻键、删一个字母、补一个字母;
//!   2. **音节剪枝**:变体必须能完整切成合法拼音音节,否则丢掉(微秒级,把几百个变体砍到几十个);
//!   3. 用引擎打分:对每个变体取引擎首选 `lookup(变体)`,按词频比较"纠正词"和"原首选"。
//!
//!   打分:score(纠正词) = log10(权重+1) − λ·编辑代价,s0 = log10(原首选权重+1);提议条件 score > s0 + margin。
//!
//!   实测:基线首选正确率 9%;λ=1、margin=0、取前 2 个提议 → 85%~88% 的错打能被找回,
//!   正确输入上多出提议的只有 3%(提议是**追加**候选,不替换用户输入,所以这 3% 只是多一两个候选)。
//!
//! 已知限制(显式列出):
//!   - 评测样本是 2~4 字的常用词、单次错打;长句、一句里多处错打没有评测过,所以输入长度限制在 `max_len` 内;
//!   - 样本偏向常用词(目标词权重 ≥ 5000),生僻词的找回率会比数字低;
//!   - 只处理小写字母输入(英文模式、大写、带符号的输入一律不纠正)。

use std::collections::HashMap;

use crate::syllables::SYLLABLES;

/// 一次编辑的"手滑"代价:颠倒/相邻键 1.0,多按/少按 1.5。
const COST_SWAP: f32 = 1.0;
const COST_SUB: f32 = 1.0;
const COST_DEL: f32 = 1.5;
const COST_INS: f32 = 1.5;

const QWERTY: [&str; 3] = ["qwertyuiop", "asdfghjkl", "zxcvbnm"];

/// QWERTY 上与 `c` 相邻的键(含斜对角,按网格近似;评测用的就是这个定义)。
pub fn neighbors(c: char) -> Vec<char> {
    let pos = |ch: char| -> Option<(i32, i32)> {
        QWERTY.iter().enumerate().find_map(|(r, row)| row.find(ch).map(|c| (r as i32, c as i32)))
    };
    let Some((r, col)) = pos(c) else { return Vec::new() };
    let mut out = Vec::new();
    for (r2, row) in QWERTY.iter().enumerate() {
        for (c2, o) in row.chars().enumerate() {
            let (dr, dc) = ((r - r2 as i32).abs(), (col - c2 as i32).abs());
            if o != c && dr <= 1 && dc <= 1 {
                out.push(o);
            }
        }
    }
    out
}

fn is_syllable(s: &str) -> bool {
    // 表已排序(生成脚本 sorted),用二分
    SYLLABLES.binary_search(&s).is_ok()
}

/// `s` 能否完整切成合法音节(动态规划)。空串返回 true。
pub fn segmentable(s: &str) -> bool {
    let b = s.as_bytes();
    if !b.iter().all(|c| c.is_ascii_lowercase()) {
        return false;
    }
    let n = b.len();
    let mut ok = vec![false; n + 1];
    ok[0] = true;
    for i in 0..n {
        if !ok[i] {
            continue;
        }
        for j in i + 1..=(i + 6).min(n) {
            if is_syllable(&s[i..j]) {
                ok[j] = true;
            }
        }
    }
    ok[n]
}

#[derive(Debug, Clone, PartialEq)]
pub struct Variant {
    pub text: String,
    pub cost: f32,
}

/// 一次编辑的变体(去重、只保留能完整切成音节的),按代价再按字典序排好,结果稳定可复现。
pub fn variants(s: &str) -> Vec<Variant> {
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len();
    let mut best: HashMap<String, f32> = HashMap::new();
    let mut add = |v: Vec<char>, cost: f32| {
        let t: String = v.into_iter().collect();
        if t != s && segmentable(&t) {
            let e = best.entry(t).or_insert(cost);
            if cost < *e {
                *e = cost;
            }
        }
    };
    for i in 0..n.saturating_sub(1) {
        let mut v = chars.clone();
        v.swap(i, i + 1);
        add(v, COST_SWAP);
    }
    for i in 0..n {
        for nb in neighbors(chars[i]) {
            let mut v = chars.clone();
            v[i] = nb;
            add(v, COST_SUB);
        }
    }
    for i in 0..n {
        let mut v = chars.clone();
        v.remove(i);
        add(v, COST_DEL);
    }
    for i in 0..=n {
        for ch in 'a'..='z' {
            let mut v = chars.clone();
            v.insert(i, ch);
            add(v, COST_INS);
        }
    }
    let mut out: Vec<Variant> = best.into_iter().map(|(text, cost)| Variant { text, cost }).collect();
    out.sort_by(|a, b| a.cost.partial_cmp(&b.cost).unwrap().then_with(|| a.text.cmp(&b.text)));
    out
}

/// 词频表:词 → 权重。用来判断"这个候选是不是一个常见词"以及比较强弱。
#[derive(Debug, Default)]
pub struct WordTable {
    map: HashMap<String, u32>,
    max: u32,
}

impl WordTable {
    /// 解析 `词 TAB 权重` 的文本;忽略空行、`#` 注释、坏行;低于 `min_weight` 的丢掉。
    pub fn parse(text: &str, min_weight: u32) -> WordTable {
        let mut t = WordTable::default();
        for line in text.lines() {
            let line = line.trim_start_matches('\u{feff}');
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut it = line.split('\t');
            if let (Some(w), Some(wt)) = (it.next(), it.next().and_then(|x| x.trim().parse::<u32>().ok())) {
                if wt >= min_weight && !w.is_empty() {
                    let e = t.map.entry(w.to_string()).or_insert(0);
                    *e = (*e).max(wt);
                    t.max = t.max.max(wt);
                }
            }
        }
        t
    }

    pub fn weight(&self, w: &str) -> u32 {
        self.map.get(w).copied().unwrap_or(0)
    }

    pub fn max_weight(&self) -> u32 {
        self.max
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct Params {
    pub lambda: f32,
    pub margin: f32,
    /// 最多返回几个提议。
    pub k: usize,
    /// 最多向引擎查询几个变体(按代价从小到大取;单次查询要打若干个键,必须设上限)。
    pub max_variants: usize,
    pub min_len: usize,
    pub max_len: usize,
}

impl Default for Params {
    fn default() -> Self {
        Params { lambda: 1.0, margin: 0.0, k: 2, max_variants: 60, min_len: 3, max_len: 12 }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Proposal {
    pub text: String,
    pub score: f32,
}

fn lg(w: u32) -> f32 {
    ((w as f32) + 1.0).log10()
}

/// 给输入 `input` 生成纠正提议。`existing` 是用户**已经看得到**的候选文字(当前页),
/// 提议必须比其中最强的词还强才有意义(页里已经有强词,用户直接就能选到,不需要再提议);
/// 调用方在引擎的首选没有覆盖全部输入时应传空切片——那样的候选不是对整个输入的解释。
/// `lookup(变体)` 返回引擎对该变体的首选候选文字;`cancel()` 返回 true 时立刻停止(用户又按键了)。
pub fn propose(
    input: &str,
    existing: &[String],
    words: &WordTable,
    p: &Params,
    lookup: &mut dyn FnMut(&str) -> Option<String>,
    cancel: &dyn Fn() -> bool,
) -> Vec<Proposal> {
    let n = input.len();
    if n < p.min_len || n > p.max_len || !input.bytes().all(|c| c.is_ascii_lowercase()) || words.is_empty() {
        return Vec::new();
    }
    // 单个合法音节(jiu、shi、hui……)没有上下文可判断:评测只覆盖 2~4 字的词,单字又不在词频表里(首选权重记 0,
    // 任何词都能"赢"),实际使用中就出现了对正确输入追加"嫉妒/机遇"这类噪声。单音节一律不纠。
    if is_syllable(input) {
        return Vec::new();
    }
    let s0 = lg(existing.iter().map(|t| words.weight(t)).max().unwrap_or(0));
    // 上界剪枝:连词表里权重最大的词、按最小代价算,都赢不了原首选,就一次引擎都不用查
    // (正确输入的首选通常是常见词,这条让绝大多数正确输入零开销)
    let min_cost = COST_SWAP.min(COST_SUB);
    if lg(words.max_weight()) - p.lambda * min_cost <= s0 + p.margin {
        return Vec::new();
    }
    let mut best: HashMap<String, f32> = HashMap::new();
    for v in variants(input).into_iter().take(p.max_variants) {
        if cancel() {
            return Vec::new();
        }
        let Some(tv) = lookup(&v.text) else { continue };
        if existing.contains(&tv) || tv.chars().count() < 2 {
            continue;
        }
        let w = words.weight(&tv);
        if w == 0 {
            continue;
        }
        let score = lg(w) - p.lambda * v.cost;
        if score > s0 + p.margin {
            let e = best.entry(tv).or_insert(score);
            if score > *e {
                *e = score;
            }
        }
    }
    let mut out: Vec<Proposal> = best.into_iter().map(|(text, score)| Proposal { text, score }).collect();
    out.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap().then_with(|| a.text.cmp(&b.text)));
    out.truncate(p.k);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syllable_table_is_sorted_for_binary_search() {
        assert!(SYLLABLES.windows(2).all(|w| w[0] < w[1]), "生成脚本必须输出有序、无重复的表");
        assert!(is_syllable("zhuang") && is_syllable("lve") && !is_syllable("n") && !is_syllable("zhh"));
    }

    #[test]
    fn segmentation() {
        assert!(segmentable("nihao"));
        assert!(segmentable("zhongguo"));
        assert!(segmentable("xian")); // xian 或 xi an,都合法
        assert!(segmentable(""));
        assert!(!segmentable("nihap"));
        assert!(!segmentable("zhognguo"));
        assert!(!segmentable("Nihao"), "大写不算");
        assert!(!segmentable("ni hao"), "带空格不算");
    }

    #[test]
    fn neighbors_of_keys() {
        let n = neighbors('f');
        for c in ['d', 'g', 'r', 't', 'c', 'v'] {
            assert!(n.contains(&c), "f 的邻键应含 {c}: {n:?}");
        }
        assert!(!n.contains(&'f') && !n.contains(&'p'));
        assert!(neighbors('1').is_empty());
    }

    #[test]
    fn variants_cover_each_error_kind_and_are_pruned() {
        let has = |s: &str, t: &str| variants(s).iter().any(|v| v.text == t);
        assert!(has("zhognguo", "zhongguo"), "颠倒");
        assert!(has("nihap", "nihao"), "相邻键 p→o");
        assert!(has("shurtufa", "shurufa"), "多按 t");
        assert!(has("nihoa", "nihao"), "颠倒(少按的另一种表现)");
        assert!(has("nhao", "nihao"), "少按 i");
        // 每个变体都必须能完整切成音节,且不含原串
        for v in variants("nihap") {
            assert!(segmentable(&v.text) && v.text != "nihap");
        }
    }

    #[test]
    fn variants_are_deduplicated_sorted_and_cost_is_minimal() {
        let vs = variants("nihoa");
        let texts: Vec<&str> = vs.iter().map(|v| v.text.as_str()).collect();
        let mut sorted = texts.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(texts.len(), sorted.len(), "不能有重复变体");
        assert!(vs.windows(2).all(|w| w[0].cost <= w[1].cost), "按代价升序");
        // nihao 既能由"颠倒 oa→ao"(1.0)得到,也可能由别的编辑得到,取最小代价
        assert_eq!(vs.iter().find(|v| v.text == "nihao").unwrap().cost, COST_SWAP);
    }

    #[test]
    fn word_table_parse() {
        let t = WordTable::parse("\u{feff}# c\n你好\t5000\n你好\t9000\n低频\t10\n坏行\n词\tx\n", 100);
        assert_eq!(t.weight("你好"), 9000, "同词取最大权重");
        assert_eq!(t.weight("低频"), 0, "低于下限的丢掉");
        assert_eq!(t.weight("没有"), 0);
        assert_eq!(t.max_weight(), 9000);
        assert_eq!(t.len(), 1);
    }

    fn table() -> WordTable {
        WordTable::parse("你好\t200000\n中国\t900000\n输入法\t80000\n你哈\t120\n", 100)
    }

    /// 假引擎:变体 → 首选词。
    fn fake(map: &'static [(&'static str, &'static str)]) -> impl FnMut(&str) -> Option<String> {
        move |v: &str| map.iter().find(|(k, _)| *k == v).map(|(_, t)| t.to_string())
    }

    #[test]
    fn typo_gets_a_correction() {
        let words = table();
        let mut lookup = fake(&[("nihao", "你好"), ("nihai", "你还")]);
        // 原首选 "你哈啤" 不是已知词(权重 0)
        let ps = propose("nihap", &["你哈啤".to_string()], &words, &Params::default(), &mut lookup, &|| false);
        assert_eq!(ps.first().map(|p| p.text.as_str()), Some("你好"), "{ps:?}");
    }

    #[test]
    fn correct_input_gets_no_proposal_for_a_strong_top0() {
        let words = table();
        // 原首选是最强词(权重等于表内最大):上界剪枝,一次引擎都不查
        let mut calls = 0;
        let mut lookup = |_: &str| {
            calls += 1;
            Some("中国".to_string())
        };
        let ps = propose("zhongguo", &["中国".to_string()], &words, &Params::default(), &mut lookup, &|| false);
        assert!(ps.is_empty());
        assert_eq!(calls, 0, "强首选不应该触发任何引擎查询");
    }

    #[test]
    fn weaker_variant_does_not_displace_a_stronger_original() {
        let words = table();
        // 原首选"你好"权重 200000;变体首选"输入法"权重 80000 更弱 → 不提议
        let mut lookup = fake(&[("nihaa", "输入法")]);
        let ps = propose("nihao", &["你好".to_string()], &words, &Params::default(), &mut lookup, &|| false);
        assert!(ps.is_empty(), "{ps:?}");
    }

    #[test]
    fn single_syllable_input_is_never_corrected() {
        // 回归:真实使用里 jiu(首选"就")被追加了"嫉妒、机遇",shi/hui/zai 同理
        let words = table();
        let mut never = |_: &str| -> Option<String> { panic!("单音节不该查询引擎") };
        for input in ["jiu", "shi", "hui", "zai", "zhuang", "wo"] {
            assert!(propose(input, &["就".to_string()], &words, &Params::default(), &mut never, &|| false).is_empty(), "{input}");
        }
        // 两个音节的就照常处理
        let mut lookup = fake(&[("nihao", "你好")]);
        assert!(!propose("nihap", &[], &words, &Params::default(), &mut lookup, &|| false).is_empty());
    }

    #[test]
    fn a_strong_word_anywhere_on_the_page_suppresses_proposals() {
        // 回归:tongxe 的当前页里"同学"排第 2,首选是不成词的"通过邪恶";旧逻辑只比首选,于是追加了无关的"痛割"
        let words = WordTable::parse("同学	90000
痛割	2000
", 100);
        let mut lookup = fake(&[("tongxue", "同学"), ("tongge", "痛割")]);
        let page = vec!["通过邪恶".to_string(), "同学".to_string(), "通行".to_string()];
        let ps = propose("tongxe", &page, &words, &Params::default(), &mut lookup, &|| false);
        assert!(ps.is_empty(), "页里已有强词,不该再提议: {ps:?}");
        // 页里没有强词时才提议(比如引擎的首选只覆盖了部分输入,调用方传空切片)
        let ps = propose("tongxe", &[], &words, &Params::default(), &mut lookup, &|| false);
        assert_eq!(ps.first().map(|p| p.text.as_str()), Some("同学"));
    }

    #[test]
    fn edit_cost_matters() {
        let words = WordTable::parse("甲乙\t100000\n丙丁\t100000\n", 100);
        // 同样权重时,代价 1.0(颠倒)的变体胜过代价 1.5(多按)的
        let mut lookup = |v: &str| match v {
            "nihao" => Some("甲乙".to_string()),    // 由 nihoa 颠倒得到,代价 1.0
            "niha" => Some("丙丁".to_string()),     // 多按了 o,删掉它,代价 1.5
            _ => None,
        };
        let ps = propose("nihoa", &[], &words, &Params { k: 2, ..Params::default() }, &mut lookup, &|| false);
        assert_eq!(ps.iter().map(|p| p.text.as_str()).collect::<Vec<_>>(), vec!["甲乙", "丙丁"]);
    }

    #[test]
    fn bounds_cancel_and_limits() {
        let words = table();
        let p = Params::default();
        let mut never = |_: &str| -> Option<String> { panic!("不该查询") };
        assert!(propose("ab", &[], &words, &p, &mut never, &|| false).is_empty(), "太短");
        assert!(propose("abcdefghijklm", &[], &words, &p, &mut never, &|| false).is_empty(), "太长");
        assert!(propose("Nihap", &[], &words, &p, &mut never, &|| false).is_empty(), "大写不处理");
        assert!(propose("nihap", &[], &WordTable::default(), &p, &mut never, &|| false).is_empty(), "没有词频表");
        // 取消:用户又按键了,立刻放弃
        let mut lookup = fake(&[("nihao", "你好")]);
        assert!(propose("nihap", &[], &words, &p, &mut lookup, &|| true).is_empty());
        // max_variants 限制查询次数
        let mut calls = 0;
        let mut counting = |_: &str| {
            calls += 1;
            None
        };
        propose("nihap", &[], &words, &Params { max_variants: 3, ..Params::default() }, &mut counting, &|| false);
        assert_eq!(calls, 3);
    }
}
