mod engine;
use engine::*;
fn main() {
    let (tx, rx) = async_channel::unbounded();
    let c = engine::spawn(tx);
    let p = std::env::args().nth(1).unwrap();
    c.send(Cmd::Open { path: p.clone().into(), password: None }).unwrap();
    let t = std::time::Instant::now();
    let next = || rx.recv_blocking().unwrap();
    let Event::Opened(info) = next() else { panic!("open") };
    println!("open {} pages {:?}", info.pages.len(), t.elapsed());
    c.send(Cmd::Render { page: 0, scale: 2.0, version: info.version, thumb: false }).unwrap();
    if let Event::Rendered { bmp, .. } = next() { println!("render {}x{} {:?}", bmp.w, bmp.h, t.elapsed()); }
    c.send(Cmd::Edit(Edit::AddMarkup{page:0, kind:Markup::Highlight, quads: vec![Rect{x0:72.,y0:72.,x1:300.,y1:90.}.quad()], color: Rgb(1.,1.,0.)})).unwrap();
    c.send(Cmd::Edit(Edit::AddInk{page:0, strokes: vec![vec![Point{x:100.,y:200.},Point{x:200.,y:250.}]], color: Rgb(1.,0.,0.), width:2., opacity:1.})).unwrap();
    c.send(Cmd::Edit(Edit::AddFreeText{page:0, rect: Rect{x0:100.,y0:300.,x1:300.,y1:330.}, text:"Hallo".into(), size:14., color: Rgb(0.,0.,1.)})).unwrap();
    c.send(Cmd::Edit(Edit::RotatePages{pages: vec![1], delta: 90})).unwrap();
    c.send(Cmd::Undo).unwrap();
    c.send(Cmd::PageMeta{page:0}).unwrap();
    c.send(Cmd::Search{query:"Radon".into(), id:1}).unwrap();
    c.send(Cmd::Save{path: format!("{p}.out.pdf").into(), opts: Default::default()}).unwrap();
    loop { match next() {
        Event::Changed{info, pages} => println!("changed v{} undo={} dirty={} pages={:?} p1={:?}", info.version, info.can_undo, info.dirty, pages, info.pages.get(1).map(|p|(p.w,p.h))),
        Event::PageMeta{meta,..} => println!("annots {:?}", meta.annots.iter().map(|a|(a.idx,a.kind)).collect::<Vec<_>>()),
        Event::SearchHits{page,quads,..} => print!("[s{page}:{}]", quads.len()),
        Event::SearchDone{..} => println!(" search done {:?}", t.elapsed()),
        Event::Saved{path} => { println!("saved {path:?}"); break }
        Event::Error(e) => println!("ERR {e}"),
        _ => {}
    } if t.elapsed().as_secs() > 20 { break } }
}
