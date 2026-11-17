"""把 TypeInput 的"词库层"叠到一个 Rime 用户目录上(万象方案之上),不覆盖用户已有的调优。

叠了三样东西(数据在 data/rime/,都是可审阅的纯文本):
  1. d2r.tsv(+ 用户目录里的 typeinput_habits.tsv)→ 生成 typeinput_user.dict.yaml,
     通过万象的 `translator/packs/+` 挂进主翻译器。拼音省略时按万象字表自动生成(带声调)。
  2. typo.tsv(+ typeinput_typo_habits.tsv)→ 写进 custom_phrase.dict.yaml 的受管块。
     这是"精确匹配的常见错误输入 → 正确词",比 enable_correction 安全(后者实测会把对的改错)。
  3. 模糊音开关:切换 wanxiang.custom.yaml 里对应 `wanxiang_algebra:/模糊音_*` 行的注释。

幂等:重复运行结果相同;受管块用标记包住,只替换块内内容。改动后会删掉 build/.typeinput_deployed,
让 server 下次启动时重新部署。

用法: python -I tools/rime_layer.py <Rime 用户目录> [--fuzzy en_eng,in_ing] [--dry-run]
"""
import argparse
import os
import re
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)  # `python -I` 不会把脚本目录加进 sys.path,同目录的 d2r_terms 要自己加
DATA =os.path.join(HERE, "..", "data", "rime")

BEGIN = "# >>> typeinput layer (由 tools/rime_layer.py 管理,请勿手改块内内容) >>>"
END = "# <<< typeinput layer <<<"
FUZZY_ALL = ["nl", "ry", "hf", "rl", "kg", "en_eng", "in_ing", "c_ch", "z_zh", "s_sh"]
DEFAULT_WORD_WEIGHT = 1000000
DEFAULT_TYPO_WEIGHT = 5


# ---------------- 纯函数(见 test_rime_layer.py) ----------------
def parse_tsv(text):
    """返回 [(列1, 列2或None, 列3或None)];忽略空行和 # 注释;列用 TAB 分隔,尾部空列视为 None。"""
    rows = []
    for line in text.splitlines():
        line = line.lstrip("﻿").rstrip("\r\n")
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        cols = [c.strip() for c in line.split("\t")]
        cols += [""] * (3 - len(cols))
        rows.append(tuple(c or None for c in cols[:3]))
    return rows


def load_zi(path):
    """万象字表:字 → [(带声调拼音, 权重)]。"""
    zi = {}
    with open(path, encoding="utf-8") as f:
        body = False
        for line in f:
            if not body:
                body = line.startswith("...")
                continue
            p = line.rstrip("\r\n").split("\t")
            if len(p) >= 3 and p[0]:
                try:
                    zi.setdefault(p[0], []).append((p[1], int(p[2])))
                except ValueError:
                    pass
    return zi


def pinyin_for(word, zi):
    """按每个字权重最高的读音拼出带声调拼音;返回 (拼音, 警告列表)。"""
    out, warns = [], []
    for ch in word:
        rd = sorted(zi.get(ch, []), key=lambda x: -x[1])
        if not rd:
            return None, [f"字表里没有「{ch}」,请在 TSV 里手写拼音"]
        # 轻声读音(没有声调符号,如「地」的 de)常常是字表里权重最高的,但词语里几乎总是本调(地狱 dì yù);
        # 用轻声编码入库,输入 diyu 就匹配不到。有带调读音时一律丢掉轻声读音(真正的轻声词请手写拼音)。
        toned = [r for r in rd if any(c in r[0] for c in "āáǎàēéěèīíǐìōóǒòūúǔùǖǘǚǜ")]
        rd = toned or rd
        out.append(rd[0][0])
        distinct = {p for p, _ in rd}
        if len(distinct) > 1 and rd[1][1] * 10 >= rd[0][1] and rd[1][0] != rd[0][0]:
            warns.append(f"多音字「{ch}」按 {rd[0][0]} 处理(另有 {rd[1][0]}),如不对请手写拼音")
    return " ".join(out), warns


def build_entries(rows, zi):
    """rows → ([(词, 拼音, 权重)], 警告列表)。同词同拼音只留权重最大的。"""
    best, warns = {}, []
    for word, py, w in rows:
        if not py:
            py, ws = pinyin_for(word, zi)
            warns += [f"{word}: {x}" for x in ws]
            if py is None:
                continue
        weight = int(w) if w else DEFAULT_WORD_WEIGHT
        key = (word, py)
        best[key] = max(best.get(key, 0), weight)
    return [(w, p, wt) for (w, p), wt in best.items()], warns


def parse_dict_words(text, min_weight):
    """从 Rime 词典文本(`词 TAB 拼音 TAB 权重`,`...` 之后是正文)取出 {词: 最大权重};只要 2~6 个汉字、权重 >= min_weight。"""
    words, body = {}, False
    for line in text.splitlines():
        if not body:
            body = line.startswith("...")
            continue
        p = line.split("\t")
        if len(p) < 3 or not p[2].isdigit():
            continue
        w, wt = p[0], int(p[2])
        if wt >= min_weight and 2 <= len(w) <= 6 and all("一" <= c <= "鿿" for c in w):
            if wt > words.get(w, 0):
                words[w] = wt
    return words


def render_word_table(words):
    """`词 TAB 权重`,按权重降序;server 的错打纠正用它判断"这个候选是不是常见词"。"""
    head = "# 词频表,由 tools/rime_layer.py 生成(来自万象 jichu/duoyin 词库 + 本层词条),供错打纠正比较词的强弱\n"
    return head + "".join(f"{w}\t{wt}\n" for w, wt in sorted(words.items(), key=lambda x: (-x[1], x[0])))


def render_dict(name, entries):
    head = ("# Rime dictionary\n# encoding: utf-8\n# 由 tools/rime_layer.py 生成,请改 data/rime/*.tsv 而不是这个文件\n---\n"
            f"name: {name}\nversion: \"1\"\nsort: by_weight\nuse_preset_vocabulary: false\n...\n")
    return head + "".join(f"{w}\t{p}\t{wt}\n" for w, p, wt in entries)


def toggle_fuzzy(text, selected):
    """让 wanxiang.custom.yaml 里模糊音行的注释状态与 selected 一致;返回 (新文本, 找不到的名字)。"""
    missing = []
    for name in FUZZY_ALL:
        pat = re.compile(rf"^(\s*)#?\s*(-\s*wanxiang_algebra:/模糊音_{name}\s*)$", re.M)
        if not pat.search(text):
            if name in selected:
                missing.append(name)
            continue
        if name in selected:
            text = pat.sub(lambda m: f"{m.group(1)}{m.group(2)}", text)
        else:
            text = pat.sub(lambda m: f"{m.group(1)}#{m.group(2)}", text)
    return text, missing


def replace_block(text, block_body):
    """把受管块(含标记)放到文本里:已有则替换,没有则追加到末尾。"""
    block = f"{BEGIN}\n{block_body.rstrip()}\n{END}\n"
    pat = re.compile(re.escape(BEGIN) + r".*?" + re.escape(END) + r"\n?", re.S)
    if pat.search(text):
        return pat.sub(lambda _: block, text)
    return text.rstrip("\n") + "\n\n" + block


def phrase_block(typos):
    """custom_phrase.dict.yaml 的受管块:词 TAB 编码 TAB 权重。"""
    return "\n".join(f"{word}\t{code}\t{w or DEFAULT_TYPO_WEIGHT}" for code, word, w in typos)


# ---------------- 主流程 ----------------
def read(path):
    with open(path, encoding="utf-8") as f:
        return f.read()


def write(path, text, dry):
    if dry:
        print(f"[dry-run] 将写入 {path}({len(text)} 字符)")
        return
    with open(path, "w", encoding="utf-8", newline="\n") as f:
        f.write(text)


def main():
    sys.stdout.reconfigure(encoding="utf-8")
    ap = argparse.ArgumentParser()
    ap.add_argument("user_dir")
    ap.add_argument("--fuzzy", default="", help="逗号分隔,可选: " + ",".join(FUZZY_ALL))
    ap.add_argument("--dry-run", action="store_true")
    ap.add_argument("--game-strings", default="", help="D2R 的 local/lng/strings 目录:从游戏自己的字符串表提取全部术语(见 d2r_terms.py)")
    a = ap.parse_args()
    ud = a.user_dir
    selected = [x for x in a.fuzzy.split(",") if x]
    bad = [x for x in selected if x not in FUZZY_ALL]
    if bad:
        sys.exit(f"未知模糊音: {bad};可选 {FUZZY_ALL}")
    for need in ("wanxiang.custom.yaml", os.path.join("dicts", "zi.dict.yaml"), "custom_phrase.dict.yaml"):
        if not os.path.exists(os.path.join(ud, need)):
            sys.exit(f"{ud} 里没有 {need}:这不是已部署万象的 Rime 用户目录")

    # 1. 词库
    rows = parse_tsv(read(os.path.join(DATA, "d2r.tsv")))
    habits = os.path.join(ud, "typeinput_habits.tsv")
    if os.path.exists(habits):
        rows += parse_tsv(read(habits))
    zi = load_zi(os.path.join(ud, "dicts", "zi.dict.yaml"))
    entries, warns = build_entries(rows, zi)
    for w in warns:
        print("警告:", w)
    if a.game_strings:
        import d2r_terms
        grows, gstats = d2r_terms.extract(a.game_strings)
        gentries, gwarns = build_entries(grows, zi)
        merged = {(w, p): wt for w, p, wt in entries}
        for w, p, wt in gentries:
            merged[(w, p)] = max(merged.get((w, p), 0), wt)
        entries = [(w, p, wt) for (w, p), wt in merged.items()]
        print("游戏术语:", ", ".join(f"{k} {v}" for k, v in gstats.items()))
        print(f"  其中多音字/缺字提示 {len(gwarns)} 条(按最常见读音处理,个别可能不对;要精确请在 d2r.tsv 里手写拼音)")
    write(os.path.join(ud, "typeinput_user.dict.yaml"), render_dict("typeinput_user", entries), a.dry_run)
    print(f"词库: {len(entries)} 条")

    # 词频表(错打纠正用):常用词(权重 >= 1000,约 9 万个)+ 本层词条。
    # 阈值 1000 的依据:tools/typo_policy.py 在缓存数据上扫过,阈值从 0 提到 3000 找回率不降反升(常见词先验更强),
    # 取 1000 作折中,因为评测样本偏向常用词,太高会伤到生僻词。
    words = {}
    for name in ("jichu", "duoyin"):
        dp = os.path.join(ud, "dicts", name + ".dict.yaml")
        if os.path.exists(dp):
            for w, wt in parse_dict_words(read(dp), 1000).items():
                words[w] = max(words.get(w, 0), wt)
    for w, _, wt in entries:
        if 2 <= len(w) <= 6:
            words[w] = max(words.get(w, 0), wt)
    write(os.path.join(ud, "typeinput_words.tsv"), render_word_table(words), a.dry_run)
    print(f"词频表: {len(words)} 条")

    # 2. 错误输入
    typos = [(c, w, x) for c, w, x in parse_tsv(read(os.path.join(DATA, "typo.tsv")))]
    th = os.path.join(ud, "typeinput_typo_habits.tsv")
    if os.path.exists(th):
        typos += parse_tsv(read(th))
    cp = os.path.join(ud, "custom_phrase.dict.yaml")
    write(cp, replace_block(read(cp), phrase_block(typos)), a.dry_run)
    print(f"错误输入纠正: {len(typos)} 条")

    # 3. 自定义配置:packs + 模糊音
    cc = os.path.join(ud, "wanxiang.custom.yaml")
    text = read(cc)
    if re.search(r"^\s*translator/packs/\+\s*:", text, re.M) and BEGIN not in text:
        sys.exit("wanxiang.custom.yaml 里已有未受管的 translator/packs/+,请手工合并后再运行")
    text, missing = toggle_fuzzy(text, selected)
    if missing:
        print("警告: wanxiang.custom.yaml 里找不到这些模糊音行,未启用:", missing)
    text = replace_block(text, "  translator/packs/+:\n    - typeinput_user")
    write(cc, text, a.dry_run)
    print("模糊音:", selected or "无")

    marker = os.path.join(ud, "build", ".typeinput_deployed")
    if os.path.exists(marker) and not a.dry_run:
        os.remove(marker)
        print("已清除部署标记,server 下次启动会重新部署")
    print("完成。")


if __name__ == "__main__":
    main()
