//! 服务端核心:会话表 + "请求 → 应答 + 候选窗指令"。和管道、窗口、真实引擎都无关,
//! 引擎用 [`Engine`] trait 注入,所以可以用 mock 引擎直接单元测试(测试纪律:核心逻辑是纯函数/可独立测)。

use std::collections::HashMap;
use std::sync::Arc;

use engine::keymap::map_key;
use engine::typo::WordTable;
use engine::{Engine, Snapshot};
use engine::config::PunctMode;
use proto::{Cand, Request, Response, Status, Ui, TOGGLE_ASCII, TOGGLE_TRADITIONAL};

/// 纠错候选在候选窗里的注释(也用来在界面上区分它们不是引擎给的)。
pub const CORRECTION_COMMENT: &str = "纠错";

/// 需要 UI 线程执行的候选窗动作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiCmd {
    Show { ui: Ui, x: i32, y: i32, h: i32 },
    Hide,
}

/// 这些标点"像代码/地址,不像句子":可以让策略决定它们原样上屏,而不是变成中文标点。
///
/// 例外的两个是输入法的功能前缀,必须留给引擎:`` ` ``(反查)、`/`(万象符号菜单)。
/// Ctrl/Alt 组合也不碰。
fn punct_char(ch: u32, mods: u8) -> Option<char> {
    if mods & (proto::MOD_CTRL | proto::MOD_ALT) != 0 {
        return None;
    }
    let c = char::from_u32(ch)?;
    (c.is_ascii_punctuation() && !matches!(c, '`' | '/')).then_some(c)
}

struct Sess {
    engine_sid: Option<usize>,
    exe: String,
    last_ui: Option<Ui>,
    /// 上一次 snapshot 里首选是否覆盖了全部输入。
    last_covered: bool,
    /// tip 报告的光标矩形;None 表示这轮组词还没报告过位置,或应用要自己画候选(不需要我们画)。
    pos: Option<(i32, i32, i32)>,
    /// 每处理一次输入/选择/清空就加一;异步算出来的纠错只有在 gen 没变时才有效(用户没有再动过键盘)。
    gen: u64,
    /// 异步算出的纠错提议(已去掉当前页里已有的);输入一变就作废。
    corr: Vec<String>,
    /// 应用里**光标前最近的字符**(只用于标点策略:判断"是不是在数字后面")。
    /// 上屏的文字、原样交给应用的按键都记进来;退格退掉一个;方向键/失焦等会把它清空(不知道了)。
    /// 长度封顶,只用来回答"紧挨着光标的那个字是什么"。
    app_chars: Vec<char>,
    /// 第 0 页启用了习惯重排时的"展示序号 → 引擎全局序号"映射。
    rerank_map: Option<Vec<usize>>,
    /// 上一次组词时的原始按键串,用于完整上屏时记录习惯排序。
    last_raw: String,
}

/// `app_chars` 最多记这么多(只需要最后几个,封顶避免无界增长)。
const APP_HISTORY: usize = 64;

fn note_chars(s: &mut Sess, text: &str) {
    s.app_chars.extend(text.chars());
    let n = s.app_chars.len();
    if n > APP_HISTORY {
        s.app_chars.drain(..n - APP_HISTORY);
    }
}

pub struct Core<E: Engine> {
    /// 引擎可能还在后台部署(新账户首次启动实测要 ~19 秒),这段时间所有键都放行给应用。
    engine: Option<E>,
    schema: String,
    sessions: HashMap<u32, Sess>,
    next_id: u32,
    /// 当前显示着候选窗的会话。
    shown_by: Option<u32>,
    /// 预热好的备用引擎会话。实测新建会话+选方案要 ~110ms,放在按键路径上用户会感觉到卡;
    /// 所以应答发出之后在后台补一个,新连接直接领用。
    spare: Option<usize>,
    /// 错打纠正用的词频表(没有就不做纠正)和专用的探测会话:探测会话用来查"某个变体拼音的首选是什么",
    /// 绝不碰用户正在输入的那个会话。
    words: Option<Arc<WordTable>>,
    probe: Option<usize>,
    /// 标点策略。
    punct: PunctMode,
    /// 全局输入状态(中/英、简/繁)。所有会话共用:新会话创建时应用,切换时应用到所有会话。
    /// 引擎的选项是每会话一份,所以这份才是"用户在托盘上看到的那个状态"。
    status: Status,
    /// 状态持久化文件(None = 测试里不落盘)。
    state_path: Option<std::path::PathBuf>,
    /// 渐进式候选习惯重排器(不写进 Lua,在服务端按有效衰减频次与门槛重排第 0 页)。
    ranker: crate::ranker::Ranker,
    /// 习惯表持久化文件(None = 测试里不落盘)。
    rank_path: Option<std::path::PathBuf>,
}

/// 一次纠错计算任务:在 `gen` 这个时刻,会话的输入是 `input`,引擎首选是 `top0`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorrectionJob {
    pub session: u32,
    pub gen: u64,
    pub input: String,
    pub top0: String,
    /// 当前页所有候选的文字(用户已经看得到的)。
    pub page: Vec<String>,
    /// 首选候选是否覆盖了全部输入(来自引擎的 composition.sel_end)。引擎的首选可能只吃掉输入的前半截
    /// (如 `xuexiiao` 的首选"学习"只对应 `xuexi`,剩下的 `iao` 还留在预编辑里)——这种首选不能当成
    /// "完整的强词"去压制纠错。
    pub top0_covers_input: bool,
}

/// 万象的繁体输出由 s2t / s2hk / s2tw 三个开关表示(s2s 是简体),朙月拼音是 zh_simp(开=简体)。
const TRAD_OPTIONS: [&str; 3] = ["s2t", "s2hk", "s2tw"];

fn is_luna(schema: &str) -> bool {
    schema.starts_with("luna")
}

/// 从引擎会话读回真实状态。Shift 单击、方案里的快捷键(Ctrl+Shift+4 等)会**直接改引擎选项**,
/// 绕过我们的 Toggle;不回读的话,全局状态(托盘显示)就和实际模式不一致。
fn read_status<E: Engine>(eng: &mut E, sid: usize, schema: &str) -> Status {
    let ascii = eng.get_option(sid, "ascii_mode");
    let traditional = if is_luna(schema) {
        !eng.get_option(sid, "zh_simp")
    } else {
        TRAD_OPTIONS.iter().any(|o| eng.get_option(sid, o))
    };
    Status { ascii, traditional }
}

/// 简繁切换。万象的 s2s/s2t/s2hk/s2tw 是一组单选,但通过 API 设置时 librime 不会自动互斥,要自己把其它的关掉。
fn set_traditional<E: Engine>(eng: &mut E, sid: usize, schema: &str, on: bool) {
    if is_luna(schema) {
        eng.set_option(sid, "zh_simp", !on);
        return;
    }
    for o in TRAD_OPTIONS {
        eng.set_option(sid, o, on && o == "s2t");
    }
    eng.set_option(sid, "s2s", !on);
}

fn to_ui(s: Snapshot) -> Ui {
    Ui {
        preedit: s.preedit,
        caret: s.caret as u32,
        cands: s.cands,
        highlighted: s.highlighted as u32,
        page: s.page as u32,
        last_page: s.last_page,
    }
}

impl<E: Engine> Core<E> {
    pub fn new(schema: &str) -> Self {
        Core {
            engine: None,
            schema: schema.to_string(),
            sessions: HashMap::new(),
            next_id: 1,
            shown_by: None,
            spare: None,
            words: None,
            probe: None,
            punct: PunctMode::Auto,
            status: Status::default(),
            state_path: None,
            ranker: crate::ranker::Ranker::new(),
            rank_path: None,
        }
    }

    /// 注入习惯重排器与持久化路径(None = 不落盘)。
    pub fn set_ranker(&mut self, ranker: crate::ranker::Ranker, path: Option<std::path::PathBuf>) {
        self.ranker = ranker;
        self.rank_path = path;
    }

    /// 取出待落盘的习惯表快照(由后台防抖线程或优雅退出路径在锁外原子写盘)。
    pub fn take_ranker_flush(&mut self) -> Option<(std::path::PathBuf, String)> {
        let path = self.rank_path.clone()?;
        let content = self.ranker.take_dirty_snapshot()?;
        Some((path, content))
    }

    /// 标点策略(见 [`PunctMode`])。配置项 `punct`。
    pub fn set_punct(&mut self, mode: PunctMode) {
        self.punct = mode;
    }

    /// 热加载设置窗口允许在线修改的项。用户目录/共享目录不在此接口里(换它们需要重新初始化 librime)。
    pub fn update_settings(&mut self, schema: &str, punct: PunctMode) -> bool {
        let old_schema = self.schema.clone();
        if schema != old_schema {
            let mut sids: Vec<usize> = self.sessions.values().filter_map(|s| s.engine_sid).collect();
            sids.extend(self.spare);
            sids.extend(self.probe);
            sids.sort_unstable();
            sids.dedup();
            if let Some(engine) = self.engine.as_mut() {
                let mut changed = Vec::new();
                for sid in sids {
                    engine.clear(sid);
                    if !engine.select_schema(sid, schema) {
                        for old_sid in changed {
                            engine.select_schema(old_sid, &old_schema);
                        }
                        return false;
                    }
                    changed.push(sid);
                }
            }
            self.schema = schema.to_string();
            self.shown_by = None;
            for sess in self.sessions.values_mut() {
                sess.last_ui = None;
                sess.pos = None;
                sess.corr.clear();
                sess.rerank_map = None;
                sess.last_raw.clear();
                sess.gen += 1;
            }
            let session_sids: Vec<usize> = self.sessions.values().filter_map(|s| s.engine_sid).collect();
            for sid in session_sids {
                self.apply_status(sid);
            }
        }
        self.punct = punct;
        true
    }

    /// 启动时恢复上次的中/英、简/繁(见 `state.rs`)。
    pub fn set_status(&mut self, st: Status) {
        self.status = st;
    }

    /// 状态变化的落盘位置;None(测试)就不落盘。
    pub fn set_state_path(&mut self, p: std::path::PathBuf) {
        self.state_path = Some(p);
    }

    /// 把全局状态应用到某个引擎会话(引擎选项是每会话一份)。
    fn apply_status(&mut self, sid: usize) {
        let st = self.status;
        if let Some(eng) = self.engine.as_mut() {
            eng.set_option(sid, "ascii_mode", st.ascii);
            set_traditional(eng, sid, &self.schema, st.traditional);
        }
    }

    /// 处理完一个键后,从引擎回读真实状态(Shift 单击、方案快捷键会直接改引擎选项)。
    /// 变了就更新全局状态、同步到其它会话并落盘。
    fn refresh_status_from(&mut self, sid: usize) {
        let st = {
            let Some(eng) = self.engine.as_mut() else { return };
            read_status(eng, sid, &self.schema)
        };
        if st == self.status {
            return;
        }
        self.status = st;
        let others: Vec<usize> = self.sessions.values().filter_map(|s| s.engine_sid).filter(|s| *s != sid).collect();
        for other in others {
            self.apply_status(other);
        }
        if let Some(p) = self.state_path.clone() {
            let _ = crate::state::save(&p, st);
        }
    }

    /// 同步用户词库。可能耗时数秒,调用方必须放在后台线程。
    ///
    /// **`RimeSyncUserData` 会先 `CleanupAllSessions()`**:所有引擎会话(包括备用会话、探测会话)都被销毁。
    /// 所以同步完必须把我们的 sid 全部作废并重建,否则之后的每个键都会打到一个不存在的会话上,
    /// 表现为"点了同步词库之后输入法变哑"。
    pub fn sync_user_data(&mut self) -> bool {
        let Some(eng) = self.engine.as_mut() else { return false };
        let ok = eng.sync_user_data();
        self.spare = None;
        self.probe = None;
        self.shown_by = None;
        for s in self.sessions.values_mut() {
            s.engine_sid = None;
            s.last_ui = None;
            s.pos = None;
            s.corr.clear();
            s.rerank_map = None;
            s.last_raw.clear();
            s.gen += 1;
        }
        // 重建:新会话创建时会应用当前全局状态(见 engine_sid)
        self.prepare_sessions();
        self.make_spare();
        self.make_probe();
        ok
    }

    pub fn set_engine(&mut self, e: E) {
        self.engine = Some(e);
    }

    /// 优雅退出时把引擎取出来 drop 掉:`RimeEngine` 的 `Drop` 会 `RimeFinalize`,LevelDB 关库时
    /// 把最近的用户词典写入落盘。取不出来就尽快退出(关机流程不能被卡住)。
    pub fn take_engine(&mut self) -> Option<E> {
        self.engine.take()
    }

    /// 引擎晚于连接就绪时,给已经连上的会话补建引擎会话(同样不留给第一个键)。
    pub fn prepare_sessions(&mut self) {
        let ids: Vec<u32> = self.sessions.keys().copied().collect();
        for id in ids {
            self.engine_sid(id);
        }
    }

    /// 只给单元测试用:是否需要补一个备用会话。
    #[cfg(test)]
    pub fn wants_spare(&self) -> bool {
        self.engine.is_some() && self.spare.is_none()
    }

    /// 预热一个备用会话。调用方应在已经发出应答之后调用(会占用引擎锁 ~100ms)。
    pub fn make_spare(&mut self) {
        if let Some(eng) = self.engine.as_mut() {
            if let Some(sid) = eng.create_session() {
                eng.select_schema(sid, &self.schema);
                self.spare = Some(sid);
            }
        }
    }

    pub fn set_words(&mut self, w: Arc<WordTable>) {
        self.words = Some(w);
    }

    pub fn words(&self) -> Option<Arc<WordTable>> {
        self.words.clone()
    }

    /// 建探测会话(引擎就绪后调用一次)。
    pub fn make_probe(&mut self) {
        if let Some(eng) = self.engine.as_mut() {
            if self.probe.is_none() {
                if let Some(sid) = eng.create_session() {
                    eng.select_schema(sid, &self.schema);
                    self.probe = Some(sid);
                }
            }
        }
    }

    /// 用探测会话打一遍 `input`,返回首选候选文字(随后清空探测会话)。
    /// 每打一个字符检查一次 `abort`:纠错是后台活,不能为了它把引擎锁占太久——
    /// 切换输入法/切应用时的 Hello(建会话)就卡在这把锁后面,实测能等 60ms。
    pub fn probe_query(&mut self, input: &str, abort: &dyn Fn() -> bool) -> Option<String> {
        let (eng, sid) = (self.engine.as_mut()?, self.probe?);
        eng.clear(sid);
        for ch in input.chars() {
            if abort() {
                eng.clear(sid);
                return None;
            }
            eng.process_key(sid, ch as i32, 0);
        }
        let top = eng.snapshot(sid).and_then(|s| s.cands.into_iter().next()).map(|c| c.text);
        eng.clear(sid);
        top
    }

    /// 只给单元测试用:会话当前的 gen。
    #[cfg(test)]
    pub fn gen_of(&self, session: u32) -> Option<u64> {
        self.sessions.get(&session).map(|s| s.gen)
    }

    /// 如果会话正在组词且可以做纠错,返回计算任务。
    pub fn correction_job(&mut self, session: u32) -> Option<CorrectionJob> {
        self.words.as_ref()?;
        let s = self.sessions.get(&session)?;
        let sid = s.engine_sid?;
        let ui = s.last_ui.as_ref()?;
        let top0 = ui.cands.first()?.text.clone();
        let top0_covers_input = s.last_covered;
        let gen = s.gen;
        let input = self.engine.as_mut()?.raw_input(sid);
        let page = ui.cands.iter().map(|c| c.text.clone()).collect();
        (!input.is_empty()).then_some(CorrectionJob { session, gen, input, top0, page, top0_covers_input })
    }

    /// 异步算出的纠错回来了:gen 没变才采纳。返回要刷新的候选窗指令(只有服务端自己画窗口时才有)。
    pub fn set_corrections(&mut self, session: u32, gen: u64, props: Vec<String>) -> Option<UiCmd> {
        let s = self.sessions.get_mut(&session)?;
        if s.gen != gen {
            return None;
        }
        let page: Vec<String> = s.last_ui.as_ref()?.cands.iter().map(|c| c.text.clone()).collect();
        // 当前页里已经有的就不重复追加
        s.corr = props.into_iter().filter(|p| !page.contains(p)).collect();
        if s.corr.is_empty() {
            return None;
        }
        let (ui, pos) = (Self::full_ui(s)?, s.pos?);
        self.shown_by = Some(session);
        Some(UiCmd::Show { ui, x: pos.0, y: pos.1, h: pos.2 })
    }

    /// 当前页候选 + 纠错候选。
    fn full_ui(s: &Sess) -> Option<Ui> {
        let mut ui = s.last_ui.clone()?;
        ui.cands.extend(s.corr.iter().map(|t| Cand { text: t.clone(), comment: CORRECTION_COMMENT.into() }));
        Some(ui)
    }

    /// 只给单元测试用:会话数。
    #[cfg(test)]
    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    fn hide(&mut self, session: u32) -> Option<UiCmd> {
        if self.shown_by == Some(session) {
            self.shown_by = None;
            Some(UiCmd::Hide)
        } else {
            None
        }
    }

    /// 懒创建引擎会话:引擎晚于连接就绪时,第一次需要时再建。
    /// 新会话建好后立刻应用全局状态(中/英、简/繁),否则新窗口会回到方案默认值。
    fn engine_sid(&mut self, session: u32) -> Option<usize> {
        if let Some(sid) = self.sessions.get(&session).and_then(|s| s.engine_sid) {
            return Some(sid);
        }
        let sid = {
            let eng = self.engine.as_mut()?;
            match self.spare.take() {
                Some(sid) => sid,
                None => {
                    let sid = eng.create_session()?;
                    eng.select_schema(sid, &self.schema);
                    sid
                }
            }
        };
        self.sessions.get_mut(&session)?.engine_sid = Some(sid);
        self.apply_status(sid);
        Some(sid)
    }

    /// 键处理后统一生成应答:取 commit 和当前显示状态,并决定候选窗动作。
    fn after_key(&mut self, session: u32, eat: bool) -> (Response, Option<UiCmd>) {
        let sid = self.engine_sid(session).expect("调用前已确认引擎和会话存在");
        let (commit, mut snap, raw) = {
            let eng = self.engine.as_mut().expect("引擎已就绪(会话建立后才有引擎调用)");
            let commit = eng.take_commit(sid);
            let snap = eng.snapshot(sid);
            let raw = eng.raw_input(sid);
            (commit, snap, raw)
        };
        let now = crate::ranker::now_secs();
        // 完整上屏(组词结束)时记录习惯:纯内存更新,由后台防抖线程异步落盘,绝不在按键路径碰磁盘。
        if let (Some(text), None) = (commit.as_deref(), &snap) {
            let prev_raw = self.sessions.get(&session).map(|s| s.last_raw.clone()).unwrap_or_default();
            if !prev_raw.is_empty() {
                self.ranker.record(&prev_raw, text, now);
            }
        }
        // 第 0 页且该输入串存在达标习惯时才跨页拉取并重排;冷路径零额外开销。
        let mut rerank_map = None;
        if let Some(s) = snap.as_mut() {
            if s.page == 0 && !raw.is_empty() && self.ranker.has_active_habit(&raw, now) {
                let page_size = s.cands.len().max(1);
                let pool = self
                    .engine
                    .as_mut()
                    .expect("引擎已就绪(会话建立后才有引擎调用)")
                    .candidates(sid, crate::ranker::RERANK_POOL);
                if !pool.is_empty() {
                    let (new_cands, map) = self.ranker.rerank(&raw, &pool, page_size, now);
                    s.cands = new_cands;
                    s.highlighted = s.highlighted.min(s.cands.len().saturating_sub(1));
                    rerank_map = Some(map);
                }
            }
        }
        let covered = snap.as_ref().map(|x| x.covered).unwrap_or(false);
        let ui = snap.map(to_ui);
        let s = self.sessions.get_mut(&session).expect("after_key 调用前已确认会话存在");
        s.last_ui = ui.clone();
        s.last_covered = covered;
        s.rerank_map = rerank_map;
        s.last_raw = if ui.is_some() { raw } else { String::new() };
        s.gen += 1;
        s.corr.clear(); // 输入变了,旧的纠错作废
        if let Some(t) = commit.as_deref() {
            note_chars(s, t); // 上屏后,应用里光标前就是这个词的最后一个字
        }
        let cmd = match (&ui, s.pos) {
            (Some(u), Some((x, y, h))) => {
                self.shown_by = Some(session);
                Some(UiCmd::Show { ui: u.clone(), x, y, h })
            }
            (Some(_), None) => None, // 等 tip 报告位置
            (None, _) => {
                s.pos = None; // 组词结束,下一轮重新定位,避免候选窗出现在旧位置
                self.hide(session)
            }
        };
        (Response::Key { eat, commit, ui }, cmd)
    }

    /// 第 0 页启用了习惯重排时,把空格或数字键 1..=page_len 换算成引擎全局序号。
    fn reranked_engine_index(&self, session: u32, keysym: i32, ch: u32, mods: u8) -> Option<usize> {
        if mods & (proto::MOD_CTRL | proto::MOD_ALT | proto::MOD_SHIFT) != 0 {
            return None;
        }
        let s = self.sessions.get(&session)?;
        let map = s.rerank_map.as_ref()?;
        if keysym == 0x20 {
            let hi = s.last_ui.as_ref().map(|u| u.highlighted as usize).unwrap_or(0);
            return map.get(hi).copied();
        }
        let d = char::from_u32(ch)?.to_digit(10).filter(|d| (1..=9).contains(d))? as usize;
        map.get(d - 1).copied()
    }

    /// 是不是在选纠错候选:有纠错、按的是无修饰的数字键、且数字落在纠错候选的标号范围内。
    fn take_correction_by_digit(&mut self, session: u32, ch: u32, mods: u8) -> Option<String> {
        if mods & (proto::MOD_CTRL | proto::MOD_ALT | proto::MOD_SHIFT) != 0 {
            return None;
        }
        let d = char::from_u32(ch)?.to_digit(10).filter(|d| (1..=9).contains(d))? as usize;
        let s = self.sessions.get(&session)?;
        let page_len = s.last_ui.as_ref()?.cands.len();
        let idx = d.checked_sub(page_len + 1)?;
        s.corr.get(idx).cloned()
    }

    /// 上屏一个纠错候选:清掉引擎里的组词,不经过引擎的 commit。
    fn commit_correction(&mut self, session: u32, text: String) -> (Response, Option<UiCmd>) {
        if let Some(sid) = self.sessions.get(&session).and_then(|s| s.engine_sid) {
            if let Some(e) = self.engine.as_mut() {
                e.clear(sid);
            }
        }
        if let Some(s) = self.sessions.get_mut(&session) {
            s.last_ui = None;
            s.pos = None;
            s.gen += 1;
            s.corr.clear();
            s.rerank_map = None;
            s.last_raw.clear();
            note_chars(s, &text);
        }
        (Response::Key { eat: true, commit: Some(text), ui: None }, self.hide(session))
    }

    /// 组词中按标点:先让引擎把候选上屏(等价于按空格),再把标点按原样接在后面一起交上去。
    /// 这样不会在引擎里留下一个"只有标点"的组词段,也就不需要退格去删它。
    fn commit_with_punct(&mut self, session: u32, c: char) -> (Response, Option<UiCmd>) {
        let sid = self.sessions[&session].engine_sid.expect("会话建立时已创建引擎会话");
        if let Some(eng_idx) = self.reranked_engine_index(session, 0x20, 0, 0) {
            self.engine.as_mut().expect("引擎已就绪(会话建立后才有引擎调用)").select_candidate(sid, eng_idx);
        } else {
            self.engine.as_mut().expect("引擎已就绪(会话建立后才有引擎调用)").process_key(sid, 0x20, 0); // 空格就是"上屏"键,和用户自己按空格走同一条路
        }
        let (resp, cmd) = self.after_key(session, true);
        match resp {
            Response::Key { eat, commit, ui } => {
                // 上屏的文字后面接原样标点;没有候选时(比如只组着一个标点段)commit 为空,就只上屏标点
                let mut text = commit.unwrap_or_default();
                text.push(c);
                (Response::Key { eat, commit: Some(text), ui }, cmd)
            }
            other => (other, cmd),
        }
    }

    pub fn handle(&mut self, req: Request) -> (Response, Option<UiCmd>) {
        match req {
            Request::Hello { version: _, pid: _, exe } => {
                // 版本:服务端回自己的版本号,tip 只把它记进日志(目前只有 v1,不做降级/协商)。
                // 将来要支持双版本时在这里比较,并按较小的版本说话。
                let id = self.next_id;
                self.next_id += 1;
                self.sessions.insert(
                    id,
                    Sess {
                        engine_sid: None,
                        exe,
                        last_ui: None,
                        last_covered: false,
                        pos: None,
                        gen: 0,
                        corr: Vec::new(),
                        app_chars: Vec::new(),
                        rerank_map: None,
                        last_raw: String::new(),
                    },
                );
                crate::log::log(&format!("会话 {id} ← {}", self.sessions[&id].exe));
                // 在 Hello 里就建好引擎会话:接万象后新建会话要 ~550ms,不能留到第一个键的路径上。
                // tip 在后台线程里等 Hello 应答,这点耗时用户感觉不到。引擎没就绪时留到第一个键(此时键本来就放行)。
                if self.engine.is_some() {
                    self.engine_sid(id);
                }
                (Response::HelloAck { version: proto::VERSION, session: id }, None)
            }
            Request::Key { session, vk, ch, mods } => {
                if !self.sessions.contains_key(&session) {
                    return (Response::NoSession, None);
                }
                // 纠错候选排在当前页候选之后,标号接着往下数(页里 6 个,纠错就是 7、8)。按对应数字键直接选它。
                // 只认按下:现在每个键的抬起都送,数字的抬起不能当成"选纠错"。
                let release = mods & proto::MOD_RELEASE != 0;
                if !release {
                    if let Some(text) = self.take_correction_by_digit(session, ch, mods) {
                        return self.commit_correction(session, text);
                    }
                }
                let Some((keysym, mask)) = map_key(vk, ch, mods) else {
                    return (Response::Key { eat: false, commit: None, ui: None }, None);
                };
                if self.engine_sid(session).is_none() {
                    // 明确告知 tip:这个键尚未交给引擎,可以在有限期限内安全重试,避免 server 刚启动时漏掉首键。
                    return (Response::NotReady, None);
                }
                let sid = self.sessions[&session].engine_sid.expect("会话建立时已创建引擎会话");
                if release {
                    // 抬起:交给引擎(万象用"任意键的抬起"复位退格限制等内部状态),但抬起不是一次输入:
                    // 不推进 gen(否则异步纠错每次都被作废),也不重画候选窗。
                    let eng = self.engine.as_mut().expect("引擎已就绪(会话建立后才有引擎调用)");
                    let eat = eng.process_key(sid, keysym, mask);
                    let commit = eng.take_commit(sid); // Shift 单击切英文时会把预编辑上屏
                    let snap = eng.snapshot(sid);
                    let covered = snap.as_ref().map(|s| s.covered).unwrap_or(false);
                    let ui = snap.map(to_ui);
                    if let Some(s) = self.sessions.get_mut(&session) {
                        s.last_ui = ui.clone();
                        s.last_covered = covered;
                    }
                    // 抬起可能改了模式(Shift 单击切中英文):回读,让全局状态/托盘跟上
                    self.refresh_status_from(sid);
                    return (Response::Key { eat, commit, ui }, None);
                }
                let composing = !self.engine.as_mut().expect("引擎已就绪(会话建立后才有引擎调用)").raw_input(sid).is_empty();
                // 第 0 页启用了习惯重排时,空格和数字键 1..=page_len 按映射选引擎全局候选
                if composing {
                    if let Some(eng_idx) = self.reranked_engine_index(session, keysym, ch, mods) {
                        let ok = self.engine.as_mut().expect("引擎已就绪(会话建立后才有引擎调用)").select_candidate(sid, eng_idx);
                        let (resp, cmd) = self.after_key(session, ok);
                        self.refresh_status_from(sid);
                        return (resp, cmd);
                    }
                }
                // 标点策略见 `policy::punct_action`(纯函数,单测覆盖各分支)
                let mut engine_punct = false;
                if let Some(c) = punct_char(ch, mods) {
                    let ascii_mode = if !composing && self.punct == PunctMode::Auto {
                        self.engine.as_mut().expect("引擎已就绪(会话建立后才有引擎调用)").get_option(sid, "ascii_mode")
                    } else {
                        false
                    };
                    let last = self.sessions.get(&session).and_then(|s| s.app_chars.last().copied());
                    if crate::policy::punct_action(self.punct, composing, ascii_mode, last) == crate::policy::PunctAction::Literal {
                        if !composing {
                            // 应用自己插入这个字符,引擎完全不参与
                            if let Some(s) = self.sessions.get_mut(&session) {
                                note_chars(s, &c.to_string());
                            }
                            return (Response::Key { eat: false, commit: None, ui: None }, None);
                        }
                        return self.commit_with_punct(session, c);
                    }
                    engine_punct = !composing;
                }
                // 引擎里没有输入时,退格必须交给应用。万象的"退格限制"会在"上一次退格刚把输入删到空"
                // 之后吞掉下一个退格,而它靠退格的抬起事件复位。虽然现在每个抬起都送了(小狼毫的做法),
                // 也不该把这件事的成败押在抬起一定送达上:输入为空时退格本来就没有属于输入法的工作。
                if keysym == 0xff08 && !composing {
                    if let Some(s) = self.sessions.get_mut(&session) {
                        s.app_chars.pop(); // 退格删掉的就是刚才记下的最后一个字
                    }
                    return (Response::Key { eat: false, commit: None, ui: None }, None);
                }
                let eat = self.engine.as_mut().expect("引擎已就绪(会话建立后才有引擎调用)").process_key(sid, keysym, mask);
                let (resp, cmd) = self.after_key(session, eat);
                // auto 模式下交给引擎的标点:如果引擎又开了一个"只有这个标点、没有候选"的组词段,
                // 那是它按**提交历史**里的数字猜出来的数字分隔符(删掉数字之后历史还留着,就会误判)。
                // 这种段没有意义、在部分应用里还看不见,撤掉它,按半角原样上屏。
                if engine_punct && self.punct == PunctMode::Auto {
                    if let Response::Key { ui: Some(u), commit: None, .. } = &resp {
                        if u.cands.is_empty() && punct_char(ch, mods).map(|c| u.preedit == c.to_string()).unwrap_or(false) {
                            if let Some(e) = self.engine.as_mut() {
                                e.clear(sid);
                            }
                            if let Some(s) = self.sessions.get_mut(&session) {
                                s.last_ui = None;
                                s.pos = None;
                                s.gen += 1;
                                s.corr.clear();
                                if let Some(c) = punct_char(ch, mods) {
                                    note_chars(s, &c.to_string());
                                }
                            }
                            return (Response::Key { eat: false, commit: None, ui: None }, self.hide(session));
                        }
                    }
                }
                // 没被吃掉的可打印键是应用自己插进去的:记下光标前最后一个字符
                if !eat {
                    if let Some(s) = self.sessions.get_mut(&session) {
                        match char::from_u32(ch) {
                            Some(c) if !c.is_control() => note_chars(s, &c.to_string()),
                            // 方向键、Delete 之类:应用里的光标位置变了,我们不知道它前面是什么
                            _ => s.app_chars.clear(),
                        }
                    }
                }
                // 方案快捷键(F4 选单、Ctrl+Shift+4 切简繁等)也可能直接改引擎选项:回读一次
                self.refresh_status_from(sid);
                (resp, cmd)
            }
            Request::Select { session, index } => {
                if self.engine_sid(session).is_none() {
                    return (Response::Err("引擎未就绪".into()), None);
                }
                let sid = self.sessions[&session].engine_sid.expect("会话建立时已创建引擎会话");
                let mapped = self.sessions.get(&session).and_then(|s| s.rerank_map.as_ref()).and_then(|m| m.get(index as usize).copied());
                let ok = match mapped {
                    Some(eng_idx) => self.engine.as_mut().expect("引擎已就绪(会话建立后才有引擎调用)").select_candidate(sid, eng_idx),
                    None => self.engine.as_mut().expect("引擎已就绪(会话建立后才有引擎调用)").select_on_page(sid, index as usize),
                };
                self.after_key(session, ok)
            }
            Request::Pos { session, visible, x, y, h } => {
                let Some(s) = self.sessions.get_mut(&session) else {
                    return (Response::NoSession, None);
                };
                if !visible {
                    s.pos = None; // 应用自己画候选,我们不画
                    return (Response::Ok, self.hide(session));
                }
                s.pos = Some((x, y, h));
                let cmd = Self::full_ui(s).map(|ui| {
                    self.shown_by = Some(session);
                    UiCmd::Show { ui, x, y, h }
                });
                (Response::Ok, cmd)
            }
            Request::Focus { session, gained } => {
                if !gained {
                    // 失去焦点:应用已经把 composition 终结了,引擎里的残留组词要清掉,否则回来后会接着旧输入
                    if let Some(sid) = self.sessions.get(&session).and_then(|s| s.engine_sid) {
                        if let Some(e) = self.engine.as_mut() {
                            e.clear(sid);
                        }
                    }
                    if let Some(s) = self.sessions.get_mut(&session) {
                        s.last_ui = None;
                        s.pos = None;
                        s.gen += 1;
                        s.corr.clear();
                        s.rerank_map = None;
                        s.last_raw.clear();
                        s.app_chars.clear(); // 失焦后不知道应用里光标前是什么
                    }
                    return (Response::Ok, self.hide(session));
                }
                (Response::Ok, None)
            }
            Request::Clear { session } => {
                if let Some(sid) = self.sessions.get(&session).and_then(|s| s.engine_sid) {
                    if let Some(e) = self.engine.as_mut() {
                        e.clear(sid);
                    }
                }
                if let Some(s) = self.sessions.get_mut(&session) {
                    s.last_ui = None;
                    s.pos = None;
                    s.gen += 1;
                    s.corr.clear();
                    s.rerank_map = None;
                    s.last_raw.clear();
                    s.app_chars.clear();
                }
                (Response::Ok, self.hide(session))
            }
            Request::GetStatus { session } => {
                if !self.sessions.contains_key(&session) {
                    return (Response::NoSession, None);
                }
                // 状态是全局的(所有窗口/所有会话同一份),不依赖引擎是否就绪
                (Response::Status(self.status), None)
            }
            Request::Toggle { session, what } => {
                let cur = self.status;
                let next = match what {
                    TOGGLE_ASCII => Status { ascii: !cur.ascii, ..cur },
                    TOGGLE_TRADITIONAL => Status { traditional: !cur.traditional, ..cur },
                    _ => cur,
                };
                if next == cur {
                    return (Response::Status(cur), None);
                }
                self.status = next;
                // 切换前清掉**当前会话**正在组词的内容:模式一变,残留的预编辑/候选没有意义
                // (tip 收到 Status 后会取消应用里的 composition)
                if let Some(sid) = self.sessions.get(&session).and_then(|s| s.engine_sid) {
                    if let Some(eng) = self.engine.as_mut() {
                        eng.clear(sid);
                    }
                }
                // 应用到**所有**会话:引擎的选项是每会话一份。只改当前那个的话,切到别的窗口又会变回去(用户实测)。
                let sids: Vec<usize> = self.sessions.values().filter_map(|s| s.engine_sid).collect();
                for sid in sids {
                    self.apply_status(sid);
                }
                if let Some(s) = self.sessions.get_mut(&session) {
                    s.last_ui = None;
                    s.pos = None;
                    s.gen += 1;
                    s.corr.clear();
                    s.rerank_map = None;
                    s.last_raw.clear();
                }
                if let Some(p) = self.state_path.clone() {
                    if let Err(e) = crate::state::save(&p, next) {
                        crate::log::log(&format!("保存输入状态失败: {e}"));
                    }
                }
                (Response::Status(next), self.hide(session))
            }
            Request::Sync { session } => {
                if !self.sessions.contains_key(&session) {
                    return (Response::NoSession, None);
                }
                // 真正的同步在 serve 那边丢给后台线程做(可能几秒,不能卡打字)。这里只应答"收到"。
                (Response::Ok, None)
            }
            Request::ReloadSettings { session } => {
                if self.sessions.contains_key(&session) {
                    (Response::Ok, None)
                } else {
                    (Response::NoSession, None)
                }
            }
            Request::Poll { session } => match self.sessions.get(&session) {
                Some(s) => (Response::Key { eat: false, commit: None, ui: Self::full_ui(s) }, None),
                None => (Response::NoSession, None),
            },
            Request::Bye { session } => {
                let cmd = self.hide(session);
                if let Some(s) = self.sessions.remove(&session) {
                    if let (Some(sid), Some(e)) = (s.engine_sid, self.engine.as_mut()) {
                        e.destroy_session(sid);
                    }
                }
                (Response::Ok, cmd)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine::Cand;

    /// 假引擎:字母追加到缓冲;空格把缓冲换成"字"×长度上屏;Esc 清空;数字键选候选。
    /// 退格:有输入就删一个;输入已空时**返回 true(吞掉)**——模拟万象的"退格限制",
    /// 用来证明 server 不依赖引擎在这件事上的行为。
    #[derive(Default)]
    struct Mock {
        buf: HashMap<usize, String>,
        commit: HashMap<usize, String>,
        next: usize,
        schema: Option<String>,
        destroyed: Vec<usize>,
        opts: HashMap<(usize, String), bool>,
        /// 引擎实际收到的每个 keysym(验证哪些键"没进引擎")。
        log: Vec<i32>,
        /// 同步词库被调用的会话。
        sync_calls: Vec<usize>,
    }
    impl Engine for Mock {
        fn create_session(&mut self) -> Option<usize> {
            self.next += 1;
            Some(self.next)
        }
        fn destroy_session(&mut self, sid: usize) {
            self.destroyed.push(sid);
        }
        fn process_key(&mut self, sid: usize, keysym: i32, _mask: i32) -> bool {
            self.log.push(keysym);
            if keysym == 0xff08 {
                let b = self.buf.entry(sid).or_default();
                return if b.is_empty() { true } else { b.pop(); true };
            }
            let b = self.buf.entry(sid).or_default();
            match keysym {
                0x61..=0x7a => {
                    b.push(keysym as u8 as char);
                    true
                }
                0x20 if !b.is_empty() => {
                    let n = b.chars().count();
                    self.commit.insert(sid, "字".repeat(n));
                    b.clear();
                    true
                }
                0xff1b if !b.is_empty() => {
                    b.clear();
                    true
                }
                _ => false,
            }
        }
        fn take_commit(&mut self, sid: usize) -> Option<String> {
            self.commit.remove(&sid)
        }
        fn snapshot(&mut self, sid: usize) -> Option<Snapshot> {
            let b = self.buf.get(&sid)?;
            if b.is_empty() {
                return None;
            }
            Some(Snapshot {
                preedit: b.clone(),
                caret: b.len(),
                cands: vec![Cand { text: "候选一".into(), comment: "".into() }, Cand { text: "候选二".into(), comment: "".into() }],
                highlighted: 0,
                page: 0,
                last_page: true,
                covered: true,
            })
        }
        fn clear(&mut self, sid: usize) {
            self.buf.remove(&sid);
        }
        fn select_on_page(&mut self, sid: usize, index: usize) -> bool {
            let b = self.buf.entry(sid).or_default();
            if b.is_empty() {
                return false;
            }
            b.clear();
            self.commit.insert(sid, format!("选{index}"));
            true
        }
        fn select_schema(&mut self, _sid: usize, schema: &str) -> bool {
            self.schema = Some(schema.into());
            true
        }
        fn raw_input(&mut self, sid: usize) -> String {
            self.buf.get(&sid).cloned().unwrap_or_default()
        }
        fn get_option(&mut self, sid: usize, name: &str) -> bool {
            self.opts.get(&(sid, name.to_string())).copied().unwrap_or(false)
        }
        fn set_option(&mut self, sid: usize, name: &str, value: bool) {
            self.opts.insert((sid, name.to_string()), value);
        }
        fn sync_user_data(&mut self) -> bool {
            self.sync_calls.push(0);
            true
        }
    }

    fn hello(c: &mut Core<Mock>) -> u32 {
        match c.handle(Request::Hello { version: 1, pid: 1, exe: "t.exe".into() }).0 {
            Response::HelloAck { session, .. } => session,
            r => panic!("{r:?}"),
        }
    }
    fn key(c: &mut Core<Mock>, s: u32, ch: char) -> (Response, Option<UiCmd>) {
        let vk = if ch == ' ' { 0x20 } else { ch.to_ascii_uppercase() as u32 };
        c.handle(Request::Key { session: s, vk, ch: ch as u32, mods: 0 })
    }

    #[test]
    fn engine_not_ready_marks_key_retryable() {
        let mut c: Core<Mock> = Core::new("s");
        let s = hello(&mut c);
        assert_eq!(key(&mut c, s, 'a').0, Response::NotReady);
        c.set_engine(Mock::default());
        // 同一个首键重试后进入引擎;不会先漏到应用再由下一键开始组词。
        let (r, _) = key(&mut c, s, 'a');
        assert!(matches!(r, Response::Key { eat: true, ui: Some(_), .. }), "{r:?}");
        assert_eq!(c.engine.as_mut().unwrap().raw_input(c.sessions[&s].engine_sid.unwrap()), "a");
    }

    #[test]
    fn settings_update_changes_schema_and_punctuation_for_existing_sessions() {
        let mut c: Core<Mock> = Core::new("wanxiang");
        c.set_engine(Mock::default());
        let s = hello(&mut c);
        assert!(c.update_settings("luna_pinyin_simp", PunctMode::Ascii));
        assert_eq!(c.schema, "luna_pinyin_simp");
        assert_eq!(c.punct, PunctMode::Ascii);
        assert_eq!(c.engine.as_ref().unwrap().schema.as_deref(), Some("luna_pinyin_simp"));
        // 已有 session 仍然有效,配置更新后不需要重连。
        assert!(matches!(key(&mut c, s, 'n').0, Response::Key { eat: true, ui: Some(_), .. }));
    }

    #[test]
    fn typing_commit_and_candidate_window_lifecycle() {
        let mut c: Core<Mock> = Core::new("luna");
        c.set_engine(Mock::default());
        let s = hello(&mut c);

        // 第一个键:还没有位置,不显示候选窗
        let (r, cmd) = key(&mut c, s, 'n');
        assert!(matches!(&r, Response::Key { eat: true, commit: None, ui: Some(u) } if u.preedit == "n"));
        assert_eq!(cmd, None);
        // tip 报告位置后显示
        let (_, cmd) = c.handle(Request::Pos { session: s, visible: true, x: 10, y: 20, h: 16 });
        assert!(matches!(cmd, Some(UiCmd::Show { x: 10, y: 20, h: 16, .. })));
        // 后续按键直接带位置刷新
        let (_, cmd) = key(&mut c, s, 'i');
        assert!(matches!(cmd, Some(UiCmd::Show { ui, .. }) if ui.preedit == "ni"));
        // 空格上屏,隐藏候选窗
        let (r, cmd) = key(&mut c, s, ' ');
        assert_eq!(r, Response::Key { eat: true, commit: Some("字字".into()), ui: None });
        assert_eq!(cmd, Some(UiCmd::Hide));
        // 下一轮组词不会出现在旧位置
        let (_, cmd) = key(&mut c, s, 'a');
        assert_eq!(cmd, None);
    }

    #[test]
    fn space_without_composition_is_not_eaten() {
        let mut c: Core<Mock> = Core::new("s");
        c.set_engine(Mock::default());
        let s = hello(&mut c);
        assert_eq!(key(&mut c, s, ' ').0, Response::Key { eat: false, commit: None, ui: None });
    }

    #[test]
    fn app_draws_candidates_means_server_hides() {
        let mut c: Core<Mock> = Core::new("s");
        c.set_engine(Mock::default());
        let s = hello(&mut c);
        key(&mut c, s, 'a');
        c.handle(Request::Pos { session: s, visible: true, x: 1, y: 2, h: 3 });
        // UILess 应用(D2R):tip 报告 visible=false,服务端不画并隐藏已显示的
        let (_, cmd) = c.handle(Request::Pos { session: s, visible: false, x: 0, y: 0, h: 0 });
        assert_eq!(cmd, Some(UiCmd::Hide));
        let (_, cmd) = key(&mut c, s, 'b');
        assert_eq!(cmd, None, "visible=false 之后不应再显示");
    }

    #[test]
    fn focus_loss_clears_composition_and_hides() {
        let mut c: Core<Mock> = Core::new("s");
        c.set_engine(Mock::default());
        let s = hello(&mut c);
        key(&mut c, s, 'a');
        c.handle(Request::Pos { session: s, visible: true, x: 1, y: 2, h: 3 });
        let (_, cmd) = c.handle(Request::Focus { session: s, gained: false });
        assert_eq!(cmd, Some(UiCmd::Hide));
        // 回来后不会接着旧输入
        let (r, _) = key(&mut c, s, 'b');
        assert!(matches!(r, Response::Key { ui: Some(u), .. } if u.preedit == "b"));
    }

    #[test]
    fn only_the_owner_hides_the_window() {
        let mut c: Core<Mock> = Core::new("s");
        c.set_engine(Mock::default());
        let a = hello(&mut c);
        let b = hello(&mut c);
        key(&mut c, a, 'x');
        c.handle(Request::Pos { session: a, visible: true, x: 1, y: 1, h: 1 });
        // b 的焦点事件不应隐藏 a 正在显示的窗口
        let (_, cmd) = c.handle(Request::Focus { session: b, gained: false });
        assert_eq!(cmd, None);
        let (_, cmd) = c.handle(Request::Bye { session: a });
        assert_eq!(cmd, Some(UiCmd::Hide));
        assert_eq!(c.session_count(), 1);
    }

    #[test]
    fn unknown_session_and_unmapped_key() {
        let mut c: Core<Mock> = Core::new("s");
        c.set_engine(Mock::default());
        // 会话不存在:明确告诉 tip"会话已失效",它才知道要断开重连(而不是静默放行所有键)
        assert_eq!(c.handle(Request::Key { session: 99, vk: 0x41, ch: 97, mods: 0 }).0, Response::NoSession);
        let s = hello(&mut c);
        // 左 Win 键不交给引擎
        assert_eq!(c.handle(Request::Key { session: s, vk: 0x5B, ch: 0, mods: 0 }).0, Response::Key { eat: false, commit: None, ui: None });
    }

    #[test]
    fn sessions_connected_before_engine_get_engine_sessions_when_it_arrives() {
        let mut c: Core<Mock> = Core::new("s");
        let _a = hello(&mut c);
        let _b = hello(&mut c);
        c.set_engine(Mock::default());
        assert_eq!(c.engine.as_ref().unwrap().next, 0, "set_engine 本身不建会话");
        c.prepare_sessions();
        assert_eq!(c.engine.as_ref().unwrap().next, 2, "每个已连接会话各建一个,不留给第一个键");
    }

    #[test]
    fn spare_session_is_used_and_refilled() {
        let mut c: Core<Mock> = Core::new("luna");
        assert!(!c.wants_spare(), "引擎没就绪时不需要备用会话");
        c.set_engine(Mock::default());
        assert!(c.wants_spare());
        c.make_spare();
        assert!(!c.wants_spare());
        let _s = hello(&mut c); // Hello 只为领用备用会话,会话号本身不用
        assert!(c.wants_spare(), "Hello 时就领用了备用会话,要补");
        c.make_spare();
        assert_eq!(c.engine.as_ref().unwrap().schema.as_deref(), Some("luna"));
    }

    fn core_with_words() -> (Core<Mock>, u32) {
        let mut c: Core<Mock> = Core::new("s");
        c.set_engine(Mock::default());
        c.set_words(Arc::new(WordTable::parse("你好\t200000\n", 1)));
        c.make_probe();
        let s = hello(&mut c);
        (c, s)
    }

    fn type_str(c: &mut Core<Mock>, s: u32, text: &str) {
        for ch in text.chars() {
            key(c, s, ch);
        }
    }

    #[test]
    fn correction_job_reflects_current_input_and_top() {
        let (mut c, s) = core_with_words();
        assert_eq!(c.correction_job(s), None, "没有输入时没有任务");
        type_str(&mut c, s, "nihap");
        let job = c.correction_job(s).unwrap();
        assert_eq!((job.input.as_str(), job.top0.as_str()), ("nihap", "候选一"));
        assert!(job.top0_covers_input, "mock 的快照标记为覆盖全部输入");
        assert_eq!(Some(job.gen), c.gen_of(s));
        // 没有词频表就不做纠错
        let mut c2: Core<Mock> = Core::new("s");
        c2.set_engine(Mock::default());
        let s2 = hello(&mut c2);
        type_str(&mut c2, s2, "nihap");
        assert_eq!(c2.correction_job(s2), None);
    }

    #[test]
    fn corrections_are_appended_shown_and_polled() {
        let (mut c, s) = core_with_words();
        type_str(&mut c, s, "nihap");
        c.handle(Request::Pos { session: s, visible: true, x: 5, y: 6, h: 7 });
        let gen = c.gen_of(s).unwrap();
        let cmd = c.set_corrections(s, gen, vec!["你好".into(), "候选一".into()]); // "候选一"已在当前页,不重复追加
        match cmd {
            Some(UiCmd::Show { ui, x: 5, y: 6, h: 7 }) => {
                let tail: Vec<(&str, &str)> = ui.cands.iter().map(|c| (c.text.as_str(), c.comment.as_str())).collect();
                assert_eq!(tail, vec![("候选一", ""), ("候选二", ""), ("你好", CORRECTION_COMMENT)]);
            }
            other => panic!("{other:?}"),
        }
        // Poll 拿到同样的内容(UILess 应用没有推送通道,靠它拉取)
        let (r, _) = c.handle(Request::Poll { session: s });
        assert!(matches!(&r, Response::Key { eat: false, commit: None, ui: Some(u) } if u.cands.len() == 3), "{r:?}");
    }

    #[test]
    fn stale_corrections_are_discarded_and_typing_clears_them() {
        let (mut c, s) = core_with_words();
        type_str(&mut c, s, "nihap");
        c.handle(Request::Pos { session: s, visible: true, x: 1, y: 1, h: 1 });
        let old = c.gen_of(s).unwrap();
        key(&mut c, s, 'x'); // 用户又按了键
        assert_eq!(c.set_corrections(s, old, vec!["你好".into()]), None, "gen 变了,结果作废");
        let gen = c.gen_of(s).unwrap();
        assert!(c.set_corrections(s, gen, vec!["你好".into()]).is_some());
        key(&mut c, s, 'y'); // 再按键:已有的纠错作废
        let (r, _) = c.handle(Request::Poll { session: s });
        assert!(matches!(&r, Response::Key { ui: Some(u), .. } if u.cands.len() == 2), "{r:?}");
    }

    #[test]
    fn digit_after_the_page_selects_a_correction() {
        let (mut c, s) = core_with_words();
        type_str(&mut c, s, "nihap");
        c.handle(Request::Pos { session: s, visible: true, x: 1, y: 1, h: 1 });
        let gen = c.gen_of(s).unwrap();
        c.set_corrections(s, gen, vec!["你好".into(), "泥豪".into()]);
        // 页里 2 个候选,纠错标号是 3、4
        let (r, cmd) = c.handle(Request::Key { session: s, vk: 0x34, ch: '4' as u32, mods: 0 });
        assert_eq!(r, Response::Key { eat: true, commit: Some("泥豪".into()), ui: None });
        assert_eq!(cmd, Some(UiCmd::Hide));
        // 上屏后引擎里的组词被清掉,不会残留
        let (r, _) = c.handle(Request::Poll { session: s });
        assert!(matches!(r, Response::Key { ui: None, .. }));
    }

    #[test]
    fn digits_not_pointing_at_corrections_are_left_alone() {
        let (mut c, s) = core_with_words();
        type_str(&mut c, s, "nihap");
        let gen = c.gen_of(s).unwrap();
        c.set_corrections(s, gen, vec!["你好".into()]);
        // 页内的数字(1、2)和超出范围的数字(9)都不被当作选纠错
        for d in ['1', '2', '9'] {
            let (r, _) = c.handle(Request::Key { session: s, vk: d as u32, ch: d as u32, mods: 0 });
            assert!(!matches!(&r, Response::Key { commit: Some(t), .. } if t == "你好"), "{d}: {r:?}");
        }
        // Shift+3 是符号,不是选字
        let gen = c.gen_of(s).unwrap();
        c.set_corrections(s, gen, vec!["你好".into()]);
        let (r, _) = c.handle(Request::Key { session: s, vk: 0x33, ch: '#' as u32, mods: proto::MOD_SHIFT });
        assert!(!matches!(&r, Response::Key { commit: Some(t), .. } if t == "你好"), "{r:?}");
    }

    #[test]
    fn probe_session_is_independent_of_the_users_session() {
        let (mut c, s) = core_with_words();
        type_str(&mut c, s, "ni");
        assert_eq!(c.probe_query("nihao", &|| false).as_deref(), Some("候选一"));
        // 探测不影响用户正在输入的会话
        let job = c.correction_job(s).unwrap();
        assert_eq!(job.input, "ni");
        // 没有探测会话时查不出东西
        let mut c2: Core<Mock> = Core::new("s");
        c2.set_engine(Mock::default());
        assert_eq!(c2.probe_query("nihao", &|| false), None);
    }

    fn status_of(c: &mut Core<Mock>, s: u32) -> Status {
        match c.handle(Request::GetStatus { session: s }).0 {
            Response::Status(st) => st,
            r => panic!("{r:?}"),
        }
    }

    #[test]
    fn status_defaults_and_toggle_ascii() {
        let mut c: Core<Mock> = Core::new("wanxiang");
        c.set_engine(Mock::default());
        let s = hello(&mut c);
        assert_eq!(status_of(&mut c, s), Status { ascii: false, traditional: false });
        let (r, _) = c.handle(Request::Toggle { session: s, what: TOGGLE_ASCII });
        assert_eq!(r, Response::Status(Status { ascii: true, traditional: false }));
        let (r, _) = c.handle(Request::Toggle { session: s, what: TOGGLE_ASCII });
        assert_eq!(r, Response::Status(Status { ascii: false, traditional: false }));
    }

    #[test]
    fn toggle_traditional_wanxiang_sets_the_radio_group() {
        let mut c: Core<Mock> = Core::new("wanxiang");
        c.set_engine(Mock::default());
        let s = hello(&mut c);
        let (r, _) = c.handle(Request::Toggle { session: s, what: TOGGLE_TRADITIONAL });
        assert_eq!(r, Response::Status(Status { ascii: false, traditional: true }));
        let sid = c.sessions[&s].engine_sid.unwrap();
        let eng = c.engine.as_mut().unwrap();
        assert!(eng.get_option(sid, "s2t") && !eng.get_option(sid, "s2s") && !eng.get_option(sid, "s2hk") && !eng.get_option(sid, "s2tw"));
        // 已经是港繁/臺繁时,切换回简体要把它们都关掉
        eng.set_option(sid, "s2t", false);
        eng.set_option(sid, "s2hk", true);
        assert!(status_of(&mut c, s).traditional);
        let (r, _) = c.handle(Request::Toggle { session: s, what: TOGGLE_TRADITIONAL });
        assert_eq!(r, Response::Status(Status { ascii: false, traditional: false }));
        let eng = c.engine.as_mut().unwrap();
        assert!(eng.get_option(sid, "s2s") && !eng.get_option(sid, "s2hk"));
    }

    #[test]
    fn toggle_traditional_luna_uses_zh_simp() {
        let mut c: Core<Mock> = Core::new("luna_pinyin_simp");
        c.set_engine(Mock::default());
        let s = hello(&mut c);
        // 默认是简体(全局状态),引擎里 zh_simp 应当是 true
        assert!(!status_of(&mut c, s).traditional);
        let sid = c.sessions[&s].engine_sid.unwrap();
        assert!(c.engine.as_mut().unwrap().get_option(sid, "zh_simp"));
        // 切繁体:全局状态变 true,引擎里 zh_simp=false
        let (r, _) = c.handle(Request::Toggle { session: s, what: TOGGLE_TRADITIONAL });
        assert_eq!(r, Response::Status(Status { ascii: false, traditional: true }));
        assert!(!c.engine.as_mut().unwrap().get_option(sid, "zh_simp"));
    }

    #[test]
    fn status_is_global_and_applied_to_new_sessions() {
        let mut c: Core<Mock> = Core::new("wanxiang");
        c.set_engine(Mock::default());
        let a = hello(&mut c);
        let sid_a = c.sessions[&a].engine_sid.expect("Hello 时就建好引擎会话");
        // 在 a 里切繁体 + 英文:全局状态更新
        c.handle(Request::Toggle { session: a, what: TOGGLE_TRADITIONAL });
        c.handle(Request::Toggle { session: a, what: TOGGLE_ASCII });
        assert_eq!(status_of(&mut c, a), Status { ascii: true, traditional: true });
        // 另一个窗口(新会话)建引擎会话时继承状态,而不是回到方案默认值
        let b = hello(&mut c);
        let sid_b = c.sessions[&b].engine_sid.expect("新会话应有引擎会话");
        let eng = c.engine.as_mut().unwrap();
        assert!(eng.get_option(sid_b, "ascii_mode"), "新会话要继承英文模式");
        assert!(eng.get_option(sid_b, "s2t"), "新会话要继承繁体");
        assert_eq!(status_of(&mut c, b), Status { ascii: true, traditional: true }, "所有会话看到同一个状态");
        // 反过来在 b 里切换,已存在的 a 也要跟着变
        c.handle(Request::Toggle { session: b, what: TOGGLE_ASCII });
        assert!(!c.engine.as_mut().unwrap().get_option(sid_a, "ascii_mode"), "已存在的会话也要切换");
        assert_eq!(status_of(&mut c, a), Status { ascii: false, traditional: true });
    }

    #[test]
    fn toggling_persists_the_status() {
        let dir = std::env::temp_dir().join(format!("typeinput-core-state-{}", std::process::id()));
        let path = dir.join("state.txt");
        let _ = std::fs::remove_dir_all(&dir);
        let mut c: Core<Mock> = Core::new("wanxiang");
        c.set_engine(Mock::default());
        c.set_state_path(path.clone());
        let s = hello(&mut c);
        c.handle(Request::Toggle { session: s, what: TOGGLE_TRADITIONAL });
        let saved = crate::state::load(&path).expect("切换后应写盘");
        assert!(saved.traditional && !saved.ascii);
        // 新进程恢复:set_status 后新会话继承
        let mut c2: Core<Mock> = Core::new("wanxiang");
        c2.set_engine(Mock::default());
        c2.set_status(saved);
        let s2 = hello(&mut c2);
        assert_eq!(status_of(&mut c2, s2), saved);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_follows_direct_engine_option_changes() {
        let mut c: Core<Mock> = Core::new("wanxiang");
        c.set_engine(Mock::default());
        let s = hello(&mut c);
        let sid = c.sessions[&s].engine_sid.expect("Hello 时就建好引擎会话");
        // 模拟 Shift 单击:引擎自己把 ascii_mode 切了(ascii_composer),不经过我们的 Toggle
        c.engine.as_mut().unwrap().set_option(sid, "ascii_mode", true);
        assert!(!status_of(&mut c, s).ascii, "还没回读前全局状态没变");
        let _ = key(&mut c, s, 'n');
        assert!(status_of(&mut c, s).ascii, "处理完键后应回读引擎状态,托盘才不会停在旧值");
    }

    #[test]
    fn sync_request_reaches_the_engine() {
        let mut c: Core<Mock> = Core::new("wanxiang");
        c.set_engine(Mock::default());
        let s = hello(&mut c);
        assert_eq!(c.handle(Request::Sync { session: s }).0, Response::Ok);
        assert!(c.sync_user_data());
        assert_eq!(c.engine.as_ref().unwrap().sync_calls.len(), 1, "同步要真的落到引擎上");
        // 未知会话 → NoSession(tip 会重连)
        assert_eq!(c.handle(Request::Sync { session: 99 }).0, Response::NoSession);
    }

    #[test]
    fn toggle_clears_the_composition_and_hides_the_window() {
        let (mut c, s) = core_with_words();
        type_str(&mut c, s, "nihap");
        c.handle(Request::Pos { session: s, visible: true, x: 1, y: 1, h: 1 });
        let (_, cmd) = c.handle(Request::Toggle { session: s, what: TOGGLE_ASCII });
        assert_eq!(cmd, Some(UiCmd::Hide));
        let (r, _) = c.handle(Request::Poll { session: s });
        assert!(matches!(r, Response::Key { ui: None, .. }), "切换模式后不该残留组词");
    }

    #[test]
    fn select_by_click_commits() {
        let mut c: Core<Mock> = Core::new("s");
        c.set_engine(Mock::default());
        let s = hello(&mut c);
        key(&mut c, s, 'a');
        let (r, cmd) = c.handle(Request::Select { session: s, index: 1 });
        assert_eq!(r, Response::Key { eat: true, commit: Some("选1".into()), ui: None });
        assert_eq!(cmd, None); // 此前没显示过
    }

    fn key_raw(c: &mut Core<Mock>, session: u32, vk: u32, ch: char, mods: u8) -> Response {
        c.handle(Request::Key { session, vk, ch: ch as u32, mods }).0
    }

    fn bs(c: &mut Core<Mock>, session: u32, release: bool) -> Response {
        key_raw(c, session, 0x08, '\u{8}', if release { proto::MOD_RELEASE } else { 0 })
    }

    fn punct(c: &mut Core<Mock>, session: u32, ch: char) -> Response {
        let vk = match ch {
            '.' => 0xBE,
            ',' => 0xBC,
            '/' => 0xBF,
            '`' => 0xC0,
            _ => ch.to_ascii_uppercase() as u32,
        };
        key_raw(c, session, vk, ch, 0)
    }

    #[test]
    fn empty_input_backspace_is_never_eaten() {
        let mut c: Core<Mock> = Core::new("s");
        c.set_engine(Mock::default());
        let s = hello(&mut c);
        assert!(matches!(key(&mut c, s, 'a').0, Response::Key { eat: true, .. }));
        // 第一次退格删掉唯一的输入:引擎处理(和用户按退格的直觉一致)
        assert!(matches!(bs(&mut c, s, false), Response::Key { eat: true, .. }));
        // 输入已空:引擎的"退格限制"会吞掉这个键(返回 true),server 必须直接放行给应用。
        // 否则就是用户实测的"已上屏的字删不掉",而且会一直删不掉。
        let before = c.engine.as_ref().unwrap().log.len();
        assert_eq!(bs(&mut c, s, false), Response::Key { eat: false, commit: None, ui: None });
        assert_eq!(c.engine.as_ref().unwrap().log.len(), before, "输入为空时不该再打扰引擎");
        // 抬起照旧送进引擎:它用抬起事件复位"退格限制"的内部状态
        let before = c.engine.as_ref().unwrap().log.len();
        bs(&mut c, s, true);
        assert_eq!(c.engine.as_ref().unwrap().log.len(), before + 1);
    }

    #[test]
    fn auto_punct_after_a_number_stays_half_width() {
        let mut c: Core<Mock> = Core::new("s");
        c.set_engine(Mock::default());
        let s = hello(&mut c);
        // IP 地址:数字交给应用,随后紧挨着的 . 也必须原样交给应用。
        // 核心回归:librime 会按"提交历史里上一个字是数字"把 . 当成数字分隔符,
        // 开一个只有 .、没有候选的组词段(退格会被它吃掉,看起来像"退格没反应")。
        for ch in ['1', '9', '2'] {
            key(&mut c, s, ch);
        }
        let before = c.engine.as_ref().unwrap().log.len();
        assert_eq!(punct(&mut c, s, '.'), Response::Key { eat: false, commit: None, ui: None });
        assert_eq!(c.engine.as_ref().unwrap().log.len(), before, "数字后面的 . 不该进引擎");
        for ch in "168".chars() {
            key(&mut c, s, ch);
        }
        let before = c.engine.as_ref().unwrap().log.len();
        assert_eq!(punct(&mut c, s, '.'), Response::Key { eat: false, commit: None, ui: None });
        assert_eq!(c.engine.as_ref().unwrap().log.len(), before);
        // 紧挨着的 . , : 同理(小数、时间、千分位)
        for ch in ['.', ',', ':'] {
            let mut c: Core<Mock> = Core::new("s");
            c.set_engine(Mock::default());
            let s = hello(&mut c);
            key(&mut c, s, '3');
            let before = c.engine.as_ref().unwrap().log.len();
            assert_eq!(punct(&mut c, s, ch), Response::Key { eat: false, commit: None, ui: None }, "{ch}");
            assert_eq!(c.engine.as_ref().unwrap().log.len(), before, "{ch}");
        }
        // 但 . 之后不是数字了,下一个 . 就交回引擎(中文模式 → 。)
        let mut c: Core<Mock> = Core::new("s");
        c.set_engine(Mock::default());
        let s = hello(&mut c);
        key(&mut c, s, '3');
        punct(&mut c, s, '.');
        let before = c.engine.as_ref().unwrap().log.len();
        punct(&mut c, s, '.');
        assert_eq!(c.engine.as_ref().unwrap().log.len(), before + 1, "不是数字后面,标点交回引擎");
        // 修 IP 地址:退格删掉一位之后,下一个点仍然是"数字后面"(记录会跟着退格回退)
        let mut c: Core<Mock> = Core::new("s");
        c.set_engine(Mock::default());
        let s = hello(&mut c);
        for ch in "192".chars() {
            key(&mut c, s, ch);
        }
        punct(&mut c, s, '.');
        assert!(matches!(bs(&mut c, s, false), Response::Key { eat: false, .. }), "空输入的退格交给应用");
        key(&mut c, s, '6');
        let before = c.engine.as_ref().unwrap().log.len();
        assert_eq!(punct(&mut c, s, '.'), Response::Key { eat: false, commit: None, ui: None });
        assert_eq!(c.engine.as_ref().unwrap().log.len(), before, "退格回退到数字后面,. 仍然半角");
    }

    #[test]
    fn auto_punct_after_chinese_text_and_in_ascii_mode() {
        let mut c: Core<Mock> = Core::new("s");
        c.set_engine(Mock::default());
        let s = hello(&mut c);
        // 中文模式、中文上屏之后:标点交给引擎(→ 。，)
        type_str(&mut c, s, "ni");
        key(&mut c, s, ' '); // 上屏"字字"
        let before = c.engine.as_ref().unwrap().log.len();
        punct(&mut c, s, '.');
        assert_eq!(c.engine.as_ref().unwrap().log.len(), before + 1, "中文模式的中文标点交给引擎");
        // Shift(切英文)之后:标点原样交给应用
        c.handle(Request::Toggle { session: s, what: TOGGLE_ASCII });
        let before = c.engine.as_ref().unwrap().log.len();
        assert_eq!(punct(&mut c, s, ','), Response::Key { eat: false, commit: None, ui: None });
        assert_eq!(c.engine.as_ref().unwrap().log.len(), before, "英文模式标点不进引擎");
        // 反查前缀 ` 和符号菜单前缀 / 始终留给引擎
        for ch in ['`', '/'] {
            let before = c.engine.as_ref().unwrap().log.len();
            punct(&mut c, s, ch);
            assert_eq!(c.engine.as_ref().unwrap().log.len(), before + 1, "{ch} 应交给引擎");
        }
        // Ctrl+. 交给引擎/应用
        let before = c.engine.as_ref().unwrap().log.len();
        key_raw(&mut c, s, 0xBE, '.', proto::MOD_CTRL);
        assert_eq!(c.engine.as_ref().unwrap().log.len(), before + 1, "Ctrl+. 交给引擎/应用");
    }

    #[test]
    fn punct_mode_chinese_always_uses_the_engine() {
        let mut c: Core<Mock> = Core::new("s");
        c.set_engine(Mock::default());
        c.set_punct(PunctMode::Chinese);
        let s = hello(&mut c);
        key(&mut c, s, '1'); // 即使数字后面,也交给引擎
        let before = c.engine.as_ref().unwrap().log.len();
        punct(&mut c, s, '.');
        assert_eq!(c.engine.as_ref().unwrap().log.len(), before + 1);
    }

    #[test]
    fn punct_mode_ascii_always_stays_half_width() {
        let mut c: Core<Mock> = Core::new("s");
        c.set_engine(Mock::default());
        c.set_punct(PunctMode::Ascii);
        let s = hello(&mut c);
        for ch in ['.', ',', ':', '!', '?', '(', ')', '"', '\'', '-', '_', '=', '\\'] {
            let before = c.engine.as_ref().unwrap().log.len();
            assert_eq!(punct(&mut c, s, ch), Response::Key { eat: false, commit: None, ui: None }, "{ch}");
            assert_eq!(c.engine.as_ref().unwrap().log.len(), before, "{ch} 不该进引擎");
        }
    }

    #[test]
    fn ascii_punct_with_composition_commits_the_candidate_first() {
        let mut c: Core<Mock> = Core::new("s");
        c.set_engine(Mock::default());
        c.set_punct(PunctMode::Ascii);
        let s = hello(&mut c);
        type_str(&mut c, s, "ni");
        let (r, _) = c.handle(Request::Key { session: s, vk: 0xBE, ch: '.' as u32, mods: 0 });
        assert_eq!(r, Response::Key { eat: true, commit: Some("字字.".into()), ui: None });
        // 引擎里不留"只有标点"的组词段,所以不存在需要退格去删的隐形预编辑
        let (r, _) = c.handle(Request::Poll { session: s });
        assert!(matches!(r, Response::Key { ui: None, .. }), "{r:?}");
    }

    /// 模拟多候选词典引擎(如 sm -> 审美/说明/什么),用于验证渐进习惯重排与选词映射。
    struct DictMock {
        buf: HashMap<usize, String>,
        commit: HashMap<usize, String>,
        next: usize,
        words: Vec<&'static str>,
    }
    impl DictMock {
        fn new(words: Vec<&'static str>) -> Self {
            Self { buf: HashMap::new(), commit: HashMap::new(), next: 0, words }
        }
    }
    impl Engine for DictMock {
        fn create_session(&mut self) -> Option<usize> {
            self.next += 1;
            Some(self.next)
        }
        fn destroy_session(&mut self, _: usize) {}
        fn process_key(&mut self, sid: usize, keysym: i32, _: i32) -> bool {
            let b = self.buf.entry(sid).or_default();
            match keysym {
                0x61..=0x7a => {
                    b.push(keysym as u8 as char);
                    true
                }
                0x20 if !b.is_empty() => {
                    self.commit.insert(sid, self.words[0].into());
                    b.clear();
                    true
                }
                0x31..=0x39 if !b.is_empty() => {
                    let idx = (keysym - 0x31) as usize;
                    if let Some(w) = self.words.get(idx) {
                        self.commit.insert(sid, (*w).into());
                        b.clear();
                        true
                    } else {
                        false
                    }
                }
                _ => false,
            }
        }
        fn take_commit(&mut self, sid: usize) -> Option<String> {
            self.commit.remove(&sid)
        }
        fn snapshot(&mut self, sid: usize) -> Option<Snapshot> {
            let b = self.buf.get(&sid)?;
            if b.is_empty() {
                return None;
            }
            let cands = self.words.iter().take(3).map(|w| Cand { text: (*w).into(), comment: String::new() }).collect();
            Some(Snapshot { preedit: b.clone(), caret: b.len(), cands, highlighted: 0, page: 0, last_page: false, covered: true })
        }
        fn candidates(&mut self, sid: usize, limit: usize) -> Vec<Cand> {
            if self.buf.get(&sid).map(|s| s.is_empty()).unwrap_or(true) {
                return Vec::new();
            }
            self.words.iter().take(limit).map(|w| Cand { text: (*w).into(), comment: String::new() }).collect()
        }
        fn clear(&mut self, sid: usize) {
            self.buf.remove(&sid);
        }
        fn select_on_page(&mut self, sid: usize, index: usize) -> bool {
            self.select_candidate(sid, index)
        }
        fn select_candidate(&mut self, sid: usize, index: usize) -> bool {
            if let Some(w) = self.words.get(index) {
                self.commit.insert(sid, (*w).into());
                self.buf.remove(&sid);
                true
            } else {
                false
            }
        }
        fn select_schema(&mut self, _: usize, _: &str) -> bool {
            true
        }
        fn raw_input(&mut self, sid: usize) -> String {
            self.buf.get(&sid).cloned().unwrap_or_default()
        }
        fn get_option(&mut self, _: usize, _: &str) -> bool {
            false
        }
        fn set_option(&mut self, _: usize, _: &str, _: bool) {}
        fn sync_user_data(&mut self) -> bool {
            true
        }
    }

    #[test]
    fn gradual_rerank_does_not_promote_on_first_pick_and_maps_space_and_digits() {
        let mut c = Core::new("wanxiang");
        c.set_engine(DictMock::new(vec!["审美", "说明", "什么", "司马"]));
        let (Response::HelloAck { session: s, .. }, _) = c.handle(Request::Hello { version: 1, pid: 1, exe: "t.exe".into() }) else {
            panic!("hello");
        };
        let type_sm = |c: &mut Core<DictMock>| {
            c.handle(Request::Key { session: s, vk: 0x53, ch: 's' as u32, mods: 0 });
            let (Response::Key { ui: Some(u), .. }, _) = c.handle(Request::Key { session: s, vk: 0x4D, ch: 'm' as u32, mods: 0 }) else {
                panic!("sm ui");
            };
            u
        };

        // 第 1 次选第 3 个"什么"
        let u = type_sm(&mut c);
        assert_eq!(u.cands[0].text, "审美");
        let (r, _) = c.handle(Request::Key { session: s, vk: 0x33, ch: '3' as u32, mods: 0 });
        assert_eq!(r, Response::Key { eat: true, commit: Some("什么".into()), ui: None });

        // 选 1 次后:排名不动("审美"仍第 1)
        let u = type_sm(&mut c);
        assert_eq!(u.cands[0].text, "审美");
        assert_eq!(u.cands[2].text, "什么");

        // 第 2 次选"什么":升到第 2(不直接跳顶)
        let (r, _) = c.handle(Request::Key { session: s, vk: 0x33, ch: '3' as u32, mods: 0 });
        assert_eq!(r, Response::Key { eat: true, commit: Some("什么".into()), ui: None });
        let u = type_sm(&mut c);
        assert_eq!(u.cands[0].text, "审美");
        assert_eq!(u.cands[1].text, "什么");

        // 第 3 次按数字 2 选"什么":映射回引擎索引 2 上屏"什么",下一次升至第 1
        let (r, _) = c.handle(Request::Key { session: s, vk: 0x32, ch: '2' as u32, mods: 0 });
        assert_eq!(r, Response::Key { eat: true, commit: Some("什么".into()), ui: None });
        let u = type_sm(&mut c);
        assert_eq!(u.cands[0].text, "什么");
        assert_eq!(u.cands[1].text, "审美");

        // 此时按空格应直接上屏重排后的第 1 项"什么",而不是引擎原第 1 项"审美"
        let (r, _) = c.handle(Request::Key { session: s, vk: 0x20, ch: ' ' as u32, mods: 0 });
        assert_eq!(r, Response::Key { eat: true, commit: Some("什么".into()), ui: None });
    }
}
