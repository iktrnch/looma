//! A loopback Unix peer for the sandbox API. The checkout is a temp directory.
use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use looma::{
    agent::sandbox::{CHECKOUT, KIT},
    config::hash,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{process::Command, task::JoinHandle};

const WORKSPACE: &str = "/home/agent/workspace/";
const BUNDLE: &str = ".looma-base.bundle";
const PACK: &str = ".looma-candidate.pack";

pub struct Daemon {
    pub data: Arc<Mutex<Data>>,
    pub socket: PathBuf,
    task: JoinHandle<()>,
}

#[derive(Debug, Default)]
pub struct Data {
    pub created: Vec<String>,
    pub workers: BTreeMap<String, Value>,
    pub events: Vec<String>,
    pub errors: Vec<String>,
}

impl Daemon {
    pub fn start(root: &Path) -> Self {
        let socket = root.join("sbx.sock");
        let data = Arc::new(Mutex::new(Data::default()));
        let router = Router::new()
            .fallback(http)
            .with_state((root.join("sandboxes"), data.clone()));
        let task = crate::sandbox_http::serve(&socket, router);
        Self { data, socket, task }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn http(
    State((root, data)): State<(PathBuf, Arc<Mutex<Data>>)>,
    method: Method,
    uri: Uri,
    bytes: Bytes,
) -> Response {
    let segments = uri.path().split('/').skip(1).collect::<Vec<_>>();
    let value = super::json_response;
    let missing = || StatusCode::NOT_FOUND.into_response();
    match (method.as_str(), segments.as_slice()) {
        ("GET", ["v0", "features"]) => value(json!({"actions":{
            "sandbox.create":{"served":true},"file.get_content":{"served":true},"file.replace_content":{"served":true}
        }})),
        ("GET", ["v0", "secrets"]) => value(
            json!({"secrets":[{"id":"sec_test","display_name":"openai","type":"token","service_type":"openai"}]}),
        ),
        ("GET", ["v0", "secrets", "sec_test"]) => {
            value(json!({"id":"sec_test","type":"token","service_type":"openai"}))
        }
        ("GET", ["v0", "sandboxes"]) => {
            let url = reqwest::Url::parse(&format!("http://localhost{uri}")).unwrap();
            let filter = url
                .query_pairs()
                .find(|(k, _)| k == "filter")
                .map(|(_, value)| value.into_owned());
            let filter = filter
                .as_deref()
                .and_then(|q| q.strip_prefix("display_name="));
            let data = data.lock().unwrap();
            value(
                json!({"sandboxes":data.workers.values().filter(|w| filter.is_none_or(|name| w["display_name"]==name)).collect::<Vec<_>>() }),
            )
        }
        ("POST", ["v0", "sandboxes"]) => {
            let request: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(request["kits"], json!([{"ref":KIT}]));
            assert_eq!(
                request["bindings"]["credentials"],
                json!([{"service":"openai","secret_id":"sec_test"}])
            );
            let name = request["display_name"].as_str().unwrap();
            assert!(name.starts_with("looma-") && name[6..].bytes().all(|b| b.is_ascii_hexdigit()));
            let mut data = data.lock().unwrap();
            let id = format!("sandbox-{}", data.created.len() + 1);
            let info = json!({"id":id,"display_name":name,"status":"stopped"});
            std::fs::create_dir_all(root.join(name).join("workspace")).unwrap();
            data.created.push(id.clone());
            data.workers.insert(id, info.clone());
            value(info)
        }
        ("GET", ["v0", "sandboxes", id]) => data
            .lock()
            .unwrap()
            .workers
            .get(*id)
            .cloned()
            .map_or_else(missing, value),
        ("POST", ["v0", "sandboxes", id, action @ ("start" | "stop")]) => {
            let mut data = data.lock().unwrap();
            let Some(worker) = data.workers.get_mut(*id) else {
                return missing();
            };
            worker["status"] = json!(if *action == "start" {
                "running"
            } else {
                "stopped"
            });
            data.events.push(format!("{action} {id}"));
            StatusCode::NO_CONTENT.into_response()
        }
        ("DELETE", ["v0", "sandboxes", id]) => {
            let mut data = data.lock().unwrap();
            let Some(worker) = data.workers.remove(*id) else {
                return missing();
            };
            std::fs::remove_dir_all(
                root.join(worker["display_name"].as_str().unwrap())
                    .join("workspace"),
            )
            .unwrap();
            data.events.push(format!("deleted {id}"));
            StatusCode::NO_CONTENT.into_response()
        }
        (
            verb @ ("PUT" | "GET" | "POST"),
            ["v0", "sandboxes", id, operation @ ("exec" | "files"), ..],
        ) => {
            let workspace = {
                let data = data.lock().unwrap();
                let Some(worker) = data.workers.get(*id).filter(|w| w["status"] == "running")
                else {
                    return missing();
                };
                root.join(worker["display_name"].as_str().unwrap())
                    .join("workspace")
            };
            if *operation == "exec" && verb == "POST" {
                return match execute(&workspace, &bytes).await {
                    Ok(v) => value(v),
                    Err(error) => {
                        data.lock().unwrap().errors.push(error);
                        StatusCode::BAD_REQUEST.into_response()
                    }
                };
            }
            assert_eq!(segments.last(), Some(&"content"));
            let path = crate::sandbox_http::transfer_path(&uri);
            match (verb, path.strip_prefix(WORKSPACE)) {
                ("PUT", Some(BUNDLE)) => {
                    tokio::fs::write(workspace.join(BUNDLE), &bytes)
                        .await
                        .unwrap();
                    value(json!({"size_bytes":bytes.len()}))
                }
                ("GET", Some(PACK)) => tokio::fs::read(workspace.join(PACK))
                    .await
                    .unwrap()
                    .into_response(),
                _ => {
                    data.lock()
                        .unwrap()
                        .errors
                        .push(format!("unhandled transfer {verb} {uri}"));
                    StatusCode::BAD_REQUEST.into_response()
                }
            }
        }
        _ => {
            data.lock()
                .unwrap()
                .errors
                .push(format!("unhandled sandbox {method} {uri}"));
            missing()
        }
    }
}

// Run only the five existing guest Git scripts, with sandbox paths translated.
async fn execute(workspace: &Path, body: &[u8]) -> Result<Value, String> {
    const ALLOWED: [(&str, &str); 5] = [
        (
            "c7be97483bfa2cbb7d79c8e9624d6bb2384692de2d4c2dd9300f13a519c092c3",
            "read base",
        ),
        (
            "7e3d363caec22eed7c94b2f147d6de32c45b96b1997feede72a6e951428b8299",
            "prepare checkout",
        ),
        (
            "db70dc877df1c72674660f4eafe4b38e6833600ad31ab9a955e3a6e0c7959390",
            "capture candidate",
        ),
        (
            "c371bd8a9f4255eef732688dd13475dd866ddea0d29bc53207825cc309e487e1",
            "export pack",
        ),
        (
            "353bd56518fecf1a964df61bed6c9e63eca4a9dd43081ab740ad2a34742a44f2",
            "synchronize checkout",
        ),
    ];
    let request: Value = serde_json::from_slice(body).unwrap();
    let args = request["cmd"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect::<Vec<_>>();
    let ["sh", "-eu", "-c", script, "looma", args @ ..] = args.as_slice() else {
        return Err(format!("unrecognized guest command {request}"));
    };
    let digest = hash(script);
    let (_, operation) = ALLOWED
        .iter()
        .find(|(sha, _)| *sha == digest)
        .ok_or_else(|| format!("unrecognized guest script {digest}"))?;
    let cwd = match request["working_dir"].as_str() {
        None => workspace.to_owned(),
        Some(CHECKOUT) => workspace.join("checkout"),
        Some(path) => return Err(format!("unrecognized guest directory {path}")),
    };
    let mut cmd = Command::new("/bin/sh");
    cmd.current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CEILING_DIRECTORIES", workspace.parent().unwrap())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "file")
        .kill_on_drop(true)
        .args(["-eu", "-c", script, "looma"]);
    for arg in args {
        if let Some(path) = arg.strip_prefix(WORKSPACE) {
            if !matches!(path, "checkout" | BUNDLE | PACK) {
                return Err(format!("unrecognized guest path {arg}"));
            }
            cmd.arg(workspace.join(path));
        } else if arg.starts_with("looma/")
            && arg[6..]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
            || matches!(
                *arg,
                "commit" | "verify" | "Looma" | "looma@localhost" | "refs/heads/looma-pr"
            )
            || (arg.len() == 40 && arg.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            cmd.arg(arg);
        } else {
            return Err(format!("unrecognized guest argument {arg}"));
        }
    }
    let output = tokio::time::timeout(Duration::from_secs(8), cmd.output())
        .await
        .map_err(|_| format!("{operation} timed out"))?
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "{operation}: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(
        json!({"exit_code":0,"stdout":STANDARD.encode(output.stdout),"stderr":STANDARD.encode(output.stderr),"incomplete":false}),
    )
}
