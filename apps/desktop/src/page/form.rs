//! Inputs. Their frames come from the style sheet, the inside is drawn here.
use super::css::Pseudo;
use super::dom::Id;
use super::flow::font;
use super::paint::{Painter, widget};
use super::style::{Side, Style};
use super::{Act, Rows};
use crate::theme::*;
use egui::{Align2, Color32, Rect, RichText, Stroke, StrokeKind, TextEdit, pos2, vec2};

pub fn control(p: &mut Painter, id: Id, area: Rect, content: Rect, clip: Rect) {
    let node = &p.dom.nodes[id];
    let style = p.styles.nodes[id].clone();
    match (node.tag.as_str(), node.attr("type").unwrap_or("text")) {
        ("input", "checkbox") => tick(p, area, clip, node.has("checked"), node.has("data-some")),
        ("input", "radio" | "hidden") => {}
        ("input", "file") => file(p, id, content, clip, &style),
        ("select", _) => {
            let text = chosen(p, id);
            let room = content.width() - 18.0;
            let short = shorten(p.ui, &text, &style, room);
            let painter = p.clipped(clip);
            painter.text(content.left_center() + vec2(4.0, 0.0), Align2::LEFT_CENTER, short, font(&style), style.color);
            let c = pos2(content.right() + 2.0, content.center().y);
            let line = Stroke::new(1.6, style.color);
            painter.add(egui::Shape::line(vec![c + vec2(-4.0, -2.0), c + vec2(0.0, 2.0), c + vec2(4.0, -2.0)], line));
        }
        ("textarea", _) => {
            let mut text = node.attr("value").unwrap_or("").to_owned();
            edit(p, id, area, content, clip, &style, &mut text, true, false);
        }
        ("input", kind @ ("date" | "datetime-local")) => {
            let mut text = node.attr("value").unwrap_or("").replace('-', "/").replace('T', " ");
            let hint = if kind == "date" { "年/月/日" } else { "年/月/日 --:--" };
            let field = Rect::from_min_max(content.min, pos2(content.right() - 20.0, content.bottom()));
            if typing(p, id, area, field, clip, &style, &mut text, false, false, hint) {
                p.acts.push(Act::Input(id, text.trim().replace('/', "-").replace(' ', "T")));
            }
            let place = Rect::from_center_size(pos2(content.right() - 7.0, content.center().y), vec2(14.0, 14.0));
            let hit = p.ui.interact(place.expand(4.0).intersect(clip), widget(p.serial, id).with("days"), egui::Sense::CLICK);
            let painter = p.clipped(clip);
            let line = Stroke::new(1.3, style.color);
            painter.rect_stroke(place.shrink2(vec2(1.0, 1.0)), 1.5, line, StrokeKind::Inside);
            painter.hline(place.shrink(1.0).x_range(), place.top() + 5.0, line);
            if hit.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                p.acts.push(Act::Press(id));
            }
        }
        (_, kind) => {
            let mut text = node.attr("value").unwrap_or("").to_owned();
            let secret = kind == "password";
            edit(p, id, area, content, clip, &style, &mut text, false, secret);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn edit(p: &mut Painter, id: Id, area: Rect, content: Rect, clip: Rect, style: &Style, text: &mut String, lines: bool, secret: bool) {
    let hint = p.dom.nodes[id].attr("placeholder").unwrap_or("").to_owned();
    let before = p.acts.len();
    if typing(p, id, area, content, clip, style, text, lines, secret, &hint) {
        // Ahead of a return key in the same frame, which sends the form.
        p.acts.insert(before, Act::Input(id, std::mem::take(text)));
    }
}

#[allow(clippy::too_many_arguments)]
fn typing(p: &mut Painter, id: Id, area: Rect, content: Rect, clip: Rect, style: &Style, text: &mut String, lines: bool, secret: bool, hint: &str) -> bool {
    let key = widget(p.serial, id);
    let pale = p.style_of(id, Pseudo::Placeholder).map_or(TEXT_MUTED, |s| s.color);
    // The frame passes presses on and is no stop of its own for the keyboard.
    if !p.still && p.ui.interact(area.intersect(clip), key.with("frame"), egui::Sense::CLICK).clicked() {
        p.ui.memory_mut(|m| m.request_focus(key));
    }
    let mut child = p.ui.new_child(egui::UiBuilder::new().max_rect(content).layout(egui::Layout::left_to_right(egui::Align::Center)));
    child.set_clip_rect(content.expand2(vec2(1.0, 6.0)).intersect(clip));
    child.spacing_mut().interact_size.y = 0.0;
    let widget = if lines { TextEdit::multiline(text) } else { TextEdit::singleline(text) };
    let align = if style.align == Side::Right { egui::Align::Max } else { egui::Align::Min };
    let most = p.dom.nodes[id].attr("maxlength").and_then(|m| m.parse().ok()).unwrap_or(usize::MAX);
    let response = child.add_enabled(
        !p.dom.nodes[id].has("disabled"),
        widget
            .id(key)
            .frame(false)
            .margin(egui::Margin::ZERO)
            .font(font(style))
            .text_color(style.color)
            .password(secret)
            .interactive(!p.still)
            .char_limit(most)
            .horizontal_align(align)
            .hint_text(RichText::new(hint).font(font(style)).color(pale))
            .desired_width(content.width())
            .desired_rows(if lines { (content.height() / style.line_height()) as usize } else { 1 }),
    );
    if response.has_focus() {
        p.focus = Some(id);
    }
    if !lines && response.lost_focus() && p.ui.input(|i| i.key_pressed(egui::Key::Enter)) {
        p.acts.push(Act::Enter(id));
    }
    response.changed()
}

fn tick(p: &Painter, area: Rect, clip: Rect, on: bool, some: bool) {
    let painter = p.clipped(clip);
    if !on && !some {
        painter.rect(area, 2.5, Color32::WHITE, Stroke::new(1.0, Color32::from_gray(0x76)), StrokeKind::Inside);
        return;
    }
    painter.rect_filled(area, 2.5, PRIMARY);
    let at = |x: f32, y: f32| area.min + vec2(area.width() * x, area.height() * y);
    let line = Stroke::new(1.8, Color32::WHITE);
    let points = if some { vec![at(0.22, 0.5), at(0.78, 0.5)] } else { vec![at(0.2, 0.52), at(0.42, 0.74), at(0.8, 0.27)] };
    painter.add(egui::Shape::line(points, line));
}

fn file(p: &Painter, id: Id, content: Rect, clip: Rect, style: &Style) {
    let painter = p.clipped(clip);
    let Some(look) = p.style_of(id, Pseudo::FileButton).cloned() else { return };
    let galley = painter.layout_no_wrap("选择文件".into(), font(&look), look.color);
    let size = galley.size() + vec2(look.padding[1].fixed() + look.padding[3].fixed(), look.padding[0].fixed() + look.padding[2].fixed());
    let button = Rect::from_min_size(pos2(content.left(), content.center().y - size.y / 2.0), size);
    painter.rect_filled(button, look.radius[0], look.back);
    painter.galley(button.center() - galley.size() / 2.0, galley, look.color);
    let name = p.dom.nodes[id].attr("data-file").and_then(|f| f.rsplit(['/', '\\']).next()).unwrap_or("未选择任何文件");
    let left = button.right() + look.margin[1].fixed();
    let short = shorten(p.ui, name, style, content.right() - left);
    painter.text(pos2(left, content.center().y), Align2::LEFT_CENTER, short, font(style), style.color);
}

fn shorten(ui: &egui::Ui, text: &str, style: &Style, room: f32) -> String {
    let mut text = text.to_owned();
    let width = |t: &str| t.chars().map(|c| ui.fonts_mut(|f| f.glyph_width(&font(style), c))).sum::<f32>();
    if width(&text) <= room + 0.5 {
        return text;
    }
    while !text.is_empty() && width(&text) + style.size > room {
        text.pop();
    }
    text + "…"
}

fn chosen(p: &Painter, id: Id) -> String {
    options(p.dom, id).into_iter().find(|o| o.2).map_or_else(String::new, |o| o.1)
}

/// Value, label and whether it is the current choice.
pub fn options(dom: &super::dom::Dom, id: Id) -> Rows {
    let list: Vec<_> = dom.descendants(id).into_iter().filter(|n| dom.nodes[*n].tag == "option").collect();
    let marked = list.iter().rposition(|n| dom.nodes[*n].has("selected")).unwrap_or(0);
    let row = |(i, n): (usize, &Id)| {
        let label = dom.text(*n).trim().to_owned();
        (dom.nodes[*n].attr("value").map_or_else(|| label.clone(), str::to_owned), label, i == marked)
    };
    list.iter().enumerate().map(row).collect()
}

/// Month sheet for a date input. Returns the chosen day.
pub fn days(ui: &mut egui::Ui, month: &mut (i64, u32), current: &str) -> Option<String> {
    let mut chosen = None;
    ui.set_width(224.0);
    let (year, m) = *month;
    ui.horizontal(|ui| {
        ui.label(RichText::new(format!("{year}年{m:02}月")).font(bold_font(13.5)).color(TEXT_HEADING));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            for (text, step) in [("下月", 1i64), ("上月", -1)] {
                if ui.link(RichText::new(text).size(12.5)).clicked() {
                    let all = year * 12 + i64::from(m) - 1 + step;
                    *month = (all.div_euclid(12), all.rem_euclid(12) as u32 + 1);
                }
            }
        });
    });
    // Weeks start on Monday. The first day of year one was one.
    let before = |y: i64| y * 365 + y / 4 - y / 100 + y / 400;
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let long = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let count = long[m as usize - 1];
    let lead = (before(year - 1) as u64 + long[..m as usize - 1].iter().sum::<u64>()) % 7;
    let cell = vec2(32.0, 26.0);
    let (rect, _) = ui.allocate_exact_size(vec2(cell.x * 7.0, cell.y * 7.0), egui::Sense::hover());
    let at = |col: u64, row: u64| Rect::from_min_size(rect.min + vec2(cell.x * col as f32, cell.y * row as f32), cell);
    for (i, name) in ["一", "二", "三", "四", "五", "六", "日"].iter().enumerate() {
        ui.painter().text(at(i as u64, 0).center(), Align2::CENTER_CENTER, name, egui::FontId::proportional(12.0), TEXT_MUTED);
    }
    for d in 0..count {
        let n = lead + d;
        let place = at(n % 7, n / 7 + 1);
        let text = format!("{year:04}-{m:02}-{:02}", d + 1);
        let hit = ui.interact(place, ui.id().with(d), egui::Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
        let on = text == current;
        if on || hit.hovered() {
            ui.painter().rect_filled(place.shrink(2.0), 5.0, if on { PRIMARY } else { PRIMARY_BG });
        }
        let color = if on { Color32::WHITE } else { TEXT_PRIMARY };
        ui.painter().text(place.center(), Align2::CENTER_CENTER, d + 1, egui::FontId::proportional(13.0), color);
        if hit.clicked() {
            chosen = Some(text);
        }
    }
    chosen
}
