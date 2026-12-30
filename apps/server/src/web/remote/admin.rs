use super::*;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(in crate::web) struct AdminForm {
    port: u16,
    issuer: String,
    write: bool,
    pair: String,
    decision: String,
    id: String,
    confirm: bool,
}
pub(in crate::web) async fn manage(
    State(web): State<Arc<Web>>,
    Path(action): Path<String>,
    Form(f): Form<AdminForm>,
) -> WebResult {
    let done = process(&web, &action, f).await?;
    Ok(done)
}
async fn process(web: &Arc<Web>, action: &str, f: AdminForm) -> Result<Response> {
    let remote = &web.remote;
    let done = match action {
        "enable" => {
            let issuer = if f.issuer.trim().is_empty() {
                String::new()
            } else {
                kurouter_core::tunnel::public_url(f.issuer.trim())?
            };
            let config = Config {
                port: f.port,
                issuer,
                write: f.write,
                enabled: true,
            };
            remote.enable(web, config, false).await?;
            "mcp-enabled"
        }
        "retry" => {
            let cfg = remote.lock().await.saved.config.clone();
            ensure!(cfg.enabled, "请先启用远程 MCP");
            remote.enable(web, cfg, true).await?;
            "mcp-enabled"
        }
        "disable" => {
            ensure!(f.confirm, "请确认关闭并撤销全部授权");
            remote.disable().await?;
            "mcp-disabled"
        }
        "review" | "decide" => {
            let mut b = remote.lock().await;
            let pair = f.pair.trim().to_ascii_uppercase();
            let p = undecided(&mut b, &pair)?;
            let req = &p.request;
            if action == "review" {
                return Ok(Html(views::document("审核 MCP 连接",html!{
                    main.entry{section.login{
                        h1{"审核 MCP 连接"}
                        p{"申请连接的客户端 " strong{bdi{(req.registration.name)}}}
                        small{"客户端名称由对方填写。请核对 MCP 配对码和完整回调地址，只批准你发起的连接。"}
                        code.pair-code{(pair)}
                        code dir="ltr"{(req.redirect)}
                        p{"只读权限可查看运行状态、模型设置、账号状态、请求记录及 API Key 名称和用量，不含对话内容。"}
                        @if req.write {p.warning{"读写权限还可启停或重载网关，启停账号、API 供应商和可编辑的路由，调整路由优先级，刷新账号额度和插件模型。"}}
                        form.actions method="post" action="/manage/mcp/decide"{
                            input type="hidden" name="pair" value=(pair);
                            button.primary name="decision" value="read"{"只允许读取"}
                            @if req.write {button name="decision" value="write"{"允许读写"}}
                            button.danger name="decision" value="deny"{"拒绝"}
                        }
                        a href="/manage/remote#mcp"{"返回远程 MCP"}
                    }}
                }).into_string()).into_response());
            }
            p.decision = Some(match f.decision.as_str() {
                "read" => Decision::Allow(false),
                "write" if req.write => Decision::Allow(true),
                "deny" => Decision::Denied,
                _ => bail!("授权范围无效"),
            });
            if f.decision == "deny" {
                "mcp-deny"
            } else {
                "mcp-approve"
            }
        }
        "revoke" => {
            let b = remote.lock().await;
            let mut next = b.saved.clone();
            ensure!(next.grants.remove(&f.id).is_some(), "授权已撤销或过期");
            remote.commit(b, next).await?;
            "mcp-revoked"
        }
        _ => bail!("未知的 MCP 操作"),
    };
    Ok(Redirect::to(&format!("/manage/remote?done={done}#mcp")).into_response())
}

fn undecided<'a>(book: &'a mut Book, pair: &str) -> Result<&'a mut Pending> {
    book.pending
        .get_mut(pair)
        .filter(|p| p.decision.is_none())
        .context("配对码无效、已处理或已过期，请从客户端重新连接")
}

impl Remote {
    pub(in crate::web) async fn panel(&self, done: &str, web_port: u16) -> Markup {
        let running = self
            .listener
            .lock()
            .await
            .as_ref()
            .is_some_and(|l| !l.task.is_finished());
        let b = self.lock().await;
        let cfg = &b.saved.config;
        let note = match done {
            "mcp-enabled" => Some("MCP 已启用，连接前请核对地址。"),
            "mcp-disabled" => Some("MCP 已关闭，已清除客户端授权。"),
            "mcp-approve" => Some("已批准，请回到客户端授权页点击「完成授权」。"),
            "mcp-deny" => Some("已拒绝连接。"),
            "mcp-revoked" => Some("已撤销授权。"),
            _ => None,
        };
        html! {
            section.panel.connect id="mcp" {
                div.rowhead {
                    h2{(views::picture("mcp")) "远程 MCP" span.count{"OAuth"}}
                    div.actions{
                        span.status.live[running]{ @if running {"运行中"} @else if cfg.enabled {"未能启动"} @else {"已关闭"} }
                        a.button.mini href=(views::refresh_url("/manage/remote","mcp")){(views::icon("refresh")) "刷新状态"}
                    }
                }
                @if let Some(text)=note {div.notice.success role="status"{(text) a href="/manage/remote#mcp" aria-label="关闭提示"{"×"}}}
                @if b.corrupt {p.error{"无法读取授权记录，远程 MCP 已停用。请检查数据目录。"}}
                @else if !cfg.enabled {
                    small{"远程应用需经你批准才能连接。本机 stdio 不受影响。"}
                    details.editor {summary{"配置并启用"}
                        form.edit method="post" action="/manage/mcp/enable" {
                            div.fields{
                                label{"本机端口" input type="number" min="1024" max="65535" name="port" value=(cfg.port) required;}
                                label{"MCP 服务地址（HTTPS）" input type="url" name="issuer" value=(cfg.issuer) maxlength="512" placeholder="留空只允许本机访问";}
                            }
                            small{"反向代理需保留原始 Host，并将 X-Forwarded-Proto 设为 https。若共用域名，请单独启用管理端并仅转发 / 和 /manage 路径给它。"}
                            label.check{input name="write" type="checkbox" value="true";"允许客户端申请读写权限，每次新授权都需你批准"}
                            small{"服务重启后仍会启用 MCP。此操作不会启动 Cloudflare 隧道。"}
                            button.primary{"启用 MCP"}
                        }
                    }
                } @else {
                    @if !running {
                        p.error{"无法启动，请检查端口是否被占用，或关闭后重新配置。"}
                        form.inline method="post" action="/manage/mcp/retry"{button name="confirm" value="true"{"重新启动"}}
                    }
                    div.facts{
                        code{(cfg.resource())}
                        span.count{ @if cfg.write{"可申请读写"}@else{"只读"} }
                        small{ @if cfg.issuer.is_empty(){"本机模式"}@else{"本机地址 http://127.0.0.1:" (cfg.port)} }
                    }
                    @if running{
                        h3{"连接新应用"}
                        form.inline.pair-form method="post" action="/manage/mcp/review" autocomplete="off" {
                            input name="pair" placeholder="输入应用显示的 MCP 配对码" aria-label="MCP 配对码" maxlength="12" minlength="12" required;
                            button.primary{"查看申请"}
                        }
                    }
                    small{"只批准自己发起的连接。访问令牌有效期最长 1 小时，授权最长 30 天。"}
                    h3{"已授权的应用 " span.count{(b.saved.grants.len())}}
                    @if b.saved.grants.is_empty(){p.muted{"暂无授权应用"}}@else{
                        div.tablewrap{table{thead{tr{th{"客户端"}th{"权限"}th{"剩余时间"}th{"操作"}}}
                            tbody{@for (id,g) in &b.saved.grants{
                                tr{td{bdi{(b.saved.clients.get(&g.client).map_or("未知客户端",|c|c.name.as_str()))}
                                    small dir="ltr"{(g.redirect)}}
                                    td{(if g.write{"读写"}else{"只读"})}
                                    td{(g.until.saturating_sub(unix_time()).div_ceil(3600)) " 小时"}
                                    td{form.inline method="post" action="/manage/mcp/revoke"{
                                        button.mini.danger name="id" value=(id){"撤销"}
                                    }}
                                }
                            }}
                        }}
                    }
                    details.editor {summary{"关闭远程 MCP"}
                        form.inline method="post" action="/manage/mcp/disable" {
                            label.check{input type="checkbox" name="confirm" value="true" required;"同时撤销全部 MCP 授权并清除客户端注册信息"}
                            button.danger{"确认关闭"}
                        }
                    }
                }
                div.local-mcp {
                    h3{"本机应用用这条命令连接"}
                    (views::copy_field(&format!("kurouter mcp --web-port {web_port}")))
                    small{"需与网关使用同一数据目录。只读连接加 --read-only。"}
                }
            }
        }
    }
}
