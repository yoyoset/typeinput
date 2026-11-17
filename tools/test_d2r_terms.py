"""d2r_terms.py 的单元测试:用合成的小 JSON,不依赖真实游戏文件。
运行: python -I test_d2r_terms.py   (在 tools/ 目录)
"""
import json
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import d2r_terms as dt  # noqa: E402


def entries(*pairs):
    return [{"id": i, "Key": k, "enUS": "", "zhCN": z} for i, (k, z) in enumerate(pairs)]


class Clean(unittest.TestCase):
    def test_keeps_plain_chinese_names(self):
        self.assertEqual(dt.clean("艾尔符文"), "艾尔符文")
        self.assertEqual(dt.clean("先祖之誓"), "先祖之誓")

    def test_strips_color_codes_and_whitespace(self):
        self.assertEqual(dt.clean("ÿc8艾欧 "), "艾欧")

    def test_rejects_noise(self):
        for bad in (None, "", "瑟", "荆棘之", "士兵的", "Level 3", "蛆虫巢穴3层", "+50%火焰抗性", "a 艾尔", "艾尔\n符文"):
            self.assertIsNone(dt.clean(bad), bad)


class Extract(unittest.TestCase):
    def test_categories_weights_and_dedup(self):
        with tempfile.TemporaryDirectory() as d:
            def w(name, data):
                with open(os.path.join(d, name), "w", encoding="utf-8") as f:
                    json.dump(data, f, ensure_ascii=False)

            w("item-runes.json", entries(("r01", "艾尔符文"), ("r01L", "艾尔"), ("r29L", "瑟"), ("Runeword2", "末日"), ("Other", "不该收")))
            w("item-nameaffixes.json", entries(("Harlequin Crest", "丑角之冠"), ("of Frost", "冰霜之"), ("末日", "末日")))
            w("monsters.json", entries(("Boneash", "骨灰")))
            rows, stats = dt.extract(d)
            got = {w: int(x) for w, _, x in rows}
            self.assertEqual(got["艾尔"], dt.W_CORE)
            self.assertEqual(got["艾尔符文"], dt.W_CORE)
            self.assertEqual(got["末日"], dt.W_CORE, "同一个词出现在多个类别时取最大权重")
            self.assertEqual(got["丑角之冠"], dt.W_UNIQUE)
            self.assertEqual(got["骨灰"], dt.W_OTHER)
            for absent in ("瑟", "冰霜之", "不该收"):
                self.assertNotIn(absent, got)
            # 缺文件不报错(不同来源的快照文件不全)
            self.assertEqual(stats["符文之语"], 1)


if __name__ == "__main__":
    unittest.main()
