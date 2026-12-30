//! Local stdio management. No tool accepts paths, URLs, secret values or
//! arbitrary HTTP calls. stdout is reserved exclusively for JSON-RPC frames.
use anyhow::{Context, Result, ensure};
use kurouter_core::{
    local::{Client, Refused},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    task::JoinSet,
};

pub(crate) const CURRENT: &str = "2026-07-28";
pub(crate) const LEGACY: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
pub(crate) const LIMIT: usize = 64 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Envelope {
    pub time: u64,
    pub nonce: String,
    pub call: Call,
}
#[derive(Serialize, Deserialize)]
#[serde(
    tag = "name",
    content = "arguments",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub(crate) enum Call {
    /// Opens the manager for the desktop window. Only in a signed local call,
    /// and only for the port which it was meant for.
    Session {
        port: u16,
    },
    Status {},
    Usage {
        days: Option<u64>,
        offset: Option<usize>,
    },
    Routes {
        offset: Option<usize>,
    },
    Accounts {},
    Recent {
        limit: Option<usize>,
        offset: Option<usize>,
        errors_only: Option<bool>,
    },
    RenewAccount {
        kind: String,
        id: String,
    },
    PluginStatus {
        plugin: String,
        id: String,
    },
    Quota {
        id: String,
    },
    SetAccount {
        id: String,
        enabled: bool,
    },
    PluginAccount {
        plugin: String,
        id: String,
        action: String,
    },
    SetRoute {
        id: String,
        enabled: bool,
        revision: i64,
        priority: Option<u32>,
    },
    SetSupplier {
        id: String,
        enabled: bool,
        revision: i64,
    },
    Gateway {
        action: String,
    },
}

pub(crate) fn tools(read_only: bool) -> Vec<Value> {
    let mut list = Vec::new();
    let mut add = |name: &str, doc: &str, props: Value, required: &[&str], read: bool| {
        if !read_only || read {
            list.push(json!({"name":name,"description":doc,
                "inputSchema":{"type":"object","properties":props,"additionalProperties":false,"required":required},
                "annotations":{"readOnlyHint":read,"destructiveHint":!read,"openWorldHint":name=="quota"||name=="plugin_account"}}))
        }
    };
    let id = json!({"type":"string","minLength":1,"maxLength":256});
    let rev = json!({"type":"integer","minimum":0});
    let flag = json!({"type":"boolean"});
    add(
        "status",
        "查看网关、系统隧道、模型对比、运行配置版本、插件、内存和本次运行统计。",
        json!({}),
        &[],
        true,
    );
    add(
        "usage",
        "按 API Key 查看累计用量，supplier_usage 单列本次运行各 API 供应商的实际调用。传 days 时按北京时间列出每日每个 API Key 和模型的汇总，每页 100 行。",
        json!({"days":{"type":"integer","minimum":1,"maximum":366},"offset":{"type":"integer","minimum":0,"maximum":1000000}}),
        &[],
        true,
    );
    add(
        "routes",
        "列出当前模型、路由 ID、来源、优先级和冷却状态，每页 48 条。修改前先取 revision。",
        json!({"offset":{"type":"integer","minimum":0}}),
        &[],
        true,
    );
    add(
        "accounts",
        "列出官方和插件账号 ID、类型、授权及模型状态，不返回身份凭据。",
        json!({}),
        &[],
        true,
    );
    add(
        "recent",
        "从新到旧查看保存的调用记录，重启前的也在：请求类型、协议、流式首事件耗时、上游尝试和失败阶段，不含对话内容。errors_only 只列失败和中断，它们一直保留。",
        json!({"limit":{"type":"integer","minimum":1,"maximum":32},"offset":{"type":"integer","minimum":0},"errors_only":flag}),
        &[],
        true,
    );
    add(
        "quota",
        "向官方刷新指定账号额度，暂时避开已耗尽的额度池。",
        json!({"id":id}),
        &["id"],
        false,
    );
    add(
        "set_account",
        "启用或停用已有官方账号。",
        json!({"id":id,"enabled":flag}),
        &["id", "enabled"],
        false,
    );
    add(
        "plugin_account",
        "启停指定插件账号，或刷新它的模型。先用 accounts 查看 plugin 和 id。",
        json!({"plugin":id,"id":id,"action":{"type":"string","enum":["enable","disable","refresh"]}}),
        &["plugin", "id", "action"],
        false,
    );
    add(
        "set_route",
        "启停已有路由，可同时调整优先级。数字越小越优先。仅可修改 editable 路由。",
        json!({"id":id,"enabled":flag,"revision":rev,"priority":{"type":"integer","minimum":0,"maximum":4294967295u32}}),
        &["id", "revision", "enabled"],
        false,
    );
    add(
        "set_supplier",
        "按 provider_id 启停已有 API 供应商。",
        json!({"id":id,"enabled":flag,"revision":rev}),
        &["id", "revision", "enabled"],
        false,
    );
    add(
        "gateway",
        "启动、停止或重新加载网关。停止会中断请求，重载保留在途请求。",
        json!({"action":{"type":"string","enum":["start","stop","reload"]}}),
        &["action"],
        false,
    );
    list
}

fn info() -> Value {
    json!({"name":"kurouter","version":env!("CARGO_PKG_VERSION")})
}
pub(crate) fn versions() -> Vec<&'static str> {
    std::iter::once(CURRENT).chain(LEGACY).collect()
}
pub(crate) fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}
pub(crate) fn result(id: &Value, mut data: Value, modern: bool) -> Value {
    if modern {
        data["resultType"] = "complete".into();
        data["_meta"] = json!({"io.modelcontextprotocol/serverInfo":info()});
    }
    json!({"jsonrpc":"2.0","id":id,"result":data})
}

pub(crate) enum Reply {
    Now(Value),
    Invoke(Call, bool),
    Ignore,
}
pub(crate) fn dispatch(msg: &Value, ready: &mut bool, catalog: &[Value]) -> Reply {
    let id = &msg["id"];
    let p = &msg["params"];
    let method = msg["method"].as_str().unwrap_or("");
    let invalid = || Reply::Now(error(id, -32602, "Invalid tool or parameters"));
    if msg["jsonrpc"] != "2.0" || method.is_empty() {
        return Reply::Now(error(&Value::Null, -32600, "Invalid Request"));
    }
    if msg.get("id").is_none() {
        return Reply::Ignore;
    }
    if !(id.is_string() || id.is_i64() || id.is_u64()) {
        return Reply::Now(error(&Value::Null, -32600, "Invalid Request ID"));
    }
    let meta = &p["_meta"];
    let modern = meta
        .get("io.modelcontextprotocol/protocolVersion")
        .is_some()
        || method == "server/discover";
    if modern {
        let Some(v) = meta["io.modelcontextprotocol/protocolVersion"].as_str() else {
            return invalid();
        };
        if v != CURRENT {
            let mut e = error(id, -32022, "Unsupported protocol version");
            e["error"]["data"] = json!({"supported":versions(),"requested":v});
            return Reply::Now(e);
        }
        if !meta["io.modelcontextprotocol/clientCapabilities"].is_object() {
            return invalid();
        }
    }
    let caps = json!({"tools":{"listChanged":false}});
    let data = match method {
        "initialize" if !modern => {
            let Some(v) = p["protocolVersion"].as_str() else {
                return invalid();
            };
            *ready = true;
            json!({"protocolVersion":if LEGACY.contains(&v){v}else{LEGACY[0]},"capabilities":caps,"serverInfo":info()})
        }
        "server/discover" => {
            json!({"supportedVersions":versions(),"capabilities":caps,"ttlMs":0,"cacheScope":"private"})
        }
        "ping" => json!({}),
        _ if !modern && !*ready => return Reply::Now(error(id, -32600, "Initialize first")),
        "tools/list" => json!({"tools":catalog,"ttlMs":0,"cacheScope":"private"}),
        "tools/call" => {
            if !catalog.iter().any(|t| t["name"] == p["name"]) {
                return invalid();
            }
            let args = p.get("arguments").cloned().unwrap_or_else(|| json!({}));
            if !args.is_object() {
                return invalid();
            }
            let Ok(call) =
                serde_json::from_value::<Call>(json!({"name":p["name"],"arguments":args}))
            else {
                return invalid();
            };
            if let Call::Gateway { action } = &call {
                if !matches!(action.as_str(), "start" | "stop" | "reload") {
                    return invalid();
                }
            }
            return Reply::Invoke(call, modern);
        }
        _ => return Reply::Now(error(id, -32601, "Method not found")),
    };
    Reply::Now(result(id, data, modern))
}
async fn write(out: &mut tokio::io::Stdout, msg: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(msg)?;
    bytes.push(b'\n');
    out.write_all(&bytes).await?;
    out.flush().await?;
    Ok(())
}

pub async fn stdio(directory: PathBuf, port: u16, read_only: bool) -> Result<()> {
    ensure!(port != 0, "管理端口必须大于零");
    let local = Arc::new(Client::new(directory, port, Duration::from_secs(50), 512 * 1024)?);
    let mut catalog = tools(read_only);
    // No remote client can request a rotation, including with write scope.
    if !read_only {
        let id = json!({"type":"string","minLength":1,"maxLength":256});
        catalog.push(json!({"name":"renew_account","description":"仅本机。对指定的独立账号执行一次真实续期并核对保存结果。","inputSchema":{"type":"object","properties":{"kind":{"type":"string","description":"chatgpt 或插件标识","minLength":1,"maxLength":96},"id":id},"required":["kind","id"],"additionalProperties":false},"annotations":{"readOnlyHint":false,"openWorldHint":true}}));
        catalog.push(json!({"name":"plugin_status","description":"仅本机。让插件查询一个账号的实时额度或状态。只有支持账号状态的插件可用。","inputSchema":{"type":"object","properties":{"plugin":{"type":"string","minLength":1,"maxLength":96},"id":id},"required":["plugin","id"],"additionalProperties":false},"annotations":{"readOnlyHint":false,"openWorldHint":true}}));
    }
    let mut input = BufReader::new(tokio::io::stdin());
    let mut output = tokio::io::stdout();
    let mut line = Vec::new();
    let mut ready = false;
    let mut eof = false;
    let mut pending = HashMap::<String, (tokio::task::Id, tokio::task::AbortHandle)>::new();
    let mut jobs = JoinSet::<(String, Value)>::new();
    while !eof || !jobs.is_empty() {
        tokio::select! {
            Some(done)=jobs.join_next_with_id(),if !jobs.is_empty()=>{
                match done{
                    Ok((task,(key,msg)))=>if pending.get(&key).is_some_and(|v|v.0==task){
                        pending.remove(&key);
                        write(&mut output,&msg).await?;
                    }
                    Err(err)=>pending.retain(|_,v|v.0!=err.id())
                }
            }
            read=input.fill_buf(),if !eof=>{
                let buf=read.context("MCP stdin")?;
                let newline=buf.iter().position(|b|*b==b'\n');
                let len=newline.unwrap_or(buf.len());
                if line.len()+len>LIMIT{
                    write(&mut output,&error(&Value::Null,-32600,"Frame too large")).await?;
                    break
                }
                line.extend_from_slice(&buf[..len]);
                eof=buf.is_empty();
                input.consume(len+usize::from(newline.is_some()));
                if !eof&&newline.is_none(){continue}
                if line.is_empty(){continue}
                let parsed=serde_json::from_slice::<Value>(&line);
                line.clear();
                let Ok(msg)=parsed else{write(&mut output,&error(&Value::Null,-32700,"Parse error")).await?;continue};
                if msg["method"]=="notifications/cancelled"&&msg["jsonrpc"]=="2.0"&&msg.get("id").is_none(){
                    if let Some((_,handle))=pending.remove(&msg["params"]["requestId"].to_string()){handle.abort()}
                    continue
                }
                let id=msg["id"].clone();
                match dispatch(&msg,&mut ready,&catalog){
                    Reply::Ignore=>{},
                    Reply::Now(value)=>write(&mut output,&value).await?,
                    Reply::Invoke(call,modern)=>{
                        let key=id.to_string();
                        if jobs.len()>=8||pending.contains_key(&key){write(&mut output,&error(&id,-32600,"Busy or duplicate request")).await?;continue}
                        let client=local.clone();
                        let handle=jobs.spawn(async move{
                            let data=match client.invoke(&call).await{
                                Ok(v)=>json!({"content":[{"type":"text","text":v.to_string()}],"structuredContent":v,"isError":false}),
                                Err(e)=>{
                                    let status=e.downcast_ref::<reqwest::Error>().and_then(|err|err.status());
                                    let reason=if let Some(refused)=e.downcast_ref::<Refused>(){refused.to_string()}
                                        else if status==Some(reqwest::StatusCode::UNAUTHORIZED){"管理身份不匹配，请核对数据目录和管理端口。".into()}
                                        else{"无法连接本机管理端，请确认 run 或 web 正在运行，且数据目录和管理端口一致。".to_owned()};
                                    json!({"content":[{"type":"text","text":reason}],"isError":true})
                                }
                            };
                            (id.to_string(),result(&id,data,modern))
                        });
                        pending.insert(key,(handle.id(),handle));
                    }
                }
            }
        }
    }
    Ok(())
}
