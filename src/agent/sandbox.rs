//! Controller-only client for the local Docker Sandboxes REST API.
use crate::engine::types::{Fault, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode, header};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::time::{Instant, sleep};

pub const TESTED_RUNTIME: &str = "sbx v0.57.0 (9d19048e5ee8fb0caeefbb564ec858260a6ce6dc)";
pub const CHECKOUT: &str = "/home/agent/workspace/checkout";
pub const KIT: &str = "oci://docker.io/sbx/codex@sha256:a3d321cae341ea330a69d1e8a45f62b56fcb330b340bdfd313e16791b257fa15";
const JSON_LIMIT: usize = 8 * 1024 * 1024;
const LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone)]
pub struct Sandbox {
    http: Client,
    socket: PathBuf,
}

#[derive(Debug, Deserialize)]
pub struct SandboxInfo {
    pub id: String,
    pub display_name: Option<String>,
    pub status: String,
}

#[derive(Debug, Deserialize)]
pub struct Exec {
    pub exit_code: i32,
    #[serde(deserialize_with = "decode_bytes")]
    pub stdout: Vec<u8>,
    #[serde(deserialize_with = "decode_bytes")]
    pub stderr: Vec<u8>,
    incomplete: bool,
}

#[derive(Deserialize)]
struct Page<T> {
    #[serde(alias = "sandboxes", alias = "secrets")]
    items: Vec<T>,
    next_page_cursor: Option<String>,
}

#[derive(Deserialize)]
struct Operation {
    resource: String,
    status: String,
    done: bool,
}

impl Sandbox {
    pub fn new(path: &Path) -> Result<Self> {
        let http = Client::builder()
            .unix_socket(path)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(45))
            .build()
            .map_err(transport)?;
        Ok(Self {
            http,
            socket: path.to_owned(),
        })
    }

    pub(crate) fn socket(&self) -> &Path {
        &self.socket
    }

    pub async fn check(&self) -> Result<()> {
        let features: Value = receive(self.request(Method::GET, "/v0/features")).await?;
        if features["actions"]["sandbox.create"]["served"] != true
            || features["actions"]["file.get_content"]["served"] != true
            || features["actions"]["file.replace_content"]["served"] != true
        {
            return Err(Fault::Block(format!(
                "unsupported Sandboxes API. Tested runtime: {TESTED_RUNTIME}"
            )));
        }
        Ok(())
    }

    pub async fn resolve_credential(&self, configured: &str) -> Result<String> {
        let id = if configured == "openai" {
            let secrets: Vec<Value> = self.pages("/v0/secrets", "").await?;
            let mut matches = secrets.iter().filter(|m| global_openai(m));
            let first = matches.next().ok_or_else(|| {
                Fault::Block(
                    "No global OpenAI credential. Run sbx secret set openai --oauth".into(),
                )
            })?;
            if matches.next().is_some() {
                return Err(Fault::Block("Multiple global OpenAI credentials. Set sandbox.credential to the intended secret ID".into()));
            }
            first["id"]
                .as_str()
                .ok_or_else(|| protocol("missing credential ID"))?
                .to_owned()
        } else {
            configured.to_owned()
        };
        self.check_credential(&id).await?;
        Ok(id)
    }

    pub async fn check_credential(&self, credential: &str) -> Result<()> {
        validate_segment(credential)?;
        let metadata: Value =
            self.lookup(&format!("/v0/secrets/{credential}")).await?.ok_or_else(|| Fault::Block("OpenAI secret missing. Check sandbox.credential or run sbx secret set openai --oauth".into()))?;
        if metadata["id"] != credential || !global_openai(&metadata) {
            return Err(Fault::Block(
                "configured Sandboxes credential is not a host-managed OpenAI credential".into(),
            ));
        }
        Ok(())
    }

    pub async fn list(&self) -> Result<Vec<SandboxInfo>> {
        self.pages("/v0/sandboxes", "").await
    }

    async fn pages<T: DeserializeOwned>(&self, path: &str, filter: &str) -> Result<Vec<T>> {
        let mut items = Vec::new();
        let mut seen = HashSet::new();
        let mut cursor = None;
        loop {
            let query = list_query(filter, cursor.as_deref());
            let page: Page<T> = receive(self.request(Method::GET, path).query(&query)).await?;
            items.extend(page.items);
            let Some(next) = page.next_page_cursor else {
                return Ok(items);
            };
            if !seen.insert(next.clone()) {
                return Err(protocol("repeated page cursor"));
            }
            cursor = Some(next);
        }
    }

    pub async fn inspect(&self, id: &str) -> Result<Option<SandboxInfo>> {
        let item: Option<SandboxInfo> = self.lookup(&sandbox_path(id, "")?).await?;
        if item.as_ref().is_some_and(|info| info.id != id) {
            return Err(protocol("sandbox identity mismatch"));
        }
        Ok(item)
    }

    async fn lookup<T: DeserializeOwned>(&self, path: &str) -> Result<Option<T>> {
        let result = send(self.request(Method::GET, path)).await?;
        if result.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        read_json(result).await.map(Some)
    }

    pub async fn named(&self, name: &str) -> Result<Option<SandboxInfo>> {
        let filter = format!("display_name={name}");
        let mut existing: Vec<SandboxInfo> = self.pages("/v0/sandboxes", &filter).await?;
        match existing.len() {
            0 => Ok(None),
            1 if existing[0].display_name.as_deref() == Some(name) => Ok(existing.pop()),
            _ => Err(Fault::Block("ambiguous Looma sandbox identity".into())),
        }
    }

    pub async fn find_or_create(
        &self,
        name: &str,
        mixins: &[String],
        credential: &str,
    ) -> Result<String> {
        if let Some(existing) = self.named(name).await? {
            validate_segment(&existing.id)?;
            return Ok(existing.id);
        }
        let mut kits = vec![json!({"ref": KIT})];
        kits.extend(mixins.iter().map(|reference| json!({"ref": reference})));
        let response = send(
            self.request(Method::POST, "/v0/sandboxes")
                .header("Idempotency-Key", format!("looma-create-{name}"))
                .json(&json!({
                    "display_name": name,
                    "kits": kits,
                    "bindings": {"credentials": [{"service": "openai", "secret_id": credential}]}
                })),
        )
        .await?;
        let location = operation_location(&response)?;
        let info: SandboxInfo = read_json(response).await?;
        if info.display_name.as_deref() != Some(name) {
            return Err(protocol("created sandbox name mismatch"));
        }
        let resource = sandbox_path(&info.id, "")?;
        if let Some(location) = location {
            self.wait_operation(&location, &resource).await?;
        }
        Ok(info.id)
    }

    pub async fn start(&self, id: &str) -> Result<()> {
        self.set_running(id, true, None).await
    }

    pub async fn stop(&self, id: &str) -> Result<()> {
        self.set_running(id, false, None).await
    }

    pub(crate) async fn worker_state(
        &self,
        id: &str,
        name: &str,
        start: bool,
        saved: bool,
    ) -> Result<()> {
        validate_segment(id)?;
        let source = if saved { "saved" } else { "newly resolved" };
        let verb = if start { "start" } else { "stop" };
        let context = |msg: String| format!("{verb} {source} sandbox {id}: {msg}");
        self.set_running(id, start, Some(name))
            .await
            .map_err(|e| match e {
                Fault::Block(msg) => Fault::Block(context(msg)),
                Fault::Retry(msg, after) => Fault::Retry(context(msg), after),
                other => other,
            })
    }

    async fn set_running(&self, id: &str, start: bool, expected: Option<&str>) -> Result<()> {
        let (verb, desired) = if start {
            ("start", "running")
        } else {
            ("stop", "stopped")
        };
        let resource = sandbox_path(id, "")?;
        let path = format!("{resource}/{verb}");
        let deadline = Instant::now() + LIFECYCLE_TIMEOUT;
        let mut misses = 0;
        loop {
            let Some(info) = self.inspect(id).await? else {
                if !start {
                    return Ok(());
                }
                // The daemon may acknowledge creation before inspection can see the resource.
                if expected.is_some() && misses < 4 {
                    misses += 1;
                    poll(deadline, "sandbox inspection").await?;
                    continue;
                }
                return Err(protocol(
                    "missing on inspection. Check the daemon and restore the original sandbox before requeuing",
                ));
            };
            if expected.is_some() && info.display_name.as_deref() != expected {
                if !start {
                    return Ok(()); // Never park an unrelated worker when reporting a failed start.
                }
                return Err(protocol(
                    "unexpected worker name. Restore the original sandbox before requeuing",
                ));
            }
            match info.status.as_str() {
                status if status == desired => return Ok(()),
                "creating" | "starting" | "stopping" => {
                    poll(deadline, "sandbox transition").await?
                }
                "running" | "stopped" => break,
                _ => return Err(protocol("sandbox cannot change state")),
            }
        }
        let response =
            expect_success(send(self.request(Method::POST, &path).json(&json!({}))).await?)?;
        self.finish_operation(response, &resource).await
    }

    pub async fn delete(&self, id: &str) -> Result<()> {
        let resource = sandbox_path(id, "")?;
        let response = send(
            self.request(Method::DELETE, &resource)
                .query(&[("force", true)])
                .header("Idempotency-Key", id),
        )
        .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(());
        }
        self.finish_operation(expect_success(response)?, &resource)
            .await
    }

    async fn finish_operation(&self, response: Response, resource: &str) -> Result<()> {
        if let Some(location) = operation_location(&response)? {
            self.wait_operation(&location, resource).await?;
        }
        Ok(())
    }

    async fn wait_operation(&self, location: &str, resource: &str) -> Result<()> {
        let deadline = Instant::now() + LIFECYCLE_TIMEOUT;
        loop {
            let operation: Operation = receive(self.request(Method::GET, location)).await?;
            if operation.resource != resource {
                return Err(protocol("operation resource mismatch"));
            }
            if operation.done {
                if operation.status == "succeeded" {
                    return Ok(());
                }
                return Err(retry("asynchronous Sandboxes operation failed"));
            }
            poll(deadline, "asynchronous Sandboxes operation").await?;
        }
    }

    pub async fn exec(&self, id: &str, cmd: &[String], cwd: Option<&str>) -> Result<Exec> {
        let path = sandbox_path(id, "/exec")?;
        let request = Command {
            cmd,
            working_dir: cwd,
        };
        let result: Exec = receive(self.request(Method::POST, &path).json(&request)).await?;
        if result.incomplete {
            return Err(Fault::Block(
                "sandbox command output exceeded the runtime limit".into(),
            ));
        }
        Ok(result)
    }

    pub async fn upload(&self, id: &str, path: &str, data: Vec<u8>) -> Result<()> {
        let size = data.len();
        let target = sandbox_path(id, "/files/content")?;
        let receipt: Value = receive(
            self.request(Method::PUT, &target)
                .query(&[("path", path)])
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .body(data),
        )
        .await?;
        if receipt["size_bytes"].as_u64() != Some(size as u64) {
            return Err(protocol("sandbox upload length mismatch"));
        }
        Ok(())
    }

    pub async fn download(&self, id: &str, path: &str, limit: usize) -> Result<Vec<u8>> {
        let target = sandbox_path(id, "/files/content")?;
        let response = send(self.request(Method::GET, &target).query(&[("path", path)])).await?;
        bounded_body(expect_success(response)?, limit).await
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.http.request(method, format!("http://localhost{path}"))
    }
}

#[derive(serde::Serialize)]
struct Command<'a> {
    cmd: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    working_dir: Option<&'a str>,
}

fn global_openai(metadata: &Value) -> bool {
    metadata["service_type"] == "openai"
        && metadata["sandbox_id"].is_null()
        && matches!(metadata["type"].as_str(), Some("token" | "oauth_refresh"))
}

fn validate_segment(id: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > 128
        || !id.as_bytes()[0].is_ascii_alphanumeric()
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
    {
        return Err(protocol("invalid resource identifier"));
    }
    Ok(())
}

fn sandbox_path(id: &str, suffix: &str) -> Result<String> {
    validate_segment(id)?;
    Ok(format!("/v0/sandboxes/{id}{suffix}"))
}

fn operation_location(response: &Response) -> Result<Option<String>> {
    if response.status() != StatusCode::ACCEPTED {
        return Ok(None);
    }
    let location = response
        .headers()
        .get(header::LOCATION)
        .and_then(|h| h.to_str().ok())
        .ok_or_else(|| protocol("operation Location missing"))?;
    if !location.strip_prefix("/v0/operations/").is_some_and(|id| {
        id.starts_with(|c: char| c.is_ascii_alphabetic())
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.:@".contains(&c))
    }) {
        return Err(protocol("invalid operation identifier"));
    }
    Ok(Some(location.to_owned()))
}

fn list_query<'a>(filter: &'a str, cursor: Option<&'a str>) -> Vec<(&'a str, &'a str)> {
    let mut query = vec![("limit", "100")];
    if !filter.is_empty() {
        query.push(("filter", filter));
    }
    if let Some(cursor) = cursor {
        query.push(("page_cursor", cursor));
    }
    query
}

fn decode_bytes<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Vec<u8>, D::Error> {
    STANDARD
        .decode(String::deserialize(d)?)
        .map_err(serde::de::Error::custom)
}

async fn send(request: RequestBuilder) -> Result<Response> {
    request.send().await.map_err(transport)
}

fn expect_success(response: Response) -> Result<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let after = response
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|h| h.to_str().ok())
        .and_then(|value| value.parse().ok());
    // Do not log arbitrary daemon error bodies, which can quote arguments or input.
    let message = format!("Sandboxes API returned HTTP {status}");
    match status {
        StatusCode::TOO_MANY_REQUESTS => Err(Fault::RateLimited(after)),
        StatusCode::CONFLICT | StatusCode::PRECONDITION_FAILED | StatusCode::REQUEST_TIMEOUT => {
            Err(Fault::Retry(message, after))
        }
        _ if status.is_server_error() => Err(Fault::Retry(message, after)),
        _ => Err(Fault::Block(message)),
    }
}

async fn bounded_body(mut response: Response, limit: usize) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport)? {
        if chunk.len() > limit.saturating_sub(data.len()) {
            return Err(protocol("response exceeded its size limit"));
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

async fn receive<T: DeserializeOwned>(request: RequestBuilder) -> Result<T> {
    read_json(send(request).await?).await
}

async fn read_json<T: DeserializeOwned>(response: Response) -> Result<T> {
    let bytes = bounded_body(expect_success(response)?, JSON_LIMIT).await?;
    serde_json::from_slice(&bytes).map_err(|_| protocol("invalid JSON response"))
}

async fn poll(deadline: Instant, action: &str) -> Result<()> {
    if Instant::now() >= deadline {
        return Err(retry(&format!("timed out waiting for {action}")));
    }
    sleep(Duration::from_millis(500)).await;
    Ok(())
}

fn protocol(message: &str) -> Fault {
    Fault::Block(format!("Sandboxes API: {message}"))
}

fn retry(message: &str) -> Fault {
    Fault::Retry(message.into(), None)
}

fn transport(_: reqwest::Error) -> Fault {
    retry("cannot communicate with the local Sandboxes daemon")
}
