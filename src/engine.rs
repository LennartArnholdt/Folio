//! Der Engine-Thread besitzt das MuPDF-Dokument.
//!
//! MuPDF-Objekte sind nicht `Send`, deshalb lebt das Dokument exklusiv in
//! einem eigenen Thread. Die Oberfläche schickt `Cmd`s und bekommt `Event`s
//! zurück. Render-Aufträge werden gesammelt, doppelte verworfen und die
//! zuletzt angeforderten zuerst bearbeitet, damit beim schnellen Scrollen
//! immer die gerade sichtbare Seite Vorrang hat.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

use mupdf::pdf::{
    PageSelection, PdfObject, PdfAnnotation, PdfAnnotationType,
    PdfDocument, PdfPage, PdfWriteOptions,
};
use mupdf::pdf::document::Encryption;
use mupdf::{Colorspace, Matrix, TextPageFlags};

pub use mupdf::{Point, Quad, Rect};

pub use mupdf::pdf::LineEndingStyle;
pub use mupdf::pdf::WidgetType;

const MAX_UNDO: usize = 30;

/// RGB-Farbe, Komponenten 0..1
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rgb(pub f32, pub f32, pub f32);

impl Rgb {
    fn annot(self) -> mupdf::color::AnnotationColor {
        mupdf::color::AnnotationColor::Rgb { red: self.0, green: self.1, blue: self.2 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Markup {
    Highlight,
    Underline,
    StrikeOut,
    Squiggly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    Rect,
    Ellipse,
    Line,
    Arrow,
}

#[derive(Debug, Clone)]
pub enum Edit {
    AddMarkup { page: usize, kind: Markup, quads: Vec<Quad>, color: Rgb },
    AddInk { page: usize, strokes: Vec<Vec<Point>>, color: Rgb, width: f32, opacity: f32 },
    AddShape { page: usize, kind: Shape, a: Point, b: Point, color: Rgb, fill: Option<Rgb>, width: f32 },
    AddFreeText { page: usize, rect: Rect, text: String, size: f32, color: Rgb },
    AddNote { page: usize, at: Point, text: String, color: Rgb },
    AddRedact { page: usize, rect: Rect },
    ApplyRedactions,
    AddImage { page: usize, rect: Rect, path: PathBuf },
    DeleteAnnot { page: usize, idx: usize },
    /// Striche einer Freihand-Annotation ersetzen (Radierer)
    SetInkStrokes { page: usize, idx: usize, strokes: Vec<Vec<Point>> },
    /// Mehrere Annotationen in einem Schritt löschen (Radierer)
    DeleteAnnots { page: usize, idxs: Vec<usize> },
    MoveAnnot { page: usize, idx: usize, dx: f32, dy: f32 },
    SetAnnotContents { page: usize, idx: usize, text: String },
    SetAnnotColor { page: usize, idx: usize, color: Rgb },
    SetField { page: usize, xref: i32, value: String },
    ToggleCheckbox { page: usize, xref: i32 },
    RotatePages { pages: Vec<usize>, delta: i32 },
    DeletePages { pages: Vec<usize> },
    InsertBlank { at: usize, w: f32, h: f32 },
    DuplicatePage { page: usize },
    /// `temp`: Quelldatei danach löschen (Seiten aus anderem Tab)
    InsertPdf { at: usize, path: PathBuf, temp: bool },
    /// Mehrere Seiten an Position `to` (Index vor dem Verschieben) bewegen
    MovePages { pages: Vec<usize>, to: usize },
    SetMetadata { title: String, author: String, subject: String, keywords: String },
}

#[derive(Debug, Clone, Default)]
pub struct SaveOpts {
    pub password: Option<String>,
}

pub enum Cmd {
    Open { path: PathBuf, password: Option<String> },
    Render { page: usize, scale: f32, version: u64, thumb: bool },
    /// Haupt-Renderaufträge außerhalb [lo, hi] verwerfen
    Retain { lo: usize, hi: usize },
    PageMeta { page: usize },
    PageText { page: usize },
    Search { query: String, id: u64 },
    Edit(Edit),
    Undo,
    Redo,
    Save { path: PathBuf, opts: SaveOpts },
    Export { pages: Vec<usize>, path: PathBuf },
    /// Export mit direkter Antwort (Seiten in einen anderen Tab ziehen)
    ExportSync { pages: Vec<usize>, path: PathBuf, reply: Sender<bool> },
    /// Synchroner Render für den Druck
    RenderSync { page: usize, scale: f32, reply: Sender<Option<Bitmap>> },
}

#[derive(Debug, Clone)]
pub struct Bitmap {
    pub w: i32,
    pub h: i32,
    pub stride: usize,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
pub struct PageSize {
    pub x0: f32,
    pub y0: f32,
    pub w: f32,
    pub h: f32,
}

#[derive(Debug, Clone)]
pub struct OutlineItem {
    pub title: String,
    pub page: Option<usize>,
    pub children: Vec<OutlineItem>,
}

#[derive(Debug, Clone)]
pub struct AnnotInfo {
    pub idx: usize,
    pub kind: PdfAnnotationType,
    pub rect: Rect,
    pub contents: String,
    /// Striche einer sichtbaren Freihand-Annotation (Seitenkoordinaten),
    /// sonst leer. Freihand wird nicht mitgerendert, sondern von der
    /// Oberfläche als Overlay gezeichnet.
    pub ink: Vec<Vec<Point>>,
    /// Farbe, Breite, Deckkraft der Freihand-Annotation
    pub ink_style: (Rgb, f32, f32),
}

#[derive(Debug, Clone)]
pub struct WidgetInfo {
    pub xref: i32,
    pub kind: WidgetType,
    pub rect: Rect,
    pub value: String,
    pub name: String,
    pub readonly: bool,
    /// Auswahlmöglichkeiten bei Combo-/Listboxen
    pub options: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct LinkInfo {
    pub rect: Rect,
    pub uri: String,
    pub page: Option<usize>,
    pub y: Option<f32>,
}

#[derive(Debug, Clone, Default)]
pub struct PageMeta {
    pub annots: Vec<AnnotInfo>,
    pub widgets: Vec<WidgetInfo>,
    pub links: Vec<LinkInfo>,
}

#[derive(Debug, Clone)]
pub struct TextChar {
    pub c: char,
    pub quad: Quad,
    /// Zeilen-Index (für Zeilenumbrüche beim Kopieren)
    pub line: u32,
}

#[derive(Debug, Clone, Default)]
pub struct Metadata {
    pub title: String,
    pub author: String,
    pub subject: String,
    pub keywords: String,
    pub creator: String,
    pub producer: String,
    pub format: String,
    pub encryption: String,
}

#[derive(Debug, Clone)]
pub struct DocInfo {
    pub version: u64,
    pub pages: Vec<PageSize>,
    pub outline: Vec<OutlineItem>,
    pub meta: Metadata,
    pub can_undo: bool,
    pub can_redo: bool,
    pub dirty: bool,
}

pub enum Event {
    NeedPassword { retry: bool },
    OpenFailed(String),
    Opened(DocInfo),
    /// Dokument verändert. `pages = None` heißt: Struktur geändert, alles neu.
    Changed { info: DocInfo, pages: Option<Vec<usize>> },
    Rendered { page: usize, scale: f32, version: u64, thumb: bool, bmp: Bitmap },
    PageMeta { page: usize, version: u64, meta: PageMeta },
    PageText { page: usize, version: u64, chars: Vec<TextChar> },
    SearchHits { id: u64, page: usize, quads: Vec<Quad> },
    SearchDone { id: u64 },
    Saved { path: PathBuf },
    Exported { path: PathBuf },
    Error(String),
}

pub fn spawn(events: async_channel::Sender<Event>) -> Sender<Cmd> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("pdf-engine".into())
        .spawn(move || Engine::new(events).run(rx))
        .expect("Engine-Thread");
    tx
}

struct RenderJob {
    page: usize,
    scale: f32,
    version: u64,
    thumb: bool,
}

struct Engine {
    ev: async_channel::Sender<Event>,
    doc: Option<PdfDocument>,
    version: u64,
    undo: Vec<Vec<u8>>,
    redo: Vec<Vec<u8>>,
    /// Anzahl Änderungen seit dem letzten Speichern (None = Stand unerreichbar)
    edits_since_save: Option<i64>,
    renders: VecDeque<RenderJob>,
    retain: (usize, usize),
    search: Option<(String, u64, usize)>,
    /// Passwort des geöffneten Dokuments: beim Speichern wird wieder
    /// verschlüsselt, damit Strg+S den Schutz nicht still entfernt
    password: Option<String>,
}

type R<T> = Result<T, mupdf::Error>;

fn err<E: std::fmt::Display>(e: E) -> mupdf::Error {
    mupdf::Error::InvalidArgument(e.to_string())
}

impl Engine {
    fn new(ev: async_channel::Sender<Event>) -> Self {
        Engine {
            ev,
            doc: None,
            version: 1,
            undo: vec![],
            redo: vec![],
            edits_since_save: Some(0),
            renders: VecDeque::new(),
            retain: (0, usize::MAX),
            search: None,
            password: None,
        }
    }

    fn send(&self, e: Event) {
        let _ = self.ev.send_blocking(e);
    }

    fn run(mut self, rx: Receiver<Cmd>) {
        loop {
            // Blockierend warten, wenn nichts zu tun ist
            let idle = self.renders.is_empty() && self.search.is_none();
            let first = if idle {
                match rx.recv() {
                    Ok(c) => Some(c),
                    Err(_) => return,
                }
            } else {
                match rx.recv_timeout(Duration::ZERO) {
                    Ok(c) => Some(c),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            };
            if let Some(c) = first {
                self.handle(c);
                // alles, was schon wartet, sofort einsammeln
                while let Ok(c) = rx.try_recv() {
                    self.handle(c);
                }
            }
            // Eine Einheit Hintergrundarbeit, dann wieder auf Befehle schauen
            if let Some(job) = self.renders.pop_back() {
                self.render(job);
            } else if self.search.is_some() {
                self.search_step();
            }
        }
    }

    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Open { path, password } => self.open(&path, password),
            Cmd::Render { page, scale, version, thumb } => {
                self.renders.retain(|j| !(j.page == page && j.thumb == thumb));
                self.renders.push_back(RenderJob { page, scale, version, thumb });
            }
            Cmd::Retain { lo, hi } => {
                self.retain = (lo, hi);
                self.renders.retain(|j| j.thumb || (j.page >= lo && j.page <= hi));
            }
            Cmd::PageMeta { page } => {
                if let Ok(meta) = self.page_meta(page) {
                    self.send(Event::PageMeta { page, version: self.version, meta });
                }
            }
            Cmd::PageText { page } => {
                if let Ok(chars) = self.page_text(page) {
                    self.send(Event::PageText { page, version: self.version, chars });
                }
            }
            Cmd::Search { query, id } => {
                if query.is_empty() {
                    self.search = None;
                    self.send(Event::SearchDone { id });
                } else {
                    self.search = Some((query, id, 0));
                }
            }
            Cmd::Edit(e) => self.edit(e),
            Cmd::Undo => self.undo_redo(true),
            Cmd::Redo => self.undo_redo(false),
            Cmd::Save { path, opts } => match self.save(&path, &opts) {
                Ok(()) => {
                    if opts.password.is_some() {
                        self.password = opts.password.clone();
                    }
                    self.edits_since_save = Some(0);
                    self.send(Event::Saved { path });
                    self.changed(Some(vec![]));
                }
                Err(e) => self.send(Event::Error(format!("Speichern fehlgeschlagen: {e}"))),
            },
            Cmd::Export { pages, path } => match self.export(&pages, &path) {
                Ok(()) => self.send(Event::Exported { path }),
                Err(e) => self.send(Event::Error(format!("Export fehlgeschlagen: {e}"))),
            },
            Cmd::ExportSync { pages, path, reply } => {
                let _ = reply.send(self.export(&pages, &path).is_ok());
            }
            Cmd::RenderSync { page, scale, reply } => {
                let _ = reply.send(self.render_bitmap(page, scale, false).ok());
            }
        }
    }

    // ---------- Öffnen / Infos ----------

    fn open(&mut self, path: &Path, password: Option<String>) {
        let mut doc = match PdfDocument::open(path.to_string_lossy().as_ref()) {
            Ok(d) => d,
            Err(e) => return self.send(Event::OpenFailed(e.to_string())),
        };
        if doc.needs_password().unwrap_or(false) {
            match password {
                None => return self.send(Event::NeedPassword { retry: false }),
                Some(pw) => {
                    if !doc.authenticate(&pw).unwrap_or(false) {
                        return self.send(Event::NeedPassword { retry: true });
                    }
                    self.password = Some(pw);
                }
            }
        }
        self.doc = Some(doc);
        match self.info() {
            Ok(info) => self.send(Event::Opened(info)),
            Err(e) => self.send(Event::OpenFailed(e.to_string())),
        }
    }

    fn doc(&self) -> R<&PdfDocument> {
        self.doc.as_ref().ok_or_else(|| err("kein Dokument"))
    }
    fn doc_mut(&mut self) -> R<&mut PdfDocument> {
        self.doc.as_mut().ok_or_else(|| err("kein Dokument"))
    }

    fn info(&self) -> R<DocInfo> {
        let doc = self.doc()?;
        let n = doc.page_count()?;
        let mut pages = Vec::with_capacity(n as usize);
        for i in 0..n {
            let b = doc.load_page(i)?.bounds()?;
            pages.push(PageSize { x0: b.x0, y0: b.y0, w: b.x1 - b.x0, h: b.y1 - b.y0 });
        }
        let outline = doc
            .outlines()
            .map(|o| o.iter().map(conv_outline).collect())
            .unwrap_or_default();
        use mupdf::document::MetadataName as M;
        let md = |m| doc.metadata(m).unwrap_or_default();
        let meta = Metadata {
            title: md(M::Title),
            author: md(M::Author),
            subject: md(M::Subject),
            keywords: md(M::Keywords),
            creator: md(M::Creator),
            producer: md(M::Producer),
            format: md(M::Format),
            encryption: md(M::Encryption),
        };
        Ok(DocInfo {
            version: self.version,
            pages,
            outline,
            meta,
            can_undo: !self.undo.is_empty(),
            can_redo: !self.redo.is_empty(),
            dirty: self.edits_since_save != Some(0),
        })
    }

    fn changed(&mut self, pages: Option<Vec<usize>>) {
        if pages.as_ref().is_none_or(|p| !p.is_empty()) {
            self.version += 1;
        }
        // Veraltete Aufträge wegwerfen; die Oberfläche fordert neu an
        self.renders.clear();
        match self.info() {
            Ok(info) => self.send(Event::Changed { info, pages }),
            Err(e) => self.send(Event::Error(e.to_string())),
        }
    }

    fn page_meta(&self, page: usize) -> R<PageMeta> {
        let doc = self.doc()?;
        let p = doc.load_pdf_page(page as i32)?;
        let mut meta = PageMeta::default();
        for (idx, a) in p.annotations().enumerate() {
            let kind = a.r#type()?;
            if matches!(kind, PdfAnnotationType::Popup | PdfAnnotationType::Link) {
                continue;
            }
            meta.annots.push(AnnotInfo {
                idx,
                kind,
                rect: a.bounds()?,
                contents: a.contents().ok().flatten().unwrap_or("").to_string(),
                ink: if kind == PdfAnnotationType::Ink && ink_visible(&a) { a.ink_list().unwrap_or_default() } else { Vec::new() },
                ink_style: if kind == PdfAnnotationType::Ink {
                    let c = match a.color().ok().flatten() {
                        Some(mupdf::color::AnnotationColor::Rgb { red, green, blue }) => Rgb(red, green, blue),
                        Some(mupdf::color::AnnotationColor::Gray(g)) => Rgb(g, g, g),
                        Some(mupdf::color::AnnotationColor::Cmyk { cyan, magenta, yellow, key }) => {
                            Rgb((1. - cyan) * (1. - key), (1. - magenta) * (1. - key), (1. - yellow) * (1. - key))
                        }
                        None => Rgb(0., 0., 0.),
                    };
                    (c, a.border_width().unwrap_or(1.0), a.opacity().unwrap_or(1.0))
                } else {
                    (Rgb(0., 0., 0.), 1.0, 1.0)
                },
            });
        }
        for w in p.widgets() {
            meta.widgets.push(WidgetInfo {
                xref: w.xref()?,
                kind: w.r#type()?,
                rect: w.annotation().bounds()?,
                value: w.value().ok().flatten().unwrap_or_default(),
                name: w.label().ok().flatten().or(w.name().ok().flatten()).unwrap_or_default(),
                readonly: w.is_readonly().unwrap_or(false),
                options: choice_options(w.annotation()),
            });
        }
        if let Ok(links) = p.links() {
            for l in links {
                let (page, y) = match &l.dest {
                    Some(d) => (Some(d.loc.page_number as usize), dest_y(&d.kind)),
                    None => (None, None),
                };
                meta.links.push(LinkInfo { rect: l.bounds, uri: l.uri.clone(), page, y });
            }
        }
        Ok(meta)
    }

    fn page_text(&self, page: usize) -> R<Vec<TextChar>> {
        let p = self.doc()?.load_page(page as i32)?;
        let tp = p.to_text_page(TextPageFlags::empty())?;
        let mut out = vec![];
        let mut line_no = 0u32;
        for block in tp.blocks() {
            for line in block.lines() {
                for ch in line.chars() {
                    if let Some(c) = ch.char() {
                        out.push(TextChar { c, quad: ch.quad(), line: line_no });
                    }
                }
                line_no += 1;
            }
        }
        Ok(out)
    }

    // ---------- Rendern ----------

    /// `hide_ink`: sichtbare Freihand-Annotationen weglassen (die Ansicht
    /// zeichnet sie selbst, damit Schreiben/Radieren ohne Neurendern geht)
    fn render_bitmap(&self, page: usize, scale: f32, hide_ink: bool) -> R<Bitmap> {
        let p = self.doc()?.load_pdf_page(page as i32)?;
        let mut hidden = Vec::new();
        if hide_ink {
            for mut a in p.annotations() {
                if a.r#type()? == PdfAnnotationType::Ink && ink_visible(&a) {
                    let f = a.flags()?;
                    a.set_flags(mupdf::pdf::annotation::AnnotationFlags::from_bits_retain(f.bits() | mupdf::pdf::annotation::AnnotationFlags::IS_HIDDEN.bits()))?;
                    hidden.push((a, f));
                }
            }
        }
        let b = p.bounds()?;
        let mut m = Matrix::new_scale(scale, scale);
        m.pre_translate(-b.x0, -b.y0);
        let pix = p.to_pixmap(&m, &Colorspace::device_rgb(), false, true);
        for (mut a, f) in hidden {
            a.set_flags(f)?;
        }
        let pix = pix?;
        Ok(Bitmap {
            w: pix.width() as i32,
            h: pix.height() as i32,
            stride: pix.stride() as usize,
            data: pix.samples().to_vec(),
        })
    }

    fn render(&mut self, job: RenderJob) {
        if job.version != self.version {
            return;
        }
        if !job.thumb && (job.page < self.retain.0 || job.page > self.retain.1) {
            return;
        }
        match self.render_bitmap(job.page, job.scale, !job.thumb) {
            Ok(bmp) => self.send(Event::Rendered {
                page: job.page,
                scale: job.scale,
                version: job.version,
                thumb: job.thumb,
                bmp,
            }),
            Err(e) => eprintln!("Render Seite {}: {e}", job.page),
        }
    }

    fn search_step(&mut self) {
        let Some((query, id, page)) = self.search.take() else { return };
        let n = self.doc.as_ref().and_then(|d| d.page_count().ok()).unwrap_or(0) as usize;
        if page >= n {
            self.send(Event::SearchDone { id });
            return;
        }
        if let Ok(p) = self.doc().and_then(|d| d.load_page(page as i32))
            && let Ok(hits) = p.search(&query, 500)
                && !hits.is_empty() {
                    self.send(Event::SearchHits { id, page, quads: hits.to_vec() });
                }
        self.search = Some((query, id, page + 1));
    }

    // ---------- Bearbeiten ----------

    fn snapshot(&self) -> R<Vec<u8>> {
        let mut buf = vec![];
        self.doc()?.write_to(&mut buf)?;
        Ok(buf)
    }

    fn edit(&mut self, e: Edit) {
        let snap = match self.snapshot() {
            Ok(s) => s,
            Err(e) => return self.send(Event::Error(e.to_string())),
        };
        match self.apply(e) {
            Ok(pages) => {
                self.undo.push(snap);
                if self.undo.len() > MAX_UNDO {
                    self.undo.remove(0);
                }
                self.redo.clear();
                self.edits_since_save = self.edits_since_save.map(|n| n + 1);
                // Wenn der gespeicherte Stand im Redo-Stapel lag, ist er nun weg
                if matches!(self.edits_since_save, Some(n) if n <= 0) {
                    self.edits_since_save = None;
                }
                self.changed(pages);
            }
            Err(err) => {
                // Halb ausgeführte Änderung zurückrollen
                if let Ok(d) = PdfDocument::from_bytes(&snap) {
                    self.doc = Some(d);
                }
                self.send(Event::Error(err.to_string()));
                self.changed(None);
            }
        }
    }

    fn undo_redo(&mut self, undo: bool) {
        let (from, to) = if undo { (&mut self.undo, &mut self.redo) } else { (&mut self.redo, &mut self.undo) };
        let Some(snap) = from.pop() else { return };
        let _ = to; // borrowck
        let cur = match self.snapshot() {
            Ok(s) => s,
            Err(e) => return self.send(Event::Error(e.to_string())),
        };
        match PdfDocument::from_bytes(&snap) {
            Ok(d) => {
                self.doc = Some(d);
                if undo {
                    self.redo.push(cur);
                    self.edits_since_save = self.edits_since_save.map(|n| n - 1);
                } else {
                    self.undo.push(cur);
                    self.edits_since_save = self.edits_since_save.map(|n| n + 1);
                }
                self.changed(None);
            }
            Err(e) => self.send(Event::Error(e.to_string())),
        }
    }

    fn insert_pdf(doc: &mut PdfDocument, at: usize, path: &Path) -> R<()> {
        let src = PdfDocument::open(path.to_string_lossy().as_ref())?;
        if src.needs_password()? {
            return Err(err("Die einzufügende Datei ist passwortgeschützt"));
        }
        let n = doc.page_count()? as usize;
        let pages: Vec<usize> = (0..src.page_count()? as usize).collect();
        graft_pages(doc, &src, &pages, at.min(n))
    }

    fn annot_at(page: &PdfPage, idx: usize) -> R<PdfAnnotation> {
        page.annotations().nth(idx).ok_or_else(|| err("Annotation nicht gefunden"))
    }

    /// Führt eine Änderung aus; liefert die betroffenen Seiten (None = alle)
    fn apply(&mut self, e: Edit) -> R<Option<Vec<usize>>> {
        let doc = self.doc_mut()?;
        Ok(match e {
            Edit::AddMarkup { page, kind, quads, color } => {
                let mut p = doc.load_pdf_page(page as i32)?;
                let mut a = match kind {
                    Markup::Highlight => p.add_highlight_annotation(quads)?,
                    Markup::Underline => p.add_underline_annotation(quads)?,
                    Markup::StrikeOut => p.add_strikeout_annotation(quads)?,
                    Markup::Squiggly => p.add_squiggly_annotation(quads)?,
                };
                a.set_color(color.annot())?;
                a.update()?;
                Some(vec![page])
            }
            Edit::AddInk { page, strokes, color, width, opacity } => {
                let mut p = doc.load_pdf_page(page as i32)?;
                let mut a = p.add_ink_annotation(strokes)?;
                a.set_color(color.annot())?;
                a.set_border_width(width)?;
                a.set_opacity(opacity)?;
                a.update()?;
                Some(vec![page])
            }
            Edit::AddShape { page, kind, a, b, color, fill, width } => {
                let mut p = doc.load_pdf_page(page as i32)?;
                let rect = Rect {
                    x0: a.x.min(b.x),
                    y0: a.y.min(b.y),
                    x1: a.x.max(b.x),
                    y1: a.y.max(b.y),
                };
                let mut an = match kind {
                    Shape::Rect => p.add_rect_annotation(rect)?,
                    Shape::Ellipse => p.add_circle_annotation(rect)?,
                    Shape::Line | Shape::Arrow => p.add_line_annotation(a, b)?,
                };
                if kind == Shape::Arrow {
                    an.set_line_ending_styles(LineEndingStyle::None, LineEndingStyle::OpenArrow)?;
                }
                an.set_color(color.annot())?;
                if let Some(f) = fill {
                    an.set_interior_color(f.annot())?;
                }
                an.set_border_width(width)?;
                an.update()?;
                Some(vec![page])
            }
            Edit::AddFreeText { page, rect, text, size, color } => {
                let mut p = doc.load_pdf_page(page as i32)?;
                let mut a = p.add_free_text_annotation(rect, &text)?;
                a.set_default_appearance("Helv", size, Some(color.annot()))?;
                a.set_border_width(0.0)?;
                a.update()?;
                Some(vec![page])
            }
            Edit::AddNote { page, at, text, color } => {
                let mut p = doc.load_pdf_page(page as i32)?;
                let rect = Rect { x0: at.x, y0: at.y, x1: at.x + 20.0, y1: at.y + 20.0 };
                let mut a = p.add_text_annotation(rect, &text)?;
                a.set_color(color.annot())?;
                a.set_icon_name("Comment")?;
                a.update()?;
                Some(vec![page])
            }
            Edit::AddRedact { page, rect } => {
                let mut p = doc.load_pdf_page(page as i32)?;
                let mut a = p.add_redact_annotation(rect)?;
                a.update()?;
                Some(vec![page])
            }
            Edit::ApplyRedactions => {
                let n = doc.page_count()?;
                let mut touched = vec![];
                for i in 0..n {
                    let mut p = doc.load_pdf_page(i)?;
                    let has = p
                        .annotations()
                        .any(|a| matches!(a.r#type(), Ok(PdfAnnotationType::Redact)));
                    if has {
                        p.apply_redactions()?;
                        touched.push(i as usize);
                    }
                }
                Some(touched)
            }
            Edit::AddImage { page, rect, path } => {
                let data = std::fs::read(&path).map_err(err)?;
                let mut p = doc.load_pdf_page(page as i32)?;
                // Bestehenden Inhalt in q…Q kapseln: viele PDFs (Browser,
                // Office) lassen eine gespiegelte Transformation offen, die
                // sonst auf das Bild durchschlägt (kopfüber, falsche Stelle)
                p.wrap_contents(doc)?;
                let img = doc.add_image(&mupdf::Image::from_bytes(&data)?)?;
                let xref = img.as_indirect()?;
                let name = format!("FolioImg{xref}");
                let mut res = p.resources()?;
                let mut xobj = match res.get_dict("XObject")? {
                    Some(x) => x,
                    None => {
                        let d = doc.new_dict()?;
                        res.dict_put("XObject", d)?;
                        res.get_dict("XObject")?.ok_or_else(|| err("XObject"))?
                    }
                };
                xobj.dict_put(name.as_str(), img)?;
                // Einheitsquadrat des Bildes (Ursprung unten links) -> Rechteck
                // in Seitenkoordinaten (oben links) -> PDF-Raum der Seite
                let inv = p.ctm()?.invert().ok_or_else(|| err("Seitenmatrix nicht invertierbar"))?;
                let mut m = Matrix::new(rect.x1 - rect.x0, 0.0, 0.0, -(rect.y1 - rect.y0), rect.x0, rect.y1);
                m.concat(inv);
                let cs = format!("q {} {} {} {} {} {} cm /{name} Do Q\n", m.a, m.b, m.c, m.d, m.e, m.f);
                p.insert_contents(doc, cs.as_bytes(), true)?;
                Some(vec![page])
            }
            Edit::DeleteAnnot { page, idx } => {
                let mut p = doc.load_pdf_page(page as i32)?;
                let a = Self::annot_at(&p, idx)?;
                p.delete_annotation(a)?;
                Some(vec![page])
            }
            Edit::SetInkStrokes { page, idx, strokes } => {
                let p = doc.load_pdf_page(page as i32)?;
                let mut a = Self::annot_at(&p, idx)?;
                a.set_ink_list(strokes)?;
                a.update()?;
                Some(vec![page])
            }
            Edit::DeleteAnnots { page, mut idxs } => {
                let mut p = doc.load_pdf_page(page as i32)?;
                // von hinten löschen, damit die Indizes gültig bleiben
                idxs.sort_unstable();
                idxs.dedup();
                for idx in idxs.into_iter().rev() {
                    let a = Self::annot_at(&p, idx)?;
                    p.delete_annotation(a)?;
                }
                Some(vec![page])
            }
            Edit::MoveAnnot { page, idx, dx, dy } => {
                let p = doc.load_pdf_page(page as i32)?;
                let mut a = Self::annot_at(&p, idx)?;
                move_annot(&mut a, dx, dy)?;
                a.update()?;
                Some(vec![page])
            }
            Edit::SetAnnotContents { page, idx, text } => {
                let p = doc.load_pdf_page(page as i32)?;
                let mut a = Self::annot_at(&p, idx)?;
                a.set_contents(&text)?;
                a.update()?;
                Some(vec![page])
            }
            Edit::SetAnnotColor { page, idx, color } => {
                let p = doc.load_pdf_page(page as i32)?;
                let mut a = Self::annot_at(&p, idx)?;
                if a.r#type()? == PdfAnnotationType::FreeText {
                    let size = a.default_appearance().ok().flatten().map(|d| d.size).unwrap_or(12.0);
                    a.set_default_appearance("Helv", size, Some(color.annot()))?;
                } else {
                    a.set_color(color.annot())?;
                }
                a.update()?;
                Some(vec![page])
            }
            Edit::SetField { page, xref, value } => {
                let p = doc.load_pdf_page(page as i32)?;
                let mut w = p.load_widget(xref)?.ok_or_else(|| err("Feld nicht gefunden"))?;
                w.set_value(doc, &value, false)?;
                w.update()?;
                drop(p);
                let _ = doc.calculate_form();
                // Formularfelder können über mehrere Seiten verknüpft sein
                None
            }
            Edit::ToggleCheckbox { page, xref } => {
                let p = doc.load_pdf_page(page as i32)?;
                let mut w = p.load_widget(xref)?.ok_or_else(|| err("Feld nicht gefunden"))?;
                let on = checkbox_on_state(w.annotation()).unwrap_or_else(|| "Yes".into());
                let cur = w.value()?.unwrap_or_default();
                let new = if cur == on { "Off".to_string() } else { on };
                w.set_value(doc, &new, false)?;
                w.update()?;
                None
            }
            Edit::RotatePages { pages, delta } => {
                for i in pages {
                    let mut p = doc.load_pdf_page(i as i32)?;
                    let r = (p.rotation()? + delta).rem_euclid(360);
                    p.set_rotation(r)?;
                }
                None
            }
            Edit::DeletePages { mut pages } => {
                pages.sort_unstable();
                pages.dedup();
                if pages.len() >= doc.page_count()? as usize {
                    return Err(err("Mindestens eine Seite muss übrig bleiben"));
                }
                doc.delete_pages(PageSelection::Pages(pages))?;
                None
            }
            Edit::InsertBlank { at, w, h } => {
                doc.new_page_at(at as i32, mupdf::Size { width: w, height: h })?;
                None
            }
            Edit::DuplicatePage { page } => {
                doc.duplicate_page(page)?;
                None
            }
            Edit::InsertPdf { at, path, temp } => {
                let res = Self::insert_pdf(doc, at, &path);
                if temp {
                    let _ = std::fs::remove_file(&path);
                }
                res?;
                None
            }
            Edit::MovePages { mut pages, to } => {
                let n = doc.page_count()? as usize;
                pages.sort_unstable();
                pages.dedup();
                pages.retain(|&p| p < n);
                let to = to.min(n);
                let before = pages.iter().filter(|&&p| p < to).count();
                let rest: Vec<usize> = (0..n).filter(|p| !pages.contains(p)).collect();
                let idx = to - before;
                let mut order = rest[..idx].to_vec();
                order.extend(&pages);
                order.extend(&rest[idx..]);
                // cur[i] = ursprüngliche Seite an Position i
                let mut cur: Vec<usize> = (0..n).collect();
                for (i, &p) in order.iter().enumerate() {
                    let pos = cur.iter().position(|&x| x == p).unwrap();
                    if pos != i {
                        doc.move_page(pos, i)?;
                        let v = cur.remove(pos);
                        cur.insert(i, v);
                    }
                }
                None
            }
            Edit::SetMetadata { title, author, subject, keywords } => {
                let trailer = doc.trailer()?;
                let mut info = match trailer.get_dict("Info")? {
                    Some(i) => i,
                    None => {
                        let d = doc.new_dict()?;
                        let i = doc.add_object(&d)?;
                        let mut t = trailer;
                        t.dict_put("Info", i.try_clone()?)?;
                        i
                    }
                };
                for (k, v) in [("Title", title), ("Author", author), ("Subject", subject), ("Keywords", keywords)] {
                    if v.is_empty() {
                        info.dict_delete(k)?;
                    } else {
                        info.dict_put(k, doc.new_string(&v)?)?;
                    }
                }
                Some(vec![])
            }
        })
    }

    // ---------- Speichern ----------

    fn save(&mut self, path: &Path, opts: &SaveOpts) -> R<()> {
        let doc = self.doc()?;
        let mut wo = PdfWriteOptions::default();
        wo.set_compress(true).set_compress_fonts(true).set_compress_images(true).set_garbage_level(1);
        if let Some(pw) = opts.password.as_ref().or(self.password.as_ref()) {
            wo.set_encryption(Encryption::Aes256).set_user_password(pw).set_owner_password(pw);
        }
        // In eine temporäre Datei schreiben und atomar umbenennen:
        // so geht bei einem Fehler nie das Original kaputt, und MuPDF kann
        // weiterhin aus der alten (noch geöffneten) Datei lesen.
        let dir = path.parent().unwrap_or(Path::new("."));
        let tmp = dir.join(format!(
            ".{}.tmp{}",
            path.file_name().and_then(|n| n.to_str()).unwrap_or("pdf"),
            std::process::id()
        ));
        doc.save_with_options(tmp.to_string_lossy().as_ref(), wo)?;
        std::fs::rename(&tmp, path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            err(e)
        })?;
        Ok(())
    }

    fn export(&self, pages: &[usize], path: &Path) -> R<()> {
        // Kopie des Dokuments, dann alle anderen Seiten löschen: so bleiben
        // Annotationen, Formulare und Links vollständig erhalten
        let mut out = PdfDocument::from_bytes(&self.snapshot()?)?;
        out.select_pages(PageSelection::Pages(pages.to_vec()))?;
        let mut wo = PdfWriteOptions::default();
        wo.set_compress(true).set_garbage_level(3);
        out.save_with_options(path.to_string_lossy().as_ref(), wo)
    }
}

fn conv_outline(o: &mupdf::Outline) -> OutlineItem {
    OutlineItem {
        title: o.title.clone(),
        page: o.dest.as_ref().map(|d| d.loc.page_number as usize),
        children: o.down.iter().map(conv_outline).collect(),
    }
}

fn dest_y(k: &mupdf::DestinationKind) -> Option<f32> {
    use mupdf::DestinationKind as K;
    match *k {
        K::FitH { top } | K::FitBH { top } => top,
        K::XYZ { top, .. } => top,
        K::FitR { top, .. } => Some(top),
        _ => None,
    }
}

fn choice_options(a: &PdfAnnotation) -> Vec<String> {
    let mut out = vec![];
    let Ok(Some(opt)) = a.object().get_dict_inheritable("Opt") else { return out };
    let n = opt.len().unwrap_or(0);
    for i in 0..n {
        let Ok(Some(item)) = opt.get_array(i as i32) else { continue };
        // Eintrag ist entweder "Text" oder [Exportwert, Anzeigetext]
        let s = if item.is_array().unwrap_or(false) {
            item.get_array(0).ok().flatten().and_then(|v| v.as_string().ok())
        } else {
            item.as_string().ok()
        };
        if let Some(s) = s {
            out.push(s);
        }
    }
    out
}

/// Seiten aus `src` an Position `at` in `dst` einfügen, inklusive
/// Annotationen. MuPDFs eigenes graft_page übernimmt keine /Annots.
fn graft_pages(dst: &mut PdfDocument, src: &PdfDocument, pages: &[usize], at: usize) -> R<()> {
    let mut map = dst.new_graft_map()?;
    for (k, &sp) in pages.iter().enumerate() {
        let sobj = src.find_page(sp as i32)?;
        let mut np = dst.new_dict()?;
        np.dict_put("Type", dst.new_name("Page")?)?;
        // Resources/MediaBox/CropBox/Rotate können vom Seitenbaum geerbt sein
        for key in ["Contents", "Resources", "MediaBox", "CropBox", "BleedBox", "TrimBox", "ArtBox", "Rotate", "UserUnit", "Group"] {
            if let Some(v) = sobj.get_dict_inheritable(key)? {
                np.dict_put(key, map.graft_object(&v)?)?;
            }
        }
        if let Some(annots) = sobj.get_dict("Annots")? {
            let mut arr = dst.new_array()?;
            for i in 0..annots.len()? {
                let Some(a) = annots.get_array(i as i32)? else { continue };
                let Some(copy) = clean_annot(&a)? else { continue };
                let g = map.graft_object(&copy)?;
                arr.array_push(dst.add_object(&g)?)?;
            }
            np.dict_put("Annots", arr)?;
        }
        let page_ref = dst.add_object(&np)?;
        dst.insert_page((at + k) as i32, &page_ref)?;
        // Rückverweis der Annotationen auf die neue Seite setzen
        if let Some(arr) = page_ref.get_dict("Annots")? {
            for i in 0..arr.len()? {
                if let Some(mut a) = arr.get_array(i as i32)? {
                    a.dict_put("P", page_ref.try_clone()?)?;
                }
            }
        }
    }
    Ok(())
}

/// Flache Kopie einer Annotation ohne Verweise, die beim Kopieren ganze
/// fremde Seiten nachziehen würden. `None` = nicht übernehmen.
fn clean_annot(a: &PdfObject) -> R<Option<PdfObject>> {
    let Some(d) = a.resolve()? else { return Ok(None) };
    if !d.is_dict()? {
        return Ok(None);
    }
    let subtype = d.get_dict("Subtype")?.and_then(|s| s.as_name().ok()).unwrap_or_default();
    if subtype == b"Popup" {
        return Ok(None);
    }
    let mut c = d.copy_dict()?;
    c.dict_delete("P")?;
    c.dict_delete("Popup")?;
    match subtype.as_slice() {
        b"Link" => {
            // Sprungziele zeigen auf Seiten des Quelldokuments -> verwerfen,
            // Web-Links behalten
            if c.get_dict("Dest")?.is_some() {
                return Ok(None);
            }
            if let Some(act) = c.get_dict("A")? {
                let s = act.get_dict("S")?.and_then(|s| s.as_name().ok()).unwrap_or_default();
                if s != b"URI" {
                    return Ok(None);
                }
            }
        }
        b"Widget" => {
            // Feld aus dem Formularbaum lösen, geerbte Werte direkt übernehmen
            for key in ["FT", "T", "V", "DV", "Ff", "Opt", "DA", "Q", "MaxLen"] {
                if c.get_dict(key)?.is_none() {
                    if let Some(v) = d.get_dict_inheritable(key)? {
                        c.dict_put(key, v)?;
                    }
                }
            }
            c.dict_delete("Parent")?;
        }
        _ => {}
    }
    Ok(Some(c))
}

fn ink_visible(a: &mupdf::pdf::PdfAnnotation) -> bool {
    use mupdf::pdf::annotation::AnnotationFlags as F;
    a.flags().is_ok_and(|f| !f.intersects(F::IS_HIDDEN | F::NO_VIEW | F::IS_INVISIBLE))
}

fn checkbox_on_state(a: &PdfAnnotation) -> Option<String> {
    let ap = a.object().get_dict("AP").ok()??;
    let n = ap.get_dict("N").ok()??;
    for i in 0..n.dict_len().ok()? {
        let k = n.get_dict_key(i as i32).ok()??;
        let name = String::from_utf8_lossy(&k.as_name().ok()?).into_owned();
        if name != "Off" {
            return Some(name);
        }
    }
    None
}

fn move_annot(a: &mut PdfAnnotation, dx: f32, dy: f32) -> R<()> {
    let sh = |p: Point| Point { x: p.x + dx, y: p.y + dy };
    let shr = |r: Rect| Rect { x0: r.x0 + dx, y0: r.y0 + dy, x1: r.x1 + dx, y1: r.y1 + dy };
    use PdfAnnotationType as T;
    match a.r#type()? {
        T::Ink => {
            let ink = a.ink_list()?;
            a.set_ink_list(ink.into_iter().map(|s| s.into_iter().map(sh).collect::<Vec<_>>()))?;
        }
        T::Line => {
            let (p, q) = a.line()?;
            a.set_line(sh(p), sh(q))?;
        }
        T::Polygon | T::PolyLine => {
            let v = a.vertices()?;
            a.set_vertices(v.into_iter().map(sh))?;
        }
        T::Highlight | T::Underline | T::StrikeOut | T::Squiggly => {
            let q = a.quad_points()?;
            a.set_quad_points(
                q.into_iter()
                    .map(|q| Quad { ul: sh(q.ul), ur: sh(q.ur), ll: sh(q.ll), lr: sh(q.lr) })
                    .collect::<Vec<_>>(),
            )?;
        }
        _ => {
            let r = a.rect()?;
            a.set_rect(shr(r))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const SAMPLE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/sample.pdf");

    struct T {
        tx: Sender<Cmd>,
        rx: async_channel::Receiver<Event>,
    }

    impl T {
        fn open(path: &str) -> (T, DocInfo) {
            let (etx, erx) = async_channel::unbounded();
            let t = T { tx: spawn(etx), rx: erx };
            t.tx.send(Cmd::Open { path: path.into(), password: None }).unwrap();
            let info = match t.next() {
                Event::Opened(i) => i,
                _ => panic!("Öffnen fehlgeschlagen"),
            };
            (t, info)
        }
        fn next(&self) -> Event {
            let start = std::time::Instant::now();
            loop {
                if let Ok(e) = self.rx.try_recv() {
                    return e;
                }
                assert!(start.elapsed() < Duration::from_secs(10), "Zeitüberschreitung");
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        /// Befehl senden und auf `Changed` warten
        fn edit(&self, e: Edit) -> DocInfo {
            self.tx.send(Cmd::Edit(e)).unwrap();
            self.changed()
        }
        fn changed(&self) -> DocInfo {
            loop {
                match self.next() {
                    Event::Changed { info, .. } => return info,
                    Event::Error(e) => panic!("Engine-Fehler: {e}"),
                    _ => {}
                }
            }
        }
        fn meta(&self, page: usize) -> PageMeta {
            self.tx.send(Cmd::PageMeta { page }).unwrap();
            loop {
                if let Event::PageMeta { meta, .. } = self.next() {
                    return meta;
                }
            }
        }
        fn save(&self, path: &Path, opts: SaveOpts) {
            self.tx.send(Cmd::Save { path: path.into(), opts }).unwrap();
            loop {
                match self.next() {
                    Event::Saved { .. } => return,
                    Event::Error(e) => panic!("Speichern: {e}"),
                    _ => {}
                }
            }
        }
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("pdfed-test-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join(name);
        std::fs::copy(SAMPLE, &p).unwrap();
        p
    }

    fn q(x0: f32, y0: f32, x1: f32, y1: f32) -> Quad {
        Rect { x0, y0, x1, y1 }.quad()
    }

    #[test]
    fn annotationen_rueckgaengig_und_speichern() {
        let p = tmp("annot.pdf");
        let (t, info) = T::open(p.to_str().unwrap());
        assert_eq!(info.pages.len(), 7);
        assert!(!info.dirty);
        let pt = |x, y| Point { x, y };
        t.edit(Edit::AddInk { page: 0, strokes: vec![vec![pt(100., 100.), pt(200., 150.)]], color: Rgb(1., 0., 0.), width: 2., opacity: 1. });
        t.edit(Edit::AddMarkup { page: 0, kind: Markup::Highlight, quads: vec![q(72., 72., 300., 90.)], color: Rgb(1., 1., 0.) });
        t.edit(Edit::AddShape { page: 0, kind: Shape::Arrow, a: pt(50., 50.), b: pt(150., 80.), color: Rgb(0., 0., 1.), fill: None, width: 1.5 });
        t.edit(Edit::AddFreeText { page: 0, rect: Rect { x0: 100., y0: 300., x1: 300., y1: 330. }, text: "Hallo".into(), size: 12., color: Rgb(0., 0., 0.) });
        assert_eq!(t.meta(0).annots.len(), 4);
        // Rückgängig: Textfeld weg
        t.tx.send(Cmd::Undo).unwrap();
        let info = t.changed();
        assert!(info.can_redo && info.dirty);
        assert_eq!(t.meta(0).annots.len(), 3);
        // Wiederholen und erneut rückgängig
        t.tx.send(Cmd::Redo).unwrap();
        t.changed();
        assert_eq!(t.meta(0).annots.len(), 4);
        t.tx.send(Cmd::Undo).unwrap();
        t.changed();
        // Verschieben, Kommentar, Löschen
        let ink = t.meta(0).annots.iter().find(|a| a.kind == PdfAnnotationType::Ink).unwrap().clone();
        t.edit(Edit::MoveAnnot { page: 0, idx: ink.idx, dx: 10., dy: 20. });
        let moved = t.meta(0).annots.iter().find(|a| a.kind == PdfAnnotationType::Ink).unwrap().rect;
        assert!((moved.y0 - ink.rect.y0 - 20.).abs() < 0.5, "{moved:?} vs {:?}", ink.rect);
        t.edit(Edit::SetAnnotContents { page: 0, idx: ink.idx, text: "Kommentar".into() });
        assert_eq!(t.meta(0).annots.iter().find(|a| a.idx == ink.idx).unwrap().contents, "Kommentar");
        let arrow = t.meta(0).annots.iter().find(|a| a.kind == PdfAnnotationType::Line).unwrap().idx;
        // Freihand-Striche sind abrufbar und lassen sich gemeinsam radieren
        let m = t.meta(0);
        let ink = m.annots.iter().find(|a| a.kind == PdfAnnotationType::Ink).expect("Ink fehlt");
        assert_eq!(ink.ink.len(), 1);
        assert!((ink.ink[0][0].x - 110.).abs() < 0.5 && (ink.ink[0][0].y - 120.).abs() < 0.5, "{:?}", ink.ink);
        let n = m.annots.len();
        t.edit(Edit::AddInk { page: 0, strokes: vec![vec![pt(10., 10.), pt(20., 20.)]], color: Rgb(0., 0., 0.), width: 1., opacity: 1. });
        let inks: Vec<usize> = t.meta(0).annots.iter().filter(|a| a.kind == PdfAnnotationType::Ink).map(|a| a.idx).collect();
        t.edit(Edit::DeleteAnnots { page: 0, idxs: inks });
        assert_eq!(t.meta(0).annots.len(), n - 1, "Radieren entfernt falsche Anzahl");
        t.tx.send(Cmd::Undo).unwrap();
        t.changed();
        assert_eq!(t.meta(0).annots.len(), n + 1, "Radieren nicht in einem Schritt rückgängig");
        // einzelnen Strich aus einer Annotation entfernen
        t.edit(Edit::AddInk { page: 0, strokes: vec![vec![pt(10., 10.), pt(20., 20.)], vec![pt(30., 30.), pt(40., 40.)]], color: Rgb(0., 0., 0.), width: 1., opacity: 1. });
        let two = t.meta(0).annots.iter().rfind(|a| a.kind == PdfAnnotationType::Ink).unwrap().clone();
        assert_eq!(two.ink.len(), 2);
        t.edit(Edit::SetInkStrokes { page: 0, idx: two.idx, strokes: vec![two.ink[1].clone()] });
        let one = t.meta(0).annots.iter().find(|a| a.idx == two.idx).unwrap().clone();
        assert_eq!(one.ink.len(), 1);
        assert!((one.ink[0][0].x - 30.).abs() < 0.5, "{:?}", one.ink);
        t.edit(Edit::DeleteAnnot { page: 0, idx: two.idx });
        let extra = t.meta(0).annots.iter().rfind(|a| a.kind == PdfAnnotationType::Ink).unwrap().idx;
        t.edit(Edit::DeleteAnnot { page: 0, idx: extra });
        let arrow = t.meta(0).annots.iter().find(|a| a.kind == PdfAnnotationType::Line).unwrap().idx;
        let info = t.edit(Edit::DeleteAnnot { page: 0, idx: arrow });
        assert!(info.dirty);
        // Über das Original speichern, neu öffnen
        t.save(&p, SaveOpts::default());
        let (t2, info2) = T::open(p.to_str().unwrap());
        assert!(!info2.dirty);
        let kinds: Vec<_> = t2.meta(0).annots.iter().map(|a| a.kind).collect();
        assert_eq!(kinds, vec![PdfAnnotationType::Ink, PdfAnnotationType::Highlight]);
    }

    #[test]
    fn formulare_ausfuellen() {
        let p = tmp("form.pdf");
        let (t, _) = T::open(p.to_str().unwrap());
        let m = t.meta(4);
        let find = |m: &PageMeta, k: WidgetType| m.widgets.iter().find(|w| w.kind == k).unwrap().clone();
        let text = find(&m, WidgetType::Text);
        let check = find(&m, WidgetType::Checkbox);
        let combo = find(&m, WidgetType::Combobox);
        assert_eq!(combo.options, vec!["Rot", "Grün", "Blau"]);
        t.edit(Edit::SetField { page: 4, xref: text.xref, value: "Lennart".into() });
        t.edit(Edit::SetField { page: 4, xref: combo.xref, value: "Blau".into() });
        t.edit(Edit::ToggleCheckbox { page: 4, xref: check.xref });
        let m = t.meta(4);
        assert_eq!(find(&m, WidgetType::Text).value, "Lennart");
        assert_eq!(find(&m, WidgetType::Combobox).value, "Blau");
        let on = find(&m, WidgetType::Checkbox).value;
        assert_ne!(on, "Off");
        t.save(&p, SaveOpts::default());
        let (t2, _) = T::open(p.to_str().unwrap());
        let m = t2.meta(4);
        assert_eq!(find(&m, WidgetType::Text).value, "Lennart");
        assert_eq!(find(&m, WidgetType::Checkbox).value, on);
        // zweites Umschalten = wieder aus
        t2.edit(Edit::ToggleCheckbox { page: 4, xref: check.xref });
        assert_eq!(find(&t2.meta(4), WidgetType::Checkbox).value, "Off");
    }

    #[test]
    fn seitenoperationen() {
        let p = tmp("pages.pdf");
        let (t, info) = T::open(p.to_str().unwrap());
        let (w0, h0) = (info.pages[0].w, info.pages[0].h);
        let i = t.edit(Edit::RotatePages { pages: vec![0], delta: 90 });
        assert!((i.pages[0].w - h0).abs() < 0.5 && (i.pages[0].h - w0).abs() < 0.5, "gedreht");
        let i = t.edit(Edit::InsertBlank { at: 1, w: 300., h: 400. });
        assert_eq!(i.pages.len(), 8);
        assert_eq!((i.pages[1].w, i.pages[1].h), (300., 400.));
        let i = t.edit(Edit::MovePages { pages: vec![1], to: 8 });
        assert_eq!((i.pages[7].w, i.pages[7].h), (300., 400.));
        // Seiten 0 und 2 hinter Seite 4 verschieben: Größen markieren Reihenfolge
        let before: Vec<(f32, f32)> = i.pages.iter().map(|p| (p.w, p.h)).collect();
        let i2 = t.edit(Edit::MovePages { pages: vec![0, 2], to: 5 });
        let after: Vec<(f32, f32)> = i2.pages.iter().map(|p| (p.w, p.h)).collect();
        let expect: Vec<(f32, f32)> = [1, 3, 4, 0, 2, 5, 6, 7].iter().map(|&k| before[k]).collect();
        assert_eq!(after, expect);
        let i = t.edit(Edit::DuplicatePage { page: 2 });
        assert_eq!(i.pages.len(), 9);
        let i = t.edit(Edit::DeletePages { pages: vec![7, 8, 3] });
        assert_eq!(i.pages.len(), 6);
        let i = t.edit(Edit::InsertPdf { at: 6, path: SAMPLE.into(), temp: false });
        assert_eq!(i.pages.len(), 13);
        // alle Seiten löschen ist verboten
        t.tx.send(Cmd::Edit(Edit::DeletePages { pages: (0..13).collect() })).unwrap();
        loop {
            match t.next() {
                Event::Error(_) => break,
                Event::Changed { .. } => {}
                _ => {}
            }
        }
        // Export
        let out = p.with_file_name("export.pdf");
        t.tx.send(Cmd::Export { pages: vec![0, 2], path: out.clone() }).unwrap();
        loop {
            if let Event::Exported { .. } = t.next() {
                break;
            }
        }
        let (_, ei) = T::open(out.to_str().unwrap());
        assert_eq!(ei.pages.len(), 2);

        // Annotationen müssen beim Export mitkommen
        let p2 = tmp("annot-export.pdf");
        let (t3, _) = T::open(p2.to_str().unwrap());
        t3.edit(Edit::AddShape { page: 0, kind: Shape::Rect, a: Point { x: 50., y: 50. }, b: Point { x: 150., y: 90. }, color: Rgb(1., 0., 0.), fill: None, width: 2. });
        let out2 = p2.with_file_name("annot-export-out.pdf");
        let (rtx, rrx) = std::sync::mpsc::channel();
        t3.tx.send(Cmd::ExportSync { pages: vec![0], path: out2.clone(), reply: rtx }).unwrap();
        assert!(rrx.recv().unwrap());
        let (t4, _) = T::open(out2.to_str().unwrap());
        assert_eq!(t4.meta(0).annots.len(), 1, "Annotation beim Export verloren");
        // … und beim Einfügen in ein anderes Dokument
        let n = t.edit(Edit::InsertPdf { at: 0, path: out2.clone(), temp: true }).pages.len();
        assert_eq!(t.meta(0).annots.len(), 1, "Annotation beim Einfügen verloren");
        assert!(!out2.exists(), "Temp-Datei nicht gelöscht");
        // Formularfelder bleiben beim Einfügen bedienbar
        let i = t.edit(Edit::InsertPdf { at: n, path: SAMPLE.into(), temp: false });
        let form_page = i.pages.len() - 3;
        let m = t.meta(form_page);
        let tf = m.widgets.iter().find(|w| w.kind == WidgetType::Text).expect("Textfeld fehlt").clone();
        t.edit(Edit::SetField { page: form_page, xref: tf.xref, value: "Kopie".into() });
        assert_eq!(t.meta(form_page).widgets.iter().find(|w| w.xref == tf.xref).unwrap().value, "Kopie");
    }

    #[test]
    fn suche_und_text() {
        let (t, _) = T::open(SAMPLE);
        t.tx.send(Cmd::Search { query: "Formular".into(), id: 7 }).unwrap();
        let mut pages = vec![];
        loop {
            match t.next() {
                Event::SearchHits { id: 7, page, .. } => pages.push(page),
                Event::SearchDone { id: 7 } => break,
                _ => {}
            }
        }
        assert!(pages.contains(&0) && pages.contains(&4), "{pages:?}");
        t.tx.send(Cmd::PageText { page: 0 }).unwrap();
        loop {
            if let Event::PageText { chars, .. } = t.next() {
                let s: String = chars.iter().map(|c| c.c).collect();
                assert!(s.contains("Testdokument"));
                break;
            }
        }
    }

    #[test]
    fn schwaerzen_entfernt_text() {
        let p = tmp("redact.pdf");
        let (t, _) = T::open(p.to_str().unwrap());
        // Titelzeile auf Seite 1 suchen und schwärzen
        t.tx.send(Cmd::Search { query: "Testdokument".into(), id: 1 }).unwrap();
        let hit = loop {
            if let Event::SearchHits { page: 0, quads, .. } = t.next() {
                break quads[0].clone();
            }
        };
        let r = Rect { x0: hit.ul.x - 2., y0: hit.ul.y - 2., x1: hit.lr.x + 2., y1: hit.lr.y + 2. };
        t.edit(Edit::AddRedact { page: 0, rect: r });
        t.edit(Edit::ApplyRedactions);
        t.tx.send(Cmd::PageText { page: 0 }).unwrap();
        loop {
            if let Event::PageText { chars, .. } = t.next() {
                let s: String = chars.iter().map(|c| c.c).collect();
                assert!(!s.contains("Testdokument"), "Text noch vorhanden");
                break;
            }
        }
    }

    #[test]
    fn passwortschutz() {
        let p = tmp("pw.pdf");
        let (t, _) = T::open(p.to_str().unwrap());
        let out = p.with_file_name("pw-out.pdf");
        t.save(&out, SaveOpts { password: Some("geheim".into()) });
        let (etx, erx) = async_channel::unbounded();
        let tx = spawn(etx);
        tx.send(Cmd::Open { path: out.clone(), password: None }).unwrap();
        assert!(matches!(erx.recv_blocking().unwrap(), Event::NeedPassword { retry: false }));
        tx.send(Cmd::Open { path: out.clone(), password: Some("falsch".into()) }).unwrap();
        assert!(matches!(erx.recv_blocking().unwrap(), Event::NeedPassword { retry: true }));
        tx.send(Cmd::Open { path: out.clone(), password: Some("geheim".into()) }).unwrap();
        assert!(matches!(erx.recv_blocking().unwrap(), Event::Opened(_)));
        // Bearbeiten + normales Speichern behält den Schutz
        tx.send(Cmd::Edit(Edit::RotatePages { pages: vec![0], delta: 90 })).unwrap();
        tx.send(Cmd::Save { path: out.clone(), opts: SaveOpts::default() }).unwrap();
        loop {
            if let Event::Saved { .. } = erx.recv_blocking().unwrap() {
                break;
            }
        }
        let (etx2, erx2) = async_channel::unbounded();
        let tx2 = spawn(etx2);
        tx2.send(Cmd::Open { path: out, password: None }).unwrap();
        assert!(matches!(erx2.recv_blocking().unwrap(), Event::NeedPassword { .. }), "Schutz verloren");
    }

    /// Farbe eines Seitenpixels (Seitenkoordinaten, 1:1 gerendert)
    fn pixel(doc: &PdfDocument, page: i32, x: f32, y: f32) -> (u8, u8, u8) {
        let p = doc.load_page(page).unwrap();
        let pix = p.to_pixmap(&Matrix::new_scale(1.0, 1.0), &Colorspace::device_rgb(), false, true).unwrap();
        let s = pix.samples();
        let i = (y as usize) * pix.stride() as usize + (x as usize) * 3;
        (s[i], s[i + 1], s[i + 2])
    }

    #[test]
    fn bild_ausrichtung_auch_bei_gespiegeltem_inhalt() {
        let dir = std::env::temp_dir().join(format!("pdfed-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Bild: obere Hälfte rot, untere blau
        let png = dir.join("rb.png");
        let mut pix = mupdf::Pixmap::new_with_w_h(&Colorspace::device_rgb(), 20, 20, false).unwrap();
        for y in 0..20 {
            for x in 0..20 {
                let c = if y < 10 { [255, 0, 0] } else { [0, 0, 255] };
                pix.set_pixel(x, y, mupdf::pixmap::Pixel::new(c.to_vec())).unwrap();
            }
        }
        pix.save_as(png.to_str().unwrap(), mupdf::ImageFormat::PNG).unwrap();
        // Seite 0 normal, Seite 1 mit offener Spiegelung wie aus dem Browser
        let mut doc = PdfDocument::new();
        doc.new_page(mupdf::Size { width: 400., height: 400. }).unwrap();
        let mut p1 = doc.new_page(mupdf::Size { width: 400., height: 400. }).unwrap();
        p1.insert_contents(&mut doc, b"1 0 0 -1 0 400 cm\n", false).unwrap();
        drop(p1);
        let path = dir.join("flip.pdf");
        doc.save(path.to_str().unwrap()).unwrap();

        let (t, _) = T::open(path.to_str().unwrap());
        for page in 0..2 {
            t.edit(Edit::AddImage { page, rect: Rect { x0: 100., y0: 50., x1: 200., y1: 150. }, path: png.clone() });
        }
        t.save(&path, SaveOpts::default());
        let doc = PdfDocument::open(path.to_str().unwrap()).unwrap();
        for page in 0..2 {
            assert_eq!(pixel(&doc, page, 150., 60.), (255, 0, 0), "Seite {page}: oben nicht rot");
            assert_eq!(pixel(&doc, page, 150., 140.), (0, 0, 255), "Seite {page}: unten nicht blau");
            assert_eq!(pixel(&doc, page, 150., 300.), (255, 255, 255), "Seite {page}: Bild an falscher Stelle");
        }
    }

    #[test]
    fn bild_einfuegen() {
        let p = tmp("img.pdf");
        let png = p.with_file_name("sig.png");
        let mut pix = mupdf::Pixmap::new_with_w_h(&Colorspace::device_rgb(), 40, 20, false).unwrap();
        pix.clear_with(0x80).unwrap();
        pix.save_as(png.to_str().unwrap(), mupdf::ImageFormat::PNG).unwrap();
        let (t, _) = T::open(p.to_str().unwrap());
        let info = t.edit(Edit::AddImage { page: 0, rect: Rect { x0: 100., y0: 100., x1: 250., y1: 160. }, path: png });
        assert!(info.dirty);
        t.save(&p, SaveOpts::default());
        let doc = PdfDocument::open(p.to_str().unwrap()).unwrap();
        assert!(!doc.load_pdf_page(0).unwrap().images().unwrap().is_empty());
        // Position in Seitenkoordinaten (oben links) muss stimmen
        let tp = doc.load_page(0).unwrap().to_text_page(TextPageFlags::PRESERVE_IMAGES).unwrap();
        let b = tp.blocks().find(|b| b.r#type() == mupdf::text_page::TextBlockType::Image).expect("Bildblock").bounds();
        assert!((b.x0 - 100.).abs() < 1. && (b.y0 - 100.).abs() < 1. && (b.y1 - 160.).abs() < 1., "{b:?}");
    }
}

#[cfg(test)]
mod bench {
    use super::*;

    /// Erzeugt ein großes Test-PDF: PDFED_BIG=/pfad.pdf cargo test big -- --ignored
    #[test]
    #[ignore]
    fn big() {
        let out = std::env::var("PDFED_BIG").expect("PDFED_BIG");
        let src = PdfDocument::open(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/sample.pdf")).unwrap();
        let mut doc = PdfDocument::new();
        for _ in 0..143 {
            doc.insert_pdf(&src, mupdf::pdf::InsertPdfOptions::default()).unwrap();
        }
        doc.save(&out).unwrap();
        let t = std::time::Instant::now();
        let (etx, erx) = async_channel::unbounded();
        let tx = spawn(etx);
        tx.send(Cmd::Open { path: out.into(), password: None }).unwrap();
        if let Event::Opened(i) = erx.recv_blocking().unwrap() {
            eprintln!("{} Seiten geöffnet in {:?}", i.pages.len(), t.elapsed());
        }
    }
}
