"""错打纠正的探索评测:合成键盘噪声 → 真实 librime 量基线 → 试"变体生成 + 音节剪枝 + 引擎打分"的策略。

目的是用数字回答三个问题,而不是凭感觉设计算法:
  1. 基线:错打输入的首选/前 6 个里有多少本来就是对的(librime + 万象自带规则)?
  2. 上限:一次编辑能还原的比例(变体里是否含正确拼音),和策略实际找回的比例。
  3. 代价:用户**输入正确**时,策略会多出多少"纠正候选"(噪声),必须量出来。

数据:万象 jichu 词库里权重 >= 5000 的 2~4 字词(常用词),用固定随机种子,结果可复现。
正确输入的首选本来就不是目标词的样本(同音词竞争)会被排除——否则分不清是"纠正失败"还是"同音词没排上"。

用法: python -I tools/typo_explore.py <沙盒目录> [样本数]
沙盒 = rime_layer_check.py 用的那种(复制来的万象用户目录);本脚本会先还原成"没叠层"再部署。
"""
import os
import random
import sys
import time
import unicodedata

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import rime_bench as rb  # noqa: E402
import rime_layer_check as lc  # noqa: E402

QWERTY = ["qwertyuiop", "asdfghjkl", "zxcvbnm"]


def neighbors():
    pos = {}
    for r, row in enumerate(QWERTY):
        for c, ch in enumerate(row):
            pos[ch] = (r, c)
    nb = {}
    for ch, (r, c) in pos.items():
        nb[ch] = [o for o, (r2, c2) in pos.items() if o != ch and abs(r - r2) <= 1 and abs(c - c2) <= 1 and (abs(c - c2) + abs(r - r2)) <= 2 and not (r != r2 and c2 < c - 0 and False)]
    return nb


NB = neighbors()


def strip_tone(s):
    out = []
    for ch in unicodedata.normalize("NFD", s.replace("ü", "v")):
        if unicodedata.category(ch) != "Mn":
            out.append(ch)
    return "".join(out).replace("ü", "v")


def load_syllables(user_dir):
    syl = set()
    with open(os.path.join(user_dir, "dicts", "zi.dict.yaml"), encoding="utf-8") as f:
        body = False
        for line in f:
            if not body:
                body = line.startswith("...")
                continue
            p = line.rstrip("\n").split("\t")
            if len(p) >= 2:
                syl.add(strip_tone(p[1]))
    syl.discard("")
    # 全拼里 ü 的写法:nv/lv(v)与 nue/lue(部分方案允许)都放行
    syl |= {"nue", "lue"}
    return syl


def load_words(user_dir):
    """全部词条 → 最大权重(用来判断"某个候选是不是一个已知词");并返回常用词样本池。"""
    weight, pool = {}, []
    for fn in ("jichu", "duoyin"):
        with open(os.path.join(user_dir, "dicts", fn + ".dict.yaml"), encoding="utf-8") as f:
            body = False
            for line in f:
                if not body:
                    body = line.startswith("...")
                    continue
                p = line.rstrip("\n").split("\t")
                if len(p) < 3:
                    continue
                w, py, wt = p[0], p[1], int(p[2]) if p[2].isdigit() else 0
                if wt > weight.get(w, -1):
                    weight[w] = wt
                if 2 <= len(w) <= 4 and wt >= 5000 and all("一" <= c <= "鿿" for c in w):
                    pool.append((w, strip_tone(py).replace(" ", ""), wt))
    return weight, pool


def segmentable(s, syl, maxlen=6):
    """s 能否完整切成合法音节(动态规划)。"""
    n = len(s)
    ok = [False] * (n + 1)
    ok[0] = True
    for i in range(n):
        if ok[i]:
            for j in range(i + 1, min(n, i + maxlen) + 1):
                if s[i:j] in syl:
                    ok[j] = True
    return ok[n]


def variants(s, syl):
    """一次编辑的变体 → {变体: 代价}。代价越小越像"手滑":颠倒/相邻键 1.0,多按/少按 1.5。"""
    out = {}

    def add(v, cost):
        if v != s and v not in out and segmentable(v, syl):
            out[v] = min(cost, out.get(v, 9))

    for i in range(len(s) - 1):  # 相邻颠倒
        add(s[:i] + s[i + 1] + s[i] + s[i + 2:], 1.0)
    for i, ch in enumerate(s):  # 相邻键替换
        for nb in NB.get(ch, []):
            add(s[:i] + nb + s[i + 1:], 1.0)
    for i in range(len(s)):  # 多按了一个键:删掉
        add(s[:i] + s[i + 1:], 1.5)
    for i in range(len(s) + 1):  # 少按了一个键:补一个
        for ch in "abcdefghijklmnopqrstuvwxyz":
            add(s[:i] + ch + s[i:], 1.5)
    return out


def make_typo(s, kind, rnd):
    n = len(s)
    for _ in range(20):
        if kind == "颠倒" and n >= 2:
            i = rnd.randrange(n - 1)
            if s[i] != s[i + 1]:
                return s[:i] + s[i + 1] + s[i] + s[i + 2:]
        elif kind == "相邻键":
            i = rnd.randrange(n)
            if NB.get(s[i]):
                return s[:i] + rnd.choice(NB[s[i]]) + s[i + 1:]
        elif kind == "多按":
            i = rnd.randrange(n + 1)
            ch = rnd.choice(NB.get(s[min(i, n - 1)], ["a"]) + [s[min(i, n - 1)]])
            return s[:i] + ch + s[i:]
        elif kind == "少按" and n >= 3:
            i = rnd.randrange(n)
            return s[:i] + s[i + 1:]
    return None


def main():
    sys.stdout.reconfigure(encoding="utf-8")
    if "--dump" in sys.argv:
        return dump_main()
    sandbox = sys.argv[1]
    n_samples = int(sys.argv[2]) if len(sys.argv) > 2 else 400
    rb.prepare_sandbox(sandbox)
    lc.reset_layer(sandbox)  # 不带我们的词库层和 typo.tsv,否则会"作弊"
    syl = load_syllables(sandbox)
    weight, pool = load_words(sandbox)
    print(f"音节 {len(syl)} 个;词条 {len(weight)};常用词样本池 {len(pool)}")
    rnd = random.Random(20261117)
    pool.sort(key=lambda x: x[0])
    rnd.shuffle(pool)

    r = rb.Rime(sandbox, deploy=True)
    r.select_schema(r.session, b"wanxiang")

    def ask(inp):
        _, c = r.type_keys(inp)
        return r.candidates(6) if not c else c

    def top(inp, k=6):
        r.clear_composition(r.session)
        for ch in inp:
            r.process_key(r.session, ord(ch), 0)
        return r.candidates(k)

    # 先筛出"正确输入时首选就是目标词"的样本
    samples = []
    for w, py, wt in pool:
        if len(samples) >= n_samples:
            break
        c = top(py)
        if c and c[0] == w and segmentable(py, syl):
            samples.append((w, py, wt))
    print(f"可用样本 {len(samples)}(正确输入首选即目标词)")

    kinds = ["颠倒", "相邻键", "多按", "少按"]
    rows = []
    for i, (w, py, wt) in enumerate(samples):
        kind = kinds[i % 4]
        typo = make_typo(py, kind, rnd)
        if typo and typo != py:
            rows.append((w, py, typo, kind))
    print(f"错打样本 {len(rows)}")

    t0 = time.perf_counter()
    stat = {k: dict(n=0, base1=0, base6=0, reach=0, found=0, found_trig=0, nvar=0, nquery=0) for k in kinds}
    fp_all = fp_trig = fp_n = 0
    shown = 0
    for w, py, typo, kind in rows:
        st = stat[kind]
        st["n"] += 1
        c = top(typo)
        st["base1"] += bool(c) and c[0] == w
        st["base6"] += w in c
        vs = variants(typo, syl)
        st["nvar"] += len(vs)
        st["reach"] += py in vs  # 上限:一次编辑能不能还原出正确拼音
        # 策略:变体 → 引擎首选 → 必须是已知词 → 按(代价, -权重)取前 2
        props = []
        for v, cost in vs.items():
            vc = top(v, 1)
            st["nquery"] += 1
            if vc and vc[0] in weight and len(vc[0]) >= 2:
                props.append((cost, -weight[vc[0]], vc[0]))
        props.sort()
        top2 = [p[2] for p in props[:2]]
        st["found"] += w in top2
        # 触发条件:原输入的首选不是已知词(像"你哈啤"这种拼出来的)才提议
        orig_top = c[0] if c else ""
        triggered = orig_top not in weight
        st["found_trig"] += triggered and (w in top2)
        if kind == "颠倒" and shown < 6 and w not in top2:
            print(f"  [未找回示例] {typo}→想要{w}({py}) 原首选={orig_top} 提议={top2}")
            shown += 1
    for w, py, wt in samples[:300]:  # 正确输入:会多出多少纠正提议
        c = top(py)
        orig_top = c[0] if c else ""
        vs = variants(py, syl)
        props = []
        for v, cost in vs.items():
            vc = top(v, 1)
            if vc and vc[0] in weight and len(vc[0]) >= 2 and vc[0] != orig_top:
                props.append((cost, -weight[vc[0]], vc[0]))
        fp_n += 1
        fp_all += bool(props)
        fp_trig += bool(props) and (orig_top not in weight)  # orig_top 是目标词,必在 weight 里,所以触发条件下恒为 0
    print(f"\n耗时 {time.perf_counter() - t0:.0f}s")
    print(f"{'类型':<6}{'样本':>5}{'基线首选':>9}{'基线前6':>8}{'一次编辑可还原':>14}{'策略找回(前2)':>14}{'触发后找回':>10}{'平均变体数':>10}")
    tot = dict(n=0, base1=0, base6=0, reach=0, found=0, found_trig=0)
    for k in kinds:
        s = stat[k]
        for key in tot:
            tot[key] += s[key]
        n = max(1, s["n"])
        print(f"{k:<6}{s['n']:>5}{s['base1']/n:>9.0%}{s['base6']/n:>8.0%}{s['reach']/n:>14.0%}{s['found']/n:>14.0%}{s['found_trig']/n:>10.0%}{s['nvar']/n:>10.1f}")
    n = max(1, tot["n"])
    print(f"{'合计':<6}{tot['n']:>5}{tot['base1']/n:>9.0%}{tot['base6']/n:>8.0%}{tot['reach']/n:>14.0%}{tot['found']/n:>14.0%}{tot['found_trig']/n:>10.0%}")
    print(f"\n正确输入 {fp_n} 条:无条件策略会多出纠正提议的 {fp_all} 条({fp_all/max(1,fp_n):.0%});带触发条件的 {fp_trig} 条")
    r.destroy_session(r.session)
    r.finalize()


def dump_main():
    """把引擎查询结果缓存成 JSON,之后试各种触发/排序规则不用再碰引擎(单次查询要 ~2.5 秒/样本)。
    用法: python -u -I tools/typo_explore.py <沙盒> <样本数> --dump <输出.json>"""
    import json
    args = [a for a in sys.argv[1:] if a != "--dump"]
    sandbox, n_samples, out_path = args[0], int(args[1]), args[2]
    rb.prepare_sandbox(sandbox)
    lc.reset_layer(sandbox)
    syl = load_syllables(sandbox)
    weight, pool = load_words(sandbox)
    rnd = random.Random(20261117)
    pool.sort(key=lambda x: x[0])
    rnd.shuffle(pool)
    r = rb.Rime(sandbox, deploy=True)
    r.select_schema(r.session, b"wanxiang")
    cache = {}

    def top1(inp):
        if inp not in cache:
            r.clear_composition(r.session)
            for ch in inp:
                r.process_key(r.session, ord(ch), 0)
            c = r.candidates(6)
            cache[inp] = c
        return cache[inp]

    samples = []
    for w, py, wt in pool:
        if len(samples) >= n_samples:
            break
        c = top1(py)
        if c and c[0] == w and segmentable(py, syl):
            samples.append((w, py, wt))
    print(f"可用样本 {len(samples)}", flush=True)
    kinds = ["颠倒", "相邻键", "多按", "少按"]
    data = []
    for i, (w, py, wt) in enumerate(samples):
        for kind in (["正确"] + [kinds[i % 4]]):
            inp = py if kind == "正确" else make_typo(py, kind, rnd)
            if not inp or (kind != "正确" and inp == py):
                continue
            c = top1(inp)
            vs = [[v, cost, top1(v)[:1]] for v, cost in variants(inp, syl).items()]
            data.append({"w": w, "wt": wt, "py": py, "inp": inp, "kind": kind, "cands": c, "vars": vs})
        if (i + 1) % 20 == 0:
            print(f"  {i + 1}/{len(samples)}", flush=True)
    wanted = set()
    for d in data:
        wanted.update(d["cands"][:1])
        for v in d["vars"]:
            wanted.update(v[2])
    json.dump({"data": data, "weights": {k: weight[k] for k in wanted if k in weight}}, open(out_path, "w", encoding="utf-8"), ensure_ascii=False)
    print("已写入", out_path, flush=True)
    r.destroy_session(r.session)
    r.finalize()


if __name__ == "__main__":
    main()
