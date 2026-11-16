//! Windows 按键 → Rime(X11 keysym + 修饰掩码)的映射。纯函数。
//!
//! tip 负责按当前键盘布局算出 `ch`(Unicode 字符),这里只做"哪些键交给引擎、怎么表示"的决定。
//! 约定:拿不准就不交给引擎(返回 None),应用照常收到这个键——宁可漏吃也不误吞。

use proto::{MOD_ALT, MOD_CAPS, MOD_CTRL, MOD_RELEASE, MOD_SHIFT};

pub const RIME_SHIFT: i32 = 1 << 0;
pub const RIME_LOCK: i32 = 1 << 1;
pub const RIME_CONTROL: i32 = 1 << 2;
pub const RIME_ALT: i32 = 1 << 3;
pub const RIME_RELEASE: i32 = 1 << 30;

pub fn mask_of(mods: u8) -> i32 {
    let mut m = 0;
    if mods & MOD_SHIFT != 0 {
        m |= RIME_SHIFT;
    }
    if mods & MOD_CAPS != 0 {
        m |= RIME_LOCK;
    }
    if mods & MOD_CTRL != 0 {
        m |= RIME_CONTROL;
    }
    if mods & MOD_ALT != 0 {
        m |= RIME_ALT;
    }
    if mods & MOD_RELEASE != 0 {
        m |= RIME_RELEASE;
    }
    m
}

/// 返回 (keysym, mask);None 表示这个键不交给引擎。
pub fn map_key(vk: u32, ch: u32, mods: u8) -> Option<(i32, i32)> {
    let mask = mask_of(mods);
    // 修饰键本身(左右区分):Rime 用 Shift 单击等规则切换中英文,所以要转发,包括释放事件
    let modifier = match vk {
        0x10 | 0xA0 => Some(0xffe1), // Shift_L(不区分左右时按左处理)
        0xA1 => Some(0xffe2),        // Shift_R
        0x11 | 0xA2 => Some(0xffe3), // Control_L
        0xA3 => Some(0xffe4),        // Control_R
        0x12 | 0xA4 => Some(0xffe9), // Alt_L
        0xA5 => Some(0xffea),        // Alt_R
        0x14 => Some(0xffe5),        // Caps_Lock
        _ => None,
    };
    if let Some(k) = modifier {
        return Some((k, mask));
    }
    let named = match vk {
        0x08 => Some(0xff08), // BackSpace
        0x09 => Some(0xff09), // Tab
        0x0D => Some(0xff0d), // Return
        0x1B => Some(0xff1b), // Escape
        0x20 => Some(0x20),   // space
        0x21 => Some(0xff55), // Page_Up
        0x22 => Some(0xff56), // Page_Down
        0x23 => Some(0xff57), // End
        0x24 => Some(0xff50), // Home
        0x25 => Some(0xff51), // Left
        0x26 => Some(0xff52), // Up
        0x27 => Some(0xff53), // Right
        0x28 => Some(0xff54), // Down
        0x2E => Some(0xffff), // Delete
        0x70..=0x7B => Some(0xffbe + (vk as i32 - 0x70)), // F1..F12
        _ => None,
    };
    if let Some(k) = named {
        return Some((k, mask));
    }
    // 可打印 ASCII:直接用字符本身(已经包含了 Shift / CapsLock 的效果,如 'A'、'!')
    if (0x21..0x7f).contains(&ch) {
        return Some((ch as i32, mask));
    }
    // Ctrl+字母 时 ch 是控制字符(1..26),退回到 vk 的字母
    if mods & MOD_CTRL != 0 && (0x41..=0x5A).contains(&vk) {
        return Some((vk as i32 + 0x20, mask));
    }
    // 小键盘数字 0x60..0x69 在 ch 里已经是 '0'..'9'(NumLock 开)——上面已覆盖
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_use_the_produced_char() {
        assert_eq!(map_key(0x41, 'a' as u32, 0), Some(('a' as i32, 0)));
        assert_eq!(map_key(0x41, 'A' as u32, MOD_SHIFT), Some(('A' as i32, RIME_SHIFT)));
        assert_eq!(map_key(0x41, 'A' as u32, MOD_CAPS), Some(('A' as i32, RIME_LOCK)));
    }

    #[test]
    fn punctuation_and_digits_use_char() {
        assert_eq!(map_key(0xBC, ',' as u32, 0), Some((',' as i32, 0)));
        assert_eq!(map_key(0x31, '!' as u32, MOD_SHIFT), Some(('!' as i32, RIME_SHIFT)));
        assert_eq!(map_key(0x31, '1' as u32, 0), Some(('1' as i32, 0)));
    }

    #[test]
    fn named_keys() {
        assert_eq!(map_key(0x20, ' ' as u32, 0), Some((0x20, 0)));
        assert_eq!(map_key(0x0D, 13, 0), Some((0xff0d, 0)));
        assert_eq!(map_key(0x08, 8, 0), Some((0xff08, 0)));
        assert_eq!(map_key(0x1B, 27, 0), Some((0xff1b, 0)));
        assert_eq!(map_key(0x70, 0, 0), Some((0xffbe, 0)));
        assert_eq!(map_key(0x7B, 0, 0), Some((0xffc9, 0))); // F12
        assert_eq!(map_key(0x28, 0, 0), Some((0xff54, 0)));
    }

    #[test]
    fn release_event_keeps_modifier_identity() {
        assert_eq!(map_key(0xA0, 0, MOD_RELEASE), Some((0xffe1, RIME_RELEASE)));
        assert_eq!(map_key(0xA1, 0, MOD_SHIFT | MOD_RELEASE), Some((0xffe2, RIME_SHIFT | RIME_RELEASE)));
    }

    #[test]
    fn ctrl_letter_falls_back_to_vk() {
        // Ctrl+A 时 ch 是 0x01
        assert_eq!(map_key(0x41, 1, MOD_CTRL), Some(('a' as i32, RIME_CONTROL)));
    }

    #[test]
    fn unknown_keys_are_not_forwarded() {
        assert_eq!(map_key(0x5B, 0, 0), None); // 左 Win
        assert_eq!(map_key(0xE5, 0, 0), None); // VK_PROCESSKEY
        assert_eq!(map_key(0x41, 0x4F60, 0), None); // 非 ASCII 字符不交给引擎
    }
}
