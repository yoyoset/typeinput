"""生成 ime/crates/engine/src/syllables.rs:全拼合法音节表(无声调,ü 写作 v)。

来源:万象字表 zi.dict.yaml 里所有读音去掉声调。去掉了 m / n / ng 这三个叹词音节:它们只是单个辅音,
放进去会让几乎任何字符串都"能切分成合法音节",音节剪枝就失去意义。
这张表是汉语拼音的标准音节集合(事实性数据),可以进仓库;重新生成只在换了拼音方案/发现缺音节时需要。

用法: python -I tools/gen_syllables.py <Rime 用户目录(含 dicts/zi.dict.yaml)>
"""
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import typo_explore as te  # noqa: E402


def main():
    syl = sorted(te.load_syllables(sys.argv[1]) - {"m", "n", "ng"})
    lines, cur = [], "   "
    for s in syl:
        item = f' "{s}",'
        if len(cur) + len(item) > 100:
            lines.append(cur)
            cur = "   "
        cur += item
    lines.append(cur)
    out = ("//! 全拼合法音节表(无声调,ü 写作 v)。由 tools/gen_syllables.py 生成,不要手改。\n"
           f"//! 共 {len(syl)} 个;来源见生成脚本的说明。\n\n"
           f"pub const SYLLABLES: [&str; {len(syl)}] = [\n" + "\n".join(lines) + "\n];\n")
    path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "ime", "crates", "engine", "src", "syllables.rs")
    with open(path, "w", encoding="utf-8", newline="\n") as f:
        f.write(out)
    print(f"已写入 {os.path.normpath(path)}({len(syl)} 个音节)")


if __name__ == "__main__":
    main()
