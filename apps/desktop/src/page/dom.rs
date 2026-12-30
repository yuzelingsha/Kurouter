//! The management page as a tree. Attributes double as live state: `open`,
//! `checked` and `value` change while the page is on display.
pub type Id = usize;

#[derive(Default)]
pub struct Node {
    /// Empty for text.
    pub tag: String,
    pub text: String,
    pub attrs: Vec<(String, String)>,
    pub parent: Id,
    pub children: Vec<Id>,
}

pub struct Dom {
    pub nodes: Vec<Node>,
}

const VOID: [&str; 7] = ["input", "meta", "link", "br", "img", "hr", "source"];

impl Node {
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.iter().find(|a| a.0 == name).map(|a| a.1.as_str())
    }
    pub fn has(&self, name: &str) -> bool {
        self.attr(name).is_some()
    }
    pub fn class(&self, name: &str) -> bool {
        self.attr("class").is_some_and(|c| c.split_ascii_whitespace().any(|c| c == name))
    }
    pub fn set(&mut self, name: &str, value: impl Into<String>) {
        let value = value.into();
        match self.attrs.iter_mut().find(|a| a.0 == name) {
            Some(a) => a.1 = value,
            None => self.attrs.push((name.to_owned(), value)),
        }
    }
    pub fn drop(&mut self, name: &str) {
        self.attrs.retain(|a| a.0 != name);
    }
}

fn decode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let end = rest.find(';').filter(|e| *e < 12);
        let known = end.and_then(|e| {
            let name = &rest[1..e];
            let c = match name {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                "nbsp" => '\u{a0}',
                _ => {
                    let code = name.strip_prefix('#')?;
                    let code = match code.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                        None => code.parse().ok()?,
                    };
                    char::from_u32(code)?
                }
            };
            Some((c, e + 1))
        });
        let (c, used) = known.unwrap_or(('&', 1));
        out.push(c);
        rest = &rest[used..];
    }
    out.push_str(rest);
    out
}

impl Dom {
    /// The pages are generated and well formed. Stray closing tags are ignored.
    pub fn parse(html: &str) -> Self {
        let mut dom = Dom { nodes: vec![Node { tag: "#root".into(), ..Node::default() }] };
        let mut open = vec![0];
        let mut rest = html;
        while !rest.is_empty() {
            if !rest.starts_with('<') {
                let end = rest.find('<').unwrap_or(rest.len());
                dom.push(*open.last().unwrap(), Node { text: decode(&rest[..end]), ..Node::default() });
                rest = &rest[end..];
                continue;
            }
            if let Some(comment) = rest.strip_prefix("<!--") {
                rest = comment.find("-->").map_or("", |e| &comment[e + 3..]);
                continue;
            }
            if rest.starts_with("<!") || rest.starts_with("<?") {
                rest = rest.find('>').map_or("", |e| &rest[e + 1..]);
                continue;
            }
            if let Some(close) = rest.strip_prefix("</") {
                let end = close.find('>').unwrap_or(close.len());
                let name = close[..end].trim();
                if let Some(at) = open.iter().rposition(|n| dom.nodes[*n].tag == name) {
                    open.truncate(at.max(1));
                }
                rest = close.get(end + 1..).unwrap_or("");
                continue;
            }
            let (node, closed, after) = Self::tag(&rest[1..]);
            rest = after;
            let raw = matches!(node.tag.as_str(), "script" | "style" | "noscript" | "title");
            let void = closed || VOID.contains(&node.tag.as_str());
            let close = format!("</{}", node.tag);
            let id = dom.push(*open.last().unwrap(), node);
            if raw {
                let end = rest.find(&close).unwrap_or(rest.len());
                rest = rest[end..].find('>').map_or("", |e| &rest[end + e + 1..]);
            } else if !void {
                open.push(id);
            }
        }
        dom
    }

    /// Reads one opening tag after its `<`.
    fn tag(input: &str) -> (Node, bool, &str) {
        let stop = |c: char| c.is_ascii_whitespace() || c == '>' || c == '/';
        let end = input.find(stop).unwrap_or(input.len());
        let mut node = Node { tag: input[..end].to_owned(), ..Node::default() };
        let mut rest = &input[end..];
        loop {
            rest = rest.trim_ascii_start();
            if let Some(after) = rest.strip_prefix("/>") {
                return (node, true, after);
            }
            if let Some(after) = rest.strip_prefix('>') {
                return (node, false, after);
            }
            if rest.is_empty() {
                return (node, true, rest);
            }
            let end = rest.find(|c: char| stop(c) || c == '=').unwrap_or(rest.len());
            if end == 0 {
                rest = &rest[1..];
                continue;
            }
            let name = rest[..end].to_owned();
            rest = &rest[end..];
            let mut value = String::new();
            if let Some(after) = rest.strip_prefix('=') {
                let quote = after.chars().next().filter(|c| matches!(c, '"' | '\''));
                let body = &after[quote.map_or(0, |_| 1)..];
                let end = match quote {
                    Some(q) => body.find(q),
                    None => body.find(stop),
                }
                .unwrap_or(body.len());
                value = decode(&body[..end]);
                rest = body.get(end + quote.map_or(0, |_| 1)..).unwrap_or("");
            }
            node.attrs.push((name, value));
        }
    }

    fn push(&mut self, parent: Id, mut node: Node) -> Id {
        let id = self.nodes.len();
        node.parent = parent;
        self.nodes.push(node);
        self.nodes[parent].children.push(id);
        id
    }

    pub fn is_text(&self, id: Id) -> bool {
        self.nodes[id].tag.is_empty()
    }
    pub fn descendants(&self, id: Id) -> Vec<Id> {
        let mut found = Vec::new();
        let mut stack: Vec<Id> = self.nodes[id].children.iter().rev().copied().collect();
        while let Some(n) = stack.pop() {
            found.push(n);
            stack.extend(self.nodes[n].children.iter().rev());
        }
        found
    }
    pub fn find(&self, from: Id, test: impl Fn(&Node) -> bool) -> Option<Id> {
        self.descendants(from).into_iter().find(|n| test(&self.nodes[*n]))
    }
    pub fn by_id(&self, id: &str) -> Option<Id> {
        self.nodes.iter().position(|n| n.attr("id") == Some(id))
    }
    /// The node itself or its nearest ancestor which passes.
    pub fn closest(&self, id: Id, test: impl Fn(&Node) -> bool) -> Option<Id> {
        let mut at = id;
        while at != 0 {
            if test(&self.nodes[at]) {
                return Some(at);
            }
            at = self.nodes[at].parent;
        }
        None
    }
    pub fn text(&self, id: Id) -> String {
        if self.is_text(id) {
            return self.nodes[id].text.clone();
        }
        self.descendants(id).into_iter().map(|n| self.nodes[n].text.as_str()).collect()
    }
    /// Replaces everything inside a node by one text.
    pub fn set_text(&mut self, id: Id, text: impl Into<String>) {
        match self.nodes[id].children.first().copied().filter(|c| self.is_text(*c)) {
            Some(c) => {
                self.nodes[id].children.truncate(1);
                self.nodes[c].text = text.into();
            }
            None => {
                self.nodes[id].children.clear();
                self.push(id, Node { text: text.into(), ..Node::default() });
            }
        }
    }
}
