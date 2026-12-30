//! Computed styles. Every property the management pages use is understood
//! here. The check at the end fails when the style sheet starts using more.
use super::css::{Bound, Focus, Pseudo, Sheet, split};
use super::dom::{Dom, Id};
use egui::Color32;
use std::{collections::HashMap, rc::Rc};
use taffy::{
    AlignContent, AlignItems, Dimension, Display as Boxes, FlexDirection, FlexWrap, GridPlacement,
    GridTemplateComponent, LengthPercentage, LengthPercentageAuto, Line, MaxTrackSizingFunction, MinTrackSizingFunction, Overflow, Position, Rect, RepetitionCount,
    TrackSizingFunction,
    prelude::{FromFr, FromLength, FromPercent, TaffyAuto, TaffyGridLine, TaffyGridSpan, TaffyMaxContent, TaffyMinContent},
};

/// One root em, the size set on the page itself.
pub const REM: f32 = 14.0;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Len {
    Auto,
    Fit,
    /// Share of the container plus pixels, limited to `most`.
    Of { part: f32, px: f32, most: f32 },
}
/// Browsers count in 64ths of a pixel. Sums of such lengths are exact, so a
/// row never breaks because of a rounding error.
pub fn grid(px: f32) -> f32 {
    (px * 64.0).trunc() / 64.0
}

impl Len {
    pub const ZERO: Self = Self::px(0.0);
    pub const fn px(px: f32) -> Self {
        Self::Of { part: 0.0, px, most: f32::INFINITY }
    }
    pub fn fixed(self) -> f32 {
        if let Self::Of { px, .. } = self { px } else { 0.0 }
    }
    fn plain(self) -> LengthPercentage {
        match self {
            Self::Of { part, px, .. } if part != 0.0 && px == 0.0 => LengthPercentage::from_percent(part),
            other => LengthPercentage::from_length(grid(other.fixed())),
        }
    }
    pub fn auto(self) -> LengthPercentageAuto {
        match self {
            Self::Of { part, px, .. } if part != 0.0 && px == 0.0 => LengthPercentageAuto::from_percent(part),
            Self::Of { px, .. } => LengthPercentageAuto::from_length(grid(px)),
            _ => LengthPercentageAuto::AUTO,
        }
    }
    pub fn size(self) -> Dimension {
        match self {
            Self::Auto => Dimension::AUTO,
            Self::Fit => Dimension::fit_content(),
            Self::Of { part, px, .. } if part != 0.0 && px == 0.0 => Dimension::from_percent(part),
            Self::Of { px, .. } => Dimension::from_length(grid(px)),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Show {
    None,
    Contents,
    Block,
    Flex,
    Grid,
    Table,
    Rows,
    Row,
    Cell,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Place {
    Flow,
    Relative,
    Absolute,
    Fixed,
    Sticky,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Side {
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Shadow {
    pub at: [f32; 2],
    pub blur: f32,
    pub spread: f32,
    pub color: Color32,
    pub inset: bool,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Style {
    // Inherited.
    pub color: Color32,
    pub size: f32,
    pub weight: f32,
    pub mono: bool,
    /// Multiple of the size, or pixels when negative.
    pub line: f32,
    pub spacing: f32,
    pub align: Side,
    pub nowrap: bool,
    pub keep_breaks: bool,
    pub anywhere: bool,
    pub pointer: Option<bool>,
    pub inert: bool,
    pub underline: bool,
    pub strike: bool,
    pub fill: String,
    pub stroke: String,
    pub stroke_width: f32,
    // Boxes.
    pub show: Show,
    pub inline: bool,
    pub place: Place,
    pub layer: i32,
    pub order: i32,
    pub inset: [Len; 4],
    pub width: Len,
    pub height: Len,
    pub min: [Len; 2],
    pub max: [Len; 2],
    pub margin: [Len; 4],
    pub padding: [Len; 4],
    pub border: [f32; 4],
    pub lines: [Color32; 4],
    pub radius: [f32; 4],
    pub gap: [f32; 2],
    pub grow: f32,
    pub shrink: f32,
    pub basis: Len,
    pub column: bool,
    pub wrap: bool,
    pub items: Option<AlignItems>,
    pub items_x: Option<AlignItems>,
    pub this: Option<AlignItems>,
    pub this_x: Option<AlignItems>,
    pub pack: Option<AlignContent>,
    pub pack_y: Option<AlignContent>,
    pub columns: String,
    pub rows: String,
    /// The window, which some tracks refer to.
    pub view: [f32; 2],
    pub at_column: String,
    pub at_row: String,
    pub clip: bool,
    pub scroll: [bool; 2],
    pub ellipsis: bool,
    /// An inline box which is laid out as one piece.
    pub atomic: bool,
    /// The content does not widen the box.
    pub contained: bool,
    pub container: bool,
    pub raise: f32,
    pub scroll_margin: f32,
    // Paint.
    pub back: Color32,
    /// Gradients, drawn as a picture.
    pub image: String,
    /// Seconds until the element goes away by itself.
    pub leave: f32,
    /// A one pixel guide through the middle.
    pub guide: Option<Color32>,
    pub shadows: Vec<Shadow>,
    pub outline: Option<(f32, Color32)>,
    pub outline_gap: f32,
    pub turn: f32,
    pub shift: [f32; 2],
    pub opacity: f32,
    pub content: Option<String>,
    pub upper: bool,
}

impl Default for Style {
    fn default() -> Self {
        let zero = [Len::ZERO; 4];
        Self {
            color: Color32::BLACK,
            size: REM,
            weight: 400.0,
            mono: false,
            line: 1.5,
            spacing: 0.0,
            align: Side::Left,
            nowrap: false,
            keep_breaks: false,
            anywhere: false,
            pointer: None,
            inert: false,
            underline: false,
            strike: false,
            fill: String::new(),
            stroke: String::new(),
            stroke_width: 0.0,
            show: Show::Block,
            inline: true,
            place: Place::Flow,
            layer: 0,
            order: 0,
            inset: [Len::Auto; 4],
            width: Len::Auto,
            height: Len::Auto,
            min: [Len::Auto; 2],
            max: [Len::Auto; 2],
            margin: zero,
            padding: zero,
            border: [0.0; 4],
            lines: [Color32::TRANSPARENT; 4],
            radius: [0.0; 4],
            gap: [0.0; 2],
            grow: 0.0,
            shrink: 1.0,
            basis: Len::Auto,
            column: false,
            wrap: false,
            items: None,
            items_x: None,
            this: None,
            this_x: None,
            pack: None,
            pack_y: None,
            columns: String::new(),
            rows: String::new(),
            view: [0.0; 2],
            at_column: String::new(),
            at_row: String::new(),
            clip: false,
            scroll: [false; 2],
            ellipsis: false,
            atomic: false,
            contained: false,
            container: false,
            raise: 0.0,
            scroll_margin: 0.0,
            back: Color32::TRANSPARENT,
            image: String::new(),
            leave: 0.0,
            guide: None,
            shadows: Vec::new(),
            outline: None,
            outline_gap: 0.0,
            turn: 0.0,
            shift: [0.0; 2],
            opacity: 1.0,
            content: None,
            upper: false,
        }
    }
}

impl Style {
    pub fn bold(&self) -> bool {
        self.weight >= 540.0
    }
    /// Colours alone never move a box.
    pub fn same_layout(&self, other: &Self) -> bool {
        fn plain(s: &Style) -> Style {
            Style {
                color: Color32::BLACK,
                back: Color32::BLACK,
                image: String::new(),
                leave: 0.0,
                lines: [Color32::BLACK; 4],
                shadows: Vec::new(),
                outline: None,
                outline_gap: 0.0,
                guide: None,
                underline: false,
                strike: false,
                opacity: 1.0,
                pointer: None,
                fill: String::new(),
                stroke: String::new(),
                stroke_width: 0.0,
                turn: 0.0,
                shift: [0.0; 2],
                ..s.clone()
            }
        }
        self == other || plain(self) == plain(other)
    }
    fn child(&self) -> Self {
        Self {
            color: self.color,
            size: self.size,
            weight: self.weight,
            mono: self.mono,
            line: self.line,
            spacing: self.spacing,
            align: self.align,
            nowrap: self.nowrap,
            keep_breaks: self.keep_breaks,
            anywhere: self.anywhere,
            pointer: self.pointer,
            inert: self.inert,
            underline: self.underline,
            strike: self.strike,
            fill: self.fill.clone(),
            stroke: self.stroke.clone(),
            stroke_width: self.stroke_width,
            opacity: self.opacity,
            ..Self::default()
        }
    }
    /// Text and boxes which belong to a node without being an element.
    pub fn anonymous(&self) -> Self {
        Self { inline: false, ..self.child() }
    }
    pub fn line_height(&self) -> f32 {
        if self.line < 0.0 { -self.line } else { self.line * self.size }
    }

    pub fn taffy(&self) -> taffy::Style {
        let rect = |v: &[Len; 4]| Rect { top: v[0].auto(), right: v[1].auto(), bottom: v[2].auto(), left: v[3].auto() };
        let pad = |v: &[Len; 4]| Rect { top: v[0].plain(), right: v[1].plain(), bottom: v[2].plain(), left: v[3].plain() };
        let mut margin = self.margin;
        let mut inset = self.inset;
        // "All of the container and four pixels more" is a share and a margin.
        for (side, m) in inset.iter_mut().zip(&mut margin) {
            if let Len::Of { part, px, most } = *side
                && part != 0.0
                && px != 0.0
            {
                *side = Len::Of { part, px: 0.0, most };
                *m = Len::px(m.fixed() + px);
            }
        }
        let over = matches!(self.place, Place::Absolute | Place::Fixed);
        let limit = |own: Len, size: Len| match (own, size) {
            // A panel may be wider than the button it hangs on.
            (Len::Of { part, .. }, _) if over && part != 0.0 => Len::Auto,
            (Len::Auto, Len::Of { most, .. }) if most.is_finite() => Len::px(most),
            (Len::Of { part, .. }, Len::Of { most, .. }) if part != 0.0 && most.is_finite() => Len::px(most),
            (own, _) => own,
        };
        // Clipping does not hide the size of the content from the box around,
        // but it lets the box itself become smaller.
        let flow = if self.clip { Overflow::Clip } else { Overflow::Visible };
        let least = |own: Len| if own == Len::Auto && self.clip { Len::ZERO } else { own };
        let free = over && self.width == Len::Auto && (self.inset[1] == Len::Auto || self.inset[3] == Len::Auto);
        taffy::Style {
            display: match self.show {
                Show::None => Boxes::None,
                Show::Flex => Boxes::Flex,
                Show::Grid | Show::Table => Boxes::Grid,
                // The content of a cell stays in its middle.
                Show::Cell => Boxes::Flex,
                _ => Boxes::Block,
            },
            position: match self.place {
                Place::Absolute | Place::Fixed => Position::Absolute,
                _ => Position::Relative,
            },
            overflow: taffy::Point {
                x: flow,
                y: flow,
            },
            inset: if matches!(self.place, Place::Absolute | Place::Fixed) { rect(&inset) } else { Rect { left: LengthPercentageAuto::AUTO, right: LengthPercentageAuto::AUTO, top: LengthPercentageAuto::AUTO, bottom: LengthPercentageAuto::AUTO } },
            size: taffy::Size { width: if free { Dimension::max_content() } else { self.width.size() }, height: self.height.size() },
            min_size: taffy::Size { width: least(self.min[0]).auto(), height: least(self.min[1]).auto() },
            max_size: taffy::Size { width: limit(self.max[0], self.width).auto(), height: limit(self.max[1], self.height).auto() },
            margin: rect(&margin),
            padding: pad(&self.padding),
            border: Rect {
                top: LengthPercentage::from_length(self.border[0]),
                right: LengthPercentage::from_length(self.border[1]),
                bottom: LengthPercentage::from_length(self.border[2]),
                left: LengthPercentage::from_length(self.border[3]),
            },
            align_items: self.items.unwrap_or(AlignItems::NORMAL),
            align_self: self.this,
            justify_items: self.items_x.unwrap_or(AlignItems::NORMAL),
            justify_self: self.this_x,
            justify_content: if self.show == Show::Cell { AlignContent::CENTER } else { self.pack.unwrap_or(AlignContent::NORMAL) },
            align_content: self.pack_y.unwrap_or(AlignContent::NORMAL),
            gap: taffy::Size { width: LengthPercentage::from_length(grid(self.gap[1])), height: LengthPercentage::from_length(grid(self.gap[0])) },
            flex_direction: if self.column || self.show == Show::Cell { FlexDirection::Column } else { FlexDirection::Row },
            flex_wrap: if self.wrap { FlexWrap::Wrap } else { FlexWrap::NoWrap },
            flex_basis: self.basis.size(),
            flex_grow: self.grow,
            flex_shrink: self.shrink,
            grid_template_columns: tracks(&self.columns, self.view),
            grid_template_rows: tracks(&self.rows, self.view),
            grid_column: span(&self.at_column),
            grid_row: span(&self.at_row),
            ..Default::default()
        }
    }
}

fn track(text: &str, view: [f32; 2]) -> TrackSizingFunction {
    let min = |t: &str| match t {
        "auto" => MinTrackSizingFunction::AUTO,
        "min-content" => MinTrackSizingFunction::MIN_CONTENT,
        "max-content" => MinTrackSizingFunction::MAX_CONTENT,
        t => MinTrackSizingFunction::from_length(grid(length(t, REM, view).fixed())),
    };
    let max = |t: &str| match t {
        "auto" => MaxTrackSizingFunction::AUTO,
        "min-content" => MaxTrackSizingFunction::MIN_CONTENT,
        "max-content" => MaxTrackSizingFunction::MAX_CONTENT,
        t => match (t.strip_suffix("fr"), t.strip_suffix('%')) {
            (Some(n), _) => MaxTrackSizingFunction::from_fr(n.parse::<f32>().unwrap_or(1.0)),
            (_, Some(n)) => MaxTrackSizingFunction::from_percent(n.parse::<f32>().unwrap_or(0.0) / 100.0),
            _ => MaxTrackSizingFunction::from_length(grid(length(t, REM, view).fixed())),
        },
    };
    if let Some(body) = text.strip_prefix("minmax(") {
        let parts = split(&body[..body.len() - 1], |c| c == ',');
        return TrackSizingFunction { min: min(parts[0]), max: max(parts[1]) };
    }
    if text.ends_with("fr") {
        return TrackSizingFunction { min: MinTrackSizingFunction::AUTO, max: max(text) };
    }
    if let Some(n) = text.strip_suffix('%') {
        let part = n.parse::<f32>().unwrap_or(0.0) / 100.0;
        return TrackSizingFunction { min: MinTrackSizingFunction::from_percent(part), max: MaxTrackSizingFunction::from_percent(part) };
    }
    TrackSizingFunction { min: min(text), max: max(text) }
}

fn tracks(text: &str, view: [f32; 2]) -> Vec<GridTemplateComponent<String>> {
    let mut list = Vec::new();
    for part in split(text, char::is_whitespace) {
        let Some(body) = part.strip_prefix("repeat(") else {
            list.push(GridTemplateComponent::Single(track(part, view)));
            continue;
        };
        let (count, inner) = body[..body.len() - 1].split_once(',').unwrap_or(("1", "auto"));
        let inner: Vec<_> = split(inner, char::is_whitespace).into_iter().map(|t| track(t, view)).collect();
        match count.trim() {
            "auto-fill" => list.push(taffy::prelude::repeat(RepetitionCount::AutoFill, inner)),
            "auto-fit" => list.push(taffy::prelude::repeat(RepetitionCount::AutoFit, inner)),
            n => {
                for _ in 0..n.parse().unwrap_or(1) {
                    list.extend(inner.iter().map(|t| GridTemplateComponent::Single(*t)));
                }
            }
        }
    }
    list
}

fn span(text: &str) -> Line<GridPlacement<String>> {
    let one = |t: &str| -> GridPlacement<String> {
        match t.trim() {
            "" | "auto" => GridPlacement::AUTO,
            t => match t.strip_prefix("span ") {
                Some(n) => GridPlacement::from_span(n.trim().parse().unwrap_or(1)),
                None => GridPlacement::from_line_index(t.parse().unwrap_or(1)),
            },
        }
    };
    let (start, end) = text.split_once('/').unwrap_or((text, ""));
    Line { start: one(start), end: one(end) }
}

/// Pixels per unit, `view` is the size of the window.
fn unit(number: f32, name: &str, em: f32, view: [f32; 2]) -> Option<Len> {
    Some(Len::px(match name {
        "" | "px" => number,
        "rem" => number * REM,
        "em" => number * em,
        "ch" => number * em * 0.56,
        "vw" => number * view[0] / 100.0,
        "vh" | "svh" | "dvh" => number * view[1] / 100.0,
        "%" => return Some(Len::Of { part: number / 100.0, px: 0.0, most: f32::INFINITY }),
        _ => return None,
    }))
}

pub fn length(text: &str, em: f32, view: [f32; 2]) -> Len {
    let text = text.trim();
    let nested = |name: &str| text.strip_prefix(name).and_then(|t| t.strip_suffix(')'));
    let list = |body: &str| split(body, |c| c == ',').into_iter().map(|p| sum(p, em, view)).collect::<Vec<_>>();
    if let Some(body) = nested("calc(") {
        return sum(body, em, view);
    }
    if let Some(body) = nested("clamp(") {
        let v = list(body);
        return Len::px(v[1].fixed().min(v[2].fixed()).max(v[0].fixed()));
    }
    if let Some(body) = nested("min(") {
        let parts = list(body);
        let most = parts.iter().filter(|p| matches!(p, Len::Of { part, .. } if *part == 0.0)).map(|p| p.fixed()).fold(f32::INFINITY, f32::min);
        return match parts.iter().find(|p| matches!(p, Len::Of { part, .. } if *part != 0.0)) {
            Some(Len::Of { part, px, .. }) => Len::Of { part: *part, px: *px, most },
            _ => Len::px(most),
        };
    }
    if let Some(body) = nested("max(") {
        return Len::px(list(body).iter().map(|p| p.fixed()).fold(0.0, f32::max));
    }
    match text {
        "auto" | "none" | "content" => return Len::Auto,
        "fit-content" => return Len::Fit,
        _ => {}
    }
    let end = text.find(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | '-' | '+'))).unwrap_or(text.len());
    let number = text[..end].parse::<f32>();
    number.ok().and_then(|n| unit(n, &text[end..], em, view)).unwrap_or(Len::Auto)
}

/// Terms of `calc`, with products by a plain number.
fn sum(text: &str, em: f32, view: [f32; 2]) -> Len {
    let (mut part, mut px, mut sign) = (0.0, 0.0, 1.0);
    for term in split(text, char::is_whitespace) {
        match term {
            "+" => sign = 1.0,
            "-" => sign = -1.0,
            _ => {
                let factors = split(term, |c| c == '*');
                let times: f32 = factors[1..].iter().filter_map(|f| f.parse::<f32>().ok()).product();
                if let Len::Of { part: p, px: x, .. } = length(factors[0], em, view) {
                    part += p * sign * times;
                    px += x * sign * times;
                }
            }
        }
    }
    Len::Of { part, px, most: f32::INFINITY }
}

pub fn color(text: &str) -> Option<Color32> {
    let text = text.trim();
    match text {
        "white" => return Some(Color32::WHITE),
        "black" => return Some(Color32::BLACK),
        "transparent" | "none" => return Some(Color32::TRANSPARENT),
        _ => {}
    }
    if let Some(hex) = text.strip_prefix('#') {
        let wide: String = if hex.len() < 5 { hex.chars().flat_map(|c| [c, c]).collect() } else { hex.into() };
        let v = u32::from_str_radix(&wide, 16).ok()?;
        let v = if wide.len() == 6 { v << 8 | 0xff } else { v };
        let [r, g, b, a] = v.to_be_bytes();
        return Some(Color32::from_rgba_unmultiplied(r, g, b, a));
    }
    let body = text.strip_prefix("rgba(").or_else(|| text.strip_prefix("rgb("))?.strip_suffix(')')?;
    let parts: Vec<f32> = body
        .split([',', ' ', '/'])
        .filter(|p| !p.is_empty())
        .map(|p| match p.strip_suffix('%') {
            Some(n) => n.parse::<f32>().map(|n| n / 100.0),
            None => p.parse::<f32>(),
        })
        .collect::<Result<_, _>>()
        .ok()?;
    let a = parts.get(3).copied().unwrap_or(1.0);
    Some(Color32::from_rgba_unmultiplied(*parts.first()? as u8, *parts.get(1)? as u8, *parts.get(2)? as u8, (a * 255.0).round() as u8))
}

/// Everything outside the page which a style depends on.
pub struct Scene<'a> {
    pub sheet: &'a Sheet,
    pub dom: &'a Dom,
    pub at: &'a Focus,
    pub view: [f32; 2],
    /// Inner widths of containers, from the last layout.
    pub widths: &'a HashMap<Id, f32>,
}

pub struct Styles {
    pub nodes: Vec<Rc<Style>>,
    pub extra: HashMap<(Id, Pseudo), Rc<Style>>,
    /// Nodes which look different under the pointer.
    pub hovers: Vec<Id>,
}

impl std::hash::Hash for Pseudo {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (*self as u8).hash(state);
    }
}

type Vars = HashMap<String, String>;

fn resolve(value: &str, vars: &Vars) -> String {
    let mut text = value.to_owned();
    while let Some(at) = text.find("var(") {
        let end = text[at..].find(')').map_or(text.len(), |e| at + e);
        let name = text[at + 4..end].trim().to_owned();
        let with = vars.get(&name).cloned().unwrap_or_default();
        text.replace_range(at..(end + 1).min(text.len()), &with);
    }
    text
}

impl Styles {
    pub fn compute(scene: &Scene) -> Self {
        let Scene { sheet, dom, at, view, widths } = *scene;
        let holds = |list: &[Bound]| list.iter().all(|b| b.holds(view[0], view[1]));
        let live: Vec<bool> = sheet.rules.iter().map(|r| holds(&r.media)).collect();
        let mut vars = Vars::new();
        if let Some(html) = dom.find(0, |n| n.tag == "html") {
            for i in sheet.candidates(dom, html) {
                let rule = &sheet.rules[i];
                if live[i] && rule.select.matches(dom, html, at) {
                    for d in rule.decls.iter().filter(|d| d.name.starts_with("--")) {
                        vars.insert(d.name.clone(), d.value.clone());
                    }
                }
            }
        }
        let ready: Vec<Vec<(String, bool)>> = sheet
            .rules
            .iter()
            .zip(&live)
            .map(|(r, on)| if *on { r.decls.iter().map(|d| (resolve(&d.value, &vars), d.important)).collect() } else { Vec::new() })
            .collect();
        let none = Rc::new(Style::default());
        let mut out = Self { nodes: vec![none.clone(); dom.nodes.len()], extra: HashMap::new(), hovers: Vec::new() };
        // Equal rules below the same parent style give the same style.
        type Key = (usize, Vec<u32>, String);
        let mut known: HashMap<Key, Rc<Style>> = HashMap::new();
        let mut boxes: HashMap<Id, f32> = HashMap::new();
        // Parents come first in the tree.
        for id in 1..dom.nodes.len() {
            let node = &dom.nodes[id];
            let parent = out.nodes[node.parent].clone();
            let around = boxes.get(&node.parent).copied().unwrap_or(view[0]);
            if dom.is_text(id) {
                out.nodes[id] = parent;
                continue;
            }
            if parent.show == Show::None {
                out.nodes[id] = parent;
                continue;
            }
            let mut found: Vec<(u32, usize, Option<Pseudo>)> = Vec::new();
            let mut hovers = false;
            for i in sheet.candidates(dom, id) {
                let rule = &sheet.rules[i];
                if !live[i] || !rule.container.iter().all(|b| b.holds(around, 0.0)) {
                    continue;
                }
                hovers |= rule.select.hovers();
                if rule.select.matches(dom, id, at) {
                    found.push((rule.select.weight, i, rule.select.pseudo));
                }
            }
            if hovers {
                out.hovers.push(id);
            }
            found.sort_by_key(|f| (f.0, f.1));
            let own: Vec<_> = found.iter().filter(|f| f.2.is_none()).map(|f| f.1).collect();
            let native = ["hidden", "popover", "data-shown", "open", "type", "width", "height", "fill", "stroke", "stroke-width"]
                .iter()
                .filter_map(|n| node.attr(n).map(|v| format!("{n}={v};")))
                .fold(node.tag.clone(), |a, b| a + &b);
            // A closed part hides everything but its heading.
            let shut = dom.nodes[node.parent].tag == "details" && !dom.nodes[node.parent].has("open") && node.tag != "summary";
            let key = (Rc::as_ptr(&parent) as usize, own.iter().map(|i| *i as u32).collect(), format!("{native}{shut}"));
            let style = known
                .entry(key)
                .or_insert_with(|| {
                    let mut style = parent.child();
                    defaults(&mut style, dom, id);
                    apply(&mut style, &parent, &own, sheet, &ready, view);
                    if node.tag == "legend" {
                        // It stands on the frame, the padding comes after it.
                        let top = parent.padding[0].fixed();
                        style.margin[0] = Len::px(style.margin[0].fixed() - top);
                        style.margin[2] = Len::px(style.margin[2].fixed() + top);
                        style.width = Len::Fit;
                    }
                    if node.attr("type") == Some("radio") {
                        (style.padding, style.border) = ([Len::px(0.0); 4], [0.0; 4]);
                    }
                    if shut || node.has("hidden") || (node.tag == "input" && node.attr("type") == Some("hidden")) || (node.has("popover") && !node.has("data-shown")) {
                        style.show = Show::None;
                    }
                    Rc::new(style)
                })
                .clone();
            let inner = if style.container { widths.get(&id).copied().unwrap_or(around) } else { around };
            boxes.insert(id, inner);
            for which in [Pseudo::Before, Pseudo::After, Pseudo::Placeholder, Pseudo::Backdrop, Pseudo::FileButton] {
                let rules: Vec<_> = found.iter().filter(|f| f.2 == Some(which)).map(|f| f.1).collect();
                if rules.is_empty() {
                    continue;
                }
                let mut extra = style.child();
                apply(&mut extra, &style, &rules, sheet, &ready, view);
                out.extra.insert((id, which), Rc::new(extra));
            }
            out.nodes[id] = style;
        }
        out
    }
}

/// What a browser does before any style sheet.
fn defaults(s: &mut Style, dom: &Dom, id: Id) {
    let node = &dom.nodes[id];
    let block = |s: &mut Style| s.inline = false;
    match node.tag.as_str() {
        "head" | "title" | "meta" | "link" | "script" | "noscript" | "option" => s.show = Show::None,
        "html" | "body" | "div" | "p" | "section" | "article" | "aside" | "main" | "header" | "nav" | "form" | "figure" | "figcaption"
        | "details" | "summary" | "ol" | "ul" | "li" | "dl" | "dd" | "dt" | "fieldset" | "legend" => block(s),
        "h1" | "h2" | "h3" => {
            block(s);
            s.weight = 700.0;
        }
        "b" | "strong" => s.weight = 700.0,
        "code" => s.mono = true,
        "table" => {
            block(s);
            s.show = Show::Table;
            s.weight = 400.0;
        }
        "thead" | "tbody" => (s.show, s.inline) = (Show::Rows, false),
        "tr" => (s.show, s.inline) = (Show::Row, false),
        "td" => (s.show, s.inline) = (Show::Cell, false),
        "th" => (s.show, s.inline, s.weight) = (Show::Cell, false, 700.0),
        "button" | "input" | "select" | "textarea" => {
            s.weight = 400.0;
            s.spacing = 0.0;
            s.align = if node.tag == "button" { Side::Center } else { Side::Left };
            s.nowrap = node.tag != "textarea";
            s.pointer = None;
            s.underline = false;
            (s.inline, s.atomic) = (true, true);
            if node.attr("type") == Some("hidden") {
                s.show = Show::None;
            }
            if matches!(node.attr("type"), Some("checkbox" | "radio")) {
                (s.width, s.height) = (Len::px(13.0), Len::px(13.0));
            }
        }
        "svg" | "img" => {
            s.atomic = true;
            for (name, slot) in [("width", &mut s.width), ("height", &mut s.height)] {
                if let Some(v) = node.attr(name) {
                    *slot = length(v, s.size, [0.0; 2]);
                }
            }
            s.fill = node.attr("fill").unwrap_or(&s.fill).to_owned();
            s.stroke = node.attr("stroke").unwrap_or(&s.stroke).to_owned();
            s.stroke_width = node.attr("stroke-width").and_then(|v| v.parse().ok()).unwrap_or(s.stroke_width);
        }
        "a" => s.pointer = Some(true),
        _ => {}
    }
    if node.has("popover") {
        s.inline = false;
        s.place = Place::Fixed;
    }
}

fn sides(value: &str) -> [&str; 4] {
    let v = split(value, char::is_whitespace);
    match v.len() {
        0 => ["0"; 4],
        1 => [v[0]; 4],
        2 => [v[0], v[1], v[0], v[1]],
        3 => [v[0], v[1], v[2], v[1]],
        _ => [v[0], v[1], v[2], v[3]],
    }
}

fn items(value: &str) -> Option<AlignItems> {
    Some(match value {
        "start" | "flex-start" => AlignItems::START,
        "end" | "flex-end" => AlignItems::END,
        "center" => AlignItems::CENTER,
        "baseline" => AlignItems::BASELINE,
        "stretch" => AlignItems::STRETCH,
        _ => return None,
    })
}
fn content(value: &str) -> Option<AlignContent> {
    Some(match value {
        "start" | "flex-start" => AlignContent::START,
        "end" | "flex-end" => AlignContent::END,
        "center" => AlignContent::CENTER,
        "space-between" => AlignContent::SPACE_BETWEEN,
        "stretch" => AlignContent::STRETCH,
        _ => return None,
    })
}

fn apply(s: &mut Style, parent: &Style, rules: &[usize], sheet: &Sheet, ready: &[Vec<(String, bool)>], view: [f32; 2]) {
    // The colour and size of the element decide what its other values mean.
    for pass in 0..2 {
        for urgent in [false, true] {
            for i in rules {
                for (d, (value, important)) in sheet.rules[*i].decls.iter().zip(&ready[*i]) {
                    let first = matches!(d.name.as_str(), "color" | "font" | "font-size");
                    if *important == urgent && first == (pass == 0) {
                        set(s, parent, &d.name, value, view);
                    }
                }
            }
        }
    }
}

/// Returns false for a property or value which is not understood.
fn set(s: &mut Style, parent: &Style, name: &str, value: &str, view: [f32; 2]) -> bool {
    let em = s.size;
    let len = |v: &str| length(v, em, view);
    let tint = |v: &str, s: &Style| if v.eq_ignore_ascii_case("currentcolor") { Some(s.color) } else { color(v) };
    match name {
        "color" => match value {
            "inherit" => s.color = parent.color,
            v => match color(v) {
                Some(c) => s.color = c,
                None => return false,
            },
        },
        "font" => {
            if value == "inherit" {
                (s.size, s.weight, s.mono, s.line) = (parent.size, parent.weight, parent.mono, parent.line);
                return true;
            }
            // Weight, size with line height, then the families.
            s.weight = 400.0;
            let mut parts = value.split_ascii_whitespace();
            for part in parts.by_ref() {
                if part == "normal" {
                    continue;
                }
                if let Ok(w) = part.parse::<f32>() {
                    s.weight = w;
                    continue;
                }
                let (size, line) = part.split_once('/').unwrap_or((part, "1.2"));
                s.size = length(size, parent.size, view).fixed();
                s.line = line.parse().unwrap_or(1.2);
                break;
            }
            s.mono = parts.any(|p| p.contains("mono"));
        }
        "font-size" => s.size = match length(value, parent.size, view) {
            Len::Of { part, .. } if part != 0.0 => parent.size * part,
            v => v.fixed(),
        },
        "font-weight" => match value.parse() {
            Ok(w) => s.weight = w,
            Err(_) => return false,
        },
        "font-family" => s.mono = value.contains("mono"),
        "line-height" => match value.parse() {
            Ok(v) => s.line = v,
            Err(_) => return false,
        },
        "letter-spacing" => s.spacing = len(value).fixed(),
        "text-align" => s.align = match value {
            "center" => Side::Center,
            "right" => Side::Right,
            _ => Side::Left,
        },
        "white-space" => (s.nowrap, s.keep_breaks) = (value == "nowrap", value == "pre-wrap"),
        "overflow-wrap" => s.anywhere = value == "anywhere",
        "word-break" => s.anywhere = true,
        "text-transform" => s.upper = value == "uppercase",
        "text-overflow" => s.ellipsis = value == "ellipsis",
        "text-decoration" => match value {
            "none" => (s.underline, s.strike) = (false, false),
            "underline" => s.underline = true,
            "line-through" => s.strike = true,
            _ => return false,
        },
        "cursor" => s.pointer = Some(value == "pointer"),
        "pointer-events" => s.inert = value == "none",
        "vertical-align" => s.raise = if value == "middle" { 0.0 } else { len(value).fixed() },
        "display" => {
            let (show, inline) = match value {
                "none" => (Show::None, false),
                "contents" => (Show::Contents, false),
                "block" => (Show::Block, false),
                "inline" | "inline-block" => (Show::Block, true),
                "flex" => (Show::Flex, false),
                "inline-flex" => (Show::Flex, true),
                "grid" => (Show::Grid, false),
                "inline-grid" => (Show::Grid, true),
                _ => return false,
            };
            (s.show, s.inline) = (show, inline);
            s.atomic = matches!(value, "inline-block" | "inline-flex" | "inline-grid");
        }
        "position" => s.place = match value {
            "absolute" => Place::Absolute,
            "fixed" => Place::Fixed,
            "sticky" => Place::Sticky,
            "relative" => Place::Relative,
            _ => Place::Flow,
        },
        "z-index" => s.layer = value.parse().unwrap_or(0),
        "order" => s.order = value.parse().unwrap_or(0),
        "inset" => s.inset = sides(value).map(len),
        "top" => s.inset[0] = len(value),
        "right" => s.inset[1] = len(value),
        "bottom" => s.inset[2] = len(value),
        "left" => s.inset[3] = len(value),
        "width" => s.width = len(value),
        "height" => s.height = len(value),
        "min-width" => s.min[0] = len(value),
        "min-height" => s.min[1] = len(value),
        "max-width" => s.max[0] = len(value),
        "max-height" => s.max[1] = len(value),
        "margin" => s.margin = sides(value).map(len),
        "margin-top" => s.margin[0] = len(value),
        "margin-right" => s.margin[1] = len(value),
        "margin-bottom" => s.margin[2] = len(value),
        "margin-left" => s.margin[3] = len(value),
        "margin-block" | "margin-inline" => {
            let v = split(value, char::is_whitespace);
            let (first, last) = if name == "margin-block" { (0, 2) } else { (3, 1) };
            (s.margin[first], s.margin[last]) = (len(v[0]), len(v[v.len() - 1]));
        }
        "padding" => s.padding = sides(value).map(len),
        "padding-top" => s.padding[0] = len(value),
        "padding-right" => s.padding[1] = len(value),
        "padding-bottom" => s.padding[2] = len(value),
        "padding-left" => s.padding[3] = len(value),
        "padding-block" => {
            let v = split(value, char::is_whitespace);
            (s.padding[0], s.padding[2]) = (len(v[0]), len(v[v.len() - 1]));
        }
        "padding-inline" => {
            let v = split(value, char::is_whitespace);
            (s.padding[3], s.padding[1]) = (len(v[0]), len(v[v.len() - 1]));
        }
        "border" | "border-top" | "border-right" | "border-bottom" | "border-left" => {
            let mut width = 0.0;
            let mut line = s.color;
            for part in split(value, char::is_whitespace) {
                match part {
                    "solid" => width = f32::max(width, 1.0),
                    "none" => width = 0.0,
                    p if p.starts_with(|c: char| c.is_ascii_digit()) => width = len(p).fixed(),
                    p => line = tint(p, s).unwrap_or(line),
                }
            }
            let which = ["border-top", "border-right", "border-bottom", "border-left"].iter().position(|n| *n == name);
            for i in 0..4 {
                if which.is_none_or(|w| w == i) {
                    (s.border[i], s.lines[i]) = (width, line);
                }
            }
        }
        "border-width" => s.border = sides(value).map(|v| len(v).fixed()),
        "border-color" => match tint(value, s) {
            Some(c) => s.lines = [c; 4],
            None => return false,
        },
        "border-radius" => {
            // A percentage only ever asks for a circle.
            s.radius = sides(value).map(|v| match len(v) {
                Len::Of { part, .. } if part != 0.0 => 1000.0,
                v => v.fixed(),
            });
        }
        "gap" => {
            let v = split(value, char::is_whitespace);
            s.gap = [len(v[0]).fixed(), len(v[v.len() - 1]).fixed()];
        }
        "row-gap" => s.gap[0] = len(value).fixed(),
        "flex" => {
            (s.grow, s.shrink, s.basis) = match value {
                "none" => (0.0, 0.0, Len::Auto),
                "auto" => (1.0, 1.0, Len::Auto),
                v => {
                    let v = split(v, char::is_whitespace);
                    let n = |i: usize| v.get(i).and_then(|v| v.parse().ok()).unwrap_or(1.0);
                    (n(0), n(1), v.get(2).map_or(Len::ZERO, |v| if *v == "0" { Len::ZERO } else { len(v) }))
                }
            }
        }
        "flex-basis" => s.basis = len(value),
        "flex-shrink" => s.shrink = value.parse().unwrap_or(1.0),
        "flex-direction" => s.column = value == "column",
        "flex-wrap" => s.wrap = value == "wrap",
        "align-items" => s.items = items(value),
        "align-self" => s.this = items(value),
        "align-content" => s.pack_y = content(value),
        "justify-content" => s.pack = content(value),
        "justify-items" => s.items_x = items(value),
        "justify-self" => s.this_x = items(value),
        "place-items" => (s.items, s.items_x) = (items(value), items(value)),
        "grid-template-columns" => (s.columns, s.view) = (value.to_owned(), view),
        "grid-template-rows" => (s.rows, s.view) = (value.to_owned(), view),
        "grid-column" => s.at_column = value.to_owned(),
        "grid-row" => s.at_row = value.to_owned(),
        "grid-area" => {
            let v: Vec<_> = value.split('/').map(str::trim).collect();
            let at = |a: usize, b: usize| format!("{}/{}", v.get(a).unwrap_or(&"auto"), v.get(b).unwrap_or(&"auto"));
            (s.at_row, s.at_column) = (at(0, 2), at(1, 3));
        }
        "overflow" | "overflow-x" | "overflow-y" => {
            let clip = matches!(value, "hidden" | "clip" | "auto");
            let auto = value == "auto";
            match name {
                "overflow" => (s.clip, s.scroll) = (clip, [auto; 2]),
                "overflow-x" => (s.clip, s.scroll[0]) = (s.clip || clip, auto),
                _ => (s.clip, s.scroll[1]) = (s.clip || clip, auto),
            }
        }
        // Its size does not depend on its text.
        "contain" => s.contained = true,
        "container-type" => s.container = true,
        "scroll-margin-top" => s.scroll_margin = len(value).fixed(),
        "background" | "background-color" => {
            if let Some(body) = value.strip_prefix("linear-gradient(").filter(|_| value.contains("center/1px")) {
                s.guide = body.split(',').next().and_then(color);
            } else if value.contains("gradient(") {
                (s.back, s.image) = (Color32::TRANSPARENT, value.to_owned());
            } else {
                match color(value) {
                    Some(c) => (s.back, s.image) = (c, String::new()),
                    None => return false,
                }
            }
        }
        "box-shadow" => {
            s.shadows.clear();
            for one in split(value, |c| c == ',') {
                let mut shadow = Shadow { at: [0.0; 2], blur: 0.0, spread: 0.0, color: s.color, inset: false };
                let mut n = 0;
                for part in split(one, char::is_whitespace) {
                    if part == "inset" {
                        shadow.inset = true;
                    } else if part == "none" {
                        shadow.color = Color32::TRANSPARENT;
                    } else if let Some(c) = tint(part, s) {
                        shadow.color = c;
                    } else {
                        let v = len(part).fixed();
                        match n {
                            0 | 1 => shadow.at[n] = v,
                            2 => shadow.blur = v,
                            _ => shadow.spread = v,
                        }
                        n += 1;
                    }
                }
                if shadow.color != Color32::TRANSPARENT {
                    s.shadows.push(shadow);
                }
            }
        }
        "outline" => {
            let v = split(value, char::is_whitespace);
            s.outline = v.last().and_then(|c| color(c)).filter(|c| *c != Color32::TRANSPARENT).map(|c| (len(v[0]).fixed(), c));
        }
        "outline-offset" => s.outline_gap = len(value).fixed(),
        "opacity" => s.opacity = parent.opacity * value.parse().unwrap_or(1.0),
        "transform" => {
            let inner = |n: &str| value.strip_prefix(n).and_then(|v| v.strip_suffix(')'));
            if let Some(v) = inner("rotate(") {
                s.turn = v.trim_end_matches("deg").parse().unwrap_or(0.0);
            } else if let Some(v) = inner("translateX(") {
                if let Len::Of { part, .. } = len(v) {
                    s.shift[0] = part;
                }
            } else if let Some(v) = inner("translateY(") {
                if let Len::Of { part, .. } = len(v) {
                    s.shift[1] = part;
                }
            } else if value == "none" {
                (s.turn, s.shift) = (0.0, [0.0; 2]);
            } else {
                return false;
            }
        }
        "content" => s.content = Some(value.to_owned()).filter(|v| v != "none"),
        "fill" => s.fill = value.to_owned(),
        "stroke" => s.stroke = value.to_owned(),
        "stroke-width" => s.stroke_width = value.parse().unwrap_or(1.0),
        // The only movement which matters: a message fades, then it is gone.
        "animation" => s.leave = split(value, char::is_whitespace).iter().filter_map(|p| p.strip_suffix('s')?.parse::<f32>().ok()).sum(),
        // No effect here: motion, the scroll bar's own look, printing order and
        // choices which already are the only behaviour.
        "transition" | "scrollbar-width" | "-webkit-text-size-adjust" | "color-scheme" | "accent-color" | "box-sizing"
        | "font-variant-numeric" | "font-style" | "user-select" | "resize" | "text-underline-offset" | "text-wrap" | "list-style"
        | "border-collapse" | "vector-effect" | "stroke-linejoin" | "stroke-linecap" | "clip-path" | "counter-reset" | "counter-increment" => {}
        n if n.starts_with("--") => {}
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_whole_style_sheet_is_understood() {
        let css = kurouter_core::ui_tokens::web_stylesheet(include_str!("../../../server/src/web/style.css"));
        let sheet = Sheet::parse(&css);
        let mut vars = Vars::new();
        for d in sheet.rules.iter().flat_map(|r| r.decls.iter()).filter(|d| d.name.starts_with("--")) {
            vars.entry(d.name.clone()).or_insert_with(|| d.value.clone());
        }
        let parent = Style::default();
        let strange: Vec<_> = sheet
            .rules
            .iter()
            .flat_map(|r| r.decls.iter())
            .filter(|d| !set(&mut Style::default(), &parent, &d.name, &resolve(&d.value, &vars), [1180.0, 800.0]))
            .map(|d| format!("{}: {}", d.name, d.value))
            .collect();
        assert!(strange.is_empty(), "the desktop cannot draw {strange:?}");
    }

    #[test]
    fn lengths() {
        let v = [1000.0, 500.0];
        assert_eq!(length("clamp(170px,14vw,206px)", 14.0, v), Len::px(170.0));
        assert_eq!(length("calc(100dvh - 20px*2)", 14.0, v), Len::px(460.0));
        assert_eq!(length("calc(100% + 6px)", 14.0, v), Len::Of { part: 1.0, px: 6.0, most: f32::INFINITY });
        assert_eq!(length("min(100%, 410px)", 14.0, v), Len::Of { part: 1.0, px: 0.0, most: 410.0 });
        assert_eq!(length("-.22em", 10.0, v), Len::px(-2.2));
    }
}
