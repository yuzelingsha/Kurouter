//! One management page on display. It is the page the web server sends, laid
//! out and drawn natively. Nothing about a single page is known here.
mod css;
mod dom;
mod flow;
mod form;
mod paint;
mod style;
mod svg;
pub mod window;
pub use svg::render as drawing;

use css::{Focus, Pseudo, Sheet};
use dom::{Dom, Id};
use egui::{Pos2, Rect, Vec2, pos2};
use flow::{Faces, Flow};
use paint::Painter;
use std::{
    collections::HashMap,
    rc::Rc,
};
use style::{Scene, Show, Styles};
use taffy::AvailableSpace;

/// Value, label and whether it is the current choice.
pub type Rows = Vec<(String, String, bool)>;

/// What happened while a page was painted.
pub enum Act {
    Press(Id),
    Input(Id, String),
    /// Enter inside a one-line input.
    Enter(Id),
    /// Reached by keyboard, outside the visible part.
    Show(Rect),
}

/// What the window has to do for the page.
#[derive(Debug)]
pub enum Want {
    Go(String),
    Send { url: String, fields: Vec<(String, String)>, file: Option<(String, String)> },
    Outside(String),
    Copy(String),
    Key { field: Id, client: String, show: bool },
    Menu(Id),
    Days(Id),
    File(Id),
}

pub struct Page {
    pub url: String,
    dom: Dom,
    sheet: Rc<Sheet>,
    styles: Option<Styles>,
    flow: Option<(Flow, f32)>,
    panels: Vec<(Id, Flow, [f32; 2])>,
    widths: HashMap<Id, f32>,
    at: Focus,
    view: Vec2,
    pub scroll: f32,
    scrolls: HashMap<Id, f32>,
    hits: Vec<(Rect, Id)>,
    places: HashMap<Id, Rect>,
    serial: u64,
    stale: bool,
    /// Scroll to the element of the address once it has a place.
    seek: bool,
    grab: Option<f32>,
    /// Copied marks and revealed keys end by themselves.
    timers: Vec<(f64, Id, Timer)>,
    bubble: Option<(Id, String, f64)>,
    rest: (Option<Id>, f64),
    /// A message on its way out, and since when.
    leaving: Option<(Id, f64)>,
    /// The input which takes the keyboard when the page opens.
    first: Option<Id>,
}

#[derive(Clone, Copy, PartialEq)]
enum Timer {
    Copied,
    Key,
}

impl Page {
    pub fn new(url: String, html: &str, sheet: Rc<Sheet>, kept: &HashMap<String, String>, serial: u64) -> Self {
        let mut dom = Dom::parse(html);
        let mut target = None;
        if let Some((_, name)) = url.split_once('#') {
            target = dom.by_id(name);
        }
        if let Some(html) = dom.find(0, |n| n.tag == "html") {
            dom.nodes[html].set("class", "js");
        }
        for i in 1..dom.nodes.len() {
            let node = &dom.nodes[i];
            if node.tag == "textarea" {
                let text = dom.text(i);
                dom.nodes[i].set("value", text);
                dom.nodes[i].children.clear();
            } else if node.tag == "select" {
                let list = dom.descendants(i);
                if let Some(first) = list.iter().copied().find(|n| dom.nodes[*n].tag == "option")
                    && !list.iter().any(|n| dom.nodes[*n].has("selected"))
                {
                    dom.nodes[first].set("selected", "");
                }
            } else if node.has("data-keep")
                && let Some(id) = node.attr("name").and_then(|n| kept.get(n))
                && node.attr("id") == Some(id)
            {
                Self::choose(&mut dom, i);
            } else if node.class("key-toggle") || node.class("key-copy") {
                dom.nodes[i].drop("disabled");
            }
        }
        let mut page = Self {
            url,
            dom,
            sheet,
            styles: None,
            flow: None,
            panels: Vec::new(),
            widths: HashMap::new(),
            at: Focus { target, ..Focus::default() },
            view: Vec2::ZERO,
            scroll: 0.0,
            scrolls: HashMap::new(),
            hits: Vec::new(),
            places: HashMap::new(),
            serial,
            stale: true,
            seek: target.is_some(),
            grab: None,
            timers: Vec::new(),
            bubble: None,
            rest: (None, 0.0),
            leaving: None,
            first: None,
        };
        page.first = page.dom.find(0, |n| n.has("autofocus"));
        page.tally();
        page
    }

    pub fn style_url(html: &str) -> Option<String> {
        let dom = Dom::parse(html);
        let link = dom.find(0, |n| n.tag == "link" && n.attr("rel") == Some("stylesheet"))?;
        dom.nodes[link].attr("href").map(str::to_owned)
    }

    /// Addresses of the images on this service, each one once.
    pub fn images(html: &str) -> Vec<String> {
        let dom = Dom::parse(html);
        let mut all: Vec<_> = dom
            .nodes
            .iter()
            .filter(|n| n.tag == "img")
            .filter_map(|n| n.attr("src").filter(|s| s.starts_with('/')).map(str::to_owned))
            .collect();
        all.sort();
        all.dedup();
        all
    }

    // ---- Layout -------------------------------------------------------------

    fn styled(&self, at: &Focus) -> Styles {
        Styles::compute(&Scene { sheet: &self.sheet, dom: &self.dom, at, view: self.view.into(), widths: &self.widths })
    }

    fn arrange(&mut self, ctx: &egui::Context) {
        let faces = Faces::new(ctx);
        let body = self.dom.find(0, |n| n.tag == "body").unwrap_or(0);
        // Container rules depend on widths which only a layout reveals.
        for _ in 0..4 {
            let styles = self.styled(&self.at.clone());
            let mut flow = Flow::page(&self.dom, &styles, &faces, &self.widths, body);
            let size = flow.compute(&faces, Some(self.view.x), AvailableSpace::Definite(self.view.x));
            let mut widths = HashMap::new();
            flow.widths(&styles, &mut widths);
            let mut panels = Vec::new();
            for id in 0..self.dom.nodes.len() {
                let node = &self.dom.nodes[id];
                if node.has("data-shown") && styles.nodes[id].show != Show::None {
                    let mut flow = Flow::page(&self.dom, &styles, &faces, &self.widths, id);
                    let view = Rect::from_min_size(Pos2::ZERO, self.view);
                    let size = flow.compute(&faces, paint::wide(&styles.nodes[id], view), AvailableSpace::Definite(self.view.x));
                    flow.widths(&styles, &mut widths);
                    panels.push((id, flow, size));
                }
            }
            let settled = widths == self.widths;
            self.widths = widths;
            self.styles = Some(styles);
            self.flow = Some((flow, size[1]));
            self.panels = panels;
            if settled {
                break;
            }
        }
        self.stale = false;
    }

    /// The pointer or keyboard moved to other elements.
    fn refocus(&mut self, next: Focus) {
        let styles = self.styled(&next);
        self.at = next;
        let same = self.styles.as_ref().is_some_and(|old| {
            old.nodes.iter().zip(&styles.nodes).all(|(a, b)| Rc::ptr_eq(a, b) || a.same_layout(b))
        });
        if same {
            self.styles = Some(styles);
        } else {
            self.stale = true;
        }
    }

    // ---- One frame ------------------------------------------------------------

    /// `blocked` while a list of the window covers the page.
    pub fn show(&mut self, ui: &mut egui::Ui, pictures: &mut svg::Pictures, blocked: bool) -> Vec<Want> {
        let ctx = ui.ctx().clone();
        let view = ui.max_rect();
        if view.size() != self.view {
            self.view = view.size();
            self.stale = true;
        }
        let now = ctx.input(|i| i.time);
        self.expire(now);
        if self.stale {
            self.arrange(&ctx);
            ctx.request_repaint();
        }
        let height = self.flow.as_ref().map_or(0.0, |f| f.1);
        let most = (height - self.view.y).max(0.0);
        self.scroll = self.scroll.clamp(0.0, most);
        let styles = self.styles.take().expect("arranged");
        let (flow, height) = self.flow.take().expect("arranged");
        let panels = std::mem::take(&mut self.panels);

        let mut p = Painter::new(ui, &self.dom, &styles, pictures, &self.scrolls, self.serial, view);
        p.still = !panels.is_empty();
        p.flow(&flow, view.min - Vec2::new(0.0, self.scroll));
        let (hits, places, mut scrollers, mut acts, mut focus) = (p.hits, p.places, p.scrollers, p.acts, p.focus);
        self.hits = hits;
        self.places = places.into_iter().collect();
        let over_page = panels.is_empty();
        for (id, panel, size) in &panels {
            let layer = egui::Area::new(egui::Id::new(("panel", self.serial, id))).order(egui::Order::Foreground).fixed_pos(view.min).sense(egui::Sense::hover());
            layer.show(&ctx, |ui| {
                let back = ui.interact(view, egui::Id::new(("back", self.serial, id)), egui::Sense::CLICK);
                if let Some(s) = styles.extra.get(&(*id, Pseudo::Backdrop)) {
                    ui.painter().rect_filled(view, 0.0, s.back);
                }
                let mut p = Painter::new(ui, &self.dom, &styles, pictures, &self.scrolls, self.serial, view);
                let origin = paint::centered(*size, view);
                p.flow(panel, origin);
                let outside = back.clicked() && back.interact_pointer_pos().is_some_and(|at| !Rect::from_min_size(origin, egui::vec2(size[0], size[1])).contains(at));
                self.hits = p.hits;
                self.places.extend(p.places);
                scrollers = p.scrollers;
                acts.append(&mut p.acts);
                focus = p.focus.or(focus);
                if outside || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    acts.push(Act::Input(*id, "close".into()));
                }
            });
        }
        self.styles = Some(styles);
        self.flow = Some((flow, height));
        self.panels = panels;

        if over_page && most > 0.0 {
            self.page_bar(ui, view, most);
        }
        if !blocked {
            self.wheel(ui, view, &scrollers, if over_page { most } else { 0.0 });
        }
        let wants = self.settle(ui, view, focus, acts, now, blocked);
        if self.seek {
            self.seek = false;
            if let Some(place) = self.at.target.and_then(|t| self.places.get(&t)) {
                let gap = self.at.target.map_or(0.0, |t| self.styles.as_ref().map_or(0.0, |s| s.nodes[t].scroll_margin));
                self.scroll = (self.scroll + place.top() - view.top() - gap).clamp(0.0, most);
                ctx.request_repaint();
            }
        }
        if let Some(id) = self.first.take() {
            ctx.memory_mut(|m| m.request_focus(paint::widget(self.serial, id)));
            ctx.request_repaint();
        }
        self.leave(&ctx, now);
        self.hint(ui, now);
        wants
    }

    /// Messages of success end by themselves. The pointer holds them.
    fn leave(&mut self, ctx: &egui::Context, now: f64) {
        let Some(styles) = &self.styles else { return };
        let Some((id, style)) = styles.nodes.iter().enumerate().find(|(id, s)| s.leave > 0.0 && s.show != Show::None && !self.dom.is_text(*id)) else {
            self.leaving = None;
            return;
        };
        let since = self.leaving.filter(|l| l.0 == id).map_or(now, |l| l.1);
        self.leaving = Some((id, since));
        let left = f64::from(style.leave) - (now - since);
        if left > 0.0 {
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(left));
        } else {
            self.dom.nodes[id].set("hidden", "");
            self.stale = true;
            ctx.request_repaint();
        }
    }

    fn page_bar(&mut self, ui: &mut egui::Ui, view: Rect, most: f32) {
        paint::bar(ui.painter(), view, self.scroll, most);
        let strip = Rect::from_min_max(pos2(view.right() - 11.0, view.top()), view.max);
        let response = ui.interact(strip, egui::Id::new(("bar", self.serial)), egui::Sense::drag());
        let Some(at) = response.interact_pointer_pos() else {
            self.grab = None;
            return;
        };
        let full = view.height();
        let thumb = (full * full / (full + most)).max(28.0);
        let top = view.top() + (full - thumb) * self.scroll / most;
        let grab = *self.grab.get_or_insert(if (top..top + thumb).contains(&at.y) { at.y - top } else { thumb / 2.0 });
        self.scroll = ((at.y - grab - view.top()) / (full - thumb).max(1.0) * most).clamp(0.0, most);
        ui.ctx().request_repaint();
    }

    fn wheel(&mut self, ui: &egui::Ui, view: Rect, inner: &[paint::Scroller], most: f32) {
        let (delta, at, keys) = ui.input(|i| (i.smooth_scroll_delta.y, i.pointer.hover_pos(), i.focused));
        let typing = ui.ctx().wants_keyboard_input();
        if delta != 0.0 {
            let over = at.and_then(|at| inner.iter().rev().find(|s| s.rect.contains(at)));
            if let Some(s) = over {
                let now = self.scrolls.entry(s.dom).or_insert(0.0);
                *now = (*now - delta).clamp(0.0, s.most);
            } else if at.is_some_and(|at| view.contains(at)) {
                self.scroll = (self.scroll - delta).clamp(0.0, most);
            }
            ui.ctx().request_repaint();
        }
        if keys && !typing && ui.memory(|m| m.focused().is_none()) {
            use egui::Key;
            let page = view.height() * 0.9;
            let step = ui.input(|i| {
                [(Key::PageDown, page), (Key::PageUp, -page), (Key::ArrowDown, 40.0), (Key::ArrowUp, -40.0), (Key::Home, -most), (Key::End, most), (Key::Space, page)]
                    .iter()
                    .filter(|(k, _)| i.key_pressed(*k))
                    .map(|k| k.1)
                    .sum::<f32>()
            });
            if step != 0.0 {
                self.scroll = (self.scroll + step).clamp(0.0, most);
                ui.ctx().request_repaint();
            }
        }
    }

    /// Follows the pointer and runs what was pressed.
    fn settle(&mut self, ui: &egui::Ui, view: Rect, focus: Option<Id>, acts: Vec<Act>, now: f64, blocked: bool) -> Vec<Want> {
        let ctx = ui.ctx();
        let at = ctx.input(|i| i.pointer.hover_pos()).filter(|_| !blocked);
        let top = at.and_then(|at| self.hits.iter().rev().find(|h| h.0.contains(at)).map(|h| h.1));
        let mut chain = Vec::new();
        let mut n = top.unwrap_or(0);
        while n != 0 {
            chain.push(n);
            n = self.dom.nodes[n].parent;
        }
        if let Some(styles) = &self.styles {
            if let Some(id) = top {
                ctx.set_cursor_icon(paint::cursor(styles, &self.dom, id));
            }
            chain.retain(|c| styles.hovers.binary_search(c).is_ok());
        }
        let (tab, press) = ctx.input(|i| (i.key_pressed(egui::Key::Tab), i.pointer.any_pressed()));
        let typing = focus.is_some_and(|f| matches!(self.dom.nodes[f].tag.as_str(), "input" | "select" | "textarea"));
        let visible = if tab || typing { true } else if press { false } else { self.at.visible };
        if self.rest.0 != top || press {
            self.rest = (top, now);
        }
        let mut wants = Vec::new();
        for act in acts {
            match act {
                Act::Press(id) => self.press(id, now, &mut wants),
                Act::Input(id, text) => self.input(id, text),
                Act::Enter(id) => {
                    if let Some(form) = self.dom.closest(id, |n| n.tag == "form") {
                        let first = self.dom.descendants(form).into_iter().find(|n| {
                            let n = &self.dom.nodes[*n];
                            n.tag == "button" && !matches!(n.attr("type"), Some("button")) && !n.has("popovertarget")
                        });
                        self.submit(form, first, now, &mut wants);
                    }
                }
                Act::Show(area) => {
                    let shift = if area.top() < view.top() { area.top() - view.top() - 20.0 } else { area.bottom() - view.bottom() + 20.0 };
                    self.scroll = (self.scroll + shift).max(0.0);
                }
            }
            ctx.request_repaint();
        }
        // An open date panel closes when something else is pressed.
        if press || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            for id in 0..self.dom.nodes.len() {
                let inside = press && top.is_some_and(|t| t == id || self.dom.closest(t, |n| std::ptr::eq(n, &self.dom.nodes[id])).is_some());
                if self.dom.nodes[id].class("date-pop") && self.dom.nodes[id].has("open") && !inside && at.is_some() {
                    self.dom.nodes[id].drop("open");
                    self.stale = true;
                }
            }
        }
        if chain != self.at.hover || focus != self.at.focus || visible != self.at.visible {
            self.refocus(Focus { hover: chain, focus, visible, target: self.at.target });
            ctx.request_repaint();
        }
        wants
    }

    // ---- What elements do -------------------------------------------------------

    fn choose(dom: &mut Dom, id: Id) {
        let name = dom.nodes[id].attr("name").map(str::to_owned);
        for n in &mut dom.nodes {
            if n.attr("type") == Some("radio") && n.attr("name") == name.as_deref() {
                n.drop("checked");
            }
        }
        dom.nodes[id].set("checked", "");
    }

    /// Choices which stay when the page is opened again.
    pub fn kept(&self) -> impl Iterator<Item = (String, String)> {
        self.dom.nodes.iter().filter(|n| n.has("data-keep") && n.has("checked")).filter_map(|n| Some((n.attr("name")?.to_owned(), n.attr("id")?.to_owned())))
    }

    fn press(&mut self, id: Id, now: f64, wants: &mut Vec<Want>) {
        self.bubble = None;
        let node = &self.dom.nodes[id];
        let get = |name: &str| node.attr(name).map(str::to_owned);
        match node.tag.as_str() {
            "label" => {
                let target = match get("for") {
                    Some(name) => self.dom.by_id(&name),
                    None => self.dom.find(id, |n| matches!(n.tag.as_str(), "input" | "select" | "textarea") && n.attr("type") != Some("hidden")),
                };
                if let Some(t) = target.filter(|t| matches!(self.dom.nodes[*t].attr("type"), Some("checkbox" | "radio"))) {
                    self.press(t, now, wants);
                }
            }
            "input" => match node.attr("type") {
                Some("radio") => {
                    Self::choose(&mut self.dom, id);
                    self.stale = true;
                }
                Some("checkbox") => {
                    if node.has("checked") {
                        self.dom.nodes[id].drop("checked");
                    } else {
                        self.dom.nodes[id].set("checked", "");
                    }
                    self.ticked(id);
                    self.changed(id, now, wants);
                }
                Some("file") => wants.push(Want::File(id)),
                _ => wants.push(Want::Days(id)),
            },
            "select" => wants.push(Want::Menu(id)),
            "summary" => {
                let whole = node.parent;
                if self.dom.nodes[whole].has("open") {
                    self.dom.nodes[whole].drop("open");
                } else {
                    self.dom.nodes[whole].set("open", "");
                }
                self.stale = true;
            }
            "a" => {
                let href = get("href").unwrap_or_default();
                let away = node.attr("target") == Some("_blank") || href.starts_with("http");
                if away {
                    wants.push(Want::Outside(href));
                } else if let Some(name) = href.strip_prefix('#') {
                    self.at.target = self.dom.by_id(name);
                    self.seek = true;
                    self.stale = true;
                } else {
                    wants.push(Want::Go(href));
                }
            }
            "button" => {
                if let Some(name) = get("popovertarget") {
                    if let Some(t) = self.dom.by_id(&name) {
                        let shown = self.dom.nodes[t].has("data-shown");
                        self.unshow();
                        if !shown && node_action(&self.dom, id) != Some("hide") {
                            self.dom.nodes[t].set("data-shown", "");
                        }
                        self.scrolls.remove(&t);
                        self.stale = true;
                    }
                } else if let Some(text) = get("data-copy") {
                    wants.push(Want::Copy(text));
                    self.mark(id, now);
                } else if self.dom.nodes[id].class("key-toggle") || self.dom.nodes[id].class("key-copy") {
                    self.key(id, wants);
                } else if self.dom.nodes[id].attr("type") != Some("button")
                    && let Some(form) = self.dom.closest(id, |n| n.tag == "form")
                {
                    self.submit(form, Some(id), now, wants);
                }
            }
            _ => {}
        }
    }

    fn unshow(&mut self) {
        for n in &mut self.dom.nodes {
            n.drop("data-shown");
        }
        self.stale = true;
    }

    fn input(&mut self, id: Id, text: String) {
        if self.dom.nodes[id].has("data-shown") {
            self.unshow();
            return;
        }
        self.bubble = None;
        self.dom.nodes[id].set("value", text);
        if self.dom.nodes[id].has("data-find") {
            let q = self.dom.nodes[id].attr("value").unwrap_or("").trim().to_lowercase();
            for r in self.picks() {
                if let Some(line) = self.dom.closest(r, |n| n.tag == "label") {
                    if self.dom.text(line).to_lowercase().contains(&q) {
                        self.dom.nodes[line].drop("hidden");
                    } else {
                        self.dom.nodes[line].set("hidden", "");
                    }
                }
            }
            self.tally();
            self.stale = true;
        }
    }

    /// A choice was made in a menu, a month sheet or the file list.
    pub fn picked(&mut self, id: Id, value: &str, now: f64) -> Vec<Want> {
        let mut wants = Vec::new();
        if self.dom.nodes[id].tag == "select" {
            for o in self.dom.descendants(id) {
                self.dom.nodes[o].drop("selected");
                let own = self.dom.nodes[o].attr("value").map_or_else(|| self.dom.text(o).trim().to_owned(), str::to_owned);
                if self.dom.nodes[o].tag == "option" && own == value {
                    self.dom.nodes[o].set("selected", "");
                }
            }
            self.changed(id, now, &mut wants);
        } else if self.dom.nodes[id].attr("type") == Some("file") {
            self.dom.nodes[id].set("data-file", value);
        } else {
            let time = self.dom.nodes[id].attr("value").and_then(|v| v.split_once('T')).map(|t| t.1.to_owned());
            let value = if self.dom.nodes[id].attr("type") == Some("date") { value.to_owned() } else { format!("{value}T{}", time.as_deref().unwrap_or("00:00")) };
            self.dom.nodes[id].set("value", value);
        }
        self.stale = true;
        wants
    }

    fn changed(&mut self, id: Id, now: f64, wants: &mut Vec<Want>) {
        self.stale = true;
        let form = self.dom.closest(id, |n| n.tag == "form").filter(|f| self.dom.nodes[*f].has("data-auto"));
        if let Some(form) = form.filter(|_| self.dom.closest(id, |n| n.has("data-manual")).is_none()) {
            self.submit(form, None, now, wants);
        }
    }

    fn picks(&self) -> Vec<Id> {
        (0..self.dom.nodes.len()).filter(|n| self.dom.nodes[*n].has("data-pick") && !self.dom.nodes[*n].has("disabled")).collect()
    }
    fn ticked(&mut self, id: Id) {
        if self.dom.nodes[id].has("data-all") {
            let on = self.dom.nodes[id].has("checked");
            for r in self.picks() {
                if self.dom.closest(r, |n| n.has("hidden")).is_none() {
                    if on { self.dom.nodes[r].set("checked", "") } else { self.dom.nodes[r].drop("checked") }
                }
            }
        }
        self.tally();
    }
    fn tally(&mut self) {
        let Some(all) = self.dom.find(0, |n| n.has("data-all")) else { return };
        let picks = self.picks();
        let mut n = 0;
        let mut visible = 0;
        let mut selected = 0;
        for p in picks {
            let checked = usize::from(self.dom.nodes[p].has("checked"));
            n += checked;
            if self.dom.closest(p, |node| node.has("hidden")).is_none() {
                visible += 1;
                selected += checked;
            }
        }
        let node = &mut self.dom.nodes[all];
        node.drop("checked");
        node.drop("data-some");
        node.drop("disabled");
        if visible == 0 {
            node.set("disabled", "");
        } else if selected > 0 {
            node.set(if selected == visible { "checked" } else { "data-some" }, "");
        }
        if let Some(c) = self.dom.find(0, |n| n.has("data-count")) {
            self.dom.set_text(c, n.to_string());
        }
    }

    fn submit(&mut self, form: Id, by: Option<Id>, now: f64, wants: &mut Vec<Want>) {
        let mut fields = Vec::new();
        let mut file = None;
        for id in self.dom.descendants(form) {
            let node = &self.dom.nodes[id];
            let field = matches!(node.tag.as_str(), "input" | "select" | "textarea");
            if !field || node.has("disabled") {
                continue;
            }
            let kind = node.attr("type").unwrap_or("text");
            let value = match node.tag.as_str() {
                "select" => form::options(&self.dom, id).into_iter().find(|o| o.2).map_or_else(String::new, |o| o.0),
                _ => node.attr("value").unwrap_or("").to_owned(),
            };
            if by.is_some()
                && let Some(why) = refuse(node, kind, &value)
            {
                self.bubble = Some((id, why, now + 5.0));
                // The input may be inside a part which is closed.
                return;
            }
            let Some(name) = node.attr("name").filter(|n| !n.is_empty()) else { continue };
            match kind {
                "checkbox" | "radio" if !node.has("checked") => {}
                "checkbox" | "radio" => fields.push((name.to_owned(), node.attr("value").unwrap_or("on").to_owned())),
                "file" => file = node.attr("data-file").map(|f| (name.to_owned(), f.to_owned())),
                _ => fields.push((name.to_owned(), value)),
            }
        }
        if let Some(b) = by.map(|b| &self.dom.nodes[b])
            && let Some(name) = b.attr("name")
        {
            fields.push((name.to_owned(), b.attr("value").unwrap_or("").to_owned()));
        }
        let node = &self.dom.nodes[form];
        let url = node.attr("action").unwrap_or(&self.url).to_owned();
        if node.attr("method").is_some_and(|m| m.eq_ignore_ascii_case("post")) {
            wants.push(Want::Send { url, fields, file });
        } else {
            let (path, hash) = url.split_once('#').map_or((url.as_str(), None), |(p, h)| (p, Some(h)));
            let path = path.split('?').next().unwrap_or(path);
            let mut next = format!("{path}?{}", window::query(&fields));
            if let Some(h) = hash {
                next = format!("{next}#{h}");
            }
            wants.push(Want::Go(next));
        }
    }

    // ---- Copy buttons and keys ----------------------------------------------------

    fn mark(&mut self, id: Id, now: f64) {
        let class = self.dom.nodes[id].attr("class").unwrap_or("").replace(" copied", "");
        self.dom.nodes[id].set("class", format!("{class} copied"));
        self.timers.retain(|t| t.1 != id);
        self.timers.push((now + 1.8, id, Timer::Copied));
        self.stale = true;
    }

    fn key(&mut self, button: Id, wants: &mut Vec<Want>) {
        let Some(field) = self.dom.closest(button, |n| n.class("key-field")) else { return };
        let shown = self.dom.find(field, |n| n.attr("aria-pressed") == Some("true")).is_some();
        let show = self.dom.nodes[button].class("key-toggle");
        self.conceal();
        if show && shown {
            return;
        }
        if let Some(client) = self.dom.nodes[field].attr("data-client").map(str::to_owned) {
            self.dom.nodes[field].set("aria-busy", "true");
            wants.push(Want::Key { field, client, show });
        }
    }

    fn conceal(&mut self) {
        for id in 0..self.dom.nodes.len() {
            if !self.dom.nodes[id].class("key-field") {
                continue;
            }
            self.dom.nodes[id].drop("aria-busy");
            for c in self.dom.descendants(id) {
                let node = &mut self.dom.nodes[c];
                if let Some(mask) = node.attr("data-mask").map(str::to_owned) {
                    node.drop("tabindex");
                    node.drop("data-mask");
                    self.dom.set_text(c, mask);
                } else if node.has("aria-pressed") {
                    node.set("aria-pressed", "false");
                } else if node.class("copied") {
                    let class = node.attr("class").unwrap_or("").replace(" copied", "");
                    node.set("class", class);
                    if let Some(s) = self.dom.find(c, |n| n.tag == "span") {
                        self.dom.set_text(s, "复制");
                    }
                }
            }
        }
        for id in 0..self.dom.nodes.len() {
            if self.dom.nodes[id].class("key-result") {
                self.dom.nodes[id].children.clear();
            }
        }
        self.timers.retain(|t| t.2 != Timer::Key);
        self.stale = true;
    }

    /// The value of a key arrived. Returns the text to copy.
    pub fn key_value(&mut self, field: Id, show: bool, value: Result<String, &str>, now: f64) -> Option<String> {
        self.conceal();
        let mut copy = None;
        match value {
            Ok(value) if show => {
                if let Some(code) = self.dom.find(field, |n| n.tag == "code") {
                    let mask = self.dom.text(code);
                    self.dom.nodes[code].set("data-mask", mask);
                    self.dom.nodes[code].set("tabindex", "0");
                    self.dom.set_text(code, value);
                }
                if let Some(t) = self.dom.find(field, |n| n.has("aria-pressed")) {
                    self.dom.nodes[t].set("aria-pressed", "true");
                }
                self.timers.push((now + 20.0, field, Timer::Key));
            }
            Ok(value) => {
                if let Some(b) = self.dom.find(field, |n| n.class("key-copy")) {
                    let class = self.dom.nodes[b].attr("class").unwrap_or("").to_owned();
                    self.dom.nodes[b].set("class", format!("{class} copied"));
                    if let Some(s) = self.dom.find(b, |n| n.tag == "span") {
                        self.dom.set_text(s, "已复制");
                    }
                }
                self.timers.push((now + 2.2, field, Timer::Key));
                copy = Some(value);
            }
            Err(why) => {
                let after = self.dom.nodes[self.dom.nodes[field].parent].children.iter().copied().find(|n| self.dom.nodes[*n].class("key-result"));
                if let Some(r) = after {
                    self.dom.set_text(r, why);
                }
            }
        }
        copy
    }

    fn expire(&mut self, now: f64) {
        let done: Vec<_> = self.timers.iter().filter(|t| t.0 <= now).copied().collect();
        self.timers.retain(|t| t.0 > now);
        for (_, id, kind) in done {
            if kind == Timer::Key {
                self.conceal();
            } else {
                let class = self.dom.nodes[id].attr("class").unwrap_or("").replace(" copied", "");
                self.dom.nodes[id].set("class", class);
                self.stale = true;
            }
        }
        if self.bubble.as_ref().is_some_and(|b| b.2 <= now) {
            self.bubble = None;
        }
    }

    // ---- Small texts above the page ---------------------------------------------------

    fn hint(&mut self, ui: &egui::Ui, now: f64) {
        let ctx = ui.ctx();
        if let Some(next) = self.timers.iter().map(|t| t.0).chain(self.bubble.as_ref().map(|b| b.2)).reduce(f64::min) {
            ctx.request_repaint_after(std::time::Duration::from_secs_f64((next - now).max(0.05)));
        }
        let (text, at) = if let Some((id, why, _)) = &self.bubble {
            let Some(place) = self.places.get(id) else { return };
            (why.clone(), place.left_bottom() + egui::vec2(8.0, 6.0))
        } else {
            let Some(top) = self.rest.0 else { return };
            let Some(owner) = self.dom.closest(top, |n| n.attr("title").is_some_and(|t| !t.is_empty())) else { return };
            let wait = 0.6 - (now - self.rest.1);
            if wait > 0.0 {
                ctx.request_repaint_after(std::time::Duration::from_secs_f64(wait));
                return;
            }
            let Some(at) = ctx.input(|i| i.pointer.hover_pos()) else { return };
            (self.dom.nodes[owner].attr("title").unwrap_or("").to_owned(), at + egui::vec2(10.0, 18.0))
        };
        egui::Area::new(egui::Id::new("page_hint")).order(egui::Order::Tooltip).fixed_pos(at).interactable(false).constrain(true).show(ctx, |ui| {
            egui::Frame::new()
                .fill(egui::Color32::WHITE)
                .stroke(egui::Stroke::new(1.0, egui::Color32::from_gray(0xb0)))
                .corner_radius(3)
                .inner_margin(egui::Margin::symmetric(7, 4))
                .show(ui, |ui| {
                    ui.set_max_width(420.0);
                    ui.label(egui::RichText::new(text).size(12.5).color(egui::Color32::from_gray(0x30)));
                });
        });
    }

    pub fn place(&self, id: Id) -> Option<Rect> {
        self.places.get(&id).copied()
    }
    pub fn rows(&self, id: Id) -> Rows {
        form::options(&self.dom, id)
    }
    pub fn value(&self, id: Id) -> &str {
        self.dom.nodes[id].attr("value").unwrap_or("")
    }
    /// The file input which takes a dropped package.
    pub fn changing(&self) -> bool {
        self.dom.find(0, |n| n.has("data-again")).is_some()
    }
    pub fn file_input(&self) -> Option<Id> {
        self.dom.find(0, |n| n.attr("type") == Some("file"))
    }
}

fn node_action(dom: &Dom, id: Id) -> Option<&str> {
    dom.nodes[id].attr("popovertargetaction")
}

/// The browser's own check before a form is sent.
fn refuse(node: &dom::Node, kind: &str, value: &str) -> Option<String> {
    let empty = match kind {
        "checkbox" => !node.has("checked"),
        "file" => !node.has("data-file"),
        "hidden" => return None,
        _ => value.is_empty(),
    };
    if empty {
        return node.has("required").then(|| {
            match (node.tag.as_str(), kind) {
                (_, "checkbox") => "如果要继续，请选中此框。",
                (_, "file") => "请选择一个文件。",
                ("select", _) => "请在列表中选择一项。",
                _ => "请填写此字段。",
            }
            .to_owned()
        });
    }
    let bound = |name: &str| node.attr(name).filter(|b| !b.is_empty());
    match kind {
        "number" => {
            let Ok(v) = value.parse::<f64>() else { return Some("请输入一个数字。".into()) };
            let limit = |name| bound(name).and_then(|b| b.parse::<f64>().ok());
            if let Some(min) = limit("min").filter(|m| v < *m) {
                return Some(format!("值必须大于或等于 {min}。"));
            }
            if let Some(max) = limit("max").filter(|m| v > *m) {
                return Some(format!("值必须小于或等于 {max}。"));
            }
        }
        "date" | "datetime-local" => {
            let digits = value.bytes().filter(u8::is_ascii_digit).count();
            if digits != if kind == "date" { 8 } else { 12 } {
                return Some("请输入有效的日期。".into());
            }
            if let Some(min) = bound("min").filter(|m| value < *m) {
                return Some(format!("值必须是 {min} 或更晚的日期。"));
            }
            if let Some(max) = bound("max").filter(|m| value > *m) {
                return Some(format!("值必须是 {max} 或更早的日期。"));
            }
        }
        "url" if !(value.starts_with("http://") || value.starts_with("https://")) => return Some("请输入网址。".into()),
        _ => {}
    }
    let least = bound("minlength").and_then(|m| m.parse::<usize>().ok());
    if let Some(least) = least.filter(|l| value.chars().count() < *l) {
        return Some(format!("请至少输入 {least} 个字符。"));
    }
    None
}
