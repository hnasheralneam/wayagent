"""GTK3 window whose controls open a dialog that blocks until it is closed."""
import gi

gi.require_version("Gdk", "3.0")
gi.require_version("Gtk", "3.0")
from gi.repository import Gdk, Gtk  # noqa: E402


def blocking(title):
    def show(_widget):
        dialog = Gtk.MessageDialog(transient_for=win, modal=True, buttons=Gtk.ButtonsType.OK, text=title)
        dialog.set_title(title)
        dialog.run()
        dialog.destroy()

    return show


win = Gtk.Window(title="gtk3-dialogs")
accels = Gtk.AccelGroup()
win.add_accel_group(accels)
menu = Gtk.Menu()
for name, key in (("Shortcut Item", "e"), ("Plain Item", None)):
    item = Gtk.MenuItem(label=name)
    item.connect("activate", blocking("From " + name))
    if key:
        item.add_accelerator(
            "activate", accels, ord(key), Gdk.ModifierType.CONTROL_MASK, Gtk.AccelFlags.VISIBLE
        )
    menu.append(item)
top = Gtk.MenuItem(label="Actions")
top.set_submenu(menu)
bar = Gtk.MenuBar()
bar.append(top)
button = Gtk.Button(label="Blocking Button")
button.connect("clicked", blocking("From Button"))
box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
box.pack_start(bar, False, False, 0)
box.pack_start(button, False, False, 60)
win.add(box)
win.connect("destroy", Gtk.main_quit)
win.show_all()
Gtk.main()
