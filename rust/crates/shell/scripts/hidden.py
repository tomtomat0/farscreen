"""Runs another script of this folder on a desktop of its own, where its windows neither show nor take
the keyboard from the user. Windows only.

  python hidden.py <script.py> [its arguments]
"""
import ctypes
import os
import sys
import tempfile
from ctypes import wintypes

user32 = ctypes.WinDLL("user32", use_last_error=True)
kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
user32.CreateDesktopW.restype = wintypes.HANDLE


class StartupInfo(ctypes.Structure):
    _fields_ = [("cb", wintypes.DWORD), ("reserved", wintypes.LPWSTR), ("desktop", wintypes.LPWSTR), ("title", wintypes.LPWSTR),
                *((name, wintypes.DWORD) for name in ("x", "y", "width", "height", "columns", "rows", "fill", "flags")),
                ("show", wintypes.WORD), ("size2", wintypes.WORD), ("reserved2", ctypes.c_void_p),
                ("stdin", wintypes.HANDLE), ("stdout", wintypes.HANDLE), ("stderr", wintypes.HANDLE)]


class ProcessInfo(ctypes.Structure):
    _fields_ = [("process", wintypes.HANDLE), ("thread", wintypes.HANDLE), ("pid", wintypes.DWORD), ("tid", wintypes.DWORD)]


def main():
    name = f"farscreen-{os.getpid()}"
    desktop = user32.CreateDesktopW(name, None, None, 0, 0x10000000, None)  # GENERIC_ALL
    if not desktop:
        raise ctypes.WinError(ctypes.get_last_error())
    script = os.path.join(os.path.dirname(os.path.abspath(__file__)), sys.argv[1])
    handle, out = tempfile.mkstemp(prefix="farscreen-hidden-")
    os.close(handle)
    arguments = " ".join(f'"{a}"' for a in (sys.executable, script, *sys.argv[2:]))
    command = ctypes.create_unicode_buffer(f'cmd /c "{arguments} > "{out}" 2>&1"')
    start, made, code = StartupInfo(desktop=name), ProcessInfo(), wintypes.DWORD()
    start.cb = ctypes.sizeof(start)
    try:
        # CREATE_NO_WINDOW
        if not kernel32.CreateProcessW(None, command, None, None, False, 0x08000000, None, None, ctypes.byref(start), ctypes.byref(made)):
            raise ctypes.WinError(ctypes.get_last_error())
        kernel32.WaitForSingleObject(wintypes.HANDLE(made.process), 0xFFFFFFFF)
        kernel32.GetExitCodeProcess(wintypes.HANDLE(made.process), ctypes.byref(code))
        with open(out, encoding="utf-8", errors="replace") as text:
            print(text.read(), end="")
    finally:
        os.remove(out)
    sys.exit(code.value)


if __name__ == "__main__":
    main()
