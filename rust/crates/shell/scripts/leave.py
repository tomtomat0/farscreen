"""Ends the tray example in every way another program can, and checks that nothing stays behind.

  python hidden.py leave.py <tray.exe> [--dist <folder>]

Without hidden.py it shows the windows of the example and takes the keyboard for a moment. Only processes started here are touched. Windows only.
"""
import argparse
import ctypes
import os
import shutil
import subprocess
import sys
import tempfile
import time
from ctypes import wintypes

from measure import Example, browsers_of

user32 = ctypes.WinDLL("user32", use_last_error=True)
kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
rstrtmgr = ctypes.WinDLL("rstrtmgr")
kernel32.OpenProcess.restype = wintypes.HANDLE
user32.SendMessageTimeoutW.argtypes = [
    wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM, wintypes.UINT, wintypes.UINT,
    ctypes.POINTER(ctypes.c_size_t)]

WM_CLOSE, WM_QUERYENDSESSION, WM_ENDSESSION, WM_SYSCOMMAND, SC_CLOSE = 0x10, 0x11, 0x16, 0x112, 0xF060
SC_SIZE, SC_MOVE, GUI_INMOVESIZE = 0xF000, 0xF010, 2
# The first one is ours, see inner.rs.
WM_TRAY, WM_CONTEXTMENU = 0x8002, 0x7B


class UniqueProcess(ctypes.Structure):
    _fields_ = [("pid", wintypes.DWORD), ("started", wintypes.FILETIME)]


class ThreadInfo(ctypes.Structure):
    _fields_ = [("cb", wintypes.DWORD), ("flags", wintypes.DWORD), ("windows", wintypes.HWND * 6), ("caret", wintypes.RECT)]


def windows(pid, kind):
    found = []

    def look(hwnd, _):
        owner, name = wintypes.DWORD(), ctypes.create_unicode_buffer(256)
        user32.GetWindowThreadProcessId(hwnd, ctypes.byref(owner))
        user32.GetClassNameW(hwnd, name, 256)
        if owner.value == pid and name.value.endswith("." + kind):
            found.append(hwnd)
        return True

    user32.EnumWindows(ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)(look), 0)
    return found


def send(hwnd, message, wparam, lparam=0):
    result = ctypes.c_size_t()
    if not user32.SendMessageTimeoutW(hwnd, message, wparam, lparam, 2, 5000, ctypes.byref(result)):
        raise RuntimeError("the window did not answer")
    return result.value


def taskkill(app):
    subprocess.run(["taskkill", "/PID", str(app.process.pid)], capture_output=True, check=True)


def restart_manager(app):
    """What installers use to close programs whose files they replace."""
    who, unused = UniqueProcess(app.process.pid), [wintypes.FILETIME() for _ in range(3)]
    process = kernel32.OpenProcess(0x1000, False, who.pid)
    kernel32.GetProcessTimes(wintypes.HANDLE(process), ctypes.byref(who.started), *map(ctypes.byref, unused))
    kernel32.CloseHandle(wintypes.HANDLE(process))
    session, key = wintypes.DWORD(), ctypes.create_unicode_buffer(64)
    assert rstrtmgr.RmStartSession(ctypes.byref(session), 0, key) == 0
    try:
        assert rstrtmgr.RmRegisterResources(session, 0, None, 1, ctypes.byref(who), 0, None) == 0
        status = rstrtmgr.RmShutdown(session, 0, None)
        assert status == 0, f"RmShutdown: {status}"
    finally:
        rstrtmgr.RmEndSession(session)


def close_windows(app):
    """Like the restart manager, which goes on closing windows while the program is already ending."""
    everything = [w for kind in ("window", "control") for w in windows(app.process.pid, kind)]
    for _ in range(20):
        for hwnd in everything:
            user32.PostMessageW(hwnd, WM_CLOSE, 0, 0)
        time.sleep(0.005)


def sign_out(app):
    control, = windows(app.process.pid, "control")
    assert send(control, WM_QUERYENDSESSION, 0) == 1
    send(control, WM_ENDSESSION, 1)


def ask(app):
    app.process.stdin.write("quit\n")
    app.process.stdin.flush()


def panel(app):
    app.step("show")
    app.step("wait painted")


def lingering(app):
    """The panel is hidden, its page is kept for a while."""
    panel(app)
    app.step("hide")


def settings(app):
    app.step("settings")
    app.step("wait painted")


def menu(app):
    """The tray menu is open. taskkill only asks the menu then, which ignores it, so that is not tried."""
    time.sleep(0.3)
    control, = windows(app.process.pid, "control")
    user32.PostMessageW(control, WM_TRAY, 200 << 16 | 200, WM_CONTEXTMENU)
    time.sleep(0.5)


def dragged(command):
    """The settings window is being moved or resized, here with the keyboard."""
    def state(app):
        settings(app)
        hwnd, = (w for w in windows(app.process.pid, "window") if user32.IsWindowVisible(w))
        user32.PostMessageW(hwnd, WM_SYSCOMMAND, command, 0)
        info = ThreadInfo(ctypes.sizeof(ThreadInfo))
        for _ in range(50):
            time.sleep(0.02)
            user32.GetGUIThreadInfo(user32.GetWindowThreadProcessId(hwnd, None), ctypes.byref(info))
            if info.flags & GUI_INMOVESIZE:
                return
        raise RuntimeError("Windows did not start to move the window")
    state.__name__ = "moving" if command == SC_MOVE else "resizing"
    return state


def closed_by_user(app):
    """Alt+F4 closes the window and not the program."""
    panel(app)
    hwnd, = windows(app.process.pid, "window")
    send(hwnd, WM_SYSCOMMAND, SC_CLOSE)
    app.step("wait hidden")
    settings(app)
    hwnd, = (w for w in windows(app.process.pid, "window") if user32.IsWindowVisible(w))
    send(hwnd, WM_SYSCOMMAND, SC_CLOSE)
    time.sleep(0.5)
    assert app.process.poll() is None, "closing a window ended the program"


def starting(delay):
    def state(app):
        app.step("show")
        time.sleep(delay)
    state.__name__ = f"browser starting, after {delay * 1000:.0f} ms"
    return state


def tray_only(_):
    time.sleep(0.3)


def check(exe, args, data, state, leave):
    app = Example(exe, args)
    problem = ""
    try:
        state(app)
        begin = time.time()
        leave(app)
        app.process.wait(10)
        took = time.time() - begin
        if app.process.returncode != 0 or "ended" not in app.log[-1:]:
            problem = f"exit code {app.process.returncode}, last line {app.log[-1:]}"
        if leave in (sign_out, restart_manager) and app.log.count("event EndSession") != 1:
            problem = "end_session was not called once"
    except (AssertionError, RuntimeError, subprocess.SubprocessError) as e:
        took, problem = 0, f"{type(e).__name__}: {e}"
    finally:
        if app.process.poll() is None:
            app.process.kill()
            app.process.wait()
    # A browser that ends by itself needs a moment; a suspended one never ends.
    for _ in range(10):
        left = browsers_of(data)
        if not left:
            break
        time.sleep(0.5)
    else:
        problem += f" browser processes left: {sorted(left)}"
        for pid in left:
            subprocess.run(["taskkill", "/F", "/PID", str(pid)], capture_output=True)
    print(f"{'FAILED' if problem else 'ok':6} {leave.__name__:15} {state.__name__:32} {took:5.2f} s  {problem}", flush=True)
    return not problem


def main():
    p = argparse.ArgumentParser()
    p.add_argument("exe")
    p.add_argument("--dist")
    a = p.parse_args()
    data = tempfile.mkdtemp(prefix="farscreen-leave-")
    args = ["--data", data, *(["--dist", a.dist] if a.dist else [])]
    early = [starting(ms / 1000) for ms in (0, 0, 0, 20, 50, 100, 200, 300)]
    states = [tray_only, panel, lingering, settings, dragged(SC_MOVE), dragged(SC_SIZE), *early]
    runs = [(state, leave) for leave in (taskkill, restart_manager, close_windows, sign_out, ask) for state in states]
    runs += [(menu, restart_manager), (menu, ask), (closed_by_user, ask)]
    try:
        # No short cut: every case runs, also after a failure.
        failed = [run for run in runs if not check(os.path.abspath(a.exe), args, data, *run)]
    finally:
        shutil.rmtree(data, ignore_errors=True)
    sys.exit(f"{len(failed)} of {len(runs)} failed" if failed else None)


if __name__ == "__main__":
    main()
