#![allow(clippy::type_complexity, clippy::too_many_arguments)]

mod canvas;
mod doc;
mod engine;
mod window;

use adw::prelude::*;
use gtk::{gio, glib};
use std::cell::RefCell;
use std::rc::Rc;

const APP_ID: &str = "de.arnholdt.PdfEditor";

const CSS: &str = "
pagecanvas { background-color: alpha(@window_fg_color, 0.07); }
.pdf-osd { border-radius: 999px; padding: 4px 10px; }
.pdf-osd entry { min-height: 26px; }
.thumb { background: white; box-shadow: 0 1px 3px alpha(black, .3); }
.thumb.current { outline: 3px solid @accent_color; outline-offset: 2px; }
.swatch { min-width: 22px; min-height: 22px; padding: 4px; }
";

fn main() -> glib::ExitCode {
    // Einzelinstanz: weitere Aufrufe öffnen ihre Dateien als Tabs im
    // laufenden Fenster. Automatisierte Tests laufen getrennt davon.
    let mut flags = gio::ApplicationFlags::HANDLES_OPEN;
    if std::env::var_os("PDFED_SHOT").is_some() {
        flags |= gio::ApplicationFlags::NON_UNIQUE;
    }
    gio::resources_register_include!("resources.gresource").expect("Ressourcen");
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(flags)
        .build();

    app.connect_startup(|app| {
        let css = gtk::CssProvider::new();
        css.load_from_string(CSS);
        gtk::Window::set_default_icon_name(APP_ID);
        gtk::style_context_add_provider_for_display(
            &gtk::gdk::Display::default().unwrap(),
            &css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        for (action, keys) in [
            ("win.open", &["<Ctrl>o"][..]),
            ("win.save", &["<Ctrl>s"]),
            ("win.save-as", &["<Ctrl><Shift>s"]),
            ("win.print", &["<Ctrl>p"]),
            ("win.close-tab", &["<Ctrl>w"]),
            ("win.undo", &["<Ctrl>z"]),
            ("win.redo", &["<Ctrl><Shift>z", "<Ctrl>y"]),
            ("win.copy", &["<Ctrl>c"]),
            ("win.paste", &["<Ctrl>v"]),
            ("win.find", &["<Ctrl>f"]),
            ("win.find-next", &["<Ctrl>g", "F3"]),
            ("win.find-prev", &["<Ctrl><Shift>g", "<Shift>F3"]),
            ("win.zoom-in", &["<Ctrl>plus", "<Ctrl>equal", "<Ctrl>KP_Add"]),
            ("win.zoom-out", &["<Ctrl>minus", "<Ctrl>KP_Subtract"]),
            ("win.zoom-reset", &["<Ctrl>0"]),
            ("win.fit-width", &["<Ctrl>1"]),
            ("win.fit-page", &["<Ctrl>2"]),
            ("win.sidebar", &["F9"]),
            ("win.edit-mode", &["<Ctrl>e"]),
            ("win.properties", &["<Alt>Return"]),
            ("win.shortcuts", &["<Ctrl>question"]),
            ("app.quit", &["<Ctrl>q"]),
        ] {
            app.set_accels_for_action(action, keys);
        }
        let quit = gio::SimpleAction::new("quit", None);
        let a = app.clone();
        quit.connect_activate(move |_, _| {
            for w in a.windows() {
                w.close();
            }
        });
        app.add_action(&quit);
    });

    // Ein Hauptfenster pro Prozess
    let slot: Rc<RefCell<Option<Rc<window::Win>>>> = Rc::default();
    let get = Rc::new(move |app: &adw::Application| -> Rc<window::Win> {
        let mut s = slot.borrow_mut();
        if let Some(w) = s.as_ref() {
            return w.clone();
        }
        let w = window::Win::new(app);
        *s = Some(w.clone());
        debug_hook(&w);
        w
    });
    let g = get.clone();
    app.connect_activate(move |app| {
        g(app).window.present();
    });
    app.connect_open(move |app, files, _| {
        let w = get(app);
        for f in files {
            if let Some(p) = f.path() {
                w.open_file(p);
            }
        }
        w.window.present();
    });
    app.run()
}

/// Entwickler-Hilfe für automatisierte Tests:
/// PDFED_ACTIONS="edit-mode;tool=pen;sim=100,100>200,200" löst nacheinander
/// Fensteraktionen aus, PDFED_SHOT=/pfad.png speichert danach ein Bild des
/// Fensters und beendet die App.
fn debug_hook(w: &Rc<window::Win>) {
    let Ok(shot) = std::env::var("PDFED_SHOT") else { return };
    let actions: Vec<String> = std::env::var("PDFED_ACTIONS")
        .unwrap_or_default()
        .split(';')
        .filter(|a| !a.is_empty())
        .map(String::from)
        .collect();
    let step: u64 = std::env::var("PDFED_STEP").ok().and_then(|d| d.parse().ok()).unwrap_or(500);
    let win = w.window.clone();
    let queue = Rc::new(RefCell::new(actions.into_iter()));
    let tries = Rc::new(std::cell::Cell::new(0));
    glib::timeout_add_local(std::time::Duration::from_millis(step), move || {
        if let Some(a) = queue.borrow_mut().next() {
            let (name, arg) = match a.split_once('=') {
                Some((n, v)) => (n.to_string(), Some(v.to_variant())),
                None => (a.clone(), None),
            };
            gio::prelude::ActionGroupExt::activate_action(&win, &name, arg.as_ref());
            return glib::ControlFlow::Continue;
        }
        let paintable = gtk::WidgetPaintable::new(Some(&win));
        let snap = gtk::Snapshot::new();
        paintable.snapshot(&snap, win.width() as f64, win.height() as f64);
        let Some(node) = snap.to_node() else {
            tries.set(tries.get() + 1);
            if tries.get() < 20 {
                return glib::ControlFlow::Continue;
            }
            eprintln!("shot: kein Bild");
            win.application().unwrap().quit();
            return glib::ControlFlow::Break;
        };
        let r = gtk::gsk::CairoRenderer::new();
        if r.realize_for_display(&gtk::gdk::Display::default().unwrap()).is_ok() {
            let tex = r.render_texture(&node, None);
            if let Err(e) = tex.save_to_png(&shot) {
                eprintln!("shot: {e}");
            }
            r.unrealize();
        }
        if let Ok(s) = std::fs::read_to_string("/proc/self/status") && let Some(l) = s.lines().find(|l| l.starts_with("VmRSS")) { eprintln!("{l}"); }
        win.application().unwrap().quit();
        glib::ControlFlow::Break
    });
}
