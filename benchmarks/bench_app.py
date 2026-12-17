#!/usr/bin/env python3
"""Multi-mode GTK4 benchmark application for wayagent evaluation (T3, T4, T5)."""
import argparse
import json
import os
import sys

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gio, GLib, Gtk


def run_form_mode(app: Gtk.Application):
    win = Gtk.ApplicationWindow(application=app, title="WayAgent Form Benchmark")
    win.set_default_size(800, 600)

    notebook = Gtk.Notebook()

    # Tab 1: Overview
    overview = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=12)
    overview.set_margin_top(24)
    overview.set_margin_start(24)
    overview.append(Gtk.Label(label="Welcome to WayAgent Form Benchmark."))
    overview.append(Gtk.Label(label="Switch to the Config tab to configure and export."))
    notebook.append_page(overview, Gtk.Label(label="Overview"))

    # Tab 2: Config
    cfg = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=12)
    cfg.set_margin_top(24)
    cfg.set_margin_start(24)
    cfg.set_margin_end(24)

    strict_cb = Gtk.CheckButton(label="Strict Mode")
    cfg.append(strict_cb)

    prio_box = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=8)
    prio_box.append(Gtk.Label(label="Priority:"))
    rb_low = Gtk.CheckButton(label="Low")
    rb_med = Gtk.CheckButton(label="Medium")
    rb_high = Gtk.CheckButton(label="High")
    rb_med.set_group(rb_low)
    rb_high.set_group(rb_low)
    rb_low.set_active(True)
    for rb in (rb_low, rb_med, rb_high):
        prio_box.append(rb)
    cfg.append(prio_box)

    token_entry = Gtk.Entry()
    token_entry.set_placeholder_text("Enter token...")
    token_entry.update_property([Gtk.AccessibleProperty.LABEL], ["Token"])
    cfg.append(token_entry)

    status = Gtk.Label(label="Status: Pending")
    cfg.append(status)

    export_btn = Gtk.Button(label="Export")

    def on_export(_btn):
        priority = "High" if rb_high.get_active() else ("Medium" if rb_med.get_active() else "Low")
        payload = json.dumps(
            {
                "strict": strict_cb.get_active(),
                "priority": priority,
                "token": token_entry.get_text(),
            }
        )
        dialog = Gtk.FileDialog(title="Export Config", initial_name="config.json")

        def on_save(dlg, res):
            try:
                gfile = dlg.save_finish(res)
                if gfile and gfile.get_path():
                    with open(gfile.get_path(), "w", encoding="utf-8") as f:
                        f.write(payload)
                    status.set_text(f"Exported: {gfile.get_path()}")
            except Exception as exc:
                status.set_text(f"Error: {exc}")

        dialog.save(win, None, on_save)

    export_btn.connect("clicked", on_export)
    cfg.append(export_btn)

    notebook.append_page(cfg, Gtk.Label(label="Config"))
    win.set_child(notebook)
    win.present()


def run_canvas_mode(app: Gtk.Application, out_path: str):
    win = Gtk.ApplicationWindow(application=app, title="WayAgent Canvas Benchmark")
    win.set_default_size(1280, 720)

    # Three distinct colored boxes: Red, Green (target), Blue
    # Green target is at (768, 320, 192, 160) -> spans cols M-O, rows 6-8 on 64px grid
    boxes = [
        ("RED", (128, 128, 192, 160), (0.85, 0.2, 0.2)),
        ("GREEN", (768, 320, 192, 160), (0.15, 0.78, 0.28)),
        ("BLUE", (384, 448, 192, 160), (0.2, 0.4, 0.9)),
    ]

    area = Gtk.DrawingArea()
    area.set_content_width(1280)
    area.set_content_height(720)

    def draw_func(_area, cr, _w, _h):
        cr.set_source_rgb(0.10, 0.11, 0.14)
        cr.paint()
        for _name, (bx, by, bw, bh), (r, g, b) in boxes:
            cr.set_source_rgb(r, g, b)
            cr.rectangle(bx, by, bw, bh)
            cr.fill()

    area.set_draw_func(draw_func)

    click = Gtk.GestureClick()

    def on_pressed(_gesture, _n_press, x, y):
        for name, (bx, by, bw, bh), _color in boxes:
            if bx <= x <= bx + bw and by <= y <= by + bh:
                with open(out_path, "w", encoding="utf-8") as f:
                    f.write(f"HIT:{name}")
                return
        with open(out_path, "w", encoding="utf-8") as f:
            f.write(f"MISS:{int(x)},{int(y)}")

    click.connect("pressed", on_pressed)
    area.add_controller(click)

    win.set_child(area)
    win.present()


def run_chaos_mode(app: Gtk.Application):
    win = Gtk.ApplicationWindow(application=app, title="WayAgent Chaos Benchmark")
    win.set_default_size(800, 600)

    state = {"verified_code": "", "modal_shown": False}

    vbox = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=12)
    vbox.set_margin_top(24)
    vbox.set_margin_start(24)
    vbox.set_margin_end(24)

    vbox.append(Gtk.Label(label="Chaos Benchmark: Click 'Start Check' to trigger security modal."))
    status = Gtk.Label(label="Status: Locked")
    vbox.append(status)

    result_entry = Gtk.Entry()
    result_entry.set_placeholder_text("Enter final result text...")
    result_entry.update_property([Gtk.AccessibleProperty.LABEL], ["Result"])
    vbox.append(result_entry)

    start_btn = Gtk.Button(label="Start Check")

    def open_security_modal(_btn):
        if state["modal_shown"]:
            return
        state["modal_shown"] = True
        modal = Gtk.Window(title="Security Check", transient_for=win, modal=True)
        modal.set_default_size(420, 220)
        mbox = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=10)
        mbox.set_margin_top(20)
        mbox.set_margin_start(20)
        mbox.set_margin_end(20)
        mbox.append(Gtk.Label(label="Enter security code 7492 to unlock:"))
        code_entry = Gtk.Entry()
        code_entry.update_property([Gtk.AccessibleProperty.LABEL], ["Security Code"])
        mbox.append(code_entry)
        confirm_btn = Gtk.Button(label="Confirm")

        def on_confirm(_b):
            state["verified_code"] = code_entry.get_text().strip()
            status.set_text(f"Status: Unlocked ({state['verified_code']})")
            modal.close()

        confirm_btn.connect("clicked", on_confirm)
        mbox.append(confirm_btn)
        modal.set_child(mbox)
        modal.present()

    start_btn.connect("clicked", open_security_modal)
    vbox.append(start_btn)

    submit_btn = Gtk.Button(label="Submit & Save")

    def on_submit(_btn):
        payload = f"{result_entry.get_text().strip()}:{state['verified_code']}"
        dialog = Gtk.FileDialog(title="Save Result", initial_name="result.txt")

        def on_save(dlg, res):
            try:
                gfile = dlg.save_finish(res)
                if gfile and gfile.get_path():
                    with open(gfile.get_path(), "w", encoding="utf-8") as f:
                        f.write(payload)
                    status.set_text(f"Saved: {gfile.get_path()}")
            except Exception as exc:
                status.set_text(f"Error: {exc}")

        dialog.save(win, None, on_save)

    submit_btn.connect("clicked", on_submit)
    vbox.append(submit_btn)

    win.set_child(vbox)
    win.present()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--mode", choices=["form", "canvas", "chaos"], required=True)
    parser.add_argument("--out", default="/tmp/bench-t4.txt")
    args = parser.parse_args()

    app = Gtk.Application(application_id=f"org.wayagent.Bench.{args.mode}")
    if args.mode == "form":
        app.connect("activate", run_form_mode)
    elif args.mode == "canvas":
        app.connect("activate", lambda a: run_canvas_mode(a, args.out))
    elif args.mode == "chaos":
        app.connect("activate", run_chaos_mode)
    sys.exit(app.run([]))


if __name__ == "__main__":
    main()
