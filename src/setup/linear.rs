use super::*;
use crate::linear::{LinearClient, NamedResource, WorkflowState};

pub(super) fn manifest(base: &str) -> String {
    let data = json!({
        "schemaVersion":"1.0.0","distribution":"private",
        "developer":{"name":"Looma"},
        "oauth":{"client_name":"Looma","client_uri":"https://github.com/iktrnch/looma","grant_types":["authorization_code","client_credentials"],"redirect_uris":["http://127.0.0.1:5662/linear/callback"]},
        "webhook":{"enabled":true,"url":format!("{base}/webhooks/linear"),"resourceTypes":["Issue","Comment","AgentSessionEvent"]}
    });
    let mut url = reqwest::Url::parse("https://linear.app/settings/api/applications/new").unwrap();
    url.query_pairs_mut()
        .append_pair("manifest", &data.to_string());
    url.into()
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Credentials {
    pub client_id: String,
    pub client_secret: String,
    pub webhook_secret: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Team {
    #[serde(flatten)]
    pub team: NamedResource,
    pub projects: Vec<NamedResource>,
    pub states: Vec<WorkflowState>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Connection {
    pub base: String,
    pub credentials: Credentials,
    pub actor: String,
    pub workspace: String,
    pub teams: Vec<Team>,
}

async fn discover(client: &LinearClient) -> Result<Vec<Team>, ApiError> {
    let access = |_| {
        invalid(
            "Cannot read Linear teams, projects or states. Grant the app team access and retry.",
        )
    };
    let mut result = vec![];
    for team in client.teams().await.map_err(access)? {
        result.push(Team {
            projects: client.projects(&team.id).await.map_err(access)?,
            states: client.workflow_states(&team.id).await.map_err(access)?,
            team,
        });
    }
    if result.is_empty() {
        return Err(invalid(
            "No teams found. Grant Looma access to a team in this workspace.",
        ));
    }
    Ok(result)
}

pub(super) async fn connect(
    State(setup): State<Installation>,
    Json(credentials): Json<Credentials>,
) -> ApiResult {
    let base = setup.base()?;
    if [
        &credentials.client_id,
        &credentials.client_secret,
        &credentials.webhook_secret,
    ]
    .iter()
    .any(|s| s.trim().is_empty() || s.starts_with("lin_api_"))
    {
        return Err(invalid(
            "Enter all three app values. Personal Linear tokens are unsupported.",
        ));
    }
    let client=LinearClient::new(credentials.client_id.clone(),credentials.client_secret.clone()).await.map_err(|_|invalid("Cannot authenticate Linear. Check the client ID and secret, enable client credentials and allow read, write, app:assignable and app:mentionable."))?;
    let app = Connection {
        base,
        credentials,
        actor: client.identity().user_id.clone(),
        workspace: client.identity().organization_id.clone(),
        teams: discover(&client).await?,
    };
    setup
        .save("linear.json", &app)
        .map_err(|_| storage_error())?;
    Ok(Json(json!(app.teams)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_app_subscribes_to_all_three_events() {
        let url = reqwest::Url::parse(&manifest("https://hooks.example.com")).unwrap();
        let (key, value) = url.query_pairs().next().unwrap();
        assert_eq!(key, "manifest");
        let data: Value = serde_json::from_str(&value).unwrap();
        assert_eq!(
            data["oauth"]["redirect_uris"],
            json!(["http://127.0.0.1:5662/linear/callback"])
        );
        let fixture: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/linear-manifest.json"))
                .unwrap();
        assert_eq!(data, fixture);
        assert_eq!(data["distribution"], "private");
        assert_eq!(
            data["oauth"]["grant_types"],
            json!(["authorization_code", "client_credentials"])
        );
        assert_eq!(
            data["webhook"],
            json!({"enabled":true,"url":"https://hooks.example.com/webhooks/linear","resourceTypes":["Issue","Comment","AgentSessionEvent"]})
        );
    }
    #[tokio::test]
    async fn refuses_personal_tokens_without_saving() {
        let tmp = tempfile::tempdir().unwrap();
        let setup = Installation::open(tmp.path().join("private")).unwrap();
        setup
            .write("webhook-origin", b"https://example.com")
            .unwrap();
        assert!(
            connect(
                State(setup.clone()),
                Json(Credentials {
                    client_id: "client".into(),
                    client_secret: "lin_api_fixture".into(),
                    webhook_secret: "fixture".into()
                })
            )
            .await
            .is_err()
        );
        assert!(!setup.directory.join("linear.json").exists());
    }
}
