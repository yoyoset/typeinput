"""在 typo_explore.py --dump 缓存的数据上扫描"提议规则"的参数,不再碰引擎(瞬间出结果)。

规则(候选为一个"纠正词" Tv,来自对输入做一次编辑后引擎的首选):
    score(Tv) = log10(权重(Tv)+1) - λ·编辑代价
    s0        = log10(权重(原首选 T0)+1)            # T0 不是已知词时权重记 0
    提议条件:  score(Tv) > s0 + M                    # M = 要求纠正词比原首选"强"多少个数量级
指标:
    找回率  = 错打样本里,正确词出现在(原首选 或 前 K 个提议)中的比例
    噪声率  = 正确输入样本里,出现了任何提议的比例(提议是追加候选,不替换,所以噪声只是"多出来的候选")
用法: python -I tools/typo_policy.py <dump.json>
"""
import json
import math
import sys


def evaluate(data, weights, lam, margin, k):
    n_typo = n_ok = n_ok_base = n_clean = n_noise = n_props = 0
    by_kind = {}
    for d in data:
        t0 = d["cands"][0] if d["cands"] else ""
        s0 = math.log10(weights.get(t0, 0) + 1)
        best = {}
        for v, cost, tv in d["vars"]:
            if not tv:
                continue
            tv = tv[0]
            if tv == t0 or len(tv) < 2 or tv not in weights:
                continue
            sc = math.log10(weights[tv] + 1) - lam * cost
            if sc > s0 + margin and sc > best.get(tv, -1e9):
                best[tv] = sc
        props = [t for t, _ in sorted(best.items(), key=lambda x: -x[1])[:k]]
        if d["kind"] == "正确":
            n_clean += 1
            n_noise += bool(props)
            n_props += len(props)
        else:
            n_typo += 1
            ok = (t0 == d["w"]) or (d["w"] in props)
            n_ok += ok
            n_ok_base += (t0 == d["w"])
            b = by_kind.setdefault(d["kind"], [0, 0])
            b[0] += 1
            b[1] += ok
    return dict(n_typo=n_typo, base=n_ok_base / max(1, n_typo), found=n_ok / max(1, n_typo),
                noise=n_noise / max(1, n_clean), avg_props=n_props / max(1, n_clean),
                by_kind={k: v[1] / v[0] for k, v in by_kind.items()})


def main():
    sys.stdout.reconfigure(encoding="utf-8")
    raw = json.load(open(sys.argv[1], encoding="utf-8"))
    data, weights = raw["data"], raw["weights"]
    n_t = sum(d["kind"] != "正确" for d in data)
    n_c = sum(d["kind"] == "正确" for d in data)
    print(f"错打样本 {n_t},正确输入样本 {n_c}")
    print(f"{'λ':>3}{'M':>4}{'K':>3}  {'基线首选':>8}{'找回率':>8}{'噪声率':>8}{'噪声提议数':>10}   分类型找回率")
    for lam in (0.0, 1.0, 2.0):
        for margin in (0.0, 1.0, 2.0, 3.0, 4.0):
            for k in (1, 2):
                r = evaluate(data, weights, lam, margin, k)
                kinds = " ".join(f"{a}{b:.0%}" for a, b in sorted(r["by_kind"].items()))
                print(f"{lam:>3.0f}{margin:>4.0f}{k:>3}  {r['base']:>8.0%}{r['found']:>8.0%}{r['noise']:>8.0%}{r['avg_props']:>10.2f}   {kinds}")


if __name__ == "__main__":
    main()
