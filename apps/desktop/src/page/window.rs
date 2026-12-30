//! The window around the pages: loading, going back, sending forms, and the
//! lists a browser draws itself.
use super::{Page, Rows, Want, css::Sheet, form, svg::Pictures};
use crate::theme::*;
use anyhow::{Context, Result, bail};
use egui::{Rect, RichText, pos2, vec2};
use std::{
    collections::HashMap,
    fmt::Write as _,
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

const HOME: &str = "/manage/overview";
/// What the service accepts for a plug-in, checked before it is all in memory.
const PACKAGE_LIMIT: u64 = 64 << 20;

/// Form fields as a query string.
pub fn query(fields: &[(String, String)]) -> String {
    let mut joined = String::new();
    for (i, (name, value)) in fields.iter().enumerate() {
        if i > 0 {
            joined.push('&');
        }
        joined += &escape(name);
        joined.push('=');
        joined += &escape(value);
    }
    joined
}
fn escape(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => out.push(b as char),
            b' ' => out.push('+'),
            b => _ = write!(out, "%{b:02X}"),
        }
    }
    out
}

/// The management service of this machine, signed in like a browser.
#[derive(Clone)]
pub struct Session {
    pub directory: PathBuf,
    pub port: u16,
    cookie: Arc<Mutex<Option<String>>>,
}

enum Body {
    None,
    Form(String),
    Package { name: String, file: String },
}

enum Reply {
    Page { url: String, html: String, sheet: String, css: Option<String>, images: Vec<(String, String)>, scroll: Option<f32>, back: bool },
    Saved(PathBuf),
    Key { field: usize, show: bool, value: Result<String, &'static str> },
    Failed(String),
}

struct Answer {
    status: u16,
    place: Option<String>,
    kind: String,
    name: String,
    body: Vec<u8>,
}

impl Session {
    pub fn new(directory: PathBuf, port: u16) -> Self {
        Self { directory, port, cookie: Arc::default() }
    }

    async fn once(&self, http: &reqwest::Client, path: &str, body: &Body, key: bool) -> Result<Answer> {
        let origin = format!("http://127.0.0.1:{}", self.port);
        let url = format!("{origin}{path}");
        let mut ask = match body {
            Body::None => http.get(url),
            Body::Form(text) => http.post(url).header("content-type", "application/x-www-form-urlencoded").body(text.clone()),
            Body::Package { name, file } => {
                let mut bytes = Vec::new();
                std::fs::File::open(file)
                    .and_then(|f| f.take(PACKAGE_LIMIT + 1).read_to_end(&mut bytes))
                    .context("读不了这个文件")?;
                if bytes.len() as u64 > PACKAGE_LIMIT {
                    bail!("压缩包不能超过 {} MB", PACKAGE_LIMIT >> 20);
                }
                let mark = kurouter_core::config::random_id(16)?;
                let mut out = format!("--{mark}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"package.zip\"\r\nContent-Type: application/zip\r\n\r\n").into_bytes();
                out.extend(bytes);
                out.extend(format!("\r\n--{mark}--\r\n").into_bytes());
                http.post(url).header("content-type", format!("multipart/form-data; boundary={mark}")).body(out)
            }
        };
        if !matches!(body, Body::None) {
            ask = ask.header("origin", origin);
        }
        if key {
            ask = ask.header("x-kurouter-key", "read");
        }
        let cookie = self.cookie.lock().unwrap().clone();
        if let Some(c) = cookie {
            ask = ask.header("cookie", c);
        }
        let reply = ask.send().await?;
        let head = |name: &str| reply.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or("").to_owned();
        if let Some(c) = head("set-cookie").split(';').next().filter(|c| !c.is_empty()) {
            *self.cookie.lock().unwrap() = Some(c.to_owned());
        }
        let name = head("content-disposition").split("filename=").nth(1).unwrap_or("").trim_matches('"').to_owned();
        Ok(Answer {
            status: reply.status().as_u16(),
            place: Some(head("location")).filter(|l| !l.is_empty()),
            kind: head("content-type"),
            name,
            body: reply.bytes().await?.to_vec(),
        })
    }

    /// The port was only noted down, anyone may listen there by now. So the
    /// call is signed for it and the administrator key stays here.
    async fn sign_in(&self) -> Result<()> {
        *self.cookie.lock().unwrap() = None;
        let client = kurouter_core::local::Client::new(self.directory.clone(), self.port, Duration::from_secs(15), 4096)?;
        let answer = client
            .invoke(&serde_json::json!({"name": "session", "arguments": {"port": self.port}}))
            .await
            .context("本机的服务没有认出这份数据，请确认它用的是同一个数据目录和版本")?;
        let cookie = answer["cookie"].as_str().filter(|c| c.len() < 200).context("管理服务的回答有误")?;
        *self.cookie.lock().unwrap() = Some(cookie.to_owned());
        Ok(())
    }

    /// Sends one request, signing in first when the service asks for it.
    async fn ask(&self, http: &reqwest::Client, path: &str, body: &Body, key: bool) -> Result<Answer> {
        if self.cookie.lock().unwrap().is_none() {
            self.sign_in().await?;
        }
        let answer = self.once(http, path, body, key).await?;
        let out = answer.status == 401 || answer.place.as_deref() == Some("/manage/login");
        // Signing out is meant, everything else signs in again.
        if out && !path.starts_with("/manage/log") {
            self.sign_in().await?;
            return self.once(http, path, body, key).await;
        }
        Ok(answer)
    }

    fn open(&self, url: &str, body: Body, known: &[String]) -> Result<Reply> {
        let http = http()?;
        let run = async {
            let mut url = url.to_owned();
            let mut body = body;
            for _ in 0..6 {
                let path = url.split('#').next().unwrap_or("/").to_owned();
                let answer = self.ask(&http, &path, &body, false).await?;
                if let Some(next) = answer.place {
                    // A fragment survives a redirect which names none.
                    let hash = url.split_once('#').map(|h| h.1.to_owned());
                    url = match hash {
                        Some(h) if !next.contains('#') => format!("{next}#{h}"),
                        _ => next,
                    };
                    body = Body::None;
                    continue;
                }
                if answer.kind.starts_with("text/csv") {
                    return Ok(Reply::Saved(save(&downloads(), &answer.name, &answer.body).context("写不了下载目录，没有保存")?));
                }
                if !answer.kind.starts_with("text/html") {
                    bail!("服务没有给出页面（{}）", answer.status);
                }
                let html = String::from_utf8_lossy(&answer.body).into_owned();
                let sheet = Page::style_url(&html).unwrap_or_default();
                let css = if sheet.is_empty() || known.contains(&sheet) {
                    None
                } else {
                    Some(String::from_utf8_lossy(&self.ask(&http, &sheet, &Body::None, false).await?.body).into_owned())
                };
                let mut images = Vec::new();
                for path in Page::images(&html) {
                    if known.contains(&path) {
                        continue;
                    }
                    // A page without one of its icons is still a page.
                    let answer = self.ask(&http, &path, &Body::None, false).await?;
                    let svg = answer.status == 200 && answer.kind.starts_with("image/svg+xml");
                    images.push((path, if svg { String::from_utf8_lossy(&answer.body).into_owned() } else { String::new() }));
                }
                return Ok(Reply::Page { url, html, sheet, css, images, scroll: None, back: false });
            }
            bail!("页面跳转太多次")
        };
        block(run)?
    }

    fn key(&self, client: &str) -> Result<String, &'static str> {
        const FAILED: &str = "读取失败，请刷新后重试";
        let run = || -> Result<Answer> {
            let http = http()?;
            block(self.ask(&http, "/manage/client/value", &Body::Form(format!("id={}", escape(client))), true))?
        };
        let answer = run().map_err(|_| FAILED)?;
        match answer.status {
            200 => serde_json::from_slice(&answer.body).map_err(|_| FAILED),
            401 => Err("登录已过期，请重新登录"),
            409 => Err("密钥不可用，请检查来源或刷新"),
            _ => Err(FAILED),
        }
    }
}

fn http() -> Result<reqwest::Client> {
    // A package is unpacked, checked and loaded before the service answers.
    Ok(reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(100)).build()?)
}
fn block<T>(work: impl Future<Output = T>) -> Result<T> {
    Ok(tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(work))
}

fn home() -> PathBuf {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map_or_else(|| PathBuf::from("."), PathBuf::from)
}
/// Downloads when there is such a folder.
fn downloads() -> PathBuf {
    ["Downloads", "下载"].iter().map(|n| home().join(n)).find(|p| p.is_dir()).unwrap_or_else(home)
}
/// Never replaces a file which is already there.
fn save(folder: &Path, name: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    let name = name.rsplit(['/', '\\']).next().filter(|n| !n.is_empty()).unwrap_or("usage.csv");
    let (stem, kind) = name.rsplit_once('.').unwrap_or((name, "csv"));
    for n in 1..100 {
        let path = folder.join(if n == 1 { format!("{stem}.{kind}") } else { format!("{stem} ({n}).{kind}") });
        match std::fs::File::create_new(&path) {
            Ok(mut file) => return file.write_all(bytes).map(|()| path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(std::io::ErrorKind::AlreadyExists.into())
}

/// Folders and ZIP files, for choosing a package on this machine.
struct Files {
    folder: PathBuf,
    list: Vec<(String, bool)>,
    problem: bool,
}
impl Files {
    fn open(folder: PathBuf) -> Self {
        let read = std::fs::read_dir(&folder);
        let problem = read.is_err();
        let mut list: Vec<_> = read
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let dir = e.path().is_dir();
                (!name.starts_with('.') && (dir || name.to_ascii_lowercase().ends_with(".zip"))).then_some((name, dir))
            })
            .collect();
        list.sort_by_key(|(name, dir)| (!dir, name.to_lowercase()));
        Self { folder, list, problem }
    }
}

enum Overlay {
    Menu { id: usize, rows: Rows, at: usize },
    Days { id: usize, month: (i64, u32) },
    Files { id: usize, files: Files },
}

pub struct Window {
    session: Session,
    trouble: Option<String>,
    page: Option<Page>,
    pictures: Pictures,
    sheets: HashMap<String, Rc<Sheet>>,
    kept: HashMap<String, String>,
    /// Pages to go back to, with how far they were scrolled.
    past: Vec<(String, f32)>,
    pending: Option<mpsc::Receiver<Reply>>,
    overlay: Option<Overlay>,
    fresh: bool,
    notice: Option<(String, f64)>,
    /// When a page which waits for something is asked again. The service may
    /// be away for a moment then, which is no news.
    again: Option<f64>,
    serial: u64,
}

impl Window {
    pub fn new(ctx: &egui::Context, session: Result<Session, String>) -> Self {
        let (session, trouble) = match session {
            Ok(session) => (session, None),
            Err(why) => (Session::new(PathBuf::new(), 0), Some(why)),
        };
        let mut window = Self {
            session,
            trouble,
            page: None,
            pictures: Pictures::default(),
            sheets: HashMap::new(),
            kept: HashMap::new(),
            past: Vec::new(),
            pending: None,
            overlay: None,
            fresh: false,
            notice: None,
            again: None,
            serial: 0,
        };
        if window.trouble.is_none() {
            window.go(ctx, HOME.into(), Body::None, None, false);
        }
        window
    }

    fn work(&mut self, ctx: &egui::Context, run: impl FnOnce() -> Reply + Send + 'static) {
        let (tx, rx) = mpsc::sync_channel(1);
        self.pending = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(run());
            ctx.request_repaint();
        });
    }

    fn go(&mut self, ctx: &egui::Context, url: String, body: Body, scroll: Option<f32>, back: bool) {
        // A page answers one thing at a time. A second press waits for it.
        if self.pending.is_some() {
            return;
        }
        let session = self.session.clone();
        let known: Vec<_> = self.sheets.keys().chain(self.pictures.images.keys()).cloned().collect();
        self.work(ctx, move || match session.open(&url, body, &known) {
            Ok(Reply::Page { url, html, sheet, css, images, .. }) => Reply::Page { url, html, sheet, css, images, scroll, back },
            Ok(other) => other,
            Err(e) => Reply::Failed(e.to_string()),
        });
    }

    fn poll(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.pending else { return };
        let reply = match rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return,
            Ok(reply) => reply,
            Err(_) => Reply::Failed("操作中断，请刷新后核对。".into()),
        };
        self.pending = None;
        let now = ctx.input(|i| i.time);
        match reply {
            Reply::Page { url, html, sheet, css, images, scroll, back } => {
                self.pictures.learn(images);
                if let Some(css) = css {
                    self.sheets.insert(sheet.clone(), Rc::new(Sheet::parse(&css)));
                }
                let rules = self.sheets.get(&sheet).cloned().unwrap_or_default();
                if let Some(old) = self.page.take() {
                    self.kept.extend(old.kept());
                    if !back && old.url.split('#').next() != url.split('#').next() {
                        if self.past.len() >= 50 {
                            self.past.remove(0);
                        }
                        self.past.push((old.url.clone(), old.scroll));
                    }
                }
                self.serial += 1;
                let mut page = Page::new(url, &html, rules, &self.kept, self.serial);
                if let Some(y) = scroll {
                    page.scroll = y;
                    page.seek = false;
                }
                self.page = Some(page);
                self.overlay = None;
                self.again = None;
            }
            Reply::Saved(path) => self.notice = Some((format!("已保存到 {}", path.display()), now + 8.0)),
            Reply::Key { field, show, value } => {
                if let Some(page) = &mut self.page
                    && let Some(text) = page.key_value(field, show, value, now)
                {
                    ctx.copy_text(text);
                }
            }
            Reply::Failed(_) if self.again.take().is_some() => {}
            Reply::Failed(why) => self.notice = Some((why, now + 8.0)),
        }
    }

    fn run(&mut self, ctx: &egui::Context, wants: Vec<Want>) {
        for want in wants {
            match want {
                Want::Go(url) => self.go(ctx, url, Body::None, None, false),
                Want::Send { url, fields, file } => {
                    let body = match file {
                        Some((name, file)) => Body::Package { name, file },
                        None => Body::Form(query(&fields)),
                    };
                    self.go(ctx, url, body, None, false);
                }
                Want::Outside(url) => ctx.open_url(egui::OpenUrl::new_tab(url)),
                Want::Copy(text) => ctx.copy_text(text),
                Want::Key { field, client, show } => {
                    if self.pending.is_none() {
                        let session = self.session.clone();
                        self.work(ctx, move || Reply::Key { field, show, value: session.key(&client) });
                    }
                }
                Want::Menu(id) => {
                    if let Some(page) = &self.page {
                        let rows = page.rows(id);
                        let at = rows.iter().position(|r| r.2).unwrap_or(0);
                        self.overlay = Some(Overlay::Menu { id, rows, at });
                        self.fresh = true;
                    }
                }
                Want::Days(id) => {
                    if let Some(page) = &self.page {
                        let part = |n: usize| page.value(id).split(['-', 'T']).nth(n).and_then(|v| v.parse::<i64>().ok());
                        let today = kurouter_core::access::date_text((kurouter_core::oauth::unix_time() + 28800) / 86400);
                        let now = |n: usize| today.split('-').nth(n).and_then(|v| v.parse().ok()).unwrap_or(1);
                        let month = (part(0).filter(|y| (1970..3000).contains(y)).unwrap_or_else(|| now(0)), part(1).filter(|m| (1..=12).contains(m)).unwrap_or_else(|| now(1)) as u32);
                        self.overlay = Some(Overlay::Days { id, month });
                        self.fresh = true;
                    }
                }
                Want::File(id) => {
                    self.overlay = Some(Overlay::Files { id, files: Files::open(downloads()) });
                    self.fresh = true;
                }
            }
        }
    }

    /// Lists which hang below an input.
    fn overlay(&mut self, ctx: &egui::Context) {
        let Some(mut overlay) = self.overlay.take() else { return };
        let Some(page) = &mut self.page else { return };
        let now = ctx.input(|i| i.time);
        let screen = ctx.content_rect();
        let mut chosen = None;
        let mut close = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        let id = match &overlay {
            Overlay::Menu { id, .. } | Overlay::Days { id, .. } | Overlay::Files { id, .. } => *id,
        };
        let place = page.place(id).unwrap_or(Rect::from_center_size(screen.center(), vec2(200.0, 30.0)));
        let frame = egui::Frame::new().fill(BG_CARD).stroke(egui::Stroke::new(1.0, BORDER_CONTROL)).corner_radius(6).shadow(egui::Shadow { offset: [0, 4], blur: 14, spread: 0, color: egui::Color32::from_black_alpha(30) });
        let area = |at: egui::Pos2| egui::Area::new(egui::Id::new("overlay")).order(egui::Order::Tooltip).fixed_pos(at).constrain_to(screen);
        let below = pos2(place.left(), place.bottom() + 2.0);
        let shown = match &mut overlay {
            Overlay::Menu { rows, at, .. } => {
                let (up, down, enter) = ctx.input(|i| (i.key_pressed(egui::Key::ArrowUp), i.key_pressed(egui::Key::ArrowDown), i.key_pressed(egui::Key::Enter) || i.key_pressed(egui::Key::Space)));
                if up {
                    *at = at.saturating_sub(1);
                }
                if down {
                    *at = (*at + 1).min(rows.len().saturating_sub(1));
                }
                if enter && !self.fresh {
                    chosen = rows.get(*at).map(|r| r.0.clone());
                }
                let height = (rows.len() as f32 * 26.0 + 8.0).min(360.0).min(screen.height() - 16.0);
                // Above the input when there is no room below.
                let top = if below.y + height > screen.bottom() && place.top() - height - 2.0 > screen.top() { place.top() - height - 2.0 } else { below.y };
                area(pos2(below.x, top)).show(ctx, |ui| {
                    frame.inner_margin(4).show(ui, |ui| {
                        egui::ScrollArea::vertical().max_height(height - 8.0).show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 0.0;
                            let widest = rows.iter().map(|r| ui.painter().layout_no_wrap(r.1.clone(), egui::FontId::proportional(13.3), TEXT_PRIMARY).size().x).fold(0.0, f32::max);
                            let width = (widest + 24.0).max(place.width() - 8.0).min(screen.width() - 24.0);
                            for (i, (value, label, _)) in rows.iter().enumerate() {
                                let (rect, hit) = ui.allocate_exact_size(vec2(width, 26.0), egui::Sense::click());
                                if hit.hovered() && ctx.input(|i| i.pointer.delta() != egui::Vec2::ZERO) {
                                    *at = i;
                                }
                                let on = *at == i;
                                if on {
                                    ui.painter().rect_filled(rect, 4.0, PRIMARY);
                                    if up || down || self.fresh {
                                        hit.scroll_to_me(None);
                                    }
                                }
                                let color = if on { egui::Color32::WHITE } else { TEXT_PRIMARY };
                                ui.painter().text(rect.left_center() + vec2(9.0, 0.0), egui::Align2::LEFT_CENTER, label, egui::FontId::proportional(13.3), color);
                                if hit.clicked() {
                                    chosen = Some(value.clone());
                                }
                            }
                        });
                    });
                })
                .response
            }
            Overlay::Days { month, .. } => {
                let current = page.value(id).get(..10).unwrap_or("").to_owned();
                area(below).show(ctx, |ui| frame.inner_margin(12).show(ui, |ui| chosen = form::days(ui, month, &current))).response
            }
            Overlay::Files { files, .. } => {
                let at = pos2(screen.center().x - 260.0, screen.center().y - 200.0);
                let mut next = None;
                let response = area(at)
                    .show(ctx, |ui| {
                        frame.inner_margin(16).show(ui, |ui| {
                            ui.set_width(488.0);
                            ui.label(RichText::new("选择文件").font(bold_font(15.5)).color(TEXT_HEADING));
                            ui.label(RichText::new(files.folder.display().to_string()).size(12.5).color(TEXT_MUTED));
                            ui.separator();
                            egui::ScrollArea::vertical().max_height(290.0).auto_shrink([false, true]).show(ui, |ui| {
                                ui.set_min_height(120.0);
                                if let Some(up) = files.folder.parent()
                                    && ui.link("↑ 上一级").clicked()
                                {
                                    next = Some(up.to_owned());
                                }
                                if files.problem {
                                    ui.label("打不开这个文件夹。");
                                } else if files.list.is_empty() {
                                    ui.label(RichText::new("这里没有 ZIP 文件。").color(TEXT_MUTED));
                                }
                                for (name, dir) in &files.list {
                                    let label = if *dir { format!("{name}/") } else { name.clone() };
                                    if ui.selectable_label(false, RichText::new(label).size(13.5)).clicked() {
                                        let path = files.folder.join(name);
                                        if *dir { next = Some(path) } else { chosen = Some(path.display().to_string()) }
                                    }
                                }
                            });
                            ui.separator();
                            if ui.button("取消").clicked() {
                                close = true;
                            }
                        });
                    })
                    .response;
                if let Some(folder) = next {
                    *files = Files::open(folder);
                }
                response
            }
        };
        let outside = ctx.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| !shown.rect.contains(p)));
        close |= outside && !self.fresh;
        self.fresh = false;
        if let Some(value) = chosen {
            let wants = page.picked(id, &value, now);
            self.run(ctx, wants);
            ctx.request_repaint();
        } else if !close {
            self.overlay = Some(overlay);
        } else {
            ctx.request_repaint();
        }
    }

    fn keys(&mut self, ctx: &egui::Context) {
        use egui::{Key, PointerButton};
        let (again, back) = ctx.input(|i| {
            let again = i.key_pressed(Key::F5) || (i.modifiers.command && i.key_pressed(Key::R));
            let back = (i.modifiers.alt && i.key_pressed(Key::ArrowLeft)) || i.pointer.button_pressed(PointerButton::Extra1);
            (again, back)
        });
        if again && let Some(page) = &self.page {
            let (url, y) = (page.url.clone(), page.scroll);
            self.go(ctx, url, Body::None, Some(y), true);
        }
        if back
            && self.pending.is_none()
            && let Some((url, y)) = self.past.pop()
        {
            self.go(ctx, url, Body::None, Some(y), true);
        }
    }

    /// `data-again` marks a page whose content changes by itself.
    fn wait(&mut self, ctx: &egui::Context) {
        let Some(page) = self.page.as_ref().filter(|p| p.changing() && self.pending.is_none()) else { return };
        let now = ctx.input(|i| i.time);
        match self.again {
            Some(at) if at <= now => {
                let (url, y) = (page.url.clone(), page.scroll);
                self.go(ctx, url, Body::None, Some(y), true);
            }
            Some(at) => ctx.request_repaint_after(Duration::from_secs_f64(at - now)),
            None => {
                self.again = Some(now + 1.5);
                ctx.request_repaint_after(Duration::from_millis(1500));
            }
        }
    }

    fn message(&mut self, ctx: &egui::Context) {
        let Some((text, until)) = &self.notice else { return };
        let left = until - ctx.input(|i| i.time);
        if left <= 0.0 {
            self.notice = None;
            return;
        }
        ctx.request_repaint_after(Duration::from_secs_f64(left));
        egui::Area::new(egui::Id::new("message")).order(egui::Order::Tooltip).anchor(egui::Align2::CENTER_BOTTOM, vec2(0.0, -20.0)).interactable(false).show(ctx, |ui| {
            egui::Frame::new().fill(TEXT_HEADING).corner_radius(8).inner_margin(egui::Margin::symmetric(15, 9)).show(ui, |ui| {
                ui.label(RichText::new(text).size(13.5).color(egui::Color32::WHITE));
            });
        });
    }
}

impl egui_software_backend::App for Window {
    fn update(&mut self, ctx: &egui::Context, _: &mut egui_software_backend::SoftwareBackend) {
        self.poll(ctx);
        self.keys(ctx);
        self.wait(ctx);
        let dropped = ctx.input(|i| i.raw.dropped_files.iter().find_map(|f| f.path.clone()));
        if let Some(path) = dropped.filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip")))
            && let Some(page) = &mut self.page
            && let Some(id) = page.file_input()
        {
            page.picked(id, &path.display().to_string(), 0.0);
        }
        let blocked = self.overlay.is_some();
        let mut wants = Vec::new();
        let mut retry = false;
        egui::CentralPanel::default().frame(egui::Frame::new().fill(BG_APP)).show(ctx, |ui| match &mut self.page {
            Some(page) => wants = page.show(ui, &mut self.pictures, blocked),
            None => {
                ui.vertical_centered(|ui| {
                    ui.add_space(ui.available_height() / 2.0 - 40.0);
                    if let Some(why) = &self.trouble {
                        ui.label(RichText::new("网关没有启动").font(bold_font(16.0)).color(TEXT_HEADING));
                        ui.label(why);
                    } else if self.pending.is_some() {
                        ui.label(RichText::new("正在打开…").color(TEXT_MUTED));
                    } else {
                        ui.label("连不上网关的管理服务，请确认它在运行。");
                        ui.add_space(8.0);
                        retry = ui.button("重试").clicked();
                    }
                });
            }
        });
        if retry {
            self.go(ctx, HOME.into(), Body::None, None, false);
        }
        self.overlay(ctx);
        self.run(ctx, wants);
        self.message(ctx);
        if self.pending.is_some() {
            ctx.set_cursor_icon(egui::CursorIcon::Progress);
        }
    }
}

/// Without a session the window tells why the service did not start.
pub fn run(session: Result<Session, String>) -> Result<()> {
    let mut window = egui::ViewportBuilder::default().with_title("Kurouter").with_inner_size([1180.0, 780.0]).with_min_inner_size([770.0, 510.0]);
    window.icon = crate::frame::icon().map(Arc::new);
    let mut settings = egui_software_backend::SoftwareBackendAppConfiguration::new().viewport_builder(window);
    // Draw into the window buffer directly instead of keeping rendered pages.
    settings.caching = false;
    let port = session.as_ref().map_or(0, |s| s.port);
    let mut session = Some(session);
    egui_software_backend::run_app_with_software_backend(settings, move |ctx| {
        crate::setup_ui(&ctx);
        crate::frame::settle(&ctx, port);
        Window::new(&ctx, session.take().expect("one window"))
    })
    .map_err(|_| anyhow::anyhow!("无法打开窗口"))
}
