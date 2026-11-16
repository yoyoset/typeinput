"""找出小狼毫+万象每键延迟的大头:在沙盒里逐项关掉语法模型 / 各类 Lua 组件,模拟连续打字对比。

每个变体 = 往沙盒 wanxiang.custom.yaml 追加一段 patch → 子进程里部署并打字(rime.dll 每进程只能
setup 一次,所以每个变体单独起进程)。真实 %APPDATA%\\Rime 只读不写。

用法:python -I tools/rime_profile.py <沙盒目录> [变体名 ...]
"""
import json
import os
import shutil
import statistics
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import rime_bench as rb  # noqa: E402

# 模拟日常连续打字:每句逐键输入后按空格上屏首选
STREAM = [
    "jintianxiawuwomenyaoqukaihui", "nihao", "xiexie", "zhegewentiwomenmingtianzaitaolun",
    "wozhengzaixiedaima", "shurufadexiangyingsuduhenzhongyao", "qingbangwochakanyixiazhegewenjian",
    "zhongguo", "dianhua", "gongzuo", "haode", "meiwenti", "wanshangyiqichifan",
    "zhegegongnengshenmeshihoushangxian", "keyi", "xianzaiyoukongma", "dengyixia",
]

FILTERS_NO_LUA = ["simplifier@s2t", "simplifier@s2hk", "simplifier@s2tw", "simplifier@emoji", "uniquifier"]
TRANSLATORS_NO_LUA = ["punct_translator", "script_translator", "table_translator@wanxiang_mixedcode",
                      "reverse_lookup_translator@wanxiang_reverse"]
PROCESSORS_NO_LUA = ["ascii_composer", "recognizer", "key_binder", "speller", "punctuator",
                     "selector", "navigator", "express_editor"]


def yaml_list(key, items):
    return f"  {key}:\n" + "".join(f"    - \"{i}\"\n" for i in items)


VARIANTS = {
    "full": "",
    "no_grammar": "  grammar/language: no_such_model\n",
    "no_lua_filters": yaml_list("engine/filters", FILTERS_NO_LUA),
    "no_lua_translators": yaml_list("engine/translators", TRANSLATORS_NO_LUA),
    "no_lua_processors": yaml_list("engine/processors", PROCESSORS_NO_LUA),
    "no_lua_all": (yaml_list("engine/filters", FILTERS_NO_LUA)
                   + yaml_list("engine/translators", TRANSLATORS_NO_LUA)
                   + yaml_list("engine/processors", PROCESSORS_NO_LUA)),
}

# 万象 v18.1.7 build 后的完整组件表,用于"只去掉某一个"的单项变体(drop:组件名)
FULL = {
    "filters": ["lua_filter@*wanxiang.charset_filter", "lua_filter@*wanxiang.auto_phrase",
                "lua_filter@*wanxiang.super_lookup", "lua_filter@*wanxiang.custom_phrase",
                "lua_filter@*wanxiang.context_reorder*F", "lua_filter@*wanxiang.charset_filter",
                "lua_filter@*wanxiang.super_comment_preedit", "simplifier@s2t", "simplifier@s2hk",
                "simplifier@s2tw", "simplifier@emoji", "lua_filter@*wanxiang.super_replacer",
                "lua_filter@*wanxiang.super_english*F", "lua_filter@*wanxiang.super_filter",
                "lua_filter@*wanxiang.super_sequence*F", "uniquifier"],
    "translators": ["punct_translator", "script_translator", "lua_translator@*wanxiang.version_display",
                    "lua_translator@*wanxiang.set_schema", "lua_translator@*wanxiang.shijian",
                    "lua_translator@*wanxiang.unicode_conversion*T",
                    "lua_translator@*wanxiang.number_conversion", "lua_translator@*wanxiang.super_calculator",
                    "lua_translator@*wanxiang.random_tools", "lua_translator@*wanxiang.input_statistics",
                    "lua_translator@*wanxiang.super_symbols", "lua_translator@*wanxiang.super_english*T",
                    "table_translator@wanxiang_mixedcode", "reverse_lookup_translator@wanxiang_reverse"],
}
for kind, items in FULL.items():
    for comp in dict.fromkeys(items):
        if comp.startswith("lua_"):
            VARIANTS["drop:" + comp.split("@*wanxiang.")[1]] = yaml_list(
                "engine/" + kind, [c for c in items if c != comp])

# 精简:去掉靠特殊前缀触发、但每键都要跑一遍的扩展(符号/时间/计算器/数字大写/随机/统计等),
# 保留中英混输、简繁、自定义短语、拼音注释这些日常会用到的
LEAN_TRANSLATORS = ["punct_translator", "script_translator", "lua_translator@*wanxiang.super_english*T",
                    "table_translator@wanxiang_mixedcode", "reverse_lookup_translator@wanxiang_reverse"]
LEAN_FILTERS = ["lua_filter@*wanxiang.charset_filter", "lua_filter@*wanxiang.custom_phrase",
                "lua_filter@*wanxiang.super_comment_preedit", "simplifier@s2t", "simplifier@s2hk",
                "simplifier@s2tw", "simplifier@emoji", "lua_filter@*wanxiang.super_english*F",
                "lua_filter@*wanxiang.super_filter", "uniquifier"]
VARIANTS["lean_translators"] = yaml_list("engine/translators", LEAN_TRANSLATORS)
VARIANTS["lean_all"] = VARIANTS["lean_translators"] + yaml_list("engine/filters", LEAN_FILTERS)

PACE_MS = float(os.environ.get("RIME_PACE_MS", "0"))  # >0 时每键之间停顿,模拟真人打字节奏(CPU 会降频)
SPACE = 0x20


def run_variant(sandbox):
    """子进程入口:部署沙盒并打 STREAM,输出 JSON。"""
    r = rb.Rime(sandbox, deploy=True)
    r.select_schema(r.session, b"wanxiang")
    r.type_keys("a")  # 预热:首次加载词典/模型不计入
    r.clear_composition(r.session)
    keys, commits, firsts = [], [], []
    for _ in range(3):  # 跑三遍,让用户词库(调频)也参与进来,更接近日常
        for word in STREAM:
            for ch in word:
                if PACE_MS:
                    time.sleep(PACE_MS / 1000)
                t0 = time.perf_counter()
                r.process_key(r.session, ord(ch), 0)
                r.candidates()
                keys.append((time.perf_counter() - t0) * 1000)
            firsts.append((r.candidates(1) or ["?"])[0])
            t0 = time.perf_counter()
            r.process_key(r.session, SPACE, 0)  # 空格上屏,会触发 Lua 的上屏通知(统计/调频)
            r.candidates()
            commits.append((time.perf_counter() - t0) * 1000)
    print(json.dumps({"keys": keys, "commits": commits, "firsts": firsts[:len(STREAM)]}, ensure_ascii=False))


def summarize(xs):
    xs = sorted(xs)
    q = lambda p: xs[min(len(xs) - 1, int(p * len(xs)))]
    return f"中位 {statistics.median(xs):5.1f}  P90 {q(0.9):5.1f}  P99 {q(0.99):5.1f}  最大 {xs[-1]:5.1f}"


def main():
    sys.stdout.reconfigure(encoding="utf-8")
    if sys.argv[1] == "--child":
        return run_variant(sys.argv[2])
    sandbox = sys.argv[1]
    names = sys.argv[2:] or list(VARIANTS)
    if not os.path.exists(os.path.join(sandbox, "build")):
        shutil.copytree(rb.USER_RIME, sandbox, ignore=shutil.ignore_patterns("*.userdb", "sync", "log"))
    custom = os.path.join(sandbox, "wanxiang.custom.yaml")
    original = open(os.path.join(rb.USER_RIME, "wanxiang.custom.yaml"), encoding="utf-8").read()
    baseline_firsts = None
    for name in names:
        with open(custom, "w", encoding="utf-8") as f:
            f.write(original.rstrip("\n") + "\n\n  # [rime_profile] 变体 " + name + "\n" + VARIANTS[name])
        for d in os.listdir(sandbox):  # 每个变体从空用户词库开始,互不影响
            if d.endswith(".userdb"):
                shutil.rmtree(os.path.join(sandbox, d))
        out = subprocess.run([sys.executable, "-I", __file__, "--child", sandbox],
                             capture_output=True, text=True, encoding="utf-8")
        line = [l for l in out.stdout.splitlines() if l.startswith("{")]
        if not line:
            print(f"{name}: 失败\n{out.stdout[-2000:]}\n{out.stderr[-2000:]}")
            continue
        res = json.loads(line[-1])
        if baseline_firsts is None:
            baseline_firsts = res["firsts"]
        diff = sum(a != b for a, b in zip(res["firsts"], baseline_firsts))
        print(f"{name:<20} 按键({len(res['keys'])}) {summarize(res['keys'])} | "
              f"上屏 {summarize(res['commits'])} | 首选与 full 不同 {diff}/{len(STREAM)}")
    with open(custom, "w", encoding="utf-8") as f:
        f.write(original)


if __name__ == "__main__":
    main()
