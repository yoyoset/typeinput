//! typeinput-server:每个 Windows 用户一个常驻进程。
//!
//! 职责(v2 §3):会话管理、引擎(librime)、候选窗、和 tip.dll 的管道协议。
//! 不在键盘路径上做任何慢事:引擎首次部署(新账户实测 ~19s)在后台线程里做,期间所有键都放行给应用。
//!
//! 用法: typeinput-server [--config <文件>]
//! 退出:没有主动退出机制(跟随登录会话);单实例,重复启动会立刻退出。

mod core;
mod log;
mod ui;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use engine::config::{parse_kv, Config};
use engine::rime::{InitOptions, RimeEngine};
use proto::{Request, Response};

type SharedCore = Arc<Mutex<core::Core<RimeEngine>>>;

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
    for (env, key) in [("TYPEINPUT_SCHEMA", "schema"), ("TYPEINPUT_USER_DIR", "rime_user_dir"), ("TYPEINPUT_SHARED_DIR", "rime_shared_dir")] {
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
            let deployed = marker.exists();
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
                    g.make_spare(); // 同时把词典等预热进内存
                    log::log(&format!("预热完成,总耗时 {:?}", t0.elapsed()));
                }
                // 引擎起不来时 server 继续跑、所有键放行:用户能继续正常打字(英文),而不是被卡死
                Err(e) => log::log(&format!("引擎初始化失败,所有键将放行给应用: {e}")),
            }
        })
        .expect("启动引擎线程");
}

fn serve(mut pipe: std::fs::File, core: SharedCore, ui: ui::UiHandle) {
    let mut mine: Vec<u32> = Vec::new();
    loop {
        let frame = match proto::read_frame(&mut pipe) {
            Ok(f) => f,
            Err(_) => break, // 对端关闭或出错:清理它建的会话
        };
        let t0 = std::time::Instant::now();
        let (resp, cmd) = match proto::decode_request(&frame) {
            Ok(req) => {
                let is_hello = matches!(req, Request::Hello { .. });
                let (r, c) = core.lock().unwrap_or_else(|p| p.into_inner()).handle(req);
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
        // 应答已发出,再补备用会话(不在按键路径上)
        let mut g = core.lock().unwrap_or_else(|p| p.into_inner());
        if g.wants_spare() {
            g.make_spare();
        }
        drop(g);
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

    let core: SharedCore = Arc::new(Mutex::new(core::Core::new(&cfg.schema)));
    let ui = ui::spawn();
    start_engine(core.clone(), cfg);

    let name = ipc::pipe_name_for(&inst);
    let sddl = ipc::pipe_sddl(&sid);
    log::log(&format!("管道 {name}"));
    loop {
        match ipc::accept(&name, &sddl) {
            Ok(pipe) => {
                let (c, u) = (core.clone(), ui.clone());
                std::thread::Builder::new().name("client".into()).spawn(move || serve(pipe, c, u)).ok();
            }
            Err(e) => {
                log::log(&format!("accept 失败: {e}"));
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        }
    }
}
