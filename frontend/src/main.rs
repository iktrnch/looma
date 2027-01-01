mod github;
mod mappings;
use gloo_net::http::Request;
use leptos::{prelude::*, task::spawn_local};
use serde_json::Value;

const STEPS: &[&str] = &[
    "Private access",
    "Preparation",
    "Webhook endpoint",
    "Linear",
    "GitHub",
    "Repositories",
    "Validation",
    "Finish",
];

#[derive(Clone, Copy)]
struct Wizard {
    token: RwSignal<String>,
    endpoint: RwSignal<Value>,
    teams: RwSignal<Value>,
    github: RwSignal<Value>,
    mappings: RwSignal<Vec<Value>>,
    step: RwSignal<usize>,
    busy: RwSignal<bool>,
    error: RwSignal<String>,
}

impl Wizard {
    fn go(self, index: usize) {
        if let Ok(Some(storage)) = window().session_storage() {
            let _ = storage.set_item("looma-step", &index.to_string());
        }
        self.error.set(String::new());
        self.step.set(index);
    }

    fn submit(
        self,
        path: &'static str,
        data: Option<Value>,
        success: impl FnOnce(Value) + 'static,
    ) {
        if self.busy.get_untracked() {
            return;
        }
        self.busy.set(true);
        self.error.set(String::new());
        spawn_local(async move {
            let result = request(path, self.token.get_untracked(), data).await;
            self.busy.set(false);
            match result {
                Ok(value) => success(value),
                Err(e) => self.error.set(e),
            }
        });
    }
}

async fn request(path: &str, token: String, data: Option<Value>) -> Result<Value, String> {
    let request = match data {
        Some(body) => Request::post(path)
            .json(&body)
            .map_err(|_| "Check the form values.")?,
        None => Request::get(path)
            .build()
            .map_err(|_| "Cannot open setup.")?,
    };
    request
        .headers()
        .set("Authorization", &format!("Bearer {token}"));
    let response = request
        .send()
        .await
        .map_err(|_| "Cannot reach Looma. Check the private connection and retry.")?;
    if response.status() == 401 {
        return Err("Check your setup token and try again.".into());
    }
    let result: Value = response
        .json()
        .await
        .map_err(|_| "Unexpected response from Looma.")?;
    if !response.ok() {
        return Err(result["error"]
            .as_str()
            .unwrap_or("Setup failed. Please retry.")
            .into());
    }
    Ok(result)
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}
fn string(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn resume() -> usize {
    window()
        .session_storage()
        .ok()
        .flatten()
        .and_then(|s| s.get_item("looma-step").ok().flatten())
        .and_then(|v| v.parse().ok())
        .filter(|v| (1..STEPS.len()).contains(v))
        .unwrap_or(1)
}

fn access(w: Wizard) -> impl IntoView {
    view! {
        <h1>"Unlock setup"</h1>
        <p>"Enter the token from the machine running Looma. You’ll need it again if you reload this page."</p>
        <form on:submit=move |ev| {
            ev.prevent_default();
            if w.token.with_untracked(|s|s.len()!=64 || !s.bytes().all(|b|b.is_ascii_hexdigit())) {
                w.error.set("Enter the 64-character setup token.".into());
                return
            }
            w.submit("/api/setup",None,move |data| {w.endpoint.set(data["endpoint"].clone()); w.teams.set(data["teams"].clone()); w.github.set(data["github"].clone()); w.mappings.set(items(&data["mappings"]).to_vec()); w.go(resume().min(if data["endpoint"].is_null(){2}else if data["teams"].is_null(){3}else if items(&data["github"]["repositories"]).is_empty(){4}else if items(&data["mappings"]).is_empty(){5}else{6}))});
        }>
          <label>"Setup token"<input type="password" required autocomplete="off" on:input=move |ev| w.token.set(event_target_value(&ev).trim().into())/></label>
          <details><summary>"Where do I find the token?"</summary>
          <p>"In your installation directory, run this command and paste the result above."</p>
          <code>"docker compose -f compose.setup.yml exec looma cat /var/lib/looma/setup/setup-token"</code>
          </details>
          <button disabled=move ||w.busy.get()>{move ||if w.busy.get() {"Checking…"}else{"Continue →"}}</button>
        </form>
    }
}

fn prepare() -> impl IntoView {
    view! {
        <h1>"Prepare your connections"</h1>
        <p>"Keep this page private. You’ll need access to these services to connect Looma."</p>
        <dl>
          <dt>"Webhook endpoint"</dt><dd>"A public HTTPS address forwarding only the two webhook paths to port 5661."</dd>
          <dt>"Linear workspace"</dt><dd>"Permission to create an OAuth app or credentials for an existing app."</dd>
          <dt>"GitHub repositories"</dt><dd>"Permission to install a GitHub App on the repositories you want Looma to use."</dd>
        </dl>
    }
}

fn endpoint(w: Wizard) -> impl IntoView {
    let input = RwSignal::new(
        w.endpoint
            .with_untracked(|v| v["base"].as_str().unwrap_or_default().to_owned()),
    );
    view! {
        <h1>"Public webhook endpoint"</h1>
        <p>"Forward only the Linear and GitHub webhook paths to port 5661. Keep setup on port 5662 private."</p>
        <p><a href="/webhook-guide" target="_blank" rel="noreferrer">"Cloudflare Tunnel and reverse proxy guide"</a></p>
        <details><summary>"Setting up a remote host?"</summary>
            <p>"Run this on your computer, then open http://127.0.0.1:5662."</p>
            <code>"ssh -L 5662:127.0.0.1:5662 USER@HOST"</code>
        </details>
        <form on:submit=move |ev| {
            ev.prevent_default();
            w.submit("/api/setup/endpoint", Some(serde_json::json!({"base":input.get_untracked()})), move |saved|{
                input.set(saved["base"].as_str().unwrap_or_default().to_owned());
                if w.endpoint.get_untracked()!=saved { w.teams.set(Value::Null); w.github.set(Value::Null); }
                w.endpoint.set(saved);
            });
        }>
            <label>"Public HTTPS address"
                <input type="url" placeholder="https://hooks.example.com" required
                    prop:value=move ||input.get() disabled=move ||w.busy.get()
                    on:input=move |ev|input.set(event_target_value(&ev))/>
            </label>
            <button disabled=move ||w.busy.get()>{move ||if w.busy.get() {"Checking…"} else {"Check and save"}}</button>
        </form>
        {move || {
            let saved=w.endpoint.get();
            (saved["base"]==input.get() && !input.get().is_empty()).then(||view!{
                <dl>
                    <dt>"Linear"</dt><dd><code>{saved["linear"].as_str().unwrap_or_default().to_owned()}</code></dd>
                    <dt>"GitHub"</dt><dd><code>{saved["github"].as_str().unwrap_or_default().to_owned()}</code></dd>
                </dl>
                <p>"Address saved. Verify delivery in both apps after Looma starts in operations mode."</p>
                <button disabled=move ||w.busy.get() on:click=move |_|w.go(3)>"Connect Linear →"</button>
            })
        }}
    }
}

fn field(label: &'static str, value: RwSignal<String>, kind: &'static str) -> impl IntoView {
    view! {<label>{label}<input type=kind required autocomplete="off" prop:value=move ||value.get() on:input=move |ev|value.set(event_target_value(&ev))/></label>}
}

fn linear(w: Wizard) -> impl IntoView {
    let id = RwSignal::new(String::new());
    let secret = RwSignal::new(String::new());
    let signing = RwSignal::new(String::new());
    let endpoint = w.endpoint.get_untracked();
    view! {
        <h1>"Connect Linear"</h1>
        <p>"Select your workspace in Linear. Open the prefilled form, verify the workspace and confirm creation."</p>
        <p><a target="_blank" rel="noreferrer" href=endpoint["manifest"].as_str().unwrap_or_default().to_owned()>"Create a private Linear app ↗"</a></p>
        <details><summary>"Already have an app?"</summary>
        <p>"Use its credentials below. Enable client credentials and subscribe to Issue, Comment and AgentSessionEvent at "</p>
        <code>{endpoint["linear"].as_str().unwrap_or_default().to_owned()}</code></details>
        <form on:submit=move |ev|{
            ev.prevent_default();
            w.submit("/api/setup/linear", Some(serde_json::json!({"client_id":id.get_untracked().trim(),"client_secret":secret.get_untracked().trim(),"webhook_secret":signing.get_untracked().trim()})), move |teams|{
                w.teams.set(teams);
                secret.set(String::new());signing.set(String::new());
            });
        }>
        {field("Client ID",id,"text")}
        {field("Client secret",secret,"password")}
        {field("Webhook signing secret",signing,"password")}
        <button disabled=move ||w.busy.get()>{move ||if w.busy.get(){"Checking access…"}else{"Connect app"}}</button>
        </form>
        {move ||w.teams.get().as_array().map(|teams|view!{
            <p>{format!("Connected. {} teams available.",teams.len())}</p>
            <button disabled=move ||w.busy.get() on:click=move |_|w.go(4)>"Connect GitHub →"</button>
        })}
    }
}

fn validate(w: Wizard) -> impl IntoView {
    let report = RwSignal::new(Value::Null);
    let live = RwSignal::new(false);
    view! {
        <h1>"Validate installation"</h1>
        <p>"Looma will check access and create and remove a disposable Codex sandbox. This may take several minutes. Model usage requires the optional consent below."</p>
        <label><input type="checkbox" on:change=move |ev|live.set(event_target_checked(&ev))/ >"I authorize one live model smoke test using my allowance."</label>
        <button disabled=move ||w.busy.get() on:click=move |_|{
            report.set(Value::Null);
            w.submit("/api/setup/validate",Some(serde_json::json!({"live_model":live.get_untracked()})),move |data|report.set(data));
        }>{move ||if w.busy.get(){"Checking…"}else if report.get().is_null(){"Run checks"}else{"Retry checks"}}</button>
        <div aria-live="polite">
        {move ||report.get()["checks"].as_array().map(|checks| view!{
            <dl>{checks.iter().map(|check|view!{
                <dt>{string(&check["name"])}</dt>
                <dd class:error=check["passed"].eq(&false)>{if check["passed"]==true{"Passed".into()}else{string(&check["remedy"])}}</dd>
            }).collect_view()}</dl>
        })}
        </div>
        <button hidden=move ||report.get()["ready"]!=true on:click=move |_|w.go(7)>"Review and finish →"</button>
        <p>"After operations mode starts, verify signed Linear and GitHub deliveries through the public endpoint."</p>
    }
}

fn finish(w: Wizard) -> impl IntoView {
    let done = RwSignal::new(false);
    view! {
        <h1>{move ||if done.get(){"Setup complete"}else{"Ready to start Looma"}}</h1>
        <div hidden=move ||done.get()>
            <p>"All required checks passed. Restarting enables delegated work and webhooks, closes this private port and invalidates the setup token."</p>
            <button disabled=move ||w.busy.get() on:click=move |_|{
                w.submit("/api/setup/finish",Some(serde_json::json!({"restart":true})),move |_|{
                    w.token.set(String::new());
                    if let Ok(Some(storage))=window().session_storage(){let _=storage.remove_item("looma-step");}
                    done.set(true);
                });
            }>"Confirm and restart"</button>
        </div>
        <p hidden=move ||!done.get() role="status">"Looma is restarting. Close the SSH forward and verify signed deliveries from Linear and GitHub."</p>
        <details><summary>"If the service does not restart"</summary>
            <p>"From the installation directory check the logs, correct the reported problem, then start the existing container. Preserve the state volume."</p>
            <code>"docker compose -f compose.setup.yml logs --tail 50 looma"</code><br/>
            <code>"docker compose -f compose.setup.yml start looma"</code>
        </details>
    }
}

fn app() -> impl IntoView {
    let w = Wizard {
        token: RwSignal::new(String::new()),
        endpoint: RwSignal::new(Value::Null),
        teams: RwSignal::new(Value::Null),
        github: RwSignal::new(Value::Null),
        mappings: RwSignal::new(Vec::new()),
        step: RwSignal::new(0),
        busy: RwSignal::new(false),
        error: RwSignal::new(String::new()),
    };
    view! {
        <header><svg width="25" height="25" viewBox="0 0 24 24" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="3.5" stroke-linecap="round"><path d="M4 4v12a4 4 0 0 0 4 4h12M11 4v5a4 4 0 0 0 4 4h5M18 4v2"/></svg>"Looma" <span>"Private setup"</span></header>
        <aside><ol>{STEPS.iter().enumerate().map(|(i,title)|view!{
            <li aria-current=move ||(w.step.get()==i).then_some("step")><span>{move ||if i<w.step.get() {"✓".to_string()}else{(i+1).to_string()}}</span>{*title}</li>
        }).collect_view()}</ol></aside>
        <main><section>
            <small>{move ||format!("Step {} of {}",w.step.get()+1,STEPS.len())}</small>
            {move ||match w.step.get(){
                0=>access(w).into_any(),
                1=>prepare().into_any(),
                2=>endpoint(w).into_any(),
                3=>linear(w).into_any(),
                4=>github::page(w).into_any(),
                5=>mappings::page(w).into_any(),
                6=>validate(w).into_any(),
                _=>finish(w).into_any(),
            }}
            <p class="error" role="alert">{move ||w.error.get()}</p>
            <nav>
              <button class="secondary" hidden=move ||w.step.get()==0 || w.token.get().is_empty() disabled=move ||w.busy.get() on:click=move |_| {
                  let i=w.step.get_untracked();
                  if i==1 {w.token.set(String::new())}
                  w.go(i.saturating_sub(1));
              }>"Back"</button>
              <button hidden=move ||w.step.get()!=1 on:click=move |_|w.go(2)>"Continue →"</button>
            </nav>
        </section></main>
    }
}

fn main() {
    leptos::mount::mount_to_body(app);
}
