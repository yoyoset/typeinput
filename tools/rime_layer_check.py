"""用真实 librime 验证"词库层"(rime_layer.py)有没有生效——不能只看文件写对了。

在沙盒副本里分阶段跑(rime.dll 每进程只能 setup 一次,所以每阶段一个子进程):
  base   不叠层,记录基线
  layer  叠层(不开模糊音)→ 重新部署 → 同样的用例
  fuzzy  叠层 + 模糊音(z_zh,en_eng)→ 重新部署 → 同样的用例
每个用例是 (输入, 期望, 说明),期望是"前 6 个候选里出现"或"首选等于"。结果表对比三个阶段。

用法: python -I tools/rime_layer_check.py <沙盒目录>     (沙盒 = 复制来的 %APPDATA%\\Rime,不碰真实目录)
"""
import ctypes as C
import json
import os
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import rime_bench as rb  # noqa: E402

HERE = os.path.dirname(os.path.abspath(__file__))

# (输入, 期望文本, "first"=必须首选 / "top"=前 6 个里有, 说明, 需要打开的开关)
CASES = [
    ("fuwenzhiyu", "符文之语", "first", "D2R 词", ()),
    ("niuchang", "牛场", "first", "D2R 词", ()),
    ("guotu", "过图", "first", "D2R 词", ()),
    ("mituan", "谜团", "first", "D2R 词", ()),
    ("diyaboluo", "迪亚波罗", "first", "D2R 词(手写拼音)", ()),
    ("diyu", "地狱", "first", "D2R 词(轻声读音回归)", ()),
    ("luogeyingdi", "罗格营地", "first", "D2R 词(轻声读音回归)", ()),
    ("nihap", "你好", "first", "常见错误输入(相邻键)", ()),
    ("diannap", "电脑", "first", "常见错误输入(相邻键)", ()),
    ("shurtufa", "输入法", "first", "常见错误输入(多按一键)", ()),
    ("jintain", "今天", "first", "常见错误输入(颠倒)", ()),
    ("zongguo", "中国", "top", "模糊音 z/zh:zhongguo 打成 zongguo", ()),
    ("jintian", "今天", "first", "回归:正确输入不受影响", ()),
    ("nihao", "你好", "first", "回归:正确输入不受影响", ()),
    ("guojia", "國家", "first", "繁体开关 s2t", ("s2t",)),
    ("hello", "hello", "top", "英文", ()),
    ("xiaolian", "😀", "top", "表情开关(任一表情)", ("emoji",)),
]


# 只在设置了环境变量 D2R_STRINGS(游戏字符串目录)时加入:这些用例验证"从游戏文件提取的官方译名"
if os.environ.get("D2R_STRINGS"):
    CASES += [
        ("shayi", "沙伊", "first", "游戏字符串:符文 沙伊", ()),
        ("zhaha", "扎哈", "first", "游戏字符串:符文 扎哈", ()),
        ("tier", "提尔", "first", "游戏字符串:符文 提尔", ()),
        ("xianzuzhishi", "先祖之誓", "first", "游戏字符串:符文之语", ()),
        ("mituan", "谜团", "first", "游戏字符串:符文之语", ()),
    ]


def emoji_like(s):
    return any(ord(c) >= 0x1F000 for c in s)


def run_phase(sandbox):
    """在当前进程里跑一遍所有用例,打印 JSON 结果。"""
    deploy = os.environ.get("LAYER_DEPLOY") == "1"
    t0 = time.perf_counter()
    r = rb.Rime(sandbox, deploy=deploy)
    ok = r.select_schema(r.session, b"wanxiang")
    set_option = C.CFUNCTYPE(None, C.c_size_t, C.c_char_p, C.c_int)(r.api.set_option)
    out = {"init_s": round(time.perf_counter() - t0, 1), "schema_ok": bool(ok), "cases": []}
    for code, want, mode, note, opts in CASES:
        for o in ("s2t", "emoji"):
            set_option(r.session, o.encode(), 1 if o in opts else 0)
        r.clear_composition(r.session)
        for ch in code:
            r.process_key(r.session, ord(ch), 0)
        cands = r.candidates(6)
        hit = (bool(cands) and cands[0] == want) if mode == "first" else (any(want == c for c in cands) or (want == "😀" and any(emoji_like(c) for c in cands)))
        out["cases"].append({"code": code, "want": want, "mode": mode, "note": note, "hit": hit, "cands": cands})
    r.destroy_session(r.session)
    r.finalize()
    print("RESULT " + json.dumps(out, ensure_ascii=False))


def reset_layer(sandbox):
    """还原到"没叠层"的状态:沙盒是复用的,上一次跑留下的叠层会让 base 阶段失真(曾因此得到假的基线)。"""
    import shutil
    for f in ("wanxiang.custom.yaml", "custom_phrase.dict.yaml"):
        shutil.copyfile(os.path.join(rb.USER_RIME, f), os.path.join(sandbox, f))
    p = os.path.join(sandbox, "typeinput_user.dict.yaml")
    if os.path.exists(p):
        os.remove(p)


def phase(sandbox, name, fuzzy=None, deploy=False):
    env = dict(os.environ)
    if deploy:
        env["LAYER_DEPLOY"] = "1"
    if fuzzy is not None:
        cmd = [sys.executable, "-I", os.path.join(HERE, "rime_layer.py"), sandbox]
        if os.environ.get("D2R_STRINGS"):
            cmd += ["--game-strings", os.environ["D2R_STRINGS"]]
        if fuzzy:
            cmd += ["--fuzzy", fuzzy]
        p = subprocess.run(cmd, capture_output=True, text=True, encoding="utf-8")
        if p.returncode != 0:  # 叠层失败必须中止,否则后面的结果其实是没叠层的(曾因此看到过一整张假表)
            sys.exit(f"[{name}] rime_layer 失败(退出码 {p.returncode}):\n{p.stdout[-600:]}\n{p.stderr[-600:]}")
        print(f"[{name}] rime_layer: {p.stdout.strip().splitlines()[-3:]}")
        env["LAYER_DEPLOY"] = "1"
    t0 = time.perf_counter()
    p = subprocess.run([sys.executable, "-I", os.path.abspath(__file__), sandbox, "--run"], capture_output=True, text=True, encoding="utf-8", env=env)
    line = next((x for x in p.stdout.splitlines() if x.startswith("RESULT ")), None)
    if not line:
        sys.exit(f"[{name}] 阶段失败:\n{p.stdout[-800:]}\n{p.stderr[-800:]}")
    res = json.loads(line[7:])
    print(f"[{name}] 完成,总耗时 {time.perf_counter() - t0:.0f}s,引擎初始化 {res['init_s']}s")
    return res


def main():
    sys.stdout.reconfigure(encoding="utf-8")
    sandbox = sys.argv[1]
    if "--run" in sys.argv:
        return run_phase(sandbox)
    rb.prepare_sandbox(sandbox)
    reset_layer(sandbox)
    results = {
        "base": phase(sandbox, "base", deploy=True),
        "layer": phase(sandbox, "layer", fuzzy=""),
        "fuzzy": phase(sandbox, "fuzzy", fuzzy="z_zh,en_eng"),
    }
    print(f"\n{'用例':<10}{'说明':<28}{'base':<6}{'layer':<6}{'fuzzy':<6} 首选/候选(fuzzy 阶段)")
    for i, (code, want, mode, note, _) in enumerate(CASES):
        row = [results[k]["cases"][i] for k in ("base", "layer", "fuzzy")]
        mark = lambda c: "✔" if c["hit"] else "✘"
        print(f"{code:<10}{note:<28}{mark(row[0]):<6}{mark(row[1]):<6}{mark(row[2]):<6} 想要[{want}] {' / '.join(row[2]['cands'])}")
    for k, v in results.items():
        print(f"{k}: {sum(c['hit'] for c in v['cases'])}/{len(CASES)}")


if __name__ == "__main__":
    main()
