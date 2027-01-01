//! Private onboarding. A completed installation must never fall back to setup.
mod endpoint;
mod github;
mod linear;
mod mappings;
mod validation;
use anyhow::{Context, Result, bail, ensure};
use axum::{
    Json, Router,
    body::Body,
    extract::{Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};
use subtle::ConstantTimeEq;

pub enum Mode {
    Operations(PathBuf),
    Setup(Installation),
}

type ApiError = (StatusCode, Json<Value>);
type ApiResult = Result<Json<Value>, ApiError>;

fn invalid(reason: &str) -> ApiError {
    (StatusCode::BAD_REQUEST, Json(json!({"error":reason})))
}

fn storage_error() -> ApiError {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error":"Check setup directory permissions and available disk space."})),
    )
}

#[derive(Clone)]
pub struct Installation {
    directory: PathBuf,
    lock: std::sync::Arc<tokio::sync::Mutex<()>>,
    validated: std::sync::Arc<tokio::sync::Mutex<Option<String>>>,
    shutdown: tokio_util::sync::CancellationToken,
}

fn present(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(meta) => {
            ensure!(
                meta.is_file(),
                "expected regular file at {}",
                path.display()
            );
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

impl Installation {
    pub fn open(directory: PathBuf) -> Result<Self> {
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&directory)?;
        let meta = directory.symlink_metadata()?;
        ensure!(
            meta.is_dir()
                && meta.mode() & 0o077 == 0
                && meta.uid() == fs::metadata("/proc/self")?.uid(),
            "setup directory {} must be private and owned by the controller (0700)",
            directory.display()
        );
        Ok(Self {
            directory: directory.canonicalize()?,
            lock: Default::default(),
            validated: Default::default(),
            shutdown: Default::default(),
        })
    }

    fn write(&self, name: &str, contents: &[u8]) -> Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(&self.directory)?;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        tmp.write_all(contents)?;
        tmp.as_file().sync_all()?;
        tmp.persist(self.directory.join(name))?;
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }

    fn save(&self, name: &str, data: &impl Serialize) -> Result<()> {
        self.write(name, &serde_json::to_vec(data)?)
    }

    fn read<T: serde::de::DeserializeOwned>(&self, name: &str) -> Result<Option<T>> {
        let path = self.directory.join(name);
        if !present(&path)? {
            return Ok(None);
        }
        Ok(Some(serde_json::from_slice(&fs::read(path)?)?))
    }

    fn base(&self) -> Result<String, ApiError> {
        fs::read_to_string(self.directory.join("webhook-origin"))
            .map_err(|_| invalid("Save the public endpoint first."))
    }

    pub fn stage(&self, settings: &str, key: &[u8]) -> Result<()> {
        ensure!(
            !present(&self.directory.join("complete"))?,
            "setup already completed"
        );
        let cfg = crate::config::Config::parse(settings)?;
        ensure!(
            cfg.github.private_key == self.directory.join("github-app.pem") && !key.is_empty(),
            "expected a managed GitHub key"
        );
        self.write("github-app.pem", key)?;
        self.write("settings.toml", settings.as_bytes())
    }

    pub fn mode(self, legacy: &Path, database: &Path) -> Result<Mode> {
        let marker = self.directory.join("complete");
        if present(&marker)? {
            let path = match fs::read(&marker)?.as_slice() {
                b"legacy" => legacy.to_owned(),
                b"managed" => self.directory.join("settings.toml"),
                _ => bail!("invalid setup marker, restore the installation from backup"),
            };
            return Ok(Mode::Operations(path));
        }
        if present(legacy)? {
            crate::config::Config::load(legacy)?;
            self.write("complete", b"legacy")?;
            return Ok(Mode::Operations(legacy.to_owned()));
        }
        ensure!(
            !present(database)?,
            "existing state detected, restore settings.toml or the setup marker"
        );
        Ok(Mode::Setup(self))
    }

    fn token(&self) -> Result<String> {
        ensure!(
            !present(&self.directory.join("complete"))?,
            "setup already completed"
        );
        let path = self.directory.join("setup-token");
        if !present(&path)? {
            let token = format!(
                "{}{}",
                uuid::Uuid::new_v4().simple(),
                uuid::Uuid::new_v4().simple()
            );
            self.write("setup-token", token.as_bytes())?;
        }
        ensure!(
            path.metadata()?.mode() & 0o077 == 0,
            "setup token must be private (0600)"
        );
        let token = fs::read_to_string(&path)?;
        ensure!(
            token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid setup token file"
        );
        Ok(token)
    }

    fn router(&self) -> Result<Router> {
        let token = self.token()?;
        Ok(Router::new()
            .route("/api/setup", get(endpoint::status))
            .route("/api/setup/validate", post(validation::run))
            .route("/api/setup/finish", post(finish))
            .route("/api/setup/mappings", post(mappings::save))
            .route("/api/setup/checks", post(mappings::checks))
            .route("/api/setup/linear", post(linear::connect))
            .route("/api/setup/endpoint", post(endpoint::save))
            .route("/api/setup/github/manifest", post(github::manifest))
            .route("/api/setup/github", post(github::connect))
            .layer(middleware::from_fn_with_state(token, authorize))
            .route("/github/callback", get(github::callback))
            .layer(middleware::from_fn_with_state(self.clone(), serialize))
            .with_state(self.clone())
            .route(
                "/webhook-guide",
                get(|| async { include_str!("../docs/webhooks.md") }),
            )
            .fallback_service(tower_http::services::ServeDir::new("frontend/dist")))
    }

    pub async fn serve(self, container: bool) -> Result<()> {
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.directory.join("setup.lock"))?;
        lock.try_lock()
            .context("another instance is setting up Looma")?;
        let app = self.router()?;
        let host = if container { "0.0.0.0" } else { "127.0.0.1" };
        let listener = tokio::net::TcpListener::bind((host, 5662)).await?;
        tracing::info!(token_file=%self.directory.join("setup-token").display(),"Private setup on port 5662");
        axum::serve(listener, app)
            .with_graceful_shutdown(self.shutdown.cancelled_owned())
            .await?;
        Ok(())
    }
}

#[derive(Deserialize)]
struct Confirmation {
    restart: bool,
}

async fn finish(State(setup): State<Installation>, Json(input): Json<Confirmation>) -> ApiResult {
    if !input.restart {
        return Err(invalid("Confirm the restart to finish setup."));
    }
    let (_, fingerprint) = validation::staged(&setup)?;
    if setup.validated.lock().await.as_ref() != Some(&fingerprint) {
        return Err(invalid("Run validation again before restarting."));
    }
    // Staged files are already synced. Only this atomic rename makes them visible to startup.
    setup
        .write("complete", b"managed")
        .map_err(|_| storage_error())?;
    setup.shutdown.cancel();
    for name in [
        "setup-token",
        "linear.json",
        "github.json",
        "github-pending.json",
        "mappings.json",
        "webhook-origin",
    ] {
        if let Err(error) = fs::remove_file(setup.directory.join(name))
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(
                file = name,
                "Could not remove an obsolete private setup file"
            );
        }
    }
    Ok(Json(json!({"restarting":true})))
}

// Serialize setup mutations, including single-use GitHub callbacks.
async fn serialize(
    State(setup): State<Installation>,
    request: Request<Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    let _guard = setup.lock.lock().await;
    if setup.shutdown.is_cancelled()
        || !matches!(present(&setup.directory.join("complete")), Ok(false))
    {
        return Err(StatusCode::GONE);
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
        .headers_mut()
        .insert(header::REFERRER_POLICY, "no-referrer".parse().unwrap());
    Ok(response)
}

async fn authorize(
    State(token): State<String>,
    request: Request<Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    let supplied = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.as_bytes().strip_prefix(b"Bearer "))
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if !bool::from(token.as_bytes().ct_eq(supplied)) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(next.run(request).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn private_api_requires_token_and_never_routes_webhooks() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("private");
        let Mode::Setup(setup) = Installation::open(root.clone())
            .unwrap()
            .mode(&tmp.path().join("settings.toml"), &tmp.path().join("db"))
            .unwrap()
        else {
            panic!()
        };
        let app = setup.router().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let token = setup.token().unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for (path, auth, expected) in [
            ("api/setup", None, 401),
            ("api/setup", Some("wrong"), 401),
            ("api/setup", Some(token.as_str()), 200),
            ("webhooks/linear", Some(token.as_str()), 404),
            ("webhooks/github", Some(token.as_str()), 404),
        ] {
            let mut req = client.get(format!("http://{address}/{path}"));
            if let Some(value) = auth {
                req = req.bearer_auth(value)
            }
            let response = req.send().await.unwrap();
            assert_eq!(response.status(), expected);
            assert!(!response.text().await.unwrap().contains(&token));
        }
        let endpoint = format!("http://{address}/api/setup/endpoint");
        let body = json!({"base":"https://1.1.1.1"});
        assert_eq!(
            client
                .post(&endpoint)
                .json(&body)
                .send()
                .await
                .unwrap()
                .status(),
            401
        );
        assert_eq!(
            client
                .post(&endpoint)
                .bearer_auth(&token)
                .json(&json!({"base":"https://127.1"}))
                .send()
                .await
                .unwrap()
                .status(),
            400
        );
        assert!(!root.join("webhook-origin").exists());
        let saved = client
            .post(&endpoint)
            .bearer_auth(&token)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(saved.status(), 200);
        let restored = client
            .get(format!("http://{address}/api/setup"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(
            restored["endpoint"]["github"],
            "https://1.1.1.1/webhooks/github"
        );
        server.abort();
        assert!(Installation::open(root.clone()).unwrap().token().unwrap() == token);
        assert_eq!(root.metadata().unwrap().mode() & 0o777, 0o700);
        assert_eq!(
            root.join("setup-token").metadata().unwrap().mode() & 0o777,
            0o600
        );
    }

    #[tokio::test]
    async fn only_confirmed_current_validation_completes_and_drains_the_response() {
        let tmp = tempfile::tempdir().unwrap();
        let setup = mappings::tests::fixture(tmp.path());
        let rows = serde_json::from_value(
            json!([{"team":"team","project":"","repository":"org/repo","checks":[]}]),
        )
        .unwrap();
        let _ = mappings::save(State(setup.clone()), Json(rows))
            .await
            .unwrap();
        let token = setup.token().unwrap();
        let router = setup.router().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/api/setup/finish", listener.local_addr().unwrap());
        let stop = setup.shutdown.clone();
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(stop.cancelled_owned())
                .await
                .unwrap()
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let confirm = |restart: bool| {
            client
                .post(&url)
                .bearer_auth(&token)
                .json(&json!({"restart":restart}))
                .send()
        };
        assert_eq!(confirm(true).await.unwrap().status(), 400);
        let (_, digest) = validation::staged(&setup).unwrap();
        *setup.validated.lock().await = Some(digest);
        assert_eq!(confirm(false).await.unwrap().status(), 400);
        setup.write("github-app.pem", b"incomplete").unwrap();
        assert_eq!(confirm(true).await.unwrap().status(), 400);
        assert!(!setup.directory.join("complete").exists());
        setup.write("github-app.pem", b"fixture").unwrap();
        assert_eq!(
            confirm(true).await.unwrap().json::<Value>().await.unwrap()["restarting"],
            true
        );
        tokio::time::timeout(std::time::Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
        assert!(!setup.directory.join("setup-token").exists());
        assert!(setup.router().is_err());
        let db = tmp.path().join("state.sqlite3");
        fs::write(&db, b"state").unwrap();
        for _ in 0..2 {
            let Mode::Operations(path) = Installation::open(setup.directory.clone())
                .unwrap()
                .mode(&tmp.path().join("legacy"), &db)
                .unwrap()
            else {
                panic!()
            };
            let cfg = crate::config::Config::parse(&fs::read_to_string(path).unwrap()).unwrap();
            assert_eq!(cfg.repositories[0].github_repo, "org/repo");
            assert_eq!(fs::read(cfg.github.private_key).unwrap(), b"fixture");
            assert_eq!(fs::read(&db).unwrap(), b"state");
        }
    }

    #[test]
    fn existing_and_managed_installations_fail_closed() {
        for managed in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let root = dir.join("private");
            let legacy = dir.join("settings.toml");
            let db = dir.join("state.sqlite3");
            let key = root.join("github-app.pem");
            let settings = format!(
                "{}\n[service]\nworkspace_root = {:?}\ndatabase = {:?}",
                include_str!("../looma.example.toml")
                    .replace("[github]", &format!("[github]\nprivate_key = {key:?}")),
                dir.join("git"),
                db
            );
            fs::create_dir(dir.join("git")).unwrap();
            let open = || Installation::open(root.clone()).unwrap();
            let mode = || open().mode(&legacy, &db);
            if managed {
                open().stage(&settings, b"fixture").unwrap();
                for path in [&key, &root.join("settings.toml")] {
                    assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);
                }
                assert!(matches!(mode().unwrap(), Mode::Setup(_)));
                open().write("complete", b"managed").unwrap();
            } else {
                fs::write(&legacy, &settings).unwrap();
            }
            fs::write(&db, b"existing").unwrap();
            let Mode::Operations(path) = mode().unwrap() else {
                panic!()
            };
            crate::config::Config::load(&path).unwrap();
            fs::remove_file(&path).unwrap();
            let Mode::Operations(path) = mode().unwrap() else {
                panic!()
            };
            assert!(crate::config::Config::load(&path).is_err());
            assert_eq!(fs::read(&db).unwrap(), b"existing");
            fs::remove_file(root.join("complete")).unwrap();
            assert!(mode().is_err());
        }
    }
}
