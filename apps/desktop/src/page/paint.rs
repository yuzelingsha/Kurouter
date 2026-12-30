//! Draws the boxes of a page and notes what the pointer can reach.
use super::css::Pseudo;
use super::dom::{Dom, Id};
use super::flow::{Body, Flow, Text, font, rect};
use super::style::{Len, Place, Shadow, Style, Styles};
use super::svg::Pictures;
use super::{Act, form};
use egui::{Color32, CornerRadius, CursorIcon, Pos2, Rect, Sense, Stroke, StrokeKind, pos2, text::LayoutJob, vec2};
use std::collections::HashMap;

/// A box which scrolls by itself.
pub struct Scroller {
    pub dom: Id,
    pub rect: Rect,
    pub most: f32,
}

pub struct Painter<'a> {
    pub ui: &'a mut egui::Ui,
    pub dom: &'a Dom,
    pub styles: &'a Styles,
    pub pictures: &'a mut Pictures,
    pub scrolls: &'a HashMap<Id, f32>,
    pub serial: u64,
    pub view: Rect,
    /// Everything below the pointer, outermost first.
    pub hits: Vec<(Rect, Id)>,
    pub places: Vec<(Id, Rect)>,
    pub scrollers: Vec<Scroller>,
    pub acts: Vec<Act>,
    pub focus: Option<Id>,
    /// A raised panel takes all input.
    pub still: bool,
    /// Raised panels of the flow being painted.
    later: Vec<(i32, usize, Pos2)>,
}

fn corners(style: &Style, rect: Rect, grow: f32) -> CornerRadius {
    let most = rect.width().min(rect.height()) / 2.0;
    let [nw, ne, se, sw] = style.radius.map(|r| if r > 0.0 { (r.min(most) + grow).max(0.0).round() as u8 } else { 0 });
    CornerRadius { nw, ne, sw, se }
}

fn fade(color: Color32, style: &Style) -> Color32 {
    if style.opacity < 1.0 { color.gamma_multiply(style.opacity) } else { color }
}

pub fn widget(serial: u64, id: Id) -> egui::Id {
    egui::Id::new(("page", serial, id))
}

/// Elements which do something when pressed.
pub fn active(dom: &Dom, id: Id) -> bool {
    let node = &dom.nodes[id];
    match node.tag.as_str() {
        "a" => node.has("href"),
        "button" | "summary" | "select" => true,
        "label" => true,
        "input" => matches!(node.attr("type"), Some("checkbox" | "radio" | "file")),
        _ => false,
    }
}

impl<'a> Painter<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(ui: &'a mut egui::Ui, dom: &'a Dom, styles: &'a Styles, pictures: &'a mut Pictures, scrolls: &'a HashMap<Id, f32>, serial: u64, view: Rect) -> Self {
        Self { ui, dom, styles, pictures, scrolls, serial, view, hits: Vec::new(), places: Vec::new(), scrollers: Vec::new(), acts: Vec::new(), focus: None, still: false, later: Vec::new() }
    }

    fn painter(&self, clip: Rect) -> egui::Painter {
        self.ui.painter().with_clip_rect(clip)
    }

    /// Paints a whole flow, raised panels last.
    pub fn flow(&mut self, flow: &Flow, origin: Pos2) {
        self.nested(flow, origin, self.view);
    }

    fn nested(&mut self, flow: &Flow, origin: Pos2, clip: Rect) {
        let outer = std::mem::take(&mut self.later);
        self.part(flow, flow.root(), origin, clip, None, false);
        let mut later = std::mem::replace(&mut self.later, outer);
        later.sort_by_key(|l| l.0);
        for (_, part, origin) in later {
            // A panel is not cut off by the box it hangs on.
            self.part(flow, part, origin, self.view, None, true);
        }
    }

    fn part(&mut self, flow: &Flow, index: usize, origin: Pos2, clip: Rect, limit: Option<Rect>, raised: bool) {
        let part = &flow.parts[index];
        let own = part.style.is_none();
        let live;
        let style = match &part.style {
            Some(s) => s,
            None => {
                live = self.styles.nodes[part.dom].clone();
                &live
            }
        };
        let over = matches!(style.place, Place::Absolute | Place::Fixed) && style.layer > 0;
        if over && !raised {
            self.later.push((style.layer, index, origin));
            return;
        }
        let layout = flow.place(index);
        let mut area = rect(layout, origin);
        area = area.translate(vec2(style.shift[0] * area.width(), style.shift[1] * area.height()));
        if style.place == Place::Sticky {
            let top = self.view.top() + style.inset[0].fixed();
            let lowest = limit.map_or(f32::INFINITY, |l| l.bottom() - area.height());
            let y = area.top().max(top.min(lowest));
            area = Rect::from_min_size(pos2(area.left(), y), area.size());
        }
        if own {
            self.places.push((part.dom, area));
        }
        if style.opacity <= 0.0 {
            return;
        }
        let seen = area.intersect(clip);
        if seen.is_positive() || style.shadows.iter().any(|s| s.blur > 0.0) {
            let title = part.kids.first().filter(|k| own && self.dom.nodes[flow.parts[**k].dom].tag == "legend");
            match title.map(|k| rect(flow.place(*k), area.min)) {
                // The heading of a group interrupts its frame.
                Some(title) => {
                    self.decorate(style, Rect::from_min_max(pos2(area.left(), title.center().y.round()), area.max), clip);
                    self.painter(clip).rect_filled(title, 0.0, self.ground(part.dom));
                }
                None => self.decorate(style, area, clip),
            }
        }
        if !style.image.is_empty() && seen.is_positive() {
            // The box around may cut off the corners.
            let mut radius = style.radius;
            if own && let Some((outer, round)) = self.around(part.dom, limit) {
                let near = |a: f32, b: f32| (a - b).abs() < 1.5;
                let (l, t, r, b) = (near(outer.left(), area.left()), near(outer.top(), area.top()), near(outer.right(), area.right()), near(outer.bottom(), area.bottom()));
                for (own, (touches, round)) in radius.iter_mut().zip([l && t, r && t, r && b, l && b].into_iter().zip(round)) {
                    if touches {
                        *own = own.max(round - 1.0);
                    }
                }
            }
            let painter = self.ui.painter().with_clip_rect(clip);
            self.pictures.gradient(&painter, &style.image, area, radius);
        }
        if own {
            self.reach(part.dom, area, clip, style);
        }
        let inner = Rect::from_min_max(
            area.min + vec2(layout.border.left, layout.border.top),
            area.max - vec2(layout.border.right, layout.border.bottom),
        );
        let mut clip = if style.clip && !matches!(part.body, Body::Leaf(_)) { clip.intersect(inner) } else { clip };
        let mut start = area.min;
        if style.scroll[1] {
            let content = part.kids.iter().map(|k| {
                let l = flow.place(*k);
                l.location.y + l.size.height + l.margin.bottom
            });
            let height = content.fold(0.0, f32::max) + layout.padding.bottom;
            let most = height - (area.height() - layout.border.bottom);
            if most > 1.0 {
                let at = self.scrolls.get(&part.dom).copied().unwrap_or(0.0).clamp(0.0, most);
                start.y -= at;
                self.scrollers.push(Scroller { dom: part.dom, rect: inner.intersect(clip), most });
                clip = clip.intersect(inner);
                bar(&self.painter(clip), inner, at, most);
            }
        }
        match &part.body {
            Body::Text(text) => {
                let at = start + vec2(layout.border.left + layout.padding.left, layout.border.top + layout.padding.top);
                self.text(&text.borrow(), at, clip);
            }
            Body::Leaf(_) => {
                let content = Rect::from_min_max(
                    inner.min + vec2(layout.padding.left, layout.padding.top),
                    inner.max - vec2(layout.padding.right, layout.padding.bottom),
                );
                if self.dom.nodes[part.dom].tag == "img" {
                    let painter = self.painter(clip);
                    self.pictures.image(&painter, self.dom.nodes[part.dom].attr("src").unwrap_or_default(), content, self.styles.nodes[part.dom].opacity);
                } else if self.dom.nodes[part.dom].tag == "svg" {
                    let painter = self.painter(clip);
                    self.pictures.paint(&painter, self.dom, self.styles, part.dom, content);
                } else if seen.is_positive() {
                    form::control(self, part.dom, area, content, clip);
                }
            }
            Body::Plain => {
                let placed = |k: &usize| {
                    let p = &flow.parts[*k];
                    p.style.is_none() && matches!(self.styles.nodes[p.dom].place, Place::Absolute | Place::Fixed)
                };
                let (above, below): (Vec<_>, Vec<_>) = part.kids.iter().copied().partition(placed);
                for k in below.into_iter().chain(above) {
                    self.part(flow, k, start, clip, Some(area), false);
                }
            }
        }
    }

    fn text(&mut self, text: &Text, at: Pos2, clip: Rect) {
        for (dom, style, span) in &text.lines.spans {
            let area = span.translate(at.to_vec2());
            let style = &if self.dom.is_text(*dom) { style.clone() } else { self.styles.nodes[*dom].clone() };
            self.places.push((*dom, area));
            self.decorate(style, area, clip);
            self.reach(*dom, area, clip, style);
        }
        for run in &text.lines.runs {
            let style = if self.dom.is_text(run.dom) { &self.styles.nodes[run.dom] } else { &run.style };
            let place = at + vec2(run.at[0], run.at[1]);
            let area = Rect::from_min_max(place - vec2(0.0, style.size), place + vec2(run.width, style.size * 0.4));
            if !area.intersects(clip) || style.opacity <= 0.0 || style.size < 1.0 {
                continue;
            }
            line(&self.painter(clip), place, &run.text, style, run.width);
            if style.underline || style.strike {
                let y = place.y + if style.strike { -style.size * 0.32 } else { 3.0 };
                self.painter(clip).hline(area.x_range(), y, Stroke::new(1.0, fade(style.color, style)));
            }
        }
        for (index, offset) in &text.lines.atoms {
            let (flow, _, margin) = text.atom(*index);
            let origin = at + vec2(offset[0] + margin[0], offset[1] + margin[1]);
            self.nested(flow, origin, clip);
        }
    }

    fn decorate(&self, style: &Style, area: Rect, clip: Rect) {
        let painter = self.painter(clip);
        let round = corners(style, area, 0.0);
        for s in style.shadows.iter().filter(|s| !s.inset) {
            shadow(&painter, s, area, style);
        }
        let inset = style.shadows.iter().find(|s| s.inset);
        let back = fade(style.back, style);
        if style.turn != 0.0 {
            caret(&painter, style, area);
            return;
        }
        if let Some(s) = inset {
            // A coloured edge: below it the box, over it the box shifted inwards.
            painter.rect_filled(area, round, back);
            let edge = Rect::from_min_size(area.min, vec2(s.at[0] + f32::from(round.nw.max(round.sw)), area.height()));
            let edge = self.painter(clip.intersect(edge));
            edge.rect_filled(area, round, s.color);
            let body = Rect::from_min_max(area.min + vec2(s.at[0], s.at[1]), area.max);
            edge.rect_filled(body, round, back);
        } else if back != Color32::TRANSPARENT {
            painter.rect_filled(area, round, back);
        }
        if let Some(c) = style.guide {
            painter.vline(area.center().x, area.y_range(), Stroke::new(1.0, c));
        }
        let [top, right, bottom, left] = style.border;
        let lines = style.lines.map(|c| fade(c, style));
        if top > 0.0 && style.border == [top; 4] && lines == [lines[0]; 4] {
            if lines[0] != Color32::TRANSPARENT {
                painter.rect_stroke(area, round, Stroke::new(top, lines[0]), StrokeKind::Inside);
            }
        } else {
            let edges = [
                (top, Rect::from_min_max(area.min, pos2(area.right(), area.top() + top))),
                (right, Rect::from_min_max(pos2(area.right() - right, area.top()), area.max)),
                (bottom, Rect::from_min_max(pos2(area.left(), area.bottom() - bottom), area.max)),
                (left, Rect::from_min_max(area.min, pos2(area.left() + left, area.bottom()))),
            ];
            for ((width, edge), color) in edges.into_iter().zip(lines) {
                if width > 0.0 {
                    painter.rect_filled(edge, 0.0, color);
                }
            }
        }
        if let Some((width, color)) = style.outline {
            let gap = style.outline_gap;
            painter.rect_stroke(area.expand(gap), corners(style, area, gap), Stroke::new(width, color), StrokeKind::Outside);
        }
    }

    /// Notes the place of an element and listens for presses.
    fn reach(&mut self, id: Id, area: Rect, clip: Rect, style: &Style) {
        let seen = area.intersect(clip);
        if style.inert {
            return;
        }
        if seen.is_positive() {
            self.hits.push((seen, id));
        }
        let node = &self.dom.nodes[id];
        if self.still || !active(self.dom, id) {
            return;
        }
        let ready = !node.has("disabled");
        let hit = if seen.is_positive() { seen } else { area };
        let sense = if !seen.is_positive() {
            // Scrolled out of its box. The keyboard gets there, a press means what is drawn in its place.
            if ready { Sense::FOCUSABLE } else { Sense::hover() }
        } else if !ready {
            Sense::hover()
        } else if node.tag == "label" {
            Sense::CLICK
        } else {
            Sense::click()
        };
        let response = self.ui.interact(hit, widget(self.serial, id), sense);
        let words = node.attr("aria-label").map_or_else(|| self.dom.text(id), str::to_owned);
        response.widget_info(|| {
            let kind = if node.tag == "a" { egui::WidgetType::Link } else { egui::WidgetType::Button };
            egui::WidgetInfo::labeled(kind, ready, words.trim())
        });
        if response.has_focus() {
            self.focus = Some(id);
            if response.gained_focus() && !seen.contains_rect(area) {
                self.acts.push(Act::Show(area));
            }
        }
        if response.clicked() && ready {
            self.acts.push(Act::Press(id));
        }
    }

    /// Frame and corners of a parent which clips.
    fn around(&self, id: Id, place: Option<Rect>) -> Option<(Rect, [f32; 4])> {
        let outer = &self.styles.nodes[self.dom.nodes[id].parent];
        Some((place?, outer.radius)).filter(|_| outer.clip)
    }

    /// The colour an element stands on.
    fn ground(&self, mut id: Id) -> Color32 {
        while id != 0 {
            let back = self.styles.nodes[id].back;
            if back.a() == 255 {
                return back;
            }
            id = self.dom.nodes[id].parent;
        }
        Color32::WHITE
    }

    pub fn style_of(&self, id: Id, which: Pseudo) -> Option<&Style> {
        self.styles.extra.get(&(id, which)).map(|s| &**s)
    }
    pub fn clipped(&self, clip: Rect) -> egui::Painter {
        self.painter(clip)
    }
}

/// One run of text on its base line.
pub fn line(painter: &egui::Painter, at: Pos2, text: &str, style: &Style, _width: f32) {
    let format = egui::TextFormat { font_id: font(style), extra_letter_spacing: style.spacing, color: fade(style.color, style), ..Default::default() };
    let mut job = LayoutJob::single_section(text.to_owned(), format);
    job.wrap.max_width = f32::INFINITY;
    let galley = painter.layout_job(job);
    let Some(row) = galley.rows.first() else { return };
    let Some(glyph) = row.glyphs.first() else { return };
    let base = row.pos.y + glyph.pos.y;
    let scale = painter.ctx().pixels_per_point();
    let y = ((at.y - base) * scale).round() / scale;
    painter.galley(pos2(at.x, y), galley, style.color);
}

fn shadow(painter: &egui::Painter, s: &Shadow, area: Rect, style: &Style) {
    let round = corners(style, area, 0.0);
    let color = fade(s.color, style);
    if s.blur == 0.0 {
        let ring = corners(style, area, s.spread);
        painter.rect_stroke(area.translate(vec2(s.at[0], s.at[1])), ring, Stroke::new(s.spread, color), StrokeKind::Outside);
        return;
    }
    let shape = egui::epaint::Shadow {
        offset: [s.at[0] as i8, s.at[1] as i8],
        blur: s.blur.min(255.0) as u8,
        spread: s.spread.max(0.0) as u8,
        color,
    };
    painter.add(shape.as_shape(area, round));
}

/// The small arrow which some headings draw from two borders of a box.
fn caret(painter: &egui::Painter, style: &Style, area: Rect) {
    let turn = style.turn.to_radians();
    let center = area.center();
    let half = area.width() / 2.0;
    let at = |x: f32, y: f32| center + egui::emath::Rot2::from_angle(turn) * vec2(x * half, y * half);
    let stroke = Stroke::new(style.border[1].max(style.border[2]), style.lines[1]);
    painter.add(egui::Shape::line(vec![at(1.0, -1.0), at(1.0, 1.0), at(-1.0, 1.0)], stroke));
}

pub fn bar(painter: &egui::Painter, area: Rect, at: f32, most: f32) {
    let share = area.height() / (area.height() + most);
    let height = (area.height() * share).max(28.0);
    let top = area.top() + (area.height() - height) * (at / most).clamp(0.0, 1.0);
    let thumb = Rect::from_min_size(pos2(area.right() - 9.0, top + 2.0), vec2(6.0, height - 4.0));
    painter.rect_filled(thumb, 3.0, Color32::from_rgba_unmultiplied(88, 104, 128, 90));
}

pub fn cursor(styles: &Styles, dom: &Dom, id: Id) -> CursorIcon {
    let node = &dom.nodes[id];
    if matches!(node.tag.as_str(), "input" | "textarea") && !matches!(node.attr("type"), Some("checkbox" | "file" | "radio")) {
        return CursorIcon::Text;
    }
    match styles.nodes[id].pointer {
        Some(true) => CursorIcon::PointingHand,
        _ => CursorIcon::Default,
    }
}

/// Fixed panels open in the middle of the window.
pub fn centered(size: [f32; 2], view: Rect) -> Pos2 {
    let at = view.center() - vec2(size[0], size[1]) / 2.0;
    pos2(at.x.max(0.0).round(), at.y.max(0.0).round())
}

pub fn wide(style: &Style, view: Rect) -> Option<f32> {
    match style.width {
        Len::Of { part, px, most } => Some((view.width() * part + px).min(most)),
        _ => None,
    }
}
