"""Exercise every new GTK scenario inside a dedicated Xvfb display."""

import subprocess
import sys
import tempfile
from pathlib import Path

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gtk, GLib
from advanced import cases, run


def check(name, stages):
    with tempfile.TemporaryDirectory() as root:
        out = Path(root) / "result"
        remaining = iter(stages)

        def step():
            app = Gtk.Application.get_default()
            window = next(w for w in app.get_windows() if w.get_title() == name)
            if out.exists():
                app.quit()
                return False
            box = window.get_child()
            if not box.get_sensitive():
                return True
            message, answer = next(remaining)
            child = box.get_first_child().get_next_sibling()
            if isinstance(child, Gtk.DrawingArea):
                x = window.get_width() // 6
                args = [
                    "mousemove",
                    str(
                        x
                        if name == "drag"
                        else x * {"red": 1, "green": 3, "blue": 5}[answer]
                    ),
                    "120",
                ]
                if name == "drag":
                    args += [
                        "mousedown",
                        "1",
                        "mousemove",
                        str(5 * x),
                        "120",
                        "mouseup",
                        "1",
                    ]
                else:
                    args += ["click", "1"]
                subprocess.run(["xdotool", *args], check=True)
            elif isinstance(child, Gtk.Entry):
                child.set_text(answer)
                child.emit("activate")
            else:
                if isinstance(child, Gtk.CheckButton):
                    child.set_active(True)
                else:
                    child.set_selected({"Express": 1, "Review": 2}[answer])
                child.get_next_sibling().emit("clicked")
            return True

        GLib.timeout_add(350, step)
        GLib.timeout_add_seconds(8, lambda: Gtk.Application.get_default().quit())
        run(name, str(out))
        assert out.read_text() == name + ":complete", name


if __name__ == "__main__":
    for group, name, stages in cases:
        if group == "Applications":
            continue
        if len(sys.argv) == 1:
            print(name, flush=True)
            subprocess.run([sys.executable, __file__, name], check=True, timeout=12)
        elif sys.argv[1] == name:
            check(name, stages)
