//! 服务端核心:会话表 + "请求 → 应答 + 候选窗指令"。和管道、窗口、真实引擎都无关,
//! 引擎用 [`Engine`] trait 注入,所以可以用 mock 引擎直接单元测试(测试纪律:核心逻辑是纯函数/可独立测)。

use std::collections::HashMap;
use std::sync::Arc;

use engine::keymap::map_key;
use engine::typo::WordTable;
use engine::{Engine, Snapshot};
use proto::{Cand, Request, Response, Ui};

/// 纠错候选在候选窗里的注释(也用来在界面上区分它们不是引擎给的)。
pub const CORRECTION_COMMENT: &str = "纠错";

/// 需要 UI 线程执行的候选窗动作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiCmd {
    Show { ui: Ui, x: i32, y: i32, h: i32 },
    Hide,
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
        Core { engine: None, schema: schema.to_string(), sessions: HashMap::new(), next_id: 1, shown_by: None, spare: None, words: None, probe: None }
    }

    pub fn set_engine(&mut self, e: E) {
        self.engine = Some(e);
    }

    /// 引擎晚于连接就绪时,给已经连上的会话补建引擎会话(同样不留给第一个键)。
    pub fn prepare_sessions(&mut self) {
        let ids: Vec<u32> = self.sessions.keys().copied().collect();
        for id in ids {
            self.engine_sid(id);
        }
    }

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
    pub fn probe_query(&mut self, input: &str) -> Option<String> {
        let (eng, sid) = (self.engine.as_mut()?, self.probe?);
        eng.clear(sid);
        for ch in input.chars() {
            eng.process_key(sid, ch as i32, 0);
        }
        let top = eng.snapshot(sid).and_then(|s| s.cands.into_iter().next()).map(|c| c.text);
        eng.clear(sid);
        top
    }

    /// 会话当前的 gen(供调用方判断"用户是否又动过键盘")。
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

    pub fn engine_ready(&self) -> bool {
        self.engine.is_some()
    }

    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    pub fn exe_of(&self, session: u32) -> Option<&str> {
        self.sessions.get(&session).map(|s| s.exe.as_str())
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
    fn engine_sid(&mut self, session: u32) -> Option<usize> {
        let eng = self.engine.as_mut()?;
        let s = self.sessions.get_mut(&session)?;
        if s.engine_sid.is_none() {
            let sid = match self.spare.take() {
                Some(sid) => sid,
                None => {
                    let sid = eng.create_session()?;
                    eng.select_schema(sid, &self.schema);
                    sid
                }
            };
            s.engine_sid = Some(sid);
        }
        s.engine_sid
    }

    /// 键处理后统一生成应答:取 commit 和当前显示状态,并决定候选窗动作。
    fn after_key(&mut self, session: u32, eat: bool) -> (Response, Option<UiCmd>) {
        let sid = self.engine_sid(session).expect("调用前已确认引擎和会话存在");
        let eng = self.engine.as_mut().unwrap();
        let commit = eng.take_commit(sid);
        let snap = eng.snapshot(sid);
        let covered = snap.as_ref().map(|x| x.covered).unwrap_or(false);
        let ui = snap.map(to_ui);
        let s = self.sessions.get_mut(&session).unwrap();
        s.last_ui = ui.clone();
        s.last_covered = covered;
        s.gen += 1;
        s.corr.clear(); // 输入变了,旧的纠错作废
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
        }
        (Response::Key { eat: true, commit: Some(text), ui: None }, self.hide(session))
    }

    pub fn handle(&mut self, req: Request) -> (Response, Option<UiCmd>) {
        match req {
            Request::Hello { version: _, pid: _, exe } => {
                // 版本协商策略:服务端总是回自己的版本,双方都按较小的那个说话(目前只有 v1)
                let id = self.next_id;
                self.next_id += 1;
                self.sessions.insert(id, Sess { engine_sid: None, exe, last_ui: None, last_covered: false, pos: None, gen: 0, corr: Vec::new() });
                // 在 Hello 里就建好引擎会话:接万象后新建会话要 ~550ms,不能留到第一个键的路径上。
                // tip 在后台线程里等 Hello 应答,这点耗时用户感觉不到。引擎没就绪时留到第一个键(此时键本来就放行)。
                if self.engine.is_some() {
                    self.engine_sid(id);
                }
                (Response::HelloAck { version: proto::VERSION, session: id }, None)
            }
            Request::Key { session, vk, ch, mods } => {
                if !self.sessions.contains_key(&session) {
                    return (Response::Err("未知会话".into()), None);
                }
                // 纠错候选排在当前页候选之后,标号接着往下数(页里 6 个,纠错就是 7、8)。按对应数字键直接选它。
                if let Some(text) = self.take_correction_by_digit(session, ch, mods) {
                    return self.commit_correction(session, text);
                }
                let Some((keysym, mask)) = map_key(vk, ch, mods) else {
                    return (Response::Key { eat: false, commit: None, ui: None }, None);
                };
                if self.engine_sid(session).is_none() {
                    return (Response::Key { eat: false, commit: None, ui: None }, None);
                }
                let sid = self.sessions[&session].engine_sid.unwrap();
                let eat = self.engine.as_mut().unwrap().process_key(sid, keysym, mask);
                self.after_key(session, eat)
            }
            Request::Select { session, index } => {
                if self.engine_sid(session).is_none() {
                    return (Response::Err("引擎未就绪".into()), None);
                }
                let sid = self.sessions[&session].engine_sid.unwrap();
                let ok = self.engine.as_mut().unwrap().select_on_page(sid, index as usize);
                self.after_key(session, ok)
            }
            Request::Pos { session, visible, x, y, h } => {
                let Some(s) = self.sessions.get_mut(&session) else {
                    return (Response::Err("未知会话".into()), None);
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
                }
                (Response::Ok, self.hide(session))
            }
            Request::Poll { session } => match self.sessions.get(&session) {
                Some(s) => (Response::Key { eat: false, commit: None, ui: Self::full_ui(s) }, None),
                None => (Response::Err("未知会话".into()), None),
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
    #[derive(Default)]
    struct Mock {
        buf: HashMap<usize, String>,
        commit: HashMap<usize, String>,
        next: usize,
        schema: Option<String>,
        destroyed: Vec<usize>,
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
    fn engine_not_ready_passes_keys_through() {
        let mut c: Core<Mock> = Core::new("s");
        let s = hello(&mut c);
        assert_eq!(key(&mut c, s, 'a').0, Response::Key { eat: false, commit: None, ui: None });
        c.set_engine(Mock::default());
        // 引擎晚于连接就绪后,同一个会话可以直接用
        let (r, _) = key(&mut c, s, 'a');
        assert!(matches!(r, Response::Key { eat: true, ui: Some(_), .. }), "{r:?}");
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
        assert!(matches!(c.handle(Request::Key { session: 99, vk: 0x41, ch: 97, mods: 0 }).0, Response::Err(_)));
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
        let s = hello(&mut c);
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
        assert_eq!(c.probe_query("nihao").as_deref(), Some("候选一"));
        // 探测不影响用户正在输入的会话
        let job = c.correction_job(s).unwrap();
        assert_eq!(job.input, "ni");
        // 没有探测会话时查不出东西
        let mut c2: Core<Mock> = Core::new("s");
        c2.set_engine(Mock::default());
        assert_eq!(c2.probe_query("nihao"), None);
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
}
