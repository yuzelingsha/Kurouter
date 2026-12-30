use super::*;
use kurouter_core::access::{Usage, UsageRange, UsageReport, is_client_id};
use maud::{Markup, html};

fn range_for(filter: &Filter, default_days: u64) -> anyhow::Result<UsageRange> {
    if filter.custom_dates() {
        UsageRange::dates(&filter.start_date, &filter.end_date)
    } else {
        UsageRange::recent(filter.days.unwrap_or(default_days).clamp(1, 366))
    }
}

fn date(day: u64) -> String {
    time::OffsetDateTime::from_unix_timestamp((day * 86400) as i64)
        .map(|t| t.date().to_string()).unwrap_or_default()
}

// A real button, so the current range never reads like a line of text.
fn date_picker(filter: &Filter, range: UsageRange, section: &str) -> Markup {
    let start = date(range.first());
    let end = date(range.last());
    let min = date(range.today().saturating_sub(365));
    let max = date(range.today());
    let custom = filter.custom_dates();
    html! {
        details.date-pop.custom[custom] {
            summary.button title="选择开始和结束日期（北京时间）" {
                (views::icon("calendar"))
                @if custom {(&start[5..]) @if start!=end {" – " (&end[5..])}} @else {"自定义日期"}
                (views::icon("down"))
            }
            form method="get" action={"/manage/overview#" (section)} {
                (views::overview_fields(filter,&["days","start_date","end_date","page"]))
                label{"开始" input type="date" name="start_date" required min=(min) max=(max) value=(start);}
                label{"结束" input type="date" name="end_date" required min=(min) max=(max) value=(end);}
                button.primary {"查看"}
            }
        }
    }
}
fn names(web: &Web) -> BTreeMap<String, String> {
    web.service
        .access
        .clients()
        .into_iter()
        .map(|c| (c.id, c.name))
        .collect()
}
pub(super) fn amount(n: u64) -> String {
    let s = n.to_string();
    let mut value = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            value.push(',');
        }
        value.push(c);
    }
    value
}

// Compact figures for tiles and narrow tables. Callers keep the exact value in a title.
pub(super) fn brief(n: u64) -> String {
    let scaled = |unit: f64, name: &str| {
        let v = n as f64 / unit;
        let text = if v < 10.0 { format!("{v:.2}") } else if v < 1000.0 { format!("{v:.1}") } else { format!("{v:.0}") };
        let text = if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.') } else { &text };
        format!("{text} {name}")
    };
    match n {
        0..=99_999 => amount(n),
        100_000..=99_999_999 => scaled(1e4, "万"),
        _ => scaled(1e8, "亿"),
    }
}
pub(super) fn brief_tokens(n: Option<u64>) -> Markup {
    html! {@if let Some(n)=n {span title=(amount(n)) {(brief(n))}} @else {span title="上游未上报" {"—"}}}
}

pub(super) fn tokens(n: Option<u64>) -> String {
    n.map(amount).unwrap_or_else(|| "—".into())
}

pub(super) const TOKEN_METRICS: [(&str, &str); 4] = [
    ("input", "输入"),
    ("output", "输出"),
    ("read", "缓存读取"),
    ("write", "缓存写入"),
];

pub(super) fn token_label(metric: &str) -> Option<&'static str> {
    TOKEN_METRICS.iter().find(|(key, _)| *key == metric).map(|(_, label)| *label)
}

fn token_value(u: &Usage, metric: &str) -> Option<u64> {
    match metric {
        "input" => u.input,
        "output" => u.output,
        "read" => u.cache_read,
        "write" => u.cache_write,
        _ => None,
    }
}

fn success_rate(u: &Usage) -> String {
    let settled = u.succeeded + u.failed;
    if settled == 0 { return "—".into(); }
    let pct = 100.0 * u.succeeded as f64 / settled as f64;
    if u.failed > 0 && pct > 99.9 { "99.9%".into() } else { format!("{pct:.1}%").replace(".0%", "%") }
}

struct Dot {
    axis: String,
    title: String,
    href: Option<String>,
    // None means no reading for this slot, never zero.
    value: Option<u64>,
    failed: Option<u64>,
}

// An even upper bound keeps the middle grid line on a whole number.
fn ceiling(peak: u64) -> u64 {
    let mut unit = 1u64;
    loop {
        for m in [2, 4, 6, 8, 10] {
            if m * unit >= peak { return m * unit; }
        }
        unit = unit.saturating_mul(10);
    }
}

fn line_chart(name: &str, dots: &[Dot], unit: &str, every: usize) -> Markup {
    const H: f64 = 100.0;
    let top = ceiling(dots.iter().filter_map(|d| d.value.max(d.failed)).max().unwrap_or(0));
    let x = |i: usize| (i as f64 + 0.5) * 1000.0 / dots.len().max(1) as f64;
    let y = |v: u64| H - 1.0 - (H - 2.0) * v as f64 / top as f64;
    let runs = |pick: &dyn Fn(&Dot) -> Option<u64>| {
        let mut runs: Vec<Vec<(f64, f64)>> = vec![Vec::new()];
        for (i, d) in dots.iter().enumerate() {
            match pick(d) {
                Some(v) => runs.last_mut().unwrap().push((x(i), y(v))),
                None if !runs.last().unwrap().is_empty() => runs.push(Vec::new()),
                None => {}
            }
        }
        runs.retain(|r| !r.is_empty());
        runs
    };
    let path = |run: &[(f64, f64)]| run.iter().enumerate()
        .map(|(i, (x, y))| format!("{}{x:.1} {y:.2}", if i == 0 { "M" } else { "L" })).collect::<String>();
    let main = runs(&|d| d.value);
    let bad = if dots.iter().any(|d| d.failed.is_some_and(|n| n > 0)) { runs(&|d| d.failed) } else { Vec::new() };
    let marks = |list: &[Vec<(f64, f64)>]| list.iter().flatten()
        .map(|(x, y)| format!("M{x:.1} {y:.2}h0")).collect::<String>();
    let edge = (dots.len() / 5).max(1);
    html! {
        div.line-chart role="group" aria-label=(name) {
            div.chart-y aria-hidden="true" { span{(brief(top))} span{(brief(top / 2))} span{"0"} }
            div.chart-plot {
                svg viewBox="0 0 1000 100" preserveAspectRatio="none" aria-hidden="true" {
                    path.grid d="M0 1H1000M0 50H1000M0 99H1000" {}
                    @for run in &main {
                        @if run.len()>1 {path.area d={(path(run)) "L" (format!("{:.1}",run[run.len()-1].0)) " 99L" (format!("{:.1}",run[0].0)) " 99Z"} {}}
                        path.line d=(path(run)) {}
                    }
                    path.dots d=(marks(&main)) {}
                    @for run in &bad {path.line.bad d=(path(run)) {}}
                }
                div.chart-hits {
                    @for (i,d) in dots.iter().enumerate() {
                        @let tip=html!{
                            span.chart-tip.start[i<edge].end[i+edge>=dots.len()] {
                                b{(d.title)}
                                @if let Some(v)=d.value {
                                    span{(amount(v)) " " (unit)}
                                    @if let Some(f)=d.failed.filter(|n|*n>0) {span.error{"失败 " (amount(f))}}
                                } @else {span{"暂无数据"}}
                            }
                        };
                        @if let Some(url)=&d.href {a href=(url) aria-label={(d.title) "，" @if let Some(v)=d.value {(amount(v)) " " (unit)} @else {"暂无数据"} "，在下方查看这一天"} {(tip)}}
                        @else {span{(tip)}}
                    }
                }
            }
            div.chart-axis aria-hidden="true" {
                @for (i,d) in dots.iter().enumerate() {span{@if i%every==0 {(d.axis)}}}
            }
        }
    }
}

pub(super) struct OverviewUsage {
    pub home: Markup,
    pub body: Markup,
}

// The home figures always cover the whole Beijing day, including revoked keys.
// The addresses sit beside the charts, and must stay readable without them.
pub(super) async fn panel(web: &Web, filter: &Filter, aside: Markup) -> OverviewUsage {
    let body = scoped_panel(web, filter).await;
    let access = web.service.access.clone();
    let loaded = tokio::task::spawn_blocking(move || -> Result<_> {
        let week = access.usage_report(7, None, None)?.daily;
        let today = access.channel_report_in(UsageRange::recent(1)?, None, None)?;
        Ok((week, today))
    }).await;
    let home = match loaded {
        Ok(Ok((week, today))) => home_usage(&week, &today, filter, aside),
        _ => html! {div.notice role="alert" {
            "暂时无法读取用量。" a.button.mini href=(views::refresh_url(OVERVIEW,"today")) {"重试"}
        } section.panel{(aside)}},
    };
    OverviewUsage {home, body}
}

// Narrow the split below to one day without leaving the page.
fn day_url(filter: &Filter, day: &str) -> String {
    Filter { start_date: day.into(), end_date: day.into(), ..filter.clone() }.ranking_url(1, &filter.rank)
}

fn home_usage(
    week: &[(String, Usage)],
    hours: &kurouter_core::access::hourly::ChannelReport,
    filter: &Filter,
    aside: Markup,
) -> Markup {
    let empty = Usage::default();
    let (day, u) = week.last().map_or(("", &empty), |(d, u)| (d.as_str(), u));
    let plot = token_label(&filter.plot).map_or("", |_| filter.plot.as_str());
    let unit = if plot.is_empty() { "次" } else { "Token" };
    let since = (hours.since + 28800) / 3600;
    let by_hour: Vec<_> = (0..24).map(|h| {
        let point = hours.points.get(h).filter(|(hour, _)| *hour >= since).map(|(_, u)| u);
        let value = point.map(|u| match plot {
            "input" => u.input.total,
            "output" => u.output.total,
            "read" => u.read.total,
            "write" => u.write.total,
            _ => Some(u.requests),
        }.unwrap_or(0));
        Dot {
            axis: format!("{h}:00"),
            title: format!("今天 {h:02}:00 – {:02}:00", h + 1),
            href: None,
            value,
            failed: point.filter(|_| plot.is_empty()).map(|u| u.failed),
        }
    }).collect();
    let by_day: Vec<_> = week.iter().enumerate().map(|(i, (d, u))| Dot {
        axis: if i + 1 == week.len() { "今天".into() } else { d[5..].to_owned() },
        title: d.clone(),
        href: Some(day_url(filter, d)),
        value: Some(if plot.is_empty() { u.requests } else { token_value(u, plot).unwrap_or(0) }),
        failed: plot.is_empty().then_some(u.failed),
    }).collect();
    let total: u64 = by_day.iter().filter_map(|d| d.value).sum();
    let hit = hours.total.hit_rate();
    let legend = html! {
        @if plot.is_empty() {span.chart-legend{span.legend-item{"全部请求"} span.legend-item.bad{"失败"}}}
    };
    html! {
        section.panel.home-usage id="today" {
            div.rowhead {
                h2{"今日用量"}
                a.button.mini href=(day_url(filter,day)) {"看今天谁在用" (views::icon("down"))}
            }
            div.stat-tiles {
                div.stat {
                    span{"请求"}
                    strong{(amount(u.requests))}
                    small{
                        @if u.requests==0 {"今天还没有请求"}
                        @else {"成功率 " (success_rate(u))
                            @if u.failed>0 {" · " a.error href=(Filter{errors:"failed".into(),..filter.clear_requests()}.request_url()) {"失败 " (amount(u.failed))}}
                            @if u.cancelled>0 {" · 取消 " (amount(u.cancelled))}
                        }
                    }
                }
                div.stat {span{"输入 Token"} strong{(brief_tokens(u.input))} small{"其中缓存 " (brief_tokens(u.cache_read))}}
                div.stat {span{"输出 Token"} strong{(brief_tokens(u.output))} small{"流式 " (amount(u.streamed)) " 次"}}
                div.stat {
                    span title="缓存读取量 ÷ 同一批请求的输入量" {"缓存命中率"}
                    strong{@if let Some(n)=hit {(format!("{:.1}%",n*100.0))} @else {"—"}}
                    small{@if hours.total.samples==0 {"暂无可计算的请求"} @else {"按 " (amount(hours.total.samples)) " 次请求计算"}}
                }
            }
            div.today-split {
            div.today-charts {
                input.choice type="radio" name="span" id="span-day" data-keep checked;
                input.choice type="radio" name="span" id="span-week" data-keep;
                div.chart-switch {
                    div.tabs role="group" aria-label="时间范围" {
                        label for="span-day" {"今天"}
                        label for="span-week" {"近 7 天"}
                    }
                    div.tabs aria-label="图表指标" {
                        @for (key,label) in std::iter::once(("","请求数")).chain(TOKEN_METRICS.into_iter().take(3)) {
                            a href=(Filter{plot:key.into(),..filter.clone()}.overview_url()+"#today") aria-current=[(plot==key).then_some("page")] {(label)}
                        }
                    }
                }
                figure.span-day {
                    figcaption{small{"每小时"} (legend)}
                    (line_chart("今天每小时",&by_hour,unit,3))
                }
                figure.span-week {
                    figcaption{small{"每天，合计 " (brief(total)) " " (unit)} (legend)}
                    (line_chart("近 7 天",&by_day,unit,1))
                }
            }
            (aside)
            }
        }
    }
}

// Models on the left, keys on the right, always for the same dates.
// Choosing a key narrows the model side; the key side keeps every row.
fn distribution(web: &Web, report: &UsageReport, rows: &[kurouter_core::access::DailyUsage], filter: &Filter, range: UsageRange) -> Markup {
    let period = range.days();
    let mut models: Vec<_> = report.models.iter().flat_map(|m| m.iter()).collect();
    let order = match filter.rank.as_str() {
        "failed" => "failed",
        key if token_label(key).is_some() => key,
        _ => "requests",
    };
    let score = |u: &Usage| match order {
        "failed" => Some(u.failed),
        "requests" => Some(u.requests),
        _ => token_value(u, order),
    };
    models.sort_by_key(|(_, u)| std::cmp::Reverse((score(u), u.requests)));
    let clients = names(web);
    let mut keys: BTreeMap<&str, Usage> = clients.keys().filter(|id| is_client_id(id))
        .map(|id| (id.as_str(), Usage::default())).collect();
    let model = filter.usage_model.as_str();
    for r in rows.iter().filter(|r| model.is_empty() || r.model == model) {
        keys.entry(&r.client).or_default().add(&r.usage);
    }
    let mut keys: Vec<_> = keys.into_iter().collect();
    keys.sort_by_key(|(id, u)| (std::cmp::Reverse((score(u), u.requests)), clients.get(*id)));
    let head = |key: &str, name: &str| html! {
        a.current[order==key] aria-current=[(order==key).then_some("true")] href=(filter.ranking_url(period,key))
            title={"按" (name) "排序"} {(name) @if order==key {" ↓"}}
    };
    let header = |first: &str| html! {
        div.split-row.split-head {
            span{(first)}
            span{(head("requests","请求"))} span{(head("failed","失败"))}
            span{(head("input","输入"))} span{(head("output","输出"))} span{(head("read","缓存"))}
        }
    };
    let cells = |u: &Usage, peak: u64| html! {
        span{(amount(u.requests))}
        span.error[u.failed>0]{(amount(u.failed))}
        @for key in ["input","output","read"] {span{(brief_tokens(token_value(u,key)))}}
        svg.split-bar viewBox="0 0 1000 4" preserveAspectRatio="none" aria-hidden="true" {
            rect.good width=(1000.0*u.succeeded as f64/peak as f64) height="4" {}
            rect.bad x=(1000.0*u.succeeded as f64/peak as f64) width=(1000.0*u.failed as f64/peak as f64) height="4" {}
        }
    };
    let model_peak = models.iter().map(|(_, u)| u.requests).max().unwrap_or(0).max(1);
    let key_peak = keys.iter().map(|(_, u)| u.requests).max().unwrap_or(0).max(1);
    let model_row = |name: &str, u: &Usage| html! {
        @let active=name==model;
        a.split-row.selected[active] aria-current=[active.then_some("true")] href=(Filter{usage_model:if active {String::new()} else {name.to_owned()},..filter.clone()}.ranking_url(period,&filter.rank))
            title={(name) @if active {" · 取消筛选"} @else {" · 看哪些 Key 在用"}} {
            span.model-name{(views::model_image(name)) bdi{(name)} @if active {(views::icon("close"))}}
            (cells(u,model_peak))
        }
    };
    let selected = filter.usage_client.as_str();
    let key_row = |id: &str, u: &Usage| html! {
        @let active=id==selected;
        @let url=filter.ledger_client(if active {""} else {id}).ranking_url(period,&filter.rank);
        a.split-row.selected[active] aria-current=[active.then_some("true")] href=(url) title={@if active {"取消筛选"} @else {"左侧只看这个 Key 用了哪些模型"}} {
            span.model-name{(views::icon("key")) bdi{(clients.get(id).map_or("已撤销的 Key",String::as_str))} @if active {(views::icon("close"))}}
            (cells(u,key_peak))
        }
    };
    const SHOWN: usize = 6;
    let list = |rows: Vec<Markup>, more: &str| html! {
        @for row in rows.iter().take(SHOWN) {(row)}
        @if rows.len()>SHOWN {
            details.split-more {
                summary.button.mini {"其余 " (rows.len()-SHOWN) " 个" (more) (views::icon("down"))}
                @for row in rows.iter().skip(SHOWN) {(row)}
            }
        }
    };
    html! {
        section.usage-split id="models-usage" {
            div.section-head {
                h2{"用量分布"}
                div.period-bar {
                    div.tabs aria-label="统计时段" {
                        @for n in [1,7,30] {
                            a href=(filter.preset().ranking_url(n,order)) aria-current=[(!filter.custom_dates() && n==period).then_some("page")] {@if n==1 {"今天"} @else {"近 " (n) " 天"}}
                        }
                    }
                    (date_picker(filter,range,"models-usage"))
                    a.button.square href=(csv_url(filter,range)) title="导出 CSV" aria-label="导出 CSV" {(views::icon("download"))}
                }
            }
            div.split {
                section.panel {
                    div.rowhead {
                        h3{"模型用量" @if !selected.is_empty() {
                            a.chip href=(filter.ledger_client("").ranking_url(period,&filter.rank)) title="取消筛选" {
                                (clients.get(selected).map_or("已撤销的 Key",String::as_str)) (views::icon("close"))
                            }
                        }}
                    }
                    @if models.is_empty() {p.empty{"这段时间没有请求"}}
                    @else {
                        (header("模型"))
                        (list(models.iter().map(|(m,u)|model_row(m,u)).collect(),"模型"))
                    }
                }
                section.panel {
                    div.rowhead {h3{"API Key 用量" @if !model.is_empty() {
                        a.chip href=(Filter{usage_model:String::new(),..filter.clone()}.ranking_url(period,&filter.rank)) title="取消筛选" {(model) (views::icon("close"))}
                    }} a.button.mini href="/manage/api#clients" {"管理 Key" (views::icon("chevron"))}}
                    @if keys.is_empty() {p.empty{"还没有 API Key"}}
                    @else {
                        (header("Key"))
                        (list(keys.iter().map(|(k,u)|key_row(k,u)).collect()," Key"))
                    }
                    @if rows.len()>=KEY_ROWS {small.foot{"记录较多，仅统计了一部分，请缩短日期范围。"}}
                }
            }
        }
    }
}
const KEY_ROWS: usize = 10_001;

// Pin the displayed dates even if the download starts after midnight.
fn csv_url(filter: &Filter, range: UsageRange) -> String {
    let mut params = vec![("start_date", date(range.first())), ("end_date", date(range.last()))];
    for (name, value) in [("usage_model", &filter.usage_model), ("usage_client", &filter.usage_client)] {
        if !value.is_empty() {
            params.push((name, value.clone()));
        }
    }
    Filter::local_query("/manage/usage.csv", params)
}

// Whole-day totals per logical channel, keyed like the hourly ledger.
pub(super) async fn channels_today(web: &Web) -> BTreeMap<String, (u64, u64)> {
    let access = web.service.access.clone();
    let report = tokio::task::spawn_blocking(move || {
        access.channel_report_in(UsageRange::recent(1)?, None, None)
    }).await;
    match report {
        Ok(Ok(report)) => report.channels.into_iter().map(|(k, u)| (k, (u.requests, u.failed))).collect(),
        _ => BTreeMap::new(),
    }
}

async fn scoped_panel(web: &Web, filter: &Filter) -> Markup {
    let range = match range_for(filter, 7) {
        Ok(range) => range,
        Err(error) => return html! {div.notice role="alert" id="models-usage" {
            (error.to_string()) a.button.mini href=(filter.preset().ranking_url(7,&filter.rank)) {"查看近 7 天"}
        }},
    };
    let client = (!filter.usage_client.is_empty()).then(|| filter.usage_client.clone());
    let access = web.service.access.clone();
    let result = tokio::task::spawn_blocking(move || {
        // This one saves the latest calls first, so both sides include them.
        let rows = access.ledger_for(range, None, None, KEY_ROWS)?;
        Ok::<_, anyhow::Error>((access.usage_report_for(range, None, None, client.as_deref())?, rows))
    })
    .await;
    match result {
        Ok(Ok((report, rows))) => distribution(web, &report, &rows, filter, range),
        _ => html! {div.notice id="models-usage" role="alert" {
            "暂时无法读取用量。"
            a.button.mini href=(views::refresh_url(&filter.overview_url(),"models-usage")) {"重试"}
        }},
    }
}

fn csv(text: &str) -> String {
    let guard = if text
        .trim_start()
        .starts_with(['=', '+', '-', '@', '＝', '＋', '－', '＠'])
    {
        "'"
    } else {
        ""
    };
    format!("\"{}{}\"", guard, text.replace('"', "\"\""))
}
pub(super) async fn export(State(web): State<Arc<Web>>, Query(filter): Query<Filter>) -> WebResult {
    Ok((
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=kurouter-usage.csv",
            ),
        ],
        sheet(&web, filter).await?,
    )
        .into_response())
}

pub(super) async fn sheet(web: &Web, filter: Filter) -> Result<String, Problem> {
    use std::fmt::Write;
    let range = range_for(&filter,30)
        .map_err(|e| Problem(StatusCode::BAD_REQUEST,e.to_string()))?;
    filter.check_usage_client()?;
    let client = filter.usage_client;
    let model = filter.usage_model;
    if model.len() > 1024 {
        return Err(Problem(StatusCode::BAD_REQUEST, "模型名过长".into()));
    }
    let access = web.service.access.clone();
    let list = tokio::task::spawn_blocking(move || {
        access.ledger_for(
            range,
            (!model.is_empty()).then_some(model.as_str()),
            (!client.is_empty()).then_some(client.as_str()),
            10001,
        )
    })
    .await
    .context("读取用量失败")??;
    if list.len() > 10000 {
        return Err(Problem(
            StatusCode::PAYLOAD_TOO_LARGE,
            "超过一万行，请缩短导出区间".into(),
        ));
    }
    let clients = names(web);
    let mut out = String::from(
        "\u{feff}日期(UTC+8),API Key ID,API Key 名称,模型,总请求,成功,失败,取消,流式,输入输出均有记录的请求数,输入,输出,缓存读取,缓存写入\r\n",
    );
    let cell = |n: Option<u64>| n.map(|v| v.to_string()).unwrap_or_default();
    for r in list {
        let u = r.usage;
        let label = clients.get(&r.client).map_or("已撤销", String::as_str);
        let _ = write!(
            out,
            "{},{},{},{},{},{},{},{},{},{},{},{},{},{}\r\n",
            r.date,
            csv(&r.client),
            csv(label),
            csv(&r.model),
            u.requests,
            u.succeeded,
            u.failed,
            u.cancelled,
            u.streamed,
            u.measured,
            cell(u.input),
            cell(u.output),
            cell(u.cache_read),
            cell(u.cache_write)
        );
    }
    Ok(out)
}
