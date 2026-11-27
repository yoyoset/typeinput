//! typeinput-server:每个 Windows 用户一个常驻进程。
//!
//! 职责(v2 §3):会话管理、引擎(librime)、候选窗、和 tip.dll 的管道协议。
//! 不在键盘路径上做任何慢事:引擎首次部署(新账户实测 ~19s)在后台线程里做,期间所有键都放行给应用。
//!
//! 用法: typeinput-server [--config <文件>]
//! 退出:控制台事件 / 注销关机(见 `shutdown.rs`);单实例,重复启动会立刻退出。
//!
//! 子系统:**release 用 windows 子系统**(GUI)——它是常驻后台进程,登录自启项直接运行时
//! 如果还是 console 子系统,Windows 会弹一个黑窗(用户实测)。debug 构建保留控制台,方便看输出。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod core;
mod corrector;
mod log;
mod policy;
mod ranker;
mod shutdown;
mod state;
mod ui;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use engine::config::{parse_kv, Config};
use engine::rime::{InitOptions, RimeEngine};
use proto::{Request, Response};

type SharedCore = Arc<std::sync::Mutex<core::Core<RimeEngine>>>;

fn env_lookup(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|s| !s.is_empty())
}

fn load_config() -> Config {
    let defaults = Config::defaults(&env_lookup);
    let args: Vec<String> = std::env::args().collect();
    let path = args
        .iter()
        .position(|a| a == "--config")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from)
        .or_else(|| env_lookup("APPDATA").map(|a| PathBuf::from(a).join("TypeInput").join("config.txt")));
    let mut cfg = defaults;
    if let Some(p) = path {
        if let Ok(text) = std::fs::read_to_string(&p) {
            let (c, unknown) = cfg.apply(&parse_kv(&text), &env_lookup);
            cfg = c;
            for k in unknown {
                log::log(&format!("配置文件 {} 里有不认识的键: {k}", p.display()));
            }
        }
    }
    // 环境变量覆盖(测试/排查用)
    let mut kv = std::collections::BTreeMap::new();
    for (env, key) in [
        ("TYPEINPUT_SCHEMA", "schema"),
        ("TYPEINPUT_USER_DIR", "rime_user_dir"),
        ("TYPEINPUT_SHARED_DIR", "rime_shared_dir"),
        ("TYPEINPUT_RANK_FILE", "rank_file"),
        ("TYPEINPUT_STATE_FILE", "state_file"),
    ] {
        if let Some(v) = env_lookup(env) {
            kv.insert(key.to_string(), v);
        }
    }
    cfg.apply(&kv, &env_lookup).0
}

fn single_instance(sid: &str) -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;
    let name: Vec<u16> = format!("Local\\typeinput-server-{sid}").encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        match CreateMutexW(None, true, PCWSTR(name.as_ptr())) {
            Ok(h) => {
                let _ = h; // HANDLE 没有 Drop,不关闭就等于进程存活期间一直持有
                GetLastError() != ERROR_ALREADY_EXISTS
            }
            Err(_) => true,
        }
    }
}

fn start_engine(core: SharedCore, cfg: Config) {
    std::thread::Builder::new()
        .name("engine-init".into())
        .spawn(move || {
            let rime_dll = cfg.shared_dir.parent().map(|p| p.join("rime.dll")).unwrap_or_else(|| PathBuf::from("rime.dll"));
            // 用我们自己写的标记文件判断"部署完成",不用 build/default.yaml:部署中途被杀时 default.yaml 已经存在,
            // 但编译结果不完整(P1 测试里就遇到过一次)
            let marker = cfg.user_dir.join("build").join(".typeinput_deployed");
            let marker_time = std::fs::metadata(&marker).and_then(|m| m.modified()).ok();
            // 用户目录顶层的 yaml(自定义配置、词库层生成的词典等)比标记新,就要重新部署。
            // 但 user.yaml / installation.yaml 是 **librime 运行时自己写的状态文件**,每次运行都会更新
            // (部署后一秒就比标记新)——不排除它们的话,每次启动都白白重新部署 ~1 秒(实测踩过,
            // 表现就是"server 拉起慢")。
            let sources: Vec<std::time::SystemTime> = std::fs::read_dir(&cfg.user_dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| {
                    let p = e.path();
                    p.extension().map(|x| x == "yaml").unwrap_or(false) && engine::config::is_config_yaml(&p)
                })
                .filter_map(|e| e.metadata().and_then(|m| m.modified()).ok())
                .collect();
            let deployed = !engine::config::needs_deploy(marker_time, sources);
            let t0 = std::time::Instant::now();
            log::log(&format!("引擎初始化开始 rime={} shared={} user={} deploy={}", rime_dll.display(), cfg.shared_dir.display(), cfg.user_dir.display(), !deployed));
            let r = RimeEngine::new(&InitOptions { rime_dll: &rime_dll, shared_dir: &cfg.shared_dir, user_dir: &cfg.user_dir, log_dir: &cfg.log_dir, deploy: !deployed });
            match r {
                Ok(e) => {
                    log::log(&format!("引擎就绪 librime {} 耗时 {:?}", e.version, t0.elapsed()));
                    if !deployed {
                        let _ = std::fs::write(&marker, b"ok");
                    }
                    let mut g = core.lock().unwrap_or_else(|p| p.into_inner());
                    g.set_engine(e);
                    g.prepare_sessions(); // 引擎晚于连接就绪时,给已连上的会话补建
                    g.make_spare(); // 同时把词典等预热进内存
                    g.make_probe(); // 错打纠正的探测会话
                    // 词频表(rime_layer.py 生成);没有就不做错打纠正,其它功能照常
                    drop(g);
                    match std::fs::read_to_string(cfg.user_dir.join("typeinput_words.tsv")) {
                        Ok(text) => {
                            let t = engine::typo::WordTable::parse(&text, 1);
                            log::log(&format!("词频表 {} 条,错打纠正已启用", t.len()));
                            core.lock().unwrap_or_else(|p| p.into_inner()).set_words(Arc::new(t));
                        }
                        Err(_) => log::log("没有 typeinput_words.tsv,错打纠正未启用(运行 tools/rime_layer.py 生成)"),
                    }
                    log::log(&format!("预热完成,总耗时 {:?}", t0.elapsed()));
                }
                // 引擎起不来时 server 继续跑、所有键放行:用户能继续正常打字(英文),而不是被卡死
                Err(e) => log::log(&format!("引擎初始化失败,所有键将放行给应用: {e}")),
            }
        })
        .expect("启动引擎线程");
}

/// 正在同步词库(同步要独占引擎,可能几秒)。按键在同步期间直接放行,不等引擎锁,
/// 否则 250ms 超时会让 tip 断开重连、这期间打出来的字变成英文。
static SYNCING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn serve(mut pipe: std::fs::File, core: SharedCore, ui: ui::UiHandle, trig: Arc<corrector::Trigger>) {
    let mut mine: Vec<u32> = Vec::new();
    while let Ok(frame) = proto::read_frame(&mut pipe) {
        let t0 = std::time::Instant::now();
        let (resp, cmd) = match proto::decode_request(&frame) {
            Ok(req) if SYNCING.load(std::sync::atomic::Ordering::SeqCst) && matches!(req, Request::Key { .. }) => {
                // 同步占着引擎:这个键先交给应用,别让它等。
                (Response::Key { eat: false, commit: None, ui: None }, None)
            }
            Ok(req) => {
                let is_hello = matches!(req, Request::Hello { .. });
                let is_sync = matches!(req, Request::Sync { .. });
                let is_reload = matches!(req, Request::ReloadSettings { .. });
                // 会改变输入状态、或者需要尽快拿到引擎的请求:先让纠错线程放弃手上的活,再去拿引擎锁
                if matches!(req, Request::Key { .. } | Request::Select { .. } | Request::Clear { .. } | Request::Focus { .. } | Request::Bye { .. } | Request::Hello { .. } | Request::GetStatus { .. }) {
                    corrector::KEY_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                let session_of_key = if let Request::Key { session, .. } = &req { Some(*session) } else { None };
                let (mut r, c) = core.lock().unwrap_or_else(|p| p.into_inner()).handle(req);
                if is_reload && r == Response::Ok {
                    let cfg = load_config();
                    if core.lock().unwrap_or_else(|p| p.into_inner()).update_settings(&cfg.schema, cfg.punct) {
                        ui.send(core::UiCmd::Hide);
                        ui.set_style(cfg.cand);
                        log::log("设置已热加载");
                    } else {
                        r = Response::Err(format!("无法切换到方案 {}", cfg.schema));
                    }
                }
                if is_sync {
                    // 同步要合并 LevelDB、可能几秒:丢到后台,绝不占按键线程。同一时间只允许一个。
                    if !SYNCING.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        let core2 = core.clone();
                        let ui2 = ui.clone();
                        let spawned = std::thread::Builder::new().name("rime-sync".into()).spawn(move || {
                            let t = std::time::Instant::now();
                            let ok = core2.lock().unwrap_or_else(|p| p.into_inner()).sync_user_data();
                            log::log(&format!("词库同步{} 耗时 {:?}", if ok { "完成" } else { "失败(引擎未就绪?)" }, t.elapsed()));
                            ui2.send(core::UiCmd::Hide); // 同步会清掉组词,候选窗也收起来
                            SYNCING.store(false, std::sync::atomic::Ordering::SeqCst);
                        });
                        if spawned.is_err() {
                            SYNCING.store(false, std::sync::atomic::Ordering::SeqCst);
                            log::log("词库同步:后台线程启动失败");
                        }
                    } else {
                        log::log("词库同步:已有一次在跑,忽略");
                    }
                }
                if let (Some(sess), Response::Key { ui: Some(_), .. }) = (session_of_key, &r) {
                    trig.notify(sess); // 还在组词:停顿后算纠错
                }
                if is_hello {
                    if let Response::HelloAck { session, .. } = &r {
                        mine.push(*session);
                    }
                }
                (r, c)
            }
            Err(Ok(t)) => (Response::Unknown(t), None),
            Err(Err(e)) => (Response::Err(format!("请求损坏: {}", e.0)), None),
        };
        if let Some(c) = cmd {
            ui.send(c);
        }
        let ms = t0.elapsed().as_millis();
        if ms > 50 {
            log::log(&format!("慢请求 {ms} ms"));
        }
        if proto::write_frame(&mut pipe, &proto::encode_response(&resp)).is_err() {
            break;
        }
    }
    let mut g = core.lock().unwrap_or_else(|p| p.into_inner());
    for s in mine {
        if let (_, Some(c)) = g.handle(Request::Bye { session: s }) {
            ui.send(c);
        }
    }
}

fn main() {
    use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let sid = match ipc::current_user_sid() {
        // TYPEINPUT_INSTANCE 只给测试用:让测试用的 server 和真正在跑的互不干扰(管道名和单实例锁都带后缀)
        Ok(s) => s,
        Err(e) => {
            eprintln!("取不到当前用户 SID: {e}");
            std::process::exit(1);
        }
    };
    let inst = format!("{sid}{}", env_lookup("TYPEINPUT_INSTANCE").unwrap_or_default());
    if !single_instance(&inst) {
        return;
    }
    let cfg = load_config();
    log::init(&cfg.log_dir);
    log::log(&format!("启动 sid={sid} schema={} user_dir={}", cfg.schema, cfg.user_dir.display()));
    log::log(&format!("候选窗 字体={} 字号={} 主题={:?}", cfg.cand.font, cfg.cand.size, cfg.cand.theme));

    let core: SharedCore = {
        let mut c = core::Core::new(&cfg.schema);
        c.set_punct(cfg.punct);
        // 恢复上次的中/英、简/繁(见 state.rs);新会话创建时会应用这份状态
        if let Some(st) = state::load(&cfg.state_path) {
            log::log(&format!("恢复输入状态 ascii={} traditional={}", st.ascii, st.traditional));
            c.set_status(st);
        }
        c.set_state_path(cfg.state_path.clone());
        let ranker = ranker::Ranker::load(&cfg.rank_path);
        log::log(&format!("习惯排序已加载 {} 条 ({})", ranker.len(), cfg.rank_path.display()));
        c.set_ranker(ranker, Some(cfg.rank_path.clone()));
        Arc::new(Mutex::new(c))
    };
    let ui = ui::spawn(cfg.cand.clone());
    let trig = Arc::new(corrector::Trigger::new());
    shutdown::install(core.clone());
    // 习惯排序后台防抖落盘:每 3 秒检查一次,仅在 dirty 时在锁外原子写盘,不阻塞上屏
    {
        let c = core.clone();
        let _ = std::thread::Builder::new().name("ranker-flush".into()).spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(3));
            let pending = c.lock().unwrap_or_else(|p| p.into_inner()).take_ranker_flush();
            if let Some((path, content)) = pending {
                if let Err(e) = ranker::Ranker::write_atomic(&path, &content) {
                    log::log(&format!("保存习惯排序失败: {e}"));
                }
            }
        });
    }
    {
        let (c, u, t) = (core.clone(), ui.clone(), trig.clone());
        corrector::spawn(c, u, t);
    }
    start_engine(core.clone(), cfg);

    let name = ipc::pipe_name_for(&inst);
    let sddl = ipc::pipe_sddl(&sid);
    log::log(&format!("管道 {name}"));
    loop {
        match ipc::accept(&name, &sddl) {
            Ok(pipe) => {
                let (c, u, t) = (core.clone(), ui.clone(), trig.clone());
                std::thread::Builder::new().name("client".into()).spawn(move || serve(pipe, c, u, t)).ok();
            }
            Err(e) => {
                log::log(&format!("accept 失败: {e}"));
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        }
    }
}
