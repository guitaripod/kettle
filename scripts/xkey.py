"""Sends key presses to an X display through XTest, for driving headless UI tests."""
import ctypes
import os
import sys
import time

x11 = ctypes.cdll.LoadLibrary("libX11.so.6")
xtst = ctypes.cdll.LoadLibrary("libXtst.so.6")
x11.XOpenDisplay.restype = ctypes.c_void_p
x11.XStringToKeysym.restype = ctypes.c_ulong
x11.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
xtst.XTestFakeKeyEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]
x11.XFlush.argtypes = [ctypes.c_void_p]
x11.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
x11.XDefaultRootWindow.restype = ctypes.c_ulong
x11.XQueryTree.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.POINTER(ctypes.c_ulong), ctypes.POINTER(ctypes.c_ulong), ctypes.POINTER(ctypes.POINTER(ctypes.c_ulong)), ctypes.POINTER(ctypes.c_uint)]
x11.XSetInputFocus.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_ulong]
xtst.XTestFakeMotionEvent.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_ulong]
xtst.XTestFakeButtonEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]

SHIFTED = {" ": "space", "/": "slash", "-": "minus", ".": "period", ":": "colon"}


def code(display, name):
    return x11.XKeysymToKeycode(display, x11.XStringToKeysym(name.encode()))


def press(display, combo):
    keys = [{"ctrl": "Control_L", "shift": "Shift_L", "alt": "Alt_L"}.get(k, k) for k in combo.split("+")]
    for k in keys:
        xtst.XTestFakeKeyEvent(display, code(display, k), 1, 0)
    for k in reversed(keys):
        xtst.XTestFakeKeyEvent(display, code(display, k), 0, 0)
    x11.XFlush(display)
    time.sleep(0.05)


def focus_top_window(display):
    """Without a window manager nobody gives the app keyboard focus, so take it to the topmost window."""
    root = x11.XDefaultRootWindow(display)
    r, p, n = ctypes.c_ulong(), ctypes.c_ulong(), ctypes.c_uint()
    children = ctypes.POINTER(ctypes.c_ulong)()
    x11.XQueryTree(display, root, ctypes.byref(r), ctypes.byref(p), ctypes.byref(children), ctypes.byref(n))
    if n.value:
        x11.XSetInputFocus(display, children[n.value - 1], 2, 0)
        x11.XFlush(display)


def click(display, spec, count=1):
    x, y = (int(v) for v in spec.split(","))
    xtst.XTestFakeMotionEvent(display, -1, x, y, 0)
    x11.XFlush(display)
    time.sleep(0.1)
    for _ in range(count):
        xtst.XTestFakeButtonEvent(display, 1, 1, 0)
        xtst.XTestFakeButtonEvent(display, 1, 0, 0)
        x11.XFlush(display)
        time.sleep(0.08)


def main():
    display = x11.XOpenDisplay(sys.argv[1].encode())
    if not display:
        sys.exit("cannot open display")
    if not os.environ.get("XKEY_NO_FOCUS"):
        focus_top_window(display)
    for arg in sys.argv[2:]:
        if arg.startswith("click:"):
            click(display, arg[6:])
        elif arg.startswith("dclick:"):
            click(display, arg[7:], 2)
        elif arg.startswith("wheel:"):
            count, button = int(arg[6:]), 5
            if count < 0:
                count, button = -count, 4
            for _ in range(count):
                xtst.XTestFakeButtonEvent(display, button, 1, 0)
                xtst.XTestFakeButtonEvent(display, button, 0, 0)
                x11.XFlush(display)
                time.sleep(0.016)
        elif arg.startswith("move:"):
            x, y = (int(v) for v in arg[5:].split(","))
            xtst.XTestFakeMotionEvent(display, -1, x, y, 0)
            x11.XFlush(display)
        elif arg.startswith("wait:"):
            time.sleep(float(arg[5:]))
        elif arg.startswith("type:"):
            for ch in arg[5:]:
                press(display, SHIFTED.get(ch, ch))
        else:
            press(display, arg)
        time.sleep(0.25)


main()
