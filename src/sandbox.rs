//! Controller-only client for the local Docker Sandboxes REST API.
use crate::domain::{Fault, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode, Url, header};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
    time::Duration,
};
use tokio::time::{Instant, sleep};

pub const TESTED_RUNTIME: &str = "sbx v0.57.0 (9d19048e5ee8fb0caeefbb564ec858260a6ce6dc)";
const JSON_LIMIT: usize = 8 * 1024 * 1024;
const OUTPUT_PAGE: &str = "262144";
const LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone)]
pub struct Sandbox {
    http: Client,
}

#[derive(Debug, Deserialize)]
pub struct SandboxInfo {
    pub id: String,
    pub display_name: Option<String>,
    pub status: String,
}

#[derive(Debug, Deserialize)]
pub struct Process {
    pub id: String,
    pub tag: Option<String>,
    pub status: String,
    pub exit_code: Option<i32>,
}

#[derive(Debug)]
pub struct Exec {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

#[derive(Debug)]
pub struct ProcessOutput {
    pub next: u64,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit_code: Option<i32>,
}

#[derive(Deserialize)]
struct SandboxPage {
    sandboxes: Vec<SandboxInfo>,
    next_page_cursor: Option<String>,
}

#[derive(Deserialize)]
struct ProcessPage {
    processes: Vec<Process>,
    next_page_cursor: Option<String>,
}

#[derive(Deserialize)]
struct CommandOutput {
    exit_code: i32,
    stdout: String,
    stderr: String,
    incomplete: bool,
}

#[derive(Deserialize)]
struct OutputPage {
    chunks: Vec<Chunk>,
    next_resume_from: String,
    exited: Option<ProcessExit>,
    retention: Option<Retention>,
}

#[derive(Deserialize)]
struct Chunk {
    stream: String,
    data: String,
}

#[derive(Deserialize)]
struct ProcessExit {
    exit_code: i32,
}

#[derive(Deserialize)]
struct Retention {
    oldest_available_cursor: String,
}

#[derive(Deserialize)]
struct Operation {
    resource: String,
    status: String,
    done: bool,
}

impl Sandbox {
    pub fn new(path: &Path) -> Result<Self> {
        if !path.is_absolute() {
            return Err(Fault::Block(
                "Sandboxes socket path must be absolute".into(),
            ));
        }
        let http = Client::builder()
            .unix_socket(path)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(45))
            .build()
            .map_err(transport)?;
        Ok(Self { http })
    }

    pub async fn check(&self) -> Result<()> {
        let features: Value = self.json(Method::GET, "/v0/features").await?;
        let actions = &features["actions"];
        for name in [
            "file.get_content",
            "file.replace_content",
            "operation.get",
            "process.exec",
            "process.get",
            "process.get_output",
            "process.list",
            "process.signal",
            "process.start",
            "sandbox.create",
            "sandbox.delete",
            "sandbox.get",
            "sandbox.list",
            "sandbox.start",
            "sandbox.stop",
            "secret.get",
        ] {
            if actions[name]["served"] != true {
                return Err(Fault::Block(format!(
                    "local Sandboxes API does not serve {name}. Tested runtime: {TESTED_RUNTIME}"
                )));
            }
        }
        let available = |name: &str, capability: &str| {
            matches!(
                actions[name][capability].as_str(),
                Some("optional" | "required")
            )
        };
        let credentials = actions["sandbox.create"]["inputs"]
            .as_array()
            .is_some_and(|inputs| inputs.iter().any(|item| item == "bindings.credentials"));
        if !credentials
            || !available("sandbox.create", "replay")
            || !available("process.start", "replay")
            || !available("process.get_output", "resume")
            || !available("sandbox.list", "filtering")
            || !available("process.list", "filtering")
        {
            return Err(Fault::Block(
                "local Sandboxes API lacks credential binding, idempotency, or process recovery support"
                    .into(),
            ));
        }

        self.list().await?;
        Ok(())
    }

    pub async fn check_credential(&self, credential: &str) -> Result<()> {
        validate_segment(credential)?;
        let url = format!("/v0/secrets/{credential}");
        let response = send(self.request(Method::GET, &url, &[])?).await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Err(Fault::Block(
                "configured OpenAI credential was not found in the Sandboxes daemon".into(),
            ));
        }
        let metadata: Value = read_json(expect_success(response).await?).await?;
        if metadata["id"] != credential
            || metadata["service_type"] != "openai"
            || !metadata["sandbox_id"].is_null()
            || !matches!(metadata["type"].as_str(), Some("token" | "oauth_refresh"))
        {
            return Err(Fault::Block(
                "configured Sandboxes credential is not a host-managed OpenAI credential".into(),
            ));
        }
        Ok(())
    }

    pub async fn list(&self) -> Result<Vec<SandboxInfo>> {
        self.list_matching("").await
    }

    async fn list_matching(&self, filter: &str) -> Result<Vec<SandboxInfo>> {
        let mut found = Vec::new();
        let mut seen = HashSet::new();
        let mut cursor = None;
        loop {
            let query = list_query(filter, cursor.as_deref());
            let response = send(self.request(Method::GET, "/v0/sandboxes", &query)?).await?;
            let page: SandboxPage = read_json(expect_success(response).await?).await?;
            found.extend(page.sandboxes);
            cursor = advance(page.next_page_cursor, &mut seen)?;
            if cursor.is_none() {
                return Ok(found);
            }
        }
    }

    pub async fn inspect(&self, id: &str) -> Result<Option<SandboxInfo>> {
        let url = sandbox_path(id, "")?;
        let response = send(self.request(Method::GET, &url, &[])?).await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let info: SandboxInfo = read_json(expect_success(response).await?).await?;
        if info.id != id {
            return Err(protocol("sandbox identity mismatch"));
        }
        Ok(Some(info))
    }

    pub async fn named(&self, name: &str) -> Result<Option<SandboxInfo>> {
        if name.is_empty()
            || name.len() > 64
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
        {
            return Err(Fault::Block("invalid Looma sandbox name".into()));
        }
        let filter = format!("display_name={name}");
        let mut existing = self.list_matching(&filter).await?;
        match existing.len() {
            0 => Ok(None),
            1 if existing[0].display_name.as_deref() == Some(name) => Ok(existing.pop()),
            _ => Err(Fault::Block("ambiguous Looma sandbox identity".into())),
        }
    }

    pub async fn find_or_create(&self, name: &str, kit: &str, credential: &str) -> Result<String> {
        validate_segment(credential)?;
        let id = match self.named(name).await? {
            Some(existing) => existing.id,
            None => {
                let response = expect_success(
                    send(
                        self.request(Method::POST, "/v0/sandboxes", &[])?
                            .header("Idempotency-Key", format!("looma-create-{name}"))
                            .json(&json!({
                                "display_name": name,
                                "kits": [{"ref": kit}],
                                "bindings": {"credentials": [{"service": "openai", "secret_id": credential}]}
                            })),
                    )
                    .await?,
                )
                .await?;
                let location = operation_location(&response)?;
                let info: SandboxInfo = read_json(response).await?;
                if info.display_name.as_deref() != Some(name) {
                    return Err(protocol("created sandbox name mismatch"));
                }
                if let Some(location) = location {
                    self.wait_operation(&location, &sandbox_path(&info.id, "")?)
                        .await?;
                }
                info.id
            }
        };
        let deadline = Instant::now() + LIFECYCLE_TIMEOUT;
        loop {
            let info = self
                .inspect(&id)
                .await?
                .ok_or_else(|| retry("sandbox missing after creation"))?;
            if info.display_name.as_deref() != Some(name) {
                return Err(Fault::Block(
                    "sandbox name changed during reconciliation".into(),
                ));
            }
            match info.status.as_str() {
                "running" | "stopped" => return Ok(id),
                "creating" | "starting" | "stopping" => {
                    poll(deadline, "sandbox creation or recovery").await?
                }
                _ => {
                    return Err(Fault::Block(
                        "sandbox requires intervention before it can run".into(),
                    ));
                }
            }
        }
    }

    pub async fn start(&self, id: &str) -> Result<()> {
        self.set_running(id, true).await
    }

    pub async fn stop(&self, id: &str) -> Result<()> {
        self.set_running(id, false).await
    }

    async fn set_running(&self, id: &str, start: bool) -> Result<()> {
        let (verb, desired) = if start {
            ("start", "running")
        } else {
            ("stop", "stopped")
        };
        let resource = sandbox_path(id, "")?;
        let path = format!("{resource}/{verb}");
        let deadline = Instant::now() + LIFECYCLE_TIMEOUT;
        let mut requested = false;
        loop {
            let Some(info) = self.inspect(id).await? else {
                if start {
                    return Err(Fault::Block("cannot start a missing issue sandbox".into()));
                }
                return Ok(());
            };
            match info.status.as_str() {
                status if status == desired => return Ok(()),
                "creating" | "starting" | "stopping" => (),
                "running" | "stopped" if !requested => {
                    let response = expect_success(
                        send(self.request(Method::POST, &path, &[])?.json(&json!({}))).await?,
                    )
                    .await?;
                    if let Some(location) = operation_location(&response)? {
                        self.wait_operation(&location, &resource).await?;
                    }
                    requested = true;
                }
                "running" | "stopped" => (),
                _ => {
                    return Err(Fault::Block(format!(
                        "cannot {verb} issue sandbox in its current state"
                    )));
                }
            }
            poll(deadline, "sandbox lifecycle transition").await?;
        }
    }

    pub async fn delete(&self, id: &str) -> Result<()> {
        let resource = sandbox_path(id, "")?;
        let response = send(
            self.request(Method::DELETE, &resource, &[("force", "true")])?
                .header("Idempotency-Key", id),
        )
        .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(());
        }
        let response = expect_success(response).await?;
        if let Some(location) = operation_location(&response)? {
            self.wait_operation(&location, &resource).await?;
        }
        Ok(())
    }

    async fn wait_operation(&self, location: &str, resource: &str) -> Result<()> {
        let deadline = Instant::now() + LIFECYCLE_TIMEOUT;
        loop {
            let operation: Operation = self.json(Method::GET, location).await?;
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
        let response =
            expect_success(send(self.request(Method::POST, &path, &[])?.json(&request)).await?)
                .await?;
        let result: CommandOutput = read_json(response).await?;
        if result.incomplete {
            return Err(Fault::Block(
                "sandbox command output exceeded the runtime limit".into(),
            ));
        }
        Ok(Exec {
            exit_code: result.exit_code,
            stdout: decode(&result.stdout)?,
            stderr: decode(&result.stderr)?,
        })
    }

    pub async fn upload(&self, id: &str, path: &str, data: Vec<u8>) -> Result<()> {
        validate_file(path)?;
        let size = data.len();
        let target = sandbox_path(id, "/files/content")?;
        let response = expect_success(
            send(
                self.request(Method::PUT, &target, &[("path", path)])?
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .body(data),
            )
            .await?,
        )
        .await?;
        let receipt: Value = read_json(response).await?;
        if receipt["size_bytes"].as_u64() != Some(size as u64) {
            return Err(protocol("sandbox upload length mismatch"));
        }
        Ok(())
    }

    pub async fn download(&self, id: &str, path: &str, limit: usize) -> Result<Vec<u8>> {
        validate_file(path)?;
        let target = sandbox_path(id, "/files/content")?;
        let response =
            expect_success(send(self.request(Method::GET, &target, &[("path", path)])?).await?)
                .await?;
        bounded_body(response, limit).await
    }

    pub async fn find_process(&self, id: &str, tag: &str) -> Result<Option<Process>> {
        validate_segment(tag)?;
        let path = sandbox_path(id, "/processes")?;
        let filter = format!("tag={tag}");
        let mut result = None;
        let mut cursor = None;
        let mut seen = HashSet::new();
        loop {
            let query = list_query(&filter, cursor.as_deref());
            let response =
                expect_success(send(self.request(Method::GET, &path, &query)?).await?).await?;
            let page: ProcessPage = read_json(response).await?;
            for process in page.processes {
                if process.tag.as_deref() != Some(tag) || result.replace(process).is_some() {
                    return Err(Fault::Block("ambiguous sandbox process tag".into()));
                }
            }
            cursor = advance(page.next_page_cursor, &mut seen)?;
            if cursor.is_none() {
                return Ok(result);
            }
        }
    }

    pub async fn start_process(
        &self,
        id: &str,
        tag: &str,
        cmd: &[String],
        cwd: Option<&str>,
        env: &BTreeMap<String, String>,
    ) -> Result<Process> {
        if let Some(process) = self.find_process(id, tag).await? {
            return Ok(process);
        }
        let path = sandbox_path(id, "/processes")?;
        let request = StartProcess {
            command: Command {
                cmd,
                working_dir: cwd,
            },
            tag,
            label: "Looma Codex",
            env,
        };
        let response = expect_success(
            send(
                self.request(Method::POST, &path, &[])?
                    .header("Idempotency-Key", tag)
                    .json(&request),
            )
            .await?,
        )
        .await?;
        let process: Process = read_json(response).await?;
        if process.tag.as_deref() != Some(tag) {
            return Err(protocol("sandbox process tag mismatch"));
        }
        Ok(process)
    }

    pub async fn process(&self, id: &str, process: &str) -> Result<Option<Process>> {
        let path = process_path(id, process, "")?;
        let response = send(self.request(Method::GET, &path, &[])?).await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let item: Process = read_json(expect_success(response).await?).await?;
        if item.id != process {
            return Err(protocol("process identity mismatch"));
        }
        Ok(Some(item))
    }

    pub async fn output(&self, id: &str, process: &str, cursor: u64) -> Result<ProcessOutput> {
        let path = process_path(id, process, "/output")?;
        let response = send(self.request(
            Method::GET,
            &path,
            &[
                ("resume_from", &cursor.to_string()),
                ("max_bytes", OUTPUT_PAGE),
            ],
        )?)
        .await?;
        let page: OutputPage = read_json(expect_success(response).await?).await?;
        let next = parse_cursor(&page.next_resume_from)?;
        if next < cursor || (!page.chunks.is_empty() && next == cursor) {
            return Err(protocol("sandbox output cursor did not advance"));
        }
        if let Some(retention) = page.retention
            && parse_cursor(&retention.oldest_available_cursor)? > cursor
        {
            return Err(Fault::Block(
                "sandbox process output is no longer retained".into(),
            ));
        }
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        for chunk in page.chunks {
            let target = match chunk.stream.as_str() {
                "stdout" => &mut stdout,
                "stderr" => &mut stderr,
                _ => return Err(protocol("unexpected sandbox output stream")),
            };
            target.extend(decode(&chunk.data)?);
        }
        Ok(ProcessOutput {
            next,
            stdout,
            stderr,
            exit_code: page.exited.map(|exit| exit.exit_code),
        })
    }

    pub async fn cancel(&self, id: &str, process: &str) -> Result<()> {
        if self.process_finished(id, process).await? {
            return Ok(());
        }
        let path = process_path(id, process, "/signal")?;
        for signal in ["term", "kill"] {
            let response = send(
                self.request(Method::POST, &path, &[])?
                    .json(&json!({"signal": signal})),
            )
            .await?;
            // The process may have exited between inspect and signal.
            if !response.status().is_success() && self.process_finished(id, process).await? {
                return Ok(());
            }
            expect_success(response).await?;
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if self.process_finished(id, process).await? {
                    return Ok(());
                }
                sleep(Duration::from_millis(100)).await;
            }
        }
        Err(retry("sandbox process survived cancellation"))
    }

    async fn process_finished(&self, id: &str, process: &str) -> Result<bool> {
        match self
            .process(id, process)
            .await?
            .as_ref()
            .map(|p| p.status.as_str())
        {
            None | Some("exited") => Ok(true),
            Some("running") => Ok(false),
            _ => Err(protocol("unknown sandbox process status")),
        }
    }

    fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<RequestBuilder> {
        let mut url = Url::parse(&format!("http://localhost{path}"))
            .map_err(|_| protocol("invalid API URL"))?;
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        Ok(self.http.request(method, url))
    }

    async fn json<T: DeserializeOwned>(&self, method: Method, path: &str) -> Result<T> {
        read_json(expect_success(send(self.request(method, path, &[])?).await?).await?).await
    }
}

#[derive(serde::Serialize)]
struct Command<'a> {
    cmd: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    working_dir: Option<&'a str>,
}

#[derive(serde::Serialize)]
struct StartProcess<'a> {
    #[serde(flatten)]
    command: Command<'a>,
    tag: &'a str,
    label: &'static str,
    env: &'a BTreeMap<String, String>,
}

fn validate_file(path: &str) -> Result<()> {
    if path.is_empty()
        || !path.starts_with('/')
        || path.len() > 4096
        || path.contains('\0')
        || path.split('/').any(|part| matches!(part, "." | ".."))
    {
        return Err(Fault::Block("invalid sandbox file path".into()));
    }
    Ok(())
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

fn process_path(id: &str, process: &str, suffix: &str) -> Result<String> {
    validate_segment(process)?;
    sandbox_path(id, &format!("/processes/{process}{suffix}"))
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
    let id = location
        .strip_prefix("/v0/operations/")
        .ok_or_else(|| protocol("invalid operation Location"))?;
    if id.is_empty()
        || id.len() > 512
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.:@".contains(&c))
        || !id.as_bytes()[0].is_ascii_alphabetic()
    {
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

fn advance(next: Option<String>, seen: &mut HashSet<String>) -> Result<Option<String>> {
    if let Some(next) = &next
        && (next.is_empty() || next.len() > 4096 || seen.len() >= 100 || !seen.insert(next.clone()))
    {
        return Err(protocol("invalid or excessive pagination"));
    }
    Ok(next)
}

fn parse_cursor(cursor: &str) -> Result<u64> {
    cursor
        .parse()
        .map_err(|_| protocol("invalid process output cursor"))
}

fn decode(data: &str) -> Result<Vec<u8>> {
    STANDARD
        .decode(data)
        .map_err(|_| protocol("invalid base64 process output"))
}

async fn send(request: RequestBuilder) -> Result<Response> {
    request.send().await.map_err(transport)
}

async fn expect_success(response: Response) -> Result<Response> {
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
    let body = bounded_body(response, 16 * 1024).await.unwrap_or_default();
    let error: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let reason = error["error"]["details"]["reason"]
        .as_str()
        .unwrap_or_default();
    let message = format!("Sandboxes API returned HTTP {status}");
    match (status, reason) {
        (StatusCode::CONFLICT, "POLICY_NOT_INITIALIZED") => Err(Fault::Block(
            "Sandboxes network policy is uninitialised. Run sbx policy init balanced on the host daemon".into(),
        )),
        (_, "BINDING_APPROVAL_REQUIRED") => Err(Fault::Block(
            "Sandboxes OpenAI credential binding requires host approval".into(),
        )),
        (StatusCode::TOO_MANY_REQUESTS, _) => Err(Fault::RateLimited(after)),
        (StatusCode::CONFLICT | StatusCode::PRECONDITION_FAILED | StatusCode::REQUEST_TIMEOUT, _) => {
            Err(Fault::Retry(message, after))
        }
        _ if status.is_server_error() => Err(Fault::Retry(message, after)),
        _ => Err(Fault::Block(message)),
    }
}

async fn bounded_body(mut response: Response, limit: usize) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|size| size > limit as u64)
    {
        return Err(protocol("response exceeded its size limit"));
    }
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport)? {
        if chunk.len() > limit.saturating_sub(data.len()) {
            return Err(protocol("response exceeded its size limit"));
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

async fn read_json<T: DeserializeOwned>(response: Response) -> Result<T> {
    let bytes = bounded_body(response, JSON_LIMIT).await?;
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
