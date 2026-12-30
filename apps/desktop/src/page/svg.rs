//! Pictures of the page: icons become textures, charts are drawn as shapes.
use super::dom::{Dom, Id};
use super::css::split;
use super::style::{Style, Styles, color, length};
use egui::{Color32, ColorImage, Pos2, Rect, Stroke, TextureHandle, TextureOptions, pos2, vec2};
use std::{
    collections::{HashMap, hash_map::DefaultHasher},
    fmt::Write,
    hash::{Hash, Hasher},
};

#[derive(Default)]
pub struct Pictures {
    /// Drawings by address, empty when the service has none.
    pub images: HashMap<String, String>,
    known: HashMap<u64, Option<TextureHandle>>,
    backdrop: Option<HashMap<u64, Option<TextureHandle>>>,
}

impl Pictures {
    /// Takes the drawings of a page. A newer version replaces the one before it.
    pub fn learn(&mut self, images: Vec<(String, String)>) {
        if self.images.len() > 64 {
            self.images.clear();
        }
        // One which did not arrive is asked for again with the next page.
        for (address, text) in images.into_iter().filter(|i| !i.1.is_empty()) {
            let place = address.split('?').next().unwrap_or_default().to_owned();
            self.images.retain(|k, _| *k == address || k.split('?').next() != Some(&place));
            self.images.insert(address, text);
        }
        // Sizes and colours no longer in use. What the page shows is drawn anew.
        if self.known.len() > 600 {
            self.known.clear();
        }
    }
}

fn write(dom: &Dom, id: Id, out: &mut String) {
    let node = &dom.nodes[id];
    if node.tag.is_empty() {
        return;
    }
    let _ = write!(out, "<{}", node.tag);
    for (name, value) in node.attrs.iter().filter(|a| a.0 != "class") {
        let _ = write!(out, " {name}=\"{}\"", value.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;"));
    }
    out.push('>');
    for c in &node.children {
        write(dom, *c, out);
    }
    let _ = write!(out, "</{}>", node.tag);
}

/// A complete drawing with the colour of the surrounding text.
fn drawing(dom: &Dom, id: Id, style: &Style) -> String {
    let node = &dom.nodes[id];
    // An icon is one reference; a picture may use its own parts.
    let symbol = node.children.first().filter(|c| node.children.len() == 1 && dom.nodes[**c].tag == "use").and_then(|c| {
        let name = dom.nodes[*c].attr("href")?.strip_prefix('#')?;
        dom.by_id(name)
    });
    let from = symbol.unwrap_or(id);
    let source = &dom.nodes[from];
    let view = source.attr("viewBox").unwrap_or("0 0 24 24");
    let [r, g, b, _] = style.color.to_array();
    let mut out = format!("<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"{view}\" color=\"#{r:02x}{g:02x}{b:02x}\"");
    for name in ["fill", "fill-rule", "stroke", "stroke-linecap", "stroke-linejoin"] {
        if let Some(v) = source.attr(name) {
            let _ = write!(out, " {name}=\"{v}\"");
        }
    }
    if source.has("stroke") && style.stroke_width > 0.0 {
        let _ = write!(out, " stroke-width=\"{}\"", style.stroke_width);
    }
    out.push('>');
    if style.turn != 0.0 {
        let v: Vec<f32> = view.split(' ').filter_map(|v| v.parse().ok()).collect();
        let _ = write!(out, "<g transform=\"rotate({} {} {})\">", style.turn, v[0] + v[2] / 2.0, v[1] + v[3] / 2.0);
    }
    for c in &source.children {
        write(dom, *c, &mut out);
    }
    if style.turn != 0.0 {
        out.push_str("</g>");
    }
    out.push_str("</svg>");
    out
}

pub fn render(text: &str, width: u32, height: u32) -> Option<ColorImage> {
    use resvg::{tiny_skia, usvg};
    let tree = usvg::Tree::from_str(text, &usvg::Options::default(), &usvg::Resolvers::default()).ok()?;
    let mut map = tiny_skia::Pixmap::new(width, height)?;
    let size = tree.size();
    let scale = (width as f32 / size.width()).min(height as f32 / size.height());
    let shift = tiny_skia::Transform::from_translate((width as f32 - size.width() * scale) / 2.0, (height as f32 - size.height() * scale) / 2.0);
    resvg::render(&tree, shift.pre_scale(scale, scale), &mut map.as_mut());
    Some(ColorImage::from_rgba_premultiplied([width as usize, height as usize], map.data()))
}

/// A list of CSS gradients as a drawing of this size, the first one on top.
fn gradients(value: &str, size: egui::Vec2, radius: [f32; 4]) -> String {
    let (w, h) = (size.x, size.y);
    let mut defs = String::new();
    let mut fills = String::new();
    for (n, layer) in split(value, |c| c == ',').into_iter().rev().enumerate() {
        let Some(end) = layer.rfind(')') else { continue };
        let (Some((kind, body)), place) = (layer[..end].split_once('('), &layer[end + 1..]) else { continue };
        let mut parts = split(body, |c| c == ',');
        let head = parts[0].to_owned();
        let mut turn = 180.0f32;
        let mut at = [w / 2.0, h / 2.0];
        if color(split(&head, char::is_whitespace)[0]).is_none() {
            parts.remove(0);
            if let Some(a) = head.strip_suffix("deg") {
                turn = a.parse().unwrap_or(turn);
            } else if let Some((_, point)) = head.split_once("at ") {
                let share: Vec<f32> = point.split(' ').filter_map(|p| p.trim_end_matches('%').parse().ok()).collect();
                at = [share[0] / 100.0 * w, share[1] / 100.0 * h];
            }
        }
        let last = (parts.len() - 1).max(1) as f32;
        let stops: Vec<_> = parts
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let p = split(p, char::is_whitespace);
                (color(p[0]).unwrap_or_default(), p.get(1).copied().unwrap_or("").to_owned(), i as f32 / last)
            })
            .collect();
        // Small dots which repeat.
        if let Some((_, tile)) = place.split_once('/') {
            let step = length(tile.trim().split(' ').next().unwrap_or(""), 14.0, [0.0; 2]).fixed().max(1.0);
            let dot = length(&stops[0].1, 14.0, [0.0; 2]).fixed();
            let [r, g, b, a] = stops[0].0.to_srgba_unmultiplied();
            let (x, y) = (w / 2.0, h / 2.0);
            let _ = write!(defs, "<pattern id=\"p{n}\" patternUnits=\"userSpaceOnUse\" x=\"{}\" y=\"{}\" width=\"{step}\" height=\"{step}\"><circle cx=\"{}\" cy=\"{}\" r=\"{dot}\" fill=\"rgb({r},{g},{b})\" fill-opacity=\"{}\"/></pattern>", x - step / 2.0, y - step / 2.0, step / 2.0, step / 2.0, f32::from(a) / 255.0);
        } else {
            let (tag, place) = if kind == "radial-gradient" {
                let far = |c: f32, all: f32| c.max(all - c) * std::f32::consts::SQRT_2;
                ("radialGradient", format!("cx=\"0\" cy=\"0\" r=\"1\" gradientTransform=\"translate({} {}) scale({} {})\"", at[0], at[1], far(at[0], w), far(at[1], h)))
            } else {
                let (sin, cos) = turn.to_radians().sin_cos();
                let half = ((w * sin).abs() + (h * cos).abs()) / 2.0;
                ("linearGradient", format!("x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\"", at[0] - sin * half, at[1] + cos * half, at[0] + sin * half, at[1] - cos * half))
            };
            let _ = write!(defs, "<{tag} id=\"p{n}\" gradientUnits=\"userSpaceOnUse\" {place}>");
            let solid = stops.iter().find(|s| s.0.a() > 0).map_or(Color32::BLACK, |s| s.0);
            for (c, at, even) in &stops {
                // Fading out keeps the colour next to it.
                let [r, g, b, _] = if c.a() == 0 { solid } else { *c }.to_srgba_unmultiplied();
                let at = at.trim_end_matches('%').parse::<f32>().map_or(*even, |p| p / 100.0);
                let _ = write!(defs, "<stop offset=\"{at}\" stop-color=\"rgb({r},{g},{b})\" stop-opacity=\"{}\"/>", f32::from(c.a()) / 255.0);
            }
            let _ = write!(defs, "</{tag}>");
        }
        let [a, b, c, d] = radius;
        let _ = write!(
            fills,
            "<path fill=\"url(#p{n})\" d=\"M{a} 0H{}A{b} {b} 0 0 1 {w} {b}V{}A{c} {c} 0 0 1 {} {h}H{d}A{d} {d} 0 0 1 0 {}V{a}A{a} {a} 0 0 1 {a} 0Z\"/>",
            w - b, h - c, w - c, h - d
        );
    }
    format!("<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {w} {h}\"><defs>{defs}</defs>{fills}</svg>")
}

impl Pictures {
    pub fn gradient(&mut self, painter: &egui::Painter, value: &str, rect: Rect, radius: [f32; 4]) {
        let scale = painter.ctx().pixels_per_point();
        let (w, h) = ((rect.width() * scale).round() as u32, (rect.height() * scale).round() as u32);
        if w == 0 || h == 0 {
            return;
        }
        let mut hash = DefaultHasher::new();
        (w, h, value, radius.map(f32::to_bits)).hash(&mut hash);
        // A window being resized asks for a new size every frame.
        if self.backdrop.as_ref().is_none_or(|b| b.len() > 6) {
            self.backdrop = Some(HashMap::new());
        }
        let known = self.backdrop.get_or_insert_default();
        let texture = known.entry(hash.finish()).or_insert_with(|| {
            let image = render(&gradients(value, rect.size(), radius), w, h)?;
            Some(painter.ctx().load_texture("gradient", image, TextureOptions::LINEAR))
        });
        if let Some(t) = texture {
            painter.image(t.id(), rect, Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)), Color32::WHITE);
        }
    }

    /// A drawing from its own file. Nothing in it can load or run anything.
    pub fn image(&mut self, painter: &egui::Painter, src: &str, rect: Rect, opacity: f32) {
        let Some(text) = self.images.get(src).filter(|t| !t.is_empty()) else { return };
        let scale = painter.ctx().pixels_per_point();
        let snap = |v: f32| (v * scale).round() / scale;
        let rect = Rect::from_min_size(pos2(snap(rect.left()), snap(rect.top())), rect.size());
        let (w, h) = ((rect.width() * scale).round() as u32, (rect.height() * scale).round() as u32);
        if w == 0 || h == 0 || !painter.clip_rect().intersects(rect) {
            return;
        }
        let mut hash = DefaultHasher::new();
        (src, w, h).hash(&mut hash);
        let texture = self.known.entry(hash.finish()).or_insert_with(|| {
            Some(painter.ctx().load_texture("picture", render(text, w, h)?, TextureOptions::LINEAR))
        });
        if let Some(t) = texture {
            painter.image(t.id(), rect, Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)), Color32::WHITE.gamma_multiply(opacity));
        }
    }

    pub fn paint(&mut self, painter: &egui::Painter, dom: &Dom, styles: &Styles, id: Id, rect: Rect) {
        let node = &dom.nodes[id];
        let style = &styles.nodes[id];
        if node.attr("preserveAspectRatio") == Some("none") {
            chart(painter, dom, styles, id, rect);
            return;
        }
        let scale = painter.ctx().pixels_per_point();
        // Whole pixels keep thin lines sharp.
        let snap = |v: f32| (v * scale).round() / scale;
        let rect = Rect::from_min_size(pos2(snap(rect.left()), snap(rect.top())), rect.size());
        let (w, h) = ((rect.width() * scale).round() as u32, (rect.height() * scale).round() as u32);
        if w == 0 || h == 0 || !painter.clip_rect().intersects(rect) {
            return;
        }
        let mut hash = DefaultHasher::new();
        (w, h, style.color, style.turn.to_bits(), style.stroke_width.to_bits()).hash(&mut hash);
        for n in std::iter::once(id).chain(dom.descendants(id)) {
            let n = &dom.nodes[n];
            for (name, value) in n.attrs.iter().filter(|a| a.0 != "class") {
                (name, value).hash(&mut hash);
            }
        }
        let texture = self.known.entry(hash.finish()).or_insert_with(|| {
            let image = render(&drawing(dom, id, style), w, h)?;
            Some(painter.ctx().load_texture("picture", image, TextureOptions::LINEAR))
        });
        if let Some(t) = texture {
            let all = Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0));
            painter.image(t.id(), rect, all, Color32::WHITE.gamma_multiply(style.opacity));
        }
    }
}

/// Bars and lines stretched over the whole box.
fn chart(painter: &egui::Painter, dom: &Dom, styles: &Styles, id: Id, rect: Rect) {
    let node = &dom.nodes[id];
    let view: Vec<f32> = node.attr("viewBox").unwrap_or("0 0 100 100").split(' ').filter_map(|v| v.parse().ok()).collect();
    let at = |x: f32, y: f32| rect.min + vec2(x / view[2] * rect.width(), y / view[3] * rect.height());
    let whole = &styles.nodes[id];
    if whole.back != Color32::TRANSPARENT {
        painter.rect_filled(rect, whole.radius[0].min(rect.height() / 2.0), whole.back);
    }
    for c in &node.children {
        let shape = &dom.nodes[*c];
        let style = &styles.nodes[*c];
        let paint = |v: &str| if v.eq_ignore_ascii_case("currentcolor") { Some(style.color) } else { color(v) };
        if shape.tag == "rect" {
            let n = |name: &str, all: f32| match shape.attr(name) {
                Some(v) => match length(v, 14.0, [0.0; 2]) {
                    super::style::Len::Of { part, px, .. } => part * all + px,
                    _ => 0.0,
                },
                None => 0.0,
            };
            let (x, y, w, h) = (n("x", view[2]), n("y", view[3]), n("width", view[2]), n("height", view[3]));
            if w > 0.0 {
                let bar = Rect::from_min_max(at(x, y), at(x + w, y + h));
                let round = |edge: bool| if edge { whole.radius[0].min(rect.height() / 2.0).round() as u8 } else { 0 };
                let (left, right) = (round(bar.left() <= rect.left() + 0.5), round(bar.right() >= rect.right() - 0.5));
                let corners = egui::CornerRadius { nw: left, sw: left, ne: right, se: right };
                painter.rect_filled(bar, corners, paint(&style.fill).unwrap_or(Color32::BLACK));
            }
        } else if let Some(d) = shape.attr("d") {
            let lines = path(d);
            let stroke = paint(&style.stroke).unwrap_or(Color32::TRANSPARENT);
            let fill = paint(&style.fill).unwrap_or(Color32::TRANSPARENT);
            for line in lines {
                let points: Vec<_> = line.iter().map(|p| at(p[0], p[1])).collect();
                if points.len() == 2 && points[0] == points[1] {
                    painter.circle_filled(points[0], style.stroke_width / 2.0, stroke);
                } else if fill != Color32::TRANSPARENT {
                    area(painter, &points, fill);
                } else {
                    painter.add(egui::Shape::line(points, Stroke::new(style.stroke_width, stroke)));
                }
            }
        }
    }
}

/// The area below a line: its last two corners close it along the bottom.
fn area(painter: &egui::Painter, points: &[Pos2], fill: Color32) {
    let points = if points.len() > 1 && points.first() == points.last() { &points[..points.len() - 1] } else { points };
    let Some((run, ends)) = points.split_last_chunk::<2>() else { return };
    let bottom = ends[0].y;
    let mut mesh = egui::Mesh::default();
    for (i, p) in run.iter().enumerate() {
        mesh.colored_vertex(*p, fill);
        mesh.colored_vertex(pos2(p.x, bottom), fill);
        if i > 0 {
            let n = 2 * i as u32;
            // The software renderer paints a flattened triangle as a box.
            if run[i - 1].y < bottom {
                mesh.add_triangle(n - 2, n - 1, n);
            }
            if p.y < bottom {
                mesh.add_triangle(n - 1, n, n + 1);
            }
        }
    }
    painter.add(egui::Shape::mesh(mesh));
}

/// Straight lines are all the charts use.
fn path(d: &str) -> Vec<Vec<[f32; 2]>> {
    let mut lines: Vec<Vec<[f32; 2]>> = Vec::new();
    let mut at = [0.0f32; 2];
    let mut rest = d;
    let mut command = 'M';
    let number = |rest: &mut &str| {
        let text = rest.trim_start_matches([' ', ',']);
        let end = text.char_indices().find(|(i, c)| !(c.is_ascii_digit() || *c == '.' || (*c == '-' && *i == 0))).map_or(text.len(), |c| c.0);
        let value = text[..end].parse::<f32>().ok();
        *rest = &text[end..];
        value
    };
    while !rest.trim_start().is_empty() {
        rest = rest.trim_start();
        let next = rest.chars().next().unwrap_or('Z');
        if next.is_ascii_alphabetic() {
            command = next;
            rest = &rest[1..];
        }
        let base = if command.is_ascii_lowercase() { at } else { [0.0; 2] };
        match command.to_ascii_uppercase() {
            'M' | 'L' => {
                let (Some(x), Some(y)) = (number(&mut rest), number(&mut rest)) else { break };
                at = [base[0] + x, base[1] + y];
                if command.eq_ignore_ascii_case(&'M') {
                    lines.push(vec![at]);
                    command = if command == 'm' { 'l' } else { 'L' };
                    continue;
                }
            }
            'H' => {
                let Some(x) = number(&mut rest) else { break };
                at[0] = base[0] + x;
            }
            'V' => {
                let Some(y) = number(&mut rest) else { break };
                at[1] = base[1] + y;
            }
            _ => {
                if let Some(first) = lines.last().and_then(|l| l.first()).copied() {
                    at = first;
                }
            }
        }
        if let Some(line) = lines.last_mut() {
            line.push(at);
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(path("M0 1H1000M0 50H1000").len(), 2);
        assert_eq!(path("M20.8 89.20h0M62.5 91.65h0")[1], vec![[62.5, 91.65], [62.5, 91.65]]);
        assert_eq!(path("M1 2L3 4L3 9L1 9Z")[0].len(), 5);
    }

    #[test]
    fn gradients_render() {
        let text = gradients("radial-gradient(#dbe6f8 .85px,transparent 1px) center/17px 17px,radial-gradient(ellipse at 50% 65%,rgba(80,140,250,.3),transparent 62%),linear-gradient(145deg,#f0f0f0,#c0d0ff)", vec2(90.0, 60.0), [12.0, 0.0, 0.0, 12.0]);
        let image = render(&text, 90, 60).expect("drawing");
        assert_eq!(image.pixels[0].a(), 0);
        assert!(image.pixels[90 * 30 + 89].b() > 200);
        assert_ne!(image.pixels[90 * 5 + 45], image.pixels[90 * 40 + 45]);
    }

    #[test]
    fn every_icon_renders() {
        let page = format!("<div>{}<svg class=\"brand-image\"><use href=\"#ar-openai\"></use></svg></div>", include_str!("../../../server/src/web/brands.svg"));
        let dom = Dom::parse(&page);
        let id = dom.nodes.iter().position(|n| n.class("brand-image")).unwrap();
        let image = render(&drawing(&dom, id, &Style::default()), 20, 20).expect("drawing");
        assert!(image.pixels.iter().any(|p| p.a() > 200));
    }
}
