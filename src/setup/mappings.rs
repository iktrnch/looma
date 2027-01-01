use super::*;
use crate::config::{Config, GithubConfig, LinearConfig, Repo, hash};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Mapping {
    team: String,
    project: String,
    repository: String,
    checks: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    states: Option<crate::config::States>,
}

fn github(setup: &Installation) -> Result<github::Connection, ApiError> {
    let base = setup.base()?;
    setup
        .read::<github::Connection>("github.json")
        .map_err(|_| storage_error())?
        .filter(|app| app.base == base)
        .ok_or_else(|| invalid("Reconnect GitHub for this webhook endpoint."))
}

pub(super) async fn checks(
    State(setup): State<Installation>,
    Json(name): Json<String>,
) -> ApiResult {
    let gh = github(&setup)?;
    let repo = gh
        .repositories
        .iter()
        .find(|r| r.full_name == name)
        .ok_or_else(|| invalid("Select an accessible repository."))?;
    let names=crate::git::onboarding::checks(gh.credentials.id,gh.credentials.pem.as_bytes(),repo).await.map_err(|_|invalid("Cannot read checks on the default branch. Enter names manually or continue without CI."))?;
    Ok(Json(json!(names)))
}

#[derive(Serialize)]
struct Settings {
    linear: LinearConfig,
    github: GithubConfig,
    repositories: Vec<Repo>,
}

pub(super) struct Draft {
    pub base: String,
    pub settings: String,
    pub key: String,
    pub actor: String,
    pub workspace: String,
}

pub(super) fn resolve(setup: &Installation, rows: &[Mapping]) -> Result<Draft, ApiError> {
    let gh = github(setup)?;
    let app = setup
        .read::<linear::Connection>("linear.json")
        .map_err(|_| storage_error())?
        .filter(|app| app.base == gh.base)
        .ok_or_else(|| invalid("Reconnect Linear for this webhook endpoint."))?;
    let mut repositories = vec![];
    let mut config = LinearConfig {
        client_id: app.credentials.client_id,
        client_secret: app.credentials.client_secret,
        webhook_secret: app.credentials.webhook_secret,
        ..Default::default()
    };
    for row in rows {
        let team = app
            .teams
            .iter()
            .find(|t| t.team.id == row.team)
            .ok_or_else(|| invalid("Select an accessible Linear team."))?;
        if !row.project.is_empty() && !team.projects.iter().any(|p| p.id == row.project) {
            return Err(invalid("Select a project belonging to the selected team."));
        }
        if let Some(states) = &row.states
            && let Some(previous) = config.team_states.insert(row.team.clone(), states.clone())
            && previous != *states
        {
            return Err(invalid(
                "Use the same workflow mapping for every row in a team.",
            ));
        }
        config
            .validate_team(&row.team, &team.states)
            .map_err(|e| invalid(&e.to_string()))?;
        let mut candidates = gh
            .repositories
            .iter()
            .filter(|r| r.full_name == row.repository);
        let remote = candidates
            .next()
            .ok_or_else(|| invalid("Refresh GitHub and select an accessible repository."))?;
        if candidates.next().is_some() {
            return Err(invalid(
                "Ambiguous GitHub installation. Refresh GitHub access.",
            ));
        }
        let scope = hash(format!("{}:{}:{}", row.team, row.project, remote.full_name));
        repositories.push(Repo {
            key: format!("repo-{}", &scope[..16]),
            linear_team_id: row.team.clone(),
            linear_project_id: row.project.clone(),
            github_repo: remote.full_name.clone(),
            base_branch: remote.default_branch.clone(),
            installation_id: remote.installation_id,
            required_checks: row.checks.clone(),
            clone_url: String::new(),
            mixins: vec![],
        });
    }
    let settings = toml::to_string(&Settings {
        linear: config,
        github: GithubConfig {
            app_id: gh.credentials.id,
            webhook_secret: gh.credentials.webhook_secret,
            private_key: setup.directory.join("github-app.pem"),
        },
        repositories,
    })
    .map_err(|_| storage_error())?;
    Config::parse(&settings).map_err(|e| {
        invalid(&format!(
            "{e}. Use one default per team and one override per project."
        ))
    })?;
    Ok(Draft {
        base: gh.base,
        settings,
        key: gh.credentials.pem,
        actor: app.actor,
        workspace: app.workspace,
    })
}

pub(super) async fn save(
    State(setup): State<Installation>,
    Json(rows): Json<Vec<Mapping>>,
) -> ApiResult {
    let draft = resolve(&setup, &rows)?;
    setup
        .stage(&draft.settings, draft.key.as_bytes())
        .map_err(|_| storage_error())?;
    setup
        .save("mappings.json", &rows)
        .map_err(|_| storage_error())?;
    Ok(Json(json!(rows)))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(crate) fn fixture(root: &Path) -> Installation {
        let s = Installation::open(root.join("private")).unwrap();
        let base = "https://hooks.example.com";
        s.write("webhook-origin", base.as_bytes()).unwrap();
        let states: Vec<_> = [
            "Todo",
            "In Progress",
            "In Review",
            "Blocked",
            "Done",
            "Canceled",
        ]
        .iter()
        .map(|name| json!({"name":name,"id":name,"type":"fixture"}))
        .collect();
        s.save("linear.json",&json!({"base":base,"credentials":{"client_id":"app","client_secret":"fixture","webhook_secret":"fixture"},"actor":"bot","workspace":"org","teams":[{"id":"team","name":"Example","projects":[{"id":"project","name":"Example"}],"states":states}]})).unwrap();
        s.save("github.json",&json!({"base":base,"credentials":{"id":42,"webhook_secret":"fixture","pem":"fixture"},"slug":"app","repositories":[{"full_name":"org/repo","default_branch":"trunk","installation_id":7}]})).unwrap();
        s
    }

    #[tokio::test]
    async fn two_custom_workflows_preserve_ids_and_reject_wrong_categories() {
        let tmp = tempfile::tempdir().unwrap();
        let setup = fixture(tmp.path());
        let mut app = setup.read::<Value>("linear.json").unwrap().unwrap();
        let mut teams = vec![];
        let mut rows = vec![];
        for team in ["alpha", "beta"] {
            let mut data = app["teams"][0].clone();
            data["id"] = json!(team);
            let states=["unstarted","started","started","started","completed","canceled"].iter().enumerate().map(|(i,kind)|json!({"id":format!("{team}-{i}"),"name":format!("Custom {i}"),"type":kind})).collect::<Vec<_>>();
            data["states"] = json!(states);
            teams.push(data);
            rows.push(json!({"team":team,"project":"","repository":"org/repo","checks":[],"states":{"todo":format!("{team}-0"),"dev":format!("{team}-1"),"review":format!("{team}-2"),"blocked":format!("{team}-3"),"terminal":[format!("{team}-4"),format!("{team}-5")]}}));
        }
        app["teams"] = json!(teams);
        setup.save("linear.json", &app).unwrap();
        let mappings = serde_json::from_value::<Vec<Mapping>>(json!(rows)).unwrap();
        let draft = resolve(&setup, &mappings).unwrap();
        let cfg = Config::parse(&draft.settings).unwrap();
        for team in &teams {
            let states =
                serde_json::from_value::<Vec<crate::linear::WorkflowState>>(team["states"].clone())
                    .unwrap();
            let selected = cfg
                .linear
                .validate_team(team["id"].as_str().unwrap(), &states)
                .unwrap();
            assert_eq!(selected.todo, format!("{}-0", team["id"].as_str().unwrap()));
        }
        for (field, value) in [("dev", "alpha-0"), ("todo", "missing"), ("todo", "alpha-4")] {
            let mut invalid = rows.clone();
            invalid[0]["states"][field] = json!(value);
            assert!(
                resolve(
                    &setup,
                    &serde_json::from_value::<Vec<Mapping>>(json!(invalid)).unwrap()
                )
                .is_err()
            );
        }
    }

    #[tokio::test]
    async fn defaults_and_overrides_round_trip_and_reject_overlaps() {
        let tmp = tempfile::tempdir().unwrap();
        let s = fixture(tmp.path());
        let row = json!({"team":"team","project":"","repository":"org/repo","checks":[]});
        let project =
            json!({"team":"team","project":"project","repository":"org/repo","checks":["build"]});
        let rows = serde_json::from_value(json!([row, project])).unwrap();
        let Json(saved) = save(State(s.clone()), Json(rows)).await.unwrap();
        assert_eq!(saved, json!([row, project]));
        let cfg =
            Config::parse(&fs::read_to_string(s.directory.join("settings.toml")).unwrap()).unwrap();
        let default = cfg.destination("team", "").unwrap();
        assert_eq!(default.base_branch, "trunk");
        assert_eq!(default.installation_id, 7);
        assert!(default.required_checks.is_empty());
        assert_eq!(
            cfg.destination("team", "project").unwrap().required_checks,
            ["build"]
        );
        for invalid in [json!([]), json!([row, row]), json!([project, project])] {
            assert!(resolve(&s, &serde_json::from_value::<Vec<_>>(invalid).unwrap()).is_err())
        }
        for field in ["team", "repository", "project"] {
            let mut bad = row.clone();
            bad[field] = json!("unknown");
            assert!(resolve(&s, &[serde_json::from_value(bad).unwrap()]).is_err())
        }
        let mut app = s.read::<Value>("linear.json").unwrap().unwrap();
        app["teams"][0]["states"] = json!([]);
        s.save("linear.json", &app).unwrap();
        assert!(resolve(&s, &[serde_json::from_value(row).unwrap()]).is_err());
    }
}
