//! Schlankes, scrollbares Zeichen-Widget.
//!
//! Das Widget implementiert `gtk::Scrollable`: Es ist nur so groß wie der
//! sichtbare Bereich, und die Scroll-Position kommt über Adjustments. So
//! bleibt es auch bei Dokumenten mit tausenden Seiten effizient. Die
//! eigentliche Logik (was gezeichnet wird, wie groß der Inhalt ist) steckt
//! in `doc.rs` und wird über Callbacks eingehängt.

use gtk::glib;
use gtk::prelude::*;
use gtk::subclass::prelude::*;

type DrawFn = Box<dyn Fn(&PageCanvas, &gtk::Snapshot)>;
type AllocFn = Box<dyn Fn(&PageCanvas, i32, i32)>;

mod imp {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[derive(glib::Properties)]
    #[properties(wrapper_type = super::PageCanvas)]
    pub struct PageCanvas {
        #[property(override_interface = gtk::Scrollable, get, set = Self::set_hadjustment, nullable)]
        pub hadjustment: RefCell<Option<gtk::Adjustment>>,
        #[property(override_interface = gtk::Scrollable, get, set = Self::set_vadjustment, nullable)]
        pub vadjustment: RefCell<Option<gtk::Adjustment>>,
        #[property(override_interface = gtk::Scrollable, get, set, builder(gtk::ScrollablePolicy::Minimum))]
        pub hscroll_policy: Cell<gtk::ScrollablePolicy>,
        #[property(override_interface = gtk::Scrollable, get, set, builder(gtk::ScrollablePolicy::Minimum))]
        pub vscroll_policy: Cell<gtk::ScrollablePolicy>,

        pub draw: RefCell<Option<DrawFn>>,
        pub alloc: RefCell<Option<AllocFn>>,
        pub handlers: RefCell<Vec<(gtk::Adjustment, glib::SignalHandlerId)>>,
    }

    impl Default for PageCanvas {
        fn default() -> Self {
            PageCanvas {
                hadjustment: RefCell::new(None),
                vadjustment: RefCell::new(None),
                hscroll_policy: Cell::new(gtk::ScrollablePolicy::Minimum),
                vscroll_policy: Cell::new(gtk::ScrollablePolicy::Minimum),
                draw: RefCell::new(None),
                alloc: RefCell::new(None),
                handlers: RefCell::new(vec![]),
            }
        }
    }

    impl PageCanvas {
        fn hook(&self, adj: &Option<gtk::Adjustment>) {
            if let Some(adj) = adj {
                let w = self.obj().downgrade();
                let id = adj.connect_value_changed(move |_| {
                    if let Some(w) = w.upgrade() {
                        w.queue_draw();
                    }
                });
                self.handlers.borrow_mut().push((adj.clone(), id));
            }
        }
        fn unhook(&self, old: Option<gtk::Adjustment>) {
            if let Some(old) = old {
                let mut hs = self.handlers.borrow_mut();
                if let Some(pos) = hs.iter().position(|(a, _)| *a == old) {
                    let (a, id) = hs.remove(pos);
                    a.disconnect(id);
                }
            }
        }
        fn set_hadjustment(&self, adj: Option<gtk::Adjustment>) {
            self.unhook(self.hadjustment.replace(adj.clone()));
            self.hook(&adj);
            self.obj().queue_allocate();
        }
        fn set_vadjustment(&self, adj: Option<gtk::Adjustment>) {
            self.unhook(self.vadjustment.replace(adj.clone()));
            self.hook(&adj);
            self.obj().queue_allocate();
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for PageCanvas {
        const NAME: &'static str = "PdfPageCanvas";
        type Type = super::PageCanvas;
        type ParentType = gtk::Widget;
        type Interfaces = (gtk::Scrollable,);

        fn class_init(klass: &mut Self::Class) {
            klass.set_css_name("pagecanvas");
        }
    }

    #[glib::derived_properties]
    impl ObjectImpl for PageCanvas {
        fn constructed(&self) {
            self.parent_constructed();
            let obj = self.obj();
            obj.set_focusable(true);
            obj.set_overflow(gtk::Overflow::Hidden);
        }
    }

    impl WidgetImpl for PageCanvas {
        fn size_allocate(&self, w: i32, h: i32, baseline: i32) {
            self.parent_size_allocate(w, h, baseline);
            if let Some(f) = self.alloc.borrow().as_ref() {
                f(&self.obj(), w, h);
            }
        }
        fn snapshot(&self, s: &gtk::Snapshot) {
            if let Some(f) = self.draw.borrow().as_ref() {
                f(&self.obj(), s);
            }
        }
    }

    impl ScrollableImpl for PageCanvas {}
}

glib::wrapper! {
    pub struct PageCanvas(ObjectSubclass<imp::PageCanvas>)
        @extends gtk::Widget,
        @implements gtk::Scrollable, gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Default for PageCanvas {
    fn default() -> Self {
        glib::Object::new()
    }
}

impl PageCanvas {
    pub fn set_draw(&self, f: impl Fn(&PageCanvas, &gtk::Snapshot) + 'static) {
        *self.imp().draw.borrow_mut() = Some(Box::new(f));
    }
    pub fn set_alloc(&self, f: impl Fn(&PageCanvas, i32, i32) + 'static) {
        *self.imp().alloc.borrow_mut() = Some(Box::new(f));
    }
    pub fn hadj(&self) -> Option<gtk::Adjustment> {
        self.imp().hadjustment.borrow().clone()
    }
    pub fn vadj(&self) -> Option<gtk::Adjustment> {
        self.imp().vadjustment.borrow().clone()
    }
}
