"""无弹窗执行小狼毫「用户资料同步」:停 WeaselServer → rime.dll sync_user_data → 重启 WeaselServer。

同步目录由 %APPDATA%\\Rime\\installation.yaml 的 sync_dir 决定(例如一个局域网共享目录),
本机数据写到 <sync_dir>/<installation_id>/,同时合并同目录下其它设备的用户词库。

用法:python -I tools/rime_sync.py
"""
import ctypes as C
import os
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import rime_bench as rb  # noqa: E402
import rime_deploy as rd  # noqa: E402


def main():
    sys.stdout.reconfigure(encoding="utf-8")
    rd.stop_server()
    t0 = time.perf_counter()
    try:
        r = rb.Rime(rb.USER_RIME, log_dir=tempfile.gettempdir(), open_session=False, load_deployer=True)
        sync = C.CFUNCTYPE(C.c_int)(r.api.sync_user_data)
        join = C.CFUNCTYPE(None)(r.api.join_maintenance_thread)
        ok = sync()
        join()  # sync_user_data 只是启动后台任务,要等它跑完再退出
        r.finalize()
        print(f"同步{'完成' if ok else '失败'} {time.perf_counter() - t0:.1f}s")
    finally:
        rd.start_server()


if __name__ == "__main__":
    main()
