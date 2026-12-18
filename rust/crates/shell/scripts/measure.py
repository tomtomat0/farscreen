"""Drives the tray example and measures it. Windows only; nothing but the standard library.

  python measure.py <tray.exe> [--dist <folder>] [--data <folder>] [--linger <ms>] [--cycles <n>]
                    [--settle <s>] [--switches <text>]

Memory is the private working set (Win32_PerfRawData_PerfProc_Process.WorkingSetPrivate) summed over
the program and all its descendants, as it was measured for the Electron version.
"""
import argparse
import json
import re
import subprocess
import sys
import threading
import queue
import time

QUERY = (
    "Get-CimInstance Win32_PerfRawData_PerfProc_Process | "
    "Select-Object Name,IDProcess,CreatingProcessID,WorkingSetPrivate,ThreadCount | ConvertTo-Json -Compress"
)


def tree(root):
    out = subprocess.run(["powershell", "-NoProfile", "-Command", QUERY], capture_output=True, text=True, check=True).stdout
    rows = {r["IDProcess"]: r for r in json.loads(out) if r["IDProcess"]}
    found, todo = {}, [root]
    while todo:
        pid = todo.pop()
        if pid in found or pid not in rows:
            continue
        found[pid] = rows[pid]
        todo += [p for p, r in rows.items() if r["CreatingProcessID"] == pid]
    return list(found.values())


def memory(root):
    rows = tree(root)
    mb = lambda r: r["WorkingSetPrivate"] / 1048576
    browser = [r for r in rows if r["Name"].startswith("msedgewebview2")]
    own = next((mb(r) for r in rows if r["IDProcess"] == root), 0)
    return {"total": round(sum(map(mb, rows)), 1), "own": round(own, 1), "browsers": len(browser)}


class Example:
    def __init__(self, exe, args):
        self.process = subprocess.Popen(
            [exe, "--stdin", *args], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=sys.stderr, text=True, encoding="utf-8")
        self.lines = queue.Queue()
        self.log = []
        threading.Thread(target=self._read, daemon=True).start()
        self.until("ready ")

    def _read(self):
        for line in self.process.stdout:
            self.log.append(line.rstrip())
            self.lines.put(line.rstrip())
        self.lines.put(None)

    def until(self, start, timeout=100):
        seen, end = [], time.time() + timeout
        while True:
            line = self.lines.get(timeout=max(0.1, end - time.time()))
            if line is None:
                raise RuntimeError("the example ended")
            seen.append(line)
            if line.startswith(start):
                return seen

    def step(self, text):
        self.process.stdin.write(text + "\n")
        self.process.stdin.flush()
        return self.until("done " + text)

    def quit(self):
        self.process.stdin.write("quit\n")
        self.process.stdin.flush()
        self.process.wait(15)


def duration(lines, event):
    text = next((l for l in lines if l.startswith("event " + event)), "")
    m = re.search(r"after: ([\d.]+)(s|ms|µs)", text)
    return None if not m else round(float(m[1]) * {"s": 1000, "ms": 1, "µs": 0.001}[m[2]])


def main():
    p = argparse.ArgumentParser()
    p.add_argument("exe")
    p.add_argument("--dist")
    p.add_argument("--data")
    p.add_argument("--switches")
    p.add_argument("--linger", type=int, default=3000)
    p.add_argument("--cycles", type=int, default=3)
    p.add_argument("--settle", type=float, default=4)
    a = p.parse_args()
    args = ["--linger", str(a.linger)]
    for name in ("dist", "data", "switches"):
        if getattr(a, name):
            args += ["--" + name, getattr(a, name)]
    app = Example(a.exe, args)
    pid = app.process.pid
    try:
        time.sleep(a.settle)
        print("tray only  ", memory(pid), flush=True)
        for n in range(a.cycles):
            app.step("show")
            cold = duration(app.step("wait painted"), "Painted")
            time.sleep(a.settle)
            opened = memory(pid)
            app.step("hide")
            time.sleep(0.5)
            app.step("show")
            warm = duration(app.step("wait painted"), "Painted")
            app.step("hide")
            gone = duration(app.step("wait gone"), "BrowserGone")
            time.sleep(a.settle)
            print(f"cycle {n + 1:2}  cold {cold} ms, warm {warm} ms, browser gone {gone} ms after closing;",
                  "open", opened, "after", memory(pid), flush=True)
    finally:
        app.quit()


if __name__ == "__main__":
    main()
