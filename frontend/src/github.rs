use super::*;
use serde_json::json;

pub(super) fn page(w: Wizard) -> impl IntoView {
    let owner = RwSignal::new(String::new());
    let registration = RwSignal::new(Value::Null);
    let id = RwSignal::new(String::new());
    let pem = RwSignal::new(String::new());
    let secret = RwSignal::new(String::new());
    let connected = move |app: Value| {
        w.github.set(app);
        registration.set(Value::Null);
        secret.set(String::new());
        pem.set(String::new());
    };
    view! {
        <h1>"Connect GitHub"</h1>
        <p>"Keep the SSH forward to 127.0.0.1:5662 open. GitHub returns there after you confirm creation. Then refresh below."</p>
        {move ||w.github.get().is_null().then(||view!{
            <label>"Organization login (leave blank for personal ownership)"<input on:input=move |ev|{owner.set(event_target_value(&ev));registration.set(Value::Null)} disabled=move ||w.busy.get()/></label>
            <button class="secondary" disabled=move ||w.busy.get() on:click=move |_|{
                w.submit("/api/setup/github/manifest",Some(json!({"organization":owner.get_untracked()})),move |res|registration.set(res));
            }>"Prepare private app"</button>
            {move ||{
                let data=registration.get();
                data["action"].as_str().map(|url|view!{
                    <form action=url.to_owned() method="post" target="_blank">
                      <input type="hidden" name="manifest" value=data["manifest"].as_str().unwrap_or_default().to_owned()/>
                      <button>"Create on GitHub within 10 minutes ↗"</button>
                    </form>
                }.attr("rel","noreferrer"))
            }}
        })}
        <details><summary>"Use an existing app"</summary>
        <p>"Set the webhook to "<code>{w.endpoint.get_untracked()["github"].as_str().unwrap_or_default().to_owned()}</code>". Grant read and write for Contents, Issues and Pull requests, and read for Checks and Commit statuses. Subscribe to issue comments, pull requests, reviews, review comments, check runs, check suites and statuses."</p>
        <form on:submit=move |ev|{
            ev.prevent_default();
            let Ok(app_id)=id.get_untracked().parse::<u64>() else {w.error.set("Enter the numeric App ID.".into());return};
            w.submit("/api/setup/github",Some(json!({"id":app_id,"webhook_secret":secret.get_untracked().trim(),"pem":pem.get_untracked()})),connected);
        }>
            {field("App ID",id,"number")}
            {field("Webhook secret",secret,"password")}
            <label>"Private key (PEM)"<textarea required autocomplete="off" spellcheck="false" prop:value=move ||pem.get() on:input=move |ev|pem.set(event_target_value(&ev))></textarea></label>
            <button disabled=move ||w.busy.get()>"Connect existing app"</button>
        </form></details>
        {move ||{
            let app=w.github.get();
            let count=app["repositories"].as_array().map_or(0,Vec::len);
            app["install"].as_str().map(|url|view!{
                <p><a href=url.to_owned() target="_blank" rel="noreferrer">"Install on selected repositories ↗"</a>" and approve permissions, then refresh."</p>
                <p>{format!("{count} repositories available.")}</p>
                <button hidden=count.eq(&0) disabled=move ||w.busy.get() on:click=move |_|w.go(5)>"Map repositories →"</button>
            })
        }}
        <button disabled=move ||w.busy.get() on:click=move |_|w.submit("/api/setup/github",Some(Value::Null),connected)>{move ||if w.busy.get(){"Checking…"}else{"Refresh installations"}}</button>
    }
}
