use super::*;
use crate::git::onboarding::{self, Repository};
use std::time::Duration;

const API: &str = "https://api.github.com";
const PENDING: &str = "github-pending.json";
const SAVED: &str = "github.json";

#[derive(Deserialize, Serialize)]
struct Pending {
    state: String,
    base: String,
    expires: i64,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Credentials {
    pub id: u64,
    pub pem: String,
    pub webhook_secret: String,
}
#[derive(Deserialize, Serialize)]
pub(super) struct Connection {
    pub base: String,
    pub credentials: Credentials,
    slug: String,
    pub repositories: Vec<Repository>,
}

impl Connection {
    pub fn summary(&self) -> Value {
        json!({"install":format!("https://github.com/apps/{}/installations/new",self.slug),"repositories":self.repositories})
    }
}
fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

pub(super) async fn manifest(
    State(setup): State<Installation>,
    Json(input): Json<Value>,
) -> ApiResult {
    let base = setup.base()?;
    if setup
        .read::<Connection>(SAVED)
        .map_err(|_| storage_error())?
        .is_some()
    {
        return Err(invalid(
            "A GitHub App is already saved. Refresh its installations or connect an existing app.",
        ));
    }
    let owner = input["organization"].as_str().unwrap_or("").trim();
    let prefix = if owner.is_empty() {
        String::new()
    } else if owner.len() <= 39
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        format!("/organizations/{owner}")
    } else {
        return Err(invalid(
            "Enter the organization login or leave it empty for personal ownership.",
        ));
    };
    let state = uuid::Uuid::new_v4().simple().to_string();
    let data = json!({
      "name":format!("Looma-{}",&uuid::Uuid::new_v4().simple().to_string()[..10]),
      "url":"https://github.com/iktrnch/looma","public":false,
      "redirect_url":"http://127.0.0.1:5662/github/callback",
      "hook_attributes":{"url":format!("{base}/webhooks/github"),"active":true},
      "default_permissions":onboarding::permissions(),"default_events":onboarding::EVENTS
    });
    let action = format!("https://github.com{prefix}/settings/apps/new?state={state}");
    setup
        .save(
            PENDING,
            &Pending {
                state,
                base,
                expires: now() + 600,
            },
        )
        .map_err(|_| storage_error())?;
    Ok(Json(json!({"action":action,"manifest":data.to_string()})))
}

#[derive(Deserialize)]
struct Created {
    #[serde(flatten)]
    credentials: Credentials,
    slug: String,
}

async fn exchange(
    setup: &Installation,
    state: &str,
    code: &str,
    api: &str,
) -> Result<(), ApiError> {
    let denied = || invalid("Invalid or expired GitHub callback. Return to private setup.");
    let pending = setup
        .read::<Pending>(PENDING)
        .map_err(|_| storage_error())?
        .ok_or_else(denied)?;
    if !bool::from(pending.state.as_bytes().ct_eq(state.as_bytes()))
        || pending.expires <= now()
        || pending.base != setup.base()?
        || code.is_empty()
        || code.len() > 256
        || !code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        return Err(denied());
    }
    fs::remove_file(setup.directory.join(PENDING)).map_err(|_| storage_error())?;
    let failed = |_: reqwest::Error| {
        invalid(
            "GitHub registration exchange failed. Check the app in GitHub settings and use the existing app option.",
        )
    };
    let app: Created = reqwest::Client::builder()
        .user_agent("Looma")
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(failed)?
        .post(format!("{api}/app-manifests/{code}/conversions"))
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(failed)?
        .json()
        .await
        .map_err(failed)?;
    if app.credentials.id == 0
        || app.credentials.pem.trim().is_empty()
        || app.credentials.webhook_secret.trim().is_empty()
    {
        return Err(denied());
    }
    setup
        .save(
            SAVED,
            &Connection {
                base: pending.base,
                credentials: app.credentials,
                slug: app.slug,
                repositories: vec![],
            },
        )
        .map_err(|_| storage_error())
}

pub(super) async fn callback(
    State(setup): State<Installation>,
    uri: axum::http::Uri,
) -> Result<&'static str, ApiError> {
    let mut state = String::new();
    let mut code = String::new();
    for (k, v) in reqwest::Url::parse(&format!("http://127.0.0.1{uri}"))
        .map_err(|_| invalid("Invalid callback."))?
        .query_pairs()
    {
        match k.as_ref() {
            "state" => state = v.into_owned(),
            "code" => code = v.into_owned(),
            _ => {}
        }
    }
    exchange(&setup, &state, &code, API).await?;
    Ok("GitHub App saved. Close this tab and select Refresh installations in Looma.")
}

pub(super) async fn connect(
    State(setup): State<Installation>,
    Json(input): Json<Option<Credentials>>,
) -> ApiResult {
    let base = setup.base()?;
    let credentials=match input{
        Some(c)=>c,
        None=>setup.read::<Connection>(SAVED).map_err(|_|storage_error())?.filter(|c|c.base==base).ok_or_else(||invalid("Finish registration first or reconnect the existing app after updating its webhook."))?.credentials
    };
    if credentials.webhook_secret.trim().is_empty() {
        return Err(invalid("Enter your app webhook secret."));
    }
    let (slug,repositories)=onboarding::discover(credentials.id,credentials.pem.as_bytes(),API).await.map_err(|_|invalid("Check the App ID and PEM key, app events, repository permissions and network. Then retry."))?;
    let app = Connection {
        base,
        credentials,
        slug,
        repositories,
    };
    if present(&setup.directory.join(PENDING)).map_err(|_| storage_error())? {
        fs::remove_file(setup.directory.join(PENDING)).map_err(|_| storage_error())?
    }
    setup.save(SAVED, &app).map_err(|_| storage_error())?;
    Ok(Json(app.summary()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };
    #[tokio::test]
    async fn registration_requires_fresh_single_use_state_and_keeps_credentials_private() {
        let tmp = tempfile::tempdir().unwrap();
        let s = Installation::open(tmp.path().join("private")).unwrap();
        s.write("webhook-origin", b"https://example.com").unwrap();
        let Json(response) = manifest(State(s.clone()), Json(json!({"organization":"org"})))
            .await
            .unwrap();
        assert!(
            response["action"]
                .as_str()
                .unwrap()
                .starts_with("https://github.com/organizations/org/settings/apps/new?state=")
        );
        let data: Value = serde_json::from_str(response["manifest"].as_str().unwrap()).unwrap();
        assert_eq!(data["public"], false);
        assert_eq!(
            data["hook_attributes"]["url"],
            "https://example.com/webhooks/github"
        );
        assert_eq!(
            data["redirect_url"],
            "http://127.0.0.1:5662/github/callback"
        );
        assert_eq!(data["default_permissions"]["contents"], "write");
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/app-manifests/example/conversions"))
            .respond_with(ResponseTemplate::new(201).set_body_json(
                json!({"id":12,"slug":"looma","pem":"fixture","webhook_secret":"fixture"}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        let mut pending = s.read::<Pending>(PENDING).unwrap().unwrap();
        assert!(
            exchange(&s, "wrong", "example", &server.uri())
                .await
                .is_err()
        );
        pending.expires = now() - 1;
        s.save(PENDING, &pending).unwrap();
        assert!(
            exchange(&s, &pending.state, "example", &server.uri())
                .await
                .is_err()
        );
        pending.expires = now() + 60;
        s.save(PENDING, &pending).unwrap();
        exchange(&s, &pending.state, "example", &server.uri())
            .await
            .unwrap();
        assert!(
            exchange(&s, &pending.state, "example", &server.uri())
                .await
                .is_err()
        );
        let app = s.read::<Connection>(SAVED).unwrap().unwrap();
        assert_eq!(app.credentials.id, 12);
        assert!(!app.summary().to_string().contains("fixture"));
        assert_eq!(
            s.directory.join(SAVED).metadata().unwrap().mode() & 0o777,
            0o600
        );
    }
}
