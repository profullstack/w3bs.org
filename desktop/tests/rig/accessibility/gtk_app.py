"""GTK 3 target: what it receives, it writes to the file given as the first argument."""
import json, sys
import gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk

out = sys.argv[1]
state = {"saved": 0, "name": "", "password": "", "wrap": False, "size": "Small", "volume": 10.0}


def put(**kw):
    state.update(kw)
    json.dump(state, open(out, "w"))


w = Gtk.Window(title="GTK target")
w.set_default_size(420, 320)
box = Gtk.VBox(spacing=6)
name = Gtk.Entry()
name.get_accessible().set_name("Name")
name.connect("changed", lambda e: put(name=e.get_text()))
pw = Gtk.Entry()
pw.set_visibility(False)
pw.get_accessible().set_name("Secret")
pw.set_text("hunter2")
pw.connect("changed", lambda e: put(password=e.get_text()))
wrap = Gtk.CheckButton(label="Wrap lines")
wrap.connect("toggled", lambda b: put(wrap=b.get_active()))
size = Gtk.ComboBoxText()
size.get_accessible().set_name("Size")
[size.append_text(t) for t in ("Small", "Large")]
size.set_active(0)
size.connect("changed", lambda c: put(size=c.get_active_text()))
vol = Gtk.Scale.new_with_range(Gtk.Orientation.HORIZONTAL, 0, 100, 1)
vol.get_accessible().set_name("Volume")
vol.set_value(10)
vol.connect("value-changed", lambda v: put(volume=v.get_value()))
save = Gtk.Button(label="Save")
dead = Gtk.Button(label="Print")
dead.set_sensitive(False)
gone = Gtk.Button(label="Remove me")
gone.connect("clicked", lambda b: box.remove(b))


def ask(_):
    put(saved=state["saved"] + 1)
    d = Gtk.Dialog(title="Saved!", transient_for=w)
    d.add_button("OK", 1)
    d.connect("response", lambda d, _: d.destroy())
    d.show_all()


save.connect("clicked", ask)
bar = Gtk.MenuBar()
item = Gtk.MenuItem(label="File")
menu = Gtk.Menu()
quit_ = Gtk.MenuItem(label="Mark saved")
quit_.connect("activate", lambda _: put(saved=100))
menu.append(quit_)
item.set_submenu(menu)
bar.append(item)
for x in (bar, name, pw, wrap, size, vol, save, dead, gone, Gtk.Label(label="Plain words")):
    box.pack_start(x, False, False, 0)
w.add(box)
w.connect("destroy", Gtk.main_quit)
w.show_all()
put()
Gtk.main()
