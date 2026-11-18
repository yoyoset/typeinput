//! 错打纠正的后台线程。
//!
//! 为什么是独立线程:一次要查几十个变体,每个要打若干个键(实测整个过程 ~0.5 s),放进按键路径会卡打字。
//! 锁的粒度:每查一个变体才拿一次引擎锁;每个探测键前后都检查"用户是不是又按键了",一旦有新键立刻放弃,
//! 所以最坏只让一个键多等一个探测键的时间(~几 ms)。
//!
//! 和按键路径的唯一耦合是 [`KEY_SEQ`]:server 在**拿引擎锁之前**把它加一,纠错线程据此让路。
//! 这也让"切换输入法时的 Hello"不会被纠错挡住(实测从 61 ms 降到 19 ms)。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use engine::typo::{propose, Params};

use crate::{log, ui, SharedCore};

/// 每处理一次会改变输入、或者需要尽快拿到引擎的请求就加一(在拿引擎锁**之前**加)。
pub static KEY_SEQ: AtomicU64 = AtomicU64::new(0);

/// 用户停顿多久才开始算纠错:连续打字时不算,避免和打字争引擎。
const CORRECTION_IDLE: Duration = Duration::from_millis(150);

/// 纠错线程的待办:(会话, 最后一次键的时刻)。
pub struct Trigger {
    pending: Mutex<Option<(u32, Instant)>>,
    cv: Condvar,
}

impl Trigger {
    pub fn new() -> Trigger {
        Trigger { pending: Mutex::new(None), cv: Condvar::new() }
    }

    pub fn notify(&self, session: u32) {
        *self.pending.lock().unwrap_or_else(|p| p.into_inner()) = Some((session, Instant::now()));
        self.cv.notify_one();
    }
}

/// 哨兵:测试里没有纠错线程时用它代替 Trigger。
pub fn spawn(core: SharedCore, ui: ui::UiHandle, trig: Arc<Trigger>) {
    std::thread::Builder::new().name("corrector".into()).spawn(move || run(core, ui, trig)).expect("启动纠错线程");
}

fn run(core: SharedCore, ui: ui::UiHandle, trig: Arc<Trigger>) {
    loop {
        let (session, when) = {
            let mut g = trig.pending.lock().unwrap_or_else(|p| p.into_inner());
            loop {
                if let Some(p) = *g {
                    break p;
                }
                g = trig.cv.wait(g).unwrap_or_else(|p| p.into_inner());
            }
        };
        let due = when + CORRECTION_IDLE;
        let now = Instant::now();
        if now < due {
            std::thread::sleep(due - now);
        }
        {
            // 睡的时候又来了新键(待办被覆盖)就重新等,不处理旧的
            let mut g = trig.pending.lock().unwrap_or_else(|p| p.into_inner());
            if *g != Some((session, when)) {
                continue;
            }
            *g = None;
        }
        let seq0 = KEY_SEQ.load(Ordering::SeqCst);
        let (job, words) = {
            let mut g = core.lock().unwrap_or_else(|p| p.into_inner());
            (g.correction_job(session), g.words())
        };
        let (Some(job), Some(words)) = (job, words) else { continue };
        let t0 = Instant::now();
        let cancel = || KEY_SEQ.load(Ordering::SeqCst) != seq0;
        // 探测会话每打一个字符就检查一次 cancel:纠错是后台活,不能把引擎锁占太久
        let mut lookup = |v: &str| core.lock().unwrap_or_else(|p| p.into_inner()).probe_query(v, &cancel);
        // 首选只覆盖了部分输入时,当前页的候选不是对整个输入的解释,不拿它们的词频去压制纠错
        let existing: Vec<String> = if job.top0_covers_input { job.page.clone() } else { Vec::new() };
        let props = propose(&job.input, &existing, &words, &Params::default(), &mut lookup, &cancel);
        if props.is_empty() || cancel() {
            continue;
        }
        let texts: Vec<String> = props.into_iter().map(|p| p.text).collect();
        log::log(&format!("纠错 {:?}(首选 {:?})→ {:?},耗时 {:?}", job.input, job.top0, texts, t0.elapsed()));
        let cmd = core.lock().unwrap_or_else(|p| p.into_inner()).set_corrections(job.session, job.gen, texts);
        if let Some(c) = cmd {
            ui.send(c);
        }
    }
}
