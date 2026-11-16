"""直接驱动小狼毫自带的 rime.dll,逐键模拟输入,测每键延迟和候选结果。

用途:阶段 0/1 的基线——量出 Rime + 万象 + 语法模型本身的速度和纠错能力,
后面任何 AI 重排都要和这个数比。

隔离:把 %APPDATA%\\Rime 复制到沙盒目录再跑,不污染真实用户词库(调频/学词),
也不触发部署(不调用 start_maintenance),直接用已经编译好的 build/。

用法:python -I tools/rime_bench.py <沙盒目录> [--deploy]
  --deploy  在沙盒内重新部署,用于对比沙盒里改过的配置(如关掉 enable_correction)
"""
import ctypes as C
import os
import shutil
import statistics
import sys
import time

WEASEL_DIR = r"C:\Program Files\Rime\weasel-0.17.4"
USER_RIME = os.path.join(os.environ["APPDATA"], "Rime")

# RimeApi 成员顺序,取自 librime 1.13.1 src/rime_api.h(小狼毫 0.17.4 自带的版本)
API_FIELDS = (
    "setup set_notification_handler initialize finalize start_maintenance is_maintenance_mode "
    "join_maintenance_thread deployer_initialize prebuild deploy deploy_schema deploy_config_file "
    "sync_user_data create_session find_session destroy_session cleanup_stale_sessions "
    "cleanup_all_sessions process_key commit_composition clear_composition get_commit free_commit "
    "get_context free_context get_status free_status set_option get_option set_property get_property "
    "get_schema_list free_schema_list get_current_schema select_schema schema_open config_open "
    "config_close config_get_bool config_get_int config_get_double config_get_string "
    "config_get_cstring config_update_signature config_begin_map config_next config_end "
    "simulate_key_sequence register_module find_module run_task get_shared_data_dir "
    "get_user_data_dir get_sync_dir get_user_id get_user_data_sync_dir config_init "
    "config_load_string config_set_bool config_set_int config_set_double config_set_string "
    "config_get_item config_set_item config_clear config_create_list config_create_map "
    "config_list_size config_begin_list get_input get_caret_pos select_candidate get_version "
    "set_caret_pos select_candidate_on_current_page candidate_list_begin candidate_list_next "
    "candidate_list_end user_config_open candidate_list_from_index get_prebuilt_data_dir "
    "get_staging_dir commit_proto context_proto status_proto get_state_label delete_candidate "
    "delete_candidate_on_current_page get_state_label_abbreviated set_input get_shared_data_dir_s "
    "get_user_data_dir_s get_prebuilt_data_dir_s get_staging_dir_s get_sync_dir_s "
    "highlight_candidate highlight_candidate_on_current_page change_page"
).split()


class RimeTraits(C.Structure):
    _fields_ = [("data_size", C.c_int)] + [
        (n, C.c_char_p) for n in ("shared_data_dir", "user_data_dir", "distribution_name",
                                  "distribution_code_name", "distribution_version", "app_name")
    ] + [("modules", C.c_void_p), ("min_log_level", C.c_int), ("log_dir", C.c_char_p),
         ("prebuilt_data_dir", C.c_char_p), ("staging_dir", C.c_char_p)]


class RimeComposition(C.Structure):
    _fields_ = [("length", C.c_int), ("cursor_pos", C.c_int), ("sel_start", C.c_int),
                ("sel_end", C.c_int), ("preedit", C.c_char_p)]


class RimeCandidate(C.Structure):
    _fields_ = [("text", C.c_char_p), ("comment", C.c_char_p), ("reserved", C.c_void_p)]


class RimeMenu(C.Structure):
    _fields_ = [("page_size", C.c_int), ("page_no", C.c_int), ("is_last_page", C.c_int),
                ("highlighted_candidate_index", C.c_int), ("num_candidates", C.c_int),
                ("candidates", C.POINTER(RimeCandidate)), ("select_keys", C.c_char_p)]


class RimeContext(C.Structure):
    _fields_ = [("data_size", C.c_int), ("composition", RimeComposition), ("menu", RimeMenu),
                ("commit_text_preview", C.c_char_p), ("select_labels", C.c_void_p)]


class RimeApi(C.Structure):
    _fields_ = [("data_size", C.c_int)] + [(n, C.c_void_p) for n in API_FIELDS]


def struct_init(s):
    s.data_size = C.sizeof(s) - C.sizeof(C.c_int)
    return s


class Rime:
    def __init__(self, user_dir, deploy=False, log_dir=None, open_session=True, load_deployer=False):
        dll = C.CDLL(os.path.join(WEASEL_DIR, "rime.dll"))
        dll.rime_get_api.restype = C.POINTER(RimeApi)
        api = dll.rime_get_api().contents
        self.api = api  # 未在 sig 里声明的函数,调用方可自行按原型取用
        sid, b, p = C.c_size_t, C.c_int, C.c_void_p
        sig = {
            "setup": (None, C.POINTER(RimeTraits)), "initialize": (None, C.POINTER(RimeTraits)),
            "deployer_initialize": (None, C.POINTER(RimeTraits)), "start_maintenance": (b, b),
            "join_maintenance_thread": (None,), "deploy_config_file": (b, C.c_char_p, C.c_char_p),
            "finalize": (None,), "create_session": (sid,), "destroy_session": (b, sid),
            "process_key": (b, sid, C.c_int, C.c_int), "clear_composition": (None, sid),
            "get_context": (b, sid, C.POINTER(RimeContext)), "free_context": (b, C.POINTER(RimeContext)),
            "select_schema": (b, sid, C.c_char_p), "get_input": (C.c_char_p, sid),
            "get_version": (C.c_char_p,),
        }
        for name, (res, *args) in sig.items():
            setattr(self, name, C.CFUNCTYPE(res, *args)(getattr(api, name)))
        enc = lambda s: s.encode("utf-8")
        t = struct_init(RimeTraits())
        t.shared_data_dir = enc(os.path.join(WEASEL_DIR, "data"))
        t.user_data_dir = enc(user_dir)
        t.staging_dir = enc(os.path.join(user_dir, "build"))
        t.prebuilt_data_dir = enc(os.path.join(user_dir, "build"))
        # 部署时 installation_update 会把这几项写进 installation.yaml,万象 Lua 会读,必须和小狼毫一致
        t.distribution_name, t.distribution_code_name = enc("小狼毫"), enc("Weasel")
        t.distribution_version, t.app_name = enc("0.17.4"), enc("rime.bench")
        t.min_log_level = 2
        t.log_dir = enc(log_dir or os.path.join(user_dir, "log"))
        self._traits = t  # 保持引用,防止被回收
        self.setup(C.byref(t))
        if deploy or load_deployer:  # 部署/同步任务(levers 模块)要先 deployer_initialize 才注册
            self.deployer_initialize(C.byref(t))
        if deploy:  # 沙盒里改了配置时,在沙盒内重新编译(不碰真实用户目录)
            self.start_maintenance(1)
            self.join_maintenance_thread()
        self.initialize(C.byref(t))
        self.session = self.create_session() if open_session else None

    def candidates(self, n=5):
        ctx = struct_init(RimeContext())
        if not self.get_context(self.session, C.byref(ctx)):
            return []
        m = ctx.menu
        out = [m.candidates[i].text.decode("utf-8") for i in range(min(n, m.num_candidates))]
        self.free_context(C.byref(ctx))
        return out

    def type_keys(self, keys):
        """逐键输入,返回 (每键耗时ms列表, 最终前5候选)。耗时含 process_key + get_context,
        即前端每按一下要等的引擎时间。"""
        self.clear_composition(self.session)
        times = []
        for ch in keys:
            t0 = time.perf_counter()
            self.process_key(self.session, ord(ch), 0)
            cands = self.candidates()
            times.append((time.perf_counter() - t0) * 1000)
        return times, cands


# (输入, 想要的结果, 说明)
CASES = [
    ("nihaoshijie", "你好世界", "正确输入"),
    ("jintiantianqizhenbucuo", "今天天气真不错", "正确输入·整句"),
    ("womenxiawusandianqukaihui", "我们下午三点去开会", "正确输入·长句"),
    ("zhegewentiyidingyaojiejue", "这个问题一定要解决", "正确输入·长句"),
    ("zhognguo", "中国", "打错·字母颠倒 gn"),
    ("nihap", "你好", "打错·相邻键 o→p"),
    ("xiexei", "谢谢", "打错·字母颠倒 ei"),
    ("jintain", "今天", "打错·字母颠倒 ia"),
    ("gognzuo", "工作", "打错·字母颠倒 gn"),
    ("shurufa", "输入法", "正确输入·词"),
    ("shurtufa", "输入法", "打错·多按一键 t"),
    ("diannap", "电脑", "打错·相邻键 o→p"),
]


def prepare_sandbox(sandbox):
    """复制用户目录到沙盒(跳过用户词库和日志),已存在就复用。"""
    if not os.path.exists(os.path.join(sandbox, "build", "wanxiang.table.bin")):
        shutil.copytree(USER_RIME, sandbox, dirs_exist_ok=True,
                        ignore=shutil.ignore_patterns("*.userdb", "sync", "log"))


def main():
    sys.stdout.reconfigure(encoding="utf-8")  # -I 模式下 PYTHONIOENCODING 不生效
    sandbox = sys.argv[1]
    deploy = "--deploy" in sys.argv
    prepare_sandbox(sandbox)
    os.makedirs(os.path.join(sandbox, "log"), exist_ok=True)
    t0 = time.perf_counter()
    r = Rime(sandbox, deploy)
    if not r.select_schema(r.session, b"wanxiang"):
        sys.exit("select_schema(wanxiang) 失败")
    r.type_keys("a")  # 首次加载词典/语法模型,单独计时
    print(f"librime {r.get_version().decode()}  初始化+首次加载 {(time.perf_counter() - t0) * 1000:.0f} ms\n")

    all_times = []
    hit = 0
    for keys, want, note in CASES:
        times, cands = r.type_keys(keys)
        all_times += times
        ok = bool(cands) and cands[0] == want
        hit += ok
        rank = cands.index(want) + 1 if want in cands else "-"
        print(f"{'✔' if ok else '✘'} {note:<14} {keys:<28} 想要[{want}] 排第{rank}  "
              f"最慢一键 {max(times):5.1f}ms  候选: {' / '.join(cands)}")
    all_times.sort()
    p = lambda q: all_times[min(len(all_times) - 1, int(q * len(all_times)))]
    print(f"\n首选命中 {hit}/{len(CASES)}")
    print(f"每键延迟(共 {len(all_times)} 键): 中位 {statistics.median(all_times):.1f}ms  "
          f"P95 {p(0.95):.1f}ms  最大 {all_times[-1]:.1f}ms")
    r.destroy_session(r.session)
    r.finalize()


if __name__ == "__main__":
    main()
