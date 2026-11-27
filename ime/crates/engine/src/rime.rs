//! librime C API 的直接绑定(动态加载 rime.dll,不需要头文件和导入库)。
//!
//! 结构体布局取自 librime 1.13.1 `src/rime_api.h`(小狼毫 0.17.4 自带的版本),
//! 与 tools/rime_bench.py 里 ctypes 的定义一一对应——那份是实测过的。
//! `RimeApi` 的成员顺序一变就全错,所以这里不用硬编码偏移,而是按名字表查下标,并在加载时校验 `data_size`。

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::Path;

use windows::core::PCWSTR;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_WITH_ALTERED_SEARCH_PATH};

use crate::{Cand, Engine, SessionId, Snapshot};

/// RimeApi 成员顺序,取自 rime_api.h(与 tools/rime_bench.py 的 API_FIELDS 相同)。
const API_FIELDS: &str = "setup set_notification_handler initialize finalize start_maintenance is_maintenance_mode \
join_maintenance_thread deployer_initialize prebuild deploy deploy_schema deploy_config_file \
sync_user_data create_session find_session destroy_session cleanup_stale_sessions \
cleanup_all_sessions process_key commit_composition clear_composition get_commit free_commit \
get_context free_context get_status free_status set_option get_option set_property get_property \
get_schema_list free_schema_list get_current_schema select_schema schema_open config_open \
config_close config_get_bool config_get_int config_get_double config_get_string \
config_get_cstring config_update_signature config_begin_map config_next config_end \
simulate_key_sequence register_module find_module run_task get_shared_data_dir \
get_user_data_dir get_sync_dir get_user_id get_user_data_sync_dir config_init \
config_load_string config_set_bool config_set_int config_set_double config_set_string \
config_get_item config_set_item config_clear config_create_list config_create_map \
config_list_size config_begin_list get_input get_caret_pos select_candidate get_version \
set_caret_pos select_candidate_on_current_page candidate_list_begin candidate_list_next \
candidate_list_end user_config_open candidate_list_from_index get_prebuilt_data_dir \
get_staging_dir commit_proto context_proto status_proto get_state_label delete_candidate \
delete_candidate_on_current_page get_state_label_abbreviated set_input get_shared_data_dir_s \
get_user_data_dir_s get_prebuilt_data_dir_s get_staging_dir_s get_sync_dir_s \
highlight_candidate highlight_candidate_on_current_page change_page";

#[repr(C)]
struct RimeTraits {
    data_size: c_int,
    shared_data_dir: *const c_char,
    user_data_dir: *const c_char,
    distribution_name: *const c_char,
    distribution_code_name: *const c_char,
    distribution_version: *const c_char,
    app_name: *const c_char,
    modules: *const *const c_char,
    min_log_level: c_int,
    log_dir: *const c_char,
    prebuilt_data_dir: *const c_char,
    staging_dir: *const c_char,
}

#[repr(C)]
struct RimeComposition {
    length: c_int,
    cursor_pos: c_int,
    sel_start: c_int,
    sel_end: c_int,
    preedit: *const c_char,
}

#[repr(C)]
struct RimeCandidate {
    text: *const c_char,
    comment: *const c_char,
    reserved: *mut c_void,
}

#[repr(C)]
struct RimeMenu {
    page_size: c_int,
    page_no: c_int,
    is_last_page: c_int,
    highlighted_candidate_index: c_int,
    num_candidates: c_int,
    candidates: *const RimeCandidate,
    select_keys: *const c_char,
}

#[repr(C)]
struct RimeContext {
    data_size: c_int,
    composition: RimeComposition,
    menu: RimeMenu,
    commit_text_preview: *const c_char,
    select_labels: *const *const c_char,
}

#[repr(C)]
struct RimeCommit {
    data_size: c_int,
    text: *const c_char,
}

#[repr(C)]
struct RimeCandidateListIterator {
    ptr: *mut c_void,
    index: c_int,
    candidate: RimeCandidate,
}

type FnTraits = unsafe extern "C" fn(*mut RimeTraits);
type FnVoid = unsafe extern "C" fn();
type FnBool1 = unsafe extern "C" fn(c_int) -> c_int;
type FnCreate = unsafe extern "C" fn() -> usize;
type FnSid = unsafe extern "C" fn(usize) -> c_int;
type FnSidVoid = unsafe extern "C" fn(usize);
type FnKey = unsafe extern "C" fn(usize, c_int, c_int) -> c_int;
type FnCommit = unsafe extern "C" fn(usize, *mut RimeCommit) -> c_int;
type FnFreeCommit = unsafe extern "C" fn(*mut RimeCommit) -> c_int;
type FnCtx = unsafe extern "C" fn(usize, *mut RimeContext) -> c_int;
type FnFreeCtx = unsafe extern "C" fn(*mut RimeContext) -> c_int;
type FnSelSchema = unsafe extern "C" fn(usize, *const c_char) -> c_int;
type FnSelCand = unsafe extern "C" fn(usize, usize) -> c_int;
type FnCandFromIndex = unsafe extern "C" fn(usize, *mut RimeCandidateListIterator, c_int) -> c_int;
type FnCandNext = unsafe extern "C" fn(*mut RimeCandidateListIterator) -> c_int;
type FnCandEnd = unsafe extern "C" fn(*mut RimeCandidateListIterator);
type FnVersion = unsafe extern "C" fn() -> *const c_char;
type FnGetInput = unsafe extern "C" fn(usize) -> *const c_char;
type FnGetOption = unsafe extern "C" fn(usize, *const c_char) -> c_int;
type FnSetOption = unsafe extern "C" fn(usize, *const c_char, c_int);
/// Bool sync_user_data(void):全局同步,不带 session(librime 1.13.1 的真实签名)。
type FnSync = unsafe extern "C" fn() -> c_int;

pub struct RimeEngine {
    // 保持 traits 里 CString 存活:librime 可能在 initialize 之后继续引用这些指针
    _strings: Vec<CString>,
    _traits: Box<RimeTraits>,
    f_finalize: FnVoid,
    f_create: FnCreate,
    f_destroy: FnSid,
    f_key: FnKey,
    f_clear: FnSidVoid,
    f_get_commit: FnCommit,
    f_free_commit: FnFreeCommit,
    f_get_ctx: FnCtx,
    f_free_ctx: FnFreeCtx,
    f_sel_cand_page: FnSelCand,
    f_sel_cand: FnSelCand,
    f_cand_from_index: FnCandFromIndex,
    f_cand_next: FnCandNext,
    f_cand_end: FnCandEnd,
    f_sel_schema: FnSelSchema,
    f_get_input: FnGetInput,
    f_get_option: FnGetOption,
    f_set_option: FnSetOption,
    f_sync: FnSync,
    f_join: FnVoid,
    pub version: String,
}

// SAFETY: 结构体里的裸指针只指向自己持有的 CString/Box,librime 本身没有线程亲和性要求;
// 调用方(server)用 Mutex 保证同一时刻只有一个线程在用引擎,所以允许跨线程移动。
unsafe impl Send for RimeEngine {}

pub struct InitOptions<'a> {
    pub rime_dll: &'a Path,
    pub shared_dir: &'a Path,
    pub user_dir: &'a Path,
    pub log_dir: &'a Path,
    /// 首次启动或配置变了时要不要做部署(编译方案)。耗时可能几十秒,调用方决定放在哪个线程。
    pub deploy: bool,
}

fn cstr(s: &str) -> CString {
    CString::new(s.replace('\0', "")).unwrap()
}

fn path_cstr(p: &Path) -> CString {
    cstr(&p.to_string_lossy())
}

unsafe fn to_string(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        CStr::from_ptr(p).to_string_lossy().into_owned()
    }
}

impl RimeEngine {
    pub fn new(o: &InitOptions) -> Result<RimeEngine, String> {
        unsafe {
            let wide: Vec<u16> = o.rime_dll.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
            // 依赖的 DLL 和 rime.dll 在同一目录,要用"以该 DLL 所在目录为搜索起点"的方式加载
            let h = LoadLibraryExW(PCWSTR(wide.as_ptr()), None, LOAD_WITH_ALTERED_SEARCH_PATH)
                .map_err(|e| format!("加载 {} 失败: {e}", o.rime_dll.display()))?;
            let get_api = GetProcAddress(h, windows::core::s!("rime_get_api")).ok_or("rime.dll 没有导出 rime_get_api")?;
            let get_api: unsafe extern "C" fn() -> *const c_int = std::mem::transmute(get_api);
            let api = get_api();
            if api.is_null() {
                return Err("rime_get_api 返回空".into());
            }
            let names: Vec<&str> = API_FIELDS.split_whitespace().collect();
            let data_size = *api as usize;
            // data_size = sizeof(RimeApi) - sizeof(int);指针 8 字节,第一个指针在偏移 8
            let expected = names.len() * std::mem::size_of::<usize>() + (8 - 4);
            if data_size < expected {
                return Err(format!("RimeApi 比预期小(data_size={data_size},预期至少 {expected}),版本不匹配"));
            }
            let slot = |name: &str| -> Result<*const c_void, String> {
                let i = names.iter().position(|n| *n == name).ok_or_else(|| format!("内部错误:名字表里没有 {name}"))?;
                let p = *((api as *const u8).add(8 + 8 * i) as *const *const c_void);
                if p.is_null() {
                    Err(format!("RimeApi.{name} 为空"))
                } else {
                    Ok(p)
                }
            };
            macro_rules! f {
                ($n:literal, $t:ty) => {
                    std::mem::transmute::<*const c_void, $t>(slot($n)?)
                };
            }
            let f_setup = f!("setup", FnTraits);
            let f_init = f!("initialize", FnTraits);
            let f_deployer_init = f!("deployer_initialize", FnTraits);
            let f_maint = f!("start_maintenance", FnBool1);
            let f_join = f!("join_maintenance_thread", FnVoid);
            let f_version = f!("get_version", FnVersion);

            let mut strings: Vec<CString> = Vec::new();
            let mut keep = |s: CString| -> *const c_char {
                let p = s.as_ptr();
                strings.push(s);
                p
            };
            std::fs::create_dir_all(o.user_dir).map_err(|e| format!("创建用户目录 {} 失败: {e}", o.user_dir.display()))?;
            let _ = std::fs::create_dir_all(o.log_dir);
            let build = o.user_dir.join("build");
            let mut t = Box::new(RimeTraits {
                data_size: 0,
                shared_data_dir: keep(path_cstr(o.shared_dir)),
                user_data_dir: keep(path_cstr(o.user_dir)),
                // 万象的 Lua 会读 installation.yaml 里的发行版信息,先和小狼毫保持一致,避免行为差异
                distribution_name: keep(cstr("小狼毫")),
                distribution_code_name: keep(cstr("Weasel")),
                distribution_version: keep(cstr("0.17.4")),
                app_name: keep(cstr("rime.typeinput")),
                modules: std::ptr::null(),
                min_log_level: 2,
                log_dir: keep(path_cstr(o.log_dir)),
                prebuilt_data_dir: keep(path_cstr(&build)),
                staging_dir: keep(path_cstr(&build)),
            });
            t.data_size = (std::mem::size_of::<RimeTraits>() - std::mem::size_of::<c_int>()) as c_int;
            f_setup(&mut *t);
            // deployer 模块(levers)必须**始终**加载:它注册了部署任务(user_dict_sync / backup_config_files…),
            // 而 `RimeSyncUserData` 依赖这些任务。只在"需要部署"时加载的话,托盘里的"同步词库"会报
            // "unknown deployment task: user_dict_sync" 并返回 false(实测)。
            f_deployer_init(&mut *t);
            if o.deploy {
                f_maint(1);
                f_join();
            }
            f_init(&mut *t);
            let version = to_string(f_version());
            Ok(RimeEngine {
                _strings: strings,
                _traits: t,
                f_finalize: f!("finalize", FnVoid),
                f_create: f!("create_session", FnCreate),
                f_destroy: f!("destroy_session", FnSid),
                f_key: f!("process_key", FnKey),
                f_clear: f!("clear_composition", FnSidVoid),
                f_get_commit: f!("get_commit", FnCommit),
                f_free_commit: f!("free_commit", FnFreeCommit),
                f_get_ctx: f!("get_context", FnCtx),
                f_free_ctx: f!("free_context", FnFreeCtx),
                f_sel_cand_page: f!("select_candidate_on_current_page", FnSelCand),
                f_sel_cand: f!("select_candidate", FnSelCand),
                f_cand_from_index: f!("candidate_list_from_index", FnCandFromIndex),
                f_cand_next: f!("candidate_list_next", FnCandNext),
                f_cand_end: f!("candidate_list_end", FnCandEnd),
                f_sel_schema: f!("select_schema", FnSelSchema),
                f_get_input: f!("get_input", FnGetInput),
                f_get_option: f!("get_option", FnGetOption),
                f_set_option: f!("set_option", FnSetOption),
                f_sync: f!("sync_user_data", FnSync),
                f_join,
                version,
            })
        }
    }

}

impl Drop for RimeEngine {
    fn drop(&mut self) {
        unsafe { (self.f_finalize)() }
    }
}

impl Engine for RimeEngine {
    fn create_session(&mut self) -> Option<SessionId> {
        let s = unsafe { (self.f_create)() };
        (s != 0).then_some(s)
    }

    fn destroy_session(&mut self, sid: SessionId) {
        unsafe {
            (self.f_destroy)(sid);
        }
    }

    fn process_key(&mut self, sid: SessionId, keysym: i32, mask: i32) -> bool {
        unsafe { (self.f_key)(sid, keysym, mask) != 0 }
    }

    fn take_commit(&mut self, sid: SessionId) -> Option<String> {
        unsafe {
            let mut c = RimeCommit { data_size: (std::mem::size_of::<RimeCommit>() - 4) as c_int, text: std::ptr::null() };
            if (self.f_get_commit)(sid, &mut c) == 0 {
                return None;
            }
            let s = to_string(c.text);
            (self.f_free_commit)(&mut c);
            (!s.is_empty()).then_some(s)
        }
    }

    fn snapshot(&mut self, sid: SessionId) -> Option<Snapshot> {
        unsafe {
            let mut ctx: RimeContext = std::mem::zeroed();
            ctx.data_size = (std::mem::size_of::<RimeContext>() - 4) as c_int;
            if (self.f_get_ctx)(sid, &mut ctx) == 0 {
                return None;
            }
            let preedit = to_string(ctx.composition.preedit);
            let snap = if ctx.composition.length <= 0 && preedit.is_empty() {
                None
            } else {
                let n = ctx.menu.num_candidates.max(0) as usize;
                let mut cands = Vec::with_capacity(n);
                for i in 0..n {
                    let c = &*ctx.menu.candidates.add(i);
                    cands.push(Cand { text: to_string(c.text), comment: to_string(c.comment) });
                }
                Some(Snapshot {
                    preedit,
                    caret: ctx.composition.cursor_pos.max(0) as usize,
                    cands,
                    highlighted: ctx.menu.highlighted_candidate_index.max(0) as usize,
                    page: ctx.menu.page_no.max(0) as usize,
                    last_page: ctx.menu.is_last_page != 0,
                    covered: ctx.composition.sel_end >= ctx.composition.length,
                })
            };
            (self.f_free_ctx)(&mut ctx);
            snap
        }
    }

    fn clear(&mut self, sid: SessionId) {
        unsafe { (self.f_clear)(sid) }
    }

    fn select_on_page(&mut self, sid: SessionId, index: usize) -> bool {
        unsafe { (self.f_sel_cand_page)(sid, index) != 0 }
    }

    fn select_candidate(&mut self, sid: SessionId, index: usize) -> bool {
        unsafe { (self.f_sel_cand)(sid, index) != 0 }
    }

    fn candidates(&mut self, sid: SessionId, limit: usize) -> Vec<Cand> {
        unsafe {
            let mut it: RimeCandidateListIterator = std::mem::zeroed();
            let mut out = Vec::with_capacity(limit.min(32));
            if (self.f_cand_from_index)(sid, &mut it, 0) != 0 {
                while out.len() < limit && (self.f_cand_next)(&mut it) != 0 {
                    out.push(Cand {
                        text: to_string(it.candidate.text),
                        comment: to_string(it.candidate.comment),
                    });
                }
                (self.f_cand_end)(&mut it);
            }
            out
        }
    }

    fn get_option(&mut self, sid: SessionId, name: &str) -> bool {
        let c = cstr(name);
        unsafe { (self.f_get_option)(sid, c.as_ptr()) != 0 }
    }

    fn set_option(&mut self, sid: SessionId, name: &str, value: bool) {
        let c = cstr(name);
        unsafe { (self.f_set_option)(sid, c.as_ptr(), value as c_int) }
    }

    fn sync_user_data(&mut self) -> bool {
        unsafe {
            let ok = (self.f_sync)() != 0;
            // 同步会启动 deployment 维护线程;等它结束再返回,否则调用方以为"同步完成了"其实还在写。
            // 这里在 server 的后台线程上跑,不占按键路径。
            (self.f_join)();
            ok
        }
    }

    fn raw_input(&mut self, sid: SessionId) -> String {
        unsafe { to_string((self.f_get_input)(sid)) }
    }

    fn select_schema(&mut self, sid: SessionId, schema: &str) -> bool {
        let c = cstr(schema);
        unsafe { (self.f_sel_schema)(sid, c.as_ptr()) != 0 }
    }
}
