//! Test users stored in `<state-dir>/app.sqlite` via the Laravel `TestLogin` model, with
//! `password` and `otp_secret` encrypted at rest using `APP_KEY` (`laravel-app.key`), plus
//! one-shot automatic import from legacy `<state-dir>/secrets/test-logins.bin`.

use std::{
    io::Read as _,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use conn_contract::{
    SaveTestLoginInput, TestLoginList, TestLoginSecrets, TestLoginSummary,
    TestLoginSummaryCreatedBy, UpdateTestLoginInput,
};
use conn_engine::BoxFuture;
use conn_mcp::TestLoginsPort;
use laravel::model::{create, update};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::{laravel_app::AppHandle, models::TestLogin};

pub mod origin;
pub mod totp;

/// T3 has no count cap; bound each store to 1,024 rows matching legacy `conn-features`.
pub const MAX_LOGINS: usize = 1024;
/// Bounds the legacy secret-store file read, including files written by T3.
const MAX_LEGACY_BYTES: u64 = 16 * 1024 * 1024;
/// Marker key in `legacy_imports` preventing re-import after user deletions.
const LEGACY_IMPORT_SOURCE: &str = "test_logins";

#[derive(Debug, thiserror::Error)]
pub enum TestLoginError {
    #[error("Conn could not read or save its test logins.")]
    Store,
    #[error("No test login with this id.")]
    NotFound(String),
}

impl TestLoginError {
    pub fn to_contract(&self) -> Value {
        match self {
            Self::Store => json!({"_tag":"TestLoginStoreError"}),
            Self::NotFound(id) => json!({"_tag":"TestLoginNotFoundError","id":id}),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyStoredLogin {
    id: String,
    label: String,
    url: String,
    username: String,
    password: String,
    #[serde(deserialize_with = "Option::deserialize")]
    otp_secret: Option<String>,
    created_at: String,
    created_by: TestLoginSummaryCreatedBy,
}

#[derive(Serialize, Deserialize)]
struct LegacyStored {
    version: u8,
    logins: Vec<LegacyStoredLogin>,
}

#[derive(Clone, Debug)]
pub struct TestLogins {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    app: AppHandle,
    legacy_dir: PathBuf,
    write_lock: Mutex<()>,
    import_lock: Mutex<()>,
    imported: AtomicBool,
}

impl TestLogins {
    pub fn new(app: AppHandle, state_dir: &Path) -> Self {
        Self {
            inner: Arc::new(Inner {
                app,
                legacy_dir: state_dir.join("secrets"),
                write_lock: Mutex::new(()),
                import_lock: Mutex::new(()),
                imported: AtomicBool::new(false),
            }),
        }
    }

    async fn ensure_imported(&self) -> Result<(), TestLoginError> {
        if self.inner.imported.load(Ordering::Acquire) {
            return Ok(());
        }
        let _guard = self.inner.import_lock.lock().await;
        if self.inner.imported.load(Ordering::Acquire) {
            return Ok(());
        }

        let already_recorded = self
            .inner
            .app
            .scope(async || {
                let source = LEGACY_IMPORT_SOURCE;
                let rows = laravel::db::query!(
                    "SELECT source FROM legacy_imports WHERE source = {source}"
                )
                .select()
                .await?;
                Ok::<bool, laravel::Error>(!rows.is_empty())
            })
            .await
            .map_err(|_| TestLoginError::Store)?;

        if already_recorded {
            self.inner.imported.store(true, Ordering::Release);
            return Ok(());
        }

        let legacy_path = self.inner.legacy_dir.join("test-logins.bin");
        let legacy_logins = tokio::task::spawn_blocking(move || read_legacy(&legacy_path))
            .await
            .map_err(|_| TestLoginError::Store)??;

        let now_ms = conn_support::time::now_ms() as i64;
        self.inner
            .app
            .scope(async || -> Result<(), TestLoginError> {
                if let Some(logins) = legacy_logins {
                    for login in logins {
                        let login_id = login.id.clone();
                        let exists = TestLogin::query()
                            .filter(TestLogin::login_id.eq(login_id))
                            .first()
                            .await
                            .map_err(|_| TestLoginError::Store)?;
                        if exists.is_some() {
                            continue;
                        }
                        let current_count = count_logins().await?;
                        if current_count >= MAX_LOGINS {
                            break;
                        }
                        create!(TestLogin {
                            login_id: login.id,
                            label: login.label,
                            url: login.url,
                            username: login.username,
                            password: login.password,
                            otp_secret: nonempty(login.otp_secret),
                            created_by: created_by_str(login.created_by),
                            created_at_iso: login.created_at,
                        })
                        .await
                        .map_err(|_| TestLoginError::Store)?;
                    }
                }
                let source = LEGACY_IMPORT_SOURCE;
                laravel::db::query!(
                    "INSERT OR IGNORE INTO legacy_imports (source, imported_at_ms) VALUES ({source}, {now_ms})"
                )
                .insert()
                .await
                .map_err(|_| TestLoginError::Store)?;
                Ok(())
            })
            .await?;

        self.inner.imported.store(true, Ordering::Release);
        Ok(())
    }

    pub async fn list(&self) -> Result<TestLoginList, TestLoginError> {
        self.ensure_imported().await?;
        let rows = self
            .inner
            .app
            .scope(async || TestLogin::query().order_by(TestLogin::id.asc()).get().await)
            .await
            .map_err(|_| TestLoginError::Store)?;
        Ok(TestLoginList {
            items: rows.iter().map(row_to_summary).collect(),
        })
    }

    pub async fn save(
        &self,
        input: SaveTestLoginInput,
        created_by: TestLoginSummaryCreatedBy,
    ) -> Result<TestLoginSummary, TestLoginError> {
        self.ensure_imported().await?;
        let _guard = self.inner.write_lock.lock().await;
        let created_at_iso = conn_support::time::iso_from_ms(conn_support::time::now_ms());
        let login = self
            .inner
            .app
            .scope(async || -> Result<TestLogin, TestLoginError> {
                if count_logins().await? >= MAX_LOGINS {
                    return Err(TestLoginError::Store);
                }
                create!(TestLogin {
                    login_id: conn_support::uuid_v4(),
                    label: conn_support::text::js_trim(&input.label.unwrap_or_default()).to_owned(),
                    url: conn_support::text::js_trim(&input.url).to_owned(),
                    username: input.username,
                    password: input.password,
                    otp_secret: nonempty(input.otp_secret),
                    created_by: created_by_str(created_by),
                    created_at_iso,
                })
                .await
                .map_err(|_| TestLoginError::Store)
            })
            .await?;
        Ok(row_to_summary(&login))
    }

    pub async fn update(
        &self,
        input: UpdateTestLoginInput,
    ) -> Result<TestLoginSummary, TestLoginError> {
        self.ensure_imported().await?;
        let _guard = self.inner.write_lock.lock().await;
        let updated = self
            .inner
            .app
            .scope(async || -> Result<TestLogin, TestLoginError> {
                let id = input.id.clone();
                let mut login = TestLogin::query()
                    .filter(TestLogin::login_id.eq(id))
                    .first()
                    .await
                    .map_err(|_| TestLoginError::Store)?
                    .ok_or_else(|| TestLoginError::NotFound(input.id.clone()))?;

                let label = input
                    .label
                    .map(|value| conn_support::text::js_trim(&value).to_owned())
                    .unwrap_or_else(|| login.label.clone());
                let url = input
                    .url
                    .map(|value| conn_support::text::js_trim(&value).to_owned())
                    .unwrap_or_else(|| login.url.clone());
                let username = input.username.unwrap_or_else(|| login.username.clone());
                let password = input
                    .password
                    .unwrap_or_else(|| login.password.as_ref().to_owned());
                let otp_secret = match input.otp_secret {
                    Some(value) => nonempty(value),
                    None => login.otp_secret.as_ref().map(|s| s.as_ref().to_owned()),
                };

                update!(login {
                    label,
                    url,
                    username,
                    password,
                    otp_secret,
                })
                .await
                .map_err(|_| TestLoginError::Store)?;
                Ok(login)
            })
            .await?;
        Ok(row_to_summary(&updated))
    }

    pub async fn remove(&self, id: &str) -> Result<(), TestLoginError> {
        self.ensure_imported().await?;
        let _guard = self.inner.write_lock.lock().await;
        let id = id.to_owned();
        self.inner
            .app
            .scope(async || -> Result<(), TestLoginError> {
                let login = TestLogin::query()
                    .filter(TestLogin::login_id.eq(id.clone()))
                    .first()
                    .await
                    .map_err(|_| TestLoginError::Store)?
                    .ok_or(TestLoginError::NotFound(id))?;
                login.delete().await.map_err(|_| TestLoginError::Store)?;
                Ok(())
            })
            .await
    }

    pub async fn reveal(&self, id: &str) -> Result<TestLoginSecrets, TestLoginError> {
        self.ensure_imported().await?;
        let id = id.to_owned();
        let login = self
            .inner
            .app
            .scope(async || -> Result<TestLogin, TestLoginError> {
                TestLogin::query()
                    .filter(TestLogin::login_id.eq(id.clone()))
                    .first()
                    .await
                    .map_err(|_| TestLoginError::Store)?
                    .ok_or(TestLoginError::NotFound(id))
            })
            .await?;
        Ok(TestLoginSecrets {
            password: login.password.into_inner(),
            otp_secret: login.otp_secret.map(laravel::crypt::Encrypted::into_inner),
        })
    }
}

impl TestLoginsPort for TestLogins {
    fn list(&self) -> BoxFuture<'_, Result<TestLoginList, String>> {
        Box::pin(async move { TestLogins::list(self).await.map_err(|e| e.to_string()) })
    }

    fn save(
        &self,
        input: SaveTestLoginInput,
        created_by: TestLoginSummaryCreatedBy,
    ) -> BoxFuture<'_, Result<TestLoginSummary, String>> {
        Box::pin(async move {
            TestLogins::save(self, input, created_by)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn reveal(&self, id: &str) -> BoxFuture<'_, Result<TestLoginSecrets, String>> {
        let id = id.to_owned();
        Box::pin(async move {
            TestLogins::reveal(self, &id)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn totp_code(&self, otp_secret: &str, now_ms: u64) -> Option<String> {
        totp::parse_totp_setup(otp_secret).map(|setup| totp::totp_code(&setup, now_ms))
    }
}

async fn count_logins() -> Result<usize, TestLoginError> {
    let rows = laravel::db::query!("SELECT COUNT(*) AS count FROM test_logins")
        .select()
        .await
        .map_err(|_| TestLoginError::Store)?;
    let count = rows
        .first()
        .and_then(|row| row.try_get::<i64>("count").ok())
        .unwrap_or(0);
    Ok(usize::try_from(count).unwrap_or(usize::MAX))
}

fn created_by_str(created_by: TestLoginSummaryCreatedBy) -> String {
    match created_by {
        TestLoginSummaryCreatedBy::User => "user".to_owned(),
        TestLoginSummaryCreatedBy::Agent => "agent".to_owned(),
    }
}

fn parse_created_by(value: &str) -> TestLoginSummaryCreatedBy {
    match value {
        "agent" => TestLoginSummaryCreatedBy::Agent,
        _ => TestLoginSummaryCreatedBy::User,
    }
}

fn row_to_summary(row: &TestLogin) -> TestLoginSummary {
    TestLoginSummary {
        id: row.login_id.clone(),
        label: row.label.clone(),
        url: row.url.clone(),
        username: row.username.clone(),
        has_otp: row.otp_secret.is_some(),
        created_at: row.created_at_iso.clone(),
        created_by: parse_created_by(&row.created_by),
    }
}

fn nonempty(value: Option<String>) -> Option<String> {
    value
        .map(|s| conn_support::text::js_trim(&s).to_owned())
        .filter(|s| !s.is_empty())
}

fn read_legacy(path: &Path) -> Result<Option<Vec<LegacyStoredLogin>>, TestLoginError> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(TestLoginError::Store),
    };
    let mut bytes = Vec::new();
    file.take(MAX_LEGACY_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| TestLoginError::Store)?;
    if bytes.len() as u64 > MAX_LEGACY_BYTES {
        return Err(TestLoginError::Store);
    }
    let stored: LegacyStored = serde_json::from_slice(&bytes).map_err(|_| TestLoginError::Store)?;
    if stored.version != 1 || stored.logins.len() > MAX_LOGINS {
        return Err(TestLoginError::Store);
    }
    Ok(Some(stored.logins))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use conn_contract::{SaveTestLoginInput, TestLoginSummaryCreatedBy, UpdateTestLoginInput};
    use conn_mcp::TestLoginsPort;
    use serde_json::json;

    use super::{TestLoginError, TestLogins, origin, totp};
    use crate::laravel_app::AppHandle;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "conn-test-logins-{label}-{}-{}",
                std::process::id(),
                conn_support::uuid_v4()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn crud_encrypts_secrets_at_rest_and_round_trips_totp() {
        let dir = TempDir::new("crud");
        let app = AppHandle::boot_with_options(&dir.0, None, None)
            .await
            .expect("boot laravel app");
        let store = TestLogins::new(app.clone(), &dir.0);

        let saved = store
            .save(
                SaveTestLoginInput {
                    label: Some("  Admin  ".into()),
                    url: "  http://myapp.test/login  ".into(),
                    username: "admin@myapp.test".into(),
                    password: "super-secret-password".into(),
                    otp_secret: Some("  JBSWY3DPEHPK3PXP  ".into()),
                },
                TestLoginSummaryCreatedBy::Agent,
            )
            .await
            .expect("save login");
        assert_eq!(saved.label, "Admin", "label must be trimmed");
        assert_eq!(saved.url, "http://myapp.test/login", "url must be trimmed");
        assert!(saved.has_otp, "has_otp must reflect stored otp_secret");
        assert_eq!(
            saved.created_by,
            TestLoginSummaryCreatedBy::Agent,
            "created_by must round-trip"
        );

        // Verify raw SQLite columns hold ciphertext, never plaintext.
        let (raw_pw, raw_otp) = app
            .scope(async || -> laravel::Result<(String, Option<String>)> {
                let id = saved.id.clone();
                let rows = laravel::db::query!(
                    "SELECT password, otp_secret FROM test_logins WHERE login_id = {id}"
                )
                .select()
                .await?;
                let row = rows.first().expect("stored row");
                Ok((row.try_get("password")?, row.try_get("otp_secret")?))
            })
            .await
            .expect("raw sqlite read");
        assert_ne!(
            raw_pw, "super-secret-password",
            "password column must be encrypted at rest"
        );
        assert!(
            !raw_pw.contains("super-secret-password"),
            "plaintext password must not appear in ciphertext"
        );
        let raw_otp = raw_otp.expect("otp_secret stored");
        assert_ne!(
            raw_otp, "JBSWY3DPEHPK3PXP",
            "otp_secret column must be encrypted at rest"
        );

        // Reveal decrypts both fields cleanly.
        let revealed = store.reveal(&saved.id).await.expect("reveal");
        assert_eq!(
            revealed.password, "super-secret-password",
            "decrypted password must match"
        );
        assert_eq!(
            revealed.otp_secret.as_deref(),
            Some("JBSWY3DPEHPK3PXP"),
            "decrypted otp_secret must match"
        );

        // Port TOTP helper computes RFC 6238 code.
        let code =
            TestLoginsPort::totp_code(&store, revealed.otp_secret.as_deref().expect("otp"), 59_000)
                .expect("totp code");
        assert_eq!(code.len(), 6, "default TOTP code has 6 digits");
        let setup = totp::parse_totp_setup("JBSWY3DPEHPK3PXP").expect("totp setup");
        assert_eq!(
            code,
            totp::totp_code(&setup, 59_000),
            "port totp_code matches helper"
        );

        // Update clearing otp_secret sets has_otp = false.
        let updated = store
            .update(UpdateTestLoginInput {
                id: saved.id.clone(),
                label: Some("Staff".into()),
                url: None,
                username: None,
                password: None,
                otp_secret: Some(Some("   ".into())),
            })
            .await
            .expect("update login");
        assert_eq!(updated.label, "Staff", "label updated");
        assert!(!updated.has_otp, "blank otp_secret clears otp");
        let revealed_after = store.reveal(&saved.id).await.expect("reveal after update");
        assert_eq!(
            revealed_after.password, "super-secret-password",
            "untouched password stays intact"
        );
        assert_eq!(
            revealed_after.otp_secret, None,
            "cleared otp_secret reveals as None"
        );

        store.remove(&saved.id).await.expect("remove login");
        assert!(
            matches!(
                store.reveal(&saved.id).await,
                Err(TestLoginError::NotFound(_))
            ),
            "removed login must return NotFound"
        );

        assert_eq!(
            origin::matching_origin(&["myapp.test".into()], "http://www.myapp.test/login"),
            Some("http://www.myapp.test".into()),
            "origin matching strips www and allows http for .test"
        );
        app.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn one_shot_legacy_import_preserves_legacy_file_and_never_resurrects_deleted_rows() {
        let dir = TempDir::new("legacy-import");
        let secrets_dir = dir.0.join("secrets");
        let legacy_payload = json!({
            "version": 1,
            "logins": [{
                "id": "legacy-1",
                "label": "Legacy User",
                "url": "https://example.com/login",
                "username": "legacy@example.com",
                "password": "legacy-password",
                "otpSecret": "GEZDGNBVGY3TQOJQ",
                "createdAt": "2026-01-02T03:04:05Z",
                "createdBy": "user"
            }]
        });
        conn_support::secret_store::write(
            &secrets_dir,
            "test-logins",
            legacy_payload.to_string().as_bytes(),
        )
        .expect("write legacy test-logins.bin");

        let app = AppHandle::boot_with_options(&dir.0, None, None)
            .await
            .expect("boot app");
        let store = TestLogins::new(app.clone(), &dir.0);

        let listed = store.list().await.expect("list after import");
        assert_eq!(listed.items.len(), 1, "legacy login must be imported");
        assert_eq!(listed.items[0].id, "legacy-1", "legacy id preserved");
        assert_eq!(
            listed.items[0].created_at, "2026-01-02T03:04:05Z",
            "legacy createdAt preserved"
        );
        assert!(listed.items[0].has_otp, "legacy otp preserved");
        assert!(
            secrets_dir.join("test-logins.bin").exists(),
            "legacy file must remain on disk for safe downgrade"
        );

        let secrets = store.reveal("legacy-1").await.expect("reveal imported");
        assert_eq!(
            secrets.password, "legacy-password",
            "imported password decrypts cleanly"
        );
        assert_eq!(
            secrets.otp_secret.as_deref(),
            Some("GEZDGNBVGY3TQOJQ"),
            "imported otp_secret decrypts cleanly"
        );

        // Delete the imported row and simulate a full server restart.
        store.remove("legacy-1").await.expect("remove imported");
        app.shutdown().await;

        let rebooted = AppHandle::boot_with_options(&dir.0, None, None)
            .await
            .expect("reboot app");
        let reopened = TestLogins::new(rebooted.clone(), &dir.0);
        let after_restart = reopened.list().await.expect("list after restart");
        assert!(
            after_restart.items.is_empty(),
            "deleted login must not be resurrected from legacy file on restart"
        );
        rebooted.shutdown().await;
    }
}
