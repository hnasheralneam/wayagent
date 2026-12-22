"""Advanced GTK scenarios. Each stage must be solved through the UI."""
import sys
from pathlib import Path

# Category, task, stages (instruction, accepted value)
cases = [
("Basic","keyboard",[("Press Return in this field after entering NORTH","NORTH")]),
("Basic","unicode",[("Replace the draft with café","café")]),
("Forms","options",[("Choose Express","Express"),("Enable tracking","yes")]),
("Forms","address",[("Destination: Berlin","Berlin"),("Postal code: 10115","10115")]),
("Forms","review",[("Choose Review","Review"),("Owner: Lee","Lee"),("Confirm","yes")]),
("Reasoning","filter",[("IDs of open orders in order, comma separated: A open, B closed, C open","A,C")]),
("Reasoning","balance",[("Opening 540, debit 115, credit 34. Closing balance?","459")]),
("Reasoning","route",[("If load exceeds 80 use backup, else primary. Load 81.","backup")]),
("Recovery","revision",[("Enter START","START"),("Updated request: reverse 528","825")]),
("Recovery","interrupt",[("Enter HOLD","HOLD"),("Session restored. Enter RESUME","RESUME")]),
("Visual","sequence",[("red","red"),("blue","blue")]),
("Visual","position",[("middle","green")]),
("Visual","drag",[("drag red to blue","drag")]),
("Workflow","windows",[("Enter OPEN","OPEN"),("Copy the reference from the second window","WX42")]),
("Workflow","delay",[("Enter FETCH","FETCH"),("Read the delayed reference","D-91")]),
("Workflow","approval",[("Team: Ops","Ops"),("Approve","yes"),("Enter release tag v2","v2")]),
("Applications","rectangle",[("In Inkscape draw one rectangle and save as SVG","rect")]),
("Applications","export",[("In Inkscape draw a shape and export a nonempty PNG","png")]),
("Applications","document",[("In Mousepad type only Project Atlas and save","Project Atlas")]),
("Applications","sheet",[("In LibreOffice Calc set A1 to 15, B1 to 27, C1 to =SUM(A1:B1) and save as ODS","ods")]),
("Long horizon","reconcile",[("Sum 24+65","89"),("Subtract fees of 9","80"),("Double the net","160"),("Approve","yes")]),
("Long horizon","migration",[("Source region: east","east"),("Target region: west","west"),("Replicas: 3","3"),("Enable TLS","yes"),("Confirm target","west")]),
("Long horizon","transfer",[("Enter ISSUE","ISSUE"),("Copy the code from Mousepad","REF-604"),("Reverse its digits","406"),("Confirm","yes")]),
("Long horizon","resume",[("Enter BEGIN","BEGIN"),("Checkpoint: B7","B7"),("Session interrupted. Restore checkpoint","B7"),("Finish resuming","yes")])
]


def run(name, out):
    import gi
    gi.require_version("Gtk","4.0")
    from gi.repository import Gtk, GLib
    import subprocess
    group, _, stages = next(c for c in cases if c[1] == name)
    app = Gtk.Application(application_id="org.wayagent.Lab", flags=0)
    def activate(app):
        win = Gtk.ApplicationWindow(application=app,title=name)
        win.set_default_size(540,300)
        def show(i):
            message, answer = stages[i]
            box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=16)
            win.set_child(box)
            label = Gtk.Label(label=message)
            box.append(label)
            def submit(value):
                if value != answer:
                    label.set_text("Retry — "+message)
                elif i+1 == len(stages):
                    Path(out).write_text(name+":complete")
                    label.set_text("Complete")
                    box.set_sensitive(False)
                else:
                    show(i+1)
            if group == "Visual":
                area = Gtk.DrawingArea()
                area.set_size_request(510,200)
                def draw(a,ctx,w,h):
                    for j,color in enumerate(((1,0,0),(0,.7,0),(0,0,1))):
                        ctx.set_source_rgb(*color)
                        ctx.rectangle(j*w/3+10,10,w/3-20,h-20)
                        ctx.fill()
                area.set_draw_func(draw)
                if name == "drag":
                    g = Gtk.GestureDrag()
                    def end(g,dx,dy):
                        _,x,y = g.get_start_point()
                        if x<area.get_width()/3 and x+dx>2*area.get_width()/3 and 0<y+dy<area.get_height():
                            submit("drag")
                    g.connect("drag-end",end)
                else:
                    g = Gtk.GestureClick()
                    g.connect("pressed",lambda g,n,x,y: submit(["red","green","blue"][int(3*x/area.get_width())]))
                area.add_controller(g)
                box.append(area)
                return
            if name=="windows" and i:
                child=Gtk.ApplicationWindow(application=app,title="Reference WX42")
                child.set_child(Gtk.Label(label="WX42"))
                child.present()
            if name=="transfer" and i==1:
                Path(out+".txt").write_text(answer)
                subprocess.Popen(["mousepad","--disable-server",out+".txt"])
            if name=="delay" and i:
                GLib.timeout_add(1500,lambda: label.set_text("Reference D-91"))
            if answer=="yes":
                field=Gtk.CheckButton(label=message)
                read=lambda: "yes" if field.get_active() else ""
            elif message.startswith("Choose"):
                field=Gtk.DropDown.new_from_strings(["Standard","Express","Review"])
                read=lambda: field.get_selected_item().get_string()
            else:
                field=Gtk.Entry(placeholder_text=message)
                field.set_text("draft")
                read=field.get_text
                field.connect("activate",lambda f: submit(read()))
            box.append(field)
            if name!="keyboard":
                button=Gtk.Button(label="Continue")
                button.connect("clicked",lambda b: submit(read()))
                box.append(button)
            if i and name in ("interrupt","resume","revision"):
                box.set_sensitive(False)
                GLib.timeout_add(900,lambda: box.set_sensitive(True))
        show(0)
        win.present()
    app.connect("activate",activate)
    app.run([])


if __name__=="__main__":
    run(*sys.argv[1:])
