use bilibi_agent::{AgentAccess, Decision, CLIENT_ID};
use bilibi_database::Db;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};

type Error = Box<dyn std::error::Error>;

pub(crate) async fn connect(
    db: &mut Db,
    app: &bilibi_web::App,
    scope: &Scope,
    label: &str,
) -> Result<(String, i64), Error> {
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let start = access.start_device(db, CLIENT_ID, label).await?;
    access
        .decide(db, scope, &start.user_code, Decision::Approve)
        .await?;
    let connection = access
        .list_connections(db, scope)
        .await?
        .into_iter()
        .find(|row| row.agent_id == label)
        .ok_or("approved connection not found")?
        .id;
    bilibi_walkthrough_fixture::checking().await?.execute(
        "UPDATE core_agent_devices SET next_poll_at=now() WHERE status='approved' AND connection_id=$1",
        &[&connection],
    ).await?;
    let token = access
        .exchange(db, CLIENT_ID, &start.device_code)
        .await?
        .access_token;
    Ok((token, connection))
}

pub(crate) fn curl(
    api: &str,
    token: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<Value, Error> {
    let mut command = std::process::Command::new("curl");
    command
        .args([
            "-sS",
            "-X",
            method,
            "-H",
            &format!("Authorization: Bearer {token}"),
        ])
        .args([
            "-H",
            "Content-Type: application/json",
            "-w",
            "\n%{http_code}",
        ]);
    if let Some(body) = body {
        command.args(["-d", &body.to_string()]);
    }
    let output = command.arg(format!("{api}{path}")).output()?;
    let text = String::from_utf8(output.stdout)?;
    let (body, status) = text.rsplit_once('\n').ok_or("no status")?;
    let mut value: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    value["http_status"] = json!(status);
    Ok(value)
}
