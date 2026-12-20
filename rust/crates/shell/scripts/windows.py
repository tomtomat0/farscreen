"""Checks of the tray example that need real pages. Windows only.

  python hidden.py windows.py <tray.exe> [--dist <folder>]

Sends messages to windows started here, as Explorer would; it shows no notification.
"""
import argparse
import json
import os
import random
import shutil
import sys
import tempfile
import time

from leave import SC_CLOSE, WM_SYSCOMMAND, WM_TRAY, send, user32, windows
from measure import Example, browsers_of

NIN_SELECT, NIN_BALLOONUSERCLICK = 0x400, 0x405
SECTION = "document.querySelector('nav button[aria-current]')?.textContent"


def evaluate(app, window, expression):
    lines = app.step(f"devtools {window} Runtime.evaluate " + json.dumps({"expression": expression}))
    result = next(l for l in lines if l.startswith("result "))
    return json.loads(result[len("result "):])["result"].get("value")


def sections(app):
    """A section asked for at any time while the settings load is shown."""
    wrong = []
    for delay in (0, 0.1, 0.2, 0.25, 0.3, 0.32, 0.35, 0.4, 0.5, 1.5):
        app.step("settings")
        time.sleep(delay)
        app.step("settings remote")
        time.sleep(1.8)
        shown = evaluate(app, "settings", SECTION)
        if (shown or "").strip() != "Phone remote":
            wrong.append((delay, shown))
        hwnd, = (w for w in windows(app.process.pid, "window") if user32.IsWindowVisible(w))
        send(hwnd, WM_SYSCOMMAND, SC_CLOSE)
        app.step("wait gone")
    return wrong


def balloon_click(app):
    """Opens the panel, and leaves it open when it is open already."""
    control, = windows(app.process.pid, "control")
    wrong = []
    for already in (False, True):
        user32.PostMessageW(control, WM_TRAY, 0, NIN_BALLOONUSERCLICK)
        if not already:
            app.step("wait painted")
        time.sleep(0.3)
        if "visible true" not in app.step("visible"):
            wrong.append(already)
    app.step("hide")
    return wrong


def clicks_while_closing(app, rounds=100):
    """Clicks that arrive inside other calls, around the moment the hidden panel is closed."""
    control, = windows(app.process.pid, "control")
    wrong = []
    for i in range(rounds):
        time.sleep(0.085 + random.random() * 0.05)
        for _ in range(1 + (i % 3 == 0)):
            user32.SendNotifyMessageW(control, WM_TRAY, 0, NIN_SELECT)
            time.sleep(random.random() * 0.02)
        time.sleep(0.6)
        said = "visible true" in app.step("visible")
        real = any(user32.IsWindowVisible(w) for w in windows(app.process.pid, "window"))
        events = [l.endswith("(true)") for l in app.log if "PanelVisible" in l]
        if not said == real == events[-1]:
            wrong.append((i, said, real, events[-1]))
        app.step("hide")
    if any(a == b for a, b in zip(events, events[1:])):
        wrong.append("an event came twice in a row")
    return wrong


def main():
    p = argparse.ArgumentParser()
    p.add_argument("exe")
    p.add_argument("--dist")
    a = p.parse_args()
    failed = 0
    for check, linger in ((sections, 60000), (balloon_click, 100), (clicks_while_closing, 100)):
        data = tempfile.mkdtemp(prefix="farscreen-windows-")
        app = Example(os.path.abspath(a.exe), ["--data", data, "--linger", str(linger), *(["--dist", a.dist] if a.dist else [])])
        try:
            wrong = check(app)
            app.quit()
            time.sleep(1)
            left = browsers_of(data)
        finally:
            if app.process.poll() is None:
                app.process.kill()
            shutil.rmtree(data, ignore_errors=True)
        failed += bool(wrong or left)
        print(f"{'FAILED' if wrong or left else 'ok':6} {check.__name__:22} {wrong or ''} {left or ''}", flush=True)
    sys.exit(failed)


if __name__ == "__main__":
    main()
