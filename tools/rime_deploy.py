"""无弹窗重新部署小狼毫:停 WeaselServer → 用 rime.dll 编译 %APPDATA%\\Rime → 重启 WeaselServer。

为什么不用 WeaselDeployer.exe /deploy:实测从 PowerShell Start-Process 调用时参数没被识别,
回落成「方案选单设定」+「界面风格」两个 GUI 对话框,弹到用户屏幕上(2026-10-23)。

用法:python -I tools/rime_deploy.py
"""
import os
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import rime_bench as rb  # noqa: E402

SERVER = os.path.join(rb.WEASEL_DIR, "WeaselServer.exe")


def stop_server():
    """停服务并等它真正退出:服务开着时用户词库(leveldb)被占用,部署/同步会冲突。"""
    subprocess.run([SERVER, "/q"], cwd=rb.WEASEL_DIR, check=False)
    for _ in range(50):  # 最多等 10s
        out = subprocess.run(["tasklist", "/FI", "IMAGENAME eq WeaselServer.exe"],
                             capture_output=True, text=True).stdout
        if "WeaselServer.exe" not in out:
            return
        time.sleep(0.2)
    sys.exit("WeaselServer 没有退出,放弃")


def start_server():
    # 脱离当前进程树,避免调用方退出时被一起结束
    subprocess.Popen([SERVER], cwd=rb.WEASEL_DIR, close_fds=True,
                     creationflags=subprocess.DETACHED_PROCESS | subprocess.CREATE_NEW_PROCESS_GROUP)


def main():
    sys.stdout.reconfigure(encoding="utf-8")
    stop_server()
    t0 = time.perf_counter()
    try:
        # 只部署不开会话:开会话会去打开用户词库,没必要
        r = rb.Rime(rb.USER_RIME, deploy=True, log_dir=tempfile.gettempdir(), open_session=False)
        # weasel.yaml(候选窗外观)不在 librime 的维护任务里,小狼毫自己的部署器也是单独编译它
        if not r.deploy_config_file(b"weasel.yaml", b"config_version"):
            print("weasel.yaml 编译失败")
        r.finalize()
        print(f"部署完成 {time.perf_counter() - t0:.1f}s")
    finally:
        start_server()  # 无论成败都把输入法服务拉起来


if __name__ == "__main__":
    main()
