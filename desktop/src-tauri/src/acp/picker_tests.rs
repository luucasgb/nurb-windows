//! The model picker against each agent's real answers. A stand-in adapter
//! replays what the provisioned one said (tests/fixtures/acp, captured off the
//! wire except where a fixture's `_note` says it was rebuilt from the
//! adapter's source), and the app's own client code talks to it over an
//! in-memory pipe, so these cover the parsing and the picker together, the
//! way a chat sees them.

use std::collections::HashMap;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use agent_client_protocol::schema::v1::{
    InitializeRequest, LoadSessionRequest, LoadSessionResponse, NewSessionRequest, NewSessionResponse, SessionId,
};
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::{Agent, ByteStreams, Client, ConnectionTo};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::{apply_choices, ask_agent, friendly, open_session, AgentKind, Offer, SET_MODEL};
use crate::prefs::{ConfigRow, PrefStore};

const CODEX: &str = include_str!("../../tests/fixtures/acp/codex-2.5.0.json");
const CODEX_SIGNED_OUT: &str = include_str!("../../tests/fixtures/acp/codex-2.5.0-signed-out.json");
const GEMINI: &str = include_str!("../../tests/fixtures/acp/gemini-0.66.0.json");
const GEMINI_SIGNED_OUT: &str = include_str!("../../tests/fixtures/acp/gemini-0.66.0-signed-out.json");

/// A tokio pipe end as the futures-io traits the ACP transport takes.
struct Compat<T>(T);

impl<T: tokio::io::AsyncRead + Unpin> futures_lite::AsyncRead for Compat<T> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<std::io::Result<usize>> {
        let mut read = tokio::io::ReadBuf::new(buf);
        match Pin::new(&mut self.get_mut().0).poll_read(cx, &mut read) {
            Poll::Ready(Ok(())) => Poll::Ready(Ok(read.filled().len())),
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<T: tokio::io::AsyncWrite + Unpin> futures_lite::AsyncWrite for Compat<T> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_flush(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_shutdown(cx)
    }
}

type Asked = Arc<Mutex<Vec<(String, Value)>>>;
type Outgoing = Compat<tokio::io::WriteHalf<tokio::io::DuplexStream>>;
type Incoming = Compat<tokio::io::ReadHalf<tokio::io::DuplexStream>>;

/// A stand-in adapter. Each request is answered with the fixture's entry for
/// its method (a config change is keyed `method id=value`, as captured); an
/// entry that is `{"error": ...}` answers with that error, and a method the
/// fixture lacks is not found. Everything asked is recorded.
fn stand_in(fixture: &str) -> (Outgoing, Incoming, Asked) {
    let script: serde_json::Map<String, Value> = serde_json::from_str(fixture).unwrap();
    let (client, agent) = tokio::io::duplex(1 << 20);
    let asked: Asked = Arc::default();
    let record = Arc::clone(&asked);
    tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(agent);
        let mut lines = BufReader::new(read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let message: Value = serde_json::from_str(&line).unwrap();
            let (Some(id), Some(method)) = (message.get("id"), message["method"].as_str()) else {
                continue;
            };
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            record.lock().unwrap().push((method.to_string(), params.clone()));
            let key = if method == "session/set_config_option" {
                let value = params["value"].as_str().map(str::to_string).unwrap_or_else(|| params["value"].to_string());
                format!("{method} {}={value}", params["configId"].as_str().unwrap_or_default())
            } else {
                method.to_string()
            };
            let reply = match script.get(&key) {
                Some(Value::Object(entry)) if entry.len() == 1 && entry.contains_key("error") => {
                    json!({"jsonrpc": "2.0", "id": id, "error": entry["error"]})
                }
                Some(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                None => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("Method not found: {key}")}}),
            };
            let mut text = reply.to_string();
            text.push('\n');
            if write.write_all(text.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    let (read, write) = tokio::io::split(client);
    (Compat(write), Compat(read), asked)
}

fn project() -> PathBuf {
    std::env::temp_dir().join("nurb-picker-project")
}

/// What the rail's probe gets from this adapter.
async fn offer(fixture: &str) -> (Offer, Asked) {
    let (outgoing, incoming, asked) = stand_in(fixture);
    let kind = if fixture.starts_with("gemini") { AgentKind::Gemini } else { AgentKind::Codex };
    let offer = ask_agent(kind, outgoing, incoming, project(), None, true).await.unwrap();
    (offer, asked)
}

/// A chat's opening, through the same calls `run_chat` makes: a new session or
/// a restored one, then the user's remembered picks put on it.
async fn open_with_picks(fixture: &str, kind: AgentKind, restore: bool, chosen: &[(&str, &str)]) -> (Vec<ConfigRow>, Asked) {
    let (outgoing, incoming, asked) = stand_in(fixture);
    let chosen: Vec<(String, String)> = chosen.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let rows = Client
        .builder()
        .connect_with(ByteStreams::new(outgoing, incoming), move |cx: ConnectionTo<Agent>| async move {
            let init = cx.send_request(InitializeRequest::new(ProtocolVersion::V1)).block_task().await?;
            let (session, current) = if restore {
                let session = SessionId::new("earlier");
                let request = LoadSessionRequest::new(session.clone(), project());
                let (_, rows) =
                    open_session::<LoadSessionResponse>(&cx, "session/load", request, init.meta.as_ref()).await?;
                (session, rows)
            } else {
                let request = NewSessionRequest::new(project());
                let (opened, rows) =
                    open_session::<NewSessionResponse>(&cx, "session/new", request, init.meta.as_ref()).await?;
                (opened.session_id, rows)
            };
            Ok(apply_choices(&cx, &session, current, chosen, kind, &[]).await)
        })
        .await
        .unwrap();
    (rows, asked)
}

fn ids(rows: &[ConfigRow]) -> Vec<&str> {
    rows.iter().map(|row| row.id.as_str()).collect()
}

fn values(rows: &[ConfigRow]) -> Vec<&str> {
    rows.iter().map(|row| row.value.as_str()).collect()
}

fn methods(asked: &Asked) -> Vec<String> {
    asked.lock().unwrap().iter().map(|(method, _)| method.clone()).collect()
}

/// The bug report: a ChatGPT subscription's models in the picker. codex-acp
/// 2.5.0 also sends the older `models` list (46 model and effort pairs); the
/// config options are what the picker draws.
#[tokio::test]
async fn codex_lists_the_models_a_chatgpt_subscription_offers() {
    let (offer, asked) = offer(CODEX).await;
    let rows = offer.config.unwrap();
    assert_eq!(ids(&rows), ["model", "reasoning_effort", "fast-mode"]);
    assert_eq!(values(&rows), ["gpt-6.1-terra", "low", "off"]);
    let models: Vec<&str> = rows[0].options.iter().map(|o| o.value.as_str()).collect();
    assert_eq!(
        models,
        ["gpt-6.1-terra", "gpt-6.1-sol", "gpt-6-astra", "gpt-6-sol", "gpt-6-luna", "gpt-5.6-sol", "gpt-5.6-terra", "gpt-5.6-luna"]
    );
    assert_eq!(rows[0].options[0].name, "6.1 Terra");
    assert_eq!(rows[1].options.len(), 6);
    assert!(offer.sessions.unwrap().is_empty());
    assert_eq!(methods(&asked), ["initialize", "session/new", "session/list"]);
}

#[tokio::test]
async fn a_signed_out_codex_answers_with_a_sign_in() {
    let (offer, _) = offer(CODEX_SIGNED_OUT).await;
    let error = friendly(AgentKind::Codex, offer.config.err().unwrap());
    assert!(error.starts_with("auth_required:"), "{error}");
    assert!(offer.sessions.is_err());
}

/// The models came back before the history was asked for, so a history the
/// agent cannot give must not take them away.
#[tokio::test]
async fn a_history_codex_cannot_list_keeps_its_models() {
    let mut fixture: Value = serde_json::from_str(CODEX).unwrap();
    fixture["session/list"] = json!({"error": {"code": -32603, "message": "Internal error"}});
    let (offer, _) = offer(&fixture.to_string()).await;
    assert!(offer.sessions.is_err());
    assert_eq!(offer.config.unwrap()[0].options.len(), 8);
}

/// Every pick goes out as the option id this session named, and each answer's
/// lists replace the picker's, as captured from codex-acp 2.5.0.
#[tokio::test]
async fn codex_takes_the_remembered_picks_before_the_first_prompt() {
    let (rows, asked) = open_with_picks(
        CODEX,
        AgentKind::Codex,
        false,
        &[("model", "gpt-6.1-sol"), ("thought_level", "high"), ("fast", "on")],
    )
    .await;
    assert_eq!(values(&rows), ["gpt-6.1-sol", "high", "on"]);
    let sets: Vec<String> = asked
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _)| method == "session/set_config_option")
        .map(|(_, params)| format!("{}={}", params["configId"].as_str().unwrap(), params["value"].as_str().unwrap()))
        .collect();
    assert_eq!(sets, ["model=gpt-6.1-sol", "reasoning_effort=high", "fast-mode=on"]);
}

/// Gemini sends no config options at all: its models ride in the session's
/// `models`, and before this the picker showed nothing for it.
#[tokio::test]
async fn gemini_lists_its_models_from_the_session() {
    let (offer, asked) = offer(GEMINI).await;
    let rows = offer.config.unwrap();
    assert_eq!(ids(&rows), [SET_MODEL]);
    assert_eq!(rows[0].category, "model");
    assert_eq!(rows[0].value, "auto");
    let names: Vec<&str> = rows[0].options.iter().map(|o| o.name.as_str()).collect();
    assert_eq!(names, ["Auto", "gemini-2.5-pro", "gemini-3.5-flash", "gemini-3.1-flash-lite"]);
    // Gemini lists no history, so it is never asked to.
    assert!(offer.sessions.unwrap().is_empty());
    assert_eq!(methods(&asked), ["initialize", "session/new"]);
}

#[tokio::test]
async fn gemini_switches_models_with_set_model() {
    let (rows, asked) = open_with_picks(GEMINI, AgentKind::Gemini, false, &[("model", "gemini-2.5-pro")]).await;
    assert_eq!(rows[0].value, "gemini-2.5-pro");
    let asked = asked.lock().unwrap();
    let (method, params) = asked.last().unwrap();
    assert_eq!(method, "session/set_model");
    assert_eq!(params["modelId"], "gemini-2.5-pro");
    assert!(params.get("_meta").is_none());
}

/// A restored conversation answers session/load, which carries the list too.
#[tokio::test]
async fn gemini_restores_a_conversation_with_its_models() {
    let (rows, asked) = open_with_picks(GEMINI, AgentKind::Gemini, true, &[]).await;
    assert_eq!(ids(&rows), [SET_MODEL]);
    assert_eq!(rows[0].value, "gemini-3.5-flash");
    assert_eq!(rows[0].options.len(), 4);
    assert_eq!(methods(&asked), ["initialize", "session/load"]);
}

/// An agent with config options for effort but its models only in `models`:
/// the answer to an effort pick lists config options alone, and the model
/// list must not fall off the picker with it.
#[tokio::test]
async fn an_effort_pick_keeps_a_model_list_from_the_session() {
    let codex: Value = serde_json::from_str(CODEX).unwrap();
    let effort = |current: &str| {
        let mut option = codex["session/new"]["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|option| option["id"] == "reasoning_effort")
            .unwrap()
            .clone();
        option["currentValue"] = json!(current);
        option
    };
    let gemini: Value = serde_json::from_str(GEMINI).unwrap();
    let fixture = json!({
        "initialize": {"protocolVersion": 1, "agentCapabilities": {}},
        "session/new": {"sessionId": "mixed", "configOptions": [effort("low")], "models": gemini["session/new"]["models"]},
        "session/set_model": {},
        "session/set_config_option reasoning_effort=high": {"configOptions": [effort("high")]},
    });
    let (rows, asked) = open_with_picks(
        &fixture.to_string(),
        AgentKind::Cursor,
        false,
        &[("model", "gemini-2.5-pro"), ("thought_level", "high")],
    )
    .await;
    assert_eq!(ids(&rows), [SET_MODEL, "reasoning_effort"]);
    assert_eq!(values(&rows), ["gemini-2.5-pro", "high"]);
    assert_eq!(methods(&asked)[2..], ["session/set_model", "session/set_config_option"]);
}

#[tokio::test]
async fn a_gemini_without_a_key_says_so() {
    let (offer, _) = offer(GEMINI_SIGNED_OUT).await;
    let error = friendly(AgentKind::Gemini, offer.config.err().unwrap());
    assert!(error.starts_with("auth_required:"), "{error}");
}

fn grok_fixture(session: Value) -> String {
    let init: Value = serde_json::from_str(super::tests::GROK_INIT).unwrap();
    json!({
        "initialize": {"protocolVersion": 1, "agentCapabilities": {}, "_meta": init},
        "session/new": session,
    })
    .to_string()
}

/// Grok sends neither config options nor `models`; its menus are vendor meta
/// on initialize and the session.
#[tokio::test]
async fn grok_lists_its_models_from_vendor_meta() {
    let session: Value = serde_json::from_str(super::tests::GROK_SESSION).unwrap();
    let (offer, _) = offer(&grok_fixture(json!({"sessionId": "grok-1", "_meta": session}))).await;
    let rows = offer.config.unwrap();
    assert_eq!(ids(&rows), ["model", "thought_level"]);
    assert_eq!(values(&rows), ["grok-4.6", "high"]);
    assert_eq!(rows[0].options.len(), 2);
    let menus: HashMap<_, _> = offer.model_rows.iter().map(|(model, rows)| (model.as_str(), rows[1].options.len())).collect();
    assert_eq!(menus, HashMap::from([("grok-4.6", 4), ("grok-4.5", 3)]));
}

/// Initialize alone carries Grok's menus, so a refused session still draws.
#[tokio::test]
async fn grok_draws_a_picker_even_when_the_session_is_refused() {
    let (offer, _) = offer(&grok_fixture(json!({"error": {"code": -32000, "message": "Authentication required"}}))).await;
    assert_eq!(offer.config.unwrap()[0].value, "grok-4.6");
}

/// Claude's driver has no adapter to ask: its list is the CLI's own aliases,
/// there before any session, with the user's pick shown.
#[test]
fn claude_offers_its_models_before_any_session() {
    let dir = std::env::temp_dir().join(format!("nurb-picker-claude-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let prefs = PrefStore::load(&dir);
    let rows = crate::claude::config_rows(&prefs);
    assert_eq!(ids(&rows), ["model", "thought_level", "fast"]);
    let models: Vec<&str> = rows[0].options.iter().map(|o| o.value.as_str()).collect();
    assert_eq!(models, ["default", "fable", "opus", "sonnet"]);
    assert_eq!(rows[0].value, "default");
    prefs.remember("claude", "model", "opus");
    assert_eq!(crate::claude::config_rows(&prefs)[0].value, "opus");
    std::fs::remove_dir_all(&dir).ok();
}
