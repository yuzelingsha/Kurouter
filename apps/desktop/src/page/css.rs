//! The web style sheet: rules, selectors and conditions. Values stay text
//! until a node asks for them, see `style.rs`.
use super::dom::{Dom, Id};
use std::{collections::HashMap, rc::Rc};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Pseudo {
    Before,
    After,
    Placeholder,
    Backdrop,
    FileButton,
    /// Parts of the browser's own which are not drawn here.
    Other,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Join {
    Descendant,
    Child,
    Next,
    Later,
}

#[derive(Debug)]
enum Simple {
    Tag(String),
    Class(String),
    Id(String),
    Attr(String, Option<String>),
    Is(Vec<Complex>),
    Not(Vec<Complex>),
    Has(Vec<(Join, Complex)>),
    Nth { step: i32, first: i32, typed: bool },
    First,
    Last,
    Empty,
    Root,
    Hover,
    Focus,
    FocusVisible,
    FocusWithin,
    Target,
    Checked,
    Disabled,
    Never,
}

/// Compounds from right to left. Each joins to the one after it.
#[derive(Debug)]
pub struct Complex {
    parts: Vec<(Vec<Simple>, Join)>,
    pub weight: u32,
    pub pseudo: Option<Pseudo>,
    hover: bool,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Bound {
    MinWidth(f32),
    MaxWidth(f32),
    MaxHeight(f32),
    Never,
}
impl Bound {
    pub fn holds(self, width: f32, height: f32) -> bool {
        match self {
            Self::MinWidth(v) => width >= v,
            Self::MaxWidth(v) => width <= v,
            Self::MaxHeight(v) => height <= v,
            Self::Never => false,
        }
    }
}

pub struct Decl {
    pub name: String,
    pub value: String,
    pub important: bool,
}

pub struct Rule {
    pub select: Complex,
    pub media: Vec<Bound>,
    pub container: Vec<Bound>,
    pub decls: Rc<Vec<Decl>>,
}

#[derive(Default)]
pub struct Sheet {
    pub rules: Vec<Rule>,
    keyed: HashMap<String, Vec<usize>>,
    rest: Vec<usize>,
}

/// What the pointer, keyboard and address currently point at.
#[derive(Default, Clone)]
pub struct Focus {
    pub hover: Vec<Id>,
    pub focus: Option<Id>,
    /// Reached by keyboard.
    pub visible: bool,
    pub target: Option<Id>,
}

fn blank(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(at) = rest.find("/*") {
        out.push_str(&rest[..at]);
        rest = rest[at..].find("*/").map_or("", |e| &rest[at + e + 2..]);
    }
    out.push_str(rest);
    out
}

/// Splits at `mark` outside brackets and quotes.
pub fn split(text: &str, mark: impl Fn(char) -> bool) -> Vec<&str> {
    let (mut depth, mut quote, mut from) = (0, None, 0);
    let mut parts = Vec::new();
    for (i, c) in text.char_indices() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '(' | '[') => depth += 1,
            (None, ')' | ']') => depth -= 1,
            (None, c) if depth == 0 && mark(c) => {
                parts.push(text[from..i].trim());
                from = i + c.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(text[from..].trim());
    parts.retain(|p| !p.is_empty());
    parts
}

fn block(text: &str) -> (&str, &str) {
    let mut depth = 1;
    for (i, c) in text.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return (&text[..i], &text[i + 1..]);
        }
    }
    (text, "")
}

fn bounds(query: &str) -> Vec<Bound> {
    let mut found = Vec::new();
    for part in query.split("and") {
        let part = part.trim().trim_matches(['(', ')']);
        let Some((name, value)) = part.split_once(':') else {
            found.push(Bound::Never);
            continue;
        };
        let px = value.trim().trim_end_matches("px").parse().unwrap_or(0.0);
        found.push(match name.trim() {
            "min-width" => Bound::MinWidth(px),
            "max-width" => Bound::MaxWidth(px),
            "max-height" => Bound::MaxHeight(px),
            // Touch screens and reduced motion are the browser's business.
            _ => Bound::Never,
        });
    }
    found
}

impl Sheet {
    pub fn parse(css: &str) -> Self {
        let mut sheet = Sheet::default();
        sheet.read(&blank(css), &[], &[]);
        for (i, rule) in sheet.rules.iter().enumerate() {
            let key = rule.select.parts[0].0.iter().find_map(|s| match s {
                Simple::Class(c) => Some(format!(".{c}")),
                Simple::Id(c) => Some(format!("#{c}")),
                Simple::Tag(t) => Some(t.clone()),
                _ => None,
            });
            match key {
                Some(key) => sheet.keyed.entry(key).or_default().push(i),
                None => sheet.rest.push(i),
            }
        }
        sheet
    }

    fn read(&mut self, mut css: &str, media: &[Bound], container: &[Bound]) {
        loop {
            css = css.trim_start();
            if css.starts_with("@charset") {
                css = css.split_once(';').map_or("", |s| s.1);
                continue;
            }
            let Some((head, rest)) = css.split_once('{') else { return };
            let (body, after) = block(rest);
            css = after;
            let head = head.trim();
            if let Some(query) = head.strip_prefix("@media") {
                self.read(body, &[media, &bounds(query)].concat(), container);
            } else if let Some(query) = head.strip_prefix("@container") {
                self.read(body, media, &[container, &bounds(query)].concat());
            } else if head.starts_with("@supports") {
                self.read(body, media, container);
            } else if !head.starts_with('@') {
                let decls: Vec<_> = split(body, |c| c == ';')
                    .into_iter()
                    .filter_map(|d| {
                        let (name, value) = d.split_once(':')?;
                        let value = value.trim();
                        let plain = value.strip_suffix("!important").map(str::trim_end);
                        Some(Decl {
                            name: name.trim().to_owned(),
                            value: plain.unwrap_or(value).to_owned(),
                            important: plain.is_some(),
                        })
                    })
                    .collect();
                let decls = Rc::new(decls);
                for select in split(head, |c| c == ',') {
                    self.rules.push(Rule {
                        select: Complex::parse(select),
                        media: media.to_vec(),
                        container: container.to_vec(),
                        decls: decls.clone(),
                    });
                }
            }
        }
    }

    /// Rules which may apply to a node, in order of the sheet.
    pub fn candidates(&self, dom: &Dom, id: Id) -> Vec<usize> {
        let node = &dom.nodes[id];
        let mut found = self.rest.clone();
        let mut add = |key: &str| {
            if let Some(list) = self.keyed.get(key) {
                found.extend(list);
            }
        };
        add(&node.tag);
        if let Some(name) = node.attr("id") {
            add(&format!("#{name}"));
        }
        for c in node.attr("class").unwrap_or("").split_ascii_whitespace() {
            add(&format!(".{c}"));
        }
        found.sort_unstable();
        found.dedup();
        found
    }
}

struct Reader<'a> {
    text: &'a str,
}
impl<'a> Reader<'a> {
    fn peek(&self) -> Option<char> {
        self.text.chars().next()
    }
    fn name(&mut self) -> &'a str {
        let end = self
            .text
            .find(|c: char| !(c.is_alphanumeric() || c == '-' || c == '_'))
            .unwrap_or(self.text.len());
        let (name, rest) = self.text.split_at(end);
        self.text = rest;
        name
    }
    /// Text up to the matching bracket. The opening one is already gone.
    fn inside(&mut self, open: char, close: char) -> &'a str {
        let mut depth = 1;
        for (i, c) in self.text.char_indices() {
            if c == open {
                depth += 1;
            } else if c == close {
                depth -= 1;
            }
            if depth == 0 {
                let inner = &self.text[..i];
                self.text = &self.text[i + 1..];
                return inner;
            }
        }
        std::mem::take(&mut self.text)
    }
}

fn nth(text: &str) -> (i32, i32) {
    match text.trim() {
        "even" => (2, 0),
        "odd" => (2, 1),
        t => match t.split_once('n') {
            Some((a, b)) => {
                let step = match a {
                    "" | "+" => 1,
                    "-" => -1,
                    a => a.parse().unwrap_or(0),
                };
                (step, b.replace([' ', '+'], "").parse().unwrap_or(0))
            }
            None => (0, t.parse().unwrap_or(-1)),
        },
    }
}

impl Complex {
    pub fn parse(text: &str) -> Self {
        let mut r = Reader { text: text.trim() };
        let mut parts: Vec<(Vec<Simple>, Join)> = Vec::new();
        let mut now = Vec::new();
        let (mut weight, mut pseudo, mut hover) = (0, None, false);
        let list = |text: &str| split(text, |c| c == ',').into_iter().map(Self::parse).collect::<Vec<_>>();
        let top = |l: &[Self]| l.iter().map(|c| c.weight).max().unwrap_or(0);
        while let Some(c) = r.peek() {
            let skip = c.len_utf8();
            match c {
                '.' => {
                    r.text = &r.text[skip..];
                    now.push(Simple::Class(r.name().into()));
                    weight += 1 << 8;
                }
                '#' => {
                    r.text = &r.text[skip..];
                    now.push(Simple::Id(r.name().into()));
                    weight += 1 << 16;
                }
                '*' => r.text = &r.text[skip..],
                '[' => {
                    r.text = &r.text[skip..];
                    let body = r.inside('[', ']');
                    let (name, value) = match body.split_once('=') {
                        Some((n, v)) => (n, Some(v.trim_matches(['"', '\'']).to_owned())),
                        None => (body, None),
                    };
                    now.push(Simple::Attr(name.into(), value));
                    weight += 1 << 8;
                }
                ':' => {
                    r.text = &r.text[skip..];
                    let element = r.text.starts_with(':');
                    r.text = r.text.trim_start_matches(':');
                    let name = r.name();
                    let args = if r.text.starts_with('(') {
                        r.text = &r.text[1..];
                        r.inside('(', ')')
                    } else {
                        ""
                    };
                    if element || matches!(name, "before" | "after") {
                        weight += 1;
                        pseudo = Some(match name {
                            "before" => Pseudo::Before,
                            "after" => Pseudo::After,
                            "placeholder" => Pseudo::Placeholder,
                            "backdrop" => Pseudo::Backdrop,
                            "file-selector-button" => Pseudo::FileButton,
                            _ => Pseudo::Other,
                        });
                        continue;
                    }
                    weight += 1 << 8;
                    now.push(match name {
                        "is" | "where" => {
                            let list = list(args);
                            weight = weight - (1 << 8) + top(&list);
                            hover |= list.iter().any(|c| c.hover);
                            Simple::Is(list)
                        }
                        "not" => {
                            let list = list(args);
                            weight = weight - (1 << 8) + top(&list);
                            hover |= list.iter().any(|c| c.hover);
                            Simple::Not(list)
                        }
                        "has" => {
                            let mut inner = Vec::new();
                            for part in split(args, |c| c == ',') {
                                let (join, part) = match part.strip_prefix('>') {
                                    Some(p) => (Join::Child, p),
                                    None => (Join::Descendant, part),
                                };
                                inner.push((join, Self::parse(part)));
                            }
                            weight = weight - (1 << 8) + inner.iter().map(|c| c.1.weight).max().unwrap_or(0);
                            Simple::Has(inner)
                        }
                        "nth-child" | "nth-of-type" => {
                            let (step, first) = nth(args);
                            Simple::Nth { step, first, typed: name == "nth-of-type" }
                        }
                        "first-child" => Simple::First,
                        "last-child" => Simple::Last,
                        "empty" => Simple::Empty,
                        "root" => Simple::Root,
                        "hover" => {
                            hover = true;
                            Simple::Hover
                        }
                        "focus" => Simple::Focus,
                        "focus-visible" => Simple::FocusVisible,
                        "focus-within" => Simple::FocusWithin,
                        "target" => Simple::Target,
                        "checked" => Simple::Checked,
                        "disabled" => Simple::Disabled,
                        _ => Simple::Never,
                    });
                }
                c if c.is_whitespace() || matches!(c, '>' | '+' | '~') => {
                    let end = r.text.find(|c: char| !(c.is_whitespace() || matches!(c, '>' | '+' | '~'))).unwrap_or(r.text.len());
                    let join = match r.text[..end].trim() {
                        ">" => Join::Child,
                        "+" => Join::Next,
                        "~" => Join::Later,
                        _ => Join::Descendant,
                    };
                    r.text = &r.text[end..];
                    parts.push((std::mem::take(&mut now), join));
                }
                _ => {
                    let name = r.name();
                    if name.is_empty() {
                        r.text = &r.text[skip..];
                        now.push(Simple::Never);
                    } else {
                        now.push(Simple::Tag(name.into()));
                        weight += 1;
                    }
                }
            }
        }
        parts.push((now, Join::Descendant));
        // Each part carries the join to the part on its left.
        let joins: Vec<_> = parts.iter().map(|p| p.1).collect();
        for i in (1..parts.len()).rev() {
            parts[i].1 = joins[i - 1];
        }
        parts.reverse();
        Self { parts, weight, pseudo, hover }
    }

    /// Whether the pointer matters to this selector.
    pub fn hovers(&self) -> bool {
        self.hover
    }

    pub fn matches(&self, dom: &Dom, id: Id, at: &Focus) -> bool {
        self.walk(dom, id, 0, None, at)
    }

    /// `scope` ends a relative selector: its leftmost part joins to that node.
    fn walk(&self, dom: &Dom, id: Id, part: usize, scope: Option<(Id, Join)>, at: &Focus) -> bool {
        let (simple, join) = &self.parts[part];
        if id == 0 || !simple.iter().all(|s| s.matches(dom, id, at)) {
            return false;
        }
        let last = part + 1 == self.parts.len();
        let join = if last {
            match scope {
                None => return true,
                Some((_, join)) => join,
            }
        } else {
            *join
        };
        let test = |n: Id| {
            if last { scope.is_some_and(|s| s.0 == n) } else { self.walk(dom, n, part + 1, scope, at) }
        };
        let parent = dom.nodes[id].parent;
        match join {
            Join::Child => test(parent),
            Join::Descendant => {
                let mut n = parent;
                while n != 0 {
                    if test(n) {
                        return true;
                    }
                    n = dom.nodes[n].parent;
                }
                false
            }
            Join::Next | Join::Later => {
                let before: Vec<_> = dom.nodes[parent].children.iter().copied().take_while(|c| *c != id).filter(|c| !dom.is_text(*c)).collect();
                let limit = if join == Join::Next { 1 } else { usize::MAX };
                before.into_iter().rev().take(limit).any(test)
            }
        }
    }
}

impl Simple {
    fn matches(&self, dom: &Dom, id: Id, at: &Focus) -> bool {
        let node = &dom.nodes[id];
        let place = |typed: bool| {
            let all = &dom.nodes[node.parent].children;
            let same = all.iter().filter(|c| if typed { dom.nodes[**c].tag == node.tag } else { !dom.is_text(**c) });
            same.take_while(|c| **c != id).count() as i32 + 1
        };
        match self {
            Self::Tag(t) => node.tag == *t,
            Self::Class(c) => node.class(c),
            Self::Id(i) => node.attr("id") == Some(i),
            Self::Attr(name, value) => match value {
                Some(v) => node.attr(name) == Some(v),
                None => node.has(name),
            },
            Self::Is(list) => list.iter().any(|c| c.matches(dom, id, at)),
            Self::Not(list) => !list.iter().any(|c| c.matches(dom, id, at)),
            Self::Has(list) => {
                let inner = dom.descendants(id);
                list.iter().any(|(join, c)| inner.iter().any(|n| !dom.is_text(*n) && c.walk(dom, *n, 0, Some((id, *join)), at)))
            }
            Self::Nth { step, first, typed } => {
                let n = place(*typed) - first;
                if *step == 0 { n == 0 } else { n % step == 0 && n / step >= 0 }
            }
            Self::First => place(false) == 1,
            Self::Last => dom.nodes[node.parent].children.iter().rev().find(|c| !dom.is_text(**c)) == Some(&id),
            Self::Empty => node.children.is_empty(),
            Self::Root => node.tag == "html",
            Self::Hover => at.hover.contains(&id),
            Self::Focus => at.focus == Some(id),
            Self::FocusVisible => at.visible && at.focus == Some(id),
            Self::FocusWithin => at.focus.is_some_and(|f| dom.closest(f, |_| true).is_some() && (f == id || dom.descendants(id).contains(&f))),
            Self::Target => at.target == Some(id),
            Self::Checked => node.has("checked") || (node.tag == "option" && node.has("selected")),
            Self::Disabled => node.has("disabled"),
            Self::Never => false,
        }
    }
}
