//! 引擎层:对 Rime 引擎的一层薄适配(v2 方案 §4.2)。
//!
//! 上层(server)只依赖 [`Engine`] trait。当前实现是 [`rime::RimeEngine`],直接加载小狼毫自带的
//! rime.dll(librime 1.13.1)走 C API;以后换 Yune 等引擎只需要再写一个实现。
//! 纯函数部分(按键映射 [`keymap`]、配置解析 [`config`])不依赖 Windows,可以直接单元测试。

pub mod config;
pub mod keymap;
pub mod rime;

pub use proto::Cand;

pub type SessionId = usize;

/// 某一刻引擎的显示状态:预编辑 + 当前页候选。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Snapshot {
    pub preedit: String,
    /// 光标在 preedit 里的字节偏移。
    pub caret: usize,
    pub cands: Vec<Cand>,
    pub highlighted: usize,
    pub page: usize,
    pub last_page: bool,
}

pub trait Engine {
    fn create_session(&mut self) -> Option<SessionId>;
    fn destroy_session(&mut self, sid: SessionId);
    /// 返回引擎是否处理了这个键(true=应当被输入法吃掉)。
    fn process_key(&mut self, sid: SessionId, keysym: i32, mask: i32) -> bool;
    /// 取走待上屏文本(取一次就没了)。
    fn take_commit(&mut self, sid: SessionId) -> Option<String>;
    /// 当前显示状态;没有在组词则 None。
    fn snapshot(&mut self, sid: SessionId) -> Option<Snapshot>;
    fn clear(&mut self, sid: SessionId);
    /// 选当前页第 index 个候选(0 起)。
    fn select_on_page(&mut self, sid: SessionId, index: usize) -> bool;
    fn select_schema(&mut self, sid: SessionId, schema: &str) -> bool;
}
