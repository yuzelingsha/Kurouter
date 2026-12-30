//! Looking for a new version, and installing it.
use super::{Web, WebResult, views};
use crate::update::{self, State as Update};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{Html, IntoResponse, Redirect},
};
use maud::{Markup, html};
use std::sync::Arc;

const PAGE: &str = "/manage/release";

pub(super) async fn act(State(web): State<Arc<Web>>, Path(action): Path<String>) -> WebResult {
    match action.as_str() {
        "check" => web.updates.check().await,
        "install" => {
            update::supported()?;
            let quit = web.quit.clone();
            web.updates.install(move || quit.cancel());
        }
        _ => return Err(super::Problem(StatusCode::NOT_FOUND, "操作不存在".into())),
    }
    Ok(Redirect::to(PAGE).into_response())
}

pub(super) async fn page(State(web): State<Arc<Web>>) -> WebResult {
    let store = web.store.clone();
    let saved = tokio::task::spawn_blocking(move || store.load()).await.map_err(anyhow::Error::from)??;
    let run = web.run.lock().await;
    let running = run.gateway.as_ref().filter(|g| !g.is_finished()).map(|g| g.address.port());
    let (changed, retrying) = (running.is_some() && saved.revision != run.revision, run.desired && running.is_none());
    drop(run);
    let body = panel(&web.updates.state(), update::supported().err().map(|e| e.to_string()));
    Ok(Html(views::layout("release", running, saved.config.settings.port, changed, &Default::default(), retrying, body).into_string()).into_response())
}

fn panel(state: &Update, manual: Option<String>) -> Markup {
    let ask = |label: &str| html! {form.inline method="post" action="/manage/release/check" {button{(views::icon("refresh")) (label)}}};
    let mb = |n: u64| format!("{:.1}", n as f64 / 1048576.0);
    html! { div.preferences { section.panel.release {
        div.rowhead { h2{"更新"} span.count{(update::current())} }
        @match state {
            Update::Idle => {p.muted{"点一下看看有没有新版。平时不会自动检查。"} (ask("检查更新"))}
            Update::Latest => {p role="status"{"已经是最新版。"} (ask("再查一次"))}
            Update::Checking => {p role="status" data-again{"正在检查…"}}
            Update::Found(version) => {
                p role="status"{"有新版 " strong{(version)} "。" a href=(update::notes(version)) target="_blank" rel="noreferrer"{"看看改了什么"}}
                @if let Some(why)=manual {p.notice{(why)}} @else {
                    p.muted{"下载后会检查签名，再覆盖现在的程序并重启。账号、密钥和设置都会保留，正在进行的请求会中断。"}
                    form.inline method="post" action="/manage/release/install" {button.primary{(views::icon("download")) "更新并重启"}}
                }
            }
            Update::Loading{version,done,size} => {
                p role="status" data-again{"正在下载 " (version) "，" (mb(*done)) @if *size>0 {" / " (mb(*size))} " MB。"}
                p.muted{"装好以后会自己重启，可以先去看别的页面。"}
            }
            Update::Restarting(version) => {p role="status" data-again{"正在换成 " (version) "，几秒后恢复。"}}
            Update::Failed(why) => {p.error role="alert"{(why)} (ask("重新检查"))}
        }
    } } }
}

/// Loads only while the service runs, see `data-again` in `page.js`.
pub(super) async fn sign() -> impl IntoResponse {
    ([("content-type", "image/svg+xml"), ("cache-control", "no-store")], r#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>"#)
}
