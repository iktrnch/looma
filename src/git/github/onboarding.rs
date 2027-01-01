use super::*;

pub(crate) fn permissions() -> Value {
    json!({"contents":"write","pull_requests":"write","issues":"write","checks":"read","statuses":"read"})
}

pub(crate) const EVENTS: [&str; 7] = [
    "issue_comment",
    "pull_request",
    "pull_request_review",
    "pull_request_review_comment",
    "check_run",
    "check_suite",
    "status",
];

#[derive(Serialize, Deserialize)]
pub(crate) struct Repository {
    pub full_name: String,
    pub default_branch: String,
    #[serde(default)]
    pub installation_id: u64,
}
#[derive(Deserialize)]
struct Repositories {
    repositories: Vec<Repository>,
}

fn permitted(actual: &Value) -> bool {
    permissions()
        .as_object()
        .unwrap()
        .iter()
        .all(|(key, need)| actual[key] == *need || actual[key] == "write")
}

pub(crate) async fn discover(id: u64, key: &[u8], uri: &str) -> Result<(String, Vec<Repository>)> {
    let gh = Github::app(id, key, &[], uri)?;
    let info: Value = gh.response(gh.app.get("/app", None::<&()>)).await?;
    let slug = info["slug"]
        .as_str()
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .ok_or_else(malformed)?;
    if info["id"] != id
        || !permitted(&info["permissions"])
        || !EVENTS.iter().all(|name| {
            info["events"]
                .as_array()
                .is_some_and(|v| v.iter().any(|e| e == name))
        })
    {
        return Err(Fault::Block(
            "Check the GitHub App permissions and subscribed events".into(),
        ));
    }
    let mut repos = Vec::new();
    for page in 1.. {
        let installs: Vec<Value> = gh
            .response(gh.app.get(
                format!("/app/installations?per_page=100&page={page}"),
                None::<&()>,
            ))
            .await?;
        for install in &installs {
            if !install["suspended_at"].is_null() || !permitted(&install["permissions"]) {
                continue;
            }
            let installation_id = install["id"].as_u64().ok_or_else(malformed)?;
            let client = gh
                .app
                .installation(InstallationId(installation_id))
                .map_err(|_| malformed())?;
            for n in 1.. {
                let mut data: Repositories = gh
                    .response(client.get(
                        format!("/installation/repositories?per_page=100&page={n}"),
                        None::<&()>,
                    ))
                    .await?;
                let last = data.repositories.len() < 100;
                for repo in &mut data.repositories {
                    repo.installation_id = installation_id
                }
                repos.extend(data.repositories);
                if last {
                    break;
                }
            }
        }
        if installs.len() < 100 {
            break;
        }
    }
    Ok((slug.to_owned(), repos))
}

pub(crate) async fn webhook(id: u64, key: &[u8], uri: &str, expected: &str) -> Result<()> {
    let gh = Github::app(id, key, &[], uri)?;
    let config: Value = gh
        .response(gh.app.get("/app/hook/config", None::<&()>))
        .await?;
    if config["url"] != expected
        || config["content_type"] != "json"
        || config["insecure_ssl"] != "0"
    {
        return Err(Fault::Block(
            "Correct the GitHub webhook URL, JSON encoding and TLS verification.".into(),
        ));
    }
    Ok(())
}

pub(crate) async fn checks(id: u64, key: &[u8], repo: &Repository) -> Result<Vec<String>> {
    let gh = Github::app(id, key, &[], "https://api.github.com")?;
    let client = gh
        .app
        .installation(InstallationId(repo.installation_id))
        .map_err(|_| malformed())?;
    let mut url = reqwest::Url::parse("https://api.github.com/").unwrap();
    url.path_segments_mut().unwrap().push(&repo.default_branch);
    let branch = url.path().trim_start_matches('/');
    let prefix = format!("/repos/{}/commits/{branch}", repo.full_name);
    let mut names = std::collections::BTreeSet::new();
    for (suffix, field) in [("check-runs", "name"), ("statuses", "context")] {
        let data: Value = gh
            .response(client.get(format!("{prefix}/{suffix}?per_page=100"), None::<&()>))
            .await?;
        let entries = if field == "name" {
            &data["check_runs"]
        } else {
            &data
        };
        for item in entries.as_array().ok_or_else(malformed)? {
            if let Some(name) = item[field].as_str() {
                names.insert(name.to_owned());
            }
        }
    }
    Ok(names.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
    #[tokio::test]
    async fn webhook_configuration_requires_expected_url_and_secure_json() {
        let server = MockServer::start().await;
        for (priority, url, encoding, tls) in [
            (1, "https://wrong.example", "json", "0"),
            (2, "https://hooks.example/webhooks/github", "form", "0"),
            (3, "https://hooks.example/webhooks/github", "json", "1"),
            (4, "https://hooks.example/webhooks/github", "json", "0"),
        ] {
            Mock::given(path("/app/hook/config"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(
                        json!({"url":url,"content_type":encoding,"insecure_ssl":tls}),
                    ),
                )
                .with_priority(priority)
                .up_to_n_times(1)
                .expect(1)
                .mount(&server)
                .await;
        }
        for passed in [false, false, false, true] {
            assert_eq!(
                webhook(
                    1,
                    include_bytes!("../../../tests/fixtures/github-app-test.pem"),
                    &server.uri(),
                    "https://hooks.example/webhooks/github"
                )
                .await
                .is_ok(),
                passed
            );
        }
    }

    #[tokio::test]
    async fn discovers_granted_installations_and_branches() {
        let server = MockServer::start().await;
        for (route, data) in [
            (
                "/app",
                json!({"id":1,"slug":"looma","permissions":permissions(),"events":EVENTS}),
            ),
            (
                "/app/installations",
                json!([{"id":2,"permissions":permissions()},{"id":3,"permissions":{}}]),
            ),
            (
                "/app/installations/2/access_tokens",
                json!({"token":"fixture","expires_at":"2099-01-01T00:00:00Z","permissions":{}}),
            ),
            (
                "/installation/repositories",
                json!({"repositories":[{"full_name":"owner/repo","default_branch":"trunk"}]}),
            ),
        ] {
            Mock::given(path(route))
                .respond_with(ResponseTemplate::new(200).set_body_json(data))
                .expect(1)
                .mount(&server)
                .await;
        }
        let (_, repos) = discover(
            1,
            include_bytes!("../../../tests/fixtures/github-app-test.pem"),
            &server.uri(),
        )
        .await
        .unwrap();
        assert_eq!(repos.len(), 1);
        assert_eq!(repos[0].installation_id, 2);
        assert_eq!(repos[0].default_branch, "trunk");
    }
    #[tokio::test]
    async fn missing_write_grant_rejects_discovery() {
        let server = MockServer::start().await;
        let mut grants = permissions();
        grants["contents"] = json!("read");
        Mock::given(path("/app"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    json!({"id":1,"slug":"looma","permissions":grants,"events":EVENTS}),
                ),
            )
            .expect(1)
            .mount(&server)
            .await;
        assert!(matches!(
            discover(
                1,
                include_bytes!("../../../tests/fixtures/github-app-test.pem"),
                &server.uri()
            )
            .await,
            Err(Fault::Block(_))
        ));
    }
}
