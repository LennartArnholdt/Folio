//! Ein geöffnetes Dokument (= ein Tab): Ansicht, Interaktion, Seitenleiste.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::Sender;

use adw::prelude::*;
use gtk::{gdk, gio, glib, graphene, gsk};

use crate::canvas::PageCanvas;
use crate::engine::{
    self, AnnotInfo, Cmd, DocInfo, Edit, Event, Markup, PageMeta, Point, Quad, Rect, Rgb, Shape,
    TextChar, WidgetType,
};

const GAP: f64 = 14.0;
const MARGIN: f64 = 18.0;
const THUMB_W: f64 = 116.0;
pub const MIN_ZOOM: f64 = 0.1;
pub const MAX_ZOOM: f64 = 16.0;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Tool {
    Select,
    Highlight,
    Underline,
    StrikeOut,
    Pen,
    Text,
    Note,
    Rect,
    Ellipse,
    Line,
    Arrow,
    Redact,
    Image,
}

impl Tool {
    fn markup(self) -> Option<Markup> {
        match self {
            Tool::Highlight => Some(Markup::Highlight),
            Tool::Underline => Some(Markup::Underline),
            Tool::StrikeOut => Some(Markup::StrikeOut),
            _ => None,
        }
    }
    fn uses_text(self) -> bool {
        matches!(self, Tool::Select) || self.markup().is_some()
    }
}

/// Werkzeug-Einstellungen, von allen Tabs eines Fensters geteilt
pub struct Tools {
    pub tool: Cell<Tool>,
    /// Farbe des aktuellen Werkzeugs (jedes Werkzeug merkt sich seine eigene)
    pub color: ToolColor,
    pub width: Cell<f32>,
    pub font_size: Cell<f32>,
    pub image: RefCell<Option<PathBuf>>,
    /// Pixelgröße des gewählten Bildes (für Klick-Platzierung)
    pub image_size: Cell<Option<(f32, f32)>>,
    /// Bild nur einmal platzieren (Strg+V), danach zurück zur Auswahl
    pub image_once: Cell<bool>,
    pub dark_pages: Cell<bool>,
}

impl Default for Tools {
    fn default() -> Self {
        Tools {
            tool: Cell::new(Tool::Select),
            color: ToolColor::default(),
            width: Cell::new(1.0),
            font_size: Cell::new(12.0),
            image: RefCell::new(None),
            image_size: Cell::new(None),
            image_once: Cell::new(false),
            dark_pages: Cell::new(false),
        }
    }
}

/// Farben je Werkzeug, mit sinnvollen Voreinstellungen
pub struct ToolColor {
    tool: Rc<Cell<Tool>>,
    map: RefCell<HashMap<Tool, Rgb>>,
}

impl Default for ToolColor {
    fn default() -> Self {
        ToolColor { tool: Rc::new(Cell::new(Tool::Select)), map: RefCell::new(HashMap::new()) }
    }
}

impl ToolColor {
    fn default_for(t: Tool) -> Rgb {
        match t {
            Tool::Highlight | Tool::Note | Tool::Select => Rgb(0.98, 0.83, 0.1),
            Tool::Underline => Rgb(0.2, 0.5, 0.95),
            Tool::Text | Tool::Pen => Rgb(0.0, 0.0, 0.0),
            _ => Rgb(0.88, 0.15, 0.15),
        }
    }
    pub fn get(&self) -> Rgb {
        self.for_tool(self.tool.get())
    }
    pub fn for_tool(&self, t: Tool) -> Rgb {
        self.map.borrow().get(&t).copied().unwrap_or_else(|| Self::default_for(t))
    }
    pub fn set(&self, c: Rgb) {
        self.map.borrow_mut().insert(self.tool.get(), c);
    }
    pub fn set_tool(&self, t: Tool) {
        self.tool.set(t);
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Fit {
    Width,
    Page,
}

#[derive(Clone, Copy, Debug, Default)]
struct PR {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

struct Tex {
    scale: f32,
    stale: bool,
    t: gdk::Texture,
}

#[derive(Default)]
struct Search {
    query: String,
    id: u64,
    hits: Vec<(usize, Quad)>,
    cur: Option<usize>,
    done: bool,
}

#[derive(Clone, Copy)]
struct TextSel {
    page: usize,
    a: usize,
    b: usize,
}

#[derive(Default)]
enum Drag {
    #[default]
    None,
    /// Klick/Ziehen im Auswahlwerkzeug, Entscheidung fällt beim Loslassen
    Text { page: usize, start: Point, cur: Point, moved: bool },
    Ink { page: usize, pts: Vec<Point>, color: Rgb },
    /// Radieren mit dem Stift: getroffene Freihand-Annotationen sammeln
    /// Radieren: was berührt wird, verschwindet sofort (lokal)
    Erase { page: usize, at: Point, removed: Vec<(usize, Stroke)>, annots: Vec<(usize, usize, usize)> },
    Box { page: usize, a: Point, b: Point },
    Move { page: usize, idx: usize, start: Point, cur: Point },
    Pan { h: f64, v: f64 },
}

/// Freihand-Strich, der noch nicht im PDF ist
#[derive(Clone)]
struct Stroke {
    id: u64,
    page: usize,
    pts: Vec<Point>,
    color: Rgb,
    width: f32,
}

/// Gespeicherte Freihand-Annotation zum Zeichnen
struct InkAnnot {
    idx: usize,
    strokes: Vec<Vec<Point>>,
    color: Rgb,
    width: f32,
    opacity: f32,
}

/// Lokaler Stift-Schritt (für Strg+Z vor der Übernahme)
enum InkOp {
    Add(u64),
    /// entfernte wartende Striche (ursprüngliche Position) und radierte
    /// gespeicherte Annotationen
    Erase { removed: Vec<(usize, Stroke)>, annots: Vec<(usize, usize, usize)> },
}

#[derive(Default)]
struct State {
    info: Option<DocInfo>,
    version: u64,
    /// Gerade abgeschlossene Striche, bis die neu gerenderte Seite da ist
    /// (sonst verschwinden sie kurz): (Seite, Version davor, Punkte, Farbe, Breite)
    ghosts: Vec<(u64, Stroke)>,
    /// Striche, die noch nicht im PDF sind. Sie werden erst übernommen,
    /// wenn gespeichert oder etwas anderes bearbeitet wird.
    ink_pending: Vec<Stroke>,
    /// Radierte, aber noch nicht gelöschte Freihand-Annotationen (Seite, Index)
    /// (Seite, Annotation, Strich)
    ink_erased: Vec<(usize, usize, usize)>,
    /// Gelöschte Annotationen ausblenden, bis die neuen Seitendaten da sind:
    /// (Seite, Version vor dem Löschen, Index)
    ink_hidden: Vec<(usize, u64, usize)>,
    /// Lokale Schritte für Strg+Z vor der Übernahme
    ink_undo: Vec<InkOp>,
    /// Freihand-Annotationen je Seite zum Zeichnen: (Version, Annotationen)
    ink_cache: HashMap<usize, (u64, Vec<InkAnnot>)>,
    ink_seq: u64,
    zoom: f64,
    fit: Option<Fit>,
    layout: Vec<PR>,
    content: (f64, f64),
    view: (f64, f64),
    tex: HashMap<usize, Tex>,
    pending: HashMap<usize, f32>,
    thumbs: HashMap<usize, gdk::Texture>,
    thumb_stale: HashSet<usize>,
    thumb_pending: HashSet<usize>,
    meta: HashMap<usize, PageMeta>,
    meta_pending: HashSet<usize>,
    text: HashMap<usize, Vec<TextChar>>,
    text_pending: HashSet<usize>,
    search: Search,
    sel: Option<TextSel>,
    annot_sel: Option<(usize, usize)>,
    current: usize,
    /// Scroll-Ziel, das nach dem nächsten Layout angewendet wird
    pending_scroll: Option<(usize, f64)>,
    /// Layout muss neu berechnet werden (Dokument/Zoom-Modus geändert)
    layout_dirty: bool,
}


thread_local! {
    /// Alle offenen Dokumente, damit Seiten zwischen Tabs gezogen werden können
    static DOCS: RefCell<HashMap<u64, std::rc::Weak<Doc>>> = RefCell::new(HashMap::new());
    static NEXT_ID: Cell<u64> = const { Cell::new(1) };
}

const DRAG_PREFIX: &str = "folio-pages:";

/// Drag-Inhalt: "folio-pages:<dok-id>:<seite>,<seite>,…"
fn encode_drag(id: u64, pages: &[usize]) -> String {
    let ps: Vec<String> = pages.iter().map(|p| p.to_string()).collect();
    format!("{DRAG_PREFIX}{id}:{}", ps.join(","))
}

fn decode_drag(s: &str) -> Option<(u64, Vec<usize>)> {
    let (id, ps) = s.strip_prefix(DRAG_PREFIX)?.split_once(':')?;
    let pages = ps.split(',').filter_map(|p| p.parse().ok()).collect::<Vec<usize>>();
    Some((id.parse().ok()?, pages))
}

pub struct Doc {
    pub id: u64,
    pub root: adw::OverlaySplitView,
    pub canvas: PageCanvas,
    pub scroller: gtk::ScrolledWindow,
    pub path: RefCell<Option<PathBuf>>,
    pub engine: Sender<Cmd>,
    pub tools: Rc<Tools>,
    st: RefCell<State>,
    /// Taste, mit der der Stift gerade aufgesetzt ist (0 = keiner)
    pen_btn: Cell<u32>,
    drag: RefCell<Drag>,
    thumb_list: gtk::ListView,
    thumb_model: gtk::StringList,
    pub thumb_sel: gtk::MultiSelection,
    thumb_pics: RefCell<HashMap<usize, gtk::Picture>>,
    outline_box: gtk::ListBox,
    sidebar_stack: gtk::Stack,
    sidebar_switcher: gtk::StackSwitcher,
    search_seq: Cell<u64>,
    /// Benachrichtigung an das Fenster (Titel, Seitenzahl, Undo …)
    pub on_change: RefCell<Option<Rc<dyn Fn()>>>,
    pub on_toast: RefCell<Option<Rc<dyn Fn(&str)>>>,
    pub on_password: RefCell<Option<Rc<dyn Fn(bool)>>>,
    pub on_opened: RefCell<Option<Rc<dyn Fn(bool)>>>,
    pub on_saved: RefCell<Option<Rc<dyn Fn()>>>,
    pub on_search: RefCell<Option<Rc<dyn Fn()>>>,
}

fn rgba(r: f32, g: f32, b: f32, a: f32) -> gdk::RGBA {
    gdk::RGBA::new(r, g, b, a)
}

fn grect(x: f64, y: f64, w: f64, h: f64) -> graphene::Rect {
    graphene::Rect::new(x as f32, y as f32, w as f32, h as f32)
}

fn quad_bbox(q: &Quad) -> Rect {
    let xs = [q.ul.x, q.ur.x, q.ll.x, q.lr.x];
    let ys = [q.ul.y, q.ur.y, q.ll.y, q.lr.y];
    Rect {
        x0: xs.iter().cloned().fold(f32::MAX, f32::min),
        y0: ys.iter().cloned().fold(f32::MAX, f32::min),
        x1: xs.iter().cloned().fold(f32::MIN, f32::max),
        y1: ys.iter().cloned().fold(f32::MIN, f32::max),
    }
}

fn in_rect(r: &Rect, p: Point, pad: f32) -> bool {
    p.x >= r.x0 - pad && p.x <= r.x1 + pad && p.y >= r.y0 - pad && p.y <= r.y1 + pad
}

fn norm_rect(a: Point, b: Point) -> Rect {
    Rect { x0: a.x.min(b.x), y0: a.y.min(b.y), x1: a.x.max(b.x), y1: a.y.max(b.y) }
}

impl Doc {
    pub fn new(tools: Rc<Tools>, events: async_channel::Receiver<Event>, engine: Sender<Cmd>) -> Rc<Doc> {
        let canvas = PageCanvas::default();
        let scroller = gtk::ScrolledWindow::builder()
            .child(&canvas)
            .hexpand(true)
            .vexpand(true)
            .build();

        // Seitenleiste: Miniaturen + Inhaltsverzeichnis
        let thumb_model = gtk::StringList::new(&[]);
        let thumb_sel = gtk::MultiSelection::new(Some(thumb_model.clone()));
        let thumb_list = gtk::ListView::new(Some(thumb_sel.clone()), None::<gtk::ListItemFactory>);
        thumb_list.set_single_click_activate(false);
        thumb_list.add_css_class("navigation-sidebar");
        let thumb_scroll = gtk::ScrolledWindow::builder()
            .child(&thumb_list)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .build();

        let outline_box = gtk::ListBox::new();
        outline_box.add_css_class("navigation-sidebar");
        let outline_scroll = gtk::ScrolledWindow::builder()
            .child(&outline_box)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .build();

        let sidebar_stack = gtk::Stack::new();
        sidebar_stack.add_titled(&thumb_scroll, Some("thumbs"), "Seiten");
        sidebar_stack.add_titled(&outline_scroll, Some("outline"), "Inhalt");
        let switcher = gtk::StackSwitcher::builder().stack(&sidebar_stack).halign(gtk::Align::Center).build();
        let side = gtk::Box::new(gtk::Orientation::Vertical, 6);
        side.set_margin_top(6);
        side.append(&switcher);
        side.append(&sidebar_stack);

        let root = adw::OverlaySplitView::builder()
            .sidebar(&side)
            .content(&scroller)
            .min_sidebar_width(150.0)
            .max_sidebar_width(220.0)
            .show_sidebar(true)
            .build();

        let id = NEXT_ID.with(|n| {
            let v = n.get();
            n.set(v + 1);
            v
        });
        let doc = Rc::new(Doc {
            id,
            root,
            canvas,
            scroller,
            path: RefCell::new(None),
            engine,
            tools,
            st: RefCell::new(State { zoom: 1.0, fit: Some(Fit::Width), version: 0, ..Default::default() }),
            drag: RefCell::new(Drag::None),
            pen_btn: Cell::new(0),
            thumb_list,
            thumb_model,
            thumb_sel,
            thumb_pics: RefCell::new(HashMap::new()),
            outline_box,
            sidebar_stack,
            sidebar_switcher: switcher.clone(),
            search_seq: Cell::new(0),
            on_change: RefCell::new(None),
            on_toast: RefCell::new(None),
            on_password: RefCell::new(None),
            on_opened: RefCell::new(None),
            on_saved: RefCell::new(None),
            on_search: RefCell::new(None),
        });
        DOCS.with(|m| m.borrow_mut().insert(id, Rc::downgrade(&doc)));
        doc.setup_canvas();
        doc.setup_thumbs();
        doc.setup_outline();

        // Engine-Events auf dem GTK-Hauptthread verarbeiten
        let weak = Rc::downgrade(&doc);
        glib::spawn_future_local(async move {
            while let Ok(ev) = events.recv().await {
                let Some(doc) = weak.upgrade() else { break };
                doc.handle_event(ev);
            }
        });
        doc
    }

    pub fn open(&self, path: PathBuf, password: Option<String>) {
        *self.path.borrow_mut() = Some(path.clone());
        self.send(Cmd::Open { path, password });
    }

    /// Seiten aus einem Drag ablegen: im selben Dokument verschieben, aus
    /// einem anderen Tab kopieren. `at` = Einfügeposition.
    pub fn drop_pages(&self, s: &str, at: usize) -> bool {
        let Some((src_id, pages)) = decode_drag(s) else { return false };
        if pages.is_empty() {
            return false;
        }
        if src_id == self.id {
            let mut sorted = pages.clone();
            sorted.sort_unstable();
            let contiguous = sorted.windows(2).all(|w| w[1] == w[0] + 1);
            // an dieselbe Stelle abgelegt -> nichts zu tun
            if contiguous && at >= sorted[0] && at <= sorted[sorted.len() - 1] + 1 {
                return true;
            }
            self.thumb_sel.unselect_all();
            self.edit(Edit::MovePages { pages, to: at });
            return true;
        }
        let Some(src) = DOCS.with(|m| m.borrow().get(&src_id).and_then(|w| w.upgrade())) else {
            return false;
        };
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = glib::user_runtime_dir().join(format!("folio-drag-{}-{n}.pdf", std::process::id()));
        let (tx, rx) = std::sync::mpsc::channel();
        src.send(Cmd::ExportSync { pages: pages.clone(), path: path.clone(), reply: tx });
        if rx.recv_timeout(std::time::Duration::from_secs(15)) != Ok(true) {
            self.toast("Seiten konnten nicht übernommen werden");
            return false;
        }
        self.edit(Edit::InsertPdf { at, path, temp: true });
        let what = if pages.len() == 1 { "1 Seite".to_string() } else { format!("{} Seiten", pages.len()) };
        self.toast(&format!("{what} aus „{}“ eingefügt", src.file_name()));
        true
    }

    pub fn send(&self, c: Cmd) {
        match c {
            Cmd::Render { .. } | Cmd::Retain { .. } | Cmd::PageMeta { .. } | Cmd::PageText { .. } | Cmd::Search { .. } => {}
            Cmd::Undo if !self.st.borrow().ink_undo.is_empty() => {
                self.undo_ink();
                return;
            }
            _ => self.flush_ink(),
        }
        let _ = self.engine.send(c);
    }

    /// Wartende Striche als Freihand-Annotationen ins PDF übernehmen
    /// (gleiche Seite/Farbe/Breite = eine Annotation, ein Rückgängig-Schritt)
    pub fn flush_ink(&self) {
        let mut st = self.st.borrow_mut();
        let pending = std::mem::take(&mut st.ink_pending);
        let erased = std::mem::take(&mut st.ink_erased);
        st.ink_undo.clear();
        if pending.is_empty() && erased.is_empty() {
            return;
        }
        let v = st.version;
        // Radierte Striche: Annotation kürzen oder ganz löschen. Erst kürzen,
        // dann löschen (bestehende Indizes), dann Neues anhängen.
        let mut targets: Vec<(usize, usize)> = erased.iter().map(|e| (e.0, e.1)).collect();
        targets.sort_unstable();
        targets.dedup();
        let mut cmds = Vec::new();
        let mut deletes: Vec<(usize, usize)> = Vec::new();
        for (page, idx) in targets {
            let Some(a) = st.ink_cache.get(&page).and_then(|c| c.1.iter().find(|a| a.idx == idx)) else { continue };
            let rest: Vec<Vec<Point>> = a
                .strokes
                .iter()
                .enumerate()
                .filter(|(si, _)| !erased.contains(&(page, idx, *si)))
                .map(|(_, s)| s.clone())
                .collect();
            let (color, width) = (a.color, a.width);
            st.ink_hidden.push((page, v, idx));
            if rest.is_empty() {
                deletes.push((page, idx));
            } else {
                // Rest weiter anzeigen, bis die neuen Seitendaten da sind
                for pts in &rest {
                    st.ghosts.push((v, Stroke { id: 0, page, pts: pts.clone(), color, width }));
                }
                cmds.push(Edit::SetInkStrokes { page, idx, strokes: rest });
            }
        }
        let mut pages: Vec<usize> = deletes.iter().map(|d| d.0).collect();
        pages.dedup();
        for page in pages {
            let idxs = deletes.iter().filter(|d| d.0 == page).map(|d| d.1).collect();
            cmds.push(Edit::DeleteAnnots { page, idxs });
        }
        let mut groups: Vec<(usize, Rgb, f32, Vec<Vec<Point>>)> = Vec::new();
        for s in pending {
            match groups.iter_mut().find(|g| g.0 == s.page && g.1 == s.color && g.2 == s.width) {
                Some(g) => g.3.push(s.pts.clone()),
                None => groups.push((s.page, s.color, s.width, vec![s.pts.clone()])),
            }
            st.ghosts.push((v, s));
        }
        for (page, color, width, strokes) in groups {
            cmds.push(Edit::AddInk { page, strokes, color, width, opacity: 1.0 });
        }
        drop(st);
        for e in cmds {
            let _ = self.engine.send(Cmd::Edit(e));
        }
    }

    /// Letzten lokalen Stift-Schritt zurücknehmen
    fn undo_ink(&self) {
        let mut st = self.st.borrow_mut();
        match st.ink_undo.pop() {
            Some(InkOp::Add(id)) => st.ink_pending.retain(|s| s.id != id),
            Some(InkOp::Erase { removed, annots }) => {
                for (pos, s) in removed {
                    let pos = pos.min(st.ink_pending.len());
                    st.ink_pending.insert(pos, s);
                }
                st.ink_erased.retain(|e| !annots.contains(e));
            }
            None => {}
        }
        drop(st);
        self.canvas.queue_draw();
        self.notify();
    }

    pub fn edit(&self, e: Edit) {
        self.send(Cmd::Edit(e));
    }

    fn notify(&self) {
        if let Some(f) = self.on_change.borrow().clone() {
            f();
        }
    }

    pub fn toast(&self, msg: &str) {
        if let Some(f) = self.on_toast.borrow().clone() {
            f(msg);
        }
    }

    // ---------- Abfragen für das Fenster ----------

    pub fn title(&self) -> String {
        let st = self.st.borrow();
        let t = st.info.as_ref().map(|i| i.meta.title.trim().to_string()).unwrap_or_default();
        let file = self
            .path
            .borrow()
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Neues Dokument".into());
        if t.is_empty() || t.len() > 80 { file } else { format!("{t} — {file}") }
    }
    pub fn file_name(&self) -> String {
        self.path
            .borrow()
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Dokument".into())
    }
    pub fn page_count(&self) -> usize {
        self.st.borrow().info.as_ref().map(|i| i.pages.len()).unwrap_or(0)
    }
    pub fn current_page(&self) -> usize {
        self.st.borrow().current
    }
    pub fn zoom(&self) -> f64 {
        self.st.borrow().zoom
    }
    pub fn is_dirty(&self) -> bool {
        let st = self.st.borrow();
        !st.ink_undo.is_empty() || st.info.as_ref().is_some_and(|i| i.dirty)
    }
    pub fn can_undo(&self) -> bool {
        let st = self.st.borrow();
        !st.ink_undo.is_empty() || st.info.as_ref().is_some_and(|i| i.can_undo)
    }
    pub fn can_redo(&self) -> bool {
        self.st.borrow().info.as_ref().is_some_and(|i| i.can_redo)
    }
    pub fn info(&self) -> Option<DocInfo> {
        self.st.borrow().info.clone()
    }
    pub fn search_status(&self) -> (usize, Option<usize>, bool) {
        let st = self.st.borrow();
        (st.search.hits.len(), st.search.cur, st.search.done)
    }
    pub fn has_annot_selection(&self) -> bool {
        self.st.borrow().annot_sel.is_some()
    }
    pub fn sidebar_visible(&self) -> bool {
        self.root.shows_sidebar()
    }
    pub fn set_sidebar_visible(&self, v: bool) {
        self.root.set_show_sidebar(v);
    }

    /// Seiten, auf die sich Seitenbefehle beziehen: Auswahl in der
    /// Seitenleiste, sonst die aktuelle Seite.
    pub fn target_pages(&self) -> Vec<usize> {
        let mut v = vec![];
        if self.root.shows_sidebar() {
            let bs = self.thumb_sel.selection();
            for i in 0..bs.size() {
                v.push(bs.nth(i as u32) as usize);
            }
        }
        if v.is_empty() {
            v.push(self.current_page());
        }
        v
    }

    // ---------- Engine-Events ----------

    fn handle_event(self: &Rc<Self>, ev: Event) {
        match ev {
            Event::NeedPassword { retry } => {
                if let Some(f) = self.on_password.borrow().clone() {
                    f(retry);
                }
            }
            Event::OpenFailed(e) => {
                self.toast(&format!("Konnte Datei nicht öffnen: {e}"));
                if let Some(f) = self.on_opened.borrow().clone() {
                    f(false);
                }
            }
            Event::Opened(info) => {
                self.set_info(info, None);
                self.rebuild_outline();
                if let Some(f) = self.on_opened.borrow().clone() {
                    f(true);
                }
            }
            Event::Changed { info, pages } => {
                let structural = pages.is_none();
                self.set_info(info, pages);
                if structural {
                    self.rebuild_outline();
                }
            }
            Event::Rendered { page, scale, version, thumb, bmp } => {
                let tex: gdk::Texture = gdk::MemoryTexture::new(
                    bmp.w,
                    bmp.h,
                    gdk::MemoryFormat::R8g8b8,
                    &glib::Bytes::from_owned(bmp.data),
                    bmp.stride,
                )
                .upcast();
                let mut st = self.st.borrow_mut();
                if version != st.version {
                    return;
                }
                if thumb {
                    st.thumb_pending.remove(&page);
                    st.thumb_stale.remove(&page);
                    st.thumbs.insert(page, tex.clone());
                    drop(st);
                    if let Some(p) = self.thumb_pics.borrow().get(&page) {
                        p.set_paintable(Some(&tex));
                    }
                } else {
                    if st.pending.get(&page) == Some(&scale) {
                        st.pending.remove(&page);
                    }
                    st.tex.insert(page, Tex { scale, stale: false, t: tex });
                    drop(st);
                    self.canvas.queue_draw();
                }
            }
            Event::PageMeta { page, version, meta } => {
                let mut st = self.st.borrow_mut();
                st.meta_pending.remove(&page);
                if version == st.version {
                    let inks = meta
                        .annots
                        .iter()
                        .filter(|a| !a.ink.is_empty())
                        .map(|a| InkAnnot { idx: a.idx, strokes: a.ink.clone(), color: a.ink_style.0, width: a.ink_style.1, opacity: a.ink_style.2 })
                        .collect();
                    st.ink_cache.insert(page, (version, inks));
                    // jetzt im PDF bzw. gelöscht: Platzhalter aufräumen
                    st.ghosts.retain(|g| !(g.1.page == page && version > g.0));
                    st.ink_hidden.retain(|h| !(h.0 == page && version > h.1));
                    st.meta.insert(page, meta);
                }
                drop(st);
                self.canvas.queue_draw();
            }
            Event::PageText { page, version, chars } => {
                let mut st = self.st.borrow_mut();
                st.text_pending.remove(&page);
                if version == st.version {
                    st.text.insert(page, chars);
                }
                drop(st);
                // Eine laufende Textauswahl kann jetzt ausgewertet werden
                self.update_text_drag();
                self.canvas.queue_draw();
            }
            Event::SearchHits { id, page, quads } => {
                let mut st = self.st.borrow_mut();
                if id != st.search.id {
                    return;
                }
                let first = st.search.hits.is_empty();
                st.search.hits.extend(quads.into_iter().map(|q| (page, q)));
                drop(st);
                if first {
                    self.search_step(true);
                }
                self.canvas.queue_draw();
                if let Some(f) = self.on_search.borrow().clone() {
                    f();
                }
            }
            Event::SearchDone { id } => {
                let mut st = self.st.borrow_mut();
                if id == st.search.id {
                    st.search.done = true;
                }
                drop(st);
                if let Some(f) = self.on_search.borrow().clone() {
                    f();
                }
            }
            Event::Saved { path } => {
                *self.path.borrow_mut() = Some(path.clone());
                let name = path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
                self.toast(&format!("„{name}“ gespeichert"));
                if let Some(f) = self.on_saved.borrow().clone() {
                    f();
                }
                self.notify();
            }
            Event::Exported { path } => {
                let name = path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
                self.toast(&format!("Seiten als „{name}“ exportiert"));
            }
            Event::Error(e) => {
                let mut st = self.st.borrow_mut();
                st.ghosts.clear();
                st.ink_hidden.clear();
                drop(st);
                self.canvas.queue_draw();
                self.toast(&e)
            }
        }
    }

    fn set_info(self: &Rc<Self>, info: DocInfo, pages: Option<Vec<usize>>) {
        let mut st = self.st.borrow_mut();
        let first = st.info.is_none();
        let n_old = st.info.as_ref().map(|i| i.pages.len()).unwrap_or(0);
        let n = info.pages.len();
        st.version = info.version;
        st.pending.clear();
        st.thumb_pending.clear();
        st.meta_pending.clear();
        st.text_pending.clear();
        match &pages {
            None => {
                // Struktur geändert: alle Seiten veraltet, Zuordnung unsicher
                for t in st.tex.values_mut() {
                    t.stale = true;
                }
                st.tex.retain(|&p, _| p < n);
                let all: Vec<usize> = st.thumbs.keys().copied().collect();
                st.thumb_stale.extend(all);
                st.meta.clear();
                st.text.clear();
                // Seitennummern können sich verschoben haben
                st.ink_cache.clear();
                st.ghosts.clear();
                st.ink_hidden.clear();
                st.sel = None;
                st.annot_sel = None;
                st.search.hits.clear();
                st.search.cur = None;
            }
            Some(ps) => {
                for p in ps {
                    if let Some(t) = st.tex.get_mut(p) {
                        t.stale = true;
                    }
                    st.thumb_stale.insert(*p);
                    st.meta.remove(p);
                    st.text.remove(p);
                    if st.annot_sel.is_some_and(|(ap, _)| ap == *p) {
                        st.annot_sel = None;
                    }
                }
            }
        }
        st.info = Some(info);
        st.layout_dirty = true;
        if st.current >= n {
            st.current = n.saturating_sub(1);
        }
        drop(st);

        if first || n != n_old || pages.is_none() {
            // Miniaturliste neu aufbauen
            let items: Vec<String> = (1..=n).map(|i| i.to_string()).collect();
            let refs: Vec<&str> = items.iter().map(|s| s.as_str()).collect();
            self.thumb_model.splice(0, self.thumb_model.n_items(), &refs);
            if !first {
                // Sichtbare Miniaturen sofort neu anfordern
                let pics: Vec<usize> = self.thumb_pics.borrow().keys().copied().collect();
                for p in pics {
                    self.request_thumb(p);
                }
            }
        } else if let Some(ps) = &pages {
            for &p in ps {
                if self.thumb_pics.borrow().contains_key(&p) {
                    self.request_thumb(p);
                }
            }
        }
        if !self.st.borrow().search.query.is_empty() && pages.is_none() {
            let q = self.st.borrow().search.query.clone();
            self.search(&q);
        }
        self.canvas.queue_allocate();
        self.canvas.queue_draw();
        self.notify();
    }

    // ---------- Layout & Zoom ----------

    fn relayout(&self, st: &mut State) {
        let Some(info) = &st.info else { return };
        let (vw, vh) = st.view;
        let maxw = info.pages.iter().map(|p| p.w).fold(1.0, f32::max) as f64;
        let maxh = info.pages.iter().map(|p| p.h).fold(1.0, f32::max) as f64;
        match st.fit {
            Some(Fit::Width) => st.zoom = ((vw - 2.0 * MARGIN) / maxw).clamp(MIN_ZOOM, MAX_ZOOM),
            // Größte Seite als Maßstab: unabhängig von der aktuellen Seite,
            // sonst entsteht eine Rückkopplung Zoom -> aktuelle Seite -> Zoom
            Some(Fit::Page) => {
                st.zoom = ((vw - 2.0 * MARGIN) / maxw).min((vh - 2.0 * MARGIN) / maxh).clamp(MIN_ZOOM, MAX_ZOOM)
            }
            _ => {}
        }
        let z = st.zoom;
        let cw = (maxw * z + 2.0 * MARGIN).max(vw);
        let mut y = MARGIN;
        let mut layout = Vec::with_capacity(info.pages.len());
        for p in &info.pages {
            let w = (p.w as f64 * z).round();
            let h = (p.h as f64 * z).round();
            layout.push(PR { x: ((cw - w) / 2.0).round(), y, w, h });
            y += h + GAP;
        }
        st.layout = layout;
        st.content = (cw, y - GAP + MARGIN);
    }

    fn on_alloc(&self, w: i32, h: i32) {
        let mut st = self.st.borrow_mut();
        let old_view = st.view;
        st.view = (w as f64, h as f64);
        let size_changed = old_view != st.view;
        // GTK alloziert auch ohne Größenänderung neu (z. B. wenn sich die
        // Seitenzahl in der Kopfleiste ändert). Dann nichts anfassen, sonst
        // springt die Scrollposition beim Scrollen -> Flackern.
        if !size_changed && st.pending_scroll.is_none() && !st.layout_dirty && !st.layout.is_empty() {
            return;
        }
        // Position relativ zur aktuellen Seite merken, damit Größenänderungen
        // (z. B. Seitenleiste ein/aus) nicht springen
        let anchor = if st.pending_scroll.is_none() && old_view.0 > 0.0 { self.anchor(&st) } else { None };
        let explicit = st.pending_scroll.is_some();
        st.layout_dirty = false;
        let old_zoom = st.zoom;
        self.relayout(&mut st);
        if (st.zoom - old_zoom).abs() > 1e-6 {
            // Zoomanzeige aktualisieren, aber nicht mitten im Layout
            if let Some(f) = self.on_change.borrow().clone() {
                glib::idle_add_local_once(move || f());
            }
        }
        let target = st.pending_scroll.take().or(anchor);
        let (cw, ch) = st.content;
        // Sprung zu einer Seite: etwas Rand darüber lassen; Anker: exakt
        let pad = if explicit { MARGIN / 2.0 } else { 0.0 };
        let target_v = target.and_then(|(p, frac)| st.layout.get(p).map(|r| r.y + frac * r.h - pad));
        drop(st);
        if let Some(h_adj) = self.canvas.hadj() {
            let v = h_adj.value().min((cw - w as f64).max(0.0));
            h_adj.configure(v, 0.0, cw, 40.0, w as f64 * 0.9, w as f64);
        }
        if let Some(v_adj) = self.canvas.vadj() {
            let v = target_v.unwrap_or(v_adj.value()).clamp(0.0, (ch - h as f64).max(0.0));
            v_adj.configure(v, 0.0, ch, 40.0, h as f64 * 0.9, h as f64);
        }
    }

    /// (Seite, Anteil) der oberen Fensterkante
    fn anchor(&self, st: &State) -> Option<(usize, f64)> {
        let v = self.canvas.vadj()?.value();
        let i = st.layout.iter().position(|r| r.y + r.h + GAP > v)?;
        let r = st.layout[i];
        Some((i, (v - r.y) / r.h))
    }

    pub fn set_fit(&self, fit: Fit) {
        let mut st = self.st.borrow_mut();
        st.fit = Some(fit);
        st.layout_dirty = true;
        drop(st);
        self.canvas.queue_allocate();
        self.notify();
    }

    /// Zoomen mit einem festen Punkt (Fensterkoordinaten), der stehen bleibt
    pub fn set_zoom(&self, z: f64, at: Option<(f64, f64)>) {
        let z = z.clamp(MIN_ZOOM, MAX_ZOOM);
        let (hv, vv) = self.scroll();
        let mut st = self.st.borrow_mut();
        let (ax, ay) = at.unwrap_or((st.view.0 / 2.0, st.view.1 / 2.0));
        // Dokumentpunkt unter dem Anker (in Inhaltskoordinaten / altem Zoom)
        let old = st.zoom;
        let cx = hv + ax;
        let cy = vv + ay;
        let pi = st.layout.iter().position(|r| cy < r.y + r.h + GAP / 2.0).unwrap_or(st.layout.len().saturating_sub(1));
        let Some(r) = st.layout.get(pi).copied() else { return };
        let fx = (cx - r.x) / old;
        let fy = (cy - r.y) / old;
        st.zoom = z;
        st.fit = None;
        self.relayout(&mut st);
        let nr = st.layout[pi];
        let nh = nr.x + fx * z - ax;
        let nv = nr.y + fy * z - ay;
        let (cw, ch) = st.content;
        let (vw, vh) = st.view;
        drop(st);
        if let Some(a) = self.canvas.hadj() {
            a.configure(nh.clamp(0.0, (cw - vw).max(0.0)), 0.0, cw, 40.0, vw * 0.9, vw);
        }
        if let Some(a) = self.canvas.vadj() {
            a.configure(nv.clamp(0.0, (ch - vh).max(0.0)), 0.0, ch, 40.0, vh * 0.9, vh);
        }
        self.canvas.queue_draw();
        self.notify();
    }

    pub fn zoom_step(&self, factor: f64) {
        let z = self.zoom() * factor;
        // auf "glatte" Stufen einrasten
        let steps = [0.25, 0.33, 0.5, 0.67, 0.75, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0, 5.0, 6.0, 8.0, 12.0, 16.0];
        let cur = self.zoom();
        let next = if factor > 1.0 {
            steps.iter().copied().find(|s| *s > cur * 1.01).unwrap_or(z)
        } else {
            steps.iter().rev().copied().find(|s| *s < cur * 0.99).unwrap_or(z)
        };
        self.set_zoom(next, None);
    }

    fn scroll(&self) -> (f64, f64) {
        (
            self.canvas.hadj().map(|a| a.value()).unwrap_or(0.0),
            self.canvas.vadj().map(|a| a.value()).unwrap_or(0.0),
        )
    }

    pub fn goto_page(&self, page: usize, y: Option<f32>) {
        let mut st = self.st.borrow_mut();
        let Some(r) = st.layout.get(page).copied() else { return };
        let ps = st.info.as_ref().unwrap().pages[page];
        let v = match y {
            Some(y) => r.y + (y - ps.y0) as f64 * st.zoom - 20.0,
            None => r.y - MARGIN / 2.0,
        };
        st.current = page;
        if st.fit == Some(Fit::Page) {
            st.pending_scroll = Some((page, 0.0));
            drop(st);
            self.canvas.queue_allocate();
        } else {
            drop(st);
            if let Some(a) = self.canvas.vadj() {
                a.set_value(v);
            }
        }
        self.notify();
        self.sync_thumbs(page);
    }

    pub fn page_step(&self, d: i32) {
        let cur = self.current_page() as i32;
        let n = self.page_count() as i32;
        self.goto_page((cur + d).clamp(0, (n - 1).max(0)) as usize, None);
    }

    // ---------- Koordinaten ----------

    fn page_to_view(&self, st: &State, page: usize, p: Point) -> (f64, f64) {
        let (hv, vv) = self.scroll();
        let r = st.layout[page];
        let ps = st.info.as_ref().unwrap().pages[page];
        (r.x + (p.x - ps.x0) as f64 * st.zoom - hv, r.y + (p.y - ps.y0) as f64 * st.zoom - vv)
    }

    fn rect_to_view(&self, st: &State, page: usize, r: &Rect) -> graphene::Rect {
        let (x0, y0) = self.page_to_view(st, page, Point { x: r.x0, y: r.y0 });
        let (x1, y1) = self.page_to_view(st, page, Point { x: r.x1, y: r.y1 });
        grect(x0, y0, x1 - x0, y1 - y0)
    }

    /// Fensterpunkt -> (Seite, Seitenpunkt). Mit `page` wird auf diese Seite
    /// projiziert (für Ziehen über die Seitengrenze hinaus).
    fn view_to_page(&self, st: &State, x: f64, y: f64, page: Option<usize>) -> Option<(usize, Point)> {
        let info = st.info.as_ref()?;
        let (hv, vv) = self.scroll();
        let (cx, cy) = (x + hv, y + vv);
        let i = match page {
            Some(p) => p,
            None => st.layout.iter().position(|r| cx >= r.x && cx <= r.x + r.w && cy >= r.y && cy <= r.y + r.h)?,
        };
        let r = st.layout.get(i)?;
        let ps = info.pages[i];
        let mut px = (cx - r.x) / st.zoom + ps.x0 as f64;
        let mut py = (cy - r.y) / st.zoom + ps.y0 as f64;
        if page.is_some() {
            px = px.clamp(ps.x0 as f64, (ps.x0 + ps.w) as f64);
            py = py.clamp(ps.y0 as f64, (ps.y0 + ps.h) as f64);
        }
        Some((i, Point { x: px as f32, y: py as f32 }))
    }

    fn visible_range(&self, st: &State) -> Option<(usize, usize)> {
        let (_, vv) = self.scroll();
        let lo = st.layout.iter().position(|r| r.y + r.h >= vv)?;
        let hi = st.layout.iter().rposition(|r| r.y <= vv + st.view.1).unwrap_or(lo).max(lo);
        Some((lo, hi))
    }

    // ---------- Render-Anforderungen ----------

    fn surface_scale(&self) -> f64 {
        self.canvas
            .native()
            .and_then(|n| n.surface())
            .map(|s| s.scale())
            .unwrap_or_else(|| self.canvas.scale_factor() as f64)
    }

    fn request_visible(&self) {
        let ss = self.surface_scale();
        let mut st = self.st.borrow_mut();
        let Some((lo, hi)) = self.visible_range(&st) else { return };
        let n = st.layout.len();
        // eine Seite Vorlauf in beide Richtungen
        let (plo, phi) = (lo.saturating_sub(1), (hi + 1).min(n - 1));
        let scale = (st.zoom * ss) as f32;
        let version = st.version;
        let mut cmds = vec![Cmd::Retain { lo: plo, hi: phi }];
        // Mitte zuerst rendern: Engine arbeitet die zuletzt gesendeten zuerst ab
        let mut order: Vec<usize> = (plo..=phi).collect();
        let mid = (lo + hi) / 2;
        order.sort_by_key(|&p| std::cmp::Reverse((p as i64 - mid as i64).abs()));
        for p in order {
            let need = match st.tex.get(&p) {
                None => true,
                Some(t) => t.stale || ((t.scale - scale).abs() / scale) > 0.02,
            };
            if need && st.pending.get(&p) != Some(&scale) {
                st.pending.insert(p, scale);
                cmds.push(Cmd::Render { page: p, scale, version, thumb: false });
            }
            if !st.meta.contains_key(&p) && st.meta_pending.insert(p) {
                cmds.push(Cmd::PageMeta { page: p });
            }
        }
        // Speicher sparen: weit entfernte Seiten verwerfen
        let keep_lo = lo.saturating_sub(6);
        let keep_hi = hi + 6;
        st.tex.retain(|&p, _| p >= keep_lo && p <= keep_hi);
        st.pending.retain(|&p, _| p >= plo && p <= phi);
        // aktuelle Seite = Seite, die die Fenstermitte enthält
        let (_, vv) = self.scroll();
        let mid_y = vv + st.view.1 / 3.0;
        let cur = st.layout.iter().position(|r| r.y + r.h + GAP > mid_y).unwrap_or(lo);
        let changed = cur != st.current;
        st.current = cur;
        drop(st);
        for c in cmds {
            self.send(c);
        }
        if changed {
            self.notify();
            self.sync_thumbs(cur);
        }
    }

    /// Miniaturleiste folgt der aktuellen Seite
    fn sync_thumbs(&self, cur: usize) {
        for (p, pic) in self.thumb_pics.borrow().iter() {
            if *p == cur {
                pic.add_css_class("current");
            } else {
                pic.remove_css_class("current");
            }
        }
        if self.root.shows_sidebar() && self.thumb_sel.selection().size() <= 1 {
            self.thumb_list.scroll_to(cur as u32, gtk::ListScrollFlags::NONE, None);
        }
    }

    fn request_thumb(&self, page: usize) {
        let ss = self.surface_scale();
        let mut st = self.st.borrow_mut();
        let Some(info) = &st.info else { return };
        let Some(ps) = info.pages.get(page) else { return };
        let scale = (THUMB_W / ps.w as f64 * ss) as f32;
        let version = st.version;
        if st.thumb_pending.insert(page) {
            drop(st);
            self.send(Cmd::Render { page, scale, version, thumb: true });
        }
    }

    fn ensure_text(&self, page: usize) {
        let mut st = self.st.borrow_mut();
        if !st.text.contains_key(&page) && st.text_pending.insert(page) {
            drop(st);
            self.send(Cmd::PageText { page });
        }
    }

    // ---------- Zeichnen ----------

    fn draw(&self, s: &gtk::Snapshot) {
        self.request_visible();
        let st = self.st.borrow();
        let Some(_info) = &st.info else { return };
        let Some((lo, hi)) = self.visible_range(&st) else { return };
        let dark = self.tools.dark_pages.get();
        let accent = rgba(0.21, 0.52, 0.89, 1.0);

        for p in lo..=hi {
            let r = st.layout[p];
            let (hv, vv) = self.scroll();
            let vr = grect(r.x - hv, r.y - vv, r.w, r.h);
            // Schatten + Papier
            let rr = gsk::RoundedRect::from_rect(vr, 0.0);
            s.append_outset_shadow(&rr, &rgba(0.0, 0.0, 0.0, 0.25), 0.0, 1.0, 1.0, 4.0);
            let paper = if dark { rgba(0.12, 0.12, 0.13, 1.0) } else { rgba(1.0, 1.0, 1.0, 1.0) };
            s.append_color(&paper, &vr);
            if let Some(t) = st.tex.get(&p) {
                if dark {
                    // Helligkeit umkehren, Farbton behalten (GPU-seitig):
                    // c' = -H·c + k, H = Farbton-Drehung um 180° (wie CSS
                    // hue-rotate). Graphene multipliziert Zeilenvektoren,
                    // daher steht hier H transponiert.
                    let h = [[-0.574f32, 1.430, 0.144], [0.426, 0.430, 0.144], [0.426, 1.430, -0.856]];
                    let m = graphene::Matrix::from_float([
                        -h[0][0], -h[1][0], -h[2][0], 0.0, //
                        -h[0][1], -h[1][1], -h[2][1], 0.0, //
                        -h[0][2], -h[1][2], -h[2][2], 0.0, //
                        0.0, 0.0, 0.0, 1.0,
                    ]);
                    // Weiß -> fast Schwarz (0.1), Schwarz -> Weiß
                    let off = graphene::Vec4::new(1.1, 1.1, 1.1, 0.0);
                    s.push_color_matrix(&m, &off);
                }
                s.append_scaled_texture(&t.t, gsk::ScalingFilter::Trilinear, &vr);
                if dark {
                    s.pop();
                }
            }

            // Formularfelder hervorheben
            if let Some(meta) = st.meta.get(&p) {
                for w in &meta.widgets {
                    if w.readonly {
                        continue;
                    }
                    let gr = self.rect_to_view(&st, p, &w.rect);
                    s.append_color(&rgba(0.3, 0.55, 1.0, 0.10), &gr);
                }
            }
        }

        // Suchtreffer
        for (i, (p, q)) in st.search.hits.iter().enumerate() {
            if *p < lo || *p > hi {
                continue;
            }
            let gr = self.rect_to_view(&st, *p, &quad_bbox(q));
            let c = if st.search.cur == Some(i) { rgba(1.0, 0.5, 0.0, 0.55) } else { rgba(1.0, 0.85, 0.0, 0.35) };
            s.append_color(&c, &gr);
        }

        // Textauswahl
        if let Some(sel) = st.sel
            && let Some(chars) = st.text.get(&sel.page) {
                for q in line_quads(chars, sel.a.min(sel.b), sel.a.max(sel.b)) {
                    let gr = self.rect_to_view(&st, sel.page, &quad_bbox(&q));
                    s.append_color(&rgba(0.21, 0.52, 0.89, 0.30), &gr);
                }
            }

        // Ausgewählte Annotation
        if let Some((p, idx)) = st.annot_sel
            && let Some(a) = st.meta.get(&p).and_then(|m| m.annots.iter().find(|a| a.idx == idx)) {
                let mut r = a.rect;
                if let Drag::Move { page, idx: mi, start, cur } = &*self.drag.borrow()
                    && *page == p && *mi == idx {
                        let (dx, dy) = (cur.x - start.x, cur.y - start.y);
                        r = Rect { x0: r.x0 + dx, y0: r.y0 + dy, x1: r.x1 + dx, y1: r.y1 + dy };
                    }
                let gr = self.rect_to_view(&st, p, &r).inset_r(-3.0, -3.0);
                let rr = gsk::RoundedRect::from_rect(gr, 3.0);
                s.append_border(&rr, &[1.5; 4], &[accent; 4]);
            }

        // Vorschau beim Zeichnen
        let c = self.tools.color.get();
        let col = rgba(c.0, c.1, c.2, 1.0);
        let lw = (self.tools.width.get() as f64 * st.zoom).max(1.0) as f32;
        // Freihand: gespeicherte, gerade übernommene und wartende Striche
        let (vis_lo, vis_hi) = self.visible_range(&st).unwrap_or((1, 0));
        let vis = |p: usize| p + 1 >= vis_lo && p <= vis_hi + 1;
        for (&page, (v, annots)) in st.ink_cache.iter().filter(|(p, _)| vis(**p)) {
            for a in annots {
                if st.ink_hidden.iter().any(|h| h.0 == page && h.2 == a.idx && *v <= h.1) {
                    continue;
                }
                if st.ink_erased.iter().any(|e| e.0 == page && e.1 == a.idx) {
                    let rest: Vec<Vec<Point>> = a
                        .strokes
                        .iter()
                        .enumerate()
                        .filter(|(si, _)| !st.ink_erased.contains(&(page, a.idx, *si)))
                        .map(|(_, s)| s.clone())
                        .collect();
                    self.draw_ink(s, &st, page, &rest, a.color, a.width, a.opacity);
                } else {
                    self.draw_ink(s, &st, page, &a.strokes, a.color, a.width, a.opacity);
                }
            }
        }
        for g in st.ghosts.iter().map(|g| &g.1).chain(st.ink_pending.iter()) {
            if vis(g.page) {
                self.draw_ink(s, &st, g.page, std::slice::from_ref(&g.pts), g.color, g.width, 1.0);
            }
        }
        match &*self.drag.borrow() {
            // Radierer zeigt sich über den Mauszeiger
            Drag::Erase { .. } => {}
            Drag::Ink { page, pts, color: c } if pts.len() > 1 => {
                let col = rgba(c.0, c.1, c.2, 1.0);
                let b = gsk::PathBuilder::new();
                let (x, y) = self.page_to_view(&st, *page, pts[0]);
                b.move_to(x as f32, y as f32);
                for pt in &pts[1..] {
                    let (x, y) = self.page_to_view(&st, *page, *pt);
                    b.line_to(x as f32, y as f32);
                }
                let stroke = gsk::Stroke::new(lw);
                stroke.set_line_cap(gsk::LineCap::Round);
                stroke.set_line_join(gsk::LineJoin::Round);
                s.append_stroke(&b.to_path(), &stroke, &col);
            }
            Drag::Box { page, a, b } => {
                let tool = self.tools.tool.get();
                let (ax, ay) = self.page_to_view(&st, *page, *a);
                // Bild: Vorschau mit festem Seitenverhältnis
                let b = &if tool == Tool::Image { let r = self.aspect_rect(*a, *b); Point { x: if b.x < a.x { r.x0 } else { r.x1 }, y: if b.y < a.y { r.y0 } else { r.y1 } } } else { *b };
                let (bx, by) = self.page_to_view(&st, *page, *b);
                let gr = grect(ax.min(bx), ay.min(by), (ax - bx).abs(), (ay - by).abs());
                let pb = gsk::PathBuilder::new();
                match tool {
                    Tool::Ellipse => {
                        let (w, h) = (gr.width() / 2.0, gr.height() / 2.0);
                        let sz = graphene::Size::new(w, h);
                        pb.add_rounded_rect(&gsk::RoundedRect::new(gr, sz, sz, sz, sz));
                    }
                    Tool::Line | Tool::Arrow => {
                        pb.move_to(ax as f32, ay as f32);
                        pb.line_to(bx as f32, by as f32);
                        if tool == Tool::Arrow {
                            let ang = (by - ay).atan2(bx - ax);
                            let l = (10.0 + lw as f64 * 2.0).min(((bx - ax).hypot(by - ay)) / 2.0);
                            for d in [2.6f64, -2.6] {
                                pb.move_to(bx as f32, by as f32);
                                pb.line_to((bx + l * (ang + d).cos()) as f32, (by + l * (ang + d).sin()) as f32);
                            }
                        }
                    }
                    _ => pb.add_rect(&gr),
                }
                match tool {
                    Tool::Redact => {
                        s.append_color(&rgba(0.0, 0.0, 0.0, 0.35), &gr);
                        s.append_stroke(&pb.to_path(), &gsk::Stroke::new(1.5), &rgba(0.8, 0.0, 0.0, 1.0));
                    }
                    Tool::Text | Tool::Image => {
                        let st2 = gsk::Stroke::new(1.0);
                        st2.set_dash(&[4.0, 3.0]);
                        s.append_stroke(&pb.to_path(), &st2, &accent);
                    }
                    _ => s.append_stroke(&pb.to_path(), &gsk::Stroke::new(lw), &col),
                }
            }
            _ => {}
        }
    }

    // ---------- Eingabe ----------

    fn setup_canvas(self: &Rc<Self>) {
        let w = Rc::downgrade(self);
        self.canvas.set_draw(move |_, s| {
            if let Some(d) = w.upgrade() {
                d.draw(s);
            }
        });
        let w = Rc::downgrade(self);
        self.canvas.set_alloc(move |_, wi, he| {
            if let Some(d) = w.upgrade() {
                d.on_alloc(wi, he);
            }
        });

        // Linke Maustaste: Werkzeug-abhängig
        // Stift: Spitze schreibt, mit gedrückter Stifttaste (oder dem
        // Radierer-Ende) wird radiert
        let drag = gtk::GestureDrag::new();
        drag.set_button(0);
        let w = Rc::downgrade(self);
        drag.connect_drag_begin(move |g, x, y| {
            let Some(d) = w.upgrade() else { return };
            // Stift läuft über pen_event, hier nur Maus/Touch
            let ok = !is_pen(g) && g.current_button() == gdk::BUTTON_PRIMARY && d.press(x, y);
            if ok {
                d.canvas.grab_focus();
            } else {
                g.set_state(gtk::EventSequenceState::Denied);
            }
        });
        let w = Rc::downgrade(self);
        drag.connect_drag_update(move |g, dx, dy| {
            if let (Some(d), Some((x, y))) = (w.upgrade(), g.start_point()) {
                d.motion(x + dx, y + dy);
            }
        });
        let w = Rc::downgrade(self);
        drag.connect_drag_end(move |g, dx, dy| {
            if let (Some(d), Some((x, y))) = (w.upgrade(), g.start_point()) {
                d.release(x + dx, y + dy, g.current_event_state());
            }
        });
        self.canvas.add_controller(drag);

        // Stift: eigene Behandlung von Aufsetzen/Bewegen/Abheben, damit die
        // Stifttaste beim Schweben keine Geste startet
        let legacy = gtk::EventControllerLegacy::new();
        legacy.set_propagation_phase(gtk::PropagationPhase::Capture);
        let w = Rc::downgrade(self);
        legacy.connect_event(move |_, ev| match w.upgrade() {
            Some(d) => d.pen_event(ev),
            None => glib::Propagation::Proceed,
        });
        self.canvas.add_controller(legacy);

        // Mittlere Maustaste: Verschieben der Ansicht
        let pan = gtk::GestureDrag::new();
        pan.set_button(gdk::BUTTON_MIDDLE);
        let w = Rc::downgrade(self);
        pan.connect_drag_begin(move |g, _, _| {
            // Stifttaste ist kein Verschieben
            if is_pen(g) {
                g.set_state(gtk::EventSequenceState::Denied);
                return;
            }
            if let Some(d) = w.upgrade() {
                let (h, v) = d.scroll();
                *d.drag.borrow_mut() = Drag::Pan { h, v };
                d.canvas.set_cursor_from_name(Some("grabbing"));
            }
        });
        let w = Rc::downgrade(self);
        pan.connect_drag_update(move |_, dx, dy| {
            if let Some(d) = w.upgrade()
                && let Drag::Pan { h, v } = *d.drag.borrow() {
                    if let Some(a) = d.canvas.hadj() {
                        a.set_value(h - dx);
                    }
                    if let Some(a) = d.canvas.vadj() {
                        a.set_value(v - dy);
                    }
                }
        });
        let w = Rc::downgrade(self);
        pan.connect_drag_end(move |_, _, _| {
            if let Some(d) = w.upgrade() {
                *d.drag.borrow_mut() = Drag::None;
                d.canvas.set_cursor_from_name(None);
            }
        });
        self.canvas.add_controller(pan);

        // Doppelklick / Rechtsklick
        let click = gtk::GestureClick::new();
        click.set_button(0);
        let w = Rc::downgrade(self);
        click.connect_pressed(move |g, n, x, y| {
            let Some(d) = w.upgrade() else { return };
            if is_pen(g) {
                return;
            }
            let btn = g.current_button();
            if btn == gdk::BUTTON_SECONDARY {
                d.context_menu(x, y);
            } else if btn == gdk::BUTTON_PRIMARY && n == 2 && d.tools.tool.get() == Tool::Select {
                d.double_click(x, y);
            }
        });
        self.canvas.add_controller(click);

        // Mauszeiger je nach Inhalt
        let motion = gtk::EventControllerMotion::new();
        let w = Rc::downgrade(self);
        motion.connect_motion(move |_, x, y| {
            if let Some(d) = w.upgrade() {
                d.hover(x, y);
            }
        });
        self.canvas.add_controller(motion);

        // Tooltips: Notizinhalte und Link-Ziele
        self.canvas.set_has_tooltip(true);
        let w = Rc::downgrade(self);
        self.canvas.connect_query_tooltip(move |_, x, y, _, tip| {
            let Some(d) = w.upgrade() else { return false };
            let st = d.st.borrow();
            let Some((page, pt)) = d.view_to_page(&st, x as f64, y as f64, None) else { return false };
            let Some(meta) = st.meta.get(&page) else { return false };
            if let Some(a) = meta.annots.iter().rev().find(|a| in_rect(&a.rect, pt, 1.0))
                && !a.contents.trim().is_empty() {
                    tip.set_text(Some(a.contents.trim()));
                    return true;
                }
            if let Some(l) = meta.links.iter().find(|l| in_rect(&l.rect, pt, 0.0)) {
                let txt = match l.page {
                    Some(p) => format!("Gehe zu Seite {}", p + 1),
                    None => l.uri.clone(),
                };
                tip.set_text(Some(&txt));
                return true;
            }
            false
        });

        // Strg+Mausrad = Zoom
        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        scroll.set_propagation_phase(gtk::PropagationPhase::Capture);
        let w = Rc::downgrade(self);
        let last_pos = Rc::new(Cell::new((0.0, 0.0)));
        let lp = last_pos.clone();
        let m2 = gtk::EventControllerMotion::new();
        m2.connect_motion(move |_, x, y| lp.set((x, y)));
        self.canvas.add_controller(m2);
        scroll.connect_scroll(move |c, _, dy| {
            let Some(d) = w.upgrade() else { return glib::Propagation::Proceed };
            if c.current_event_state().contains(gdk::ModifierType::CONTROL_MASK) {
                let f = if c.unit() == gdk::ScrollUnit::Surface { (-dy * 0.01).exp() } else { (-dy * 0.12).exp() };
                d.set_zoom(d.zoom() * f, Some(last_pos.get()));
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        self.scroller.add_controller(scroll);

        // Zwei-Finger-Zoom auf dem Touchpad / Touchscreen
        let pinch = gtk::GestureZoom::new();
        let w = Rc::downgrade(self);
        let base = Rc::new(Cell::new(1.0));
        let b2 = base.clone();
        pinch.connect_begin(move |_, _| {
            if let Some(d) = w.upgrade() {
                b2.set(d.zoom());
            }
        });
        let w = Rc::downgrade(self);
        pinch.connect_scale_changed(move |g, sc| {
            if let Some(d) = w.upgrade() {
                d.set_zoom(base.get() * sc, g.bounding_box_center());
            }
        });
        self.canvas.add_controller(pinch);

        // Datei-Drop wird vom Fenster behandelt; Taste Entf/Escape hier
        let keys = gtk::EventControllerKey::new();
        let w = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, mods| {
            let Some(d) = w.upgrade() else { return glib::Propagation::Proceed };
            if !mods.is_empty() && mods != gdk::ModifierType::SHIFT_MASK {
                return glib::Propagation::Proceed;
            }
            match key {
                gdk::Key::Delete | gdk::Key::BackSpace if d.has_annot_selection() => {
                    d.delete_selected_annot();
                    glib::Propagation::Stop
                }
                gdk::Key::Escape => {
                    d.clear_selection();
                    // Zeichen-/Platzier-Modus verlassen
                    if d.tools.tool.get() != Tool::Select {
                        d.tools.image_once.set(false);
                        let _ = d.canvas.activate_action("win.tool", Some(&"select".to_variant()));
                    }
                    glib::Propagation::Stop
                }
                gdk::Key::Page_Down | gdk::Key::space if mods.is_empty() && d.st.borrow().fit == Some(Fit::Page) => {
                    d.page_step(1);
                    glib::Propagation::Stop
                }
                gdk::Key::Page_Up if d.st.borrow().fit == Some(Fit::Page) => {
                    d.page_step(-1);
                    glib::Propagation::Stop
                }
                gdk::Key::Home => {
                    d.goto_page(0, None);
                    glib::Propagation::Stop
                }
                gdk::Key::End => {
                    d.goto_page(d.page_count().saturating_sub(1), None);
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            }
        });
        self.canvas.add_controller(keys);
    }

    pub fn clear_selection(&self) {
        let mut st = self.st.borrow_mut();
        st.sel = None;
        st.annot_sel = None;
        drop(st);
        self.canvas.queue_draw();
        self.notify();
    }

    fn hit_annot(&self, st: &State, page: usize, pt: Point) -> Option<AnnotInfo> {
        st.meta.get(&page)?.annots.iter().rev().find(|a| in_rect(&a.rect, pt, 2.0)).cloned()
    }

    /// Beginn einer Zieh-Geste; `false` = nicht auf einer Seite
    fn press(self: &Rc<Self>, x: f64, y: f64) -> bool {
        let tool = self.tools.tool.get();
        let st = self.st.borrow();
        let Some((page, pt)) = self.view_to_page(&st, x, y, None) else {
            drop(st);
            self.clear_selection();
            return false;
        };
        let new_drag = match tool {
            Tool::Select => {
                // ausgewählte Annotation verschieben?
                if let Some((ap, idx)) = st.annot_sel
                    && ap == page
                        && st.meta.get(&page).and_then(|m| m.annots.iter().find(|a| a.idx == idx)).is_some_and(|a| in_rect(&a.rect, pt, 3.0))
                    {
                        drop(st);
                        *self.drag.borrow_mut() = Drag::Move { page, idx, start: pt, cur: pt };
                        return true;
                    }
                Drag::Text { page, start: pt, cur: pt, moved: false }
            }
            Tool::Highlight | Tool::Underline | Tool::StrikeOut => Drag::Text { page, start: pt, cur: pt, moved: false },
            Tool::Pen => Drag::Ink { page, pts: vec![pt], color: self.tools.color.get() },
            Tool::Image if self.tools.image.borrow().is_none() => {
                drop(st);
                self.toast("Zuerst ein Bild auswählen (Bild-Werkzeug erneut anklicken)");
                return false;
            }
            _ => Drag::Box { page, a: pt, b: pt },
        };
        drop(st);
        if tool.uses_text() {
            self.ensure_text(page);
        }
        *self.drag.borrow_mut() = new_drag;
        true
    }

    /// Rohe Stift-Ereignisse. Spitze aufsetzen = Taste 1; ist dabei die
    /// Stifttaste gedrückt (oder das Radierer-Ende in Benutzung), wird
    /// radiert. Stifttaste allein (Schweben) wird ignoriert.
    fn pen_event(self: &Rc<Self>, ev: &gdk::Event) -> glib::Propagation {
        use glib::Propagation::{Proceed, Stop};
        if !event_is_pen(ev) {
            return Proceed;
        }
        let pos = |x: f64, y: f64| -> Option<(f64, f64)> {
            let native = self.canvas.native()?;
            let (sx, sy) = native.surface_transform();
            let p = native.upcast_ref::<gtk::Widget>().compute_point(&self.canvas, &graphene::Point::new((x - sx) as f32, (y - sy) as f32))?;
            Some((p.x() as f64, p.y() as f64))
        };
        let Some((x, y)) = ev.position().and_then(|(x, y)| pos(x, y)) else { return Proceed };
        let btn = ev.downcast_ref::<gdk::ButtonEvent>().map(|b| b.button()).unwrap_or(0);
        let state = ev.modifier_state();
        match ev.event_type() {
            gdk::EventType::ButtonPress => {
                if self.pen_btn.get() != 0 {
                    return Stop;
                }
                let eraser = ev.device_tool().is_some_and(|t| t.tool_type() == gdk::DeviceToolType::Eraser);
                let barrel = state.intersects(gdk::ModifierType::BUTTON2_MASK | gdk::ModifierType::BUTTON3_MASK);
                // manche Treiber melden Stifttaste+Spitze direkt als Taste 2/3
                let touching = ev.axis(gdk::AxisUse::Pressure).is_none_or(|p| p > 0.0);
                let erase = match btn {
                    1 => Some(eraser || barrel),
                    2 | 3 if touching && !barrel_only_hover(ev) => Some(true),
                    _ => None,
                };
                if let Some(erase) = erase
                    && self.press_pen(x, y, erase) {
                        self.pen_btn.set(btn);
                        self.canvas.grab_focus();
                    }
                Stop
            }
            gdk::EventType::MotionNotify => {
                if self.pen_btn.get() == 0 {
                    // Schweben: Stiftspitze bzw. Radierer als Mauszeiger
                    let eraser = ev.device_tool().is_some_and(|t| t.tool_type() == gdk::DeviceToolType::Eraser)
                        || state.intersects(gdk::ModifierType::BUTTON2_MASK | gdk::ModifierType::BUTTON3_MASK);
                    if eraser {
                        self.canvas.set_cursor(Some(&pen_cursor(None)));
                        return Stop;
                    }
                    if self.tools.tool.get() == Tool::Select {
                        self.canvas.set_cursor(Some(&pen_cursor(Some(self.tools.color.for_tool(Tool::Pen)))));
                        return Stop;
                    }
                    return Proceed;
                }
                // verpasstes Abheben (z. B. Fokuswechsel)
                if self.pen_btn.get() == 1 && !state.contains(gdk::ModifierType::BUTTON1_MASK) {
                    self.pen_btn.set(0);
                    self.release(x, y, state);
                    return Stop;
                }
                // alle zwischengespeicherten Punkte nutzen (glattere Linie)
                for tc in ev.history() {
                    if tc.flags().contains(gdk::AxisFlags::X | gdk::AxisFlags::Y) {
                        let a = tc.axes();
                        if let Some((hx, hy)) = pos(a[1], a[2]) {
                            self.motion(hx, hy);
                        }
                    }
                }
                self.motion(x, y);
                Stop
            }
            gdk::EventType::ButtonRelease => {
                if btn != 0 && btn == self.pen_btn.get() {
                    self.pen_btn.set(0);
                    self.motion(x, y);
                    self.release(x, y, state);
                }
                Stop
            }
            _ => Proceed,
        }
    }

    /// Stift auf der Seite: im Auswahlmodus direkt schreiben, sonst das
    /// gewählte Werkzeug; mit Stifttaste radieren
    fn press_pen(self: &Rc<Self>, x: f64, y: f64, erase: bool) -> bool {
        let tool = self.tools.tool.get();
        if !erase && tool != Tool::Select {
            return self.press(x, y);
        }
        let Some((page, pt)) = self.view_to_page(&self.st.borrow(), x, y, None) else { return false };
        self.clear_selection();
        *self.drag.borrow_mut() = if erase {
            Drag::Erase { page, at: pt, removed: Vec::new(), annots: Vec::new() }
        } else {
            Drag::Ink { page, pts: vec![pt], color: self.tools.color.for_tool(Tool::Pen) }
        };
        if erase {
            self.erase_at(pt);
            self.canvas.set_cursor(Some(&pen_cursor(None)));
        }
        self.canvas.queue_draw();
        true
    }

    /// Radius des Radierers in Seitenkoordinaten (≈ 8 px am Bildschirm)
    fn eraser_radius(&self) -> f32 {
        (8.0 / self.zoom()) as f32
    }

    /// Alles unter dem Radierer sofort entfernen (lokal, bis zur Übernahme)
    fn erase_at(&self, pt: Point) {
        let r = self.eraser_radius();
        let mut st = self.st.borrow_mut();
        let mut drag = self.drag.borrow_mut();
        let Drag::Erase { page, at, removed, annots } = &mut *drag else { return };
        let page = *page;
        let prev = *at;
        *at = pt;
        let touches = |s: &[Point]| {
            s.windows(2).any(|w| seg_dist(prev, pt, w[0], w[1]) <= r) || s.len() == 1 && seg_dist(prev, pt, s[0], s[0]) <= r
        };
        let mut i = 0;
        while i < st.ink_pending.len() {
            let s = &st.ink_pending[i];
            if s.page == page && touches(&s.pts) {
                let s = st.ink_pending.remove(i);
                removed.push((i, s));
            } else {
                i += 1;
            }
        }
        // gespeicherte Striche nur, wenn die Seitendaten aktuell sind
        let version = st.version;
        let mut hits = Vec::new();
        if let Some((v, list)) = st.ink_cache.get(&page)
            && *v == version {
                for a in list {
                    for (si, s) in a.strokes.iter().enumerate() {
                        let key = (page, a.idx, si);
                        if !st.ink_erased.contains(&key) && touches(s) {
                            hits.push(key);
                        }
                    }
                }
            }
        for key in hits {
            st.ink_erased.push(key);
            annots.push(key);
        }
    }

    fn draw_ink(&self, s: &gtk::Snapshot, st: &State, page: usize, strokes: &[Vec<Point>], c: Rgb, w: f32, alpha: f32) {
        let b = gsk::PathBuilder::new();
        for pts in strokes {
            let Some(first) = pts.first() else { continue };
            let (x, y) = self.page_to_view(st, page, *first);
            b.move_to(x as f32, y as f32);
            if pts.len() == 1 {
                b.line_to(x as f32 + 0.1, y as f32);
            }
            for pt in &pts[1..] {
                let (x, y) = self.page_to_view(st, page, *pt);
                b.line_to(x as f32, y as f32);
            }
        }
        let stroke = gsk::Stroke::new((w as f64 * st.zoom).max(1.0) as f32);
        stroke.set_line_cap(gsk::LineCap::Round);
        stroke.set_line_join(gsk::LineJoin::Round);
        s.append_stroke(&b.to_path(), &stroke, &rgba(c.0, c.1, c.2, alpha));
    }

    /// Simulierte Zieh-Geste (für automatisierte Tests): "x,y>x,y[>x,y…]"
    pub fn simulate(self: &Rc<Self>, spec: &str) {
        // Präfix "pen:" / "erase:" = Stift bzw. Stift mit gedrückter Taste
        let (mode, spec) = match spec.split_once(':') {
            Some((m, rest)) => (m, rest),
            None => ("", spec),
        };
        let pts: Vec<(f64, f64)> = spec
            .split('>')
            .filter_map(|p| p.split_once(',').and_then(|(x, y)| Some((x.trim().parse().ok()?, y.trim().parse().ok()?))))
            .collect();
        let Some(&(x0, y0)) = pts.first() else { return };
        let ok = match mode {
            "pen" => self.press_pen(x0, y0, false),
            "erase" => self.press_pen(x0, y0, true),
            _ => self.press(x0, y0),
        };
        if !ok {
            return;
        }
        for &(x, y) in &pts[1..] {
            self.motion(x, y);
        }
        let (x, y) = *pts.last().unwrap();
        // Textauswahl braucht ggf. erst den Seitentext von der Engine
        let d = self.clone();
        glib::timeout_add_local_once(std::time::Duration::from_millis(200), move || {
            d.motion(x, y);
            d.release(x, y, gdk::ModifierType::empty());
        });
    }

    fn motion(&self, x: f64, y: f64) {
        let page = match &*self.drag.borrow() {
            Drag::Text { page, .. } | Drag::Ink { page, .. } | Drag::Box { page, .. } | Drag::Move { page, .. } | Drag::Erase { page, .. } => *page,
            _ => return,
        };
        let erasing = matches!(*self.drag.borrow(), Drag::Erase { .. });
        if erasing {
            let hit = self.view_to_page(&self.st.borrow(), x, y, Some(page));
            if let Some((_, pt)) = hit {
                self.erase_at(pt);
                self.canvas.queue_draw();
            }
            return;
        }
        let Some((_, pt)) = self.view_to_page(&self.st.borrow(), x, y, Some(page)) else { return };
        match &mut *self.drag.borrow_mut() {
            Drag::Text { cur, moved, start, .. } => {
                *cur = pt;
                if (pt.x - start.x).abs() + (pt.y - start.y).abs() > 2.0 / self.zoom() as f32 {
                    *moved = true;
                }
            }
            Drag::Ink { pts, .. } => {
                // sehr dichte Punkte überspringen
                if let Some(last) = pts.last()
                    && (last.x - pt.x).hypot(last.y - pt.y) < 0.6 / self.zoom() as f32 {
                        return;
                    }
                pts.push(pt);
            }
            Drag::Box { b, .. } => *b = pt,
            Drag::Move { cur, .. } => *cur = pt,
            _ => {}
        }
        self.update_text_drag();
        self.canvas.queue_draw();
    }

    /// Textauswahl aus dem aktuellen Zieh-Zustand berechnen
    fn update_text_drag(&self) {
        let (page, start, cur, moved) = match &*self.drag.borrow() {
            Drag::Text { page, start, cur, moved } => (*page, *start, *cur, *moved),
            _ => return,
        };
        if !moved {
            return;
        }
        let mut st = self.st.borrow_mut();
        let Some(chars) = st.text.get(&page) else { return };
        let (Some(a), Some(b)) = (nearest_char(chars, start), nearest_char(chars, cur)) else { return };
        st.sel = Some(TextSel { page, a, b });
        st.annot_sel = None;
    }

    fn release(self: &Rc<Self>, x: f64, y: f64, state: gdk::ModifierType) {
        let _ = state;
        let drag = std::mem::take(&mut *self.drag.borrow_mut());
        let tool = self.tools.tool.get();
        let color = self.tools.color.get();
        match drag {
            Drag::Text { page, start, moved, .. } => {
                if !moved {
                    // Einfacher Klick
                    self.click(page, start, x, y);
                    return;
                }
                self.update_text_drag();
                if let Some(m) = tool.markup() {
                    let quads = self.selection_quads();
                    if !quads.is_empty() {
                        self.edit(Edit::AddMarkup { page, kind: m, quads, color });
                    }
                    self.st.borrow_mut().sel = None;
                }
                self.notify();
            }
            Drag::Ink { page, mut pts, color } => {
                if pts.len() == 1 {
                    // Punkt (z. B. i-Punkt bei der Unterschrift)
                    let p = pts[0];
                    pts.push(Point { x: p.x + 0.3, y: p.y });
                }
                // bleibt Overlay, bis gespeichert/anders bearbeitet wird
                let mut st = self.st.borrow_mut();
                st.ink_seq += 1;
                let id = st.ink_seq;
                st.ink_pending.push(Stroke { id, page, pts, color, width: self.tools.width.get() });
                st.ink_undo.push(InkOp::Add(id));
                drop(st);
                self.canvas.queue_draw();
                self.notify();
            }
            Drag::Erase { mut removed, annots, .. } => {
                if !removed.is_empty() || !annots.is_empty() {
                    // Positionen für Strg+Z in aufsteigender Reihenfolge
                    // wiederherstellbar machen: rückwärts entfernt -> umdrehen
                    removed.reverse();
                    self.st.borrow_mut().ink_undo.push(InkOp::Erase { removed, annots });
                }
                self.canvas.queue_draw();
                self.notify();
            }
            Drag::Move { page, idx, start, cur } => {
                let (dx, dy) = (cur.x - start.x, cur.y - start.y);
                if dx.abs() + dy.abs() > 0.5 {
                    self.edit(Edit::MoveAnnot { page, idx, dx, dy });
                }
            }
            Drag::Box { page, a, b } => {
                let r = norm_rect(a, b);
                let tiny = r.x1 - r.x0 < 4.0 && r.y1 - r.y0 < 4.0;
                let width = self.tools.width.get();
                match tool {
                    Tool::Rect | Tool::Ellipse | Tool::Line | Tool::Arrow if !tiny => {
                        let kind = match tool {
                            Tool::Rect => Shape::Rect,
                            Tool::Ellipse => Shape::Ellipse,
                            Tool::Line => Shape::Line,
                            _ => Shape::Arrow,
                        };
                        self.edit(Edit::AddShape { page, kind, a, b, color, fill: None, width });
                    }
                    Tool::Redact if !tiny => self.edit(Edit::AddRedact { page, rect: r }),
                    Tool::Text => self.text_popover(page, a, if tiny { None } else { Some(r) }, x, y),
                    Tool::Note => self.note_popover(page, a, x, y),
                    Tool::Image => {
                        let path = self.tools.image.borrow().clone();
                        if let Some(path) = path {
                            let r = if tiny { self.natural_image_rect(page, a) } else { self.aspect_rect(a, b) };
                            self.edit(Edit::AddImage { page, rect: r, path });
                            if self.tools.image_once.replace(false) {
                                let _ = self.canvas.activate_action("win.tool", Some(&"select".to_variant()));
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        self.canvas.queue_draw();
    }

    /// Bild per Klick platzieren: natürliche Größe (96 dpi), höchstens 60 %
    /// der Seitenbreite, zentriert auf den Klickpunkt, innerhalb der Seite
    fn natural_image_rect(&self, page: usize, at: Point) -> Rect {
        let (iw, ih) = self.tools.image_size.get().unwrap_or((200.0, 80.0));
        let st = self.st.borrow();
        let ps = st.info.as_ref().unwrap().pages[page];
        let mut w = iw * 0.75;
        let mut h = ih * 0.75;
        let maxw = ps.w * 0.6;
        if w > maxw {
            h *= maxw / w;
            w = maxw;
        }
        if h > ps.h * 0.8 {
            w *= ps.h * 0.8 / h;
            h = ps.h * 0.8;
        }
        let x0 = (at.x - w / 2.0).clamp(ps.x0, ps.x0 + ps.w - w);
        let y0 = (at.y - h / 2.0).clamp(ps.y0, ps.y0 + ps.h - h);
        Rect { x0, y0, x1: x0 + w, y1: y0 + h }
    }

    /// Aufgezogenes Rechteck auf das Seitenverhältnis des Bildes bringen:
    /// Die größere Ausdehnung bestimmt die Größe, Startpunkt bleibt fest
    fn aspect_rect(&self, a: Point, b: Point) -> Rect {
        let (iw, ih) = self.tools.image_size.get().unwrap_or((1.0, 1.0));
        let ratio = iw / ih.max(1.0);
        let (dx, dy) = (b.x - a.x, b.y - a.y);
        let (mut w, mut h) = (dx.abs(), dy.abs());
        if w / h.max(0.001) > ratio {
            h = w / ratio;
        } else {
            w = h * ratio;
        }
        let x0 = if dx < 0.0 { a.x - w } else { a.x };
        let y0 = if dy < 0.0 { a.y - h } else { a.y };
        Rect { x0, y0, x1: x0 + w, y1: y0 + h }
    }

    /// Einfacher Klick mit dem Auswahlwerkzeug
    fn click(self: &Rc<Self>, page: usize, pt: Point, x: f64, y: f64) {
        let st = self.st.borrow();
        let meta = st.meta.get(&page).cloned();
        let annot = self.hit_annot(&st, page, pt);
        drop(st);
        if self.tools.tool.get() != Tool::Select {
            self.clear_selection();
            return;
        }
        if let Some(meta) = &meta {
            // Formularfelder haben Vorrang
            if let Some(w) = meta.widgets.iter().find(|w| in_rect(&w.rect, pt, 0.0) && !w.readonly) {
                self.clear_selection();
                match w.kind {
                    WidgetType::Checkbox | WidgetType::RadioButton => {
                        self.edit(Edit::ToggleCheckbox { page, xref: w.xref })
                    }
                    WidgetType::Text | WidgetType::Combobox | WidgetType::Listbox => self.field_popover(page, w.clone()),
                    WidgetType::Signature => self.toast("Digitale Signaturen werden nicht unterstützt – nutze das Bild-Werkzeug für eine Unterschrift"),
                    _ => {}
                }
                return;
            }
        }
        if let Some(a) = annot {
            let mut st = self.st.borrow_mut();
            st.annot_sel = Some((page, a.idx));
            st.sel = None;
            drop(st);
            self.canvas.queue_draw();
            self.notify();
            return;
        }
        if let Some(l) = meta.as_ref().and_then(|m| m.links.iter().find(|l| in_rect(&l.rect, pt, 0.0)).cloned()) {
            self.clear_selection();
            match l.page {
                Some(p) => self.goto_page(p, l.y),
                None if !l.uri.is_empty() => {
                    let win = self.canvas.root().and_downcast::<gtk::Window>();
                    gtk::UriLauncher::new(&l.uri).launch(win.as_ref(), gio::Cancellable::NONE, |_| {});
                }
                _ => {}
            }
            return;
        }
        let _ = (x, y);
        self.clear_selection();
    }

    fn double_click(self: &Rc<Self>, x: f64, y: f64) {
        let st = self.st.borrow();
        let Some((page, pt)) = self.view_to_page(&st, x, y, None) else { return };
        let a = self.hit_annot(&st, page, pt);
        drop(st);
        if let Some(a) = a {
            self.contents_popover(page, a, x, y);
        } else {
            // Wort auswählen
            self.ensure_text(page);
            let mut st = self.st.borrow_mut();
            if let Some(chars) = st.text.get(&page)
                && let Some(i) = nearest_char(chars, pt) {
                    let is_word = |c: char| c.is_alphanumeric() || c == '-' || c == '_';
                    let line = chars[i].line;
                    let mut a = i;
                    while a > 0 && chars[a - 1].line == line && is_word(chars[a - 1].c) {
                        a -= 1;
                    }
                    let mut b = i;
                    while b + 1 < chars.len() && chars[b + 1].line == line && is_word(chars[b + 1].c) {
                        b += 1;
                    }
                    st.sel = Some(TextSel { page, a, b });
                }
            drop(st);
            self.canvas.queue_draw();
            self.notify();
        }
    }

    fn hover(&self, x: f64, y: f64) {
        if !matches!(*self.drag.borrow(), Drag::None) {
            return;
        }
        let tool = self.tools.tool.get();
        let st = self.st.borrow();
        let hit = self.view_to_page(&st, x, y, None);
        let cursor = match (tool, hit) {
            (_, None) => None,
            (Tool::Select, Some((page, pt))) => {
                let meta = st.meta.get(&page);
                if meta.is_some_and(|m| m.widgets.iter().any(|w| !w.readonly && in_rect(&w.rect, pt, 0.0))) {
                    Some("pointer")
                } else if st.annot_sel.is_some_and(|(p, i)| {
                    p == page && meta.and_then(|m| m.annots.iter().find(|a| a.idx == i)).is_some_and(|a| in_rect(&a.rect, pt, 3.0))
                }) {
                    Some("move")
                } else if meta.is_some_and(|m| m.annots.iter().any(|a| in_rect(&a.rect, pt, 2.0)) || m.links.iter().any(|l| in_rect(&l.rect, pt, 0.0))) {
                    Some("pointer")
                } else {
                    Some("text")
                }
            }
            (Tool::Highlight | Tool::Underline | Tool::StrikeOut, _) => Some("text"),
            (Tool::Text | Tool::Note, _) => Some("cell"),
            _ => Some("crosshair"),
        };
        drop(st);
        self.canvas.set_cursor_from_name(cursor);
    }

    // ---------- Auswahl / Zwischenablage ----------

    fn selection_quads(&self) -> Vec<Quad> {
        let st = self.st.borrow();
        let Some(sel) = st.sel else { return vec![] };
        let Some(chars) = st.text.get(&sel.page) else { return vec![] };
        line_quads(chars, sel.a.min(sel.b), sel.a.max(sel.b))
    }

    pub fn selected_text(&self) -> Option<String> {
        let st = self.st.borrow();
        let sel = st.sel?;
        let chars = st.text.get(&sel.page)?;
        let (a, b) = (sel.a.min(sel.b), sel.a.max(sel.b));
        let mut s = String::new();
        let mut line = chars.get(a)?.line;
        for c in &chars[a..=b.min(chars.len() - 1)] {
            if c.line != line {
                // Silbentrennung am Zeilenende zusammenziehen
                if s.ends_with('-') {
                    s.pop();
                } else if !s.ends_with(' ') {
                    s.push('\n');
                }
                line = c.line;
            }
            s.push(c.c);
        }
        Some(s)
    }

    /// Aktuelle Textauswahl mit einem Markup-Typ annotieren (Menü/Tastatur)
    pub fn markup_selection(&self, kind: Markup) {
        let page = match self.st.borrow().sel {
            Some(s) => s.page,
            None => return self.toast("Zuerst Text auswählen"),
        };
        let quads = self.selection_quads();
        if !quads.is_empty() {
            self.edit(Edit::AddMarkup { page, kind, quads, color: self.tools.color.get() });
        }
        self.st.borrow_mut().sel = None;
    }

    pub fn delete_selected_annot(&self) {
        let sel = self.st.borrow_mut().annot_sel.take();
        if let Some((page, idx)) = sel {
            self.edit(Edit::DeleteAnnot { page, idx });
        }
    }

    pub fn recolor_selected_annot(&self, color: Rgb) {
        if let Some((page, idx)) = self.st.borrow().annot_sel {
            self.edit(Edit::SetAnnotColor { page, idx, color });
        }
    }

    // ---------- Suche ----------

    pub fn search(&self, q: &str) {
        let id = self.search_seq.get() + 1;
        self.search_seq.set(id);
        let mut st = self.st.borrow_mut();
        st.search = Search { query: q.to_string(), id, hits: vec![], cur: None, done: q.is_empty() };
        drop(st);
        self.send(Cmd::Search { query: q.to_string(), id });
        self.canvas.queue_draw();
        if let Some(f) = self.on_search.borrow().clone() {
            f();
        }
    }

    /// Zum nächsten/vorherigen Treffer springen
    pub fn search_step(&self, forward: bool) {
        let mut st = self.st.borrow_mut();
        let n = st.search.hits.len();
        if n == 0 {
            return;
        }
        let cur_page = st.current;
        let next = match st.search.cur {
            Some(i) if forward => (i + 1) % n,
            Some(i) => (i + n - 1) % n,
            None => st.search.hits.iter().position(|(p, _)| *p >= cur_page).unwrap_or(0),
        };
        st.search.cur = Some(next);
        let (page, q) = st.search.hits[next].clone();
        let r = st.layout[page];
        let ps = st.info.as_ref().unwrap().pages[page];
        let b = quad_bbox(&q);
        let y = r.y + (b.y0 - ps.y0) as f64 * st.zoom;
        let x = r.x + (b.x0 - ps.x0) as f64 * st.zoom;
        let view = st.view;
        drop(st);
        // nur scrollen, wenn der Treffer nicht sichtbar ist
        let (hv, vv) = self.scroll();
        if let Some(a) = self.canvas.vadj()
            && (y < vv + 20.0 || y > vv + view.1 - 40.0) {
                a.set_value(y - view.1 / 3.0);
            }
        if let Some(a) = self.canvas.hadj()
            && (x < hv || x > hv + view.0 - 40.0) {
                a.set_value(x - view.0 / 3.0);
            }
        self.canvas.queue_draw();
        if let Some(f) = self.on_search.borrow().clone() {
            f();
        }
    }

    // ---------- Popover ----------

    fn popover_at(&self, x: f64, y: f64, child: &impl IsA<gtk::Widget>) -> gtk::Popover {
        let pop = gtk::Popover::builder().child(child).position(gtk::PositionType::Bottom).build();
        pop.set_parent(&self.canvas);
        pop.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        pop.connect_closed(|p| {
            let p = p.clone();
            glib::idle_add_local_once(move || p.unparent());
        });
        pop
    }

    fn text_input_popover(
        self: &Rc<Self>,
        x: f64,
        y: f64,
        title: &str,
        initial: &str,
        button: &str,
        multiline: bool,
        on_ok: impl Fn(&Rc<Doc>, String) + 'static,
    ) {
        let bx = gtk::Box::new(gtk::Orientation::Vertical, 8);
        bx.set_margin_top(6);
        bx.set_margin_bottom(6);
        bx.set_margin_start(6);
        bx.set_margin_end(6);
        let lbl = gtk::Label::builder().label(title).xalign(0.0).css_classes(["heading"]).build();
        bx.append(&lbl);
        let get_text: Rc<dyn Fn() -> String>;
        let focus: gtk::Widget;
        if multiline {
            let tv = gtk::TextView::builder().wrap_mode(gtk::WrapMode::WordChar).accepts_tab(false).build();
            tv.buffer().set_text(initial);
            let sw = gtk::ScrolledWindow::builder()
                .child(&tv)
                .min_content_width(260)
                .min_content_height(90)
                .css_classes(["card"])
                .build();
            bx.append(&sw);
            let b = tv.buffer();
            get_text = Rc::new(move || b.text(&b.start_iter(), &b.end_iter(), false).to_string());
            focus = tv.upcast();
        } else {
            let e = gtk::Entry::builder().text(initial).width_chars(28).activates_default(true).build();
            bx.append(&e);
            let e2 = e.clone();
            get_text = Rc::new(move || e2.text().to_string());
            focus = e.upcast();
        }
        let ok = gtk::Button::builder().label(button).css_classes(["suggested-action"]).halign(gtk::Align::End).build();
        bx.append(&ok);
        let pop = self.popover_at(x, y, &bx);
        pop.set_default_widget(Some(&ok));
        let w = Rc::downgrade(self);
        let p2 = pop.clone();
        let on_ok = Rc::new(on_ok);
        ok.connect_clicked(move |_| {
            if let Some(d) = w.upgrade() {
                on_ok(&d, get_text());
            }
            p2.popdown();
        });
        pop.popup();
        focus.grab_focus();
    }

    fn text_popover(self: &Rc<Self>, page: usize, at: Point, rect: Option<Rect>, x: f64, y: f64) {
        let size = self.tools.font_size.get();
        let color = self.tools.color.get();
        self.text_input_popover(x, y, "Text einfügen", "", "Einfügen", true, move |d, text| {
            if text.trim().is_empty() {
                return;
            }
            let r = rect.unwrap_or_else(|| {
                // Größe grob aus Text abschätzen
                let lines = text.lines().count().max(1) as f32;
                let longest = text.lines().map(|l| l.chars().count()).max().unwrap_or(1) as f32;
                Rect { x0: at.x, y0: at.y, x1: at.x + (longest * size * 0.55 + 8.0).max(40.0), y1: at.y + lines * size * 1.25 + 6.0 }
            });
            d.edit(Edit::AddFreeText { page, rect: r, text, size, color });
        });
    }

    fn note_popover(self: &Rc<Self>, page: usize, at: Point, x: f64, y: f64) {
        let color = self.tools.color.get();
        self.text_input_popover(x, y, "Notiz", "", "Hinzufügen", true, move |d, text| {
            d.edit(Edit::AddNote { page, at, text, color });
        });
    }

    fn contents_popover(self: &Rc<Self>, page: usize, a: AnnotInfo, x: f64, y: f64) {
        let title = match a.kind {
            engine_types::FREE_TEXT => "Text bearbeiten",
            _ => "Kommentar",
        };
        let idx = a.idx;
        self.text_input_popover(x, y, title, &a.contents, "Übernehmen", true, move |d, text| {
            d.edit(Edit::SetAnnotContents { page, idx, text });
        });
    }

    fn field_popover(self: &Rc<Self>, page: usize, w: engine::WidgetInfo) {
        let st = self.st.borrow();
        let gr = self.rect_to_view(&st, page, &w.rect);
        drop(st);
        let (x, y) = (gr.x() as f64 + 4.0, (gr.y() + gr.height()) as f64);
        if !w.options.is_empty() {
            // Auswahlliste
            let list = gtk::ListBox::new();
            list.add_css_class("boxed-list");
            for o in &w.options {
                let row = gtk::Label::builder().label(o).xalign(0.0).margin_top(6).margin_bottom(6).margin_start(8).margin_end(8).build();
                list.append(&row);
            }
            let sw = gtk::ScrolledWindow::builder().child(&list).propagate_natural_height(true).max_content_height(300).min_content_width(200).build();
            let pop = self.popover_at(x, y, &sw);
            let wk = Rc::downgrade(self);
            let opts = w.options.clone();
            let p2 = pop.clone();
            list.connect_row_activated(move |_, row| {
                if let Some(d) = wk.upgrade() {
                    let v = opts[row.index() as usize].clone();
                    d.edit(Edit::SetField { page, xref: w.xref, value: v });
                }
                p2.popdown();
            });
            pop.popup();
        } else {
            let title = if w.name.is_empty() { "Feld ausfüllen".to_string() } else { w.name.clone() };
            let xref = w.xref;
            self.text_input_popover(x, y, &title, &w.value, "OK", false, move |d, v| {
                d.edit(Edit::SetField { page, xref, value: v });
            });
        }
    }

    fn context_menu(self: &Rc<Self>, x: f64, y: f64) {
        let st = self.st.borrow();
        let hit = self.view_to_page(&st, x, y, None);
        let annot = hit.and_then(|(p, pt)| self.hit_annot(&st, p, pt).map(|a| (p, a)));
        let has_sel = st.sel.is_some();
        drop(st);
        let menu = gio::Menu::new();
        if let Some((p, a)) = &annot {
            {
                let mut st = self.st.borrow_mut();
                st.annot_sel = Some((*p, a.idx));
            }
            self.canvas.queue_draw();
            menu.append(Some("Kommentar bearbeiten…"), Some("win.annot-edit"));
            menu.append(Some("Farbe ändern…"), Some("win.annot-color"));
            menu.append(Some("Löschen"), Some("win.annot-delete"));
        } else if has_sel {
            menu.append(Some("Kopieren"), Some("win.copy"));
            let m2 = gio::Menu::new();
            m2.append(Some("Markieren"), Some("win.markup::highlight"));
            m2.append(Some("Unterstreichen"), Some("win.markup::underline"));
            m2.append(Some("Durchstreichen"), Some("win.markup::strikeout"));
            m2.append(Some("Wellenlinie"), Some("win.markup::squiggly"));
            menu.append_section(None, &m2);
        } else {
            menu.append(Some("Seite nach links drehen"), Some("win.rotate-left"));
            menu.append(Some("Seite nach rechts drehen"), Some("win.rotate-right"));
            menu.append(Some("Leere Seite danach einfügen"), Some("win.insert-blank"));
            menu.append(Some("Seite löschen"), Some("win.delete-pages"));
        }
        let pop = gtk::PopoverMenu::from_model(Some(&menu));
        pop.set_has_arrow(false);
        pop.set_parent(&self.canvas);
        pop.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        pop.connect_closed(|p| {
            let p = p.clone();
            glib::idle_add_local_once(move || p.unparent());
        });
        pop.popup();
    }

    pub fn edit_selected_contents(self: &Rc<Self>) {
        let st = self.st.borrow();
        let Some((page, idx)) = st.annot_sel else { return };
        let Some(a) = st.meta.get(&page).and_then(|m| m.annots.iter().find(|a| a.idx == idx)).cloned() else { return };
        let gr = self.rect_to_view(&st, page, &a.rect);
        drop(st);
        self.contents_popover(page, a, gr.x() as f64, (gr.y() + gr.height()) as f64);
    }

    // ---------- Seitenleiste ----------

    fn setup_thumbs(self: &Rc<Self>) {
        let f = gtk::SignalListItemFactory::new();
        f.connect_setup(|_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            let bx = gtk::Box::new(gtk::Orientation::Vertical, 4);
            bx.set_margin_top(6);
            bx.set_margin_bottom(6);
            let pic = gtk::Picture::builder()
                .content_fit(gtk::ContentFit::Contain)
                .width_request(THUMB_W as i32)
                .height_request((THUMB_W * 1.3) as i32)
                .halign(gtk::Align::Center)
                .css_classes(["thumb"])
                .build();
            let lbl = gtk::Label::builder().css_classes(["caption", "dim-label"]).build();
            bx.append(&pic);
            bx.append(&lbl);
            item.set_child(Some(&bx));
        });
        let w = Rc::downgrade(self);
        f.connect_bind(move |_, item| {
            let Some(d) = w.upgrade() else { return };
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            let pos = item.position() as usize;
            let bx = item.child().and_downcast::<gtk::Box>().unwrap();
            bx.set_widget_name(&pos.to_string());
            let pic = bx.first_child().and_downcast::<gtk::Picture>().unwrap();
            let lbl = bx.last_child().and_downcast::<gtk::Label>().unwrap();
            lbl.set_label(&(pos + 1).to_string());
            let st = d.st.borrow();
            if let Some(ps) = st.info.as_ref().and_then(|i| i.pages.get(pos)) {
                pic.set_height_request((THUMB_W * ps.h as f64 / ps.w as f64) as i32);
            }
            let tex = st.thumbs.get(&pos).cloned();
            let stale = st.thumb_stale.contains(&pos);
            drop(st);
            pic.set_paintable(tex.as_ref());
            if pos == d.current_page() {
                pic.add_css_class("current");
            } else {
                pic.remove_css_class("current");
            }
            d.thumb_pics.borrow_mut().insert(pos, pic);
            if tex.is_none() || stale {
                d.request_thumb(pos);
            }
        });
        let w = Rc::downgrade(self);
        f.connect_unbind(move |_, item| {
            let Some(d) = w.upgrade() else { return };
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            let pos = item.position() as usize;
            let mut pics = d.thumb_pics.borrow_mut();
            if let Some(bx) = item.child() {
                let pic = bx.first_child().and_downcast::<gtk::Picture>();
                if pics.get(&pos).map(|p| Some(p) == pic.as_ref()).unwrap_or(false) {
                    pics.remove(&pos);
                }
            }
        });
        // Ziehen & Ablegen: umsortieren und zwischen Dokumenten kopieren
        let w = Rc::downgrade(self);
        f.connect_setup(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            let Some(child) = item.child() else { return };
            let src = gtk::DragSource::new();
            src.set_actions(gdk::DragAction::COPY | gdk::DragAction::MOVE);
            let c2 = child.clone();
            let w1 = w.clone();
            src.connect_prepare(move |_, _, _| {
                let d = w1.upgrade()?;
                let pos: u32 = c2.widget_name().parse().ok()?;
                // gezogene Seite gehört zur Auswahl -> ganze Auswahl ziehen
                let pages: Vec<usize> = if d.thumb_sel.is_selected(pos) {
                    d.target_pages()
                } else {
                    vec![pos as usize]
                };
                Some(gdk::ContentProvider::for_value(&encode_drag(d.id, &pages).to_value()))
            });
            let c3 = child.clone();
            src.connect_drag_begin(move |s, _| {
                let paintable = gtk::WidgetPaintable::new(Some(&c3));
                s.set_icon(Some(&paintable), 20, 20);
            });
            child.add_controller(src);
            let tgt = gtk::DropTarget::new(String::static_type(), gdk::DragAction::COPY | gdk::DragAction::MOVE);
            let c4 = child.clone();
            let w2 = w.clone();
            tgt.connect_drop(move |_, v, _, y| {
                let (Some(d), Ok(s), Ok(to)) = (w2.upgrade(), v.get::<String>(), c4.widget_name().parse::<usize>()) else {
                    return false;
                };
                // untere Hälfte = hinter die Zielseite
                let at = to + (y > c4.height() as f64 / 2.0) as usize;
                d.drop_pages(&s, at)
            });
            child.add_controller(tgt);
        });
        self.thumb_list.set_factory(Some(&f));

        // Ablegen auf freie Fläche der Seitenleiste = ans Ende
        let tgt = gtk::DropTarget::new(String::static_type(), gdk::DragAction::COPY | gdk::DragAction::MOVE);
        let w = Rc::downgrade(self);
        tgt.connect_drop(move |_, v, _, _| {
            let (Some(d), Ok(s)) = (w.upgrade(), v.get::<String>()) else { return false };
            d.drop_pages(&s, d.page_count())
        });
        self.thumb_list.add_controller(tgt);
        // Ablegen auf die Hauptansicht = hinter die aktuelle Seite
        let tgt = gtk::DropTarget::new(String::static_type(), gdk::DragAction::COPY | gdk::DragAction::MOVE);
        let w = Rc::downgrade(self);
        tgt.connect_drop(move |_, v, _, _| {
            let (Some(d), Ok(s)) = (w.upgrade(), v.get::<String>()) else { return false };
            d.drop_pages(&s, d.current_page() + 1)
        });
        self.canvas.add_controller(tgt);

        // Klick auf Miniatur springt zur Seite
        let w = Rc::downgrade(self);
        self.thumb_sel.connect_selection_changed(move |sel, _, _| {
            let Some(d) = w.upgrade() else { return };
            let bs = sel.selection();
            if bs.size() == 1 {
                d.goto_page(bs.nth(0) as usize, None);
            }
        });
        // Rechtsklick-Menü für Seitenoperationen
        let menu = gio::Menu::new();
        let s1 = gio::Menu::new();
        s1.append(Some("Nach links drehen"), Some("win.rotate-left"));
        s1.append(Some("Nach rechts drehen"), Some("win.rotate-right"));
        menu.append_section(None, &s1);
        let s2 = gio::Menu::new();
        s2.append(Some("Duplizieren"), Some("win.duplicate-page"));
        s2.append(Some("Leere Seite danach einfügen"), Some("win.insert-blank"));
        s2.append(Some("PDF danach einfügen…"), Some("win.insert-pdf"));
        s2.append(Some("Auswahl exportieren…"), Some("win.export-pages"));
        menu.append_section(None, &s2);
        let s3 = gio::Menu::new();
        s3.append(Some("Löschen"), Some("win.delete-pages"));
        menu.append_section(None, &s3);
        let pop = gtk::PopoverMenu::from_model(Some(&menu));
        pop.set_has_arrow(false);
        pop.set_parent(&self.thumb_list);
        let rc = gtk::GestureClick::new();
        rc.set_button(gdk::BUTTON_SECONDARY);
        let w = Rc::downgrade(self);
        rc.connect_pressed(move |_, _, x, y| {
            let Some(d) = w.upgrade() else { return };
            // angeklickte Seite auswählen, falls nicht schon in der Auswahl
            if let Some(child) = d.thumb_list.pick(x, y, gtk::PickFlags::DEFAULT) {
                let mut wdg = Some(child);
                while let Some(cw) = wdg {
                    if let Ok(pos) = cw.widget_name().parse::<u32>() {
                        if !d.thumb_sel.is_selected(pos) {
                            d.thumb_sel.select_item(pos, true);
                        }
                        break;
                    }
                    wdg = cw.parent();
                }
            }
            pop.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
            pop.popup();
        });
        self.thumb_list.add_controller(rc);
    }

    fn setup_outline(self: &Rc<Self>) {
        let w = Rc::downgrade(self);
        self.outline_box.connect_row_activated(move |_, row| {
            if let Some(d) = w.upgrade()
                && let Ok(p) = row.widget_name().parse::<usize>() {
                    d.goto_page(p, None);
                }
        });
    }

    fn rebuild_outline(&self) {
        while let Some(c) = self.outline_box.first_child() {
            self.outline_box.remove(&c);
        }
        let outline = self.st.borrow().info.as_ref().map(|i| i.outline.clone()).unwrap_or_default();
        fn add(lb: &gtk::ListBox, items: &[engine::OutlineItem], depth: i32) {
            for it in items {
                let lbl = gtk::Label::builder()
                    .label(&it.title)
                    .xalign(0.0)
                    .ellipsize(gtk::pango::EllipsizeMode::End)
                    .tooltip_text(&it.title)
                    .margin_start(depth * 14)
                    .build();
                if depth == 0 {
                    lbl.add_css_class("heading");
                }
                let row = gtk::ListBoxRow::builder().child(&lbl).build();
                match it.page {
                    Some(p) => row.set_widget_name(&p.to_string()),
                    None => row.set_activatable(false),
                }
                lb.append(&row);
                add(lb, &it.children, depth + 1);
            }
        }
        add(&self.outline_box, &outline, 0);
        let has = !outline.is_empty();
        if let Some(page) = self.sidebar_stack.child_by_name("outline") {
            self.sidebar_stack.page(&page).set_visible(has);
            // Umschalter nur zeigen, wenn es etwas umzuschalten gibt
            self.sidebar_switcher.set_visible(has);
        }
    }
}

/// Typ-Konstanten für Mustervergleiche
mod engine_types {
    pub const FREE_TEXT: mupdf::pdf::PdfAnnotationType = mupdf::pdf::PdfAnnotationType::FreeText;
}

/// Zeichen, das einem Punkt am nächsten liegt (Lesereihenfolge-Index)
fn nearest_char(chars: &[TextChar], p: Point) -> Option<usize> {
    let mut best = None;
    let mut best_d = f32::MAX;
    for (i, c) in chars.iter().enumerate() {
        let r = quad_bbox(&c.quad);
        let dx = if p.x < r.x0 { r.x0 - p.x } else if p.x > r.x1 { p.x - r.x1 } else { 0.0 };
        let dy = if p.y < r.y0 { r.y0 - p.y } else if p.y > r.y1 { p.y - r.y1 } else { 0.0 };
        // vertikaler Abstand zählt stärker: Zeile vor Spalte
        let d = dx + dy * 4.0;
        if d < best_d {
            best_d = d;
            best = Some(i);
            if d == 0.0 {
                break;
            }
        }
    }
    best
}

/// Zeichen [a, b] zu einem Quad pro Zeile zusammenfassen
fn line_quads(chars: &[TextChar], a: usize, b: usize) -> Vec<Quad> {
    let mut out: Vec<Quad> = vec![];
    let mut cur_line = u32::MAX;
    for c in chars.iter().take(b + 1).skip(a) {
        if c.c.is_whitespace() && c.line != cur_line {
            continue;
        }
        if c.line == cur_line {
            let q = out.last_mut().unwrap();
            q.ur = c.quad.ur;
            q.lr = c.quad.lr;
        } else {
            out.push(c.quad.clone());
            cur_line = c.line;
        }
    }
    out
}

fn is_pen(g: &impl IsA<gtk::EventController>) -> bool {
    g.current_event().is_some_and(|e| event_is_pen(&e))
}

fn event_is_pen(e: &gdk::Event) -> bool {
    e.device_tool().is_some() || e.device().is_some_and(|d| d.source() == gdk::InputSource::Pen)
}

/// Abstand zwischen den Strecken a–b und c–d (ohne Schnitttest; reicht
/// für den Radierer, da Bewegungsschritte kurz sind)
fn seg_dist(a: Point, b: Point, c: Point, d: Point) -> f32 {
    fn pt_seg(p: Point, a: Point, b: Point) -> f32 {
        let (vx, vy) = (b.x - a.x, b.y - a.y);
        let l = vx * vx + vy * vy;
        let t = if l > 0.0 { (((p.x - a.x) * vx + (p.y - a.y) * vy) / l).clamp(0.0, 1.0) } else { 0.0 };
        (p.x - a.x - t * vx).hypot(p.y - a.y - t * vy)
    }
    // Strecken kreuzen sich?
    let cross = |o: Point, p: Point, q: Point| (p.x - o.x) * (q.y - o.y) - (p.y - o.y) * (q.x - o.x);
    let (d1, d2) = (cross(c, d, a), cross(c, d, b));
    let (d3, d4) = (cross(a, b, c), cross(a, b, d));
    if (d1 > 0.0) != (d2 > 0.0) && (d3 > 0.0) != (d4 > 0.0) {
        return 0.0;
    }
    pt_seg(a, c, d).min(pt_seg(b, c, d)).min(pt_seg(c, a, b)).min(pt_seg(d, a, b))
}

/// Taste 2/3 ohne Druck = Stifttaste beim Schweben (Wayland)
fn barrel_only_hover(ev: &gdk::Event) -> bool {
    ev.axis(gdk::AxisUse::Pressure).is_some_and(|p| p <= 0.0)
}

/// Mauszeiger für den Stift: `Some(farbe)` = Punkt in Stiftfarbe,
/// `None` = Radierer-Kreis (so groß wie der Radierbereich)
fn pen_cursor(color: Option<Rgb>) -> gdk::Cursor {
    thread_local! {
        static CACHE: RefCell<Vec<(Option<(u8, u8, u8)>, gdk::Cursor)>> = const { RefCell::new(Vec::new()) };
    }
    let key = color.map(|c| ((c.0 * 255.0) as u8, (c.1 * 255.0) as u8, (c.2 * 255.0) as u8));
    if let Some(c) = CACHE.with_borrow(|v| v.iter().find(|e| e.0 == key).map(|e| e.1.clone())) {
        return c;
    }
    // Pixel: Abstand zur Mitte -> Farbe (nicht vormultipliziert)
    let (n, paint): (i32, Box<dyn Fn(f32) -> [f32; 4]>) = match key {
        Some((r, g, b)) => {
            let col = [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0];
            (9, Box::new(move |d: f32| {
                // gefüllter Punkt mit hellem Rand (sichtbar auf dunklem Grund)
                let core = (2.6 - d).clamp(0.0, 1.0);
                let rim = (3.8 - d).clamp(0.0, 1.0);
                let a = rim;
                let k = if a > 0.0 { core / a } else { 0.0 };
                [col[0] * k + (1.0 - k), col[1] * k + (1.0 - k), col[2] * k + (1.0 - k), a * if core > 0.0 { 1.0 } else { 0.85 }]
            }))
        }
        None => (21, Box::new(|d: f32| {
            // dunkler Ring mit hellem Saum, innen leicht abgedunkelt
            let ring = (1.0 - (d - 8.0).abs()).clamp(0.0, 1.0);
            let halo = (1.0 - (d - 8.0).abs() / 2.0).clamp(0.0, 1.0);
            let fill = if d < 8.0 { 0.12 } else { 0.0 };
            let a = ring.max(halo * 0.8).max(fill);
            let v = if ring > 0.3 { 0.2 } else if halo > 0.0 { 1.0 } else { 0.5 };
            [v, v, v, a]
        })),
    };
    let c = (n as f32 - 1.0) / 2.0;
    let mut data = Vec::with_capacity((n * n * 4) as usize);
    for y in 0..n {
        for x in 0..n {
            let d = (x as f32 - c).hypot(y as f32 - c);
            let [r, g, b, a] = paint(d);
            data.extend([r, g, b, a].map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8));
        }
    }
    let tex = gdk::MemoryTexture::new(n, n, gdk::MemoryFormat::R8g8b8a8, &glib::Bytes::from_owned(data), (n * 4) as usize);
    let fallback = gdk::Cursor::from_name("crosshair", None);
    let cursor = gdk::Cursor::from_texture(&tex, n / 2, n / 2, fallback.as_ref());
    CACHE.with_borrow_mut(|v| v.push((key, cursor.clone())));
    cursor
}
