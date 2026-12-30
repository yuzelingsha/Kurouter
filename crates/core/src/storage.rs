use crate::config::AppConfig;
use crate::oauth::types::{Account, AccountSummary, unix_time};
use anyhow::{Context, Result, bail, ensure};
use ring::{
    aead,
    rand::{SecureRandom, SystemRandom},
};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

pub struct Snapshot {
    pub config: AppConfig,
    pub revision: i64,
}
// Only the encrypted row may carry recovery state. Credential interchange
// deserializes Account, never the internal verification ticket.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct StoredGrant {
    #[serde(flatten)]
    pub(crate) account: Account,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pending_identity: Option<PendingIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) transfer: Option<CodexTransfer>,
}
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct CodexTransfer {
    pub identity: Vec<u8>,
    pub marker: Vec<u8>,
    pub owned: bool,
    pub renewed_at: u64,
    /// Written before contacting the issuer. A crash or failed local commit
    /// must never make the preceding refresh token eligible for replay.
    #[serde(default)]
    pub exchanging: bool,
}
#[derive(Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub(crate) struct PendingIdentity {
    pub workspace: Option<String>,
    pub retry_at: u64,
}

pub struct Store {
    directory: PathBuf,
    key: aead::LessSafeKey,
    availability: Mutex<Option<AccountAvailability>>,
}

// Access-token fingerprints stay internal. A user rename or usage checkpoint
// is not proof that an upstream 401 has been resolved.
pub(crate) type AvailableAccounts = HashMap<String, [u8; 32]>;
struct AccountAvailability {
    reader: Connection,
    version: Option<i64>,
    rows: Vec<(String, i64, Vec<u8>)>,
    ids: Arc<AvailableAccounts>,
}

impl Store {
    // Call storage operations on a blocking thread, never an async executor or the GUI thread.
    pub(crate) fn plugin_directory(&self, name: &str) -> Result<PathBuf> {
        Ok(self.directory.canonicalize()?.join("plugins").join(name))
    }
    pub fn open(directory: &Path) -> Result<Self> {
        Self::open_mode(directory, true)
    }
    /// Open an initialized installation without creating a directory, key or schema.
    pub fn open_existing(directory: &Path) -> Result<Self> {
        ensure!(
            crate::config::database(directory).is_file(),
            "未找到已有数据库，请核对 --data-dir 和 KUROUTER_DATA_DIR。新安装请先运行 run、web 或 init"
        );
        Self::open_mode(directory, false)
    }

    pub(crate) fn open_mode(directory: &Path, create: bool) -> Result<Self> {
        if !directory.exists() {
            ensure!(create, "Data directory does not exist");
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder
                .create(directory)
                .context("Create application data directory")?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            ensure!(
                fs::metadata(directory)?.permissions().mode() & 0o077 == 0,
                "Application data directory must be private (chmod 700)"
            );
        }
        let key_path = directory.join("master.key");
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let created = if create {
            match options.open(&key_path) {
                Ok(file) => Some(file),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                Err(e) => return Err(e).context("Create master key"),
            }
        } else {
            None
        };
        let key_bytes = match created {
            Some(mut file) => {
                if crate::config::database(directory).exists() {
                    fs::remove_file(&key_path)?;
                    bail!(
                        "Existing database has lost its master key; restore the matching master.key backup"
                    );
                }
                let mut key = vec![0_u8; 32];
                random_fill(&mut key)?;
                file.write_all(&protect_key(&key)?)?;
                file.sync_all()?;
                key
            }
            None => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    ensure!(
                        fs::metadata(&key_path)?.permissions().mode() & 0o077 == 0,
                        "Master key must be private (chmod 600)"
                    );
                }
                let mut bytes = Vec::new();
                fs::File::open(&key_path)?
                    .take(4096)
                    .read_to_end(&mut bytes)?;
                unprotect_key(&bytes)?
            }
        };
        let key = aead::UnboundKey::new(&aead::CHACHA20_POLY1305, &key_bytes)
            .map_err(|_| anyhow::anyhow!("Invalid storage master key"))?;
        let store = Self {
            directory: directory.into(),
            key: aead::LessSafeKey::new(key),
            availability: Mutex::default(),
        };
        if !create {
            return Ok(store);
        }
        let db = store.connect()?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; CREATE TABLE IF NOT EXISTS state (slot TEXT PRIMARY KEY, payload BLOB NOT NULL, revision INTEGER NOT NULL);")?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS accounts (id TEXT PRIMARY KEY, payload BLOB NOT NULL, revision INTEGER NOT NULL, refresh_owner TEXT, refresh_until INTEGER NOT NULL DEFAULT 0); CREATE TABLE IF NOT EXISTS installation (name TEXT PRIMARY KEY, value TEXT NOT NULL);")?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS tool_backups (id TEXT PRIMARY KEY, tool TEXT NOT NULL, home TEXT NOT NULL, created_at INTEGER NOT NULL, label TEXT NOT NULL, status TEXT NOT NULL, payload BLOB NOT NULL);
             CREATE TABLE IF NOT EXISTS wsl_links (distribution TEXT PRIMARY KEY);
             CREATE TABLE IF NOT EXISTS wsl_ports (distribution TEXT PRIMARY KEY, slot INTEGER NOT NULL UNIQUE CHECK(slot BETWEEN 1 AND 16));")?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS usage_daily (
            day INTEGER NOT NULL,client TEXT NOT NULL,payload BLOB NOT NULL,
            PRIMARY KEY(day,client)) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS usage_hourly (
            hour INTEGER PRIMARY KEY, payload BLOB NOT NULL);
            CREATE TABLE IF NOT EXISTS request_log (
            seq INTEGER PRIMARY KEY, started INTEGER NOT NULL,
            failed INTEGER NOT NULL, payload BLOB NOT NULL);
            CREATE INDEX IF NOT EXISTS request_log_kept ON request_log(failed,seq);",
        )?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS tunnel_settings (id INTEGER PRIMARY KEY CHECK(id IN (1,2)), payload BLOB NOT NULL);")?;
        if !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM state WHERE slot='current')",
            [],
            |r| r.get::<_, bool>(0),
        )? {
            let payload = store.encrypt(&AppConfig::fresh()?)?;
            db.execute(
                "INSERT OR IGNORE INTO state VALUES ('current',?1,0)",
                [payload],
            )?;
        }
        Ok(store)
    }

    pub(crate) fn service_lock(&self) -> Result<fs::File> {
        use fs2::FileExt;
        use std::fs::File;
        let f = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.directory.join("manager.lock"))?;
        FileExt::try_lock_exclusive(&f).context("该数据目录已经有管理服务在运行")?;
        Ok(f)
    }

    /// Where the running manager listens, for programs on the same data.
    pub fn note_manager(&self, port: u16) -> Result<()> {
        Ok(fs::write(self.directory.join("manager.port"), port.to_string())?)
    }
    /// The noted port. Someone else may listen there by now.
    pub fn manager_port(directory: &Path) -> Option<u16> {
        fs::read_to_string(directory.join("manager.port")).ok()?.trim().parse().ok()
    }
    /// Whether a manager of this data is running, in any program.
    pub fn is_managed(directory: &Path) -> bool {
        use fs2::FileExt;
        fs::File::options()
            .read(true)
            .write(true)
            .open(directory.join("manager.lock"))
            .is_ok_and(|f| FileExt::try_lock_exclusive(&f).is_err())
    }

    /// Notes whether the grants here belong to another program which renews them.
    /// Only a service started with that program's source may use them then.
    pub fn set_following(&self, following: bool) -> Result<()> {
        if self.following()? != following {
            crate::cpa::write_slot(self, &self.connect()?, "grants_followed", &following)?;
        }
        Ok(())
    }
    pub fn following(&self) -> Result<bool> {
        crate::cpa::read_slot(self, &self.connect()?, "grants_followed")
    }

    pub(crate) fn data_path(&self) -> &Path {
        &self.directory
    }

    pub(crate) fn connect(&self) -> Result<Connection> {
        let db = Connection::open(crate::config::database(&self.directory))?;
        db.busy_timeout(Duration::from_secs(3))?;
        Ok(db)
    }

    pub fn load_model_prices(&self) -> Result<crate::pricing::ModelPrices> {
        let payload: Option<Vec<u8>> = self
            .connect()?
            .query_row(
                "SELECT payload FROM state WHERE slot='model_prices'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let prices: crate::pricing::ModelPrices = match payload {
            Some(payload) => self.open_payload(payload, b"apirouter-prices-v1")?,
            None => Default::default(),
        };
        Self::validate_model_prices(&prices)?;
        Ok(prices)
    }

    pub fn save_model_prices(&self, prices: &crate::pricing::ModelPrices) -> Result<()> {
        Self::validate_model_prices(prices)?;
        let payload = self.seal_payload(prices, b"apirouter-prices-v1")?;
        self.connect()?.execute(
            "INSERT INTO state(slot,payload,revision) VALUES ('model_prices',?1,1) ON CONFLICT(slot) DO UPDATE SET payload=excluded.payload,revision=state.revision+1",
            [payload],
        )?;
        Ok(())
    }

    fn validate_model_prices(prices: &crate::pricing::ModelPrices) -> Result<()> {
        ensure!(prices.len() <= 1024, "最多设置 1024 个模型来源的价格");
        for (id, price) in prices {
            ensure!(
                !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control),
                "模型来源标识无效"
            );
            price.validate()?;
        }
        Ok(())
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    // The manager lock serializes ownership. Grants are independent of config rollback.
    pub fn load_mcp_state<T: serde::de::DeserializeOwned + Default>(&self) -> Result<T> {
        self.load_manager_state("mcp_oauth", b"apirouter-mcp-oauth-v1")
    }

    pub fn save_mcp_state(&self, state: &impl serde::Serialize) -> Result<()> {
        self.save_manager_state("mcp_oauth", b"apirouter-mcp-oauth-v1", state)
    }

    pub fn load_web_sessions<T: serde::de::DeserializeOwned + Default>(&self) -> Result<T> {
        self.load_manager_state("web_sessions", b"apirouter-web-sessions-v1")
    }

    pub fn save_web_sessions(&self, state: &impl serde::Serialize) -> Result<()> {
        self.save_manager_state("web_sessions", b"apirouter-web-sessions-v1", state)
    }

    fn load_manager_state<T: serde::de::DeserializeOwned + Default>(
        &self,
        slot: &str,
        domain: &[u8],
    ) -> Result<T> {
        let blob: Option<Vec<u8>> = self
            .connect()?
            .query_row("SELECT payload FROM state WHERE slot=?1", [slot], |r| {
                r.get(0)
            })
            .optional()?;
        match blob {
            Some(blob) => self.open_payload(blob, domain),
            None => Ok(T::default()),
        }
    }

    fn save_manager_state(
        &self,
        slot: &str,
        domain: &[u8],
        state: &impl serde::Serialize,
    ) -> Result<()> {
        let payload = self.seal_payload(state, domain)?;
        self.connect()?.execute("INSERT INTO state VALUES(?1,?2,1) ON CONFLICT(slot) DO UPDATE SET payload=excluded.payload, revision=state.revision+1",rusqlite::params![slot,payload])?;
        Ok(())
    }

    pub fn load_tunnel(&self) -> Result<crate::tunnel::Settings> {
        self.tunnel_snapshot().map(|(settings, _)| settings)
    }

    fn tunnel_rows(db: &Connection) -> Result<(Option<Vec<u8>>, String)> {
        let (current,previous):(Option<Vec<u8>>,Option<Vec<u8>>)=db.query_row(
            "SELECT (SELECT payload FROM tunnel_settings WHERE id=1), (SELECT payload FROM tunnel_settings WHERE id=2)",[],
            |r|Ok((r.get(0)?,r.get(1)?)))?;
        let mut fingerprint = ring::digest::Context::new(&ring::digest::SHA256);
        for blob in [&current, &previous] {
            let data = blob.as_deref().unwrap_or_default();
            fingerprint.update(&(data.len() as u64).to_be_bytes());
            fingerprint.update(data);
        }
        let version = fingerprint
            .finish()
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        Ok((current, version))
    }

    pub fn tunnel_snapshot(&self) -> Result<(crate::tunnel::Settings, String)> {
        let (payload, version) = Self::tunnel_rows(&self.connect()?)?;
        let settings: crate::tunnel::Settings = match payload {
            Some(payload) => self.open_payload(payload, b"apirouter-tunnel-v1")?,
            None => Default::default(),
        };
        settings.validate()?;
        Ok((settings, version))
    }

    pub fn save_tunnel(&self, settings: &crate::tunnel::Settings) -> Result<()> {
        self.update_tunnel(settings, None)
    }

    fn check_tunnel(tx: &rusqlite::Transaction<'_>, expected: Option<&str>) -> Result<()> {
        if let Some(expected) = expected {
            ensure!(
                Self::tunnel_rows(tx)?.1 == expected,
                "隧道配置已变更，请刷新后重试"
            );
        }
        Ok(())
    }

    pub fn update_tunnel(
        &self,
        settings: &crate::tunnel::Settings,
        expected: Option<&str>,
    ) -> Result<()> {
        settings.validate()?;
        let payload = self.seal_payload(settings, b"apirouter-tunnel-v1")?;
        let mut db = self.connect()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        Self::check_tunnel(&tx, expected)?;
        tx.execute("INSERT OR REPLACE INTO tunnel_settings SELECT 2,payload FROM tunnel_settings WHERE id=1",[])?;
        tx.execute("INSERT INTO tunnel_settings VALUES (1,?1) ON CONFLICT(id) DO UPDATE SET payload=excluded.payload",[payload])?;
        tx.commit()?;
        Ok(())
    }

    pub fn restore_tunnel(&self) -> Result<crate::tunnel::Settings> {
        self.restore_tunnel_version(None)
    }

    pub fn restore_tunnel_version(
        &self,
        expected: Option<&str>,
    ) -> Result<crate::tunnel::Settings> {
        let mut db = self.connect()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        Self::check_tunnel(&tx, expected)?;
        let payload: Option<Vec<u8>> = tx
            .query_row("SELECT payload FROM tunnel_settings WHERE id=2", [], |r| {
                r.get(0)
            })
            .optional()?;
        let payload = payload.context("尚无上一次隧道设置")?;
        let settings: crate::tunnel::Settings =
            self.open_payload(payload.clone(), b"apirouter-tunnel-v1")?;
        settings.validate()?;
        tx.execute("UPDATE tunnel_settings SET payload=(SELECT payload FROM tunnel_settings WHERE id=1) WHERE id=2",[])?;
        tx.execute(
            "UPDATE tunnel_settings SET payload=?1 WHERE id=1",
            [payload],
        )?;
        tx.commit()?;
        Ok(settings)
    }

    pub fn wsl_distributions(&self) -> Result<Vec<String>> {
        let db = self.connect()?;
        let mut query =
            db.prepare("SELECT distribution FROM wsl_links ORDER BY distribution LIMIT 16")?;
        Ok(query
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn wsl_slot(db: &Connection, distribution: &str) -> Result<u16> {
        let saved: Option<u16> = db
            .query_row(
                "SELECT slot FROM wsl_ports WHERE distribution=?1",
                [distribution],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(slot) = saved {
            return Ok(slot);
        }
        for slot in 1_u16..=16 {
            let used: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM wsl_ports WHERE slot=?1)",
                [slot],
                |row| row.get(0),
            )?;
            if !used {
                return Ok(slot);
            }
        }
        bail!("最多保存 16 个 WSL 接入")
    }

    pub fn disable_wsl(&self, distribution: &str) -> Result<()> {
        crate::wsl::validate_distribution(distribution)?;
        let mut db = self.connect()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM wsl_links WHERE distribution=?1",
            [distribution],
        )?;
        tx.execute(
            "DELETE FROM wsl_ports WHERE distribution=?1",
            [distribution],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn enable_wsl(&self, distribution: &str) -> Result<u16> {
        crate::wsl::validate_distribution(distribution)?;
        let mut db = self.connect()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let slot = Self::wsl_slot(&tx, distribution)?;
        tx.execute(
            "INSERT OR IGNORE INTO wsl_ports VALUES (?1,?2)",
            params![distribution, slot],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO wsl_links VALUES (?1)",
            [distribution],
        )?;
        tx.commit()?;
        Ok(slot)
    }

    pub(crate) fn save_tool_backup(&self, backup: &crate::tool_config::BackupData) -> Result<()> {
        let payload = self.seal_payload(backup, b"apirouter-tool-backup-v1")?;
        let mut db = self.connect()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO tool_backups VALUES (?1,?2,?3,?4,?5,'pending',?6)",
            params![
                backup.id,
                backup.kind.id(),
                backup.home.to_string_lossy(),
                backup.created_at,
                backup.label,
                payload
            ],
        )?;
        // Applied/restored history is bounded. Keep pending recovery records rather
        // than deleting the only copy of a partially applied operation.
        tx.execute("DELETE FROM tool_backups WHERE status!='pending' AND id NOT IN (SELECT id FROM tool_backups ORDER BY created_at DESC,rowid DESC LIMIT 64)", [])?;
        let count: u64 = tx.query_row("SELECT COUNT(*) FROM tool_backups", [], |r| r.get(0))?;
        ensure!(count <= 128, "待恢复的工具备份过多，请先处理后再切换");
        tx.commit()?;
        Ok(())
    }

    pub fn tool_backups(&self, home: &Path) -> Result<Vec<crate::tool_config::BackupMeta>> {
        use crate::tool_config::{BackupMeta, ToolKind};
        let db = self.connect()?;
        let mut statement = db.prepare("SELECT id,tool,created_at,label,status FROM tool_backups WHERE home=?1 ORDER BY created_at DESC,rowid DESC LIMIT 128")?;
        let rows = statement.query_map([home.to_string_lossy().as_ref()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, u64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?;
        let mut backups = Vec::new();
        for row in rows {
            let (id, tool, created_at, label, status) = row?;
            backups.push(BackupMeta {
                id,
                kind: ToolKind::parse(&tool)?,
                created_at,
                label,
                status,
            });
        }
        Ok(backups)
    }

    pub(crate) fn load_tool_backup(&self, id: &str) -> Result<crate::tool_config::BackupData> {
        let db = self.connect()?;
        let payload: Option<Vec<u8>> = db
            .query_row("SELECT payload FROM tool_backups WHERE id=?1", [id], |r| {
                r.get(0)
            })
            .optional()?;
        let backup: crate::tool_config::BackupData = self.open_payload(
            payload.context("找不到此工具备份")?,
            b"apirouter-tool-backup-v1",
        )?;
        ensure!(backup.id == id, "工具备份记录不匹配");
        Ok(backup)
    }

    pub(crate) fn set_tool_backup_status(&self, id: &str, status: &str) -> Result<()> {
        self.connect()?.execute(
            "UPDATE tool_backups SET status=?1 WHERE id=?2",
            params![status, id],
        )?;
        Ok(())
    }

    pub fn revision(&self) -> Result<i64> {
        Ok(self.connect()?.query_row(
            "SELECT revision FROM state WHERE slot='current'",
            [],
            |r| r.get(0),
        )?)
    }

    pub fn load(&self) -> Result<Snapshot> {
        let db = self.connect()?;
        let (blob, revision): (Vec<u8>, i64) = db.query_row(
            "SELECT payload,revision FROM state WHERE slot='current'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(Snapshot {
            config: self.decrypt(blob)?,
            revision,
        })
    }

    /// Offline port migration for an existing managed installation.
    pub fn set_gateway_port(
        directory: &Path,
        expected_revision: i64,
        old: u16,
        new: u16,
    ) -> Result<i64> {
        ensure!(new != 0 && old != new, "请选择另一个有效的监听端口");
        let store = Self::open_existing(directory)?;
        let _lock = store.service_lock()?;
        let mut saved = store.load()?;
        ensure!(
            saved.revision == expected_revision && saved.config.settings.port == old,
            "原端口或配置版本已改变，请重新核对"
        );
        saved.config.settings.port = new;
        store.save(&saved.config, saved.revision)
    }

    pub fn save(&self, config: &AppConfig, expected_revision: i64) -> Result<i64> {
        config.validate()?;
        let payload = self.encrypt(config)?;
        let mut db = self.connect()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let revision: i64 =
            tx.query_row("SELECT revision FROM state WHERE slot='current'", [], |r| {
                r.get(0)
            })?;
        ensure!(
            revision == expected_revision,
            "Configuration changed in another process. Reload before saving"
        );
        tx.execute("INSERT OR REPLACE INTO state SELECT 'previous',payload,revision FROM state WHERE slot='current'", [])?;
        tx.execute(
            "UPDATE state SET payload=?1,revision=?2 WHERE slot='current'",
            params![payload, revision + 1],
        )?;
        tx.commit()?;
        Ok(revision + 1)
    }

    pub(crate) fn commit_credentials(
        &self,
        expected_revision: i64,
        config: &mut AppConfig,
        bundle: crate::credentials::Bundle,
    ) -> Result<crate::credentials::ImportResult> {
        use crate::credentials::{ImportResult, same_account, same_supplier};
        use std::collections::HashMap;
        let mut db = self.connect()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let revision: i64 =
            tx.query_row("SELECT revision FROM state WHERE slot='current'", [], |r| {
                r.get(0)
            })?;
        ensure!(
            revision == expected_revision,
            "配置已在其他进程中修改，请重新载入后导入"
        );
        let mut existing = Vec::new();
        {
            let mut query = tx.prepare("SELECT payload FROM accounts LIMIT 129")?;
            for row in query.query_map([], |r| r.get::<_, Vec<u8>>(0))? {
                existing.push(self.open_payload::<Account>(row?, b"apirouter-account-v1")?);
            }
        }
        let mut account_ids = HashMap::new();
        let mut accounts_added = 0;
        let mut skipped = 0;
        for mut account in bundle.accounts {
            if existing
                .iter()
                .any(|a| a.id == account.id || same_account(a, &account))
            {
                skipped += 1;
                continue;
            }
            ensure!(existing.len() < 128, "最多保存 128 个官方账号");
            let old_id = account.id.clone();
            account.id = crate::config::random_id(16)?;
            account.revision = 0;
            account.earliest_refresh_at = 0;
            account.validate()?;
            let payload = self.seal_payload(&account, b"apirouter-account-v1")?;
            tx.execute(
                "INSERT INTO accounts (id,payload,revision) VALUES (?1,?2,0)",
                params![account.id, payload],
            )?;
            account_ids.insert(old_id, account.id.clone());
            existing.push(account);
            accounts_added += 1;
        }
        let mut provider_ids = HashMap::new();
        let mut providers_added = 0;
        for mut provider in bundle.providers {
            if let Some(id) = &provider.oauth_account {
                let Some(mapped) = account_ids.get(id) else {
                    continue;
                };
                provider.oauth_account = Some(mapped.clone());
            } else if config.providers.iter().any(|p| same_supplier(p, &provider)) {
                skipped += 1;
                continue;
            }
            let old_id = provider.id.clone();
            provider.id = crate::config::random_id(8)?;
            provider_ids.insert(old_id, provider.id.clone());
            config.providers.push(provider);
            providers_added += 1;
        }
        let mut routes_added = 0;
        for mut route in bundle.routes {
            let Some(provider) = provider_ids.get(&route.provider_id) else {
                continue;
            };
            route.id = crate::config::random_id(8)?;
            route.provider_id = provider.clone();
            config.routes.push(route);
            routes_added += 1;
        }
        let previous_providers = config.providers.len();
        let previous_routes = config.routes.len();
        config.sync_official_models()?;
        for account in &existing {
            if config
                .official_models
                .iter()
                .any(|model| model.kind == account.kind)
            {
                config.attach_official_account(&account.summary())?;
            }
        }
        providers_added += config.providers.len() - previous_providers;
        routes_added += config.routes.len() - previous_routes;
        config.validate()?;
        let payload = self.encrypt(config)?;
        // Accounts, linked suppliers and routes commit together; any error rolls all back.
        tx.execute("INSERT OR REPLACE INTO state SELECT 'previous',payload,revision FROM state WHERE slot='current'", [])?;
        tx.execute(
            "UPDATE state SET payload=?1,revision=?2 WHERE slot='current'",
            params![payload, revision + 1],
        )?;
        tx.commit()?;
        Ok(ImportResult {
            snapshot: Snapshot {
                config: config.clone(),
                revision: revision + 1,
            },
            accounts_added,
            providers_added,
            routes_added,
            skipped,
        })
    }

    pub fn restore_previous(&self, expected_revision: i64) -> Result<Snapshot> {
        let db = self.connect()?;
        let previous: Option<Vec<u8>> = db
            .query_row("SELECT payload FROM state WHERE slot='previous'", [], |r| {
                r.get(0)
            })
            .optional()?;
        let mut config = self.decrypt(previous.context("No previous configuration is available")?)?;
        // Deleting an account is final. Its channel would keep the gateway from starting.
        let mut known = db.prepare("SELECT EXISTS(SELECT 1 FROM accounts WHERE id=?1)")?;
        let mut gone = Vec::new();
        for p in &config.providers {
            if let Some(id) = &p.oauth_account
                && !known.query_row([id], |r| r.get::<_, bool>(0))?
            {
                gone.push(p.id.clone());
            }
        }
        drop(known);
        config.providers.retain(|p| !gone.contains(&p.id));
        config.routes.retain(|r| !gone.contains(&r.provider_id));
        let revision = self.save(&config, expected_revision)?;
        Ok(Snapshot { config, revision })
    }

    pub(crate) fn available_account_ids(&self) -> Result<Arc<AvailableAccounts>> {
        let mut cache = self.availability.lock().expect("account availability lock");
        let cache = match &mut *cache {
            Some(cache) => cache,
            None => cache.insert(AccountAvailability {
                reader: self.connect()?,
                version: None,
                rows: Vec::new(),
                ids: Arc::default(),
            }),
        };
        // All writes use other connections. Compare data_version on this same reader
        // so changes from the desktop or a separate server process take effect.
        let version = cache
            .reader
            .query_row("PRAGMA data_version", [], |row| row.get(0))?;
        if cache.version != Some(version) {
            // Any write, including a usage checkpoint, bumps data_version.
            // Only the account rows and their per-write nonce invalidate the
            // decrypted view. Compare and read in the same SQLite snapshot.
            let tx = cache.reader.transaction()?;
            let rows = {
                let mut stmt = tx.prepare(
                    "SELECT id,revision,substr(payload,1,12) FROM accounts ORDER BY rowid LIMIT 128"
                )?;
                stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                    .collect::<rusqlite::Result<Vec<(String, i64, Vec<u8>)>>>()?
            };
            if rows != cache.rows {
                let ids = self.read_accounts(&tx, |a| {
                    let usable = a.enabled
                        && !a.needs_login
                        && (a.kind == crate::oauth::AccountKind::Antigravity
                            || a.summary().can_infer);
                    usable.then(|| {
                        let generation = crate::oauth::token_generation(&a.access_token);
                        (a.id, generation)
                    })
                })?;
                cache.ids = Arc::new(ids.into_iter().flatten().collect());
                cache.rows = rows;
            }
            tx.commit()?;
            cache.version = Some(version);
        }
        Ok(Arc::clone(&cache.ids))
    }

    pub fn account_summaries(&self) -> Result<Vec<AccountSummary>> {
        self.read_accounts(&self.connect()?, |a| a.summary())
    }

    pub(crate) fn read_accounts<T>(
        &self,
        db: &Connection,
        map: impl Fn(Account) -> T,
    ) -> Result<Vec<T>> {
        let mut statement =
            db.prepare("SELECT id,payload,revision FROM accounts ORDER BY rowid LIMIT 128")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        let mut accounts = Vec::new();
        for row in rows {
            let (id, blob, revision) = row?;
            let mut account: Account = self.open_payload(blob, b"apirouter-account-v1")?;
            ensure!(account.id == id, "账号记录不匹配");
            account.revision = revision;
            account.validate()?;
            accounts.push(map(account));
        }
        Ok(accounts)
    }

    pub(crate) fn account(&self, id: &str) -> Result<Account> {
        let db = self.connect()?;
        let (blob, revision): (Vec<u8>, i64) = db
            .query_row(
                "SELECT payload,revision FROM accounts WHERE id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .context("Account no longer exists")?;
        let mut account: Account = self.open_payload(blob, b"apirouter-account-v1")?;
        ensure!(account.id == id, "账号记录不匹配");
        account.revision = revision;
        account.validate()?;
        Ok(account)
    }

    pub(crate) fn find_account(
        &self,
        kind: crate::oauth::AccountKind,
        subject: &str,
        client_id: &str,
    ) -> Result<Option<Account>> {
        let db = self.connect()?;
        let mut statement =
            db.prepare("SELECT id,payload,revision FROM accounts ORDER BY rowid LIMIT 128")?;
        let rows = statement.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Vec<u8>>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (id, payload, revision) = row?;
            let mut account: Account = self.open_payload(payload, b"apirouter-account-v1")?;
            ensure!(account.id == id, "账号记录不匹配");
            account.validate()?;
            if account.kind == kind && account.subject == subject && account.client_id == client_id
            {
                account.revision = revision;
                return Ok(Some(account));
            }
        }
        Ok(None)
    }

    pub(crate) fn transfers(
        &self,
        db: &Connection,
    ) -> Result<std::collections::BTreeMap<String, CodexTransfer>> {
        let mut bindings = std::collections::BTreeMap::new();
        let mut q = db.prepare("SELECT id,payload FROM accounts LIMIT 129")?;
        for r in q.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
        })? {
            let (id, data) = r?;
            let grant: StoredGrant = self.open_payload(data, b"apirouter-account-v1")?;
            ensure!(id == grant.account.id, "账号记录不匹配");
            if let Some(binding) = grant.transfer {
                ensure!(
                    grant.account.kind == crate::oauth::AccountKind::Chatgpt
                        && binding.identity.len() == 32
                        && binding.marker.len() == 32,
                    "交接标记无效"
                );
                bindings.insert(id, binding);
            }
        }
        Ok(bindings)
    }

    pub(crate) fn save_account(&self, account: &Account) -> Result<()> {
        account.validate()?;
        let payload = self.seal_payload(account, b"apirouter-account-v1")?;
        let mut db = self.connect()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if account.revision < 0 {
            let count: i64 = tx.query_row("SELECT count(*) FROM accounts", [], |r| r.get(0))?;
            ensure!(count < 128, "最多保存 128 个账号");
            tx.execute(
                "INSERT INTO accounts (id,payload,revision) VALUES (?1,?2,0)",
                params![account.id, payload],
            )?;
        } else {
            ensure!(
                !self.transfers(&tx)?.contains_key(&account.id),
                "请先完成账号交还，不能覆盖交接授权"
            );
            ensure!(tx.execute("UPDATE accounts SET payload=?1,revision=revision+1 WHERE id=?2 AND revision=?3", params![payload, account.id, account.revision])? == 1,
                "账号已在其他操作中更新，请重新载入");
        }
        tx.commit()?;
        Ok(())
    }

    pub fn enable_account(&self, id: &str, enabled: bool) -> Result<()> {
        self.update_account(id, |account| {
            account.enabled = enabled;
            Ok(())
        })?;
        Ok(())
    }

    pub(crate) fn update_account(
        &self,
        id: &str,
        update: impl FnOnce(&mut Account) -> Result<()>,
    ) -> Result<Account> {
        self.update_grant(id, |account, _| update(account))
    }

    pub(crate) fn chatgpt_maintenance(&self) -> Result<(Vec<String>, Vec<String>)> {
        let db = self.connect()?;
        let mut q = db.prepare(
            "SELECT id,payload FROM accounts WHERE refresh_until<?1 ORDER BY rowid LIMIT 128",
        )?;
        let now = unix_time();
        let mut ids = Vec::new();
        let mut due = Vec::new();
        for row in q.query_map([now], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
        })? {
            let (id, blob) = row?;
            let stored: StoredGrant = self.open_payload(blob, b"apirouter-account-v1")?;
            let a = stored.account;
            if a.id != id || !a.enabled || a.kind != crate::oauth::AccountKind::Chatgpt {
                continue;
            }
            if a.needs_login {
                if stored.pending_identity.is_some_and(|m| m.retry_at <= now) {
                    ids.push(id);
                }
            } else if stored.pending_identity.is_none()
                && !a.refresh_token.is_empty()
                && a.expires_at <= now + 120
                && (a.earliest_refresh_at <= now || a.expires_at <= now)
            {
                due.push(id);
            }
        }
        Ok((ids, due))
    }

    pub(crate) fn pending_grant(&self, id: &str) -> Result<Option<(Account, PendingIdentity)>> {
        let blob =
            self.connect()?
                .query_row("SELECT payload FROM accounts WHERE id=?1", [id], |r| {
                    r.get::<_, Vec<u8>>(0)
                })?;
        let row: StoredGrant = self.open_payload(blob, b"apirouter-account-v1")?;
        ensure!(row.account.id == id, "账号记录不匹配");
        Ok(row.pending_identity.map(|p| (row.account, p)))
    }

    pub(crate) fn update_grant(
        &self,
        id: &str,
        update: impl FnOnce(&mut Account, &mut Option<PendingIdentity>) -> Result<()>,
    ) -> Result<Account> {
        self.update_stored_grant(id, |row| {
            update(&mut row.account, &mut row.pending_identity)
        })
    }

    pub(crate) fn update_stored_grant(
        &self,
        id: &str,
        update: impl FnOnce(&mut StoredGrant) -> Result<()>,
    ) -> Result<Account> {
        let mut db = self.connect()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (payload, revision): (Vec<u8>, i64) = tx
            .query_row(
                "SELECT payload,revision FROM accounts WHERE id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .context("账号已删除")?;
        let mut row: StoredGrant = self.open_payload(payload, b"apirouter-account-v1")?;
        ensure!(row.account.id == id, "账号记录不匹配");
        row.account.revision = revision;
        let before = row
            .transfer
            .as_ref()
            .map(|_| crate::oauth::token_generation(&row.account.access_token));
        update(&mut row)?;
        if let Some(binding) = &mut row.transfer
            && before != Some(crate::oauth::token_generation(&row.account.access_token))
        {
            ensure!(binding.owned, "此账号已交还，不能修改授权");
            binding.renewed_at = unix_time();
        }
        row.account.validate()?;
        let payload = self.seal_payload(&row, b"apirouter-account-v1")?;
        let mut account = row.account;
        tx.execute(
            "UPDATE accounts SET payload=?1,revision=revision+1 WHERE id=?2",
            params![payload, id],
        )?;
        tx.commit()?;
        account.revision += 1;
        Ok(account)
    }

    pub fn delete_account(&self, id: &str) -> Result<()> {
        let mut db = self.connect()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (blob, revision): (Vec<u8>, i64) = tx.query_row(
            "SELECT payload,revision FROM state WHERE slot='current'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let mut config = self.decrypt(blob)?;
        let removed: Vec<_> = config
            .providers
            .iter()
            .filter(|provider| provider.oauth_account.as_deref() == Some(id))
            .map(|provider| provider.id.clone())
            .collect();
        if !removed.is_empty() {
            config.sync_official_models()?;
            config
                .providers
                .retain(|provider| !removed.contains(&provider.id));
            config
                .routes
                .retain(|route| !removed.contains(&route.provider_id));
            let payload = self.encrypt(&config)?;
            tx.execute("INSERT OR REPLACE INTO state SELECT 'previous',payload,revision FROM state WHERE slot='current'", [])?;
            tx.execute(
                "UPDATE state SET payload=?1,revision=?2 WHERE slot='current'",
                params![payload, revision + 1],
            )?;
        }
        ensure!(!self.transfers(&tx)?.contains_key(id), "请保留交接账号");
        tx.execute("DELETE FROM accounts WHERE id=?1", [id])?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn response_grant(&self, db: &Connection, id: &str) -> Result<Option<StoredGrant>> {
        let row = db
            .query_row(
                "SELECT payload,revision FROM accounts WHERE id=?1",
                [id],
                |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()?;
        let Some((blob, revision)) = row else {
            return Ok(None);
        };
        let mut grant: StoredGrant = self.open_payload(blob, b"apirouter-account-v1")?;
        ensure!(grant.account.id == id, "账号记录不匹配");
        grant.account.revision = revision;
        Ok(Some(grant))
    }

    pub(crate) fn verifying_grant(&self, id: &str) -> Result<bool> {
        let blob = self.connect()?.query_row(
            "SELECT payload FROM accounts WHERE id=?1 AND refresh_owner IS NOT NULL AND refresh_until>=?2",
            params![id, unix_time()], |r| r.get::<_, Vec<u8>>(0),
        ).optional()?;
        let Some(blob) = blob else { return Ok(false) };
        let row: StoredGrant = self.open_payload(blob, b"apirouter-account-v1")?;
        ensure!(row.account.id == id, "账号记录不匹配");
        Ok(row.account.enabled && row.account.needs_login && row.pending_identity.is_some())
    }

    pub(crate) fn acquire_refresh(&self, id: &str, owner: &str) -> Result<bool> {
        Ok(self.connect()?.execute("UPDATE accounts SET refresh_owner=?1,refresh_until=?2 WHERE id=?3 AND refresh_until<?4", params![owner, unix_time()+120, id, unix_time()])? == 1)
    }

    pub(crate) fn release_refresh(&self, id: &str, owner: &str) -> Result<()> {
        self.connect()?.execute("UPDATE accounts SET refresh_owner=NULL,refresh_until=0 WHERE id=?1 AND refresh_owner=?2", params![id, owner])?;
        Ok(())
    }

    pub fn oauth_host_id(&self) -> Result<String> {
        let mut raw = [0_u8; 16];
        random_fill(&mut raw)?;
        raw[6] = (raw[6] & 0x0f) | 0x40;
        raw[8] = (raw[8] & 0x3f) | 0x80;
        let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let id = format!(
            "urn:uuid:{}-{}-{}-{}-{}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        );
        let db = self.connect()?;
        db.execute(
            "INSERT OR IGNORE INTO installation VALUES ('oauth_host_id',?1)",
            [&id],
        )?;
        Ok(db.query_row(
            "SELECT value FROM installation WHERE name='oauth_host_id'",
            [],
            |r| r.get(0),
        )?)
    }

    pub(crate) fn encrypt(&self, config: &AppConfig) -> Result<Vec<u8>> {
        self.seal_payload(config, b"apirouter-config-v1")
    }

    pub(crate) fn seal_payload(
        &self,
        value: &impl serde::Serialize,
        aad: &[u8],
    ) -> Result<Vec<u8>> {
        let mut bytes = serde_json::to_vec(value)?;
        let mut nonce = [0_u8; 12];
        random_fill(&mut nonce)?;
        self.key
            .seal_in_place_append_tag(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::from(aad),
                &mut bytes,
            )
            .map_err(|_| anyhow::anyhow!("Configuration encryption failed"))?;
        let mut blob = nonce.to_vec();
        blob.extend_from_slice(&bytes);
        Ok(blob)
    }

    pub(crate) fn decrypt(&self, blob: Vec<u8>) -> Result<AppConfig> {
        let config: AppConfig = self.open_payload(blob, b"apirouter-config-v1")?;
        config.validate()?;
        Ok(config)
    }

    pub(crate) fn open_payload<T: serde::de::DeserializeOwned>(
        &self,
        mut blob: Vec<u8>,
        aad: &[u8],
    ) -> Result<T> {
        ensure!(blob.len() >= 28, "Invalid encrypted configuration");
        let nonce: [u8; 12] = blob[..12].try_into().expect("checked nonce size");
        let clear = self
            .key
            .open_in_place(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::from(aad),
                &mut blob[12..],
            )
            .map_err(|_| {
                anyhow::anyhow!("Configuration cannot be decrypted; check the matching master.key")
            })?;
        serde_json::from_slice(clear).map_err(|_| anyhow::anyhow!("Invalid encrypted record"))
    }
}

fn random_fill(bytes: &mut [u8]) -> Result<()> {
    SystemRandom::new()
        .fill(bytes)
        .map_err(|_| anyhow::anyhow!("System random generator failed"))
}

#[cfg(not(windows))]
fn protect_key(key: &[u8]) -> Result<Vec<u8>> {
    Ok(key.to_vec())
}
#[cfg(not(windows))]
fn unprotect_key(key: &[u8]) -> Result<Vec<u8>> {
    Ok(key.to_vec())
}

#[cfg(windows)]
fn protect_key(key: &[u8]) -> Result<Vec<u8>> {
    dpapi(key, true)
}
#[cfg(windows)]
fn unprotect_key(key: &[u8]) -> Result<Vec<u8>> {
    dpapi(key, false)
}

#[cfg(windows)]
fn dpapi(bytes: &[u8], encrypt: bool) -> Result<Vec<u8>> {
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
        },
    };
    unsafe {
        let input = CRYPT_INTEGER_BLOB {
            cbData: bytes.len() as u32,
            pbData: bytes.as_ptr() as *mut u8,
        };
        let mut output: CRYPT_INTEGER_BLOB = std::mem::zeroed();
        let ok = if encrypt {
            CryptProtectData(
                &input,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        ensure!(ok != 0, "Windows credential protection failed");
        let result = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(output.pbData as *mut _);
        Ok(result)
    }
}
