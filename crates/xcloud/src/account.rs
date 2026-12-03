use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::auth::{Auth, MsaToken, Offering, RP_GSSV, RP_XBOXLIVE, StreamToken, XblToken};
use crate::error::{Error, Result};

const CLOUD_UNAVAILABLE_RETRY: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredAccount {
    pub msa: MsaToken,
    #[serde(default)]
    pub gamertag: Option<String>,
    #[serde(default)]
    pub xuid: Option<String>,
}

#[derive(Default)]
struct Cache {
    user_token: Option<XblToken>,
    gssv_xsts: Option<XblToken>,
    web_xsts: Option<XblToken>,
    xhome: Option<StreamToken>,
    xcloud: Option<(Offering, StreamToken)>,
    xcloud_unavailable: Option<Instant>,
}

pub struct Account {
    auth: Auth,
    path: Option<PathBuf>,
    stored: Mutex<StoredAccount>,
    cache: Mutex<Cache>,
}

impl Account {
    pub fn load(auth: Auth, path: &Path) -> Option<Self> {
        let data = std::fs::read(path).ok()?;
        let stored: StoredAccount = serde_json::from_slice(&data).ok()?;
        Some(Self::new(auth, Some(path.to_owned()), stored))
    }

    pub fn from_login(auth: Auth, path: Option<&Path>, msa: MsaToken) -> Result<Self> {
        let acc = Self::new(
            auth,
            path.map(Path::to_owned),
            StoredAccount {
                msa,
                gamertag: None,
                xuid: None,
            },
        );
        Ok(acc)
    }

    fn new(auth: Auth, path: Option<PathBuf>, stored: StoredAccount) -> Self {
        Self {
            auth,
            path,
            stored: Mutex::new(stored),
            cache: Mutex::new(Cache::default()),
        }
    }

    pub fn auth(&self) -> &Auth {
        &self.auth
    }

    pub async fn stored(&self) -> StoredAccount {
        self.stored.lock().await.clone()
    }

    fn save(&self, stored: &StoredAccount) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        let result = (|| -> Result<()> {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&tmp)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
            file.write_all(&serde_json::to_vec_pretty(stored)?)?;
            file.sync_all()?;
            std::fs::rename(&tmp, path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    pub async fn persist(&self) -> Result<()> {
        let stored = self.stored.lock().await.clone();
        self.save(&stored)
    }

    pub fn delete_saved(&self) {
        if let Some(path) = &self.path {
            let _ = std::fs::remove_file(path);
            let _ = std::fs::remove_file(path.with_extension("json.tmp"));
        }
    }

    pub async fn msa_access_token(&self) -> Result<String> {
        let mut stored = self.stored.lock().await;
        if !stored.msa.is_fresh() {
            tracing::info!("refreshing Microsoft account token");
            stored.msa = self.auth.refresh_msa(&stored.msa.refresh_token).await?;
            self.save(&stored)?;
        }
        Ok(stored.msa.access_token.clone())
    }

    async fn user_token(&self) -> Result<XblToken> {
        if let Some(t) = self
            .cache
            .lock()
            .await
            .user_token
            .clone()
            .filter(XblToken::is_fresh)
        {
            return Ok(t);
        }
        let access = self.msa_access_token().await?;
        let t = self.auth.xbl_user_token(&access).await?;
        self.cache.lock().await.user_token = Some(t.clone());
        Ok(t)
    }

    pub async fn gssv_xsts(&self) -> Result<XblToken> {
        if let Some(t) = self
            .cache
            .lock()
            .await
            .gssv_xsts
            .clone()
            .filter(XblToken::is_fresh)
        {
            return Ok(t);
        }
        let user = self.user_token().await?;
        let t = self.auth.xsts_token(&user.token, RP_GSSV).await?;
        self.cache.lock().await.gssv_xsts = Some(t.clone());
        Ok(t)
    }

    pub async fn web_xsts(&self) -> Result<XblToken> {
        if let Some(t) = self
            .cache
            .lock()
            .await
            .web_xsts
            .clone()
            .filter(XblToken::is_fresh)
        {
            return Ok(t);
        }
        let user = self.user_token().await?;
        let t = self.auth.xsts_token(&user.token, RP_XBOXLIVE).await?;
        {
            let mut stored = self.stored.lock().await;
            if t.gamertag.is_some() && stored.gamertag != t.gamertag {
                stored.gamertag = t.gamertag.clone();
                stored.xuid = t.xuid.clone();
                let _ = self.save(&stored);
            }
        }
        self.cache.lock().await.web_xsts = Some(t.clone());
        Ok(t)
    }

    pub async fn xhome_token(&self) -> Result<StreamToken> {
        if let Some(t) = self
            .cache
            .lock()
            .await
            .xhome
            .clone()
            .filter(StreamToken::is_fresh)
        {
            return Ok(t);
        }
        let xsts = self.gssv_xsts().await?;
        let t = self.auth.gssv_login(Offering::XHome, &xsts.token).await?;
        self.cache.lock().await.xhome = Some(t.clone());
        Ok(t)
    }

    pub async fn xcloud_token(&self) -> Result<Option<(Offering, StreamToken)>> {
        let now = Instant::now();
        {
            let mut cache = self.cache.lock().await;
            if let Some((o, t)) = cache.xcloud.as_ref().filter(|(_, t)| t.is_fresh()) {
                return Ok(Some((*o, t.clone())));
            }
            if let Some(at) = cache.xcloud_unavailable {
                if now.duration_since(at) < CLOUD_UNAVAILABLE_RETRY {
                    return Ok(None);
                }
                cache.xcloud_unavailable = None;
            }
        }
        let xsts = self.gssv_xsts().await?;
        let mut unavailable = None;
        for offering in [Offering::XCloud, Offering::XCloudF2p] {
            match self.auth.gssv_login(offering, &xsts.token).await {
                Ok(t) => {
                    self.cache.lock().await.xcloud = Some((offering, t.clone()));
                    return Ok(Some((offering, t)));
                }
                Err(e) => {
                    let status = match &e {
                        Error::Http { status, .. } => *status,
                        _ => 0,
                    };
                    if status == 401 {
                        self.invalidate().await;
                        return Err(Error::ReauthRequired("xCloud login rejected".into()));
                    }
                    if status == 429 || status >= 500 {
                        return Err(e);
                    }
                    if (400..500).contains(&status) {
                        unavailable = Some(now);
                        tracing::info!(
                            offering = offering.id(),
                            status,
                            "xCloud offering unavailable"
                        );
                        continue;
                    }
                    return Err(e);
                }
            }
        }
        if let Some(at) = unavailable {
            self.cache.lock().await.xcloud_unavailable = Some(at);
        }
        Ok(None)
    }

    pub async fn transfer_token(&self) -> Result<String> {
        self.msa_access_token().await?;
        let refresh = self.stored.lock().await.msa.refresh_token.clone();
        self.auth.transfer_token(&refresh).await
    }

    pub async fn invalidate(&self) {
        *self.cache.lock().await = Cache::default();
    }
}
