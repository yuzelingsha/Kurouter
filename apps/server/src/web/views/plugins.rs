//! Installed channel programs, and the two ways to add one: a folder in the
//! channel directory or a ZIP of the same folder.
use super::{access::symbol, *};
use kurouter_core::plugins::{ChannelRole as Role, ChannelRuntime as Runtime, Info};

fn runtime(c: &ChannelInfo) -> (&'static str, &'static str) {
    match c.runtime {
        Runtime::Library => ("动态库", "由单独的子进程加载，崩溃不影响网关"),
        Runtime::Process => ("独立程序", "用插件 SDK 写的程序，在自己的进程里运行"),
        Runtime::Adapter => ("适配程序", "只改写请求格式，登录和收发由网关完成"),
        Runtime::Direct => ("无程序", "只有一份清单，请求由网关直接转发"),
    }
}

fn state(c: &ChannelInfo, own: &[&Info]) -> Markup {
    let loaded = c.role != Role::Plugin || !own.is_empty();
    let attention = own.iter().any(|p| p.pending_save
        || p.accounts.iter().any(|a| a.enabled && (a.needs_attention || a.catalog_pending)));
    let (class, label, note) = if c.draining {
        ("warning", "正在切换", "等旧请求结束后完成")
    } else if !c.enabled {
        ("", "已停用", "走它的渠道都不能调用")
    } else if !loaded {
        ("bad", "没有加载成功", "按提示改好文件后会自动重试")
    } else if own.iter().any(|p| p.observation_blocked) {
        ("warning", "已暂停", "避免影响原账号的授权")
    } else if attention {
        ("warning", "账号要处理", "打开渠道查看具体账号")
    } else if c.stateless {
        ("live", "已启用", "不占用进程")
    } else if c.pid.is_some() {
        ("live", "运行中", "空闲后自动退出，释放内存")
    } else {
        ("live", "待命", "有请求时自动启动")
    };
    html! {span class={"status " (class)} title=(note) {(label)}}
}

fn switch(c: &ChannelInfo) -> Markup {
    html! {
        @if c.managed {
            (access::power(c.enabled,&c.label,if c.enabled {"/manage/channel/disable"} else {"/manage/channel/enable"},html!{
                input type="hidden" name="from" value="plugins"; input type="hidden" name="id" value=(c.id);
            }))
        }
    }
}

pub(in crate::web) fn plugins(
    plugins: &[Info],
    channels: &[ChannelInfo],
    today: &BTreeMap<String, (u64, u64)>,
    root: Option<&std::path::Path>,
    broken: &[(String, String)],
    public: bool,
) -> Markup {
    let row = |c: &ChannelInfo| {
        let own: Vec<_> = plugins.iter().filter(|p| p.id == c.id).collect();
        let accounts: usize = own.iter().map(|p| p.accounts.len()).sum();
        let models: std::collections::BTreeSet<_> = own.iter().flat_map(|p| &p.models).collect();
        let login = own.iter().any(|p| p.needs_auth);
        let used: Vec<_> = match c.role {
            Role::Plugin => own.iter().filter_map(|p| today.get(&format!("plugin:{}", p.channel))).collect(),
            Role::Official => today.get(&format!("oauth:{}", c.id)).into_iter().collect(),
            Role::Supplier => Vec::new(),
        };
        let (n, bad) = used.iter().fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
        let pane = match c.role {
            Role::Plugin => format!("plugin-{}", own.first().map_or(c.id.as_str(), |p| p.channel.as_str())),
            Role::Official => c.id.clone(),
            Role::Supplier => "suppliers".into(),
        };
        let (kind, note) = runtime(c);
        let version = c.version.trim_start_matches('v');
        html! {
            div.plugin-row {
                div.plugin-name {
                    (symbol(&match c.role {Role::Plugin => plugin_mark(&c.id,channels), Role::Official => c.id.clone(), Role::Supplier => "api".into()}))
                    div{strong{(c.label)} small{(c.id) @if !version.is_empty() {" · " @if version.starts_with(|c:char|c.is_ascii_digit()) {"v"} (version)}}}
                }
                div data-label="类型" title={(note) @if let Some(name)=&c.program {"\n" (name)}} {(kind)}
                div data-label="状态" {(state(c,&own)) @if let Some(bytes)=c.resident_bytes {small{(format!("{:.1} MiB",bytes as f64/1048576.0))}}}
                div data-label="账号和模型" {
                    @if own.is_empty() {"—"}
                    @else if login {(accounts) " 个账号" small{(models.len()) " 个模型"}}
                    @else {(models.len()) " 个模型" small{"不需要账号"}}
                }
                div data-label="今天" {@if n>0 {(n) " 次" @if bad>0 {small.error{"失败 " (bad)}}} @else {"—"}}
                div.actions {
                    a.button.mini href={"/manage/access?account_tab=" (pane)} {@if login && accounts==0 && c.enabled {"去登录"} @else {"打开渠道"}}
                    @if c.role==Role::Plugin && c.managed {
                        button.mini.danger type="button" popovertarget={"remove-" (c.id)} {"移除"}
                        (confirm_dialog(&format!("remove-{}",c.id),"移除",html!{"移除插件 " (c.label) "？"},
                            "它的模型会马上不能调用。程序移到服务器的 removed 目录，账号保留，重新装上就能继续用。",
                            "/manage/plugin/remove",&c.id,html!{}))
                    }
                    (switch(c))
                }
                @if let Some(why)=&c.problem {p.plugin-problem{(why)}}
            }
        }
    };
    let head = html! {
        div.plugin-row.plugin-head aria-hidden="true" {
            span{"名称"} span{"类型"} span{"状态"} span{"账号和模型"} span{"今天"} span{}
        }
    };
    let extra: Vec<_> = channels.iter().filter(|c| c.role == Role::Plugin).collect();
    let built_in: Vec<_> = channels.iter().filter(|c| c.role != Role::Plugin).collect();
    html! {
        section.panel.plugin-page {
            div.rowhead.pane-head {
                div{h2{"已安装的插件"} small{"插件让网关接入新的服务。有请求时自动启动，空闲后自动退出，不用手动管理。"}}
            }
            @if extra.is_empty() {p.empty{"还没有安装插件。"}}
            @else {div.plugin-table {(head) @for c in &extra {(row(c))}}}
            @for (name,why) in broken {
                p.notice.warn{span{"文件夹 " strong{(name)} " 还不能用。" (why)}}
            }
        }
        section.panel.plugin-page id="install" {
            h2{"添加插件"}
            @if let Some(root)=root.and_then(|p|p.to_str()) {
                div.add-plugin {
                    div {
                        strong{"导入 ZIP"}
                        p{"把插件文件夹压缩成 ZIP 传上来。会先检查能不能用，同名的会换成新版。"}
                        form method="post" action="/manage/plugin/package" enctype="multipart/form-data" {
                            @if public {
                                label{"管理密钥" small{"插件是会运行的程序，从公网导入要再确认一次"}
                                    input type="password" name="key" required autocomplete="current-password";}
                            }
                            div.add-file {
                                input type="file" name="package" accept=".zip,application/zip" required aria-label="插件 ZIP 压缩包";
                                button.primary{"导入"}
                            }
                        }
                    }
                    div {
                        strong{"直接放进目录"}
                        p{"把插件文件夹放到服务器的这个目录，里面要有 " code{"channel.json"} "。几秒后自动出现在上面。"}
                        (copy_field(root))
                    }
                }
                p.hint{"插件能看到经过它的请求内容，只装信得过的。"}
            } @else {
                p.hint{"这台网关没有启用插件目录。启动时加上 " code{"--channel-dir 目录"} " 后才能添加。"}
            }
        }
        @if !built_in.is_empty() {
            section.panel.plugin-page {
                div.rowhead.pane-head {div{h2{"内置渠道"} small{"官方账号和自定义供应商也各自独立，可以单独停用。"}}}
                div.plugin-table {(head) @for c in &built_in {(row(c))}}
            }
        }
    }
}
