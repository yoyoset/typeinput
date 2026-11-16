//! 服务端核心:会话表 + "请求 → 应答 + 候选窗指令"。和管道、窗口、真实引擎都无关,
//! 引擎用 [`Engine`] trait 注入,所以可以用 mock 引擎直接单元测试(测试纪律:核心逻辑是纯函数/可独立测)。

use std::collections::HashMap;

use engine::keymap::map_key;
use engine::{Engine, Snapshot};
use proto::{Request, Response, Ui};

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
    /// tip 报告的光标矩形;None 表示这轮组词还没报告过位置,或应用要自己画候选(不需要我们画)。
    pos: Option<(i32, i32, i32)>,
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
        Core { engine: None, schema: schema.to_string(), sessions: HashMap::new(), next_id: 1, shown_by: None, spare: None }
    }

    pub fn set_engine(&mut self, e: E) {
        self.engine = Some(e);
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
        let ui = eng.snapshot(sid).map(to_ui);
        let s = self.sessions.get_mut(&session).unwrap();
        s.last_ui = ui.clone();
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

    pub fn handle(&mut self, req: Request) -> (Response, Option<UiCmd>) {
        match req {
            Request::Hello { version: _, pid: _, exe } => {
                // 版本协商策略:服务端总是回自己的版本,双方都按较小的那个说话(目前只有 v1)
                let id = self.next_id;
                self.next_id += 1;
                self.sessions.insert(id, Sess { engine_sid: None, exe, last_ui: None, pos: None });
                (Response::HelloAck { version: proto::VERSION, session: id }, None)
            }
            Request::Key { session, vk, ch, mods } => {
                if !self.sessions.contains_key(&session) {
                    return (Response::Err("未知会话".into()), None);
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
                let cmd = s.last_ui.clone().map(|ui| {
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
                }
                (Response::Ok, self.hide(session))
            }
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
    fn spare_session_is_used_and_refilled() {
        let mut c: Core<Mock> = Core::new("luna");
        assert!(!c.wants_spare(), "引擎没就绪时不需要备用会话");
        c.set_engine(Mock::default());
        assert!(c.wants_spare());
        c.make_spare();
        assert!(!c.wants_spare());
        let s = hello(&mut c);
        key(&mut c, s, 'a'); // 领用备用会话
        assert!(c.wants_spare(), "领用之后要补");
        c.make_spare();
        assert_eq!(c.engine.as_ref().unwrap().schema.as_deref(), Some("luna"));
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
