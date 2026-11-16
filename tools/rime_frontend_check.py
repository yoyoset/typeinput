"""验证"前端层重排"的前提:不经过 Lua,宿主程序只用 librime C API 能否
1) 取到当前页以外的完整候选列表(candidate_list_from_index)
2) 按全局序号选中任意候选并拿到上屏文本(select_candidate + get_commit)
3) 只高亮不上屏(highlight_candidate)
4) 整句里选一个短候选后,剩余拼音继续组词

这是 docs/architecture.md 里"AI 重排放在前端/服务端,不放进 Lua"的依据。
换 librime 版本或换引擎(如 Yune)后重跑一遍,四项都要通过。

用法:python -I tools/rime_frontend_check.py <沙盒目录>   (沙盒同 rime_bench.py,不碰真实词库)
"""
import ctypes as C
import os
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))  # -I 模式不会自动加脚本目录
import rime_bench as rb  # noqa: E402


class Iter(C.Structure):
    _fields_ = [("ptr", C.c_void_p), ("index", C.c_int), ("candidate", rb.RimeCandidate)]


class Commit(C.Structure):
    _fields_ = [("data_size", C.c_int), ("text", C.c_char_p)]


def main():
    sys.stdout.reconfigure(encoding="utf-8")
    sandbox = sys.argv[1]
    rb.prepare_sandbox(sandbox)
    os.makedirs(os.path.join(sandbox, "log"), exist_ok=True)
    r = rb.Rime(sandbox)
    if not r.select_schema(r.session, b"wanxiang"):
        sys.exit("select_schema(wanxiang) 失败")
    sid, b = C.c_size_t, C.c_int
    f = lambda name, res, *a: C.CFUNCTYPE(res, *a)(getattr(r.api, name))
    from_index = f("candidate_list_from_index", b, sid, C.POINTER(Iter), C.c_int)
    nxt = f("candidate_list_next", b, C.POINTER(Iter))
    end = f("candidate_list_end", None, C.POINTER(Iter))
    select = f("select_candidate", b, sid, C.c_size_t)
    highlight = f("highlight_candidate", b, sid, C.c_size_t)
    get_commit = f("get_commit", b, sid, C.POINTER(Commit))
    free_commit = f("free_commit", b, C.POINTER(Commit))

    def full_list(limit):
        it, out = Iter(), []
        if from_index(r.session, C.byref(it), 0):
            while len(out) < limit and nxt(C.byref(it)):
                out.append(it.candidate.text.decode("utf-8"))
            end(C.byref(it))
        return out

    def commit_text():
        c = rb.struct_init(Commit())
        if not get_commit(r.session, C.byref(c)):
            return None
        t = c.text.decode("utf-8")
        free_commit(C.byref(c))
        return t

    print("librime", r.get_version().decode())
    r.type_keys("a")
    r.clear_composition(r.session)
    fails = 0

    r.type_keys("shiyan")
    page = r.candidates(20)
    t0 = time.perf_counter()
    cands = full_list(30)
    dt = (time.perf_counter() - t0) * 1000
    ok = len(cands) > len(page)
    fails += not ok
    print(f"[1] {'通过' if ok else '失败'} 当前页 {len(page)} 个,全列表取到 {len(cands)} 个,耗时 {dt:.2f} ms")
    print(f"    {' / '.join(cands)}")

    idx = min(7, len(cands) - 1)
    want = cands[idx]
    select(r.session, idx)
    got = commit_text()
    fails += got != want
    print(f"[2] {'通过' if got == want else '失败'} select_candidate({idx}):想要[{want}] 上屏[{got}]")

    r.type_keys("shiyan")
    highlight(r.session, 2)
    ctx = rb.struct_init(rb.RimeContext())
    r.get_context(r.session, C.byref(ctx))
    hi = ctx.menu.highlighted_candidate_index
    r.free_context(C.byref(ctx))
    pending = commit_text()
    ok = hi == 2 and pending is None
    fails += not ok
    print(f"[3] {'通过' if ok else '失败'} highlight_candidate(2):高亮序号 {hi},误上屏 {pending!r}")

    r.type_keys("shiyanjieguo")
    cands = full_list(40)
    short = next((i for i, t in enumerate(cands) if len(t) == 2), None)
    if short is None:
        fails += 1
        print("[4] 失败 整句候选里没找到 2 字候选")
    else:
        select(r.session, short)
        after = r.candidates(5)
        ok = commit_text() is None and bool(after)
        fails += not ok
        print(f"[4] {'通过' if ok else '失败'} 整句选 2 字候选[{cands[short]}]后未提前上屏,"
              f"剩余部分新候选: {' / '.join(after)}")
    r.destroy_session(r.session)
    r.finalize()
    sys.exit(1 if fails else 0)


if __name__ == "__main__":
    main()
