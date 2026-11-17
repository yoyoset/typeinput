"""rime_layer.py 纯函数的单元测试(自包含数据,不依赖真实 Rime 目录)。
运行: python -I -m unittest tools/test_rime_layer.py   (在仓库根目录)
"""
import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import rime_layer as rl  # noqa: E402

ZI = {
    "艾": [("ài", 5000)],
    "尔": [("ěr", 5000), ("ér", 1)],
    "重": [("zhòng", 6000), ("chóng", 5000)],
    "制": [("zhì", 5000)],
    "地": [("de", 90000), ("dì", 80000)],
    "狱": [("yù", 100)],
}


class ParseTsv(unittest.TestCase):
    def test_comments_blank_bom_and_columns(self):
        rows = rl.parse_tsv("﻿# c\n\n艾尔\n迪亚波罗\tdí yà bō luó\n词\t\t77\n  # 缩进注释\n")
        self.assertEqual(rows, [("艾尔", None, None), ("迪亚波罗", "dí yà bō luó", None), ("词", None, "77")])


class Pinyin(unittest.TestCase):
    def test_simple_and_tone(self):
        self.assertEqual(rl.pinyin_for("艾尔", ZI), ("ài ěr", []))

    def test_polyphonic_warns_only_when_second_reading_is_significant(self):
        py, warns = rl.pinyin_for("重制", ZI)
        self.assertEqual(py, "zhòng zhì")
        self.assertEqual(len(warns), 1)
        self.assertIn("多音字「重」", warns[0])
        # 尔 的第二读音权重只有 1/5000,不该告警
        self.assertEqual(rl.pinyin_for("艾尔", ZI)[1], [])

    def test_neutral_tone_reading_is_dropped_when_a_toned_one_exists(self):
        # 回归:「地」的轻声 de 权重最高,曾导致 地狱 被编成 "de yu",输入 diyu 匹配不到
        self.assertEqual(rl.pinyin_for("地狱", ZI)[0], "dì yù")

    def test_unknown_char(self):
        py, warns = rl.pinyin_for("艾X", ZI)
        self.assertIsNone(py)
        self.assertIn("X", warns[0])


class Entries(unittest.TestCase):
    def test_manual_pinyin_wins_and_dedup_keeps_max_weight(self):
        rows = [("艾尔", None, None), ("艾尔", None, "5"), ("重制", "chóng zhì", "9")]
        entries, warns = rl.build_entries(rows, ZI)
        self.assertEqual(sorted(entries), sorted([("艾尔", "ài ěr", rl.DEFAULT_WORD_WEIGHT), ("重制", "chóng zhì", 9)]))
        self.assertEqual(warns, [])

    def test_render_has_valid_header(self):
        out = rl.render_dict("typeinput_user", [("艾尔", "ài ěr", 7)])
        self.assertIn("name: typeinput_user", out)
        self.assertIn("\n...\n艾尔\tài ěr\t7\n", out)


class WordTable(unittest.TestCase):
    DICT = (
        "# c\n---\nname: x\n...\n"
        "阿爸\tā bà\t716\n"          # 权重低于阈值
        "你好\tnǐ hǎo\t5000\n"
        "你好\tnǐ hǎo\t9000\n"       # 同词取最大权重
        "单\tdān\t99999\n"           # 单字不要
        "太长太长太长太长\tx\t9999\n"  # 超过 6 字不要
        "abc词\tx\t9999\n"           # 含字母不要
        "坏行\n"
        "词语\tcí yǔ\tabc\n"         # 权重不是数字
    )

    def test_parse_filters_and_takes_max(self):
        w = rl.parse_dict_words(self.DICT, 1000)
        self.assertEqual(w, {"你好": 9000})

    def test_header_lines_before_dots_are_ignored(self):
        self.assertEqual(rl.parse_dict_words("你好\tnǐ hǎo\t5000\n", 1), {}, "没有 ... 之前的行不是正文")

    def test_render_sorted_by_weight_desc(self):
        out = rl.render_word_table({"甲乙": 5, "丙丁": 9, "戊己": 9})
        self.assertEqual([l for l in out.splitlines() if not l.startswith("#")], ["丙丁\t9", "戊己\t9", "甲乙\t5"])


class Fuzzy(unittest.TestCase):
    TEXT = "patch:\n  speller/algebra:\n    __patch:\n      #- wanxiang_algebra:/模糊音_nl\n      - wanxiang_algebra:/模糊音_en_eng\n      #- wanxiang_algebra:/模糊音_z_zh\n"

    def test_enable_and_disable(self):
        out, missing = rl.toggle_fuzzy(self.TEXT, ["nl", "z_zh"])
        self.assertEqual(missing, [])
        self.assertIn("\n      - wanxiang_algebra:/模糊音_nl\n", out)
        self.assertIn("\n      - wanxiang_algebra:/模糊音_z_zh\n", out)
        self.assertIn("\n      #- wanxiang_algebra:/模糊音_en_eng\n", out)  # 原本启用、这次没选 → 关掉

    def test_idempotent(self):
        once, _ = rl.toggle_fuzzy(self.TEXT, ["nl"])
        twice, _ = rl.toggle_fuzzy(once, ["nl"])
        self.assertEqual(once, twice)

    def test_missing_line_reported_only_if_selected(self):
        _, missing = rl.toggle_fuzzy("patch:\n", ["nl"])
        self.assertEqual(missing, ["nl"])
        _, missing = rl.toggle_fuzzy("patch:\n", [])
        self.assertEqual(missing, [])


class Block(unittest.TestCase):
    def test_append_then_replace_is_idempotent(self):
        t0 = "patch:\n  a: 1\n"
        t1 = rl.replace_block(t0, "  b: 2")
        t2 = rl.replace_block(t1, "  b: 3")
        self.assertIn("  a: 1", t2)
        self.assertEqual(t2.count(rl.BEGIN), 1)
        self.assertIn("  b: 3", t2)
        self.assertNotIn("  b: 2", t2)
        self.assertEqual(rl.replace_block(t2, "  b: 3"), t2)

    def test_phrase_block_format(self):
        self.assertEqual(rl.phrase_block([("zhognguo", "中国", None), ("x", "y", "9")]), "中国\tzhognguo\t5\ny\tx\t9")


if __name__ == "__main__":
    unittest.main()
