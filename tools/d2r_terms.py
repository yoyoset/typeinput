"""从你本机的 D2R 中文字符串文件(`local/lng/strings/*.json`)提取游戏术语,生成 TSV 行。

为什么不手抄:凭记忆写的 33 个符文名有一大半是错的(官方是"拉尔、欧特、图尔、扎哈、佐德",不是"拉、奥特、舒尔、乔、札");
网上攻略的符文表是图片、站点有验证码,抓不到。游戏自己的字符串表才是准确且和你的客户端一致的来源。

版权:游戏文本不进公开仓库。本工具只在你本机读取你自己的文件,输出写到你的 Rime 用户目录(由 rime_layer.py 调用)。

字符串目录:D2RMM 一类工具解出来的 `data/local/lng/strings`,含 item-runes.json、item-nameaffixes.json 等。
每个 JSON 是 [{"id":..,"Key":..,"enUS":..,"zhCN":..}, ...]。

用法: python -I tools/d2r_terms.py <strings 目录>      # 打印统计和样例,不写文件
"""
import json
import os
import re
import sys

# 汉字 2~10 个;排除前缀/后缀类词缀(以"的""之"结尾,如"荆棘之")、带数字/字母/标点的(属性描述、界面文字)
NAME_RE = re.compile(r"[一-鿿]{2,10}")
COLOR_RE = re.compile(r"ÿc.")

W_CORE = 1000000     # 符文、符文之语:聊天里最常打的
W_UNIQUE = 300000    # 暗金/套装名等
W_OTHER = 50000      # 基础物品、技能、怪物、地名……:有就行,别压过平时的常用词


def clean(s):
    """去掉颜色码和首尾空白;返回 None 表示这条不适合当词库词条。"""
    if not s:
        return None
    s = COLOR_RE.sub("", s).strip()
    if not NAME_RE.fullmatch(s):
        return None
    if s.endswith(("的", "之")):
        return None
    return s


def load(path):
    with open(path, encoding="utf-8-sig") as f:
        return json.load(f)


def extract(strings_dir):
    """返回 (rows, stats):rows 是 rime_layer 能直接用的 (词, None, 权重字符串) 列表。"""
    rows, stats = {}, {}

    def add(word, weight, cat):
        w = clean(word)
        if w and rows.get(w, 0) < weight:
            rows[w] = weight
            stats[cat] = stats.get(cat, 0) + 1

    def zh_of(name):
        p = os.path.join(strings_dir, name)
        return [(e.get("Key", ""), e.get("zhCN", "")) for e in load(p)] if os.path.exists(p) else []

    for key, zh in zh_of("item-runes.json"):
        if re.fullmatch(r"r\d\d", key):          # "艾尔符文"
            add(zh, W_CORE, "符文全称")
        elif re.fullmatch(r"r\d\dL", key):       # "艾尔"
            add(zh, W_CORE, "符文短名")
        elif re.fullmatch(r"Runeword\d+", key):  # 符文之语
            add(zh, W_CORE, "符文之语")
    for key, zh in zh_of("item-nameaffixes.json"):
        add(zh, W_UNIQUE, "暗金/套装")
    for fname, cat in (("item-names.json", "基础物品"), ("item-gems.json", "宝石"), ("skills.json", "技能"),
                       ("monsters.json", "怪物"), ("npcs.json", "NPC"), ("levels.json", "地名")):
        for key, zh in zh_of(fname):
            add(zh, W_OTHER, cat)
    out = [(w, None, str(wt)) for w, wt in sorted(rows.items(), key=lambda x: (-x[1], x[0]))]
    return out, stats


def main():
    sys.stdout.reconfigure(encoding="utf-8")
    d = sys.argv[1]
    rows, stats = extract(d)
    print(f"共 {len(rows)} 条:", ", ".join(f"{k} {v}" for k, v in stats.items()))
    print("样例:", " ".join(w for w, _, _ in rows[:20]))


if __name__ == "__main__":
    main()
