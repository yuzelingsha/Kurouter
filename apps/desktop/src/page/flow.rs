//! Boxes and lines. Blocks, rows and grids are placed by taffy, running text
//! by the line filler below it.
use super::css::Pseudo;
use super::dom::{Dom, Id};
use super::style::{Len, Place, Show, Side, Style, Styles};
use egui::{FontFamily, FontId, Rect, pos2, vec2};
use std::{cell::RefCell, collections::HashMap, rc::Rc, sync::LazyLock};
use taffy::{AvailableSpace, NodeId, Size, TaffyTree, compute_leaf_layout, prelude::{FromLength, TaffyAuto}};

/// Widths of characters and heights of faces.
pub struct Faces<'a> {
    ctx: &'a egui::Context,
    widths: RefCell<HashMap<(bool, bool, u32, char), f32>>,
    heights: RefCell<HashMap<(bool, bool, u32), [f32; 2]>>,
}

/// The same marks as in `assets/kern.py`.
const CLOSING: &str = "，。、）】》」』”’";
const OPENING: &str = "（【《「『“‘";

/// Kerning of the two bundled faces in thousandths of the size.
static PAIRS: LazyLock<[Box<[[i16; 94]; 94]>; 2]> = LazyLock::new(|| {
    [crate::theme::FACE, crate::theme::BOLD_FACE].map(|bytes| {
        let mut all = Box::new([[0; 94]; 94]);
        let Ok(face) = ttf_parser::Face::parse(bytes, 0) else { return all };
        let glyphs: Vec<_> = (0x21u8..0x7f).map(|c| face.glyph_index(c as char)).collect();
        for part in face.tables().kern.iter().flat_map(|k| k.subtables) {
            for (a, row) in glyphs.iter().zip(all.iter_mut()) {
                for (b, value) in glyphs.iter().zip(row) {
                    if let (Some(a), Some(b)) = (a, b) {
                        *value += part.glyphs_kerning(*a, *b).unwrap_or(0);
                    }
                }
            }
        }
        all
    })
});

pub fn font(style: &Style) -> FontId {
    let family = if style.mono {
        FontFamily::Monospace
    } else if style.bold() {
        crate::theme::bold_family()
    } else {
        FontFamily::Proportional
    };
    FontId::new(style.size, family)
}

impl<'a> Faces<'a> {
    pub fn new(ctx: &'a egui::Context) -> Self {
        Self { ctx, widths: RefCell::default(), heights: RefCell::default() }
    }
    pub fn letter(&self, style: &Style, c: char) -> f32 {
        // Text of size zero hides a label.
        if style.size < 1.0 {
            return 0.0;
        }
        let key = (style.mono, style.bold(), style.size.to_bits(), c);
        if let Some(w) = self.widths.borrow().get(&key) {
            return w + style.spacing;
        }
        let w = self.ctx.fonts_mut(|f| f.glyph_width(&font(style), c));
        self.widths.borrow_mut().insert(key, w);
        w + style.spacing
    }
    pub fn text(&self, style: &Style, text: &str) -> f32 {
        let mut last = ' ';
        let mut all = 0.0;
        for c in text.chars() {
            all += self.letter(style, c) + self.pair(style, last, c);
            last = c;
        }
        all
    }
    /// Some Latin letters stand closer together.
    fn pair(&self, style: &Style, a: char, b: char) -> f32 {
        if style.mono || style.size < 1.0 {
            return 0.0;
        }
        // Chinese marks next to each other share their blank halves.
        if (CLOSING.contains(a) && (CLOSING.contains(b) || OPENING.contains(b))) || (OPENING.contains(a) && OPENING.contains(b)) {
            return -style.size / 2.0;
        }
        if !a.is_ascii_graphic() || !b.is_ascii_graphic() {
            return 0.0;
        }
        let at = |c: char| c as usize - 0x21;
        f32::from(PAIRS[usize::from(style.bold())][at(a)][at(b)]) / 1000.0 * style.size
    }
    /// Room of a whole line above and below the base line. Browsers round the
    /// upper half of the spare room down.
    pub fn line(&self, style: &Style) -> [f32; 2] {
        let [up, down] = self.height(style);
        let above = up + ((style.line_height() - up - down) / 2.0).floor();
        [above, style.line_height() - above]
    }
    /// Space above and below the base line.
    pub fn height(&self, style: &Style) -> [f32; 2] {
        if style.size < 1.0 {
            return [0.0; 2];
        }
        let key = (style.mono, style.bold(), style.size.to_bits());
        *self.heights.borrow_mut().entry(key).or_insert_with(|| {
            let galley = self.ctx.fonts_mut(|f| f.layout_no_wrap("国".into(), font(style), egui::Color32::BLACK));
            let glyph = galley.rows[0].glyphs[0];
            [glyph.font_ascent.round(), (glyph.font_height - glyph.font_ascent).round()]
        })
    }
}

pub struct Part {
    pub node: NodeId,
    pub dom: Id,
    /// Set for generated boxes and for the text directly inside an element.
    pub style: Option<Rc<Style>>,
    pub kids: Vec<usize>,
    pub body: Body,
}

pub enum Body {
    Plain,
    Text(RefCell<Text>),
    /// A picture or an input with its natural size.
    Leaf([f32; 2]),
}

pub struct Flow {
    tree: TaffyTree<usize>,
    root: NodeId,
    pub parts: Vec<Part>,
}

enum Item {
    Word { dom: Id, style: Rc<Style>, text: String, gap: f32, width: f32, soft: bool },
    Atom { dom: Id, flow: Flow, style: Rc<Style>, gap: f32, soft: bool, natural: Option<[f32; 2]>, least: Option<f32>, now: [f32; 2], base: f32 },
    Open { dom: Id, style: Rc<Style> },
    Close { style: Rc<Style> },
    Break,
}

pub struct Run {
    pub dom: Id,
    pub style: Rc<Style>,
    pub text: String,
    /// Left end of the base line.
    pub at: [f32; 2],
    pub width: f32,
}

#[derive(Default)]
pub struct Lines {
    pub size: [f32; 2],
    pub base: Option<f32>,
    pub runs: Vec<Run>,
    /// Item and place of every atom.
    pub atoms: Vec<(usize, [f32; 2])>,
    /// Inline elements, once per line.
    pub spans: Vec<(Id, Rc<Style>, Rect)>,
}

pub struct Text {
    style: Rc<Style>,
    items: Vec<Item>,
    pub lines: Lines,
}

fn wide(c: char) -> bool {
    matches!(c as u32, 0x2e80..=0x9fff | 0xac00..=0xd7af | 0xf900..=0xfaff | 0xfe30..=0xfe4f | 0xff00..=0xffef | 0x20000..=0x3ffff)
        || matches!(c, '“' | '”' | '‘' | '’' | '…' | '—')
}
fn may_break(before: char, after: char) -> bool {
    if "，。、；：？！）】》」』”’…—,.:;?!)]}%".contains(after) || "（【《「『“‘([{".contains(before) {
        return false;
    }
    wide(before) || wide(after) || (matches!(before, '-' | '/') && after.is_alphabetic())
}

#[derive(Default)]
struct Column {
    least: f32,
    most: f32,
    part: f32,
    fixed: bool,
}

fn share(columns: &[Column], room: f32) -> Vec<f32> {
    let set = |c: &Column| c.part != 0.0 || c.fixed;
    let free = || columns.iter().filter(|c| !set(c));
    let least: f32 = free().map(|c| c.least).sum();
    let most: f32 = free().map(|c| c.most).sum();
    let mut sizes: Vec<f32> = columns.iter().map(|c| if c.fixed { c.most } else { c.least.max(c.part * room) }).collect();
    let taken: f32 = columns.iter().zip(&sizes).filter(|(c, _)| set(c)).map(|(_, w)| w).sum();
    // Shares give way before the text of the other columns does.
    let over = (taken + least - room).max(0.0);
    let spare: f32 = columns.iter().zip(&sizes).filter(|(c, _)| set(c)).map(|(c, w)| w - c.least).sum();
    let rest = (room - taken).max(least);
    for (c, w) in columns.iter().zip(&mut sizes) {
        *w = if set(c) {
            if spare > 0.0 { *w - (*w - c.least) * (over / spare).min(1.0) } else { *w }
        } else if rest >= most {
            if most > 0.0 { c.most * rest / most } else { 0.0 }
        } else {
            c.least + (rest - least) * (c.most - c.least) / (most - least).max(0.01)
        };
    }
    sizes
}

struct Builder<'a> {
    dom: &'a Dom,
    styles: &'a Styles,
    faces: &'a Faces<'a>,
    /// Room around tables as the last layout left it.
    widths: &'a HashMap<Id, f32>,
}

/// A child of a container: an element, a run of text or a generated piece.
#[derive(Clone)]
enum Child {
    Node(Id),
    Extra(Id, Pseudo),
}

impl Builder<'_> {
    fn style(&self, child: &Child) -> Rc<Style> {
        match child {
            Child::Node(id) => self.styles.nodes[*id].clone(),
            Child::Extra(id, p) => self.styles.extra[&(*id, *p)].clone(),
        }
    }

    /// Children with containers which have no box of their own opened up.
    fn children(&self, id: Id) -> Vec<Child> {
        let mut list = Vec::new();
        let has = |p| self.styles.extra.get(&(id, p)).is_some_and(|s| s.content.is_some() && s.show != Show::None);
        if has(Pseudo::Before) {
            list.push(Child::Extra(id, Pseudo::Before));
        }
        for c in &self.dom.nodes[id].children {
            let style = &self.styles.nodes[*c];
            if self.dom.is_text(*c) {
                list.push(Child::Node(*c));
            } else if matches!(style.show, Show::Contents | Show::Rows) {
                list.extend(self.children(*c));
            } else if style.show != Show::None && !self.dom.nodes[*c].has("data-shown") {
                // Raised panels are laid out on their own.
                list.push(Child::Node(*c));
            }
        }
        if has(Pseudo::After) {
            list.push(Child::Extra(id, Pseudo::After));
        }
        list
    }

    fn text_of(&self, child: &Child) -> Option<String> {
        match child {
            Child::Node(id) if self.dom.is_text(*id) => Some(self.dom.nodes[*id].text.clone()),
            Child::Extra(id, p) => {
                let style = &self.styles.extra[&(*id, *p)];
                let content = style.content.as_deref().unwrap_or("");
                if let Some(name) = content.strip_prefix("attr(").and_then(|c| c.strip_suffix(')')) {
                    return Some(self.dom.nodes[*id].attr(name).unwrap_or("").into());
                }
                if content.starts_with("counter(") {
                    let siblings = &self.dom.nodes[self.dom.nodes[*id].parent].children;
                    return Some((siblings.iter().filter(|c| !self.dom.is_text(**c)).position(|c| c == id).unwrap_or(0) + 1).to_string());
                }
                Some(content.trim_matches('"').into())
            }
            _ => None,
        }
    }

    fn leaf(&self, id: Id) -> Option<[f32; 2]> {
        let node = &self.dom.nodes[id];
        let style = &self.styles.nodes[id];
        let line = style.line_height();
        let chars = |n: f32| n * style.size * 0.56;
        match node.tag.as_str() {
            "svg" => {
                let view: Vec<f32> = node.attr("viewBox").unwrap_or("0 0 24 24").split(' ').filter_map(|v| v.parse().ok()).collect();
                let ratio = view.get(3).unwrap_or(&24.0) / view.get(2).unwrap_or(&24.0);
                Some([300.0, 300.0 * ratio])
            }
            "img" => Some([24.0, 24.0]),
            "input" => Some(match node.attr("type").unwrap_or("text") {
                "checkbox" | "radio" => [13.0, 13.0],
                "date" => [chars(16.0), line + 2.0],
                "datetime-local" => [chars(25.0), line + 2.0],
                "file" => [chars(33.7), line + 5.0],
                _ => [chars(19.87), line],
            }),
            "select" => {
                let widest = self.dom.descendants(id).into_iter().filter(|n| self.dom.is_text(*n)).map(|n| self.faces.text(style, self.dom.nodes[n].text.trim())).fold(0.0, f32::max);
                let [up, down] = self.faces.height(style);
                Some([widest.ceil() + 20.0, up + down + 2.0])
            }
            "textarea" => {
                let rows = node.attr("rows").and_then(|r| r.parse().ok()).unwrap_or(2.0);
                Some([chars(24.0), rows * line])
            }
            _ => None,
        }
    }

    fn flow(&self, child: &Child) -> Flow {
        let mut flow = Flow { tree: TaffyTree::new(), root: NodeId::new(0), parts: Vec::new() };
        flow.tree.disable_rounding();
        let root = self.add(&mut flow, child);
        flow.root = flow.parts[root].node;
        flow
    }

    fn insert(&self, flow: &mut Flow, dom: Id, style: Option<Rc<Style>>, taffy: taffy::Style, kids: Vec<usize>, body: Body) -> usize {
        let index = flow.parts.len();
        let nodes: Vec<_> = kids.iter().map(|k| flow.parts[*k].node).collect();
        let node = if matches!(body, Body::Plain) {
            flow.tree.new_with_children(taffy, &nodes)
        } else {
            flow.tree.new_leaf_with_context(taffy, index)
        };
        flow.parts.push(Part { node: node.expect("new nodes"), dom, style, kids, body });
        index
    }

    fn add(&self, flow: &mut Flow, child: &Child) -> usize {
        let style = self.style(child);
        let (Child::Node(id) | Child::Extra(id, _)) = *child;
        let own = matches!(child, Child::Extra(..)).then(|| style.clone());
        let mut taffy = style.taffy();
        if own.is_some() {
            let text = self.text_of(child).unwrap_or_default();
            let mut items = Items::new(self);
            if !text.is_empty() {
                items.word(id, &style, &text);
            }
            let body = Body::Text(RefCell::new(Text { style, items: items.list, lines: Lines::default() }));
            return self.insert(flow, id, own, taffy, Vec::new(), body);
        }
        if let Some(size) = self.leaf(id) {
            return self.insert(flow, id, None, taffy, Vec::new(), Body::Leaf(size));
        }
        if style.show == Show::Table {
            let kids = self.table(flow, id, &mut taffy);
            return self.insert(flow, id, None, taffy, kids, Body::Plain);
        }
        let mut children = self.children(id);
        let lined = matches!(style.show, Show::Flex | Show::Grid);
        if lined {
            children.sort_by_key(|c| if matches!(c, Child::Node(n) if self.dom.is_text(*n)) { 0 } else { self.style(c).order });
        }
        let flat = |c: &Child| match c {
            Child::Node(n) if self.dom.is_text(*n) => true,
            c => {
                let s = self.style(c);
                !lined && s.inline && !matches!(s.place, Place::Absolute | Place::Fixed)
            }
        };
        let blank = |c: &Child| matches!(c, Child::Node(n) if self.dom.is_text(*n) && self.dom.nodes[*n].text.trim_ascii().is_empty());
        // Text alone is laid out by the element itself.
        if !lined && style.show != Show::Cell && !children.is_empty() && children.iter().all(flat) && !children.iter().all(blank) {
            let body = Body::Text(RefCell::new(self.lines(&children, style)));
            return self.insert(flow, id, None, taffy, Vec::new(), body);
        }
        let mut kids = Vec::new();
        let mut run: Vec<Child> = Vec::new();
        let close = |flow: &mut Flow, run: &mut Vec<Child>, kids: &mut Vec<usize>| {
            if !run.iter().all(blank) {
                let around = Rc::new(style.anonymous());
                let plain = taffy::Style { display: taffy::Display::Block, ..Default::default() };
                let body = Body::Text(RefCell::new(self.lines(run, around.clone())));
                kids.push(self.insert(flow, id, Some(around), plain, Vec::new(), body));
            }
            run.clear();
        };
        for c in children {
            if flat(&c) {
                run.push(c);
                // Every text of a row is an item of its own.
                if lined {
                    close(flow, &mut run, &mut kids);
                }
            } else {
                close(flow, &mut run, &mut kids);
                kids.push(self.add(flow, &c));
            }
        }
        close(flow, &mut run, &mut kids);
        self.insert(flow, id, None, taffy, kids, Body::Plain)
    }

    /// Columns are sized the way browsers do it: shares first, then the rest
    /// by the longest line of each column, never below the longest word.
    fn table(&self, flow: &mut Flow, id: Id, taffy: &mut taffy::Style) -> Vec<usize> {
        let rows: Vec<_> = self.children(id).into_iter().filter(|c| self.style(c).show == Show::Row).collect();
        let mut kids = Vec::new();
        let mut columns: Vec<Column> = Vec::new();
        for (y, row) in rows.iter().enumerate() {
            let Child::Node(row) = row else { continue };
            let cells = self.children(*row).into_iter().filter(|c| self.style(c).show == Show::Cell);
            for (x, cell) in cells.enumerate() {
                let style = self.style(&cell);
                let mut alone = self.flow(&cell);
                if columns.len() <= x {
                    columns.push(Column::default());
                }
                let column = &mut columns[x];
                column.least = column.least.max(alone.compute(self.faces, None, AvailableSpace::MinContent)[0]);
                column.most = column.most.max(alone.compute(self.faces, None, AvailableSpace::MaxContent)[0]);
                match style.width {
                    Len::Of { part, .. } if part != 0.0 => column.part = part,
                    Len::Of { .. } => column.fixed = true,
                    _ => {}
                }
                let kid = self.add(flow, &cell);
                let mut placed = style.taffy();
                placed.size.width = taffy::Dimension::AUTO;
                placed.min_size.width = taffy::LengthPercentageAuto::from_length(0.0);
                placed.grid_column = taffy::Line { start: taffy::prelude::line(x as i16 + 1), end: taffy::GridPlacement::AUTO };
                placed.grid_row = taffy::Line { start: taffy::prelude::line(y as i16 + 1), end: taffy::GridPlacement::AUTO };
                flow.tree.set_style(flow.parts[kid].node, placed).expect("known cell");
                kids.push(kid);
            }
        }
        let natural: f32 = columns.iter().map(|c| c.most).sum();
        let room = self.widths.get(&id).copied().unwrap_or(natural);
        let room = if self.styles.nodes[id].width == Len::Auto { room.min(natural) } else { room };
        let sizes = share(&columns, room);
        let whole: f32 = sizes.iter().sum();
        if whole > 0.0 {
            taffy.size.width = taffy::Dimension::from_length(whole);
        }
        taffy.grid_template_columns = sizes
            .into_iter()
            .map(|w| {
                let (min, max) = (taffy::MinTrackSizingFunction::from_length(w), taffy::MaxTrackSizingFunction::from_length(w));
                taffy::GridTemplateComponent::Single(taffy::TrackSizingFunction { min, max })
            })
            .collect();
        kids
    }

    fn lines(&self, children: &[Child], style: Rc<Style>) -> Text {
        let mut items = Items::new(self);
        items.breaks = !style.nowrap;
        for c in children {
            items.child(c);
        }
        Text { style, items: items.list, lines: Lines::default() }
    }
}

struct Items<'a> {
    build: &'a Builder<'a>,
    list: Vec<Item>,
    space: Option<f32>,
    last: Option<char>,
    /// The text around may break between its pieces.
    breaks: bool,
}

impl<'a> Items<'a> {
    fn new(build: &'a Builder<'a>) -> Self {
        Self { build, list: Vec::new(), space: None, last: None, breaks: true }
    }

    fn child(&mut self, c: &Child) {
        let style = self.build.style(c);
        if let Some(text) = self.build.text_of(c) {
            let (Child::Node(id) | Child::Extra(id, _)) = *c;
            self.word(id, &style, &text);
            return;
        }
        let Child::Node(id) = *c else { return };
        if self.build.dom.nodes[id].tag == "br" {
            self.list.push(Item::Break);
            (self.space, self.last) = (None, None);
        } else if style.atomic {
            let gap = self.space.take().filter(|_| self.last.is_some()).unwrap_or(0.0);
            let flow = self.build.flow(c);
            self.list.push(Item::Atom { dom: id, flow, gap, soft: self.breaks, style, natural: None, least: None, now: [0.0; 2], base: 0.0 });
            self.last = Some('\u{fffc}');
        } else {
            self.list.push(Item::Open { dom: id, style: style.clone() });
            let around = std::mem::replace(&mut self.breaks, !style.nowrap);
            for c in self.build.children(id) {
                self.child(&c);
            }
            self.breaks = around;
            self.list.push(Item::Close { style });
        }
    }

    fn word(&mut self, dom: Id, style: &Rc<Style>, text: &str) {
        let faces = self.build.faces;
        let mut now = String::new();
        let (mut gap, mut soft) = (0.0, false);
        let done = |now: &mut String, gap: f32, soft: bool, list: &mut Vec<Item>| {
            if !now.is_empty() {
                let text = std::mem::take(now);
                let width = faces.text(style, &text);
                list.push(Item::Word { dom, style: style.clone(), text, gap, width, soft });
            }
        };
        for c in text.chars() {
            if style.keep_breaks && c == '\n' {
                done(&mut now, gap, soft, &mut self.list);
                self.list.push(Item::Break);
                (self.space, self.last, gap, soft) = (None, None, 0.0, false);
                continue;
            }
            if c.is_ascii_whitespace() && !style.keep_breaks {
                if self.space.is_none() {
                    self.space = Some(faces.letter(style, ' '));
                }
                continue;
            }
            let starts = match (self.space, self.last) {
                (Some(_), Some(_)) => true,
                (_, Some(l)) => l == '\u{fffc}' || (!style.nowrap && may_break(l, c)),
                _ => false,
            };
            if starts || self.space.is_some() {
                done(&mut now, gap, soft, &mut self.list);
                gap = self.space.take().filter(|_| self.last.is_some()).unwrap_or(0.0);
                soft = starts && !style.nowrap;
            }
            now.push(c);
            self.last = Some(c);
        }
        done(&mut now, gap, soft, &mut self.list);
    }
}

impl Item {
    /// Size of an atom inside a line of this width.
    fn fit(&mut self, faces: &Faces, room: AvailableSpace) -> f32 {
        let Item::Atom { flow, style, natural, least, now, base, .. } = self else { return 0.0 };
        let margin = style.margin.map(Len::fixed);
        let sides = margin[1] + margin[3];
        let [w, h] = match room {
            AvailableSpace::MinContent => {
                let w = *least.get_or_insert_with(|| flow.compute(faces, None, room)[0]);
                now[0] = w + sides;
                return now[0];
            }
            AvailableSpace::MaxContent => *natural.get_or_insert_with(|| flow.compute(faces, None, room)),
            AvailableSpace::Definite(all) => {
                let own = match style.width {
                    Len::Of { part, most, .. } if part != 0.0 => Some((all * part - sides).min(most)),
                    _ => None,
                };
                let first = *natural.get_or_insert_with(|| flow.compute(faces, None, AvailableSpace::MaxContent));
                match own {
                    Some(w) => flow.compute(faces, Some(w), room),
                    None if first[0] + sides > all + 0.01 => flow.compute(faces, Some((all - sides).max(0.0)), room),
                    None => flow.compute(faces, None, AvailableSpace::MaxContent),
                }
            }
        };
        *now = [w + sides, h + margin[0] + margin[2]];
        *base = margin[0] + flow.base(0).unwrap_or(h);
        now[0]
    }
}

impl Text {
    fn fill(&mut self, faces: &Faces, room: AvailableSpace) -> Lines {
        let most = match room {
            AvailableSpace::Definite(w) => w + 0.01,
            AvailableSpace::MaxContent => f32::INFINITY,
            AvailableSpace::MinContent => 0.0,
        };
        let mut out = Lines::default();
        let mut line = Line { room: most, ..Line::default() };
        let mut open: Vec<(Id, Rc<Style>)> = Vec::new();
        let mut waiting: Vec<(Id, Rc<Style>)> = Vec::new();
        let strut = self.style.clone();
        let block = Block { faces, strut: &strut, limit: match room { AvailableSpace::Definite(w) => Some(w), _ => None } };
        for index in 0..self.items.len() {
            let atom = self.items[index].fit(faces, room);
            match &self.items[index] {
                Item::Open { dom, style } => waiting.push((*dom, style.clone())),
                Item::Close { style } => {
                    for (d, s) in waiting.drain(..) {
                        line.open(d, &s);
                        open.push((d, s));
                    }
                    line.x += style.padding[1].fixed() + style.border[1];
                    line.close();
                    line.x += style.margin[1].fixed();
                    open.pop();
                }
                Item::Break => {
                    line.end(&block, &mut out, &open);
                }
                Item::Word { gap, width, soft, .. } | Item::Atom { gap, now: [width, _], soft, .. } => {
                    let width = if matches!(self.items[index], Item::Atom { .. }) { atom } else { *width };
                    let lead: f32 = waiting.iter().map(|(_, s)| s.margin[3].fixed() + s.padding[3].fixed() + s.border[3]).sum();
                    let mut gap = *gap;
                    if *soft && line.used && line.x + gap + lead + width > most {
                        line.end(&block, &mut out, &open);
                    }
                    if !line.used {
                        gap = 0.0;
                    }
                    line.x += gap;
                    for (d, s) in waiting.drain(..) {
                        line.open(d, &s);
                        open.push((d, s));
                    }
                    match &self.items[index] {
                        Item::Word { dom, style, text, .. } => {
                            if style.anywhere && !style.nowrap && line.x + width > most {
                                let mut piece = String::new();
                                let mut wide = 0.0;
                                for c in text.chars() {
                                    let w = faces.letter(style, c);
                                    if line.x + wide + w > most && (line.used || !piece.is_empty()) {
                                        line.word(faces, *dom, style, std::mem::take(&mut piece), wide);
                                        line.end(&block, &mut out, &open);
                                        wide = 0.0;
                                    }
                                    piece.push(c);
                                    wide += w;
                                }
                                line.word(faces, *dom, style, piece, wide);
                            } else {
                                // One run per style keeps the painter short.
                                line.word(faces, *dom, style, text.clone(), width);
                            }
                        }
                        Item::Atom { style, now, base, .. } => {
                            line.above = line.above.max(base + style.raise);
                            line.below = line.below.max(now[1] - base - style.raise);
                            line.atoms.push((index, line.x, -base - style.raise));
                            line.x += now[0];
                            line.used = true;
                        }
                        _ => {}
                    }
                }
            }
        }
        let framed = |i: &Item| matches!(i, Item::Open { style, .. } if style.padding != [Len::ZERO; 4] || style.border != [0.0; 4]);
        if line.used || out.runs.is_empty() && out.atoms.is_empty() && self.items.iter().any(framed) {
            line.end(&block, &mut out, &open);
        }
        out
    }
}

struct Block<'a> {
    faces: &'a Faces<'a>,
    strut: &'a Style,
    limit: Option<f32>,
}

#[derive(Default)]
struct Line {
    room: f32,
    x: f32,
    used: bool,
    above: f32,
    below: f32,
    runs: Vec<Run>,
    atoms: Vec<(usize, f32, f32)>,
    /// Element, style, start and end.
    spans: Vec<(Id, Rc<Style>, f32, Option<f32>)>,
}

impl Line {
    fn open(&mut self, dom: Id, style: &Rc<Style>) {
        self.x += style.margin[3].fixed();
        self.spans.push((dom, style.clone(), self.x, None));
        self.x += style.padding[3].fixed() + style.border[3];
    }
    fn close(&mut self) {
        let x = self.x;
        if let Some(span) = self.spans.iter_mut().rev().find(|s| s.3.is_none()) {
            span.3 = Some(x);
        }
    }
    fn word(&mut self, faces: &Faces, dom: Id, style: &Rc<Style>, text: String, width: f32) {
        if text.is_empty() {
            return;
        }
        let [above, below] = faces.line(style);
        self.above = self.above.max(above);
        self.below = self.below.max(below);
        self.used = true;
        let from = self.x;
        self.x += width;
        if let Some(last) = self.runs.last_mut()
            && last.dom == dom
            && Rc::ptr_eq(&last.style, style)
        {
            let blank = from - last.at[0] - last.width;
            let space = faces.letter(style, ' ');
            if blank.abs() < 0.01 || (blank - space).abs() < 0.01 {
                if blank > 0.01 {
                    last.text.push(' ');
                }
                last.text += &text;
                last.width = self.x - last.at[0];
                return;
            }
        }
        self.runs.push(Run { dom, style: style.clone(), text, at: [from, 0.0], width });
    }

    fn end(&mut self, block: &Block, out: &mut Lines, open: &[(Id, Rc<Style>)]) {
        let Block { faces, strut, limit } = *block;
        let [above, below] = faces.line(strut);
        let (above, below) = (self.above.max(above), self.below.max(below));
        let mut line = std::mem::replace(self, Line { room: self.room, ..Line::default() });
        if strut.ellipsis
            && let Some(most) = limit.filter(|w| line.x > w + 0.5)
        {
            line.shorten(faces, most);
        }
        let shift = match (strut.align, limit) {
            (Side::Center, Some(w)) => ((w - line.x) / 2.0).max(0.0),
            (Side::Right, Some(w)) => (w - line.x).max(0.0),
            _ => 0.0,
        };
        let base = out.size[1] + above;
        out.base.get_or_insert(base);
        out.runs.extend(line.runs.into_iter().map(|r| Run { at: [r.at[0] + shift, base], ..r }));
        out.atoms.extend(line.atoms.into_iter().map(|(i, x, y)| (i, [x + shift, base + y])));
        for (dom, style, from, to) in line.spans {
            let [up, down] = faces.height(&style);
            let top = base - up - style.padding[0].fixed() - style.border[0];
            let bottom = base + down + style.padding[2].fixed() + style.border[2];
            out.spans.push((dom, style, Rect::from_min_max(pos2(from + shift, top), pos2(to.unwrap_or(line.x) + shift, bottom))));
        }
        out.size[0] = out.size[0].max(line.x);
        out.size[1] += above + below;
        // Elements around the break go on in the next line.
        self.spans = open.iter().map(|(d, s)| (*d, s.clone(), 0.0, None)).collect();
    }

    fn shorten(&mut self, faces: &Faces, most: f32) {
        loop {
            let more = self.runs.len() > 1;
            let Some(run) = self.runs.last_mut() else { break };
            let dots = faces.letter(&run.style, '…');
            while run.at[0] + run.width + dots > most && !run.text.is_empty() {
                let c = run.text.pop().unwrap_or(' ');
                run.width -= faces.letter(&run.style, c);
            }
            if run.text.is_empty() && run.at[0] > 0.0 && more {
                self.runs.pop();
                continue;
            }
            run.text.push('…');
            run.width += dots;
            self.x = run.at[0] + run.width;
            break;
        }
    }
}

impl Flow {
    pub fn page(dom: &Dom, styles: &Styles, faces: &Faces, widths: &HashMap<Id, f32>, from: Id) -> Self {
        Builder { dom, styles, faces, widths }.flow(&Child::Node(from))
    }

    /// Lays everything out and returns the outer size.
    pub fn compute(&mut self, faces: &Faces, width: Option<f32>, room: AvailableSpace) -> [f32; 2] {
        let mut style = self.tree.style(self.root).expect("root").clone();
        let keep = style.clone();
        style.margin = taffy::Rect { left: taffy::LengthPercentageAuto::from_length(0.0), right: taffy::LengthPercentageAuto::from_length(0.0), top: taffy::LengthPercentageAuto::from_length(0.0), bottom: taffy::LengthPercentageAuto::from_length(0.0) };
        if let Some(w) = width {
            style.size.width = taffy::Dimension::from_length(w);
            style.min_size.width = taffy::LengthPercentageAuto::from_length(0.0);
        }
        self.tree.set_style(self.root, style).expect("root");
        let parts = &self.parts;
        let space = Size { width: room, height: AvailableSpace::MaxContent };
        let done = self.tree.compute_layout_with_measure(self.root, space, |inputs, _, part, style| {
            let mut base = None;
            let part = part.map(|i| &parts[*i]);
            let mut out = compute_leaf_layout(inputs, style, |_, _| 0.0, |_, space| {
                match part.map(|p| &p.body) {
                    Some(Body::Text(text)) => {
                        let mut text = text.borrow_mut();
                        let contained = text.style.contained;
                        let lines = text.fill(faces, space.width);
                        base = lines.base;
                        let indefinite = !matches!(space.width, AvailableSpace::Definite(_));
                        Size { width: if contained && indefinite { 0.0 } else { (lines.size[0] * 64.0).ceil() / 64.0 }, height: lines.size[1] }
                    }
                    Some(Body::Leaf([w, h])) => {
                        let ratio = h / w;
                        match space.width {
                            // A picture as wide as its box asks for no room.
                            AvailableSpace::MinContent if *w == 300.0 && style.size.width != taffy::Dimension::AUTO => Size { width: 0.0, height: *h },
                            // Only pictures keep their shape.
                            AvailableSpace::Definite(_) if style.size.width != taffy::Dimension::AUTO && *w == 300.0 => Size { width: 0.0, height: inputs.known_dimensions.width.map_or(0.0, |w| w * ratio) },
                            _ => Size { width: *w, height: *h },
                        }
                    }
                    _ => Size::ZERO,
                }
            });
            if let Some(b) = base {
                let first = Some(b + style.padding.top.expand_px() + style.border.top.expand_px());
                (out.baselines.first, out.baselines.last) = (first, first);
            }
            out
        });
        done.expect("layout");
        let size = self.tree.layout(self.root).expect("laid out").size;
        for part in &self.parts {
            if let Body::Text(text) = &part.body {
                let layout = self.tree.layout(part.node).expect("laid out");
                let inner = layout.size.width - layout.padding.left - layout.padding.right - layout.border.left - layout.border.right;
                let mut text = text.borrow_mut();
                text.lines = text.fill(faces, AvailableSpace::Definite(inner.max(0.0)));
            }
        }
        self.tree.set_style(self.root, keep).expect("root");
        [size.width, size.height]
    }

    pub fn place(&self, part: usize) -> &taffy::Layout {
        self.tree.layout(self.parts[part].node).expect("laid out")
    }
    pub fn root(&self) -> usize {
        self.parts.iter().position(|p| p.node == self.root).expect("root")
    }

    /// First base line below the top of the flow.
    fn base(&self, _from: usize) -> Option<f32> {
        fn seek(flow: &Flow, part: usize) -> Option<f32> {
            let layout = flow.place(part);
            let p = &flow.parts[part];
            if let Body::Text(text) = &p.body {
                return text.borrow().lines.base.map(|b| b + layout.padding.top + layout.border.top);
            }
            if let Body::Leaf([w, h]) = p.body {
                // Text of an input stands in its middle.
                return (w != h && h > 13.5 && w != 300.0).then(|| layout.size.height / 2.0 + h * 0.24);
            }
            if matches!(flow.tree.style(p.node).map(|s| s.display), Ok(taffy::Display::Flex | taffy::Display::Grid)) {
                // The first item decides, also when it has no text.
                let first = p.kids.iter().find(|k| flow.tree.style(flow.parts[**k].node).is_ok_and(|s| s.position != taffy::Position::Absolute))?;
                let layout = flow.place(*first);
                return Some(layout.location.y + seek(flow, *first).unwrap_or(layout.size.height));
            }
            p.kids.iter().find_map(|k| Some(seek(flow, *k)? + flow.place(*k).location.y))
        }
        seek(self, self.root())
    }

    /// Inner widths of the boxes which decide container rules.
    pub fn widths(&self, styles: &Styles, found: &mut HashMap<Id, f32>) {
        for (i, part) in self.parts.iter().enumerate() {
            if part.style.is_none() && styles.nodes[part.dom].container {
                let l = self.place(i);
                found.insert(part.dom, l.size.width - l.padding.left - l.padding.right - l.border.left - l.border.right);
            }
            for kid in part.kids.iter().map(|k| &self.parts[*k]).filter(|k| k.style.is_none() && styles.nodes[k.dom].show == Show::Table) {
                let l = self.place(i);
                found.insert(kid.dom, l.size.width - l.padding.left - l.padding.right - l.border.left - l.border.right);
            }
            if let Body::Text(text) = &part.body {
                for item in &text.borrow().items {
                    if let Item::Atom { flow, .. } = item {
                        flow.widths(styles, found);
                    }
                }
            }
        }
    }
}

impl Text {
    pub fn atom(&self, index: usize) -> (&Flow, Id, [f32; 2]) {
        match &self.items[index] {
            Item::Atom { flow, dom, style, .. } => (flow, *dom, [style.margin[3].fixed(), style.margin[0].fixed()]),
            _ => unreachable!("only atoms are placed"),
        }
    }
}

trait Px {
    fn expand_px(self) -> f32;
}
impl Px for taffy::LengthPercentage {
    fn expand_px(self) -> f32 {
        match self.expand() {
            taffy::style::ExpandedLengthPercentage::Length(v) => v,
            _ => 0.0,
        }
    }
}

pub fn rect(layout: &taffy::Layout, origin: egui::Pos2) -> Rect {
    Rect::from_min_size(origin + vec2(layout.location.x, layout.location.y), vec2(layout.size.width, layout.size.height))
}
