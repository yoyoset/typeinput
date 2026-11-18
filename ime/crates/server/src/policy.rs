//! 按键策略:标点怎么处理。纯函数,不碰引擎,单测覆盖所有分支。
//!
//! 为什么单独一层:这些规则是**产品行为**(用户实测反馈出来的),不是引擎知识。
//! 放在 server 的策略层,换 schema / 换引擎都不用改;写成纯函数才能把每种组合都测到。
//! (见 docs/lessons.md "标点更容易触发退格失效" 与 "punct = auto" 的来龙去脉。)

use engine::config::PunctMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PunctAction {
    /// 原样交给应用(引擎完全不参与)。
    Literal,
    /// 交给引擎(中文标点;组词中则由引擎先上屏候选)。
    Engine,
}

/// 决定一个标点键的去向。
///
/// - `composing`:引擎里有输入(正在组词)。
/// - `ascii_mode`:当前是英文模式(Shift 切过去的)。
/// - `last_char`:应用里光标前最后一个字符(数字后面保持半角,IP/小数/时间)。
pub fn punct_action(mode: PunctMode, composing: bool, ascii_mode: bool, last_char: Option<char>) -> PunctAction {
    match mode {
        PunctMode::Ascii => PunctAction::Literal,
        PunctMode::Chinese => PunctAction::Engine,
        PunctMode::Auto => {
            if composing {
                // 组词中交给引擎:它会把候选上屏,再接中文标点(ni. → 你。)
                PunctAction::Engine
            } else if ascii_mode || last_char.map(|c| c.is_ascii_digit()).unwrap_or(false) {
                // 英文模式,或者紧跟在数字后面(IP、小数、时间、千分位)
                PunctAction::Literal
            } else {
                PunctAction::Engine
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_mode_is_always_literal() {
        for composing in [false, true] {
            assert_eq!(punct_action(PunctMode::Ascii, composing, false, Some('好')), PunctAction::Literal);
            assert_eq!(punct_action(PunctMode::Ascii, composing, true, Some('1')), PunctAction::Literal);
        }
    }

    #[test]
    fn chinese_mode_is_always_the_engine() {
        for composing in [false, true] {
            assert_eq!(punct_action(PunctMode::Chinese, composing, false, Some('1')), PunctAction::Engine);
        }
    }

    #[test]
    fn auto_follows_the_mode_and_the_number_rule() {
        // 中文模式、中文文字之后 → 中文标点
        assert_eq!(punct_action(PunctMode::Auto, false, false, Some('好')), PunctAction::Engine);
        // 英文模式 → 半角
        assert_eq!(punct_action(PunctMode::Auto, false, true, Some('好')), PunctAction::Literal);
        // 数字后面 → 半角(IP / 小数 / 时间)
        assert_eq!(punct_action(PunctMode::Auto, false, false, Some('2')), PunctAction::Literal);
        // 不知道光标前是什么(刚失焦/移动过光标)→ 保守走引擎
        assert_eq!(punct_action(PunctMode::Auto, false, false, None), PunctAction::Engine);
        // 组词中 → 引擎(候选 + 中文标点),这条优先于数字规则
        assert_eq!(punct_action(PunctMode::Auto, true, false, Some('2')), PunctAction::Engine);
    }
}
