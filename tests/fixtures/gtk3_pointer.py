"""A window that reports drops, wheel notches and typed text in its labels."""
import gi

gi.require_version("Gdk", "3.0")
gi.require_version("Gtk", "3.0")
from gi.repository import Gdk, Gtk

window = Gtk.Window(title="Pointer", default_width=600, default_height=400)
fixed = Gtk.Fixed()
window.add(fixed)

target_entry = [Gtk.TargetEntry.new("text/plain", 0, 0)]
source = Gtk.EventBox(width_request=100, height_request=60)
source.add(Gtk.Label(label="Card"))
source.drag_source_set(Gdk.ModifierType.BUTTON1_MASK, target_entry, Gdk.DragAction.COPY)
source.connect("drag-data-get", lambda w, c, data, i, t: data.set_text("card", -1))
target = Gtk.EventBox(width_request=100, height_request=60)
target.add(Gtk.Label(label="Tray"))
target.drag_dest_set(Gtk.DestDefaults.ALL, target_entry, Gdk.DragAction.COPY)
dropped = Gtk.Label(label="Dropped: nothing")
target.connect("drag-data-received", lambda w, c, x, y, data, i, t: dropped.set_text("Dropped: " + data.get_text()))

notches = [0]
scrolled = Gtk.Label(label="Scrolled: 0")
wheel = Gtk.EventBox(width_request=200, height_request=60)
wheel.add(Gtk.Label(label="Wheel"))
wheel.add_events(Gdk.EventMask.SCROLL_MASK)


def on_scroll(_widget, event):
    notches[0] += {Gdk.ScrollDirection.DOWN: 1, Gdk.ScrollDirection.UP: -1}.get(event.direction, 0)
    scrolled.set_text(f"Scrolled: {notches[0]}")


wheel.connect("scroll-event", on_scroll)

files = Gtk.ListStore(str)
for name in ("first.txt", "second.txt"):
    files.append([name])
listing = Gtk.TreeView(model=files, width_request=200)
listing.append_column(Gtk.TreeViewColumn("Name", Gtk.CellRendererText(), text=0))
listing.get_selection().connect(
    "changed", lambda sel: sel.get_selected()[1] and dropped.set_text("Selected: " + files[sel.get_selected()[1]][0])
)

# Opens a field some time after the shortcut, as browsers do with their address bar.
entry = Gtk.Entry()
entry.get_accessible().set_name("Address")


def on_key(_widget, event):
    if event.keyval == Gdk.KEY_l and event.state & Gdk.ModifierType.CONTROL_MASK:
        from gi.repository import GLib

        GLib.timeout_add(150, entry.grab_focus)
        return True


window.connect("key-press-event", on_key)
other = Gtk.Button(label="Other")
other.connect("button-press-event", lambda w, e: dropped.set_text(f"Pressed: button {e.button}"))
for widget, x, y in (
    (source, 20, 20),
    (target, 400, 20),
    (dropped, 20, 120),
    (wheel, 20, 160),
    (scrolled, 20, 240),
    (other, 20, 280),
    (listing, 300, 160),
    (entry, 20, 330),
):
    fixed.put(widget, x, y)
window.connect("destroy", Gtk.main_quit)
window.show_all()
other.grab_focus()
Gtk.main()
