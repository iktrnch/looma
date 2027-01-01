use super::*;
use serde_json::json;

fn find<'a>(list: &'a Value, id: &Value) -> &'a Value {
    items(list)
        .iter()
        .find(|x| x["id"] == *id)
        .unwrap_or(&Value::Null)
}

fn options(list: &Value) -> impl IntoView + use<> {
    items(list)
        .iter()
        .map(|v| view! {<option value=string(&v["id"])>{string(&v["name"])}</option>})
        .collect_view()
}

fn title(w: Wizard, row: &Value) -> String {
    let teams = w.teams.get_untracked();
    let team = find(&teams, &row["team"]);
    let project = if row["project"] == "" {
        "Team default".into()
    } else {
        string(&find(&team["projects"], &row["project"])["name"])
    };
    let checks = items(&row["checks"]).iter().map(string).collect::<Vec<_>>();
    format!(
        "{} / {} → {} · {}",
        team["name"].as_str().unwrap_or("Unavailable team"),
        project,
        string(&row["repository"]),
        if checks.is_empty() {
            "No CI".into()
        } else {
            checks.join(", ")
        }
    )
}

pub(super) fn page(w: Wizard) -> impl IntoView {
    let workflow = RwSignal::new(vec![String::new(); 6]);
    let team = RwSignal::new(String::new());
    let project = RwSignal::new(String::new());
    let repo = RwSignal::new(String::new());
    let checks = RwSignal::new(String::new());
    let suggestions = RwSignal::new(Value::Null);
    let rows = RwSignal::new(w.mappings.get_untracked());
    view! {
        <h1>"Map repositories"</h1>
        <p>"A team default includes projectless issues. A project override takes priority for that project."</p>
        {move ||rows.get().iter().enumerate().map(|(index,row)|view!{
            <div class="mapping">{title(w,row)}
                <button class="secondary" disabled=move ||w.busy.get() on:click=move |_|rows.update(|v|{v.remove(index);})>"Remove"</button>
            </div>
        }).collect_view()}
        <form on:submit=move |ev|{
            ev.prevent_default();
            let names=checks.get_untracked().lines().map(str::trim).filter(|s|!s.is_empty()).map(String::from).collect::<Vec<_>>();
            let row=json!({"team":team.get_untracked(),"project":project.get_untracked(),"repository":repo.get_untracked(),"checks":names,"states":{"todo":workflow.get_untracked()[0],"dev":workflow.get_untracked()[1],"review":workflow.get_untracked()[2],"blocked":workflow.get_untracked()[3],"terminal":[workflow.get_untracked()[4],workflow.get_untracked()[5]]}});
            rows.update(|v|v.push(row));
            w.error.set(String::new());
        }>
            <label>"Linear team"
            <select required on:change=move |ev|{team.set(event_target_value(&ev));project.set(String::new());
                let teams=w.teams.get_untracked();
                let selected=find(&teams,&json!(team.get_untracked()));
                let saved=rows.get_untracked().into_iter().find(|r|r["team"]==team.get_untracked());
                let picks=["Todo","In Progress","In Review","Blocked","Done","Canceled"].iter().zip(["unstarted","started","started","started","completed","canceled"]).enumerate().map(|(i,(name,kind))|{
                    if let Some(row)=&saved {
                        let state=match i{0=>&row["states"]["todo"],1=>&row["states"]["dev"],2=>&row["states"]["review"],3=>&row["states"]["blocked"],_=>&row["states"]["terminal"][i-4]};
                        if !state.is_null(){return string(state)}
                    }
                    let candidates=items(&selected["states"]).iter().filter(|s|s["type"]==kind).collect::<Vec<_>>();
                    let named=candidates.iter().filter(|s|s["name"]==*name).collect::<Vec<_>>();
                    if named.len()==1 {string(&named[0]["id"])}else if candidates.len()==1{string(&candidates[0]["id"])}else{String::new()}
                }).collect();
                workflow.set(picks);}>
                <option value="">"Select team"</option>{options(&w.teams.get_untracked())}
            </select></label>
            {move ||{
                let teams=w.teams.get();
                let selected=find(&teams,&json!(team.get()));
                view!{<label>"Project"
                    <select on:change=move |ev|project.set(event_target_value(&ev))>
                    <option value="">"Team default"</option>{options(&selected["projects"])}
                    </select></label>}
            }}
            <fieldset><legend>"Confirm workflow states for this team"</legend>
            {["Todo","In Progress","In Review","Blocked","Done","Canceled"].into_iter().zip(["unstarted","started","started","started","completed","canceled"]).enumerate().map(|(index,(label,kind))|view!{
                <label>{label}<select required prop:value=move ||workflow.get()[index].clone() on:change=move |ev|workflow.update(|v|v[index]=event_target_value(&ev))>
                    <option value="">"Select state"</option>
                    {move ||{
                        let teams=w.teams.get();
                        items(&find(&teams,&json!(team.get()))["states"]).iter().filter(|s|s["type"]==kind).map(|s|view!{<option value=string(&s["id"]) selected=workflow.get()[index].eq(&string(&s["id"]))>{string(&s["name"])}</option>}).collect_view()
                    }}
                </select></label>
            }).collect_view()}
            </fieldset>
            <label>"GitHub repository and default branch"
            <select required disabled=move ||w.busy.get() on:change=move |ev|{
                let name=event_target_value(&ev);
                repo.set(name.clone());checks.set(String::new());suggestions.set(Value::Null);
                if !name.is_empty(){w.submit("/api/setup/checks",Some(json!(name)),move |v|suggestions.set(v))}
            }>
                <option value="">"Select repository"</option>
                {items(&w.github.get_untracked()["repositories"]).iter().map(|r|view!{
                    <option value=string(&r["full_name"])>{format!("{} · {}",string(&r["full_name"]),string(&r["default_branch"]))}</option>
                }).collect_view()}
            </select></label>
            {move ||items(&suggestions.get()).iter().map(|item|{
                let name=string(item);
                view!{<button type="button" class="secondary" on:click=move |_|{
                    checks.update(|v|{
                        if !v.lines().any(|line|line.trim()==name){
                            if !v.is_empty(){v.push('\n')}
                            v.push_str(&name)
                        }
                    });
                }>{format!("+ {}",string(item))}</button>}
            }).collect_view()}
            <label>"Required checks (one per line)"<textarea prop:value=move ||checks.get() on:input=move |ev|checks.set(event_target_value(&ev))></textarea></label>
            <p hidden=move ||!checks.get().trim().is_empty()>"No CI checks required. Looma will proceed to independent review without waiting for CI. A human still merges."</p>
            <button class="secondary" disabled=move ||w.busy.get()>"Add mapping"</button>
        </form>
        <button disabled=move ||w.busy.get()||rows.get().is_empty() on:click=move |_|{
            w.submit("/api/setup/mappings",Some(json!(rows.get_untracked())),move |saved|{w.mappings.set(items(&saved).to_vec());w.go(6);});
        }>"Save and validate →"</button>
    }
}
