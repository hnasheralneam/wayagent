use std::cell::RefCell;
use std::rc::Rc;

use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Application, ApplicationWindow, Box as GtkBox, Button, CheckButton, DrawingArea, DropDown, Entry, FileDialog, Label,
    MenuButton, Notebook, Orientation, PasswordEntry, Popover, Window,
};

fn main() -> glib::ExitCode {
    let canvas_only = std::env::args().any(|a| a == "--canvas-only");
    let popover = std::env::args().any(|a| a == "--popover");
    let new_instance = std::env::args().any(|a| a == "--new-instance");
    let notebook = std::env::args().any(|a| a == "--notebook");
    let file_dialog = std::env::args().any(|a| a == "--file-dialog");
    let app = Application::builder()
        .application_id("org.wayagent.Fixture")
        .flags(if new_instance {
            gtk4::gio::ApplicationFlags::NON_UNIQUE
        } else {
            gtk4::gio::ApplicationFlags::empty()
        })
        .build();

    app.connect_activate(move |app| {
        // A blinking caret redraws for 10 seconds, which would count against the idle CPU test.
        if let Some(settings) = gtk4::Settings::default() {
            settings.set_gtk_cursor_blink(false);
        }
        if canvas_only {
            build_canvas_window(app);
        } else if popover {
            build_popover_window(app);
        } else if notebook {
            build_notebook_window(app);
        } else {
            build_standard_window(app);
        }
        if file_dialog {
            let parent = app.active_window();
            // Opens after the test has started to wait.
            glib::timeout_add_seconds_local_once(4, move || show_own_file_dialog(parent.as_ref()));
        }
    });

    app.run_with_args::<&str>(&[])
}

/// A file dialog drawn by the application itself, without the portal.
#[allow(deprecated)]
fn show_own_file_dialog(parent: Option<&Window>) {
    gtk4::FileChooserDialog::new(
        Some("Own Save Dialog"),
        parent,
        gtk4::FileChooserAction::Save,
        &[("Save", gtk4::ResponseType::Accept)],
    )
    .present();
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

/// A menu button whose popover holds a large button and a second, nested popover.
/// Sizes are fixed so tests can click by coordinate.
fn build_popover_window(app: &Application) {
    let win = ApplicationWindow::builder()
        .application(app)
        .title("wayagent-popover-fixture")
        .default_width(1200)
        .default_height(700)
        .build();

    let status = Label::new(Some("Clicked: none"));
    let sized_button = |label: &'static str, w: i32, h: i32| {
        let button = Button::with_label(label);
        button.set_size_request(w, h);
        let status = status.clone();
        button.connect_clicked(move |_| status.set_text(&format!("Clicked: {label}")));
        button
    };

    let nested = Popover::new();
    nested.set_child(Some(&sized_button("Nested Item", 300, 100)));
    let nested_menu = MenuButton::builder().label("More").popover(&nested).build();
    nested_menu.set_size_request(500, 60);

    let content = GtkBox::new(Orientation::Vertical, 0);
    content.append(&sized_button("Popover Item", 500, 200));
    content.append(&nested_menu);
    let popover = Popover::new();
    popover.set_child(Some(&content));
    let menu = MenuButton::builder().label("Menu").popover(&popover).build();
    menu.set_halign(gtk4::Align::Center);

    let vbox = GtkBox::new(Orientation::Vertical, 0);
    vbox.append(&menu);
    let choice = DropDown::from_strings(&["Standard", "Express"]);
    let status_ref = status.clone();
    choice.connect_selected_notify(move |c| {
        status_ref.set_text(&format!("Chosen: {}", c.selected()));
    });
    choice.set_margin_top(400);
    vbox.append(&choice);
    status.set_vexpand(true);
    status.set_valign(gtk4::Align::End);
    vbox.append(&status);
    win.set_child(Some(&vbox));
    win.present();
}

/// Small controls inside a notebook page with margins; GTK4 misreports their position.
fn build_notebook_window(app: &Application) {
    let win = ApplicationWindow::builder()
        .application(app)
        .title("wayagent-notebook-fixture")
        .build();
    let page = GtkBox::new(Orientation::Vertical, 12);
    page.set_margin_top(24);
    page.set_margin_start(24);
    page.set_margin_end(24);
    page.append(&CheckButton::with_label("Strict Mode"));
    let row = GtkBox::new(Orientation::Horizontal, 8);
    let low = CheckButton::with_label("Low");
    let high = CheckButton::with_label("High");
    high.set_group(Some(&low));
    low.set_active(true);
    row.append(&low);
    row.append(&high);
    page.append(&row);
    page.append(&Entry::builder().text("visible-value").build());
    let password = PasswordEntry::new();
    password.set_text("hunter2-secret");
    page.append(&password);
    page.append(&Button::builder().icon_name("edit-copy").tooltip_text("Rectangle Tool\nDraw (R)").build());
    let hidden = Button::with_label("Hidden Button");
    hidden.set_visible(false);
    page.append(&hidden);
    let notebook = Notebook::new();
    notebook.append_page(&page, Some(&Label::new(Some("Config"))));
    win.set_child(Some(&notebook));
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
