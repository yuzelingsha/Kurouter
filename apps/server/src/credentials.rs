use anyhow::{Context, Result};
use kurouter_core::{
    Store,
    credentials::{self, Selection},
    oauth::Accounts,
};
use std::{path::PathBuf, sync::Arc};

#[derive(Default)]
pub(crate) struct Args {
    pub path: Option<PathBuf>,
}

pub(crate) async fn command(
    command: &str,
    store: Arc<Store>,
    args: Args,
    account: Option<String>,
    provider: Option<String>,
) -> Result<()> {
    let command = command.to_owned();
    let path = args.path.context("Requires --credentials FILE.json")?;
    let load_store = store.clone();
    let load_path = path.clone();
    let exporting = command == "credentials-export";
    let (snapshot, bundle, selected) = tokio::task::spawn_blocking(move || -> Result<_> {
        let snapshot = load_store.load()?;
        let bundle = if exporting {
            load_store.credential_bundle(&snapshot.config)?
        } else {
            credentials::read(&load_path)?
        };
        let items = if exporting {
            bundle.items()
        } else {
            load_store.credential_preview(&bundle, &snapshot.config)?
        };
        let mut selected = Selection::default();
        for item in &items {
            if !exporting && item.duplicate {
                continue;
            }
            if account.is_some() || provider.is_some() {
                if !(item.official && account.as_deref() == Some(&item.id)
                    || !item.official && provider.as_deref() == Some(&item.id))
                {
                    continue;
                }
            }
            if item.official {
                selected.accounts.push(item.id.clone());
            } else {
                selected.providers.push(item.id.clone());
            }
        }
        if !exporting {
            for item in &items {
                println!(
                    "{}\t{}\t{}\tmodels={}\texisting={}",
                    item.id, item.detail, item.name, item.models, item.duplicate
                );
            }
        }
        Ok((snapshot, bundle, selected))
    })
    .await??;
    match command.as_str() {
        "credentials-export" => {
            let count = tokio::task::spawn_blocking(move || {
                store.export_credentials(&snapshot.config, &selected, &path)
            })
            .await??;
            println!(
                "Exported {count} credential entries as JSON. The file does not contain the gateway key or tunnel token."
            );
        }
        "credentials-preview" => {}
        "credentials-import" => {
            if selected.accounts.is_empty() && selected.providers.is_empty() {
                println!("No new credentials selected; existing entries are unchanged.");
                return Ok(());
            }
            let oauth = Accounts::new(store.clone())?;
            let bundle = bundle.prepare(&selected, &oauth).await?;
            let result = tokio::task::spawn_blocking(move || {
                store.import_credentials(snapshot.config, snapshot.revision, bundle, &selected)
            })
            .await??;
            println!(
                "Imported {} accounts, {} suppliers and {} routes; skipped {} existing entries. Restart the gateway to apply.",
                result.accounts_added, result.providers_added, result.routes_added, result.skipped
            );
        }
        _ => unreachable!(),
    }
    Ok(())
}
