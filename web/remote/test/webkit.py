"""Run the browser fixture using the system WebKitGTK and a virtual display."""
import ctypes as c
import os
from pathlib import Path
import subprocess
import sys
import tempfile

gtk = c.CDLL("libgtk-3.so.0")
web = c.CDLL("libwebkit2gtk-4.1.so.0")
glib = c.CDLL("libglib-2.0.so.0")
gobj = c.CDLL("libgobject-2.0.so.0")
jsc = c.CDLL("libjavascriptcoregtk-4.1.so.0")
ptr, integer, string = c.c_void_p, c.c_int, c.c_char_p
timeout_fn = c.CFUNCTYPE(integer, ptr)
result_fn = c.CFUNCTYPE(None, ptr, ptr, ptr)


def binding(lib, name, args, result=None):
    f = getattr(lib, name)
    f.argtypes, f.restype = args, result
    return f


window_new = binding(gtk, "gtk_window_new", [integer], ptr)
add = binding(gtk, "gtk_container_add", [ptr, ptr])
show = binding(gtk, "gtk_widget_show_all", [ptr])
init = binding(gtk, "gtk_init", [ptr, ptr])
main = binding(gtk, "gtk_main", [])
quit_main = binding(gtk, "gtk_main_quit", [])
view_new = binding(web, "webkit_web_view_new", [], ptr)
load = binding(web, "webkit_web_view_load_uri", [ptr, string])
evaluate = binding(web, "webkit_web_view_evaluate_javascript", [ptr, string, c.c_ssize_t, string, string, ptr, result_fn, ptr])
finish = binding(web, "webkit_web_view_evaluate_javascript_finish", [ptr, ptr, ptr], ptr)
as_string = binding(jsc, "jsc_value_to_string", [ptr], ptr)
unref = binding(gobj, "g_object_unref", [ptr])
free = binding(glib, "g_free", [ptr])
timeout = binding(glib, "g_timeout_add", [c.c_uint, timeout_fn, ptr], c.c_uint)


def run(url):
    init(None, None)
    view = view_new()
    window = window_new(0)
    add(window, view)
    show(window)
    result = False

    @result_fn
    def inspect(source, task, _):
        nonlocal result
        value = finish(source, task, None)
        if not value:
            return
        chars = as_string(value)
        text = c.string_at(chars) if chars else b""
        free(chars)
        unref(value)
        if text in {b"pass", b"fail"}:
            result = text == b"pass"
            quit_main()

    @timeout_fn
    def poll(_):
        evaluate(view, b'document.documentElement.dataset.result || ""', -1, None, None, None, inspect, None)
        return 1

    @timeout_fn
    def expired(_):
        quit_main()
        return 0

    load(view, url.encode())
    timeout(200, poll, None)
    timeout(25000, expired, None)
    main()
    return result


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as temporary:
        os.environ["XDG_CACHE_HOME"] = str(Path(temporary) / "cache")
        os.environ["XDG_DATA_HOME"] = str(Path(temporary) / "data")
        os.environ["WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS"] = "1"  # Outer offline test namespace.
        with subprocess.Popen(["Xvfb", "-displayfd", "1", "-nolisten", "unix", "-nolisten", "local",
                               "-listen", "tcp", "-nolock", "-ac", "-screen", "0", "800x600x24"],
                              stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True) as display:
            try:
                os.environ["DISPLAY"] = "127.0.0.1:" + display.stdout.readline().strip()
                sys.exit(0 if run(sys.argv[1]) else "WebKit fixture failed")
            finally:
                display.terminate()
