//! Hauptfenster: Tabs, Kopfleiste, Werkzeugleiste, Aktionen, Dialoge.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gdk, gio, glib};

use crate::doc::{Doc, Fit, Tool, Tools};
use crate::engine::{self, Cmd, Edit, Markup, Rgb, SaveOpts};

const TOOLS: &[(Tool, &str, &str, &str)] = &[
    (Tool::Select, "select", "pdf-select-symbolic", "Auswählen (Text, Annotationen, Formulare)"),
    (Tool::Highlight, "highlight", "pdf-highlight-symbolic", "Text markieren"),
    (Tool::Underline, "underline", "format-text-underline-symbolic", "Text unterstreichen"),
    (Tool::StrikeOut, "strikeout", "format-text-strikethrough-symbolic", "Text durchstreichen"),
    (Tool::Pen, "pen", "pdf-pen-symbolic", "Freihand zeichnen"),
    (Tool::Text, "text", "pdf-text-symbolic", "Textfeld einfügen"),
    (Tool::Note, "note", "pdf-note-symbolic", "Notiz anheften"),
    (Tool::Rect, "rect", "pdf-rect-symbolic", "Rechteck"),
    (Tool::Ellipse, "ellipse", "pdf-ellipse-symbolic", "Ellipse"),
    (Tool::Line, "line", "pdf-line-symbolic", "Linie"),
    (Tool::Arrow, "arrow", "pdf-arrow-symbolic", "Pfeil"),
    (Tool::Redact, "redact", "pdf-redact-symbolic", "Schwärzen (Inhalte endgültig entfernen)"),
    (Tool::Image, "image", "insert-image-symbolic", "Bild / Unterschrift einfügen"),
];

fn tool_from(name: &str) -> Tool {
    TOOLS.iter().find(|t| t.1 == name).map(|t| t.0).unwrap_or(Tool::Select)
}

pub struct Win {
    pub window: adw::ApplicationWindow,
    tabs: adw::TabView,
    docs: RefCell<Vec<(adw::TabPage, Rc<Doc>)>>,
    tools: Rc<Tools>,
    title: adw::WindowTitle,
    toasts: adw::ToastOverlay,
    main_stack: gtk::Stack,
    toolbar_rev: gtk::Revealer,
    search_bar: gtk::SearchBar,
    search_entry: gtk::SearchEntry,
    search_label: gtk::Label,
    zoom_label: gtk::Label,
    page_entry: gtk::Entry,
    page_total: gtk::Label,
    osd: gtk::Box,
    redact_apply: gtk::Button,
    width_box: gtk::Box,
    size_box: gtk::Box,
    color_btn: gtk::ColorDialogButton,
    pending_close: RefCell<Option<adw::TabPage>>,
}

impl Win {
    pub fn new(app: &adw::Application) -> Rc<Win> {
        let tools = Rc::new(Tools::default());

        // ---- Kopfleiste ----
        let header = adw::HeaderBar::new();
        let title = adw::WindowTitle::new("Folio", "");
        header.set_title_widget(Some(&title));

        let open_btn = gtk::Button::builder().icon_name("document-open-symbolic").tooltip_text("Öffnen (Strg+O)").action_name("win.open").build();
        let sidebar_btn = gtk::ToggleButton::builder()
            .icon_name("sidebar-show-symbolic")
            .tooltip_text("Seitenleiste (F9)")
            .action_name("win.sidebar")
            .build();
        header.pack_start(&open_btn);
        header.pack_start(&sidebar_btn);
        let undo_btn = gtk::Button::builder().icon_name("edit-undo-symbolic").tooltip_text("Rückgängig (Strg+Z)").action_name("win.undo").build();
        let redo_btn = gtk::Button::builder().icon_name("edit-redo-symbolic").tooltip_text("Wiederholen (Strg+Umschalt+Z)").action_name("win.redo").build();
        header.pack_start(&undo_btn);
        header.pack_start(&redo_btn);

        let menu = build_main_menu();
        let menu_btn = gtk::MenuButton::builder().icon_name("open-menu-symbolic").menu_model(&menu).tooltip_text("Hauptmenü").primary(true).build();
        header.pack_end(&menu_btn);
        let edit_btn = gtk::ToggleButton::builder()
            .icon_name("document-edit-symbolic")
            .tooltip_text("Bearbeiten-Werkzeuge (Strg+E)")
            .action_name("win.edit-mode")
            .build();
        header.pack_end(&edit_btn);
        let search_btn = gtk::ToggleButton::builder().icon_name("system-search-symbolic").tooltip_text("Suchen (Strg+F)").build();
        header.pack_end(&search_btn);
        let save_btn = gtk::Button::builder().icon_name("document-save-symbolic").tooltip_text("Speichern (Strg+S)").action_name("win.save").build();
        header.pack_end(&save_btn);

        // ---- Werkzeugleiste ----
        let tb = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        tb.add_css_class("toolbar");
        tb.set_halign(gtk::Align::Center);
        for (i, (_, name, icon, tip)) in TOOLS.iter().enumerate() {
            if i == 1 || i == 4 || i == 7 || i == 11 {
                tb.append(&gtk::Separator::new(gtk::Orientation::Vertical));
            }
            let b = gtk::ToggleButton::builder()
                .icon_name(*icon)
                .tooltip_text(*tip)
                .action_name("win.tool")
                .action_target(&name.to_variant())
                .css_classes(["flat"])
                .build();
            tb.append(&b);
        }
        tb.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        let color_btn = gtk::ColorDialogButton::new(Some(gtk::ColorDialog::builder().with_alpha(false).build()));
        color_btn.set_tooltip_text(Some("Farbe"));
        let c = tools.color.get();
        color_btn.set_rgba(&gdk::RGBA::new(c.0, c.1, c.2, 1.0));
        // Farbknopf + Aufklapp-Palette als verbundene Gruppe
        let palette = gtk::Grid::builder().row_spacing(4).column_spacing(4).margin_top(4).margin_bottom(4).margin_start(4).margin_end(4).build();
        let pal_pop = gtk::Popover::builder().child(&palette).build();
        let pal_btn = gtk::MenuButton::builder().popover(&pal_pop).tooltip_text("Schnellfarben").build();
        let color_group = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        color_group.add_css_class("linked");
        color_group.append(&color_btn);
        color_group.append(&pal_btn);
        tb.append(&color_group);
        let swatches = [
            (0.98, 0.83, 0.1, "Gelb"), (1.0, 0.55, 0.1, "Orange"), (0.88, 0.15, 0.15, "Rot"), (0.9, 0.3, 0.6, "Pink"),
            (0.2, 0.75, 0.3, "Grün"), (0.2, 0.5, 0.95, "Blau"), (0.55, 0.35, 0.85, "Violett"), (0.0, 0.0, 0.0, "Schwarz"),
        ];
        for (i, (r, g, b, name)) in swatches.into_iter().enumerate() {
            let sw = gtk::Button::builder().tooltip_text(name).css_classes(["flat", "swatch"]).build();
            let pp = pal_pop.clone();
            sw.connect_clicked(move |_| pp.popdown());
            let da = gtk::DrawingArea::builder().content_width(18).content_height(18).build();
            da.set_draw_func(move |_, cr, w, h| {
                cr.arc(w as f64 / 2.0, h as f64 / 2.0, w as f64 / 2.0, 0.0, std::f64::consts::TAU);
                cr.set_source_rgb(r, g, b);
                let _ = cr.fill_preserve();
                cr.set_source_rgba(0.5, 0.5, 0.5, 0.6);
                cr.set_line_width(1.0);
                let _ = cr.stroke();
            });
            sw.set_child(Some(&da));
            let cb = color_btn.clone();
            sw.connect_clicked(move |_| cb.set_rgba(&gdk::RGBA::new(r as f32, g as f32, b as f32, 1.0)));
            palette.attach(&sw, (i % 4) as i32, (i / 4) as i32, 1, 1);
        }
        let width_spin = gtk::SpinButton::with_range(0.5, 20.0, 0.5);
        width_spin.set_value(tools.width.get() as f64);
        width_spin.set_tooltip_text(Some("Linienstärke (pt)"));
        let width_box = labeled("Stärke", &width_spin);
        tb.append(&width_box);
        let size_spin = gtk::SpinButton::with_range(6.0, 72.0, 1.0);
        size_spin.set_value(tools.font_size.get() as f64);
        size_spin.set_tooltip_text(Some("Schriftgröße (pt)"));
        let size_box = labeled("Größe", &size_spin);
        tb.append(&size_box);
        let redact_apply = gtk::Button::builder()
            .label("Schwärzungen anwenden")
            .css_classes(["destructive-action"])
            .action_name("win.apply-redactions")
            .build();
        tb.append(&redact_apply);
        let tb_scroll = gtk::ScrolledWindow::builder()
            .child(&tb)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .build();
        let toolbar_rev = gtk::Revealer::builder().child(&tb_scroll).transition_type(gtk::RevealerTransitionType::SlideDown).build();

        // ---- Suchleiste ----
        let search_entry = gtk::SearchEntry::builder().placeholder_text("Im Dokument suchen").width_chars(30).build();
        let prev = gtk::Button::builder().icon_name("go-up-symbolic").tooltip_text("Vorheriger Treffer (Umschalt+Enter)").action_name("win.find-prev").build();
        let next = gtk::Button::builder().icon_name("go-down-symbolic").tooltip_text("Nächster Treffer (Enter)").action_name("win.find-next").build();
        let search_label = gtk::Label::builder().css_classes(["dim-label", "numeric"]).width_chars(12).build();
        let sbx = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        sbx.append(&search_entry);
        let nav = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        nav.add_css_class("linked");
        nav.append(&prev);
        nav.append(&next);
        sbx.append(&nav);
        sbx.append(&search_label);
        let search_bar = gtk::SearchBar::builder().child(&sbx).show_close_button(true).build();
        search_bar.connect_entry(&search_entry);
        search_btn.bind_property("active", &search_bar, "search-mode-enabled").bidirectional().build();

        // ---- Tabs & Inhalt ----
        let tabs = adw::TabView::new();
        let tab_bar = adw::TabBar::builder().view(&tabs).autohide(true).build();

        let empty = adw::StatusPage::builder()
            .icon_name("x-office-document-symbolic")
            .title("Kein Dokument geöffnet")
            .description("PDF hierher ziehen oder öffnen")
            .build();
        let open_big = gtk::Button::builder()
            .label("PDF öffnen…")
            .action_name("win.open")
            .halign(gtk::Align::Center)
            .css_classes(["pill", "suggested-action"])
            .build();
        empty.set_child(Some(&open_big));

        // Schwebende Leiste unten: Seite & Zoom
        let page_entry = gtk::Entry::builder().width_chars(4).max_width_chars(5).xalign(1.0).input_purpose(gtk::InputPurpose::Digits).build();
        let page_total = gtk::Label::builder().css_classes(["numeric"]).build();
        let zoom_out = gtk::Button::builder().icon_name("zoom-out-symbolic").action_name("win.zoom-out").tooltip_text("Verkleinern (Strg+−)").css_classes(["flat", "circular"]).build();
        let zoom_in = gtk::Button::builder().icon_name("zoom-in-symbolic").action_name("win.zoom-in").tooltip_text("Vergrößern (Strg++)").css_classes(["flat", "circular"]).build();
        let zoom_label = gtk::Label::builder().css_classes(["numeric"]).width_chars(5).build();
        let zm = gio::Menu::new();
        zm.append(Some("Seitenbreite"), Some("win.fit-width"));
        zm.append(Some("Ganze Seite"), Some("win.fit-page"));
        zm.append(Some("Originalgröße (100 %)"), Some("win.zoom-reset"));
        let zoom_menu = gtk::MenuButton::builder().child(&zoom_label).menu_model(&zm).css_classes(["flat"]).direction(gtk::ArrowType::Up).tooltip_text("Zoom").build();
        let osd = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        osd.add_css_class("osd");
        osd.add_css_class("toolbar");
        osd.add_css_class("pdf-osd");
        osd.set_halign(gtk::Align::Center);
        osd.set_valign(gtk::Align::End);
        osd.set_margin_bottom(14);
        osd.append(&gtk::Label::new(Some("Seite")));
        osd.append(&page_entry);
        osd.append(&page_total);
        osd.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        osd.append(&zoom_out);
        osd.append(&zoom_menu);
        osd.append(&zoom_in);

        let tabs_area = gtk::Overlay::new();
        tabs_area.set_child(Some(&tabs));
        tabs_area.add_overlay(&osd);

        let main_stack = gtk::Stack::new();
        main_stack.add_named(&empty, Some("empty"));
        main_stack.add_named(&tabs_area, Some("tabs"));

        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&tab_bar);
        content.append(&main_stack);
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&content));

        let tv = adw::ToolbarView::new();
        tv.add_top_bar(&header);
        tv.add_top_bar(&toolbar_rev);
        tv.add_top_bar(&search_bar);
        tv.set_content(Some(&toasts));

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Folio")
            .default_width(1200)
            .default_height(860)
            .content(&tv)
            .build();
        search_bar.set_key_capture_widget(None::<&gtk::Widget>);

        let win = Rc::new(Win {
            window,
            tabs,
            docs: RefCell::new(vec![]),
            tools,
            title,
            toasts,
            main_stack,
            toolbar_rev,
            search_bar,
            search_entry,
            search_label,
            zoom_label,
            page_entry,
            page_total,
            osd,
            redact_apply,
            width_box,
            size_box,
            color_btn,
            pending_close: RefCell::new(None),
        });
        win.setup_actions();
        win.setup_signals(&width_spin, &size_spin);
        win.update();
        win
    }

    // ---------- Dokumente ----------

    pub fn current(&self) -> Option<Rc<Doc>> {
        let sel = self.tabs.selected_page()?;
        self.docs.borrow().iter().find(|(p, _)| *p == sel).map(|(_, d)| d.clone())
    }

    fn doc_for_page(&self, page: &adw::TabPage) -> Option<Rc<Doc>> {
        self.docs.borrow().iter().find(|(p, _)| p == page).map(|(_, d)| d.clone())
    }

    pub fn open_file(self: &Rc<Self>, path: PathBuf) {
        let path = path.canonicalize().unwrap_or(path);
        // schon offen? -> Tab auswählen
        if let Some((p, _)) = self.docs.borrow().iter().find(|(_, d)| d.path.borrow().as_ref() == Some(&path)) {
            self.tabs.set_selected_page(p);
            return;
        }
        let (etx, erx) = async_channel::unbounded();
        let engine = engine::spawn(etx);
        let doc = Doc::new(self.tools.clone(), erx, engine);
        let page = self.tabs.append(&doc.root);
        page.set_title(&path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default());
        page.set_tooltip(&path.to_string_lossy());
        page.set_loading(true);
        self.docs.borrow_mut().push((page.clone(), doc.clone()));

        let w = Rc::downgrade(self);
        *doc.on_change.borrow_mut() = Some(Rc::new(move || {
            if let Some(w) = w.upgrade() {
                w.update();
            }
        }));
        let w = Rc::downgrade(self);
        *doc.on_toast.borrow_mut() = Some(Rc::new(move |m: &str| {
            if let Some(w) = w.upgrade() {
                w.toast(m);
            }
        }));
        let w = Rc::downgrade(self);
        *doc.on_search.borrow_mut() = Some(Rc::new(move || {
            if let Some(w) = w.upgrade() {
                w.update_search_label();
            }
        }));
        let w = Rc::downgrade(self);
        let pg = page.clone();
        *doc.on_opened.borrow_mut() = Some(Rc::new(move |ok| {
            let Some(w) = w.upgrade() else { return };
            pg.set_loading(false);
            if !ok {
                w.force_close(&pg);
            } else {
                w.update();
            }
        }));
        let w = Rc::downgrade(self);
        let pg = page.clone();
        let p2 = path.clone();
        *doc.on_password.borrow_mut() = Some(Rc::new(move |retry| {
            if let Some(w) = w.upgrade() {
                w.ask_password(&pg, p2.clone(), retry);
            }
        }));
        let w = Rc::downgrade(self);
        *doc.on_saved.borrow_mut() = Some(Rc::new(move || {
            if let Some(w) = w.upgrade() {
                w.update();
                // ggf. ausstehendes Schließen fortsetzen
                w.continue_pending_close();
            }
        }));

        doc.open(path, None);
        self.tabs.set_selected_page(&page);
        self.main_stack.set_visible_child_name("tabs");
        doc.canvas.grab_focus();
    }

    fn force_close(&self, page: &adw::TabPage) {
        self.docs.borrow_mut().retain(|(p, _)| p != page);
        self.tabs.close_page(page);
    }

    fn ask_password(self: &Rc<Self>, page: &adw::TabPage, path: PathBuf, retry: bool) {
        let entry = gtk::PasswordEntry::builder().show_peek_icon(true).activates_default(true).build();
        let body = if retry { "Falsches Passwort. Bitte erneut versuchen." } else { "Dieses Dokument ist passwortgeschützt." };
        let dlg = adw::AlertDialog::builder()
            .heading(path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default())
            .body(body)
            .extra_child(&entry)
            .default_response("open")
            .close_response("cancel")
            .build();
        dlg.add_responses(&[("cancel", "Abbrechen"), ("open", "Öffnen")]);
        dlg.set_response_appearance("open", adw::ResponseAppearance::Suggested);
        let w = Rc::downgrade(self);
        let page = page.clone();
        dlg.connect_response(None, move |_, r| {
            let Some(w) = w.upgrade() else { return };
            let Some(doc) = w.doc_for_page(&page) else { return };
            if r == "open" {
                doc.open(path.clone(), Some(entry.text().to_string()));
            } else {
                w.force_close(&page);
            }
        });
        dlg.present(Some(&self.window));
    }

    pub fn toast(&self, msg: &str) {
        let t = adw::Toast::new(msg);
        t.set_timeout(3);
        self.toasts.add_toast(t);
    }

    // ---------- Anzeige aktualisieren ----------

    fn update(&self) {
        let doc = self.current();
        let has = doc.is_some();
        for (p, d) in self.docs.borrow().iter() {
            let name = d.file_name();
            p.set_title(&if d.is_dirty() { format!("• {name}") } else { name });
        }
        if let Some(d) = &doc {
            let dirty = if d.is_dirty() { " •" } else { "" };
            self.title.set_title(&format!("{}{}", d.title(), dirty));
            let n = d.page_count();
            self.title.set_subtitle(&if n > 0 { format!("Seite {} von {}", d.current_page() + 1, n) } else { String::new() });
            if !self.page_entry.has_focus() {
                self.page_entry.set_text(&(d.current_page() + 1).to_string());
            }
            self.page_total.set_label(&format!("/ {n}"));
            self.zoom_label.set_label(&format!("{:.0} %", d.zoom() * 100.0));
            self.window.set_title(Some(&format!("{} – Folio", d.file_name())));
        } else {
            self.title.set_title("Folio");
            self.title.set_subtitle("");
            self.window.set_title(Some("Folio"));
        }
        self.osd.set_visible(has);
        self.main_stack.set_visible_child_name(if self.tabs.n_pages() > 0 { "tabs" } else { "empty" });

        let set = |name: &str, on: bool| {
            if let Some(a) = self.window.lookup_action(name).and_downcast::<gio::SimpleAction>() {
                a.set_enabled(on);
            }
        };
        for a in [
            "save", "save-as", "save-protected", "print", "close-tab", "find", "zoom-in", "zoom-out", "zoom-reset", "fit-width",
            "fit-page", "rotate-left", "rotate-right", "delete-pages", "insert-blank", "duplicate-page", "insert-pdf",
            "export-pages", "apply-redactions", "properties", "copy", "sidebar", "edit-mode", "find-next", "find-prev",
        ] {
            set(a, has);
        }
        set("undo", doc.as_ref().is_some_and(|d| d.can_undo()));
        set("redo", doc.as_ref().is_some_and(|d| d.can_redo()));
        let sel = doc.as_ref().is_some_and(|d| d.has_annot_selection());
        set("annot-delete", sel);
        set("annot-edit", sel);
        set("annot-color", sel);
        if let Some(a) = self.window.lookup_action("sidebar").and_downcast::<gio::SimpleAction>() {
            a.set_state(&doc.as_ref().is_some_and(|d| d.sidebar_visible()).to_variant());
        }
        self.update_search_label();
    }

    fn update_search_label(&self) {
        let Some(d) = self.current() else { return };
        let (n, cur, done) = d.search_status();
        let q = self.search_entry.text();
        let txt = if q.is_empty() {
            String::new()
        } else if n == 0 {
            if done { "Keine Treffer".into() } else { "Suche …".into() }
        } else {
            let more = if done { "" } else { "+" };
            match cur {
                Some(c) => format!("{} von {n}{more}", c + 1),
                None => format!("{n}{more} Treffer"),
            }
        };
        self.search_label.set_label(&txt);
    }

    fn update_tool_ui(&self) {
        let t = self.tools.tool.get();
        self.width_box.set_visible(matches!(t, Tool::Pen | Tool::Rect | Tool::Ellipse | Tool::Line | Tool::Arrow));
        self.size_box.set_visible(t == Tool::Text);
        self.redact_apply.set_visible(t == Tool::Redact);
        self.color_btn.set_sensitive(!matches!(t, Tool::Redact | Tool::Image));
    }

    // ---------- Signale ----------

    fn setup_signals(self: &Rc<Self>, width_spin: &gtk::SpinButton, size_spin: &gtk::SpinButton) {
        let w = Rc::downgrade(self);
        self.tabs.connect_selected_page_notify(move |_| {
            if let Some(w) = w.upgrade() {
                w.update();
                if let Some(d) = w.current() {
                    let q = w.search_entry.text();
                    if w.search_bar.is_search_mode() && !q.is_empty() {
                        d.search(&q);
                    }
                    d.canvas.queue_draw();
                }
            }
        });
        let w = Rc::downgrade(self);
        self.tabs.connect_close_page(move |tv, page| {
            let Some(w) = w.upgrade() else { return glib::Propagation::Proceed };
            match w.doc_for_page(page) {
                Some(d) if d.is_dirty() => {
                    w.confirm_close(page.clone(), d);
                    glib::Propagation::Stop
                }
                _ => {
                    w.docs.borrow_mut().retain(|(p, _)| p != page);
                    tv.close_page_finish(page, true);
                    let w2 = w.clone();
                    glib::idle_add_local_once(move || w2.update());
                    glib::Propagation::Stop
                }
            }
        });
        let w = Rc::downgrade(self);
        self.window.connect_close_request(move |_| {
            let Some(w) = w.upgrade() else { return glib::Propagation::Proceed };
            let dirty: Vec<_> = w.docs.borrow().iter().filter(|(_, d)| d.is_dirty()).map(|(p, d)| (p.clone(), d.clone())).collect();
            if dirty.is_empty() {
                return glib::Propagation::Proceed;
            }
            let names: Vec<String> = dirty.iter().map(|(_, d)| format!("• {}", d.file_name())).collect();
            let dlg = adw::AlertDialog::builder()
                .heading("Ungespeicherte Änderungen")
                .body(format!("Folgende Dokumente wurden geändert:\n{}", names.join("\n")))
                .close_response("cancel")
                .default_response("cancel")
                .build();
            dlg.add_responses(&[("cancel", "Abbrechen"), ("discard", "Verwerfen und schließen")]);
            dlg.set_response_appearance("discard", adw::ResponseAppearance::Destructive);
            let w2 = Rc::downgrade(&w);
            dlg.connect_response(None, move |_, r| {
                if r == "discard"
                    && let Some(w) = w2.upgrade() {
                        w.docs.borrow_mut().clear();
                        w.window.destroy();
                    }
            });
            dlg.present(Some(&w.window));
            glib::Propagation::Stop
        });

        // Suche
        let w = Rc::downgrade(self);
        self.search_entry.connect_search_changed(move |e| {
            if let Some(d) = w.upgrade().and_then(|w| w.current()) {
                d.search(&e.text());
            }
        });
        let w = Rc::downgrade(self);
        self.search_entry.connect_activate(move |_| {
            if let Some(d) = w.upgrade().and_then(|w| w.current()) {
                d.search_step(true);
            }
        });
        let w = Rc::downgrade(self);
        self.search_entry.connect_stop_search(move |_| {
            if let Some(w) = w.upgrade() {
                w.search_bar.set_search_mode(false);
            }
        });
        let shift_enter = gtk::EventControllerKey::new();
        let w = Rc::downgrade(self);
        shift_enter.connect_key_pressed(move |_, k, _, m| {
            if (k == gdk::Key::Return || k == gdk::Key::KP_Enter) && m.contains(gdk::ModifierType::SHIFT_MASK) {
                if let Some(d) = w.upgrade().and_then(|w| w.current()) {
                    d.search_step(false);
                }
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        self.search_entry.add_controller(shift_enter);
        let w = Rc::downgrade(self);
        self.search_bar.connect_search_mode_enabled_notify(move |b| {
            let Some(w) = w.upgrade() else { return };
            if !b.is_search_mode() {
                if let Some(d) = w.current() {
                    d.search("");
                    d.canvas.grab_focus();
                }
            } else {
                w.search_entry.grab_focus();
                w.search_entry.select_region(0, -1);
            }
        });

        // Seitennummer eingeben
        let w = Rc::downgrade(self);
        self.page_entry.connect_activate(move |e| {
            let Some(w) = w.upgrade() else { return };
            if let (Some(d), Ok(n)) = (w.current(), e.text().trim().parse::<usize>())
                && n >= 1 && n <= d.page_count() {
                    d.goto_page(n - 1, None);
                    d.canvas.grab_focus();
                }
            w.update();
        });

        // Werkzeug-Einstellungen
        let t = self.tools.clone();
        let w = Rc::downgrade(self);
        self.color_btn.connect_rgba_notify(move |b| {
            let c = b.rgba();
            let rgb = Rgb(c.red(), c.green(), c.blue());
            t.color.set(rgb);
            // ausgewählte Annotation direkt umfärben
            if let Some(d) = w.upgrade().and_then(|w| w.current())
                && d.has_annot_selection() {
                    d.recolor_selected_annot(rgb);
                }
        });
        let t = self.tools.clone();
        width_spin.connect_value_changed(move |s| t.width.set(s.value() as f32));
        let t = self.tools.clone();
        size_spin.connect_value_changed(move |s| t.font_size.set(s.value() as f32));

        // Dateien per Drag & Drop öffnen
        let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        let w = Rc::downgrade(self);
        drop.connect_drop(move |_, v, _, _| {
            let Some(w) = w.upgrade() else { return false };
            let Ok(list) = v.get::<gdk::FileList>() else { return false };
            for f in list.files() {
                if let Some(p) = f.path() {
                    w.open_file(p);
                }
            }
            true
        });
        self.window.add_controller(drop);
        self.update_tool_ui();
    }

    fn confirm_close(self: &Rc<Self>, page: adw::TabPage, doc: Rc<Doc>) {
        let dlg = adw::AlertDialog::builder()
            .heading("Änderungen speichern?")
            .body(format!("„{}“ wurde geändert. Ungespeicherte Änderungen gehen sonst verloren.", doc.file_name()))
            .close_response("cancel")
            .default_response("save")
            .build();
        dlg.add_responses(&[("cancel", "Abbrechen"), ("discard", "Verwerfen"), ("save", "Speichern")]);
        dlg.set_response_appearance("discard", adw::ResponseAppearance::Destructive);
        dlg.set_response_appearance("save", adw::ResponseAppearance::Suggested);
        let w = Rc::downgrade(self);
        dlg.connect_response(None, move |_, r| {
            let Some(w) = w.upgrade() else { return };
            match r {
                "discard" => {
                    w.docs.borrow_mut().retain(|(p, _)| *p != page);
                    w.tabs.close_page_finish(&page, true);
                    w.update();
                }
                "save" => {
                    *w.pending_close.borrow_mut() = Some(page.clone());
                    w.tabs.close_page_finish(&page, false);
                    w.save(&doc, false);
                }
                _ => w.tabs.close_page_finish(&page, false),
            }
        });
        dlg.present(Some(&self.window));
    }

    fn continue_pending_close(self: &Rc<Self>) {
        let page = self.pending_close.borrow_mut().take();
        if let Some(page) = page
            && self.doc_for_page(&page).is_some_and(|d| !d.is_dirty()) {
                self.tabs.close_page(&page);
            }
    }

    // ---------- Speichern / Dateien ----------

    fn pdf_filter() -> gio::ListStore {
        let f = gtk::FileFilter::new();
        f.set_name(Some("PDF-Dokumente"));
        f.add_mime_type("application/pdf");
        f.add_suffix("pdf");
        let store = gio::ListStore::new::<gtk::FileFilter>();
        store.append(&f);
        store
    }

    pub fn open_dialog(self: &Rc<Self>) {
        let dlg = gtk::FileDialog::builder().title("PDF öffnen").filters(&Self::pdf_filter()).modal(true).build();
        let w = Rc::downgrade(self);
        dlg.open_multiple(Some(&self.window), gio::Cancellable::NONE, move |res| {
            let (Some(w), Ok(files)) = (w.upgrade(), res) else { return };
            for i in 0..files.n_items() {
                if let Some(p) = files.item(i).and_downcast::<gio::File>().and_then(|f| f.path()) {
                    w.open_file(p);
                }
            }
        });
    }

    fn save(self: &Rc<Self>, doc: &Rc<Doc>, save_as: bool) {
        let path = doc.path.borrow().clone();
        match path {
            Some(p) if !save_as => doc.send(Cmd::Save { path: p, opts: SaveOpts::default() }),
            _ => self.save_dialog(doc, SaveOpts::default(), "Speichern unter"),
        }
    }

    fn save_dialog(self: &Rc<Self>, doc: &Rc<Doc>, opts: SaveOpts, title: &str) {
        let name = doc.file_name();
        let dlg = gtk::FileDialog::builder().title(title).initial_name(&name).filters(&Self::pdf_filter()).modal(true).build();
        if let Some(dir) = doc.path.borrow().as_ref().and_then(|p| p.parent()) {
            dlg.set_initial_folder(Some(&gio::File::for_path(dir)));
        }
        let d = doc.clone();
        dlg.save(Some(&self.window), gio::Cancellable::NONE, move |res| {
            if let Ok(f) = res
                && let Some(mut p) = f.path() {
                    if p.extension().is_none() {
                        p.set_extension("pdf");
                    }
                    d.send(Cmd::Save { path: p, opts });
                }
        });
    }

    fn save_protected(self: &Rc<Self>, doc: &Rc<Doc>) {
        let e1 = gtk::PasswordEntry::builder().show_peek_icon(true).placeholder_text("Passwort").build();
        let e2 = gtk::PasswordEntry::builder().show_peek_icon(true).placeholder_text("Passwort wiederholen").activates_default(true).build();
        let bx = gtk::Box::new(gtk::Orientation::Vertical, 8);
        bx.append(&e1);
        bx.append(&e2);
        let dlg = adw::AlertDialog::builder()
            .heading("Mit Passwort schützen")
            .body("Das Dokument wird mit AES-256 verschlüsselt gespeichert. Ohne Passwort lässt es sich danach nicht mehr öffnen.")
            .extra_child(&bx)
            .default_response("ok")
            .close_response("cancel")
            .build();
        dlg.add_responses(&[("cancel", "Abbrechen"), ("ok", "Weiter…")]);
        dlg.set_response_appearance("ok", adw::ResponseAppearance::Suggested);
        dlg.set_response_enabled("ok", false);
        let check = {
            let (e1, e2, dlg) = (e1.clone(), e2.clone(), dlg.clone());
            move || dlg.set_response_enabled("ok", !e1.text().is_empty() && e1.text() == e2.text())
        };
        let c2 = check.clone();
        e1.connect_changed(move |_| c2());
        e2.connect_changed(move |_| check());
        let w = Rc::downgrade(self);
        let d = doc.clone();
        dlg.connect_response(None, move |_, r| {
            if r == "ok"
                && let Some(w) = w.upgrade() {
                    let opts = SaveOpts { password: Some(e1.text().to_string()) };
                    w.save_dialog(&d, opts, "Geschützt speichern unter");
                }
        });
        dlg.present(Some(&self.window));
    }

    fn insert_pdf(self: &Rc<Self>, doc: &Rc<Doc>) {
        let dlg = gtk::FileDialog::builder().title("PDF einfügen").filters(&Self::pdf_filter()).modal(true).build();
        let d = doc.clone();
        dlg.open(Some(&self.window), gio::Cancellable::NONE, move |res| {
            if let Some(p) = res.ok().and_then(|f| f.path()) {
                let at = d.target_pages().into_iter().max().unwrap_or(0) + 1;
                d.edit(Edit::InsertPdf { at, path: p, temp: false });
            }
        });
    }

    fn export_pages(self: &Rc<Self>, doc: &Rc<Doc>) {
        let pages = doc.target_pages();
        let base = doc.file_name().trim_end_matches(".pdf").to_string();
        let name = if pages.len() == 1 { format!("{base} – Seite {}.pdf", pages[0] + 1) } else { format!("{base} – Auszug.pdf") };
        let dlg = gtk::FileDialog::builder().title("Seiten exportieren").initial_name(&name).filters(&Self::pdf_filter()).modal(true).build();
        let d = doc.clone();
        dlg.save(Some(&self.window), gio::Cancellable::NONE, move |res| {
            if let Some(p) = res.ok().and_then(|f| f.path()) {
                d.send(Cmd::Export { pages, path: p });
            }
        });
    }

    fn choose_image(self: &Rc<Self>) {
        let f = gtk::FileFilter::new();
        f.set_name(Some("Bilder"));
        f.add_mime_type("image/png");
        f.add_mime_type("image/jpeg");
        let store = gio::ListStore::new::<gtk::FileFilter>();
        store.append(&f);
        let dlg = gtk::FileDialog::builder().title("Bild oder Unterschrift wählen").filters(&store).modal(true).build();
        let w = Rc::downgrade(self);
        dlg.open(Some(&self.window), gio::Cancellable::NONE, move |res| {
            let Some(w) = w.upgrade() else { return };
            match res.ok().and_then(|f| f.path()) {
                Some(p) => {
                    let size = gdk::Texture::from_filename(&p).ok().map(|t| (t.width() as f32, t.height() as f32));
                    w.tools.image_size.set(size);
                    *w.tools.image.borrow_mut() = Some(p);
                    w.toast("Bereich auf der Seite aufziehen, um das Bild zu platzieren");
                }
                None => {
                    if w.tools.image.borrow().is_none() {
                        gio::prelude::ActionGroupExt::activate_action(&w.window, "tool", Some(&"select".to_variant()));
                    }
                }
            }
        });
    }

    /// Strg+V: Bild aus der Zwischenablage zum Platzieren vorbereiten
    fn paste(self: &Rc<Self>) {
        let cb = self.window.clipboard();
        let formats = cb.formats();
        let w = Rc::downgrade(self);
        if formats.contains_type(gdk::Texture::static_type()) {
            glib::spawn_future_local(async move {
                let Some(w) = w.upgrade() else { return };
                match cb.read_texture_future().await {
                    Ok(Some(tex)) => w.place_pasted(tex),
                    _ => w.toast("Zwischenablage enthält kein lesbares Bild"),
                }
            });
        } else if formats.contains_type(gdk::FileList::static_type()) {
            // kopierte Bilddatei aus dem Dateimanager
            glib::spawn_future_local(async move {
                let Some(w) = w.upgrade() else { return };
                let Ok(v) = cb.read_value_future(gdk::FileList::static_type(), glib::Priority::DEFAULT).await else { return };
                let Ok(list) = v.get::<gdk::FileList>() else { return };
                let tex = list.files().first().and_then(|f| gdk::Texture::from_file(f).ok());
                match tex {
                    Some(t) => w.place_pasted(t),
                    None => w.toast("Die kopierte Datei ist kein Bild"),
                }
            });
        } else {
            self.toast("Kein Bild in der Zwischenablage");
        }
    }

    fn place_pasted(self: &Rc<Self>, tex: gdk::Texture) {
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = glib::user_runtime_dir().join(format!("folio-paste-{}-{n}.png", std::process::id()));
        if tex.save_to_png(&path).is_err() {
            return self.toast("Bild konnte nicht übernommen werden");
        }
        self.tools.image_size.set(Some((tex.width() as f32, tex.height() as f32)));
        *self.tools.image.borrow_mut() = Some(path);
        self.tools.image_once.set(true);
        gio::prelude::ActionGroupExt::activate_action(&self.window, "tool", Some(&"image".to_variant()));
        self.toast("Klicken oder Bereich aufziehen, um das Bild einzufügen (Esc bricht ab)");
    }

    fn properties(self: &Rc<Self>, doc: &Rc<Doc>) {
        let Some(info) = doc.info() else { return };
        let m = &info.meta;
        let group = adw::PreferencesGroup::new();
        let mk = |t: &str, v: &str| {
            let r = adw::EntryRow::builder().title(t).text(v).build();
            group.add(&r);
            r
        };
        let title = mk("Titel", &m.title);
        let author = mk("Autor", &m.author);
        let subject = mk("Thema", &m.subject);
        let keywords = mk("Stichwörter", &m.keywords);
        let g2 = adw::PreferencesGroup::new();
        let path = doc.path.borrow().as_ref().map(|p| p.display().to_string()).unwrap_or_default();
        let size = doc.path.borrow().as_ref().and_then(|p| std::fs::metadata(p).ok()).map(|m| format_size(m.len())).unwrap_or_default();
        let fmt_page = info.pages.first().map(|p| page_format(p.w, p.h)).unwrap_or_default();
        for (k, v) in [
            ("Datei", path.as_str()),
            ("Größe", size.as_str()),
            ("Seiten", &info.pages.len().to_string()),
            ("Seitenformat", fmt_page.as_str()),
            ("Format", m.format.as_str()),
            ("Verschlüsselung", if m.encryption.is_empty() || m.encryption == "None" { "keine" } else { m.encryption.as_str() }),
            ("Erstellt mit", m.creator.as_str()),
            ("PDF-Erzeuger", m.producer.as_str()),
        ] {
            if v.is_empty() {
                continue;
            }
            let r = adw::ActionRow::builder().title(k).subtitle(v).subtitle_selectable(true).build();
            r.add_css_class("property");
            g2.add(&r);
        }
        let bx = gtk::Box::new(gtk::Orientation::Vertical, 18);
        bx.append(&group);
        bx.append(&g2);
        let sw = gtk::ScrolledWindow::builder().child(&bx).propagate_natural_height(true).max_content_height(480).hscrollbar_policy(gtk::PolicyType::Never).build();
        let dlg = adw::AlertDialog::builder().heading("Dokumenteigenschaften").extra_child(&sw).close_response("cancel").default_response("save").build();
        dlg.add_responses(&[("cancel", "Abbrechen"), ("save", "Übernehmen")]);
        dlg.set_response_appearance("save", adw::ResponseAppearance::Suggested);
        let d = doc.clone();
        dlg.connect_response(None, move |_, r| {
            if r == "save" {
                d.edit(Edit::SetMetadata {
                    title: title.text().into(),
                    author: author.text().into(),
                    subject: subject.text().into(),
                    keywords: keywords.text().into(),
                });
            }
        });
        dlg.present(Some(&self.window));
    }

    fn print(self: &Rc<Self>, doc: &Rc<Doc>) {
        let op = gtk::PrintOperation::new();
        op.set_n_pages(doc.page_count() as i32);
        op.set_job_name(&doc.file_name());
        op.set_embed_page_setup(true);
        let info = doc.info();
        let d = doc.clone();
        op.connect_draw_page(move |_, ctx, page| {
            let Some(info) = &info else { return };
            let Some(ps) = info.pages.get(page as usize) else { return };
            let (cw, ch) = (ctx.width(), ctx.height());
            // Seite einpassen (ggf. drehen wäre Aufgabe des Druckdialogs)
            let fit = (cw / ps.w as f64).min(ch / ps.h as f64);
            let dpi = ctx.dpi_x().max(150.0).min(300.0);
            let scale = (fit * dpi / 72.0) as f32;
            let (tx, rx) = std::sync::mpsc::channel();
            d.send(Cmd::RenderSync { page: page as usize, scale, reply: tx });
            let Ok(Some(bmp)) = rx.recv() else { return };
            let Ok(mut surf) = gtk::cairo::ImageSurface::create(gtk::cairo::Format::Rgb24, bmp.w, bmp.h) else { return };
            {
                let stride = surf.stride() as usize;
                let Ok(mut data) = surf.data() else { return };
                for y in 0..bmp.h as usize {
                    for x in 0..bmp.w as usize {
                        let s = y * bmp.stride + x * 3;
                        let o = y * stride + x * 4;
                        // Cairo RGB24 = BGRx (little endian)
                        data[o] = bmp.data[s + 2];
                        data[o + 1] = bmp.data[s + 1];
                        data[o + 2] = bmp.data[s];
                        data[o + 3] = 255;
                    }
                }
            }
            let cr = ctx.cairo_context();
            let k = (ps.w as f64 * fit) / bmp.w as f64;
            cr.save().ok();
            cr.translate((cw - ps.w as f64 * fit) / 2.0, (ch - ps.h as f64 * fit) / 2.0);
            cr.scale(k, k);
            cr.set_source_surface(&surf, 0.0, 0.0).ok();
            cr.paint().ok();
            cr.restore().ok();
        });
        let w = Rc::downgrade(self);
        if let Err(e) = op.run(gtk::PrintOperationAction::PrintDialog, Some(&self.window))
            && let Some(w) = w.upgrade() {
                w.toast(&format!("Drucken fehlgeschlagen: {e}"));
            }
    }

    // ---------- Aktionen ----------

    fn setup_actions(self: &Rc<Self>) {
        let win = &self.window;
        let add = |name: &str, f: Box<dyn Fn(&Rc<Win>)>| {
            let a = gio::SimpleAction::new(name, None);
            let w = Rc::downgrade(self);
            a.connect_activate(move |_, _| {
                if let Some(w) = w.upgrade() {
                    f(&w);
                }
            });
            win.add_action(&a);
        };
        // Aktionen, die ein Dokument brauchen
        let add_doc = |name: &str, f: Box<dyn Fn(&Rc<Win>, &Rc<Doc>)>| {
            add(name, Box::new(move |w| {
                if let Some(d) = w.current() {
                    f(w, &d);
                }
            }));
        };

        add("open", Box::new(|w| w.open_dialog()));
        add_doc("save", Box::new(|w, d| w.save(d, false)));
        add_doc("save-as", Box::new(|w, d| w.save(d, true)));
        add_doc("save-protected", Box::new(|w, d| w.save_protected(d)));
        add_doc("print", Box::new(|w, d| w.print(d)));
        add("close-tab", Box::new(|w| {
            if let Some(p) = w.tabs.selected_page() {
                w.tabs.close_page(&p);
            }
        }));
        add_doc("undo", Box::new(|_, d| d.send(Cmd::Undo)));
        add_doc("redo", Box::new(|_, d| d.send(Cmd::Redo)));
        add_doc("copy", Box::new(|w, d| {
            if let Some(t) = d.selected_text() {
                w.window.clipboard().set_text(&t);
                w.toast("Text kopiert");
            }
        }));
        add_doc("find", Box::new(|w, _| {
            w.search_bar.set_search_mode(true);
            w.search_entry.grab_focus();
        }));
        add_doc("find-next", Box::new(|_, d| d.search_step(true)));
        add_doc("find-prev", Box::new(|_, d| d.search_step(false)));
        add_doc("zoom-in", Box::new(|_, d| d.zoom_step(1.25)));
        add_doc("zoom-out", Box::new(|_, d| d.zoom_step(0.8)));
        add_doc("zoom-reset", Box::new(|_, d| d.set_zoom(1.0, None)));
        add_doc("fit-width", Box::new(|_, d| d.set_fit(Fit::Width)));
        add_doc("fit-page", Box::new(|_, d| d.set_fit(Fit::Page)));
        add_doc("rotate-left", Box::new(|_, d| d.edit(Edit::RotatePages { pages: d.target_pages(), delta: -90 })));
        add_doc("rotate-right", Box::new(|_, d| d.edit(Edit::RotatePages { pages: d.target_pages(), delta: 90 })));
        add_doc("delete-pages", Box::new(|w, d| w.confirm_delete_pages(d)));
        add_doc("insert-blank", Box::new(|_, d| {
            let at = d.target_pages().into_iter().max().unwrap_or(0);
            let (pw, ph) = d.info().and_then(|i| i.pages.get(at).map(|p| (p.w, p.h))).unwrap_or((595.0, 842.0));
            d.edit(Edit::InsertBlank { at: at + 1, w: pw, h: ph });
        }));
        add_doc("duplicate-page", Box::new(|_, d| {
            for p in d.target_pages().into_iter().rev() {
                d.edit(Edit::DuplicatePage { page: p });
            }
        }));
        add_doc("insert-pdf", Box::new(|w, d| w.insert_pdf(d)));
        add_doc("export-pages", Box::new(|w, d| w.export_pages(d)));
        add_doc("apply-redactions", Box::new(|w, d| w.confirm_redact(d)));
        add_doc("properties", Box::new(|w, d| w.properties(d)));
        add_doc("annot-delete", Box::new(|_, d| d.delete_selected_annot()));
        add_doc("annot-edit", Box::new(|_, d| d.edit_selected_contents()));
        add_doc("annot-color", Box::new(|w, d| {
            let dlg = gtk::ColorDialog::builder().with_alpha(false).build();
            let d = d.clone();
            dlg.choose_rgba(Some(&w.window), None, gio::Cancellable::NONE, move |r| {
                if let Ok(c) = r {
                    d.recolor_selected_annot(Rgb(c.red(), c.green(), c.blue()));
                }
            });
        }));
        add("shortcuts", Box::new(|w| w.shortcuts()));
        add_doc("paste", Box::new(|w, _| w.paste()));
        add("about", Box::new(|w| {
            let about = adw::AboutDialog::builder()
                .application_name("Folio")
                .application_icon("de.arnholdt.PdfEditor")
                .version(env!("CARGO_PKG_VERSION"))
                .comments("Schneller PDF-Betrachter und -Editor auf Basis von MuPDF")
                .license_type(gtk::License::Agpl30)
                .build();
            about.present(Some(&w.window));
        }));

        // Markup aus Kontextmenü
        let markup = gio::SimpleAction::new("markup", Some(glib::VariantTy::STRING));
        let w = Rc::downgrade(self);
        markup.connect_activate(move |_, v| {
            let (Some(w), Some(v)) = (w.upgrade(), v.and_then(|v| v.str())) else { return };
            let kind = match v {
                "underline" => Markup::Underline,
                "strikeout" => Markup::StrikeOut,
                "squiggly" => Markup::Squiggly,
                _ => Markup::Highlight,
            };
            if let Some(d) = w.current() {
                d.markup_selection(kind);
            }
        });
        win.add_action(&markup);

        // Nur für automatisierte Tests (siehe main.rs, PDFED_ACTIONS)
        let sim = gio::SimpleAction::new("sim", Some(glib::VariantTy::STRING));
        let w = Rc::downgrade(self);
        sim.connect_activate(move |_, v| {
            if let (Some(d), Some(v)) = (w.upgrade().and_then(|w| w.current()), v.and_then(|v| v.str())) {
                d.simulate(v);
            }
        });
        win.add_action(&sim);
        let gp = gio::SimpleAction::new("goto", Some(glib::VariantTy::STRING));
        let w = Rc::downgrade(self);
        gp.connect_activate(move |_, v| {
            if let (Some(d), Some(n)) = (w.upgrade().and_then(|w| w.current()), v.and_then(|v| v.str()).and_then(|s| s.parse::<usize>().ok())) {
                d.goto_page(n.saturating_sub(1), None);
            }
        });
        win.add_action(&gp);
        // Test: "dropsim=<quell-tab-index>:<seiten>@<ziel>" legt Seiten im aktuellen Tab ab
        let ds = gio::SimpleAction::new("dropsim", Some(glib::VariantTy::STRING));
        let w = Rc::downgrade(self);
        ds.connect_activate(move |_, v| {
            let (Some(w), Some(v)) = (w.upgrade(), v.and_then(|v| v.str())) else { return };
            let Some((spec, at)) = v.split_once('@') else { return };
            let Some((idx, pages)) = spec.split_once(':') else { return };
            let src = w.docs.borrow().get(idx.parse::<usize>().unwrap_or(0)).map(|(_, d)| d.clone());
            if let (Some(src), Some(d), Ok(at)) = (src, w.current(), at.parse::<usize>()) {
                d.drop_pages(&format!("folio-pages:{}:{pages}", src.id), at);
            }
        });
        win.add_action(&ds);
        // Test: Bilddatei in die Zwischenablage legen
        let ci = gio::SimpleAction::new("clipimg", Some(glib::VariantTy::STRING));
        let w = Rc::downgrade(self);
        ci.connect_activate(move |_, v| {
            if let (Some(w), Some(p)) = (w.upgrade(), v.and_then(|v| v.str())) {
                if let Ok(t) = gdk::Texture::from_filename(p) {
                    w.window.clipboard().set_texture(&t);
                }
            }
        });
        win.add_action(&ci);
        let sq = gio::SimpleAction::new("search-for", Some(glib::VariantTy::STRING));
        let w = Rc::downgrade(self);
        sq.connect_activate(move |_, v| {
            if let (Some(w), Some(q)) = (w.upgrade(), v.and_then(|v| v.str())) {
                w.search_bar.set_search_mode(true);
                w.search_entry.set_text(q);
            }
        });
        win.add_action(&sq);

        // Werkzeug (Radio-Aktion)
        let tool = gio::SimpleAction::new_stateful("tool", Some(glib::VariantTy::STRING), &"select".to_variant());
        let w = Rc::downgrade(self);
        tool.connect_change_state(move |a, v| {
            let (Some(w), Some(v)) = (w.upgrade(), v) else { return };
            let name = v.str().unwrap_or("select").to_string();
            let t = tool_from(&name);
            a.set_state(v);
            w.tools.tool.set(t);
            w.tools.color.set_tool(t);
            // passende Standardfarben
            if t == Tool::Image && !w.tools.image_once.get() {
                w.choose_image();
            } else if t == Tool::Redact {
                w.toast("Bereiche markieren, dann „Schwärzungen anwenden“");
            }
            w.update_tool_ui();
            if t != Tool::Select {
                w.toolbar_rev.set_reveal_child(true);
                if let Some(a) = w.window.lookup_action("edit-mode").and_downcast::<gio::SimpleAction>() {
                    a.set_state(&true.to_variant());
                }
            }
            if let Some(d) = w.current() {
                d.clear_selection();
                d.canvas.grab_focus();
            }
            let c = w.tools.color.get();
            w.color_btn.set_rgba(&gdk::RGBA::new(c.0, c.1, c.2, 1.0));
        });
        win.add_action(&tool);

        // Werkzeugleiste ein/aus
        let em = gio::SimpleAction::new_stateful("edit-mode", None, &false.to_variant());
        let w = Rc::downgrade(self);
        em.connect_activate(move |a, _| {
            let Some(w) = w.upgrade() else { return };
            let on = !a.state().and_then(|s| s.get::<bool>()).unwrap_or(false);
            a.set_state(&on.to_variant());
            w.toolbar_rev.set_reveal_child(on);
            if !on {
                gio::prelude::ActionGroupExt::activate_action(&w.window, "tool", Some(&"select".to_variant()));
            }
        });
        win.add_action(&em);

        let sb = gio::SimpleAction::new_stateful("sidebar", None, &true.to_variant());
        let w = Rc::downgrade(self);
        sb.connect_activate(move |a, _| {
            let Some(w) = w.upgrade() else { return };
            if let Some(d) = w.current() {
                let on = !d.sidebar_visible();
                d.set_sidebar_visible(on);
                a.set_state(&on.to_variant());
            }
        });
        win.add_action(&sb);

        let dark = gio::SimpleAction::new_stateful("dark-pages", None, &false.to_variant());
        let w = Rc::downgrade(self);
        dark.connect_activate(move |a, _| {
            let Some(w) = w.upgrade() else { return };
            let on = !a.state().and_then(|s| s.get::<bool>()).unwrap_or(false);
            a.set_state(&on.to_variant());
            w.tools.dark_pages.set(on);
            for (_, d) in w.docs.borrow().iter() {
                d.canvas.queue_draw();
            }
        });
        win.add_action(&dark);
    }

    fn shortcuts(&self) {
        let rows = [
            ("Allgemein", vec![("Strg+O", "Öffnen"), ("Strg+S", "Speichern"), ("Strg+Umschalt+S", "Speichern unter"), ("Strg+P", "Drucken"), ("Strg+W", "Tab schließen"), ("Strg+Bild↑/↓", "Tab wechseln")]),
            ("Ansicht", vec![("Strg+F", "Suchen"), ("Strg+G / Enter", "Nächster Treffer"), ("Strg++ / Strg+−", "Zoom"), ("Strg+0", "Originalgröße"), ("Strg+1 / Strg+2", "Seitenbreite / Ganze Seite"), ("Strg+Mausrad", "Zoom an Mausposition"), ("F9", "Seitenleiste"), ("Pos1 / Ende", "Erste / letzte Seite"), ("Mittlere Maustaste", "Ansicht verschieben")]),
            ("Bearbeiten", vec![("Strg+E", "Werkzeugleiste"), ("Strg+Z", "Rückgängig"), ("Strg+Umschalt+Z", "Wiederholen"), ("Strg+C", "Text kopieren"), ("Entf", "Annotation löschen"), ("Doppelklick", "Wort auswählen / Kommentar bearbeiten"), ("Rechtsklick", "Kontextmenü"), ("Esc", "Auswahl aufheben")]),
        ];
        let bx = gtk::Box::new(gtk::Orientation::Vertical, 18);
        for (title, items) in rows {
            let g = adw::PreferencesGroup::builder().title(title).build();
            for (k, v) in items {
                let r = adw::ActionRow::builder().title(v).build();
                r.add_suffix(&gtk::Label::builder().label(k).css_classes(["dim-label", "monospace"]).build());
                g.add(&r);
            }
            bx.append(&g);
        }
        let sw = gtk::ScrolledWindow::builder().child(&bx).propagate_natural_height(true).max_content_height(520).hscrollbar_policy(gtk::PolicyType::Never).build();
        let dlg = adw::AlertDialog::builder().heading("Tastenkürzel").extra_child(&sw).build();
        dlg.add_response("close", "Schließen");
        dlg.present(Some(&self.window));
    }

    fn confirm_delete_pages(self: &Rc<Self>, doc: &Rc<Doc>) {
        let pages = doc.target_pages();
        let what = if pages.len() == 1 { format!("Seite {}", pages[0] + 1) } else { format!("{} Seiten", pages.len()) };
        let dlg = adw::AlertDialog::builder()
            .heading(format!("{what} löschen?"))
            .body("Das lässt sich mit Strg+Z rückgängig machen.")
            .close_response("cancel")
            .default_response("delete")
            .build();
        dlg.add_responses(&[("cancel", "Abbrechen"), ("delete", "Löschen")]);
        dlg.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
        let d = doc.clone();
        dlg.connect_response(None, move |_, r| {
            if r == "delete" {
                d.thumb_sel.unselect_all();
                d.edit(Edit::DeletePages { pages: pages.clone() });
            }
        });
        dlg.present(Some(&self.window));
    }

    fn confirm_redact(self: &Rc<Self>, doc: &Rc<Doc>) {
        let dlg = adw::AlertDialog::builder()
            .heading("Schwärzungen anwenden?")
            .body("Text, Bilder und Grafiken unter allen Schwärzungsmarkierungen werden dauerhaft aus dem Dokument entfernt. Nach dem Speichern ist das nicht mehr umkehrbar.")
            .close_response("cancel")
            .default_response("apply")
            .build();
        dlg.add_responses(&[("cancel", "Abbrechen"), ("apply", "Anwenden")]);
        dlg.set_response_appearance("apply", adw::ResponseAppearance::Destructive);
        let d = doc.clone();
        dlg.connect_response(None, move |_, r| {
            if r == "apply" {
                d.edit(Edit::ApplyRedactions);
            }
        });
        dlg.present(Some(&self.window));
    }
}

fn labeled(label: &str, w: &impl IsA<gtk::Widget>) -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    b.append(&gtk::Label::builder().label(label).css_classes(["dim-label"]).build());
    b.append(w);
    b
}

fn build_main_menu() -> gio::Menu {
    let m = gio::Menu::new();
    let s = gio::Menu::new();
    s.append(Some("Öffnen…"), Some("win.open"));
    s.append(Some("Speichern"), Some("win.save"));
    s.append(Some("Speichern unter…"), Some("win.save-as"));
    s.append(Some("Mit Passwort speichern…"), Some("win.save-protected"));
    s.append(Some("Drucken…"), Some("win.print"));
    m.append_section(None, &s);
    let p = gio::Menu::new();
    p.append(Some("Seite nach links drehen"), Some("win.rotate-left"));
    p.append(Some("Seite nach rechts drehen"), Some("win.rotate-right"));
    p.append(Some("Leere Seite einfügen"), Some("win.insert-blank"));
    p.append(Some("PDF einfügen…"), Some("win.insert-pdf"));
    p.append(Some("Seiten exportieren…"), Some("win.export-pages"));
    p.append(Some("Seiten löschen"), Some("win.delete-pages"));
    m.append_submenu(Some("Seiten"), &p);
    let v = gio::Menu::new();
    v.append(Some("Seiten dunkel darstellen"), Some("win.dark-pages"));
    v.append(Some("Schwärzungen anwenden…"), Some("win.apply-redactions"));
    v.append(Some("Dokumenteigenschaften"), Some("win.properties"));
    m.append_section(None, &v);
    let a = gio::Menu::new();
    a.append(Some("Tastenkürzel"), Some("win.shortcuts"));
    a.append(Some("Über Folio"), Some("win.about"));
    m.append_section(None, &a);
    m
}

fn format_size(b: u64) -> String {
    if b > 1 << 20 {
        format!("{:.1} MB", b as f64 / (1 << 20) as f64)
    } else {
        format!("{:.0} KB", b as f64 / 1024.0)
    }
}

fn page_format(w: f32, h: f32) -> String {
    let (a, b) = (w.min(h), w.max(h));
    let name = [("A3", 842.0, 1191.0), ("A4", 595.0, 842.0), ("A5", 420.0, 595.0), ("Letter", 612.0, 792.0), ("Legal", 612.0, 1008.0)]
        .iter()
        .find(|(_, x, y)| (a - x).abs() < 4.0 && (b - y).abs() < 4.0)
        .map(|(n, _, _)| *n);
    let mm = format!("{:.0} × {:.0} mm", w / 72.0 * 25.4, h / 72.0 * 25.4);
    match name {
        Some(n) => format!("{n} ({mm})"),
        None => mm,
    }
}
