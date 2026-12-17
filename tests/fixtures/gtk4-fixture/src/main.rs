use std::cell::RefCell;
use std::rc::Rc;

use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Application, ApplicationWindow, Box as GtkBox, Button, DrawingArea, Entry, FileDialog, Label,
    Orientation, Window,
};

fn main() -> glib::ExitCode {
    let canvas_only = std::env::args().any(|a| a == "--canvas-only");
    let app = Application::builder()
        .application_id("org.wayagent.Fixture")
        .build();

    app.connect_activate(move |app| {
        if canvas_only {
            build_canvas_window(app);
        } else {
            build_standard_window(app);
        }
    });

    app.run_with_args::<&str>(&[])
}

fn build_canvas_window(app: &Application) {
    let win = ApplicationWindow::builder()
        .application(app)
        .title("wayagent-canvas-fixture")
        .default_width(640)
        .default_height(480)
        .build();

    let area = DrawingArea::new();
    area.set_content_width(640);
    area.set_content_height(480);
    area.set_draw_func(|_, cr, w, h| {
        cr.set_source_rgb(0.12, 0.14, 0.18);
        let _ = cr.paint();
        cr.set_source_rgb(0.95, 0.35, 0.25);
        cr.rectangle((w as f64) * 0.25, (h as f64) * 0.25, 180.0, 120.0);
        let _ = cr.fill();
    });

    win.set_child(Some(&area));
    win.present();
}

fn build_standard_window(app: &Application) {
    let win = ApplicationWindow::builder()
        .application(app)
        .title("wayagent-fixture")
        .default_width(800)
        .default_height(600)
        .build();

    let vbox = GtkBox::new(Orientation::Vertical, 12);
    vbox.set_margin_top(24);
    vbox.set_margin_bottom(24);
    vbox.set_margin_start(24);
    vbox.set_margin_end(24);

    let title_label = Label::new(Some("WayAgent Fixture App"));
    vbox.append(&title_label);

    let entry = Entry::builder()
        .placeholder_text("Type document text here...")
        .text("initial-content")
        .hexpand(true)
        .build();
    entry.update_property(&[gtk4::accessible::Property::Label("Document")]);
    vbox.append(&entry);

    let status = Label::new(Some("Status: Ready"));
    vbox.append(&status);

    let save_btn = Button::with_label("Save");
    {
        let win_ref = win.clone();
        let entry_ref = entry.clone();
        let status_ref = status.clone();
        save_btn.connect_clicked(move |_| {
            let dialog = FileDialog::builder()
                .title("Save Fixture Document")
                .initial_name("fixture.txt")
                .build();
            let content = entry_ref.text().to_string();
            let status_inner = status_ref.clone();
            dialog.save(Some(&win_ref), gtk4::gio::Cancellable::NONE, move |res| {
                match res {
                    Ok(file) => {
                        if let Some(path) = file.path() {
                            match std::fs::write(&path, &content) {
                                Ok(()) => {
                                    status_inner
                                        .set_text(&format!("Saved: {}", path.display()));
                                }
                                Err(e) => {
                                    status_inner.set_text(&format!("WriteError: {e}"));
                                }
                            }
                        }
                    }
                    Err(e) => {
                        status_inner.set_text(&format!("Cancelled: {e}"));
                    }
                }
            });
        });
    }
    vbox.append(&save_btn);

    let modal_slot: Rc<RefCell<Option<Window>>> = Rc::new(RefCell::new(None));
    let spawn_modal = {
        let win_ref = win.clone();
        let modal_slot = modal_slot.clone();
        move || {
            let modal = Window::builder()
                .title("Modal Popup")
                .transient_for(&win_ref)
                .modal(true)
                .default_width(320)
                .default_height(180)
                .build();
            let mbox = GtkBox::new(Orientation::Vertical, 8);
            mbox.set_margin_top(16);
            mbox.set_margin_bottom(16);
            mbox.set_margin_start(16);
            mbox.set_margin_end(16);
            mbox.append(&Label::new(Some("Unexpected Modal Dialog")));
            let close_btn = Button::with_label("Dismiss");
            let modal_ref = modal.clone();
            close_btn.connect_clicked(move |_| modal_ref.close());
            mbox.append(&close_btn);
            modal.set_child(Some(&mbox));
            modal.present();
            *modal_slot.borrow_mut() = Some(modal);
        }
    };

    let modal_btn = Button::with_label("Open Modal");
    {
        let spawn_modal = spawn_modal.clone();
        modal_btn.connect_clicked(move |_| spawn_modal());
    }
    vbox.append(&modal_btn);

    // Allow integration tests to deterministically trigger a modal via SIGUSR1.
    glib::unix_signal_add_local(10 /* SIGUSR1 */, move || {
        spawn_modal();
        glib::ControlFlow::Continue
    });

    win.set_child(Some(&vbox));
    win.present();
    entry.grab_focus();
}
