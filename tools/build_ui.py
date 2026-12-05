#!/usr/bin/env python3
"""lanlink 编译与发版可视化控制台（所有产出固定写至 D:\\lanlink\\release\\）。"""

import json
import os
import pathlib
import queue
import subprocess
import threading
import time
import tkinter as tk
from tkinter import ttk

REPO = pathlib.Path(__file__).resolve().parent.parent
OUT_DIR = pathlib.Path(r"D:\lanlink\release")
BIN_DIR = pathlib.Path(r"D:\lanlink\bin")


class BuildVisualizer(tk.Tk):
    def __init__(self) -> None:
        super().__init__()
        self.title("lanlink 编译与发版可视化控制台")
        self.geometry("820x560")
        self.q: queue.Queue[tuple[str, object]] = queue.Queue()
        self.running = False
        self.start_ts = 0.0

        top = ttk.Frame(self, padding=10)
        top.pack(fill="x")
        self.btn_start = ttk.Button(top, text="▶ 一键编译并打包 (Windows -> D:\\lanlink)", command=self.start_build)
        self.btn_start.pack(side="left")
        self.lbl_timer = ttk.Label(top, text="耗时: 0.0s")
        self.lbl_timer.pack(side="right")

        mid = ttk.LabelFrame(self, text="当前阶段与编译进度", padding=10)
        mid.pack(fill="x", padx=10, pady=4)
        self.lbl_stage = ttk.Label(mid, text="就绪，点击上方按钮开始编译")
        self.lbl_stage.pack(anchor="w")
        self.prog = ttk.Progressbar(mid, mode="determinate", maximum=100)
        self.prog.pack(fill="x", pady=6)
        self.lbl_crate = ttk.Label(mid, text="当前 Crate: -")
        self.lbl_crate.pack(anchor="w")

        log_frame = ttk.LabelFrame(self, text="实时编译日志", padding=6)
        log_frame.pack(fill="both", expand=True, padx=10, pady=6)
        self.txt = tk.Text(log_frame, bg="#11161E", fg="#E6EDF3", font=("Consolas", 9))
        sb = ttk.Scrollbar(log_frame, command=self.txt.yview)
        self.txt.configure(yscrollcommand=sb.set)
        sb.pack(side="right", fill="y")
        self.txt.pack(fill="both", expand=True)

        self.after(100, self._poll)

    def log(self, line: str) -> None:
        self.txt.insert("end", line + "\n")
        self.txt.see("end")

    def start_build(self) -> None:
        if self.running:
            return
        self.running = True
        self.start_ts = time.time()
        self.btn_start.configure(state="disabled")
        self.prog["value"] = 0
        self.txt.delete("1.0", "end")
        threading.Thread(target=self._worker, daemon=True).start()

    def _worker(self) -> None:
        env = os.environ.copy()
        env["PATH"] = f"D:\\tools\\w64devkit\\w64devkit\\bin;{os.path.expanduser('~')}\\.cargo\\bin;{env.get('PATH', '')}"
        env["CARGO_BUILD_JOBS"] = "2"
        cmd = [
            "cargo",
            "build",
            "--release",
            "-p", "lanlink-server",
            "-p", "lanlink-host",
            "-p", "lanlink-client",
            "-p", "lanlink-gui",
            "--message-format=json-render-diagnostics",
        ]
        self.q.put(("stage", ("正在编译 Windows Release (cargo)...", 10)))
        proc = subprocess.Popen(
            cmd,
            cwd=str(REPO),
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
        compiled = 0
        assert proc.stdout is not None
        for line in proc.stdout:
            line = line.rstrip()
            if line.startswith("{"):
                try:
                    obj = json.loads(line)
                    if obj.get("reason") == "compiler-artifact":
                        name = obj.get("target", {}).get("name", "")
                        compiled += 1
                        pct = min(85, 10 + compiled // 2)
                        self.q.put(("crate", (f"{name} (已完成 {compiled} 个单元)", pct)))
                    elif obj.get("reason") == "compiler-message":
                        rendered = obj.get("message", {}).get("rendered", "")
                        if rendered:
                            self.q.put(("log", rendered))
                except Exception:
                    pass
            elif line:
                self.q.put(("log", line))
        rc = proc.wait()
        if rc != 0:
            self.q.put(("done", f"编译失败 (exit={rc})"))
            return
        self.q.put(("stage", ("正在部署可执行文件至 D:\\lanlink\\bin ...", 92)))
        BIN_DIR.mkdir(parents=True, exist_ok=True)
        OUT_DIR.mkdir(parents=True, exist_ok=True)
        for exe in ["lanlink-server.exe", "lanlink-host.exe", "lanlink-client.exe", "lanlink-gui.exe"]:
            src = REPO / "target" / "release" / exe
            if src.exists():
                (BIN_DIR / exe).write_bytes(src.read_bytes())
                self.q.put(("log", f"已部署: {BIN_DIR / exe}"))
        self.q.put(("done", "编译与部署全部完成（产物位于 D:\\lanlink\\）"))

    def _poll(self) -> None:
        if self.running:
            self.lbl_timer.configure(text=f"耗时: {time.time() - self.start_ts:.1f}s")
        while True:
            try:
                kind, payload = self.q.get_nowait()
            except queue.Empty:
                break
            if kind == "stage":
                text, pct = payload  # type: ignore[misc]
                self.lbl_stage.configure(text=text)
                self.prog["value"] = pct
            elif kind == "crate":
                text, pct = payload  # type: ignore[misc]
                self.lbl_crate.configure(text=f"当前 Crate: {text}")
                self.prog["value"] = pct
            elif kind == "log":
                self.log(str(payload))
            elif kind == "done":
                self.lbl_stage.configure(text=str(payload))
                self.prog["value"] = 100
                self.running = False
                self.btn_start.configure(state="normal")
        self.after(100, self._poll)


if __name__ == "__main__":
    BuildVisualizer().mainloop()
